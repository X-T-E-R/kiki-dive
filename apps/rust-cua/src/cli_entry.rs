//! Form B single binary for RustCUA.
//!
//! Ported from `donors/DeskDive/src/main.rs`, `doctor.rs`, `headless.rs` and
//! `interactive.rs`. Every client command reaches the single E1 service on the
//! local IPC endpoint. Local launch and attach share one route: either attach
//! to the resident service or start it first. No client command creates a
//! second writable desktop owner.

use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use cua_brain::skydive::FeedbackCause;
use deskdive::daemon::CoreLocalIpcClient;
use deskdive::{
    bench,
    cli::{ExitStatusCode, ipc_output, print_result_localized},
    config::{
        AppConfig, EnvFileStore, HudAnchor, HudStyle, RoleRoute, SkinId,
        default_config_dir, load_app_config_announced,
    },
    control::{self, SessionState},
    daemon::{
        DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, ShutdownSignal,
        default_ipc_endpoint,
    },
    desktop,
    host::{Host, IpcHost, IPC_PROTOCOL_VERSION},
    i18n::Locale,
    mcp,
    models::{ModelError, routing::RoutingConfig},
    overlay::{self, HudOptions, Overlay},
    telemetry::{HistoryRecord, JsonlLedger, UsageSummary, delivered_prefix_for},
};
use crate::brain_run::{self, BrainConfig, check_route_policy, map_brain_error};
use crate::cua_cli::{self, ActArgs, ObserveArgs, TargetsAction, WindowsAction};
use crate::error::{CodedError, Error, interrupted};
use crate::redact::redact_text;
use crate::replay::{
    E1ClientRoute, ReplayCancel, ReplayError, ReplayOutcome, ReplayPendingState, ReplayRequest,
    handle_replay_history_with_cancel, route_to_e1_service, save_replay_guard,
};
use crate::skydive_cli::{
    self, SKYDIVE_CLIENT_MODULE, SkydiveConnectCliOverrides, SkydiveReplayOptions,
};
use serde_json::json;
use uuid::Uuid;

/// Default loopback port for the opt-in local console.
const CONSOLE_DEFAULT_PORT: u16 = 38_080;

fn parse_locale(value: &str) -> Result<Locale, &'static str> {
    Locale::from_tag(value).ok_or("unsupported locale")
}

fn parse_enum<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_value(value.into()).map_err(|error| error.to_string())
}

fn hud_scale(value: &str) -> Result<f32, &'static str> {
    value
        .parse::<f32>()
        .ok()
        .filter(|scale| (0.5..=3.0).contains(scale))
        .ok_or("expected a finite HUD scale from 0.5 to 3.0")
}

fn parse_media_mode(value: &str) -> Result<String, &'static str> {
    match value {
        "direct" | "cpr_relay" => Ok(value.to_owned()),
        _ => Err("expected direct or cpr_relay"),
    }
}

fn parse_feedback_cause(value: &str) -> Result<FeedbackCause, &'static str> {
    match value {
        "thumbs_up" => Ok(FeedbackCause::ThumbsUp),
        "thumbs_down" => Ok(FeedbackCause::ThumbsDown),
        _ => Err("expected thumbs_up or thumbs_down"),
    }
}

#[derive(Clone, Parser)]
#[command(
    name = "kikidive",
    version,
    color = clap::ColorChoice::Never,
    about = "Control your desktop, phones, and remote machines from one local service.",
    after_help = "EXAMPLES\n  kikidive run --prompt \"Summarize the active window\"\n  kikidive targets list --json\n  kikidive mcp --print-config\n  kikidive history list\n  kikidive doctor"
)]
pub struct Cli {
    #[arg(skip)]
    desktop_host: bool,

    /// Emit one machine-readable JSON result.
    #[arg(long, global = true)]
    pub json: bool,

    /// Load model routes and profiles from a TOML file.
    #[arg(long, global = true, value_name = "TOML")]
    pub config: Option<PathBuf>,

    /// Override the local E1 IPC endpoint (defaults to the per-user service pipe).
    #[arg(long, global = true, value_name = "ENDPOINT", hide = true)]
    pub ipc_endpoint: Option<PathBuf>,

    /// Interface language.
    #[arg(long, global = true, value_parser = parse_locale)]
    pub locale: Option<Locale>,

    /// Placement anchor for the HUD pill.
    #[arg(long, global = true, value_parser = parse_enum::<HudAnchor>)]
    pub hud_anchor: Option<HudAnchor>,

    /// Visual style of the HUD pill.
    #[arg(long, global = true, value_parser = parse_enum::<HudStyle>)]
    pub hud_style: Option<HudStyle>,

    /// Skinning preset for the HUD.
    #[arg(long, global = true)]
    pub skin: Option<SkinId>,

    /// Distance in pixels from the top of the display to the HUD pill.
    #[arg(long, global = true, value_name = "PX", default_value_t = overlay::DEFAULT_TOP_OFFSET)]
    pub hud_top_offset: u32,

    /// Override automatic HUD scaling (0.5 to 3.0).
    #[arg(long, global = true, value_name = "FACTOR", value_parser = hud_scale)]
    pub hud_scale: Option<f32>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Subcommand)]
pub enum Command {
    /// Run a task through the resident service.
    Run(RunArgs),
    /// Host or control the single local service.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Serve desktop tools over standard input and output.
    Mcp(McpArgs),
    /// List, replay, export or delete recorded sessions.
    History {
        #[command(subcommand)]
        action: HistoryAction,
    },
    /// Check desktop, audio, workers and model settings.
    Doctor(DoctorArgs),
    /// Measure capture and the selected models.
    Bench(BenchArgs),
    /// Open a Skydive CPR session through the local service.
    Skydive {
        #[command(subcommand)]
        action: SkydiveAction,
    },
    /// Open the local web console on loopback.
    Console(ConsoleArgs),
    /// List, select, or toggle Human Takeover across local displays and remote CUA targets.
    Targets {
        #[command(subcommand)]
        action: TargetsAction,
    },
    /// Inspect or explicitly clear a latched global Emergency Stop on the resident service.
    Estop {
        #[command(subcommand)]
        action: cua_cli::EstopAction,
    },
    /// Capture a PNG screenshot (with optional high-DPI zoom, grid/som overlay, and a11y).
    Observe(ObserveArgs),
    /// Execute 1..128 deterministic mouse, keyboard, wait, or clipboard actions.
    Act(ActArgs),
    /// List, focus, restore, or pin visible local desktop windows.
    Windows {
        #[command(subcommand)]
        action: WindowsAction,
    },
    /// Delegate and control bounded Kiki Dive Operator tasks.
    Operator {
        /// Do not auto-launch the resident daemon when it is offline.
        #[arg(long, global = true)]
        no_auto_launch: bool,
        #[command(subcommand)]
        action: OperatorAction,
    },
}

#[derive(Clone, Subcommand)]
pub enum OperatorAction {
    /// Submit a JSON OperatorTaskContract (v1) or OperatorRunRequest envelope (v2) from a UTF-8 file or stdin (`-` / `--stdin`).
    Run {
        /// Path to the UTF-8 contract/envelope JSON file, or `-` to read from stdin.
        #[arg(long, value_name = "PATH|-")]
        task: Option<String>,
        /// Read UTF-8 contract or Operator v2 run envelope JSON from stdin (equivalent to `--task -`).
        #[arg(long)]
        stdin: bool,
        /// Optional pre-allocated UUID for recovery across disconnects.
        #[arg(long, value_name = "UUID")]
        task_id: Option<Uuid>,
        /// Return immediately with an ack/TaskView handle instead of waiting for terminal receipt.
        #[arg(long)]
        detach: bool,
    },
    /// Execute any Operator v2 control op (`discover|list|status|inspect|artifact|wait|cancel`) from JSON stdin or file.
    Control {
        /// Read UTF-8 OperatorControlV2 JSON from stdin.
        #[arg(long)]
        stdin: bool,
        /// Optional path to a UTF-8 OperatorControlV2 JSON file, or `-` to read from stdin.
        #[arg(long, value_name = "PATH|-")]
        input: Option<String>,
    },
    /// Query progress events, session state, active sessions (`--active`), or receipt for an Operator task.
    Status {
        /// Task UUID returned by `operator run` (optional when `--active`, `--session-id`, or `--submission-id` is set).
        task_id: Option<Uuid>,
        /// List all active (running / paused_human / awaiting_input) Operator sessions for plugin state recovery.
        #[arg(long)]
        active: bool,
        /// Optional logical Operator v2 session UUID.
        #[arg(long, value_name = "UUID")]
        session_id: Option<Uuid>,
        /// Optional submission UUID to query delivery/idempotency status.
        #[arg(long, value_name = "UUID")]
        submission_id: Option<Uuid>,
        /// Return events with `seq > after_seq`.
        #[arg(long, default_value_t = 0)]
        after_seq: u64,
        /// Maximum number of events per page.
        #[arg(long)]
        limit: Option<usize>,
        /// Stream NDJSON TaskView updates until finished (mutually exclusive with --json).
        #[arg(long)]
        follow: bool,
    },
    /// Send an in-scope steering correction to a running Operator task.
    Steer {
        /// Task UUID returned by `operator run`.
        task_id: Uuid,
        /// Non-empty steering text.
        #[arg(long)]
        text: String,
        /// Optional idempotency UUID for this steer submission.
        #[arg(long, value_name = "UUID")]
        submission_id: Option<Uuid>,
    },
    /// Request graceful cancellation of a running Operator task.
    Cancel {
        /// Task UUID returned by `operator run`.
        task_id: Uuid,
    },
    /// List recent Operator v2 sessions.
    List {
        /// Only return currently active sessions.
        #[arg(long)]
        active_only: bool,
        /// Pagination cursor from a previous list response.
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum entries per page.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Discover available engines, models, targets, software tools, or v2 schema topics.
    Discover {
        /// Drill-down scope (summary|models|targets|tools|schema).
        #[arg(long, default_value = "summary")]
        scope: String,
        /// Optional schema topic when `--scope schema`.
        #[arg(long)]
        topic: Option<String>,
        /// Optional engine filter (auto|byok|skydive).
        #[arg(long)]
        engine: Option<String>,
        /// Optional provider filter (also required when `--refresh` is set).
        #[arg(long)]
        provider: Option<String>,
        /// Optional target filter.
        #[arg(long)]
        target: Option<String>,
        /// Actively probe one configured BYOK provider's live `/models` endpoint.
        #[arg(long)]
        refresh: bool,
        /// Pagination cursor from a previous discover response.
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum entries per page.
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Clone, clap::Args)]
pub struct RunArgs {
    /// Start with this command.
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Do not open HUD surfaces for the read-only replay evidence.
    #[arg(long)]
    pub headless: bool,
    /// Override single-run reasoning effort (off|none|xlow|low|medium|high|xhigh|2xhigh|3xhigh|max) without modifying config.toml.
    #[arg(long, value_name = "VALUE")]
    pub reasoning_effort: Option<String>,
    /// Override single-run brain provider id without modifying config.toml.
    #[arg(long, value_name = "ID")]
    pub provider: Option<String>,
    /// Override single-run brain model name without modifying config.toml.
    #[arg(long, value_name = "NAME")]
    pub model: Option<String>,
    /// Override single-run sampling temperature (0.0..=2.0; omitted by default and stripped when thinking is enabled).
    #[arg(long, value_name = "FLOAT")]
    pub temperature: Option<f64>,
    /// Override single-run output token limit (`max_tokens` on DeepSeek Chat; omitted by default).
    #[arg(long = "max-tokens", value_name = "TOKENS")]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Subcommand)]
pub enum DaemonAction {
    /// Run the service in the foreground.
    Run {
        /// Hide the on-screen HUD.
        #[arg(long)]
        headless: bool,
    },
    /// Start the service in the background.
    Start {
        /// Run the background service in headless mode (default; accepted for compatibility).
        #[arg(long)]
        headless: bool,
    },
    /// Ask the running service to shut down.
    Stop,
    /// Show whether the service is running.
    Status,
    /// Show recent service log lines.
    Logs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum McpClientFormat {
    /// Universal `mcpServers` JSON (compatible with Claude Code `.mcp.json` and Cursor `.cursor/mcp.json`).
    #[default]
    Generic,
    /// Claude Code `.mcp.json` (`mcpServers` stdio JSON).
    Claude,
    /// Cursor `.cursor/mcp.json` (`mcpServers` stdio JSON).
    Cursor,
    /// OpenAI Codex `~/.codex/config.toml` (`[mcp_servers.kiki-dive]` TOML).
    Codex,
}

#[derive(Clone, clap::Args)]
pub struct McpArgs {
    /// Print a local stdio server configuration and exit.
    #[arg(long)]
    pub print_config: bool,
    /// Target MCP client format for `--print-config`.
    #[arg(long, value_enum, default_value_t = McpClientFormat::Generic)]
    pub client: McpClientFormat,
    /// Start the resident daemon in headless mode when auto-launching.
    #[arg(long)]
    pub headless: bool,
    /// Attach only to an already-running resident daemon; fail with service_unavailable if offline.
    #[arg(long)]
    pub no_auto_launch: bool,
}

#[derive(Clone, clap::Args)]
pub struct DoctorArgs {
    /// Request an authenticated realtime handshake instead of the public probe.
    #[arg(long)]
    pub auth: bool,
    /// Check inactive providers, audio tools and local GPU workers too.
    #[arg(long)]
    pub all_routes: bool,
    /// Skip creating/presenting the HUD overlay window during diagnostics (windowless CLI check).
    #[arg(long)]
    pub no_hud: bool,
}

#[derive(Clone, clap::Args)]
pub struct BenchArgs {
    /// Directory for the benchmark reports.
    #[arg(long, value_name = "DIR")]
    pub output: PathBuf,
    /// Include OS-GUI-20. This moves the pointer and draws on the desktop.
    #[arg(long)]
    pub gui: bool,
}

#[derive(Clone, Subcommand)]
pub enum HistoryAction {
    /// List recorded sessions.
    List {
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// Replay a recorded session read-only.
    Replay {
        /// Session identifier. Defaults to the most recent spatial trace.
        #[arg(long)]
        session_id: Option<Uuid>,
        /// Replay the record with this exact timestamp (milliseconds).
        #[arg(long)]
        timestamp_ms: Option<u64>,
        /// Frame the replayed trace came from.
        #[arg(long)]
        frame_id: Option<u64>,
    },
    /// Export recorded history as JSON.
    Export {
        #[arg(long, default_value_t = 7)]
        days: usize,
        /// Write JSON to this file instead of standard output.
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Delete recorded history for one session.
    Delete {
        #[arg(long)]
        session_id: Uuid,
        /// Delete only the record with this exact timestamp (milliseconds).
        #[arg(long)]
        timestamp_ms: Option<u64>,
        /// Confirm deletion.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Subcommand)]
pub enum SkydiveAction {
    /// Show the Skydive client and local service status.
    Status,
    /// Query the CPR account usage snapshot (or the local model usage ledger).
    Usage {
        /// CPR gateway base URL (defaults to [ui.skydive_gateway].base_url or built-in default).
        #[arg(long)]
        endpoint: Option<String>,
        /// Read the local model usage ledger instead of the CPR usage endpoint.
        #[arg(long)]
        local_ledger: bool,
        /// Number of days when reading the local model usage ledger.
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// Resolve the primary TBO selection.
    Tbo {
        /// CPR gateway base URL (defaults to [ui.skydive_gateway].base_url or built-in default).
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Submit feedback through the CPR feedback endpoint.
    Feedback {
        /// CPR gateway base URL (defaults to [ui.skydive_gateway].base_url or built-in default).
        #[arg(long)]
        endpoint: Option<String>,
        /// Feedback cause.
        #[arg(long, value_parser = parse_feedback_cause)]
        cause: FeedbackCause,
        /// Feedback description text.
        #[arg(long, value_name = "TEXT")]
        description: String,
        /// Optional Skydive session identifier to attach.
        #[arg(long, value_name = "ID")]
        session_id: Option<String>,
        /// Share the account email with the feedback.
        #[arg(long)]
        share_email: bool,
    },
    /// Open a CPR Skydive session through the local service.
    Connect {
        /// CPR gateway base URL (defaults to config / built-in gateway).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional WebRTC media path override (`direct` or `cpr_relay`).
        /// Omit to use the gateway's default media mode without sending a custom header.
        #[arg(long, value_parser = parse_media_mode)]
        media_mode: Option<String>,
        /// Skydive model id (defaults to the configured model).
        #[arg(long)]
        model: Option<String>,
        /// Optional prompt sent with the bootstrap request.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Do not open HUD surfaces (fail-closed confirmation, no drawing).
        #[arg(long)]
        headless: bool,
        /// Path for the SQLite Skydive state store.
        #[arg(long, value_name = "SQLITE")]
        state_db: Option<PathBuf>,
        /// Enable the primary TBO dot lookup during bootstrap.
        #[arg(long)]
        primary_dot: bool,
        /// Record redacted session trace JSONL (+ sibling manifest.json) to this path.
        #[arg(long, value_name = "JSONL")]
        record_trace: Option<PathBuf>,
        /// Optional session timeout in seconds.
        #[arg(long, value_name = "SECS")]
        timeout_secs: Option<u64>,
        /// Maximum encoded video frame width in pixels (even, defaults to config).
        #[arg(long)]
        width: Option<u32>,
        /// Maximum encoded video frame height in pixels (even, defaults to config).
        #[arg(long)]
        height: Option<u32>,
        /// Target video streaming FPS (1..=30, defaults to config).
        #[arg(long)]
        fps: Option<u32>,
        /// Target H.264 video bitrate in bits per second (defaults to config).
        #[arg(long)]
        bitrate: Option<u32>,
        /// H.264 GOP intra-frame period in frames (defaults to config).
        #[arg(long)]
        gop: Option<u32>,
        /// Optional JSON file describing a composable multi-surface mosaic plan.
        #[arg(long, value_name = "JSON")]
        surface_plan: Option<PathBuf>,
        /// Optional inline surface list shorthand (e.g. `display:primary,phone:auto,camera:test:desk`).
        #[arg(long, value_name = "SPEC")]
        surfaces: Option<String>,
    },
    /// Replay a recorded redacted Skydive JSONL trace offline (zero network/API calls).
    Replay {
        /// Path to the recorded JSONL trace file.
        #[arg(value_name = "TRACE_JSONL")]
        trace: PathBuf,
        /// Parse and plan commands without touching the local E1 daemon or desktop.
        #[arg(long)]
        dry_run: bool,
        /// Run without opening HUD surfaces.
        #[arg(long)]
        headless: bool,
        /// Skip real wait/sleep delays during replay.
        #[arg(long)]
        no_sleep: bool,
        /// Override source video frame width (defaults to live capture width or 1280).
        #[arg(long)]
        frame_width: Option<u32>,
        /// Override source video frame height (defaults to live capture height or 720).
        #[arg(long)]
        frame_height: Option<u32>,
    },
}

#[derive(Clone, clap::Args)]
pub struct ConsoleArgs {
    /// Loopback port for the local console.
    #[arg(long, default_value_t = CONSOLE_DEFAULT_PORT)]
    pub port: u16,
}

impl Cli {
    fn hud_options(&self, config: &AppConfig) -> HudOptions {
        let ui = &config.ui;
        HudOptions {
            top_offset: self.hud_top_offset,
            scale: self.hud_scale.or(ui.hud_scale),
            anchor: self.hud_anchor.unwrap_or(ui.hud_anchor),
            style: self.hud_style.unwrap_or(ui.hud_style),
            skin: self.skin.clone().unwrap_or_else(|| ui.skin.clone()),
            locale: self
                .locale
                .or_else(|| ui.locale.as_deref().and_then(Locale::from_tag))
                .unwrap_or_else(Locale::detect_system),
            monitor_id: config.control.monitor_id.clone(),
            feedback_only: false,
            initial_feedback: Some(ui.feedback.clone()),
        }
    }
}

/// Session controls and older v2 daemons only acknowledge acceptance.
fn ipc_endpoint(cli: &Cli) -> PathBuf {
    cli.ipc_endpoint
        .clone()
        .or_else(|| std::env::var_os("RUSTCUA_IPC_ENDPOINT").map(PathBuf::from))
        .unwrap_or_else(default_ipc_endpoint)
}

fn load_app_config_in_dir(
    cli: &Cli,
    config_dir: Option<&std::path::Path>,
) -> Result<AppConfig, Error> {
    let mut config = if let Some(file) = &cli.config {
        load_app_config_announced(file)?.config
    } else if let Some((readable, _)) =
        config_dir.and_then(deskdive::config::resolve_readable_config_toml)
    {
        load_app_config_announced(&readable)?.config
    } else {
        deskdive::config::legacy::normalize_v03(&RoutingConfig::interactive(false))?
    };
    if matches!(&cli.command, Command::Bench(_)) {
        config.routing.speech = RoleRoute::Named("disabled".into());
    }
    Ok(config)
}

/// Full configuration used by the service, tasks, diagnostics and benchmarks.
fn app_config(cli: &Cli) -> Result<AppConfig, Error> {
    let dir = default_config_dir();
    load_app_config_in_dir(cli, dir.as_deref())
}

/// Configuration plus resolved target path for management and service commands
/// within an explicit `config_dir` (used when `--config` is omitted).
fn management_app_config_in_dir(
    cli: &Cli,
    config_dir: Option<&std::path::Path>,
) -> Result<(PathBuf, AppConfig), Error> {
    if let Some(file) = &cli.config {
        let absolute = std::path::absolute(file)?;
        let app = load_app_config_announced(&absolute)?.config;
        return Ok((absolute, app));
    }
    let dir = config_dir.ok_or("Home directory unavailable")?;
    let path = dir.join(deskdive::config::PRIMARY_CONFIG_FILE_NAME);
    let app = load_app_config_in_dir(cli, Some(dir))?;
    Ok((path, app))
}

/// Configuration plus resolved path for management and service commands.
fn management_app_config(cli: &Cli) -> Result<(PathBuf, AppConfig), Error> {
    if cli.config.is_some() {
        return management_app_config_in_dir(cli, None);
    }
    let dir = default_config_dir();
    management_app_config_in_dir(cli, dir.as_deref())
}

/// Resolves the optional `config_path` override forwarded to [`SkydiveConnectCliOverrides`].
///
/// - When `--config <path>` was explicitly supplied on the CLI, forward the resolved absolute
///   path so SkyDive's phone runtime binds strictly to that profile directory without touching
///   the default directory.
/// - When `--config` was omitted, pass `None` so [`PhoneRuntimeHandle::attach_or_local_for_config`]
///   reuses [`deskdive::config::resolve_readable_config_toml`] (preferring `config.toml` and
///   falling back read-only to legacy `deskdive.toml` when `config.toml` does not exist yet),
///   instead of treating the management write target path as an existing read source.
fn resolve_skydive_connect_config_override(
    cli: &Cli,
    management_config_path: PathBuf,
) -> Option<PathBuf> {
    cli.config.as_ref().map(|_| management_config_path)
}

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

fn run_dir() -> io::Result<PathBuf> {
    Ok(default_config_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "run directory"))?
        .join("run"))
}

/// Start the one writable desktop owner that hosts the E1 service.
///
/// Only `rust-cua daemon run` reaches this function. Client commands attach to
/// the service instead of constructing their own desktop owner.
async fn launch_resident(
    app: AppConfig,
    hud: HudOptions,
    config_path: PathBuf,
    headless: bool,
    main_endpoint: &Path,
) -> Result<(DaemonServer, crate::resident_daemon::MountedDeviceIpc), Error> {
    crate::resident_daemon::launch_resident_with_host(
        app,
        hud,
        None,
        config_path,
        headless,
        false,
        crate::resident_daemon::Backends::default(),
        main_endpoint,
    )
    .await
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
        let line = line?;
        if lines.len() == 200 {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    Ok(lines.into_iter().collect())
}

fn open_private_log(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

struct LocalDaemonProcess {
    desktop_host: bool,
    config: Option<PathBuf>,
    ipc_endpoint: PathBuf,
    locale: Option<Locale>,
    hud_anchor: Option<HudAnchor>,
    hud_style: Option<HudStyle>,
    skin: Option<SkinId>,
    hud_top_offset: u32,
    hud_scale: Option<f32>,
    headless: bool,
}

impl LocalDaemonProcess {
    fn from_cli(cli: &Cli, headless: bool) -> Self {
        Self {
            desktop_host: cli.desktop_host,
            config: cli.config.clone(),
            ipc_endpoint: ipc_endpoint(cli),
            locale: cli.locale,
            hud_anchor: cli.hud_anchor,
            hud_style: cli.hud_style,
            skin: cli.skin.clone(),
            hud_top_offset: cli.hud_top_offset,
            hud_scale: cli.hud_scale,
            headless,
        }
    }

    fn command(&self, exe: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(exe);
        if self.desktop_host {
            command.arg("--cli");
        }
        if let Some(config) = &self.config {
            command.args(["--config"]).arg(config);
        }
        command.arg("--ipc-endpoint").arg(&self.ipc_endpoint);
        if let Some(locale) = self.locale {
            command.args(["--locale", locale.tag()]);
        }
        if let Some(anchor) = self.hud_anchor
            && let Ok(value) = serde_json::to_value(anchor)
            && let Some(text) = value.as_str()
        {
            command.args(["--hud-anchor", text]);
        }
        if let Some(style) = self.hud_style
            && let Ok(value) = serde_json::to_value(style)
            && let Some(text) = value.as_str()
        {
            command.args(["--hud-style", text]);
        }
        if let Some(skin) = &self.skin {
            command.args(["--skin", skin.as_str()]);
        }
        if self.hud_top_offset != overlay::DEFAULT_TOP_OFFSET {
            command.args(["--hud-top-offset", &self.hud_top_offset.to_string()]);
        }
        if let Some(scale) = self.hud_scale {
            command.args(["--hud-scale", &scale.to_string()]);
        }
        command.args(["daemon", "run"]);
        if self.headless {
            command.arg("--headless");
        }
        command
    }

    fn start(&self) -> io::Result<u32> {
        let mut command = self.command(&std::env::current_exe()?);
        let dir = run_dir()?;
        crate::resident_daemon::fs_ensure_private_dir(&dir)?;
        let log_path = dir.join("daemon.log");
        let log_out = open_private_log(&log_path)?;
        let log_err = log_out.try_clone()?;
        let log_start = log_out.metadata()?.len();
        command
            .stdin(std::process::Stdio::null())
            .stdout(log_out)
            .stderr(log_err);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            kikidive_shim::prevent_extra_stdio_inheritance()?;
            command.creation_flags(0x0800_0000 | 0x0000_0200);
        }
        let mut child = command.spawn()?;
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let probe_endpoint = self.ipc_endpoint.clone();
        let probe = std::thread::spawn(move || -> io::Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let client = LocalIpcClient::new(probe_endpoint);
            while std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    return Err(deskdive::cli::early_exit(status, &log_path, log_start));
                }
                if let Ok(IpcResponse::Status(status)) =
                    runtime.block_on(client.request(IpcRequest::Status))
                    && status.instance.as_ref().is_some_and(|meta| {
                        meta.pid == pid && meta.protocol_version == IPC_PROTOCOL_VERSION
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
}

fn daemon_start_lock_key(endpoint: &Path) -> std::ffi::OsString {
    #[cfg(windows)]
    {
        // Windows named pipes are case-insensitive and accept `/` or `\` separators.
        let normalized = endpoint
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        std::ffi::OsString::from(normalized)
    }
    #[cfg(not(windows))]
    {
        endpoint.as_os_str().to_os_string()
    }
}

fn daemon_start_lock_path_in_dir(dir: &Path, endpoint: &Path) -> io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    crate::resident_daemon::fs_ensure_private_dir(dir)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    daemon_start_lock_key(endpoint).hash(&mut hasher);
    Ok(dir.join(format!("daemon-start-{:016x}", hasher.finish())))
}

fn daemon_start_lock_path(endpoint: &Path) -> io::Result<PathBuf> {
    let dir = run_dir()?;
    daemon_start_lock_path_in_dir(&dir, endpoint)
}

/// Attach to the resident E1 service, starting it first when it is absent.
///
/// Both local launch and attach share this function. There is deliberately no
/// branch that constructs a separate writable desktop owner.
async fn ensure_e1_service(cli: &Cli, headless: bool) -> Result<IpcHost, Error> {
    let endpoint = ipc_endpoint(cli);
    let existing = IpcHost::attach(Arc::new(LocalIpcClient::new(endpoint.clone()))).await?;
    if let Some(host) = existing {
        match route_to_e1_service(true) {
            E1ClientRoute::AttachToResident => return Ok(host),
            E1ClientRoute::StartResidentThenAttach => {}
        }
    }
    // Serialize cold auto-launch across concurrent processes for the same IPC endpoint
    // so parallel CLI calls never race to spawn two resident daemons.
    let lock_target = daemon_start_lock_path(&endpoint)?;
    let _start_guard = tokio::task::spawn_blocking(move || {
        cua_contract::atomic_file::lock_path(&lock_target)
    })
    .await
    .map_err(|err| io::Error::other(format!("daemon start lock task failed: {err}")))??;
    if let Some(host) = IpcHost::attach(Arc::new(LocalIpcClient::new(endpoint.clone()))).await? {
        match route_to_e1_service(true) {
            E1ClientRoute::AttachToResident => return Ok(host),
            E1ClientRoute::StartResidentThenAttach => {}
        }
    }
    match route_to_e1_service(false) {
        E1ClientRoute::StartResidentThenAttach => {
            let process = LocalDaemonProcess::from_cli(cli, headless);
            tokio::task::spawn_blocking(move || process.start())
                .await
                .map_err(|err| io::Error::other(format!("daemon start task failed: {err}")))??;
        }
        E1ClientRoute::AttachToResident => {
            return Err("The local service did not answer the status probe".into());
        }
    }
    let host = IpcHost::attach(Arc::new(LocalIpcClient::new(endpoint))).await?;
    host.ok_or_else(|| {
        "The local service started but did not answer. Check `rust-cua daemon logs`.".into()
    })
}

/// Ensure the local E1 service is reachable, starting it only when requested
/// by an execution path that actually needs E1.
async fn ensure_e1_ready(cli: &Cli, headless: bool) -> Result<(), Error> {
    let endpoint = ipc_endpoint(cli);
    if crate::e1_client::E1Client::new(endpoint.clone())
        .status_full()
        .await
        .is_ok()
    {
        return Ok(());
    }
    ensure_e1_service(cli, headless).await?;
    crate::e1_client::E1Client::new(endpoint)
        .status_full()
        .await?;
    Ok(())
}

fn e1_ready_hook(cli: &Cli, headless: bool) -> skydive_cli::E1ReadyHook {
    let cli = cli.clone();
    Arc::new(move || {
        let cli = cli.clone();
        Box::pin(async move { ensure_e1_ready(&cli, headless).await })
    })
}

async fn resident_status(endpoint: &Path) -> Result<deskdive::daemon::DaemonStatus, Error> {
    match LocalIpcClient::new(endpoint.to_path_buf())
        .request(IpcRequest::Status)
        .await
    {
        Ok(IpcResponse::Status(status)) => Ok(status),
        Ok(IpcResponse::Error { code, message }) => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!("{code}: {message}"),
            true,
        ))),
        Ok(_) => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            "The local service returned an unexpected status response.",
            true,
        ))),
        Err(error) => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!("Could not read the resident service status: {error}"),
            true,
        ))),
    }
}

fn check_execution_mode_policy(
    resident_mode: deskdive::control::ExecutionMode,
    requested_mode: deskdive::control::ExecutionMode,
) -> Result<(), Error> {
    if resident_mode != requested_mode {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Blocked,
            "execution_mode_conflict",
            format!(
                "The running rust-cua service is in execution_mode='{resident_mode:?}', which conflicts with requested execution_mode='{requested_mode:?}'. Start a matching daemon or align your config."
            ),
            true,
        )));
    }
    Ok(())
}

fn render_mcp_config(
    exe_path: &Path,
    cli: &Cli,
    args: &McpArgs,
) -> Result<String, Error> {
    let clean_exe = crate::resident_daemon::clean_host_path_string(exe_path);
    let mut mcp_args = Vec::new();
    if cli.desktop_host {
        mcp_args.push("--cli".to_owned());
    }
    mcp_args.push("mcp".to_owned());
    if let Some(file) = &cli.config {
        let abs = std::path::absolute(file)?;
        mcp_args.push("--config".to_owned());
        mcp_args.push(crate::resident_daemon::clean_host_path_string(&abs));
    }
    if let Some(ep) = &cli.ipc_endpoint {
        mcp_args.push("--ipc-endpoint".to_owned());
        mcp_args.push(ep.to_string_lossy().into_owned());
    }
    if args.headless {
        mcp_args.push("--headless".to_owned());
    }
    if args.no_auto_launch {
        mcp_args.push("--no-auto-launch".to_owned());
    }
    match args.client {
        McpClientFormat::Generic | McpClientFormat::Claude | McpClientFormat::Cursor => {
            let config = json!({
                "mcpServers": {
                    "kiki-dive": {
                        "type": "stdio",
                        "command": clean_exe,
                        "args": mcp_args,
                    }
                }
            });
            Ok(format!("{}\n", serde_json::to_string_pretty(&config)?))
        }
        McpClientFormat::Codex => {
            let cmd_toml = serde_json::to_string(&clean_exe)?;
            let args_toml = serde_json::to_string(&mcp_args)?;
            Ok(format!(
                "[mcp_servers.kiki-dive]\ncommand = {cmd_toml}\nargs = {args_toml}\n"
            ))
        }
    }
}

fn print_mcp_config(mut cli: Cli, args: &McpArgs) -> Result<(), Error> {
    let exe = std::env::current_exe()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let shim = std::env::var_os("KIKIDIVE_SHIM_EXE")
        .filter(|_| cli.desktop_host)
        .and_then(|path| PathBuf::from(path).canonicalize().ok())
        .filter(|path| path.parent() == exe.parent() && *path != exe && path.is_file())
        .filter(|path| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(windows)]
            {
                path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            }
        });
    cli.desktop_host &= shim.is_none();
    let rendered = render_mcp_config(shim.as_deref().unwrap_or(&exe), &cli, args)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(rendered.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn open_ledger() -> Result<JsonlLedger, Error> {
    let root = default_config_dir().ok_or("Home directory unavailable")?;
    Ok(JsonlLedger::new(root.join("telemetry"))?)
}

fn pending_state_name(state: ReplayPendingState) -> &'static str {
    match state {
        ReplayPendingState::None => "none",
        ReplayPendingState::AwaitingConfirmation => "awaiting_confirmation",
        ReplayPendingState::InFlightUnknown => "in_flight_unknown",
        ReplayPendingState::Interrupted => "interrupted",
    }
}

fn print_replay_outcome(json_output: bool, outcome: &ReplayOutcome) -> Result<(), Error> {
    if json_output {
        let mut out = io::stdout().lock();
        serde_json::to_writer(&mut out, outcome)?;
        writeln!(out)?;
        return Ok(());
    }
    let metadata = outcome.plan.metadata();
    println!("session_id                          {}", metadata.session_id);
    println!(
        "frame_id                            {}",
        metadata
            .frame_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    );
    println!("delivered_prefix                    {}", metadata.delivered_prefix);
    println!(
        "pending_state                       {}",
        pending_state_name(metadata.pending_state)
    );
    println!("steps                               {}", metadata.step_count());
    println!(
        "write_authority_granted             {}",
        outcome.plan.write_authority_granted()
    );
    println!(
        "requires_fresh_observation_to_continue {}",
        outcome.plan.requires_fresh_observation_to_continue()
    );
    println!("input_writes                        {}", outcome.input_writes);
    println!("completed                           {}", outcome.completed);
    println!("elapsed_ms                          {}", outcome.elapsed_ms);
    println!(
        "replay_source_frame_id              {}",
        outcome
            .guard
            .replay_source_frame_id()
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    );
    Ok(())
}

async fn probe_session_state(cli: &Cli) -> Result<SessionState, Error> {
    let ipc = LocalIpcClient::new(ipc_endpoint(cli));
    match ipc.request(IpcRequest::Status).await {
        Ok(IpcResponse::Status(status)) => Ok(status.session.state),
        Ok(IpcResponse::Error { code, message }) => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!("{code}: {message}"),
            true,
        ))),
        Ok(_) => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            "The local service returned an unexpected status response.",
            true,
        ))),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(SessionState::Ready)
        }
        Err(error) => Err(error.into()),
    }
}

async fn run_history_replay(cli: &Cli, args: HistoryReplayArgs) -> Result<(), Error> {
    let ledger = open_ledger()?;
    let session_id = match args.session_id {
        Some(id) => id,
        None => ledger
            .latest_history_session(7)?
            .ok_or(ReplayError::HistoryNotFound)?,
    };
    let state = probe_session_state(cli).await?;
    let (_, app) = management_app_config(cli)?;
    let overlay_backend: Arc<dyn Overlay> =
        overlay::platform_overlay_with_options(cli.hud_options(&app))?;
    let request = ReplayRequest::new(session_id)
        .at_timestamp(args.timestamp_ms)
        .from_frame(args.frame_id);
    let cancel = ReplayCancel::new();
    let work = handle_replay_history_with_cancel(
        &ledger,
        &overlay_backend,
        state,
        request,
        Some(&cancel),
    );
    tokio::pin!(work);
    let outcome = tokio::select! {
        result = &mut work => result?,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            overlay_backend.cancel_visual_replay();
            cancel.cancel();
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut work).await {
                Ok(result) => result?,
                Err(_) => return Err(interrupted()),
            }
        }
    };
    let dir = run_dir()?;
    save_replay_guard(&dir, &outcome.guard).map_err(|error| -> Error {
        Box::new(CodedError::with_detail(
            ExitStatusCode::Runtime,
            "runtime",
            format!("Could not persist the replay guard: {error}"),
            true,
        ))
    })?;
    print_replay_outcome(cli.json, &outcome)
}

struct HistoryReplayArgs {
    session_id: Option<Uuid>,
    timestamp_ms: Option<u64>,
    frame_id: Option<u64>,
}

fn run_history_list(cli: &Cli, days: usize) -> Result<(), Error> {
    let ledger = open_ledger()?;
    let records = ledger.history_records(days)?;
    if cli.json {
        let rows: Vec<serde_json::Value> = records
            .iter()
            .map(|record| {
                json!({
                    "timestamp_ms": record.timestamp_ms,
                    "session_id": record.session_id,
                    "generation_id": record.generation_id,
                    "turn_id": record.turn_id,
                    "state": record.state,
                    "elapsed_ms": record.elapsed_ms,
                    "steps": record.steps.steps().len(),
                    "delivered_prefix": delivered_prefix_for(record.steps.steps()),
                })
            })
            .collect();
        print_result_localized(&json!({"days": days, "sessions": rows}), true, Locale::En)?;
    } else if records.is_empty() {
        println!("No recorded sessions in the last {days} day(s).");
    } else {
        for record in &records {
            let state = serde_json::to_value(record.state)?
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            println!(
                "{}  {}  {}  {} step(s)  {} ms",
                record.timestamp_ms,
                record.session_id,
                state,
                record.steps.steps().len(),
                record.elapsed_ms
            );
        }
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing parent directory"))?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid file name"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temporary = parent.join(format!(".{name}.tmp-{}-{stamp}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn run_history_export(cli: &Cli, days: usize, output: Option<&Path>) -> Result<(), Error> {
    let ledger = open_ledger()?;
    let records = ledger.history_records(days)?;
    let mut bytes = serde_json::to_vec_pretty(&records)?;
    bytes.push(b'\n');
    match output {
        Some(path) => {
            write_private_file(path, &bytes)?;
            print_result_localized(
                &json!({"exported": records.len(), "path": path}),
                cli.json,
                Locale::En,
            )?;
        }
        None => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(&bytes)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn delete_history_records(
    ledger: &JsonlLedger,
    session_id: Uuid,
    timestamp_ms: Option<u64>,
) -> Result<usize, Error> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(ledger.base_dir())? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(day) = name
            .strip_prefix("history-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if day.len() != 10 {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_file() && !file_type.is_symlink() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    let mut removed = 0usize;
    for path in paths {
        let content = std::fs::read_to_string(&path)?;
        let mut kept = String::new();
        let mut file_removed = 0usize;
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let matches = serde_json::from_str::<HistoryRecord>(line).is_ok_and(|record| {
                record.session_id == session_id
                    && timestamp_ms.is_none_or(|timestamp| timestamp == record.timestamp_ms)
            });
            if matches {
                file_removed += 1;
            } else {
                kept.push_str(line);
                kept.push('\n');
            }
        }
        if file_removed == 0 {
            continue;
        }
        removed += file_removed;
        if kept.is_empty() {
            std::fs::remove_file(&path)?;
        } else {
            write_private_file(&path, kept.as_bytes())?;
        }
    }
    Ok(removed)
}

fn run_history_delete(
    cli: &Cli,
    session_id: Uuid,
    timestamp_ms: Option<u64>,
    confirmed: bool,
) -> Result<(), Error> {
    if !confirmed {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Usage,
            "usage",
            "Pass --yes to delete recorded history.",
            true,
        )));
    }
    let ledger = open_ledger()?;
    let removed = delete_history_records(&ledger, session_id, timestamp_ms)?;
    print_result_localized(
        &json!({"deleted": removed, "session_id": session_id}),
        cli.json,
        output_locale(cli),
    )?;
    Ok(())
}

fn service_status_json(status: crate::e1_client::E1StatusSnapshot) -> serde_json::Value {
    let crate::e1_client::E1StatusSnapshot {
        session,
        instance,
        route,
        ..
    } = status;
    let active_route = route.and_then(|route| {
        let provider = route.provider?;
        Some(match route.model {
            Some(model) => format!("{provider}/{model}"),
            None => provider,
        })
    });
    json!({
        "reachable": true,
        "state": session.state,
        "instance": instance,
        "active_route": active_route,
    })
}

async fn run_skydive(cli: &Cli, action: SkydiveAction) -> Result<(), Error> {
    match action {
        SkydiveAction::Status => {
            let app = app_config(cli)?;
            let (default_endpoint, credential_env) =
                skydive_cli::resolve_skydive_endpoint_and_key_env(&app, None);
            let service = match crate::e1_client::E1Client::new(ipc_endpoint(cli))
                .status_full()
                .await
            {
                Ok(status) => service_status_json(status),
                Err(_) => json!({"reachable": false}),
            };
            let reachable = service
                .get("reachable")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let credential_present =
                skydive_cli::skydive_credential_with_env(Some(&credential_env)).is_ok();
            let value = json!({
                "client_module": SKYDIVE_CLIENT_MODULE,
                "client_available": true,
                "worker_bootstrap_arg": cua_brain::skydive::transport::native_worker::WORKER_BOOTSTRAP_ARG,
                "credential_env": credential_env,
                "credential_present": credential_present,
                "media_modes": ["direct", "cpr_relay"],
                "default_endpoint": default_endpoint,
                "service": service,
            });
            if cli.json {
                print_result_localized(&value, true, Locale::En)?;
            } else {
                println!("client_module      {SKYDIVE_CLIENT_MODULE}");
                println!("client_available   true");
                println!("credential_env     {credential_env}");
                println!(
                    "credential_present {}",
                    if credential_present { "yes" } else { "no" }
                );
                println!("media_modes        direct, cpr_relay");
                println!("default_endpoint   {default_endpoint}");
                println!(
                    "service            {}",
                    if reachable { "reachable" } else { "not running" }
                );
            }
            Ok(())
        }
        SkydiveAction::Usage {
            endpoint,
            local_ledger,
            days,
        } => {
            if local_ledger {
                let ledger = open_ledger()?;
                let summary: UsageSummary = ledger.usage_summary(days)?;
                let value = json!({"days": days, "usage": summary});
                print_result_localized(&value, cli.json, output_locale(cli))?;
                return Ok(());
            }
            let (_, app) = management_app_config(cli)?;
            let (resolved_endpoint, key_env) =
                skydive_cli::resolve_skydive_endpoint_and_key_env(&app, endpoint.as_deref());
            let usage =
                skydive_cli::fetch_wham_usage_with_key_env(&resolved_endpoint, Some(&key_env))
                    .await?;
            if cli.json {
                print_result_localized(
                    &json!({"endpoint": resolved_endpoint, "usage": usage}),
                    true,
                    Locale::En,
                )?;
            } else {
                println!("source             cpr_usage");
                println!("endpoint           {resolved_endpoint}");
                if let Some(account_id) = &usage.account_id {
                    println!("account_id         {account_id}");
                }
                if let Some(reached) = usage.rate_limit_reached {
                    println!("rate_limit_reached {reached}");
                }
                if let Some(reset_at) = usage.reset_at {
                    println!("reset_at           {reset_at}");
                }
            }
            Ok(())
        }
        SkydiveAction::Tbo { endpoint } => {
            let (_, app) = management_app_config(cli)?;
            let (resolved_endpoint, key_env) =
                skydive_cli::resolve_skydive_endpoint_and_key_env(&app, endpoint.as_deref());
            let primary =
                skydive_cli::fetch_primary_dot_with_key_env(&resolved_endpoint, Some(&key_env))
                    .await?;
            if cli.json {
                print_result_localized(&json!({"primary_dot": primary}), true, Locale::En)?;
            } else if primary.available {
                println!("Primary TBO selection available");
                if let Some(aeon_id) = &primary.aeon_id {
                    println!("aeon_id            {aeon_id}");
                }
                if let Some(thread_id) = &primary.thread_id {
                    println!("thread_id          {thread_id}");
                }
                if let Some(generation) = primary.generation {
                    println!("generation         {generation}");
                }
                if let Some(selected_at) = primary.selected_at {
                    println!("selected_at        {selected_at}");
                }
            } else {
                println!("Primary TBO selection not available");
            }
            Ok(())
        }
        SkydiveAction::Feedback {
            endpoint,
            cause,
            description,
            session_id,
            share_email,
        } => {
            let (_, app) = management_app_config(cli)?;
            let (resolved_endpoint, key_env) =
                skydive_cli::resolve_skydive_endpoint_and_key_env(&app, endpoint.as_deref());
            let receipt = skydive_cli::submit_feedback_with_key_env(
                &resolved_endpoint,
                Some(&key_env),
                cause,
                &description,
                share_email,
                session_id.as_deref(),
            )
            .await?;
            if cli.json {
                print_result_localized(
                    &json!({"submitted": receipt.submitted, "status": receipt.status}),
                    true,
                    Locale::En,
                )?;
            } else {
                println!("submitted      {}", receipt.submitted);
                if let Some(status) = &receipt.status {
                    println!("status         {status}");
                }
            }
            Ok(())
        }
        SkydiveAction::Connect {
            endpoint,
            media_mode,
            model,
            prompt,
            headless,
            state_db,
            primary_dot,
            record_trace,
            timeout_secs,
            width,
            height,
            fps,
            bitrate,
            gop,
            surface_plan,
            surfaces,
        } => {
            let (config_path, app) = management_app_config(cli)?;
            let runtime = skydive_cli::build_production_runtime(
                &app,
                ipc_endpoint(cli),
                SkydiveConnectCliOverrides {
                    config_path: resolve_skydive_connect_config_override(cli, config_path),
                    endpoint,
                    media_mode,
                    model,
                    prompt,
                    headless,
                    state_db,
                    primary_dot,
                    record_trace,
                    timeout_secs,
                    width,
                    height,
                    fps,
                    bitrate,
                    gop,
                    surface_plan,
                    surfaces,
                    ..SkydiveConnectCliOverrides::default()
                },
            )
            .await?;
            // Only prepare local E1 when the session actually uses the local desktop.
            let needs_e1 = runtime
                .surface_plan
                .as_ref()
                .map_or(runtime.desktop_input_enabled, |plan| {
                    plan.includes_local_desktop() && runtime.desktop_input_enabled
                });
            let e1_ready = needs_e1.then(|| e1_ready_hook(cli, runtime.connect.headless));
            let summary = skydive_cli::run_connect_with_runtime_with_e1_ready(runtime, e1_ready).await?;
            match serde_json::to_value(&summary) {
                Ok(value) if cli.json => print_result_localized(&value, true, Locale::En)?,
                _ => {
                    println!("session_id           {}", summary.session_id);
                    println!("http_status          {}", summary.http_status);
                    println!("media_mode           {}", summary.media_mode);
                    println!("echoed_media_mode    {}", summary.echoed_media_mode.as_deref().unwrap_or("-"));
                    println!("commands_succeeded   {}", summary.commands_succeeded);
                    println!("commands_failed      {}", summary.commands_failed);
                    println!("commands_skipped     {}", summary.commands_skipped);
                    println!("frames_pushed        {}", summary.frames_pushed);
                    println!(
                        "video                {}x{} @ {} fps",
                        summary.video_width, summary.video_height, summary.video_fps
                    );
                    println!("close_reason         {}", summary.close_reason);
                    for notice in &summary.notices {
                        println!("notice               {notice}");
                    }
                    if let Some(trace_path) = &summary.trace_path {
                        println!("trace_path           {trace_path}");
                    }
                    if let Some(manifest_path) = &summary.manifest_path {
                        println!("manifest_path        {manifest_path}");
                    }
                }
            }
            Ok(())
        }
        SkydiveAction::Replay {
            trace,
            dry_run,
            headless,
            no_sleep,
            frame_width,
            frame_height,
        } => {
            let summary = skydive_cli::run_replay(SkydiveReplayOptions {
                trace_path: trace,
                ipc_endpoint: ipc_endpoint(cli),
                dry_run,
                headless,
                no_sleep,
                frame_width,
                frame_height,
            })
            .await?;
            match serde_json::to_value(&summary) {
                Ok(value) if cli.json => print_result_localized(&value, true, Locale::En)?,
                _ => {
                    println!("lines_total              {}", summary.lines_total);
                    println!("inbound_events_loaded    {}", summary.inbound_events_loaded);
                    println!("inbound_events_replayed  {}", summary.inbound_events_replayed);
                    println!("command_batches          {}", summary.command_batches);
                    println!("commands_succeeded       {}", summary.commands_succeeded);
                    println!("commands_failed          {}", summary.commands_failed);
                    println!("commands_skipped         {}", summary.commands_skipped);
                    println!("commands_interrupted     {}", summary.commands_interrupted);
                    println!("unknown_events_ignored   {}", summary.unknown_events_ignored);
                }
            }
            Ok(())
        }
    }
}

async fn run_console(cli: &Cli, port: u16) -> Result<(), Error> {
    // The opt-in loopback console module (`rust_cua::console`) owns all HTTP
    // handling and Host/Origin validation. Only this explicit subcommand may
    // start it; no daemon or client path opens a console listener.
    use cua_contract::{
        CoreIpcRequest, CoreIpcResponse, OverlaySessionState, RuntimeEventPayload,
    };
    use crate::console::{
        ConsoleConfig, ConsoleState, ConsoleStatus, RuntimeEventHub, start_console_if_enabled,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    let endpoint = ipc_endpoint(cli);
    let external_token = std::env::var("RUSTCUA_CONSOLE_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let generated = external_token.is_none();
    let token = external_token.unwrap_or_else(|| format!("rc-{}", Uuid::new_v4().simple()));
    let config = ConsoleConfig::enabled_on_loopback(port, token.clone());
    let status_slot = Arc::new(std::sync::Mutex::new(ConsoleStatus::new("starting")));
    let runtime_hub = RuntimeEventHub::default();
    let readonly_sessions = crate::console::ReadOnlySessionAuth::new();
    let stop = Arc::new(AtomicBool::new(false));
    let status_source = Arc::clone(&status_slot);
    let stop_trigger = Arc::clone(&stop);
    let stop_endpoint = endpoint.clone();
    let stop_hub = runtime_hub.clone();
    let stop_sessions = readonly_sessions.clone();
    let status_sessions = readonly_sessions.clone();
    let relay_sessions = readonly_sessions.clone();
    let state = ConsoleState::with_runtime_events_and_auth(
        move || {
            status_source
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        },
        move || -> crate::console::ConsoleStopFuture {
            let endpoint = stop_endpoint.clone();
            let stop_trigger = Arc::clone(&stop_trigger);
            let stop_hub = stop_hub.clone();
            let stop_sessions = stop_sessions.clone();
            Box::pin(async move {
                let client = CoreLocalIpcClient::new(endpoint);
                match client.request(CoreIpcRequest::Stop).await {
                    Ok(CoreIpcResponse::Stopped(report)) => {
                        if report.cleanup_confirmed && report.cleanup_error.is_none() {
                            stop_trigger.store(true, Ordering::SeqCst);
                            stop_sessions.revoke_all();
                            let _ = stop_hub.publish(
                                "local-console",
                                None,
                                RuntimeEventPayload::SessionState {
                                    state: OverlaySessionState::Stopped,
                                    reason: Some("急停已确认并松开键鼠".to_owned()),
                                },
                            );
                            Ok(())
                        } else {
                            Err(report.cleanup_error.unwrap_or_else(|| {
                                "E1 stop did not confirm input cleanup.".to_owned()
                            }))
                        }
                    }
                    Ok(CoreIpcResponse::Error { code, message }) => {
                        Err(format!("E1 stop rejected ({code}): {message}"))
                    }
                    Ok(_) => Err("E1 returned an unexpected stop response.".to_owned()),
                    Err(error) => Err(format!("Could not reach E1: {error}")),
                }
            })
        },
        runtime_hub.clone(),
        readonly_sessions,
    );
    let handle = start_console_if_enabled(config, state)
        .await
        .map_err(|error| -> Error {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "console_unavailable",
                error.to_string(),
                true,
            ))
        })?
        .ok_or_else(|| -> Error {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "console_unavailable",
                "The console was not enabled.",
                true,
            ))
        })?;
    let bound = handle.local_addr();
    let runtime_ws_url = handle.runtime_ws_url();
    let mut announcement = json!({
        "enabled": true,
        "url": format!("http://{bound}"),
        "runtime_ws_url": runtime_ws_url,
        "port": bound.port(),
        "token_source": if generated { "generated" } else { "env" },
    });
    if generated {
        announcement["token"] = json!(token);
    }
    if cli.json {
        print_result_localized(&announcement, true, Locale::En)?;
    } else {
        println!("Console listening on http://{bound}");
        println!("Runtime events WS on {runtime_ws_url}");
        if bound.port() != port {
            println!("Requested port {port} was busy; bound to {}", bound.port());
        }
        if generated {
            println!("Authorization: Bearer {token}");
        } else {
            println!("Authorization: Bearer <from RUSTCUA_CONSOLE_TOKEN>");
        }
    }
    // The console only projects whitelisted status fields from the single service.
    let update_slot = Arc::clone(&status_slot);
    let status_endpoint = endpoint.clone();
    let status_hub = runtime_hub.clone();
    let status_task = tokio::spawn(async move {
        let session_file = default_config_dir().map(|dir| dir.join("run").join("skydive-session.json"));
        let mut last_published_state: Option<String> = None;
        loop {
            let ipc = LocalIpcClient::new(status_endpoint.clone());
            let skydive_connected = session_file.as_deref().is_some_and(std::path::Path::exists);
            let next = match ipc.request(IpcRequest::Status).await {
                Ok(IpcResponse::Status(status)) => ConsoleStatus {
                    state: serde_json::to_value(status.session.state)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".into()),
                    active_jobs: status.active_jobs,
                    permission_pending: status.permission_pending,
                    recording: status.recording.is_active(),
                    skydive_connected,
                },
                _ => ConsoleStatus::new("offline"),
            };
            if last_published_state.as_deref() != Some(next.state.as_str()) {
                let overlay_state = match next.state.as_str() {
                    "working" | "running" | "executing" => OverlaySessionState::Working,
                    "confirming" | "awaiting_confirmation" => OverlaySessionState::Confirming,
                    "paused" | "takeover" => OverlaySessionState::Takeover,
                    "stopped" | "terminated" => OverlaySessionState::Stopped,
                    _ => OverlaySessionState::Idle,
                };
                if overlay_state == OverlaySessionState::Stopped {
                    // External Core Stop / double-Esc / voice E-stop edge:
                    // revoke all readonly WS sessions immediately (empty window + 4001 Close + 401 reconnect).
                    status_sessions.revoke_all();
                }
                let _ = status_hub.publish(
                    "local-console",
                    None,
                    RuntimeEventPayload::SessionState {
                        state: overlay_state,
                        reason: Some(format!("status={}", next.state)),
                    },
                );
                last_published_state = Some(next.state.clone());
            }
            *update_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    });
    // Forward daemon single-writer `user.message` events into the console's
    // single-writer hub WITHOUT re-numbering `event.seq`, and immediately revoke
    // all readonly WS sessions upon observing a daemon `SessionState::Stopped` edge.
    let relay_endpoint = endpoint.clone();
    let relay_hub = runtime_hub.clone();
    let relay_task = tokio::spawn(async move {
        let ipc = LocalIpcClient::new(relay_endpoint);
        let mut connected_once = false;
        loop {
            match ipc
                .subscribe_delivery_events(
                    String::new(),
                    vec![
                        cua_contract::RuntimeEventTopic::UserMessage,
                        cua_contract::RuntimeEventTopic::SessionState,
                    ],
                )
                .await
            {
                Ok(mut rx) => {
                    if connected_once {
                        relay_hub.begin_remote_epoch();
                    }
                    connected_once = true;
                    while let Some(event) = rx.recv().await {
                        match &event.payload {
                            RuntimeEventPayload::SessionState {
                                state: OverlaySessionState::Stopped,
                                reason,
                            } => {
                                relay_sessions.revoke_all();
                                let _ = relay_hub.publish(
                                    "local-console",
                                    None,
                                    RuntimeEventPayload::SessionState {
                                        state: OverlaySessionState::Stopped,
                                        reason: reason.clone(),
                                    },
                                );
                            }
                            RuntimeEventPayload::UserMessage(_) => {
                                let _ = relay_hub.forward_daemon_event(event);
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    });
    let wait_for_stop = async {
        while !stop.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal?;
        }
        () = wait_for_stop => {}
    }
    relay_task.abort();
    status_task.abort();
    handle.shutdown().await;
    Ok(())
}

fn print_prompt_result(cli: &Cli, outcome: &brain_run::BrainRunOutcome) -> Result<(), Error> {
    let result = &outcome.result;
    if cli.json {
        let payload = brain_run::serialize_run_json(result, &outcome.telemetry)?;
        print_result_localized(&payload, true, Locale::En)?;
    } else {
        println!("task_id              {}", result.task_id);
        println!("session_id           {}", result.session_id);
        println!("route                {}", result.route);
        println!("local_only           {}", result.local_only);
        println!("completed            {}", result.completed);
        println!("hit_round_limit      {}", result.hit_round_limit);
        println!("actions_planned      {}", result.actions_planned);
        println!("actions_executed     {}", result.actions_executed);
        println!("cost_micro_usd       {}", result.cost_micro_usd);
        println!("summary              {}", result.summary);
    }
    Ok(())
}

/// Side-effect-free BYOK route override kernel shared by `run` CLI overrides and
/// Operator v2 binding resolution (never writes `config.toml`).
pub(crate) fn apply_byok_route_overrides(
    app: &deskdive::config::AppConfig,
    provider: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    disable_fallbacks: bool,
) -> Result<deskdive::config::AppConfig, Error> {
    let mut overridden = app.clone();
    if disable_fallbacks {
        overridden.routing.brain_fallbacks.clear();
    }
    if let Some(provider_id) = provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !overridden.providers.contains_key(provider_id) {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Config,
                "provider_not_found",
                format!("Provider '{provider_id}' is not defined in config.toml."),
                true,
            )));
        }
        overridden.routing.brain = cua_brain::routing::RoleRoute::Named(provider_id.to_owned());
    }
    let target_provider_id = overridden.routing.brain.provider().to_owned();
    if let Some(model_name) = model
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(provider_cfg) = overridden.providers.get_mut(&target_provider_id) {
            provider_cfg.model = Some(model_name.to_owned());
        } else {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Config,
                "provider_not_found",
                format!(
                    "Cannot apply --model '{model_name}': active brain provider '{target_provider_id}' is not defined."
                ),
                true,
            )));
        }
        if matches!(
            overridden.routing.brain,
            cua_brain::routing::RoleRoute::WithModel { .. }
        ) {
            overridden.routing.brain = cua_brain::routing::RoleRoute::WithModel {
                provider: target_provider_id.clone(),
                model: model_name.to_owned(),
            };
        }
    }
    if let Some(raw_effort) = reasoning_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let normalized = cua_brain::routing::normalize_reasoning_effort(raw_effort);
        if !matches!(
            normalized.as_str(),
            "none" | "minimal" | "xlow" | "low" | "medium" | "high" | "xhigh" | "2xhigh" | "3xhigh" | "max"
        ) {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Config,
                "invalid_reasoning_effort",
                format!(
                    "Unsupported --reasoning-effort '{raw_effort}'; expected one of off|none|xlow|low|medium|high|xhigh|2xhigh|3xhigh|max."
                ),
                true,
            )));
        }
        if let Some(provider_cfg) = overridden.providers.get_mut(&target_provider_id) {
            provider_cfg.reasoning_effort = Some(normalized.clone());
            provider_cfg.thinking = Some(normalized != "none");
            // Single-run CLI `--reasoning-effort` takes precedence over persistent
            // `[chat.adaptive_thinking].baseline_effort` without mutating disk config.
            if normalized == "none" {
                overridden.chat.adaptive_thinking.baseline_effort = None;
            } else {
                overridden.chat.adaptive_thinking.baseline_effort = Some(normalized.clone());
            }
        } else {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Config,
                "provider_not_found",
                format!(
                    "Cannot apply --reasoning-effort '{raw_effort}': active brain provider '{target_provider_id}' is not defined."
                ),
                true,
            )));
        }
    }
    Ok(overridden)
}

/// Apply single-run CLI overrides (`--provider`, `--model`, `--reasoning-effort`)
/// to an in-memory copy of `AppConfig` without touching `config.toml` on disk.
pub(crate) fn apply_run_overrides(
    app: &deskdive::config::AppConfig,
    args: &RunArgs,
) -> Result<deskdive::config::AppConfig, Error> {
    apply_byok_route_overrides(
        app,
        args.provider.as_deref(),
        args.model.as_deref(),
        args.reasoning_effort.as_deref(),
        false,
    )
}

fn has_explicit_route_override(args: &RunArgs) -> bool {
    let non_empty = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .is_some_and(|text| !text.is_empty())
    };
    non_empty(&args.provider) || non_empty(&args.model) || non_empty(&args.reasoning_effort)
}

pub(crate) fn extract_run_request_overrides(
    args: &RunArgs,
) -> Result<cua_brain::zenpi_bridge::BackendRequestOverrides, Error> {
    if let Some(temp) = args.temperature
        && (!temp.is_finite() || !(0.0..=2.0).contains(&temp))
    {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Config,
            "invalid_temperature",
            format!("Unsupported --temperature '{temp}'; expected a finite number within 0.0..=2.0."),
            true,
        )));
    }
    if args.max_tokens == Some(0) {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Config,
            "invalid_max_tokens",
            "Unsupported --max-tokens '0'; expected at least 1 token when set.",
            true,
        )));
    }
    Ok(cua_brain::zenpi_bridge::BackendRequestOverrides {
        temperature: args.temperature,
        max_output_tokens: args.max_tokens,
    })
}

async fn run_command(cli: &Cli, args: RunArgs) -> Result<(), Error> {
    let (_, deskdive_app) = management_app_config(cli)?;
    let deskdive_app = apply_run_overrides(&deskdive_app, &args)?;
    let request_overrides = extract_run_request_overrides(&args)?;
    let brain_config = BrainConfig::from_app(&deskdive_app)?.with_request_overrides(request_overrides);
    let expected_route = brain_config.expected_route();
    let local_only = brain_config.local_only() || deskdive_app.local_only;
    let endpoint = ipc_endpoint(cli);
    let host = ensure_e1_service(cli, args.headless).await?;
    let resident = resident_status(&endpoint).await?;
    // Explicit single-run CLI overrides (`--provider`/`--model`/`--reasoning-effort`)
    // execute on the client-side brain route without modifying the resident daemon's
    // config; skip the resident-vs-client route label mismatch gate for explicit
    // overrides while keeping `local_only`, execution-mode, and lease checks intact.
    if !has_explicit_route_override(&args) {
        check_route_policy(
            resident.active_route.as_deref(),
            expected_route.as_deref(),
            local_only,
        )?;
    }
    check_execution_mode_policy(resident.settings.mode, deskdive_app.control.execution_mode)?;
    if let Some(route) = brain_config.route() {
        let policy = if local_only {
            cua_brain::local_guard::LocalModePolicy::LocalOnly
        } else {
            route.egress
        };
        cua_brain::local_guard::check_endpoint_str(policy, route.endpoint.as_str())
            .map_err(map_brain_error)?;
    }
    let run_directory = run_dir()?;
    let core_client = CoreLocalIpcClient::new(endpoint.clone());
    if let Some(fresh) = brain_run::enforce_replay_guard(&core_client, &run_directory).await? {
        tracing::info!(
            observation_id = fresh.observation_id,
            "Replay continuation guard cleared by a fresh E1 observation"
        );
    }
    tracing::info!("Attached to the resident rust-cua service");
    if brain_config.route().is_none() {
        if cli.json && args.prompt.is_some() {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Config,
                "model_route_unconfigured",
                "No model route is configured in config.toml for `run --prompt`; configure a provider/profile or run `kikidive doctor --json`.",
                true,
            )));
        }
        let work = crate::interactive::attached(&host, args.prompt);
        return tokio::select! {
            result = work => result,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                Err(interrupted())
            }
        };
    }
    let ledger = open_ledger()?;
    // Every prompt entry point (--prompt and interactive stdin) executes
    // through the client-selected cua-brain route; the resident model is never
    // asked to run the task.
    if let Some(prompt) = args.prompt {
        let outcome = brain_run::execute_prompt_with_telemetry(
            &prompt,
            &brain_config,
            &endpoint,
            &ledger,
            &run_directory,
            None,
            brain_run::ChatSessionHooks::default(),
        )
        .await?;
        print_prompt_result(cli, &outcome)?;
        if outcome.result.hit_round_limit {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Blocked,
                "round_limit_reached",
                outcome.result.summary,
                false,
            )));
        }
        return Ok(());
    }
    let mut lines = crate::interactive::console()?;
    loop {
        let line = match lines.recv().await {
            Some(line) => line?,
            None => return Ok(()),
        };
        match line.trim() {
            "" => continue,
            "/quit" => return Ok(()),
            text if text.eq_ignore_ascii_case("quit") => return Ok(()),
            "/stop" => host.stop().await?,
            "/pause" => host.pause().await?,
            "/resume" => host.resume().await?,
            "/reconnect" => {
                return Err("Reconnect the monitor at the resident desktop service".into());
            }
            _ => {
                let outcome = brain_run::execute_prompt_with_telemetry(
                    &line,
                    &brain_config,
                    &endpoint,
                    &ledger,
                    &run_directory,
                    None,
                    brain_run::ChatSessionHooks::default(),
                )
                .await?;
                print_prompt_result(cli, &outcome)?;
            }
        }
    }
}

async fn execute(cli: Cli) -> Result<(), Error> {
    if cli.config.is_some()
        && matches!(&cli.command, Command::Targets { .. } | Command::Estop { .. })
        && let Ok(status) = resident_status(&ipc_endpoint(&cli)).await
    {
        check_operator_config_identity_with_json(&cli, cli.json, &status)?;
    }
    match cli.command.clone() {
        Command::Doctor(args) => {
            let app = app_config(&cli)?;
            let hud = cli.hud_options(&app);
            let endpoint = ipc_endpoint(&cli);
            return crate::doctor::run_with_endpoint(
                &app,
                args.all_routes,
                args.auth,
                args.no_hud,
                cli.json,
                hud,
                Some(&endpoint),
            )
            .await;
        }
        Command::Console(args) => return run_console(&cli, args.port).await,
        Command::Targets { action } => {
            return cua_cli::run_targets_with_config(
                action,
                &ipc_endpoint(&cli),
                cli.config.as_deref(),
                cli.json,
            )
            .await;
        }
        Command::Estop { action } => {
            return cua_cli::run_estop_with_config(
                action,
                &ipc_endpoint(&cli),
                cli.config.as_deref(),
                cli.json,
            )
            .await;
        }
        Command::Observe(args) => {
            return cua_cli::run_observe_with_config(
                args,
                &ipc_endpoint(&cli),
                cli.config.as_deref(),
                cli.json,
            )
            .await;
        }
        Command::Act(args) => {
            let endpoint = ipc_endpoint(&cli);
            let cfg_opt = cli.config.clone();
            return cua_cli::run_act_with_config(
                args,
                &endpoint,
                cfg_opt.as_deref(),
                cli.json,
                || async {
                    if let Ok(status) = resident_status(&endpoint).await {
                        check_operator_config_identity_with_json(&cli, cli.json, &status)?;
                        return Ok(());
                    }
                    let _ = ensure_e1_service(&cli, true).await?;
                    Ok(())
                },
            )
            .await;
        }
        Command::Windows { action } => {
            let endpoint = ipc_endpoint(&cli);
            let cfg_opt = cli.config.clone();
            return cua_cli::run_windows_with_config(
                action,
                &endpoint,
                cfg_opt.as_deref(),
                cli.json,
                || async {
                    if let Ok(status) = resident_status(&endpoint).await {
                        check_operator_config_identity_with_json(&cli, cli.json, &status)?;
                        return Ok(());
                    }
                    let _ = ensure_e1_service(&cli, true).await?;
                    Ok(())
                },
            )
            .await;
        }
        Command::History { action } => {
            match action {
                HistoryAction::List { days } => run_history_list(&cli, days),
                HistoryAction::Replay {
                    session_id,
                    timestamp_ms,
                    frame_id,
                } => {
                    run_history_replay(
                        &cli,
                        HistoryReplayArgs {
                            session_id,
                            timestamp_ms,
                            frame_id,
                        },
                    )
                    .await
                }
                HistoryAction::Export { days, output } => {
                    run_history_export(&cli, days, output.as_deref())
                }
                HistoryAction::Delete {
                    session_id,
                    timestamp_ms,
                    yes,
                } => run_history_delete(&cli, session_id, timestamp_ms, yes),
            }
        }
        Command::Skydive { action } => return run_skydive(&cli, action).await,
        Command::Daemon { action } => {
            let locale = output_locale(&cli);
            match action {
                DaemonAction::Run { headless } => {
                    let (config_path, app) = management_app_config(&cli)?;
                    let hud = cli.hud_options(&app);
                    let main_endpoint = ipc_endpoint(&cli);
                    let (server, mounted_device_ipc) =
                        launch_resident(app, hud, config_path, headless, &main_endpoint).await?;
                    let run_res =
                        deskdive::daemon::run_server_until_signal(main_endpoint, server.clone())
                            .await;
                    server.cancellation_token().cancel();
                    mounted_device_ipc.shutdown().await?;
                    match run_res? {
                        Some(ShutdownSignal::SigInt) => Err(Box::new(CodedError::status(
                            ExitStatusCode::SigInt,
                            false,
                        ))),
                        Some(ShutdownSignal::SigTerm) => Err(Box::new(CodedError::status(
                            ExitStatusCode::SigTerm,
                            false,
                        ))),
                        None => {
                            print_result_localized(
                                &json!({"state": "stopped"}),
                                cli.json,
                                locale,
                            )?;
                            Ok(())
                        }
                    }
                }
                DaemonAction::Start { headless: _ } => {
                    // Standalone CLI daemon always launches headless & trayless;
                    // desktop GUI, tray, floating orb, and floating bar belong exclusively to `kiki-dive`.
                    let (requested_cfg_path, _) = management_app_config(&cli)?;
                    let endpoint = ipc_endpoint(&cli);
                    let lock_target = daemon_start_lock_path(&endpoint).map_err(|error| {
                        CodedError::with_detail(
                            ExitStatusCode::Runtime,
                            "runtime",
                            format!("Could not acquire daemon start lock: {error}"),
                            true,
                        )
                    })?;
                    let _start_guard = tokio::task::spawn_blocking(move || {
                        cua_contract::atomic_file::lock_path(&lock_target)
                    })
                    .await
                    .map_err(|error| {
                        CodedError::with_detail(
                            ExitStatusCode::Runtime,
                            "runtime",
                            format!("Daemon start lock task failed: {error}"),
                            true,
                        )
                    })?
                    .map_err(|error| {
                        CodedError::with_detail(
                            ExitStatusCode::Runtime,
                            "runtime",
                            format!("Could not acquire daemon start lock: {error}"),
                            true,
                        )
                    })?;
                    let pid = if let Ok(status) = resident_status(&endpoint).await
                        && let Some(meta) = status.instance.as_ref()
                        && meta.protocol_version == IPC_PROTOCOL_VERSION
                    {
                        validate_resident_daemon_for_start(&cli, &requested_cfg_path, &status)?;
                        meta.pid
                    } else {
                        let process = LocalDaemonProcess::from_cli(&cli, true);
                        tokio::task::spawn_blocking(move || process.start())
                            .await
                            .map_err(|error| {
                                CodedError::with_detail(
                                    ExitStatusCode::Runtime,
                                    "runtime",
                                    format!("Daemon start task failed: {error}"),
                                    true,
                                )
                            })?
                            .map_err(|error| {
                                CodedError::with_detail(
                                    ExitStatusCode::Runtime,
                                    "runtime",
                                    format!("Could not start the local service: {error}"),
                                    true,
                                )
                            })?
                    };
                    print_result_localized(&json!({"pid": pid}), cli.json, locale)?;
                    Ok(())
                }
                DaemonAction::Stop => {
                    let ipc = LocalIpcClient::new(ipc_endpoint(&cli));
                    let value = ipc_output(ipc.request(IpcRequest::Shutdown).await)
                        .map_err(|code| Box::new(CodedError::status(code, true)) as Error)?;
                    print_result_localized(&value, cli.json, locale)?;
                    Ok(())
                }
                DaemonAction::Status => {
                    let ipc = LocalIpcClient::new(ipc_endpoint(&cli));
                    let value = ipc_output(ipc.request(IpcRequest::Status).await)
                        .map_err(|code| Box::new(CodedError::status(code, true)) as Error)?;
                    print_result_localized(&value, cli.json, locale)?;
                    Ok(())
                }
                DaemonAction::Logs => {
                    let logs = read_daemon_logs().map_err(|_| {
                        Box::new(CodedError::status(ExitStatusCode::Runtime, true)) as Error
                    })?;
                    print_result_localized(&json!({"logs": logs}), cli.json, locale)?;
                    Ok(())
                }
            }
        }
        Command::Bench(args) => {
            let (_, app) = management_app_config(&cli)?;
            let root = default_config_dir().ok_or("Home directory unavailable")?;
            let store = EnvFileStore::for_config_dir(&root);
            let desktop_backend = desktop::platform_desktop()?;
            let models = deskdive::models::routing::build_models_for_app(&app, &store)?;
            let capture = control::ControlConfig::from(&app).capture;
            let attached = if args.gui {
                Some(ensure_e1_service(&cli, false).await?)
            } else {
                None
            };
            let session = match &attached {
                Some(host) => bench::BenchSession::Attached(host, capture),
                None => bench::BenchSession::Observe(capture),
            };
            bench::run_benchmarks(&args.output, &*desktop_backend, &models, Some(session)).await?;
            if cli.json {
                let mut report = std::fs::File::open(args.output.join(bench::SUMMARY_JSON))?;
                let mut stdout = io::stdout().lock();
                io::copy(&mut report, &mut stdout)?;
                writeln!(stdout)?;
            } else {
                print_result_localized(
                    &json!({"path": args.output}),
                    false,
                    cli.hud_options(&app).locale,
                )?;
            }
            Ok(())
        }
        Command::Run(args) => run_command(&cli, args).await,
        Command::Operator {
            no_auto_launch,
            action,
        } => Box::pin(operator_command(&cli, action, no_auto_launch)).await,
        Command::Mcp(args) => {
            if args.print_config {
                return print_mcp_config(cli, &args);
            }
            let _ = management_app_config(&cli)?;
            let endpoint = ipc_endpoint(&cli);
            let host = if args.no_auto_launch {
                let status = resident_status(&endpoint).await.map_err(|err| -> Error {
                    Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "service_unavailable",
                        format!("service_unavailable: {err}"),
                        true,
                    ))
                })?;
                check_operator_config_identity_with_json(&cli, false, &status)?;
                IpcHost::attach(Arc::new(LocalIpcClient::new(endpoint)))
                    .await?
                    .ok_or_else(|| -> Error {
                        Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "service_unavailable",
                            "service_unavailable: The local service did not answer the status probe.",
                            true,
                        ))
                    })?
            } else {
                if cli.config.is_some()
                    && let Ok(status) = resident_status(&endpoint).await
                {
                    check_operator_config_identity_with_json(&cli, false, &status)?;
                }
                let host = ensure_e1_service(&cli, args.headless).await?;
                if cli.config.is_some()
                    && let Ok(status) = resident_status(&endpoint).await
                {
                    check_operator_config_identity_with_json(&cli, false, &status)?;
                }
                host
            };
            tracing::info!("MCP ready over the resident rust-cua service");
            let work = async {
                mcp::serve_stdio_over_ipc(&host)
                    .await
                    .map_err(|error| -> Error { Box::new(error) })
            };
            tokio::select! {
                result = work => result,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    Err(interrupted())
                }
            }
        }
    }
}

fn operator_error_exit(code: &str) -> ExitStatusCode {
    match code {
        "invalid_contract"
        | "invalid_request"
        | "invalid_cursor"
        | "invalid_usage"
        | "unsupported_target"
        | "unsupported_check"
        | "invalid_surface_plan"
        | "incompatible_selection"
        | "ambiguous_model"
        | "capability_disabled"
        | "budget_unsupported"
        | "skill_not_found"
        | "local_only_blocked"
        | "handoff_source_not_found" => ExitStatusCode::Usage,
        "config_mismatch"
        | "model_route_unconfigured"
        | "provider_not_found"
        | "provider_invalid"
        | "model_not_found"
        | "missing_credential" => ExitStatusCode::Config,
        "operator_unavailable"
        | "operator_v2_unsupported"
        | "engine_unavailable"
        | "service_unavailable"
        | "store_unavailable"
        | "artifact_unavailable" => ExitStatusCode::Unavailable,
        "busy"
        | "desktop_busy"
        | "resource_busy"
        | "session_busy"
        | "task_exists"
        | "task_running"
        | "id_conflict"
        | "task_finished"
        | "task_cancelling"
        | "unknown_task"
        | "task_not_found"
        | "session_not_found"
        | "handoff_required"
        | "reply_to_required"
        | "stale_reply_to"
        | "turn_changed"
        | "model_switch_failed"
        | "artifact_not_found"
        | "artifact_task_mismatch"
        | "artifact_expired"
        | "artifact_integrity_mismatch"
        | "resume_unavailable"
        | "steer_rejected" => ExitStatusCode::Blocked,
        _ => ExitStatusCode::Runtime,
    }
}

fn emit_operator_request_error_with_json(
    json_stdout: bool,
    exit: ExitStatusCode,
    mut err: deskdive::daemon::RequestError,
) -> Error {
    err.detail = redact_text(&err.detail);
    if json_stdout {
        if let Ok(line) = serde_json::to_string(&err) {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{line}");
            let _ = stdout.flush();
        }
    }
    eprintln!("operator: {}: {}", err.error, err.detail);
    Box::new(CodedError::status(exit, false))
}

fn emit_operator_request_error(
    cli: &Cli,
    exit: ExitStatusCode,
    err: deskdive::daemon::RequestError,
) -> Error {
    emit_operator_request_error_with_json(cli.json, exit, err)
}

fn normalize_config_identity_path(path: &Path) -> PathBuf {
    cua_contract::atomic_file::normalize_config_identity_path(path)
}

fn validate_resident_daemon_for_start(
    cli: &Cli,
    requested_cfg_path: &Path,
    status: &deskdive::daemon::DaemonStatus,
) -> Result<(), Error> {
    check_operator_config_identity_with_json(cli, cli.json, status)?;
    if cli.config.is_none()
        && let Some(resident_cfg) = status.config_path.as_deref()
    {
        let requested_norm = normalize_config_identity_path(requested_cfg_path);
        let resident_norm = normalize_config_identity_path(Path::new(resident_cfg));
        if requested_norm != resident_norm {
            return Err(emit_operator_request_error_with_json(
                cli.json,
                ExitStatusCode::Config,
                deskdive::daemon::RequestError::new(
                    "config_mismatch",
                    format!(
                        "requested config '{}' does not match resident daemon config '{}'",
                        requested_cfg_path.display(),
                        resident_cfg,
                    ),
                )
                .with_admitted(false),
            ));
        }
    }
    if let Some(cfg_err) = status.config_error.as_deref() {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Config,
            "config_error",
            format!("Resident daemon reported a configuration error: {cfg_err}"),
            true,
        )));
    }
    Ok(())
}

fn submission_error(
    code: &str,
    message: String,
    task: Option<Uuid>,
    submission: Option<Uuid>,
) -> deskdive::daemon::RequestError {
    let err = deskdive::daemon::RequestError::new(code, message);
    let mut err = match code {
        // The sink returned Stored/Forwarded before commit_steer_submission failed.
        "steer_persist_failed" => err.with_admitted(true),
        "invalid_request"
        | "invalid_contract"
        | "id_conflict"
        | "task_exists"
        | "resource_busy"
        | "task_running"
        | "resume_unavailable"
        | "operator_unavailable"
        | "handoff_source_not_found"
        | "handoff_required"
        | "session_not_found"
        | "reply_to_required"
        | "stale_reply_to"
        | "task_not_found"
        | "task_not_running"
        | "target_unavailable"
        | "busy"
        | "steer_unsupported"
        | "queue_full"
        | "emergency_stop_latched" => err.with_admitted(false),
        _ => err,
    };
    if let Some(id) = task {
        err = err.with_task_id(id);
    }
    if let Some(id) = submission {
        err = err.with_submission_id(id);
    }
    err
}

fn check_operator_config_identity_with_json(
    cli: &Cli,
    json_stdout: bool,
    status: &deskdive::daemon::DaemonStatus,
) -> Result<(), Error> {
    let Some(ref explicit_cfg) = cli.config else {
        return Ok(());
    };
    let Some(ref resident_cfg) = status.config_path else {
        return Ok(());
    };
    let requested_norm = normalize_config_identity_path(explicit_cfg);
    let resident_norm = normalize_config_identity_path(Path::new(resident_cfg));
    if requested_norm != resident_norm {
        return Err(emit_operator_request_error_with_json(
            json_stdout,
            ExitStatusCode::Config,
            deskdive::daemon::RequestError::new(
                "config_mismatch",
                format!(
                    "explicit --config '{}' does not match resident daemon config '{}'",
                    requested_norm.display(),
                    resident_norm.display()
                ),
            )
            .with_admitted(false),
        ));
    }
    Ok(())
}

fn format_resident_host_hint(status: &deskdive::daemon::DaemonStatus) -> String {
    let mut parts = Vec::new();
    if let Some(kind) = status.host_kind.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("host_kind={kind}"));
    }
    if let Some(inst) = status.instance.as_ref() {
        parts.push(format!("pid={}", inst.pid));
    }
    if let Some(ver) = status.build_version.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("version={ver}"));
    }
    if let Some(exe) = status.host_exe.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("exe={exe}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn classify_operator_capability_error(
    status: &deskdive::daemon::DaemonStatus,
    require_v2: bool,
) -> Option<(&'static str, String)> {
    let has_v1 = status.operator_version == Some(deskdive::daemon::OPERATOR_PROTOCOL_VERSION);
    let has_any = has_v1 || !status.operator_versions.is_empty();
    let host_hint = format_resident_host_hint(status);
    if !has_any {
        return Some((
            "operator_unavailable",
            format!(
                "connected resident service{host_hint} does not advertise Operator protocol; upgrade and restart the running host so desktop and CLI stay on the same version"
            ),
        ));
    }
    if require_v2 && !status.operator_versions.contains(&2) {
        return Some((
            "operator_v2_unsupported",
            format!(
                "connected resident service{host_hint} only advertises Operator v1 and does not support Operator protocol v2; upgrade and restart the running host"
            ),
        ));
    }
    None
}

fn check_operator_capability_with_json(
    json_stdout: bool,
    status: &deskdive::daemon::DaemonStatus,
    require_v2: bool,
) -> Result<(), Error> {
    if let Some((code, detail)) = classify_operator_capability_error(status, require_v2) {
        return Err(emit_operator_request_error_with_json(
            json_stdout,
            ExitStatusCode::Unavailable,
            deskdive::daemon::RequestError::new(code, detail).with_admitted(false),
        ));
    }
    Ok(())
}

/// Single-hop Operator IPC transport helper:
/// - When `--config` is NOT specified (the common hot path), sends the business `IpcRequest`
///   directly in ONE named-pipe roundtrip without a redundant `resident_status` pre-flight.
/// - Only queries `resident_status` when `--config` identity must be verified, when the first
///   request hits a transport error (e.g. daemon offline -> optional cold launch for local/session
///   follow-ups, or v1-only daemon closing on v2 frames), or when a v1-only daemon rejects a v2
///   frame with `protocol_mismatch`.
#[allow(clippy::too_many_arguments)]
fn send_operator_ipc<'a>(
    cli: &'a Cli,
    endpoint: &'a Path,
    request: IpcRequest,
    json_stdout: bool,
    require_v2: bool,
    auto_launch: bool,
    offline_error_code: &'a str,
    offline_error_detail: &'a str,
    transport_error_code: &'a str,
    transport_error_exit: ExitStatusCode,
    transport_error_admitted_false: bool,
    task_id_hint: Option<Uuid>,
    submission_id_hint: Option<Uuid>,
) -> futures::future::BoxFuture<'a, Result<IpcResponse, Error>> {
    Box::pin(async move {
    use deskdive::daemon::RequestError;

    let decorate = |mut err: RequestError| -> RequestError {
        if let Some(tid) = task_id_hint {
            err = err.with_task_id(tid);
        }
        if let Some(sid) = submission_id_hint {
            err = err.with_submission_id(sid);
        }
        err
    };

    // Only pre-check `resident_status` when explicit `--config` identity must be verified.
    if cli.config.is_some() {
        let status = match resident_status(endpoint).await {
            Ok(st) => st,
            Err(_) if auto_launch => {
                let _ = ensure_e1_service(cli, true).await.map_err(|err| {
                    emit_operator_request_error_with_json(
                        json_stdout,
                        ExitStatusCode::Unavailable,
                        decorate(RequestError::new("service_unavailable", err.to_string()).with_admitted(false)),
                    )
                })?;
                resident_status(endpoint).await.map_err(|err| {
                    emit_operator_request_error_with_json(
                        json_stdout,
                        ExitStatusCode::Unavailable,
                        decorate(RequestError::new("service_unavailable", err.to_string()).with_admitted(false)),
                    )
                })?
            }
            Err(_) => {
                return Err(emit_operator_request_error_with_json(
                    json_stdout,
                    ExitStatusCode::Unavailable,
                    decorate(RequestError::new(offline_error_code, offline_error_detail).with_admitted(false)),
                ));
            }
        };
        check_operator_capability_with_json(json_stdout, &status, require_v2)?;
        check_operator_config_identity_with_json(cli, json_stdout, &status)?;
    }

    let client = LocalIpcClient::new(endpoint.to_path_buf());
    match client.request(request.clone()).await {
        Ok(IpcResponse::Error { ref code, .. })
            if matches!(
                code.as_str(),
                "protocol_mismatch" | "unknown_request" | "unsupported_request"
            ) =>
        {
            if let Ok(status) = resident_status(endpoint).await {
                check_operator_capability_with_json(json_stdout, &status, require_v2)?;
            }
            let (err_code, err_detail) = if require_v2 {
                (
                    "operator_v2_unsupported",
                    "connected resident service does not support Operator protocol v2; upgrade and restart the running host",
                )
            } else {
                (
                    "operator_unavailable",
                    "connected resident service does not support Operator protocol; upgrade and restart the running host",
                )
            };
            Err(emit_operator_request_error_with_json(
                json_stdout,
                ExitStatusCode::Unavailable,
                decorate(RequestError::new(err_code, err_detail).with_admitted(false)),
            ))
        }
        Ok(resp) => Ok(resp),
        Err(io_err) => {
            let is_pre_connect = matches!(
                io_err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::AddrNotAvailable
            ) || (cfg!(windows) && io_err.raw_os_error() == Some(231)) // ERROR_PIPE_BUSY before connect
                || (cfg!(windows)
                    && transport_error_admitted_false
                    && io_err.raw_os_error() == Some(5)); // ERROR_ACCESS_DENIED on Windows cold pipe startup race
            // For mutating write submissions (`!transport_error_admitted_false`, e.g.
            // `operator_start` / `operator_run_v2`), once connected the request bytes may
            // already have reached the daemon. A post-connect EOF/broken-pipe/reset/timeout
            // MUST NEVER auto-replay, MUST NEVER claim `service_unavailable` / `operator_v2_unsupported`
            // with `admitted:false`, and MUST NOT append `operator_v2_unsupported` into `detail`
            // (which would mislead downstream classifiers into treating unknown admission as
            // pre-admission rejection, R7-03).
            if !transport_error_admitted_false && !is_pre_connect {
                let detail = format!(
                    "{io_err} (post-send disconnect; original request admission remains unknown)"
                );
                return Err(emit_operator_request_error_with_json(
                    json_stdout,
                    transport_error_exit,
                    decorate(RequestError::new(transport_error_code, detail)),
                ));
            }
            // Probe resident_status ONCE on transport failure to distinguish:
            // (a) daemon online (retry once if failure was pre-connect while daemon booted),
            // (b) daemon offline (auto-launch when permitted), or
            // (c) mid-flight transport drop.
            match resident_status(endpoint).await {
                Ok(status) => {
                    check_operator_capability_with_json(json_stdout, &status, require_v2)?;
                    if is_pre_connect {
                        match client.request(request).await {
                            Ok(resp) => return Ok(resp),
                            Err(retry_err) => {
                                let mut req_err = decorate(RequestError::new(
                                    transport_error_code,
                                    format!("{retry_err}"),
                                ));
                                if transport_error_admitted_false {
                                    req_err = req_err.with_admitted(false);
                                }
                                return Err(emit_operator_request_error_with_json(
                                    json_stdout,
                                    transport_error_exit,
                                    req_err,
                                ));
                            }
                        }
                    }
                    let mut req_err = decorate(RequestError::new(
                        transport_error_code,
                        format!("{io_err}"),
                    ));
                    if transport_error_admitted_false {
                        req_err = req_err.with_admitted(false);
                    }
                    Err(emit_operator_request_error_with_json(
                        json_stdout,
                        transport_error_exit,
                        req_err,
                    ))
                }
                Err(_) if auto_launch => {
                    let _ = ensure_e1_service(cli, true).await.map_err(|err| {
                        emit_operator_request_error_with_json(
                            json_stdout,
                            ExitStatusCode::Unavailable,
                            decorate(
                                RequestError::new("service_unavailable", err.to_string())
                                    .with_admitted(false),
                            ),
                        )
                    })?;
                    let status = resident_status(endpoint).await.map_err(|err| {
                        emit_operator_request_error_with_json(
                            json_stdout,
                            ExitStatusCode::Unavailable,
                            decorate(
                                RequestError::new("service_unavailable", err.to_string())
                                    .with_admitted(false),
                            ),
                        )
                    })?;
                    check_operator_capability_with_json(json_stdout, &status, require_v2)?;
                    match client.request(request).await {
                        Ok(resp) => Ok(resp),
                        Err(retry_err) => {
                            let mut req_err = decorate(RequestError::new(
                                transport_error_code,
                                format!("{retry_err}"),
                            ));
                            if transport_error_admitted_false {
                                req_err = req_err.with_admitted(false);
                            }
                            Err(emit_operator_request_error_with_json(
                                json_stdout,
                                transport_error_exit,
                                req_err,
                            ))
                        }
                    }
                }
                Err(_) => Err(emit_operator_request_error_with_json(
                    json_stdout,
                    ExitStatusCode::Unavailable,
                    decorate(
                        RequestError::new(offline_error_code, offline_error_detail)
                            .with_admitted(false),
                    ),
                )),
            }
        }
    }
    })
}

fn print_operator_json_line<T: serde::Serialize>(value: &T) -> Result<(), Error> {
    let line = serde_json::to_string(value)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

async fn operator_command(
    cli: &Cli,
    action: OperatorAction,
    no_auto_launch: bool,
) -> Result<(), Error> {
    use deskdive::daemon::{
        JobRef, OperatorControl, OperatorControlV2, OperatorControlV2Response, OperatorRunRequest,
        OperatorStatus, OperatorTaskContract, RequestError, SubmissionDisposition, TaskState,
    };
    use io::Read as _;

    let endpoint = ipc_endpoint(cli);
    let allow_auto_launch = !no_auto_launch;
    match action {
        OperatorAction::Run {
            task,
            stdin,
            task_id,
            detach,
        } => {
            let source = match (task.as_deref(), stdin) {
                (Some(_), true) => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new("invalid_usage", "use either --task or --stdin, not both")
                            .with_admitted(false),
                    ));
                }
                (None, true) => "-",
                (Some(path), false) => path,
                (None, false) => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_usage",
                            "operator run requires --task <PATH|-> or --stdin",
                        )
                        .with_admitted(false),
                    ));
                }
            };
            let raw_json = if source == "-" {
                let mut buf = String::new();
                io::stdin().read_to_string(&mut buf).map_err(|err| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_contract",
                            format!("failed to read task payload from stdin: {err}"),
                        )
                        .with_admitted(false),
                    )
                })?;
                buf
            } else {
                std::fs::read_to_string(source).map_err(|err| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_contract",
                            format!("failed to read task file '{source}': {err}"),
                        )
                        .with_admitted(false),
                    )
                })?
            };

            let raw_val: serde_json::Value = serde_json::from_str(&raw_json).map_err(|err| {
                emit_operator_request_error(
                    cli,
                    ExitStatusCode::Usage,
                    RequestError::new(
                        "invalid_contract",
                        format!("invalid Operator JSON payload: {err}"),
                    )
                    .with_admitted(false),
                )
            })?;
            let is_v2_envelope = raw_val.as_object().is_some_and(|obj| {
                obj.contains_key("contract")
                    || obj.contains_key("session_id")
                    || obj.contains_key("submission_id")
                    || obj.contains_key("message")
                    || obj.contains_key("delivery_mode")
                    || obj.contains_key("expected_task_id")
                    || obj.contains_key("reply_to")
                    || obj.contains_key("handoff_from")
            });

            if is_v2_envelope {
                let mut req: OperatorRunRequest =
                    serde_json::from_value(raw_val).map_err(|err| {
                        emit_operator_request_error(
                            cli,
                            ExitStatusCode::Usage,
                            RequestError::new(
                                "invalid_request",
                                format!("invalid OperatorRunRequest JSON: {err}"),
                            )
                            .with_admitted(false),
                        )
                    })?;
                if req.task_id.is_none() {
                    req.task_id = task_id;
                }
                if req.submission_id.is_none() {
                    req.submission_id = Some(Uuid::new_v4());
                }
                if let Err(verr) = req.validate() {
                    return Err(emit_operator_request_error(
                        cli,
                        operator_error_exit(verr.code),
                        RequestError::new(verr.code, verr.detail).with_admitted(false),
                    ));
                }
                let auto_launch = allow_auto_launch;
                let req_task_id = req.task_id;
                let req_sub_id = req.submission_id;
                let resp = send_operator_ipc(
                    cli,
                    &endpoint,
                    IpcRequest::OperatorRunV2(req),
                    cli.json,
                    true,
                    auto_launch,
                    "service_unavailable",
                    "no attachable resident service found",
                    "admission_unknown",
                    ExitStatusCode::Runtime,
                    false,
                    req_task_id,
                    req_sub_id,
                )
                .await?;
                let client = LocalIpcClient::new(endpoint.clone());
                let ack = match resp {
                    IpcResponse::OperatorRunV2(ack) => ack,
                    IpcResponse::OperatorRunError(err) => {
                        return Err(emit_operator_request_error(cli, operator_error_exit(&err.error), err));
                    }
                    IpcResponse::Busy { owner } => {
                        return Err(emit_operator_request_error(
                            cli,
                            ExitStatusCode::Blocked,
                            RequestError::new(
                                "busy",
                                format!("resident service is busy (owner: {owner:?})"),
                            )
                            .with_admitted(false),
                        ));
                    }
                    IpcResponse::Error { code, message } => {
                        let req_err = submission_error(&code, message, req_task_id, req_sub_id);
                        return Err(emit_operator_request_error(
                            cli,
                            operator_error_exit(&code),
                            req_err,
                        ));
                    }
                    _ => {
                        return Err(emit_operator_request_error(
                            cli,
                            ExitStatusCode::Runtime,
                            RequestError::new(
                                "admission_unknown",
                                "unexpected response while running v2 operator request",
                            ),
                        ));
                    }
                };

                if detach || ack.disposition != SubmissionDisposition::Started {
                    print_operator_json_line(&ack)?;
                    return Ok(());
                }

                // Event-driven wait for started v2 turn via watch_operator (zero sleep polling).
                let assigned_task_id = ack.task_id;
                let after_seq = ack.task_view.as_ref().map_or(0, |v| v.next_cursor);
                let receipt = if let Some(r) = ack.task_view.and_then(|v| v.receipt) {
                    r
                } else {
                    let mut rx = client
                        .watch_operator(JobRef(assigned_task_id), after_seq, None)
                        .await
                        .map_err(|err| {
                            emit_operator_request_error(
                                cli,
                                ExitStatusCode::Runtime,
                                RequestError::new(
                                    "watch_failed",
                                    format!("failed to follow operator task progress: {err}"),
                                )
                                .with_task_id(assigned_task_id),
                            )
                        })?;
                    let mut final_receipt = None;
                    loop {
                        tokio::select! {
                            biased;
                            sig = tokio::signal::ctrl_c() => {
                                let _ = sig;
                                let _ = LocalIpcClient::new(endpoint.clone())
                                    .request(IpcRequest::OperatorControlV2(OperatorControlV2::Cancel {
                                        task_id: assigned_task_id,
                                    }))
                                    .await;
                                return Err(interrupted());
                            }
                            item = rx.recv() => {
                                match item {
                                    Some(Ok(view)) => {
                                        if view.state == TaskState::Finished {
                                            final_receipt = view.receipt;
                                            if view.next_cursor >= view.last_seq {
                                                break;
                                            }
                                        }
                                    }
                                    Some(Err((code, msg))) => {
                                        return Err(emit_operator_request_error(
                                            cli,
                                            operator_error_exit(&code),
                                            RequestError::new(code, msg).with_task_id(assigned_task_id),
                                        ));
                                    }
                                    None => break,
                                }
                            }
                        }
                    }
                    final_receipt.ok_or_else(|| {
                        emit_operator_request_error(
                            cli,
                            ExitStatusCode::Runtime,
                            RequestError::new(
                                "watch_disconnected",
                                "operator watch stream ended before terminal receipt arrived",
                            )
                            .with_task_id(assigned_task_id),
                        )
                    })?
                };
                print_operator_json_line(&receipt)?;
                return match receipt.status {
                    OperatorStatus::Completed => Ok(()),
                    OperatorStatus::Blocked
                    | OperatorStatus::NeedsHuman
                    | OperatorStatus::Cancelled => {
                        Err(Box::new(CodedError::status(ExitStatusCode::Blocked, false)))
                    }
                    OperatorStatus::Failed => {
                        Err(Box::new(CodedError::status(ExitStatusCode::Runtime, false)))
                    }
                };
            }

            let contract: OperatorTaskContract =
                serde_json::from_value(raw_val).map_err(|err| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_contract",
                            format!("invalid OperatorTaskContract JSON: {err}"),
                        )
                        .with_admitted(false),
                    )
                })?;
            if let Err(verr) = contract.validate() {
                return Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail).with_admitted(false),
                ));
            }

            let assigned_task_id = task_id.unwrap_or_else(Uuid::new_v4);
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorStart {
                    task_id: JobRef(assigned_task_id),
                    contract,
                },
                cli.json,
                false,
                allow_auto_launch,
                "service_unavailable",
                "no attachable resident service found",
                "admission_unknown",
                ExitStatusCode::Runtime,
                false,
                Some(assigned_task_id),
                None,
            )
            .await?;
            let client = LocalIpcClient::new(endpoint.clone());
            let initial_view = match resp {
                IpcResponse::OperatorTask(view) => view,
                IpcResponse::Busy { owner } => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Blocked,
                        RequestError::new(
                            "busy",
                            format!("resident service is busy (owner: {owner:?})"),
                        )
                        .with_task_id(assigned_task_id)
                        .with_admitted(false),
                    ));
                }
                IpcResponse::Error { code, message } => {
                    return Err(emit_operator_request_error(
                        cli,
                        operator_error_exit(&code),
                        RequestError::new(code, message)
                            .with_task_id(assigned_task_id)
                            .with_admitted(false),
                    ));
                }
                _ => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Runtime,
                        RequestError::new(
                            "admission_unknown",
                            "unexpected response while starting operator task",
                        )
                        .with_task_id(assigned_task_id),
                    ));
                }
            };

            if detach {
                print_operator_json_line(&initial_view)?;
                return Ok(());
            }

            let receipt = if let Some(r) = initial_view.receipt {
                r
            } else {
                let mut rx = client
                    .watch_operator(JobRef(assigned_task_id), initial_view.next_cursor, None)
                    .await
                    .map_err(|err| {
                        emit_operator_request_error(
                            cli,
                            ExitStatusCode::Runtime,
                            RequestError::new(
                                "watch_failed",
                                format!("failed to follow operator task progress: {err}"),
                            )
                            .with_task_id(assigned_task_id),
                        )
                    })?;
                let mut final_receipt = None;
                loop {
                    tokio::select! {
                        biased;
                        sig = tokio::signal::ctrl_c() => {
                            let _ = sig;
                            let _ = LocalIpcClient::new(endpoint.clone())
                                .request(IpcRequest::OperatorControl(OperatorControl::Cancel {
                                    task_id: assigned_task_id,
                                }))
                                .await;
                            return Err(interrupted());
                        }
                        item = rx.recv() => {
                            match item {
                                Some(Ok(view)) => {
                                    if view.state == TaskState::Finished {
                                        final_receipt = view.receipt;
                                        if view.next_cursor >= view.last_seq {
                                            break;
                                        }
                                    }
                                }
                                Some(Err((code, msg))) => {
                                    return Err(emit_operator_request_error(
                                        cli,
                                        operator_error_exit(&code),
                                        RequestError::new(code, msg).with_task_id(assigned_task_id),
                                    ));
                                }
                                None => break,
                            }
                        }
                    }
                }
                final_receipt.ok_or_else(|| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Runtime,
                        RequestError::new(
                            "watch_disconnected",
                            "operator watch stream ended before terminal receipt arrived",
                        )
                        .with_task_id(assigned_task_id),
                    )
                })?
            };

            print_operator_json_line(&receipt)?;
            match receipt.status {
                OperatorStatus::Completed => Ok(()),
                OperatorStatus::Blocked
                | OperatorStatus::NeedsHuman
                | OperatorStatus::Cancelled => {
                    Err(Box::new(CodedError::status(ExitStatusCode::Blocked, false)))
                }
                OperatorStatus::Failed => {
                    Err(Box::new(CodedError::status(ExitStatusCode::Runtime, false)))
                }
            }
        }
        OperatorAction::Control { stdin, input } => {
            let source = match (input.as_deref(), stdin) {
                (Some(_), true) => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new("invalid_usage", "use either --input or --stdin, not both")
                            .with_admitted(false),
                    ));
                }
                (Some(path), false) => path,
                (None, _) => "-",
            };
            let raw_json = if source == "-" {
                let mut buf = String::new();
                io::stdin().read_to_string(&mut buf).map_err(|err| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_request",
                            format!("failed to read operator control JSON from stdin: {err}"),
                        )
                        .with_admitted(false),
                    )
                })?;
                buf
            } else {
                std::fs::read_to_string(source).map_err(|err| {
                    emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_request",
                            format!("failed to read operator control file '{source}': {err}"),
                        )
                        .with_admitted(false),
                    )
                })?
            };
            let ctrl: OperatorControlV2 = serde_json::from_str(&raw_json).map_err(|err| {
                emit_operator_request_error(
                    cli,
                    ExitStatusCode::Usage,
                    RequestError::new(
                        "invalid_request",
                        format!("invalid OperatorControlV2 JSON: {err}"),
                    )
                    .with_admitted(false),
                )
            })?;
            if let Err(verr) = ctrl.validate() {
                return Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail).with_admitted(false),
                ));
            }
            let control_auto_launch =
                allow_auto_launch && !matches!(ctrl, OperatorControlV2::Cancel { .. });
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControlV2(ctrl),
                cli.json,
                true,
                control_auto_launch,
                "service_unavailable",
                "could not reach resident Operator service",
                "service_unavailable",
                ExitStatusCode::Unavailable,
                true,
                None,
                None,
            )
            .await?;
            match resp {
                IpcResponse::OperatorControlV2(resp) => match resp {
                    OperatorControlV2Response::Discover(d) => print_operator_json_line(&d),
                    OperatorControlV2Response::List(l) => print_operator_json_line(&l),
                    OperatorControlV2Response::Status(s) => print_operator_json_line(&s),
                    OperatorControlV2Response::Inspect(i) => print_operator_json_line(&i),
                    OperatorControlV2Response::Artifact(a) => print_operator_json_line(&a),
                    OperatorControlV2Response::Wait(w) => print_operator_json_line(&w),
                    OperatorControlV2Response::Cancel(c) => print_operator_json_line(&c),
                },
                IpcResponse::Busy { owner } => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Blocked,
                    RequestError::new(
                        "busy",
                        format!("resident service is busy (owner: {owner:?})"),
                    )
                    .with_admitted(false),
                )),
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message).with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("service_unavailable", "unexpected operator control response")
                        .with_admitted(false),
                )),
            }
        }
        OperatorAction::Status {
            task_id,
            active,
            session_id,
            submission_id,
            after_seq,
            limit,
            follow,
        } => {
            if active || session_id.is_some() || submission_id.is_some() {
                if follow {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_usage",
                            "--follow requires a single task_id without --active/--session-id/--submission-id",
                        )
                        .with_admitted(false),
                    ));
                }
                let ctrl = OperatorControlV2::Status {
                    session_id,
                    task_id,
                    submission_id,
                    active,
                    after_seq: Some(after_seq),
                    limit,
                };
                if let Err(verr) = ctrl.validate() {
                    return Err(emit_operator_request_error(
                        cli,
                        operator_error_exit(verr.code),
                        RequestError::new(verr.code, verr.detail).with_admitted(false),
                    ));
                }
                let resp = send_operator_ipc(
                    cli,
                    &endpoint,
                    IpcRequest::OperatorControlV2(ctrl),
                    cli.json,
                    true,
                    allow_auto_launch,
                    "service_unavailable",
                    "could not reach resident Operator service",
                    "service_unavailable",
                    ExitStatusCode::Unavailable,
                    true,
                    task_id,
                    submission_id,
                )
                .await?;
                return match resp {
                    IpcResponse::OperatorControlV2(OperatorControlV2Response::Status(s)) => {
                        print_operator_json_line(&s)
                    }
                    IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                        cli,
                        operator_error_exit(&code),
                        RequestError::new(code, message).with_admitted(false),
                    )),
                    _ => Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Runtime,
                        RequestError::new(
                            "service_unavailable",
                            "unexpected operator v2 status response",
                        )
                        .with_admitted(false),
                    )),
                };
            }
            let Some(task_id) = task_id else {
                return Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Usage,
                    RequestError::new(
                        "invalid_usage",
                        "operator status requires <TASK_ID>, --active, --session-id, or --submission-id",
                    )
                    .with_admitted(false),
                ));
            };
            // `--follow` always emits NDJSON on stdout and is compatible with global `--json`.
            let json_stdout = cli.json || follow;
            let ctrl = OperatorControl::Status {
                task_id,
                after_seq: Some(after_seq),
                limit,
            };
            if let Err(verr) = ctrl.validate() {
                return Err(emit_operator_request_error_with_json(
                    json_stdout,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail)
                        .with_task_id(task_id)
                        .with_admitted(false),
                ));
            }
            if follow {
                if cli.config.is_some() {
                    let status = resident_status(&endpoint).await.map_err(|err| {
                        emit_operator_request_error_with_json(
                            true,
                            ExitStatusCode::Unavailable,
                            RequestError::new("service_unavailable", err.to_string())
                                .with_task_id(task_id)
                                .with_admitted(false),
                        )
                    })?;
                    check_operator_capability_with_json(true, &status, false)?;
                    check_operator_config_identity_with_json(cli, true, &status)?;
                }
                let client = LocalIpcClient::new(endpoint.clone());
                let mut rx = client
                    .watch_operator(JobRef(task_id), after_seq, limit)
                    .await
                    .map_err(|err| {
                        emit_operator_request_error_with_json(
                            true,
                            ExitStatusCode::Unavailable,
                            RequestError::new("service_unavailable", err.to_string())
                                .with_task_id(task_id)
                                .with_admitted(false),
                        )
                    })?;
                let mut seen_terminal = false;
                loop {
                    tokio::select! {
                        biased;
                        sig = tokio::signal::ctrl_c() => {
                            let _ = sig;
                            // Disconnecting follow only stops observing; never cancels the task.
                            return Err(interrupted());
                        }
                        item = rx.recv() => {
                            match item {
                                Some(Ok(view)) => {
                                    let done = view.state == TaskState::Finished
                                        && view.next_cursor >= view.last_seq;
                                    print_operator_json_line(&view)?;
                                    if done {
                                        seen_terminal = true;
                                        break;
                                    }
                                }
                                Some(Err((code, msg))) => {
                                    return Err(emit_operator_request_error_with_json(
                                        true,
                                        operator_error_exit(&code),
                                        RequestError::new(code, msg)
                                            .with_task_id(task_id)
                                            .with_admitted(false),
                                    ));
                                }
                                None => break,
                            }
                        }
                    }
                }
                if !seen_terminal {
                    return Err(emit_operator_request_error_with_json(
                        true,
                        ExitStatusCode::Runtime,
                        RequestError::new(
                            "watch_disconnected",
                            "operator watch stream ended before terminal receipt arrived",
                        )
                        .with_task_id(task_id),
                    ));
                }
                return Ok(());
            }

            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControl(ctrl),
                cli.json,
                false,
                allow_auto_launch,
                "service_unavailable",
                "could not reach resident Operator service",
                "service_unavailable",
                ExitStatusCode::Unavailable,
                true,
                Some(task_id),
                None,
            )
            .await?;
            match resp {
                IpcResponse::OperatorTask(view) => {
                    print_operator_json_line(&view)?;
                    Ok(())
                }
                IpcResponse::Busy { owner } => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Blocked,
                    RequestError::new(
                        "busy",
                        format!("resident service is busy (owner: {owner:?})"),
                    )
                    .with_task_id(task_id)
                    .with_admitted(false),
                )),
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message)
                        .with_task_id(task_id)
                        .with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("service_unavailable", "unexpected operator status response")
                        .with_task_id(task_id)
                        .with_admitted(false),
                )),
            }
        }
        OperatorAction::Steer {
            task_id,
            text,
            submission_id,
        } => {
            let sid = submission_id.unwrap_or_else(Uuid::new_v4);
            let ctrl = OperatorControl::Steer {
                task_id,
                text,
                submission_id: Some(sid),
            };
            if let Err(verr) = ctrl.validate() {
                return Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail)
                        .with_task_id(task_id)
                        .with_submission_id(sid)
                        .with_admitted(false),
                ));
            }
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControl(ctrl),
                cli.json,
                false,
                false,
                "service_unavailable",
                "could not reach resident Operator service",
                "steer_unknown",
                ExitStatusCode::Runtime,
                false,
                Some(task_id),
                Some(sid),
            )
            .await?;
            match resp {
                IpcResponse::OperatorSteered(ack) => {
                    print_operator_json_line(&ack)?;
                    Ok(())
                }
                IpcResponse::Busy { owner } => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Blocked,
                    RequestError::new(
                        "busy",
                        format!("resident service is busy (owner: {owner:?})"),
                    )
                    .with_task_id(task_id)
                    .with_submission_id(sid)
                    .with_admitted(false),
                )),
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message)
                        .with_task_id(task_id)
                        .with_submission_id(sid)
                        .with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("steer_unknown", "unexpected operator steer response")
                        .with_task_id(task_id)
                        .with_submission_id(sid),
                )),
            }
        }
        OperatorAction::Cancel { task_id } => {
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControl(OperatorControl::Cancel { task_id }),
                cli.json,
                false,
                false,
                "service_unavailable",
                "could not reach resident Operator service",
                "service_unavailable",
                ExitStatusCode::Unavailable,
                true,
                Some(task_id),
                None,
            )
            .await?;
            match resp {
                IpcResponse::OperatorTask(view) => {
                    print_operator_json_line(&view)?;
                    Ok(())
                }
                IpcResponse::Busy { owner } => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Blocked,
                    RequestError::new(
                        "busy",
                        format!("resident service is busy (owner: {owner:?})"),
                    )
                    .with_task_id(task_id)
                    .with_admitted(false),
                )),
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message)
                        .with_task_id(task_id)
                        .with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("service_unavailable", "unexpected operator cancel response")
                        .with_task_id(task_id)
                        .with_admitted(false),
                )),
            }
        }
        OperatorAction::List {
            active_only,
            cursor,
            limit,
        } => {
            let ctrl = OperatorControlV2::List {
                active_only,
                cursor,
                limit,
            };
            if let Err(verr) = ctrl.validate() {
                return Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail).with_admitted(false),
                ));
            }
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControlV2(ctrl),
                cli.json,
                true,
                allow_auto_launch,
                "service_unavailable",
                "could not reach resident Operator service",
                "service_unavailable",
                ExitStatusCode::Unavailable,
                true,
                None,
                None,
            )
            .await?;
            match resp {
                IpcResponse::OperatorControlV2(OperatorControlV2Response::List(page)) => {
                    print_operator_json_line(&page)?;
                    Ok(())
                }
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message).with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("service_unavailable", "unexpected operator list response")
                        .with_admitted(false),
                )),
            }
        }
        OperatorAction::Discover {
            scope,
            topic,
            engine,
            provider,
            target,
            refresh,
            cursor,
            limit,
        } => {
            use deskdive::daemon::{DiscoverScope, OperatorEnginePreference};
            let parsed_scope = match scope.trim().to_ascii_lowercase().as_str() {
                "summary" => DiscoverScope::Summary,
                "models" => DiscoverScope::Models,
                "targets" => DiscoverScope::Targets,
                "tools" => DiscoverScope::Tools,
                "schema" => DiscoverScope::Schema,
                other => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_request",
                            format!("unsupported discover scope '{other}'; expected summary|models|targets|tools|schema"),
                        )
                        .with_admitted(false),
                    ));
                }
            };
            let parsed_engine = match engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some(raw) if raw.eq_ignore_ascii_case("auto") => Some(OperatorEnginePreference::Auto),
                Some(raw) if raw.eq_ignore_ascii_case("byok") => Some(OperatorEnginePreference::Byok),
                Some(raw) if raw.eq_ignore_ascii_case("skydive") => {
                    Some(OperatorEnginePreference::Skydive)
                }
                Some(other) => {
                    return Err(emit_operator_request_error(
                        cli,
                        ExitStatusCode::Usage,
                        RequestError::new(
                            "invalid_request",
                            format!("unsupported engine filter '{other}'; expected auto|byok|skydive"),
                        )
                        .with_admitted(false),
                    ));
                }
            };
            let ctrl = OperatorControl::Discover {
                scope: parsed_scope,
                topic,
                engine: parsed_engine,
                provider,
                target,
                refresh,
                cursor,
                limit,
            };
            if let Err(verr) = ctrl.validate() {
                return Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(verr.code),
                    RequestError::new(verr.code, verr.detail).with_admitted(false),
                ));
            }
            let resp = send_operator_ipc(
                cli,
                &endpoint,
                IpcRequest::OperatorControl(ctrl),
                cli.json,
                false,
                allow_auto_launch,
                "service_unavailable",
                "could not reach resident Operator service",
                "service_unavailable",
                ExitStatusCode::Unavailable,
                true,
                None,
                None,
            )
            .await?;
            match resp {
                IpcResponse::OperatorDiscover(resp) => {
                    print_operator_json_line(&resp)?;
                    Ok(())
                }
                IpcResponse::Error { code, message } => Err(emit_operator_request_error(
                    cli,
                    operator_error_exit(&code),
                    RequestError::new(code, message).with_admitted(false),
                )),
                _ => Err(emit_operator_request_error(
                    cli,
                    ExitStatusCode::Runtime,
                    RequestError::new("service_unavailable", "unexpected operator discover response")
                        .with_admitted(false),
                )),
            }
        }
    }
}

fn dispatch(cli: Cli) -> Result<(), Error> {
    if let Some(config_dir) = default_config_dir() {
        crate::redact::sync_redacted_secrets_from_dir(&config_dir);
    }
    tracing_subscriber::fmt()
        .with_writer(|| crate::redact::RedactingWriter(std::io::stderr()))
        .with_ansi(false)
        .without_time()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(execute(cli))
}

fn classify(error: &Error) -> ExitStatusCode {
    if let Some(coded) = error.downcast_ref::<CodedError>() {
        return coded.exit;
    }
    if let Some(replay) = error.downcast_ref::<ReplayError>() {
        return match replay {
            ReplayError::HistoryNotFound => ExitStatusCode::Unavailable,
            ReplayError::SessionBusy { .. } | ReplayError::FreshObservationRequired { .. } => {
                ExitStatusCode::Blocked
            }
            ReplayError::InvalidTrace(_) => ExitStatusCode::Config,
            ReplayError::OverlayUnavailable(_)
            | ReplayError::Ledger(_)
            | ReplayError::Evidence(_) => ExitStatusCode::Unavailable,
        };
    }
    match error.downcast_ref::<ModelError>() {
        Some(ModelError::Config(_) | ModelError::MissingEnv { .. }) => ExitStatusCode::Config,
        Some(ModelError::Unavailable(_) | ModelError::ConfigFile { .. }) => ExitStatusCode::Unavailable,
        _ if matches!(
            error.downcast_ref::<control::ClaimError>(),
            Some(control::ClaimError::Busy(_))
        ) || matches!(
            error.downcast_ref::<deskdive::host::HostError>(),
            Some(deskdive::host::HostError::Blocked(_) | deskdive::host::HostError::Busy(_))
        ) || error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::ResourceBusy) =>
        {
            ExitStatusCode::Blocked
        }
        _ if error.is::<deskdive::host::HostError>() => ExitStatusCode::Unavailable,
        _ => ExitStatusCode::Runtime,
    }
}

pub fn run_main(bin_name: &'static str) -> ExitCode {
    run_with_args(bin_name, &std::env::args().skip(1).collect::<Vec<_>>(), false)
}

/// The desktop host already consumed its `--cli` selector.
pub fn run_desktop_cli(bin_name: &'static str, args: &[String]) -> ExitCode {
    run_with_args(bin_name, args, true)
}

fn run_with_args(bin_name: &'static str, args: &[String], desktop_host: bool) -> ExitCode {
    if args.first().is_some_and(|first| skydive_cli::is_worker_bootstrap_arg(first)) {
        return match tokio::runtime::Runtime::new() {
            Ok(runtime) => {
                let result = runtime.block_on(skydive_cli::run_worker_main(args));
                match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("{bin_name}: {}", redact_text(&error.to_string()));
                        ExitStatusCode::Runtime.into()
                    }
                }
            }
            Err(_) => ExitStatusCode::Runtime.into(),
        };
    }
    let json_requested = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--json");
    let matches = match Cli::command()
        .name(bin_name)
        .bin_name(bin_name)
        .try_get_matches_from(std::iter::once(bin_name).chain(args.iter().map(String::as_str)))
    {
        Ok(matches) => matches,
        Err(err) => {
            if err.exit_code() == 0 {
                err.exit();
            }
            if json_requested {
                let detail = redact_text(&err.render().to_string());
                println!(
                    "{}",
                    json!({"ok": false, "error": "usage", "detail": detail.trim()})
                );
            }
            let _ = err.print();
            return ExitCode::from(err.exit_code() as u8);
        }
    };
    let mut cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => {
            if json_requested {
                let detail = redact_text(&err.render().to_string());
                println!(
                    "{}",
                    json!({"ok": false, "error": "usage", "detail": detail.trim()})
                );
            }
            let _ = err.print();
            return ExitCode::from(err.exit_code() as u8);
        }
    };
    cli.desktop_host = desktop_host;
    let json_output = cli.json;
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let exit = classify(&error);
            let announce = error
                .downcast_ref::<CodedError>()
                .is_none_or(|coded| coded.announce);
            let code = error
                .downcast_ref::<CodedError>()
                .map_or(exit.name(), |coded| coded.code);
            if announce {
                let detail = redact_text(&error.to_string());
                if json_output {
                    println!(
                        "{}",
                        json!({"ok": false, "error": code, "detail": detail})
                    );
                }
                eprintln!("{bin_name}: {detail}");
            }
            exit.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_setting_does_not_keep_a_command_from_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deskdive.toml");
        std::fs::write(
            &path,
            "version = 1\n[control]\npacing = \"warp\"\nmodel_timeout_secs = 20\n",
        )
        .expect("write");
        let file = path.to_str().expect("a UTF-8 path");
        let cli = Cli::parse_from(["kikidive", "--config", file, "doctor"]);
        for app in [
            app_config(&cli).expect("diagnostics load"),
            management_app_config(&cli).expect("the service loads").1,
        ] {
            assert_eq!(app.control.model_timeout_secs, Some(20));
            assert_eq!(app.control.pacing, Default::default());
        }

        std::fs::write(&path, "version = [").expect("write");
        assert!(app_config(&cli).is_err() && management_app_config(&cli).is_err());
    }

    #[tokio::test]
    async fn r2_a01_skydive_connect_config_override_covers_explicit_and_default_legacy_paths() {
        use cua_devices_android::input::HumanizeProfile;
        use std::ffi::OsString;

        struct EnvRestore(Vec<(&'static str, Option<OsString>)>);
        impl EnvRestore {
            fn capture(keys: &[&'static str]) -> Self {
                Self(keys.iter().map(|&k| (k, std::env::var_os(k))).collect())
            }
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (k, v) in &self.0 {
                    // SAFETY: test-local env restoration at end of single-test scope.
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _env_guard = EnvRestore::capture(&[
            "KIKIDIVE_HOME",
            "RUSTCUA_CONFIG_DIR",
            "KIKI_DIVE_DEVICE_RUNTIME_FILE",
            "CPR_SKYDIVE_CLIENT_KEY",
            "SKYDIVE_OAUTH_TOKEN",
        ]);
        let lock_dir = tempfile::tempdir().expect("isolated device host lock dir");
        // SAFETY: isolated dummy key + per-test device host lock/discovery path so this unit test
        // never collides with a live user resident daemon holding the per-user DeviceHost lock.
        unsafe {
            std::env::set_var("CPR_SKYDIVE_CLIENT_KEY", "test-dummy-skydive-key");
            std::env::set_var("SKYDIVE_OAUTH_TOKEN", "test-dummy-skydive-token");
            std::env::set_var(
                "KIKI_DIVE_DEVICE_RUNTIME_FILE",
                lock_dir.path().join("device-ipc.runtime.json"),
            );
            std::env::remove_var("RUSTCUA_CONFIG_DIR");
        }

        let legacy_only_dir = tempfile::tempdir().expect("legacy only dir");
        let both_dir = tempfile::tempdir().expect("both dir");
        let other_dir = tempfile::tempdir().expect("other dir");

        // (d) Legacy-only dir: ONLY `deskdive.toml` (Fast), NO `config.toml`.
        let legacy_only_file = legacy_only_dir.path().join("deskdive.toml");
        std::fs::write(
            &legacy_only_file,
            "version = 1\n[android]\nhumanize_profile = \"fast\"\n",
        )
        .expect("write legacy_only deskdive.toml");

        // (c) Primary+legacy dir: `config.toml` = Fast, `deskdive.toml` = Raw.
        std::fs::write(
            both_dir.path().join("config.toml"),
            "version = 1\n[android]\nhumanize_profile = \"fast\"\n",
        )
        .expect("write both config.toml");
        std::fs::write(
            both_dir.path().join("deskdive.toml"),
            "version = 1\n[android]\nraw_touch_mode = true\n",
        )
        .expect("write both deskdive.toml");

        // (a) Explicit other dir: `config.toml` = Stealth.
        let other_cfg = other_dir.path().join("config.toml");
        std::fs::write(
            &other_cfg,
            "version = 1\n[android]\nhumanize_profile = \"stealth\"\n",
        )
        .expect("write other config.toml");

        async fn build_profile_via_production_chain(
            cli: &Cli,
            ipc_dir: &std::path::Path,
        ) -> (PathBuf, Option<PathBuf>, HumanizeProfile) {
            let ipc = ipc_dir.join("dummy.ipc");
            let (mgmt_path, app) = management_app_config(cli).expect("management config");
            let cfg_override = resolve_skydive_connect_config_override(cli, mgmt_path.clone());
            let runtime = skydive_cli::build_production_runtime(
                &app,
                ipc,
                SkydiveConnectCliOverrides {
                    config_path: cfg_override.clone(),
                    endpoint: Some("http://127.0.0.1:9".to_owned()),
                    headless: true,
                    surfaces: Some("phone:auto".to_owned()),
                    skip_audio_uplink: true,
                    in_memory_state_store: true,
                    ..SkydiveConnectCliOverrides::default()
                },
            )
            .await
            .expect("build_production_runtime");
            let phone_handle = runtime
                .mounted_phone_runtime
                .expect("mounted_phone_runtime");
            let profile = phone_handle
                .in_process_runtime()
                .expect("in-process phone runtime")
                .android_adapter()
                .expect("android adapter")
                .config()
                .humanize_profile;
            phone_handle.dispose().await;
            (mgmt_path, cfg_override, profile)
        }

        // Case (d): Omitted `--config` in a legacy-only default directory (ONLY `deskdive.toml=Fast`,
        // NO `config.toml`). Run FIRST before any global shared runtime is installed so the real
        // `build_production_runtime -> attach_or_local_for_config(None) -> resolve_readable_config_toml`
        // cold path is exercised end-to-end!
        // SAFETY: test-local KIKIDIVE_HOME pointing to isolated temp dir.
        unsafe {
            std::env::set_var("KIKIDIVE_HOME", legacy_only_dir.path());
        }
        let cli_d = Cli::parse_from([
            "kikidive",
            "skydive",
            "connect",
            "--headless",
            "--surfaces",
            "phone:auto",
        ]);
        let (mgmt_d, override_d, profile_d) =
            build_profile_via_production_chain(&cli_d, legacy_only_dir.path()).await;
        assert_eq!(
            mgmt_d,
            legacy_only_dir.path().join("config.toml"),
            "management_app_config retains its future write target contract"
        );
        assert!(
            override_d.is_none(),
            "omitted --config must forward None instead of nonexistent management write path"
        );
        assert_eq!(
            profile_d,
            HumanizeProfile::Fast,
            "case (d): omitted --config with legacy-only deskdive.toml MUST read Fast (not Balanced!)"
        );
        // Falsifiability check: prove that forwarding `Some(&mgmt_d)` (the pre-fix bug) would
        // silently fall back to `Balanced` because `legacy_only_dir/config.toml` does not exist.
        let buggy_handle =
            crate::surfaces::phone::PhoneRuntimeHandle::open_or_attach_with_config(&mgmt_d, false)
                .await
                .expect("buggy handle");
        let buggy_profile = buggy_handle
            .in_process_runtime()
            .expect("buggy in-process rt")
            .android_adapter()
            .expect("buggy adapter")
            .config()
            .humanize_profile;
        buggy_handle.dispose().await;
        assert_eq!(
            buggy_profile,
            HumanizeProfile::Balanced,
            "falsifier: nonexistent management write path alone falls back to Balanced"
        );

        // Case (a): Explicit `--config <other>/config.toml` (Stealth) while default dir has
        // `config.toml=Fast` + `deskdive.toml=Raw` -> MUST read Stealth.
        // SAFETY: test-local KIKIDIVE_HOME pointing to isolated temp dir.
        unsafe {
            std::env::set_var("KIKIDIVE_HOME", both_dir.path());
        }
        let cli_a = Cli::parse_from([
            "kikidive",
            "--config",
            other_cfg.to_str().expect("utf8 path"),
            "skydive",
            "connect",
            "--headless",
            "--surfaces",
            "phone:auto",
        ]);
        let (_, override_a, profile_a) =
            build_profile_via_production_chain(&cli_a, other_dir.path()).await;
        assert_eq!(override_a, Some(std::path::absolute(&other_cfg).expect("abs")));
        assert_eq!(
            profile_a,
            HumanizeProfile::Stealth,
            "case (a): explicit --config <other>/config.toml MUST load Stealth"
        );

        // Case (b): Explicit `--config <legacy_only_dir>/deskdive.toml` (Fast) -> MUST read Fast.
        let cli_b = Cli::parse_from([
            "kikidive",
            "--config",
            legacy_only_file.to_str().expect("utf8 path"),
            "skydive",
            "connect",
            "--headless",
            "--surfaces",
            "phone:auto",
        ]);
        let (_, override_b, profile_b) =
            build_profile_via_production_chain(&cli_b, legacy_only_dir.path()).await;
        assert_eq!(
            override_b,
            Some(std::path::absolute(&legacy_only_file).expect("abs"))
        );
        assert_eq!(
            profile_b,
            HumanizeProfile::Fast,
            "case (b): explicit --config <dir>/deskdive.toml MUST load Fast"
        );

        // Case (c): Omitted `--config` in `both_dir` (`config.toml=Fast`, `deskdive.toml=Raw`) ->
        // production handoff yields `None`, `resolve_readable_config_toml` selects `config.toml`
        // over legacy `deskdive.toml`, and loads Fast (NOT Raw).
        let cli_c = Cli::parse_from([
            "kikidive",
            "skydive",
            "connect",
            "--headless",
            "--surfaces",
            "phone:auto",
        ]);
        let (mgmt_c, app_c) = management_app_config(&cli_c).expect("management config both_dir");
        let _ = app_c;
        let override_c = resolve_skydive_connect_config_override(&cli_c, mgmt_c);
        assert!(
            override_c.is_none(),
            "case (c): omitted --config must pass None into default readable resolution"
        );
        let (readable_c, is_legacy_c) =
            deskdive::config::resolve_readable_config_toml(both_dir.path())
                .expect("resolve both_dir readable config");
        assert!(!is_legacy_c && readable_c == both_dir.path().join("config.toml"));
        let handle_c = crate::surfaces::phone::PhoneRuntimeHandle::open_or_attach_with_config(
            &readable_c,
            false,
        )
        .await
        .expect("both_dir handle");
        let profile_c = handle_c
            .in_process_runtime()
            .expect("both_dir in-process rt")
            .android_adapter()
            .expect("both_dir adapter")
            .config()
            .humanize_profile;
        handle_c.dispose().await;
        assert_eq!(
            profile_c,
            HumanizeProfile::Fast,
            "case (c): omitted --config with both config.toml=Fast and deskdive.toml=Raw MUST load Fast (not Raw)"
        );
    }

    #[test]
    fn local_daemon_process_preserves_headless_flag_for_run_cold_start() {
        let cli = Cli::parse_from(["kikidive", "--json", "run", "--prompt", "hi", "--headless"]);
        let Command::Run(run_args) = &cli.command else {
            panic!("expected Run command");
        };
        assert!(run_args.headless);
        assert!(LocalDaemonProcess::from_cli(&cli, run_args.headless).headless);

        let cli_gui = Cli::parse_from(["kikidive", "--json", "run", "--prompt", "hi"]);
        let Command::Run(gui_args) = &cli_gui.command else {
            panic!("expected Run command");
        };
        assert!(!gui_args.headless);
        assert!(!LocalDaemonProcess::from_cli(&cli_gui, gui_args.headless).headless);
    }

    #[test]
    fn cli_run_parses_reasoning_effort_provider_model_and_overrides_without_mutating_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let toml_path = tmp.path().join("deskdive.toml");
        let original_toml = r#"
version = 1

[providers.ds_flash]
kind = "deepseek"
model = "deepseek-flash"
reasoning_effort = "high"

[providers.ds_pro]
kind = "deepseek"
model = "deepseek-v4-pro"
reasoning_effort = "low"

[routing]
brain = "ds_flash"
"#;
        std::fs::write(&toml_path, original_toml).expect("write toml");
        let app = deskdive::config::AppConfig::from_file(&toml_path).expect("load toml");

        for (effort_arg, expected_effort, expected_thinking) in [
            ("off", "none", Some(false)),
            ("low", "low", Some(true)),
            ("high", "high", Some(true)),
        ] {
            let cli = Cli::try_parse_from([
                "kikidive",
                "--json",
                "run",
                "--prompt",
                "check screen",
                "--reasoning-effort",
                effort_arg,
                "--provider",
                "ds_pro",
                "--model",
                "deepseek-flash",
            ])
            .expect("parse run args");
            let Command::Run(run_args) = &cli.command else {
                panic!("expected Run command");
            };
            assert_eq!(run_args.reasoning_effort.as_deref(), Some(effort_arg));
            assert_eq!(run_args.provider.as_deref(), Some("ds_pro"));
            assert_eq!(run_args.model.as_deref(), Some("deepseek-flash"));

            let overridden = apply_run_overrides(&app, run_args).expect("apply overrides");
            let brain = BrainConfig::from_app(&overridden).expect("resolve brain config");
            let route = brain.route().expect("brain route");
            assert_eq!(route.provider_name, "ds_pro");
            assert_eq!(route.model.as_deref(), Some("deepseek-flash"));
            assert_eq!(route.reasoning_effort.as_deref(), Some(expected_effort));
            assert_eq!(route.thinking, expected_thinking);
            assert!(route.supports_vision(), "deepseek-flash must support vision");
        }

        // Disk config must remain untouched.
        let on_disk = std::fs::read_to_string(&toml_path).expect("read toml");
        assert_eq!(on_disk, original_toml);
    }

    #[test]
    fn cli_run_json_serializes_telemetry_fields_without_secrets_or_reasoning_text() {
        let task_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let result = brain_run::BrainRunResult {
            task_id,
            session_id,
            route: "ds_flash/deepseek-flash".into(),
            provider: "ds_flash".into(),
            model: "deepseek-flash".into(),
            local_only: false,
            completed: true,
            verified: false,
            verification_evidence: Vec::new(),
            hit_round_limit: false,
            summary: "Done".into(),
            actions_planned: 2,
            actions_executed: 2,
            cost_micro_usd: 0,
            usage: json!({
                "input_tokens": 1200,
                "cached_input_tokens": 800,
                "output_tokens": 150,
                "reasoning_tokens": 60,
                "total_tokens": 1350,
            }),
            evidence: crate::replay::B1TaskEvidence {
                schema_version: crate::replay::B1_EVIDENCE_SCHEMA_VERSION,
                task_id,
                session_id,
                timestamp_ms: 1000,
                model_route: crate::replay::B1ModelRoute {
                    role: "brain".into(),
                    provider: "ds_flash".into(),
                    model: "deepseek-flash".into(),
                },
                cost_micro_usd: 0,
                action_receipt: None,
                replay: None,
            },
            replay_completed: false,
            replay_elapsed_ms: 0,
            stopped: false,
            warnings: Vec::new(),
        };
        let telemetry = brain_run::BrainRunTelemetry {
            provider: "ds_flash".into(),
            model: "deepseek-flash".into(),
            reasoning_effort: Some("low".into()),
            thinking_enabled: true,
            prompt_tokens: 1200,
            completion_tokens: 150,
            reasoning_tokens: 60,
            cached_tokens: 800,
            elapsed_ms: 1450,
            reasoning_ttft_ms: Some(90),
            thinking_to_visible_ms: Some(90),
            first_visible_text_ms: Some(180),
            first_complete_tool_call_ms: Some(360),
            first_action_ms: Some(420),
            first_verified_effect_ms: Some(590),
            completed_ms: Some(1450),
            turns: 2,
            steps_executed: 2,
        };
        let serialized = brain_run::serialize_run_json(&result, &telemetry).expect("serialize");
        let t = serialized.get("telemetry").expect("telemetry object");
        assert_eq!(t["provider"], "ds_flash");
        assert_eq!(t["model"], "deepseek-flash");
        assert_eq!(t["reasoning_effort"], "low");
        assert_eq!(t["thinking_enabled"], true);
        assert_eq!(t["prompt_tokens"], 1200);
        assert_eq!(t["completion_tokens"], 150);
        assert_eq!(t["reasoning_tokens"], 60);
        assert_eq!(t["cached_tokens"], 800);
        assert_eq!(t["elapsed_ms"], 1450);
        assert_eq!(t["reasoning_ttft_ms"], 90);
        assert_eq!(t["thinking_to_visible_ms"], 90);
        assert_eq!(t["first_visible_text_ms"], 180);
        assert_eq!(t["first_complete_tool_call_ms"], 360);
        assert_eq!(t["first_action_ms"], 420);
        assert_eq!(t["first_verified_effect_ms"], 590);
        assert_eq!(t["completed_ms"], 1450);
        assert_eq!(t["turns"], 2);
        assert_eq!(t["steps_executed"], 2);
        assert!(t.get("reasoning_content").is_none());
        assert!(t.get("api_key").is_none());
    }

    #[test]
    fn daemon_start_uses_host_selector_and_product_version() {
        let mut cli = Cli::try_parse_from(["kikidive", "--config", "sample.toml", "daemon", "start"]).unwrap();
        for desktop in [false, true] {
            cli.desktop_host = desktop;
            let command = LocalDaemonProcess::from_cli(&cli, true).command(Path::new("host"));
            let mut args = command.get_args();
            if desktop {
                assert_eq!(args.next().unwrap(), "--cli");
            }
            assert_eq!(args.next().unwrap(), "--config");
            assert_eq!(args.next().unwrap(), "sample.toml");
            assert_eq!(args.next().unwrap(), "--ipc-endpoint");
            assert_eq!(args.next().unwrap(), ipc_endpoint(&cli));
            assert!(args.eq(["daemon", "run", "--headless"]));
        }
        let identity = crate::resident_daemon::default_host_identity("cli_daemon");
        assert_eq!(identity.build_version.as_deref(), Some("0.6.0"));
    }

    #[test]
    fn cli_parses_daemon_start_headless_and_operator_no_auto_launch_and_list() {
        let start_headless = Cli::try_parse_from(["kikidive", "--json", "daemon", "start", "--headless"])
            .expect("daemon start --headless must parse without exit 2");
        assert!(start_headless.json);
        match start_headless.command {
            Command::Daemon {
                action: DaemonAction::Start { headless },
            } => assert!(headless),
            _ => panic!("expected DaemonAction::Start"),
        }

        let start_default = Cli::try_parse_from(["kikidive", "daemon", "start"])
            .expect("daemon start without --headless must remain valid");
        match start_default.command {
            Command::Daemon {
                action: DaemonAction::Start { headless },
            } => assert!(!headless),
            _ => panic!("expected DaemonAction::Start"),
        }

        let op_no_launch = Cli::try_parse_from([
            "kikidive",
            "operator",
            "discover",
            "--scope",
            "targets",
            "--no-auto-launch",
        ])
        .expect("operator discover --no-auto-launch must parse");
        match op_no_launch.command {
            Command::Operator {
                no_auto_launch,
                action: OperatorAction::Discover { scope, .. },
            } => {
                assert!(no_auto_launch);
                assert_eq!(scope, "targets");
            }
            _ => panic!("expected OperatorAction::Discover"),
        }

        let op_list = Cli::try_parse_from([
            "kikidive",
            "operator",
            "--no-auto-launch",
            "list",
            "--active-only",
        ])
        .expect("operator --no-auto-launch list --active-only must parse");
        match op_list.command {
            Command::Operator {
                no_auto_launch,
                action: OperatorAction::List { active_only, .. },
            } => {
                assert!(no_auto_launch);
                assert!(active_only);
            }
            _ => panic!("expected OperatorAction::List"),
        }
    }

    #[test]
    fn mcp_print_config_renders_claude_cursor_codex_and_generic_with_flag_passthrough_and_clean_paths() {
        let fake_exe = if cfg!(windows) {
            PathBuf::from(r"\\?\C:\Users\tester\.kikidive\bin\kikidive.exe")
        } else {
            PathBuf::from("/usr/local/bin/kikidive")
        };
        let cfg_file = if cfg!(windows) {
            PathBuf::from(r"C:\Users\tester\.kikidive\deskdive.toml")
        } else {
            PathBuf::from("/home/tester/.kikidive/deskdive.toml")
        };
        let ep = if cfg!(windows) {
            PathBuf::from(r"\\.\pipe\kikidive-test-c1")
        } else {
            PathBuf::from("/tmp/kikidive-test-c1.sock")
        };

        for (client_arg, expected_client) in [
            ("generic", McpClientFormat::Generic),
            ("claude", McpClientFormat::Claude),
            ("cursor", McpClientFormat::Cursor),
        ] {
            let cli = Cli::try_parse_from([
                "kikidive",
                "--config",
                cfg_file.to_str().unwrap(),
                "--ipc-endpoint",
                ep.to_str().unwrap(),
                "mcp",
                "--print-config",
                "--client",
                client_arg,
                "--headless",
                "--no-auto-launch",
            ])
            .expect("parse mcp --print-config");
            let Command::Mcp(ref args) = cli.command else {
                panic!("expected Command::Mcp");
            };
            assert_eq!(args.client, expected_client);
            let out = render_mcp_config(&fake_exe, &cli, args).expect("render json");
            let v: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
            let entry = &v["mcpServers"]["kiki-dive"];
            assert_eq!(entry["type"], "stdio");
            let cmd = entry["command"].as_str().expect("command string");
            assert!(
                !cmd.starts_with(r"\\?\"),
                "Windows verbatim prefix must be stripped: {cmd}"
            );
            let rendered_args: Vec<&str> = entry["args"]
                .as_array()
                .expect("args array")
                .iter()
                .map(|s| s.as_str().expect("arg str"))
                .collect();
            assert_eq!(rendered_args[0], "mcp");
            assert!(rendered_args.contains(&"--config"));
            assert!(rendered_args.contains(&"--ipc-endpoint"));
            assert!(rendered_args.contains(&ep.to_str().unwrap()));
            assert!(rendered_args.contains(&"--headless"));
            assert!(rendered_args.contains(&"--no-auto-launch"));
            assert!(
                rendered_args.iter().all(|a| !a.starts_with(r"\\?\")),
                "no arg may retain \\\\?\\ prefix: {rendered_args:?}"
            );
        }

        // Codex TOML export
        let cli_codex = Cli::try_parse_from([
            "kikidive",
            "--config",
            cfg_file.to_str().unwrap(),
            "mcp",
            "--print-config",
            "--client",
            "codex",
            "--headless",
        ])
        .expect("parse codex mcp --print-config");
        let Command::Mcp(ref codex_args) = cli_codex.command else {
            panic!("expected Command::Mcp");
        };
        assert_eq!(codex_args.client, McpClientFormat::Codex);
        let toml_out = render_mcp_config(&fake_exe, &cli_codex, codex_args).expect("render toml");
        assert!(toml_out.starts_with("[mcp_servers.kiki-dive]\n"));
        let cmd_line = toml_out
            .lines()
            .find_map(|l| l.strip_prefix("command = "))
            .expect("codex command line");
        let cmd: String = serde_json::from_str(cmd_line).expect("valid TOML basic string");
        assert!(!cmd.starts_with(r"\\?\"));
        let args_line = toml_out
            .lines()
            .find_map(|l| l.strip_prefix("args = "))
            .expect("codex args line");
        let args_arr: Vec<String> = serde_json::from_str(args_line).expect("valid TOML string array");
        assert_eq!(args_arr[0], "mcp");
        assert!(args_arr.iter().any(|a| a == "--config"));
        assert!(args_arr.iter().any(|a| a == "--headless"));
        assert!(!args_arr.iter().any(|a| a == "--no-auto-launch"));
    }

    #[test]
    fn operator_capability_error_classifies_old_host_v1_only_and_v2_with_host_hint() {
        let old_host = deskdive::daemon::DaemonStatus {
            session: deskdive::control::ControlStatus {
                state: deskdive::control::SessionState::Ready,
                session_id: "test-session".into(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                review_id: None,
                execution_epoch: deskdive::control::ExecutionEpoch(1),
                grant_owner: None,
            },
            grant_owner: None,
            settings: Default::default(),
            active_route: None,
            active_jobs: 0,
            permission_pending: false,
            instance: Some(deskdive::daemon::InstanceMetadata {
                pid: 38700,
                nonce: uuid::Uuid::from_u128(1),
                protocol_version: 2,
            }),
            recording: Default::default(),
            watch: Default::default(),
            voice_device: Default::default(),
            config_issues: Vec::new(),
            config_error: None,
            operator_version: None,
            operator_versions: Vec::new(),
            operator_capabilities: Vec::new(),
            config_path: None,
            device_ipc_endpoint: None,
            device_protocol_version: None,
            device_capabilities: Vec::new(),
            runtime_instance_id: None,
            host_kind: Some("desktop_gui".into()),
            host_exe: Some(r"C:\Users\tester\.kikidive\bin\kiki-dive.exe".into()),
            build_version: Some(env!("CARGO_PKG_VERSION").into()),
        };
        // 1. Old v2 IPC daemon with NO Operator
        let (code_v1, detail_v1) =
            classify_operator_capability_error(&old_host, false).expect("must reject old host");
        assert_eq!(code_v1, "operator_unavailable");
        assert!(detail_v1.contains("host_kind=desktop_gui"));
        assert!(detail_v1.contains("pid=38700"));
        assert!(detail_v1.contains("kiki-dive.exe"));

        // 2. v1-only Operator daemon
        let mut v1_only = old_host.clone();
        v1_only.operator_version = Some(1);
        v1_only.operator_versions = vec![1];
        assert!(
            classify_operator_capability_error(&v1_only, false).is_none(),
            "v1-only daemon satisfies v1 request"
        );
        let (code_v2, detail_v2) =
            classify_operator_capability_error(&v1_only, true).expect("must reject v2 on v1-only");
        assert_eq!(code_v2, "operator_v2_unsupported");
        assert!(detail_v2.contains("pid=38700"));

        // 3. Current v2 daemon
        let mut v2_ok = v1_only.clone();
        v2_ok.operator_versions = vec![1, 2];
        assert!(classify_operator_capability_error(&v2_ok, false).is_none());
        assert!(classify_operator_capability_error(&v2_ok, true).is_none());
    }

    #[test]
    fn cli_parses_doctor_no_hud_flag() {
        let cli = Cli::try_parse_from(["kikidive", "doctor", "--no-hud", "--all-routes", "--json"])
            .expect("doctor --no-hud should parse");
        match cli.command {
            Command::Doctor(args) => {
                assert!(args.no_hud);
                assert!(args.all_routes);
                assert!(cli.json);
            }
            _ => panic!("expected Command::Doctor"),
        }
    }

    #[tokio::test]
    async fn offline_operator_run_returns_service_unavailable_not_operator_unavailable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let task_file = tmp.path().join("contract.json");
        std::fs::write(
            &task_file,
            serde_json::json!({
                "schema_version": 1,
                "goal": "smoke offline classification",
                "mode": "read_only",
                "acceptance_criteria": [{ "id": "c1", "description": "done" }]
            })
            .to_string(),
        )
        .expect("write task json");
        let missing_pipe = PathBuf::from(format!(
            r"\\.\pipe\kikidive-ux02-offline-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let cli = Cli::try_parse_from([
            "kikidive",
            "--json",
            "--ipc-endpoint",
            missing_pipe.to_str().unwrap(),
            "operator",
            "--no-auto-launch",
            "run",
            "--task",
            task_file.to_str().unwrap(),
            "--detach",
        ])
        .expect("parse offline operator run");
        let (action, no_auto_launch) = match cli.command.clone() {
            Command::Operator {
                no_auto_launch,
                action,
            } => (action, no_auto_launch),
            _ => panic!("expected Command::Operator"),
        };
        let err = operator_command(&cli, action, no_auto_launch)
            .await
            .expect_err("offline operator run must fail");
        let coded = err
            .downcast_ref::<CodedError>()
            .expect("expected CodedError");
        assert_eq!(coded.exit, ExitStatusCode::Unavailable);
    }

    #[tokio::test]
    async fn micro_b_steer_commit_failure_carries_the_receiving_task_through_cli_json() {
        use deskdive::daemon::{
            OperatorPreparedRun, OperatorRunContext, OperatorRunner, OperatorStartError, OperatorSteerCommand,
            OperatorSteerError, OperatorSteerSink, SteerDelivery,
        };
        use futures::future::BoxFuture;

        // Run the CLI in a child so its real stdout is independently observable under libtest.
        if let Ok(pipe) = std::env::var("KIKIDIVE_STEER_TEST_PIPE") {
            let cli = Cli::parse_from([
                "kikidive", "--json", "--ipc-endpoint", &pipe, "operator", "--no-auto-launch", "run",
                "--task", "steer.json",
            ]);
            assert_eq!(classify(&execute(cli).await.unwrap_err()), ExitStatusCode::Runtime);
            return;
        }
        struct Sink(tokio::sync::mpsc::UnboundedSender<OperatorSteerCommand>);
        impl OperatorSteerSink for Sink {
            fn steer(&self, cmd: OperatorSteerCommand) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
                self.0.send(cmd).unwrap();
                Box::pin(async { Ok(SteerDelivery::Forwarded) })
            }
        }
        struct Runner(Arc<Sink>);
        impl OperatorRunner for Runner {
            fn prepare(&self, _: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
                Ok(OperatorPreparedRun {
                    engine: deskdive::daemon::OperatorEngine::Skydive,
                    binding: None,
                    effective_timeout_ms: None,
                    steer_sink: self.0.clone(),
                    run: Box::pin(std::future::pending()),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (server, pipe) = isolated_cli_server(dir.path().join("config.toml"), &AppConfig::default()).await;
        let server = server.with_operator(Arc::new(Runner(Arc::new(Sink(tx)))));
        let ipc = deskdive::daemon::spawn_ipc_server(pipe.clone(), server.clone()).unwrap();
        let client = LocalIpcClient::new(pipe.clone());
        let request = serde_json::from_value(json!({"contract": {
            "schema_version": 2, "engine": "skydive", "goal": "receive steer", "mode": "observe",
            "target": "phone:Z", "acceptance_criteria": [{"id":"c1", "description":"read status"}]
        }})).unwrap();
        let start = client.request(IpcRequest::OperatorRunV2(request)).await.unwrap();
        let IpcResponse::OperatorRunV2(ack) = start else { panic!("{start:?}") };
        let db = rusqlite::Connection::open(dir.path().join("run/operator/index.sqlite3")).unwrap();
        db.execute_batch("CREATE TRIGGER fail_rev BEFORE UPDATE OF rev ON turns BEGIN SELECT RAISE(ABORT, 'rev_write_denied'); END;").unwrap();
        for preallocate in [false, true] {
            let submission = Uuid::new_v4();
            let mut envelope = json!({
                "session_id": ack.session_id, "expected_task_id": ack.task_id, "delivery_mode":"steer",
                "message":"inspect status", "submission_id": submission,
            });
            if preallocate {
                envelope["task_id"] = json!(Uuid::new_v4());
            }
            std::fs::write(dir.path().join("steer.json"), envelope.to_string()).unwrap();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            child
                .current_dir(dir.path())
                .kill_on_drop(true)
                .args([
                    "--exact",
                    "cli_entry::tests::micro_b_steer_commit_failure_carries_the_receiving_task_through_cli_json",
                    "--nocapture",
                ])
                .env("KIKIDIVE_STEER_TEST_PIPE", &pipe)
                .env("KIKIDIVE_HOME", dir.path());
            #[cfg(windows)]
            child.creation_flags(0x0800_0000);
            let out = tokio::time::timeout(std::time::Duration::from_secs(12), child.output())
                .await
                .unwrap()
                .unwrap();
            let stdout = String::from_utf8(out.stdout).unwrap();
            assert!(out.status.success(), "{stdout} {}", String::from_utf8_lossy(&out.stderr));
            let result = stdout
                .lines()
                .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .unwrap_or_else(|| panic!("{stdout}"));
            assert_eq!(result["error"], "steer_persist_failed");
            assert_eq!(result["ok"], false);
            assert_eq!(result["admitted"], true);
            assert_eq!(result["task_id"], json!(ack.task_id));
            assert_eq!(result["submission_id"], json!(submission));
            assert!(result["detail"].as_str().unwrap().contains("rev_write_denied"));
            assert_eq!(received.try_recv().unwrap().submission_id, submission);
            assert!(received.try_recv().is_err());
        }
        server.cancellation_token().cancel();
        ipc.await.unwrap().unwrap();
        server.release_operator_store();
    }

    #[test]
    fn w3c_steer_persist_failed_preserves_delivery_and_ids() {
        let task = Uuid::new_v4();
        let submission = Uuid::new_v4();
        for (code, admitted) in [
            ("steer_persist_failed", Some(true)),
            ("steer_timeout", None),
            ("task_cancelling", None),
            ("invalid_request", Some(false)),
            ("id_conflict", Some(false)),
        ] {
            let err = submission_error(code, "test".into(), Some(task), Some(submission));
            assert_eq!(err.admitted, admitted);
            assert_eq!(err.task_id, Some(task));
            assert_eq!(err.submission_id, Some(submission));
        }
    }

    #[tokio::test]
    async fn w3c_explicit_config_and_local_release_never_clear_another_authority() {
        use crate::resident_daemon::*;
        use cua_contract::{DomainArbiter, PhysicalDomainKey};
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.toml");
        let b = dir.path().join("B.toml");
        for path in [&a, &b] {
            std::fs::write(path, "version = 1\n").unwrap();
        }
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\w3c-cli-{}", Uuid::new_v4()))
        } else {
            dir.path().join("ipc.sock")
        };
        let (server, mounted) = launch_resident_with_host(
            Default::default(),
            Default::default(),
            Some(dir.path().to_owned()),
            a.clone(),
            true,
            false,
            Backends {
                desktop: Some(Arc::new(desktop::FakeDesktop::new())),
                audio: Some(Arc::new(deskdive::audio::MockAudio::new())),
                ..Default::default()
            },
            &pipe,
        )
        .await
        .unwrap();
        let host = mounted.host();
        let rt = host.runtime().unwrap();
        let task = spawn_resident_ipc_servers(pipe.clone(), server.clone(), mounted)
            .await
            .unwrap();
        let invoke = |cfg: &Path, args: &[&str]| {
            let mut cli = Cli::parse_from(["kikidive", "--json"].into_iter().chain(args.iter().copied()));
            cli.config = Some(cfg.into());
            cli.ipc_endpoint = Some(pipe.clone());
            execute(cli)
        };
        let on = ["targets", "takeover", "on", "--target", "local:primary"];
        let off = ["targets", "takeover", "off", "--target", "local:primary"];
        let clear = ["estop", "clear"];
        let initial = resident_status(&pipe).await.unwrap().session.state;
        for legacy in [false, true] {
            let mut doc = host.discovery().unwrap().clone();
            if legacy {
                doc.config_path = None;
            }
            doc.write_atomic(&crate::device_runtime_file::resolve_device_runtime_file_path(&a))
                .unwrap();
            for args in [
                &on[..],
                &off[..],
                &clear[..],
                &["estop", "status"],
                &["targets", "takeover", "status"],
            ] {
                let err = invoke(&b, args).await.unwrap_err();
                assert_eq!(classify(&err), ExitStatusCode::Config);
                assert_eq!(resident_status(&pipe).await.unwrap().session.state, initial);
            }
            assert!(cua_cli::connect_trusted_device_ipc(&pipe, Some(&b)).await.is_none());
        }
        invoke(&a, &on).await.unwrap();
        assert_eq!(
            rt.arbiter().control_state(&PhysicalDomainKey::Local).holder,
            cua_devices::ControlHolder::Human
        );
        rt.emergency_stop("test").await;
        invoke(&a, &off).await.unwrap();
        assert_ne!(
            rt.arbiter().control_state(&PhysicalDomainKey::Local).holder,
            cua_devices::ControlHolder::Human
        );
        assert!(rt.arbiter().is_emergency_latched());
        LocalIpcClient::new(pipe.clone()).request(IpcRequest::Resume).await.unwrap();
        assert!(rt.arbiter().is_emergency_latched(), "Resume must not clear the global latch");
        invoke(&a, &clear).await.unwrap();
        assert!(!rt.arbiter().is_emergency_latched());
        dispose_host(&host).await.unwrap();
        assert!(resident_status(&pipe).await.is_ok());
        assert!(invoke(&a, &off).await.is_err());
        assert!(invoke(&a, &clear).await.is_err());
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }

    async fn spawn_isolated_cli_daemon(
        config_path: PathBuf,
        app: &AppConfig,
    ) -> (tokio::task::JoinHandle<io::Result<()>>, PathBuf) {
        let (server, pipe) = isolated_cli_server(config_path, app).await;
        let handle = deskdive::daemon::spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");
        (handle, pipe)
    }

    async fn isolated_cli_server(
        config_path: PathBuf,
        app: &AppConfig,
    ) -> (deskdive::daemon::DaemonServer, PathBuf) {
        let env_dir = config_path.parent().expect("config parent").to_path_buf();
        let desktop: Arc<dyn deskdive::desktop::DesktopBackend> =
            Arc::new(deskdive::desktop::FakeDesktop::new());
        let overlay: Arc<dyn deskdive::overlay::Overlay> =
            Arc::new(deskdive::overlay::NoopOverlay::new());
        let env_store = deskdive::config::EnvFileStore::new(env_dir.join("env"));
        let mut runtime_app = app.clone();
        crate::resident_daemon::configure_host_roles(&mut runtime_app, &env_store, false).unwrap();
        let models =
            deskdive::models::routing::build_models_for_app(&runtime_app, &env_store).unwrap();
        let control = deskdive::control::ControlHandle::start_with_runtime(
            deskdive::control::ControlConfig::from(&runtime_app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            deskdive::control::ControlRuntime::default(),
        )
        .await
        .expect("control handle");
        let ledger = Arc::new(deskdive::telemetry::JsonlLedger::new(env_dir.join("ledger")).unwrap());
        let server = deskdive::daemon::DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &runtime_app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\kikidive-j2-2-{}",
                uuid::Uuid::new_v4().simple()
            ))
        } else {
            env_dir.join(format!("daemon-{}.sock", uuid::Uuid::new_v4().simple()))
        };
        (server, pipe)
    }

    #[tokio::test]
    async fn cli_config_toml_unification_covers_empty_legacy_coexist_and_explicit_missing() {
        let cli_default = Cli::parse_from(["kikidive", "daemon", "run", "--headless"]);

        // 1. Empty directory: resolves target to config.toml; UpdateSettings writes config.toml only.
        let empty_dir = tempfile::tempdir().expect("tempdir");
        let (empty_cfg_path, empty_app) =
            management_app_config_in_dir(&cli_default, Some(empty_dir.path()))
                .expect("empty dir resolution");
        assert_eq!(
            empty_cfg_path,
            empty_dir.path().join(deskdive::config::PRIMARY_CONFIG_FILE_NAME)
        );
        assert!(empty_app.ui.feedback.pointer_trail);

        let (handle1, pipe1) = spawn_isolated_cli_daemon(empty_cfg_path.clone(), &empty_app).await;
        let client1 = LocalIpcClient::new(pipe1);
        let resp1 = client1
            .request(IpcRequest::UpdateSettings(deskdive::daemon::RuntimeSettingsPatch {
                motion_trail: Some(false),
                ..Default::default()
            }))
            .await
            .expect("ipc update settings");
        assert!(
            matches!(resp1, IpcResponse::Settings(ref s) if !s.motion_trail),
            "expected Settings with motion_trail=false, got {resp1:?}"
        );
        let IpcResponse::Status(status1) =
            client1.request(IpcRequest::Status).await.expect("status")
        else {
            panic!("expected Status");
        };
        assert!(!status1.settings.motion_trail);
        assert_eq!(
            status1.config_path.as_deref(),
            Some(empty_cfg_path.to_string_lossy().as_ref())
        );
        let _ = client1.request(IpcRequest::Shutdown).await;
        handle1.abort();

        assert!(empty_cfg_path.exists(), "empty dir must write config.toml");
        assert!(
            !empty_dir.path().join("deskdive.toml").exists(),
            "empty dir must never create legacy deskdive.toml"
        );
        let readback1 =
            deskdive::config::load_app_config_lenient(&empty_cfg_path).expect("parse config.toml");
        assert!(!readback1.config.ui.feedback.pointer_trail);

        // 2. Legacy-only deskdive.toml: reads legacy values, hot reload preserves them,
        //    and first write losslessly migrates into config.toml while keeping deskdive.toml intact.
        let legacy_dir = tempfile::tempdir().expect("tempdir");
        let legacy_file = legacy_dir.path().join("deskdive.toml");
        let legacy_primary = legacy_dir.path().join("config.toml");
        let legacy_src = concat!(
            "# legacy-preserve\n",
            "version = 1\n",
            "custom_tag = \"keep-me\"\n",
            "[control.coexistence]\n",
            "deadband_px = 18\n",
            "[ui]\n",
            "motion_trail = false\n",
            "[ui.feedback]\n",
            "pointer_trail = false\n",
        );
        std::fs::write(&legacy_file, legacy_src).expect("write legacy");
        let (legacy_cfg_path, legacy_app) =
            management_app_config_in_dir(&cli_default, Some(legacy_dir.path()))
                .expect("legacy resolution");
        assert_eq!(legacy_cfg_path, legacy_primary);
        assert_eq!(legacy_app.control.coexistence.deadband_px, 18);
        assert!(!legacy_app.ui.feedback.pointer_trail);

        let (handle2, pipe2) = spawn_isolated_cli_daemon(legacy_cfg_path.clone(), &legacy_app).await;
        let client2 = LocalIpcClient::new(pipe2);
        // Hot-reload before any write must read legacy values rather than resetting to defaults.
        let apply2 = client2
            .request(IpcRequest::ControlApplyConfig)
            .await
            .expect("control apply");
        assert!(
            !matches!(apply2, IpcResponse::Error { .. }),
            "hot reload from legacy deskdive.toml must succeed, got {apply2:?}"
        );
        let resp2 = client2
            .request(IpcRequest::UpdateSettings(deskdive::daemon::RuntimeSettingsPatch {
                motion_trail: Some(true),
                ..Default::default()
            }))
            .await
            .expect("update settings");
        assert!(
            matches!(resp2, IpcResponse::Settings(ref s) if s.motion_trail),
            "expected Settings with motion_trail=true, got {resp2:?}"
        );
        let IpcResponse::Status(status2) =
            client2.request(IpcRequest::Status).await.expect("status")
        else {
            panic!("expected Status");
        };
        assert!(status2.settings.motion_trail);
        let _ = client2.request(IpcRequest::Shutdown).await;
        handle2.abort();

        assert!(legacy_primary.exists(), "first write must migrate into config.toml");
        assert_eq!(
            std::fs::read_to_string(&legacy_file).expect("read legacy"),
            legacy_src,
            "legacy deskdive.toml must stay untouched"
        );
        let migrated_raw = std::fs::read_to_string(&legacy_primary).expect("read config.toml");
        assert!(migrated_raw.contains("# legacy-preserve"));
        assert!(migrated_raw.contains("custom_tag = \"keep-me\""));
        let migrated =
            deskdive::config::load_app_config_lenient(&legacy_primary).expect("parse migrated");
        assert_eq!(migrated.config.control.coexistence.deadband_px, 18);
        assert!(migrated.config.ui.feedback.pointer_trail);

        // 3. Coexisting config.toml and deskdive.toml: config.toml wins on read & write.
        let both_dir = tempfile::tempdir().expect("tempdir");
        let both_legacy = both_dir.path().join("deskdive.toml");
        let both_primary = both_dir.path().join("config.toml");
        let both_legacy_src = "version = 1\n[control.coexistence]\ndeadband_px = 11\n[ui]\nmotion_trail = false\n[ui.feedback]\npointer_trail = false\n";
        std::fs::write(&both_legacy, both_legacy_src).expect("write legacy");
        std::fs::write(
            &both_primary,
            "version = 1\n[control.coexistence]\ndeadband_px = 24\n[ui]\nmotion_trail = true\n[ui.feedback]\npointer_trail = true\n",
        )
        .expect("write primary");

        let (both_cfg_path, both_app) =
            management_app_config_in_dir(&cli_default, Some(both_dir.path()))
                .expect("coexist resolution");
        assert_eq!(both_cfg_path, both_primary);
        assert_eq!(both_app.control.coexistence.deadband_px, 24);
        assert!(both_app.ui.feedback.pointer_trail);

        let (handle3, pipe3) = spawn_isolated_cli_daemon(both_cfg_path.clone(), &both_app).await;
        let client3 = LocalIpcClient::new(pipe3);
        let resp3 = client3
            .request(IpcRequest::UpdateSettings(deskdive::daemon::RuntimeSettingsPatch {
                motion_trail: Some(false),
                ..Default::default()
            }))
            .await
            .expect("update settings");
        assert!(
            matches!(resp3, IpcResponse::Settings(ref s) if !s.motion_trail),
            "expected Settings with motion_trail=false, got {resp3:?}"
        );
        let _ = client3.request(IpcRequest::Shutdown).await;
        handle3.abort();

        assert_eq!(
            std::fs::read_to_string(&both_legacy).expect("read legacy"),
            both_legacy_src,
            "coexisting deskdive.toml must not be modified"
        );
        let readback3 =
            deskdive::config::load_app_config_lenient(&both_primary).expect("parse primary");
        assert_eq!(readback3.config.control.coexistence.deadband_px, 24);
        assert!(!readback3.config.ui.feedback.pointer_trail);

        // 4. Explicit --config <dir>/missing-custom.toml next to valid deskdive.toml:
        //    must error strictly and never peek sibling deskdive.toml.
        let missing_custom = both_dir.path().join("missing-custom.toml");
        let cli_explicit = Cli::parse_from([
            "kikidive",
            "--config",
            missing_custom.to_str().expect("utf8 path"),
            "daemon",
            "run",
            "--headless",
        ]);
        assert!(
            load_app_config_in_dir(&cli_explicit, Some(both_dir.path())).is_err(),
            "explicit missing --config must error instead of reading sibling deskdive.toml"
        );
        assert!(
            management_app_config_in_dir(&cli_explicit, Some(both_dir.path())).is_err(),
            "management_app_config_in_dir with explicit missing --config must error"
        );
    }

    #[tokio::test]
    async fn ms02_warm_start_validation_rejects_mismatch_corrupt_and_allows_same_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let primary = dir.path().join("config.toml");
        let other = dir.path().join("other.toml");
        let missing = dir.path().join("missing-custom.toml");
        std::fs::write(&primary, "version = 1\n[ui]\nmotion_trail = true\n").expect("write primary");
        std::fs::write(&other, "version = 1\n[ui]\nmotion_trail = false\n").expect("write other");

        let cli_implicit = Cli::parse_from(["kikidive", "daemon", "start"]);
        let (_, app_primary) =
            management_app_config_in_dir(&cli_implicit, Some(dir.path())).expect("load primary");
        let (handle, pipe) = spawn_isolated_cli_daemon(primary.clone(), &app_primary).await;
        let client = LocalIpcClient::new(pipe);
        let IpcResponse::Status(status) = client.request(IpcRequest::Status).await.expect("status")
        else {
            panic!("expected Status");
        };

        // Same implicit config -> Ok.
        validate_resident_daemon_for_start(&cli_implicit, &primary, &status)
            .expect("matching implicit config must succeed");

        // Same explicit --config -> Ok.
        let cli_same_explicit = Cli::parse_from([
            "kikidive",
            "--config",
            primary.to_str().expect("utf8"),
            "daemon",
            "start",
        ]);
        validate_resident_daemon_for_start(&cli_same_explicit, &primary, &status)
            .expect("matching explicit config must succeed");

        // Different explicit --config -> ExitStatusCode::Config.
        let cli_other = Cli::parse_from([
            "kikidive",
            "--config",
            other.to_str().expect("utf8"),
            "daemon",
            "start",
        ]);
        let mismatch_err = validate_resident_daemon_for_start(&cli_other, &other, &status)
            .expect_err("explicit --config mismatch must fail");
        assert_eq!(classify(&mismatch_err), ExitStatusCode::Config);

        // Implicit target differs from resident --config other.toml -> ExitStatusCode::Config.
        let mut status_other = status.clone();
        status_other.config_path = Some(other.to_string_lossy().into_owned());
        let implicit_mismatch =
            validate_resident_daemon_for_start(&cli_implicit, &primary, &status_other)
                .expect_err("implicit vs resident config mismatch must fail");
        assert_eq!(classify(&implicit_mismatch), ExitStatusCode::Config);

        // Missing explicit --config -> ExitStatusCode::Config before attaching.
        let cli_missing = Cli::parse_from([
            "kikidive",
            "--config",
            missing.to_str().expect("utf8"),
            "daemon",
            "start",
        ]);
        let missing_err = management_app_config_in_dir(&cli_missing, Some(dir.path()))
            .expect_err("missing explicit --config must fail");
        assert_eq!(classify(&missing_err), ExitStatusCode::Config);

        // Corrupt primary config.toml while daemon is running -> real resident status surfaces
        // `config_error` AND both pre-check and resident validation fail with ExitStatusCode::Config.
        std::fs::write(dir.path().join("deskdive.toml"), "version = 1\n").expect("write legacy");
        std::fs::write(&primary, "version = [").expect("corrupt primary");
        let IpcResponse::Status(err_status) =
            client.request(IpcRequest::Status).await.expect("err status")
        else {
            panic!("expected Status");
        };
        assert!(
            err_status.config_error.is_some(),
            "resident status must report config_error on corrupt primary"
        );
        let resident_err = validate_resident_daemon_for_start(&cli_implicit, &primary, &err_status)
            .expect_err("resident config_error must fail daemon start");
        assert_eq!(classify(&resident_err), ExitStatusCode::Config);

        let corrupt_err = management_app_config_in_dir(&cli_implicit, Some(dir.path()))
            .expect_err("corrupt config.toml must fail daemon start");
        assert_eq!(classify(&corrupt_err), ExitStatusCode::Config);

        let _ = client.request(IpcRequest::Shutdown).await;
        handle.abort();
    }

    #[test]
    fn ms03_skydive_status_config_loading_propagates_errors_and_preserves_empty_dir() {
        let empty_dir = tempfile::tempdir().expect("tempdir");
        let cli_status = Cli::parse_from(["kikidive", "skydive", "status"]);
        let empty_app = load_app_config_in_dir(&cli_status, Some(empty_dir.path()))
            .expect("empty dir skydive status must fall back to defaults");
        let (default_ep, _) =
            skydive_cli::resolve_skydive_endpoint_and_key_env(&empty_app, None);
        assert!(!default_ep.is_empty());

        // Custom valid config.toml is honored.
        std::fs::write(
            empty_dir.path().join("config.toml"),
            "version = 1\n[skydive]\naccess_method = \"relay\"\n[ui.skydive_gateway]\nbase_url = \"https://custom.skydive.test\"\n",
        )
        .expect("write custom");
        let custom_app = load_app_config_in_dir(&cli_status, Some(empty_dir.path()))
            .expect("custom config.toml must load");
        let (custom_ep, _) =
            skydive_cli::resolve_skydive_endpoint_and_key_env(&custom_app, None);
        assert_eq!(custom_ep, "https://custom.skydive.test");

        // Explicit missing --config must return ExitStatusCode::Config (not default endpoint).
        let missing = empty_dir.path().join("missing-skydive.toml");
        let cli_missing = Cli::parse_from([
            "kikidive",
            "--config",
            missing.to_str().expect("utf8"),
            "skydive",
            "status",
        ]);
        let missing_err = load_app_config_in_dir(&cli_missing, Some(empty_dir.path()))
            .expect_err("explicit missing --config must fail skydive status");
        assert_eq!(classify(&missing_err), ExitStatusCode::Config);

        // Corrupt primary config.toml alongside valid deskdive.toml must return ExitStatusCode::Config.
        std::fs::write(
            empty_dir.path().join("deskdive.toml"),
            "version = 1\n[ui.skydive_gateway]\nbase_url = \"https://legacy.skydive.test\"\n",
        )
        .expect("write legacy");
        std::fs::write(empty_dir.path().join("config.toml"), "version = [")
            .expect("corrupt primary");
        let corrupt_err = load_app_config_in_dir(&cli_status, Some(empty_dir.path()))
            .expect_err("corrupt primary config.toml must fail skydive status");
        assert_eq!(classify(&corrupt_err), ExitStatusCode::Config);
    }

    #[test]
    fn ms04_daemon_start_lock_path_normalizes_windows_pipe_case() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(windows)]
        {
            let lower = daemon_start_lock_path_in_dir(
                dir.path(),
                Path::new(r"\\.\pipe\kikidive-case-test"),
            )
            .expect("lower lock path");
            let upper = daemon_start_lock_path_in_dir(
                dir.path(),
                Path::new(r"\\.\pipe\KIKIDIVE-CASE-TEST"),
            )
            .expect("upper lock path");
            let mixed = daemon_start_lock_path_in_dir(
                dir.path(),
                Path::new(r"//./pipe/KikiDive-Case-Test"),
            )
            .expect("mixed lock path");
            let distinct = daemon_start_lock_path_in_dir(
                dir.path(),
                Path::new(r"\\.\pipe\kikidive-other-test"),
            )
            .expect("distinct lock path");
            assert_eq!(lower, upper, "Windows pipe lock paths must be case-insensitive");
            assert_eq!(lower, mixed, "Windows pipe lock paths must normalize slashes and case");
            assert_ne!(lower, distinct, "distinct Windows pipes must not collide");
        }
        #[cfg(not(windows))]
        {
            let lower = daemon_start_lock_path_in_dir(dir.path(), Path::new("/tmp/kikidive.sock"))
                .expect("lower lock path");
            let upper = daemon_start_lock_path_in_dir(dir.path(), Path::new("/tmp/KIKIDIVE.sock"))
                .expect("upper lock path");
            assert_ne!(lower, upper, "Unix socket lock paths remain case-sensitive");
        }
    }
}
