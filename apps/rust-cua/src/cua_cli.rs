//! CUA-style atomic CLI subcommands (`targets`, `observe`, `act`, `windows`) for
//! external agent harnesses (Claude Code, Codex, OpenCode, Cursor, etc.).
//!
//! Strictly reuses in-repo primitives:
//! - Local desktop topology, passive capture, windows, and UIPI preflight from
//!   `deskdive::desktop` and `deskdive::frame`;
//! - Single resident E1 IPC service via `crate::e1_client::E1Client` (all local
//!   input writes attach-or-start the single resident daemon; zero parallel writers);
//! - Canonical coordinate transforms via `cua_contract::CoordMapper` / `ViewGeometry`;
//! - Cross-plugin `kiki.cua.provider.v1` remote target discovery and control via
//!   `cua_targets` (`discover_default_healthy_providers`, `UuRemoteBusClient`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use clap::{Args, Subcommand, ValueEnum};
use cua_contract::{
    AxSummary, BatchReceipt, CaptureRequest, ClientIdentity, CoordMapper, CoreAction,
    CoreIpcRequest, CoreIpcResponse, DisplayTopology, EffectiveA11yConfig, Envelope, GrantOwner,
    ImageFormat, InputDomain, MonitorInfo, MouseButton, ObserveViewRequest, OperationMode,
    PngCompression, PngFilter, PointerState, Rect, ResizeFilter, SessionState, StepOutcome, Target,
    WindowInfo,
};
use cua_targets::{
    CuaProviderLeaseSummary, DEFAULT_BUS_HEALTH_TIMEOUT_MS, TargetError, UuActRequest,
    UuBusTargetRecord, UuObserveRequest, UuRemoteBusClient, UuTakeoverRequest,
    discover_default_healthy_providers,
};
use deskdive::cli::ExitStatusCode;
use deskdive::config::default_config_dir;
use deskdive::desktop::{DesktopBackend, FocusCandidate, FocusMatch, platform_desktop};
use deskdive::frame::{encode_png_rgba, fit_rgba_inside};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::e1_client::{E1Client, E1ClientError, E1SubmitOutcome};
use crate::error::{CodedError, Error};

/// Default local target ID.
pub const DEFAULT_TARGET_ID: &str = "local:primary";
/// Maximum deterministic actions accepted in one `act` batch.
pub const MAX_CLI_BATCH_ACTIONS: usize = 16;
/// State file name persisted under `<KIKIDIVE_HOME>/run/`.
pub const CLI_TARGET_STATE_FILE: &str = "cli-target.json";

// ---------------------------------------------------------------------------
// Clap argument types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Subcommand)]
pub enum TargetsAction {
    /// List local displays, pinned windows, and discovered kiki.cua.provider.v1 remote targets.
    List,
    /// Persist the active target ID into <KIKIDIVE_HOME>/run/cli-target.json.
    Select {
        /// Target ID (e.g. local:primary, local:monitor-0, local:window:0x..., uu:..., pve:..., v42:...).
        #[arg(value_name = "TARGET_ID")]
        target_id: String,
    },
    /// Inspect or toggle Human Takeover protection for the selected or specified target.
    Takeover {
        /// Takeover operation: on, off, or status.
        #[arg(value_enum)]
        mode: TakeoverMode,
        /// Optional target ID override (defaults to the persisted target).
        #[arg(long, value_name = "ID")]
        target: Option<String>,
        /// Optional note recorded when toggling Human Takeover.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TakeoverMode {
    On,
    Off,
    Status,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayKind {
    #[default]
    None,
    Grid,
    Som,
}

impl OverlayKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Grid => "grid",
            Self::Som => "som",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum CliMouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl CliMouseButton {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// Normalized `[0..1000]` crop rectangle parsed from `--zoom x,y,w,h`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoomRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, Args)]
pub struct ObserveArgs {
    /// Target ID override (defaults to persisted cli-target.json or local:primary).
    #[arg(long, value_name = "ID")]
    pub target: Option<String>,
    /// Native full-resolution crop region in normalized_1000 coordinates: x,y,w,h (0..1000).
    #[arg(long, value_name = "X,Y,W,H", value_parser = parse_zoom_spec)]
    pub zoom: Option<ZoomRect>,
    /// Visual overlay rendered onto the saved PNG: none, grid, or som.
    #[arg(long, value_enum, default_value_t = OverlayKind::None)]
    pub overlay: OverlayKind,
    /// Maximum output PNG width in pixels after optional zoom crop (0 disables downscaling).
    #[arg(long, value_name = "PX", default_value_t = 1280)]
    pub max_width: u32,
    /// Output PNG path (defaults to <KIKIDIVE_HOME>/run/captures/observe-<ts>.png).
    #[arg(long, value_name = "PNG_PATH")]
    pub out: Option<PathBuf>,
    /// Include bounded accessibility controls for the active window.
    #[arg(long)]
    pub a11y: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ActArgs {
    /// Target ID override (defaults to persisted cli-target.json or local:primary).
    #[arg(long, value_name = "ID")]
    pub target: Option<String>,
    /// Ordered JSON array of 1..16 actions, or @<file> path to JSON actions.
    #[arg(long, value_name = "JSON|@FILE")]
    pub actions: Option<String>,
    /// Shorthand: click at normalized_1000 coordinate x,y (e.g. 420,310).
    #[arg(long, value_name = "X,Y", value_parser = parse_norm_point_pair)]
    pub click: Option<(f64, f64)>,
    /// Mouse button for --click shorthand (left, right, middle).
    #[arg(long, value_enum, default_value_t = CliMouseButton::Left)]
    pub button: CliMouseButton,
    /// Click count for --click shorthand (1..=3).
    #[arg(long, default_value_t = 1, value_parser = parse_click_count)]
    pub count: u8,
    /// Shorthand: type UTF-8 text into the focused control.
    #[arg(long = "type", value_name = "TEXT")]
    pub type_text: Option<String>,
    /// Shorthand: press Enter immediately after --type.
    #[arg(long)]
    pub submit: bool,
    /// Shorthand: press a key or chord (e.g. Enter, Ctrl+A, Ctrl+Shift+P).
    #[arg(long, value_name = "COMBO")]
    pub key: Option<String>,
    /// Shorthand: scroll wheel notches dx,dy (positive dy scrolls down; e.g. 0,3 or 0,-5).
    #[arg(
        long,
        value_name = "DX,DY",
        value_parser = parse_scroll_delta,
        allow_hyphen_values = true
    )]
    pub scroll: Option<(f64, f64)>,
    /// Normalized_1000 anchor x,y for --scroll shorthand (defaults to 500,500).
    #[arg(long, value_name = "X,Y", value_parser = parse_norm_point_pair)]
    pub at: Option<(f64, f64)>,
    /// Capture and return a settled post-action PNG screenshot.
    #[arg(long)]
    pub observe_after: bool,
    /// Milliseconds to settle before --observe-after capture.
    #[arg(long, value_name = "MS", default_value_t = 180)]
    pub settle_ms: u64,
    /// Interpret normalized_1000 coordinates relative to the last zoomed observe ROI on this target.
    #[arg(long)]
    pub zoom_relative: bool,
    /// Output PNG path when --observe-after is set.
    #[arg(long, value_name = "PNG_PATH")]
    pub out: Option<PathBuf>,
    /// Override persisted local Human Takeover lock when explicitly instructed by the user.
    #[arg(long)]
    pub override_takeover: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum WindowsAction {
    /// List visible top-level local desktop windows with HWND, bounds, DPI, PID, and UIPI elevation.
    List {
        /// Case-insensitive substring filter over title, process name, class name, or HWND.
        #[arg(long, value_name = "SUBSTR")]
        query: Option<String>,
    },
    /// Bring a local window to the foreground (optionally pinning local:window:<hwnd>).
    Focus {
        /// Target window handle (e.g. 0x00000000000304A2 or decimal).
        #[arg(long, value_name = "ID")]
        hwnd: Option<String>,
        /// Optional substring query when --hwnd is omitted (fails if ambiguous).
        #[arg(long, value_name = "SUBSTR")]
        query: Option<String>,
        /// Pin local:window:<hwnd> as the active target in cli-target.json.
        #[arg(long)]
        pin_target: bool,
    },
    /// Restore a minimized local window (optionally pinning local:window:<hwnd>).
    Restore {
        /// Target window handle (e.g. 0x00000000000304A2 or decimal).
        #[arg(long, value_name = "ID")]
        hwnd: Option<String>,
        /// Optional substring query when --hwnd is omitted (fails if ambiguous).
        #[arg(long, value_name = "SUBSTR")]
        query: Option<String>,
        /// Pin local:window:<hwnd> as the active target in cli-target.json.
        #[arg(long)]
        pin_target: bool,
    },
}

// ---------------------------------------------------------------------------
// Argument parsers
// ---------------------------------------------------------------------------

pub fn parse_zoom_spec(raw: &str) -> Result<ZoomRect, String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err("expected x,y,w,h (four comma-separated numbers in 0..1000)".to_owned());
    }
    let parse_f64 = |idx: usize, name: &str| -> Result<f64, String> {
        let v = parts[idx]
            .parse::<f64>()
            .map_err(|_| format!("invalid {name} in --zoom: '{}'", parts[idx]))?;
        if !v.is_finite() {
            return Err(format!("{name} in --zoom must be finite"));
        }
        Ok(v)
    };
    let x = parse_f64(0, "x")?;
    let y = parse_f64(1, "y")?;
    let width = parse_f64(2, "w")?;
    let height = parse_f64(3, "h")?;
    if !(0.0..1000.0).contains(&x) || !(0.0..1000.0).contains(&y) {
        return Err("--zoom x and y must be within [0, 1000)".to_owned());
    }
    if width <= 0.0 || height <= 0.0 || width > 1000.0 || height > 1000.0 {
        return Err("--zoom w and h must be within (0, 1000]".to_owned());
    }
    if x + width > 1000.001 || y + height > 1000.001 {
        return Err("--zoom region extends past 1000".to_owned());
    }
    Ok(ZoomRect {
        x,
        y,
        width: width.min(1000.0 - x),
        height: height.min(1000.0 - y),
    })
}

pub fn parse_norm_point_pair(raw: &str) -> Result<(f64, f64), String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        return Err("expected x,y (two comma-separated numbers in 0..1000)".to_owned());
    }
    let x = parts[0]
        .parse::<f64>()
        .map_err(|_| format!("invalid x coordinate: '{}'", parts[0]))?;
    let y = parts[1]
        .parse::<f64>()
        .map_err(|_| format!("invalid y coordinate: '{}'", parts[1]))?;
    if !x.is_finite()
        || !y.is_finite()
        || !(0.0..=1000.0).contains(&x)
        || !(0.0..=1000.0).contains(&y)
    {
        return Err("coordinates must be finite numbers in 0..=1000".to_owned());
    }
    Ok((x, y))
}

pub fn parse_scroll_delta(raw: &str) -> Result<(f64, f64), String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        return Err("expected dx,dy (two comma-separated numbers, e.g. 0,3 or 0,-5)".to_owned());
    }
    let dx = parts[0]
        .parse::<f64>()
        .map_err(|_| format!("invalid scroll dx: '{}'", parts[0]))?;
    let dy = parts[1]
        .parse::<f64>()
        .map_err(|_| format!("invalid scroll dy: '{}'", parts[1]))?;
    if !dx.is_finite() || !dy.is_finite() {
        return Err("scroll deltas must be finite numbers".to_owned());
    }
    if dx.abs() <= 0.001 && dy.abs() <= 0.001 {
        return Err("scroll dx,dy must have at least one non-zero axis".to_owned());
    }
    Ok((dx, dy))
}

fn parse_click_count(raw: &str) -> Result<u8, String> {
    let count = raw
        .parse::<u8>()
        .map_err(|_| format!("invalid click count: '{raw}'"))?;
    if !(1..=3).contains(&count) {
        return Err("click count must be 1, 2, or 3".to_owned());
    }
    Ok(count)
}

// ---------------------------------------------------------------------------
// Persisted CLI target & zoom state (<KIKIDIVE_HOME>/run/cli-target.json)
// ---------------------------------------------------------------------------

fn default_target_id_string() -> String {
    DEFAULT_TARGET_ID.to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LastZoomContext {
    pub target_id: String,
    pub source_bounds: Rect,
    pub roi: Rect,
    pub image_width: u32,
    pub image_height: u32,
    pub zoom: ZoomRect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CliTargetState {
    #[serde(default = "default_target_id_string")]
    pub selected_target: String,
    #[serde(default)]
    pub takeover_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_zoom: Option<LastZoomContext>,
}

impl Default for CliTargetState {
    fn default() -> Self {
        Self {
            selected_target: DEFAULT_TARGET_ID.to_owned(),
            takeover_active: false,
            takeover_reason: None,
            last_zoom: None,
        }
    }
}

pub fn cli_state_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join("run").join(CLI_TARGET_STATE_FILE)
}

pub fn cli_captures_dir_in(config_dir: &Path) -> PathBuf {
    config_dir.join("run").join("captures")
}

fn resolve_config_dir() -> Result<PathBuf, Error> {
    default_config_dir().ok_or_else(|| {
        Box::new(CodedError::with_detail(
            ExitStatusCode::Config,
            "config_dir_unavailable",
            "Home / KIKIDIVE_HOME directory unavailable",
            true,
        )) as Error
    })
}

pub fn load_cli_state(path: &Path) -> Result<CliTargetState, Error> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let mut state: CliTargetState = serde_json::from_str(&raw).map_err(|err| {
                Box::new(CodedError::with_detail(
                    ExitStatusCode::Config,
                    "invalid_cli_state",
                    format!("Invalid CLI target state {}: {err}", path.display()),
                    true,
                )) as Error
            })?;
            if state.selected_target.trim().is_empty() {
                state.selected_target = DEFAULT_TARGET_ID.to_owned();
            }
            Ok(state)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(CliTargetState::default()),
        Err(err) => Err(err.into()),
    }
}

pub fn save_cli_state(path: &Path, state: &CliTargetState) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    write_atomic_file(path, &bytes)?;
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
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

fn write_atomic_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing parent directory"))?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid file name"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn print_json(value: &Value) -> Result<(), Error> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Action JSON schema & translation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CliAction {
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        count: Option<u8>,
    },
    Move {
        x: f64,
        y: f64,
    },
    MouseDown {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default)]
        button: Option<String>,
    },
    MouseUp {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default)]
        button: Option<String>,
    },
    Drag {
        #[serde(alias = "startX")]
        start_x: f64,
        #[serde(alias = "startY")]
        start_y: f64,
        #[serde(alias = "endX")]
        end_x: f64,
        #[serde(alias = "endY")]
        end_y: f64,
        #[serde(default)]
        button: Option<String>,
    },
    Scroll {
        #[serde(default = "default_center_coord")]
        x: f64,
        #[serde(default = "default_center_coord")]
        y: f64,
        #[serde(default, alias = "deltaX")]
        delta_x: Option<f64>,
        #[serde(default, alias = "deltaY")]
        delta_y: Option<f64>,
    },
    Type {
        text: String,
        #[serde(default)]
        submit: bool,
        #[serde(default)]
        mode: Option<String>,
    },
    Key {
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        keys: Option<Vec<String>>,
    },
    HoldKey {
        key: String,
        #[serde(default = "default_hold_ms", alias = "durationMs")]
        duration_ms: u64,
    },
    Wait {
        #[serde(default = "default_wait_ms", alias = "durationMs")]
        duration_ms: u64,
    },
    ClipboardGet,
    ClipboardSet {
        text: String,
    },
    ReleaseAll,
}

const fn default_center_coord() -> f64 {
    500.0
}

const fn default_wait_ms() -> u64 {
    250
}

const fn default_hold_ms() -> u64 {
    300
}

impl CliAction {
    /// Convert to canonical `kiki.cua.provider.v1` camelCase JSON action object.
    pub fn to_remote_json(&self) -> Value {
        match self {
            Self::Click {
                x,
                y,
                button,
                count,
            } => {
                let mut obj = json!({ "kind": "click", "x": x, "y": y });
                if let Some(btn) = button {
                    obj["button"] = json!(btn);
                }
                if let Some(c) = count {
                    obj["count"] = json!(c);
                }
                obj
            }
            Self::Move { x, y } => json!({ "kind": "move", "x": x, "y": y }),
            Self::MouseDown { x, y, button } => {
                let mut obj = json!({ "kind": "mouse_down" });
                if let Some(x) = x {
                    obj["x"] = json!(x);
                }
                if let Some(y) = y {
                    obj["y"] = json!(y);
                }
                if let Some(btn) = button {
                    obj["button"] = json!(btn);
                }
                obj
            }
            Self::MouseUp { x, y, button } => {
                let mut obj = json!({ "kind": "mouse_up" });
                if let Some(x) = x {
                    obj["x"] = json!(x);
                }
                if let Some(y) = y {
                    obj["y"] = json!(y);
                }
                if let Some(btn) = button {
                    obj["button"] = json!(btn);
                }
                obj
            }
            Self::Drag {
                start_x,
                start_y,
                end_x,
                end_y,
                button,
            } => {
                let mut obj = json!({
                    "kind": "drag",
                    "startX": start_x,
                    "startY": start_y,
                    "endX": end_x,
                    "endY": end_y,
                });
                if let Some(btn) = button {
                    obj["button"] = json!(btn);
                }
                obj
            }
            Self::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let mut obj = json!({ "kind": "scroll", "x": x, "y": y });
                if let Some(dx) = delta_x {
                    obj["deltaX"] = json!(dx);
                }
                if let Some(dy) = delta_y {
                    obj["deltaY"] = json!(dy);
                }
                obj
            }
            Self::Type { text, submit, mode } => {
                let mut obj = json!({ "kind": "type", "text": text, "submit": submit });
                if let Some(m) = mode {
                    obj["mode"] = json!(m);
                }
                obj
            }
            Self::Key { key, keys } => {
                let mut obj = json!({ "kind": "key" });
                if let Some(k) = key {
                    obj["key"] = json!(k);
                }
                if let Some(ks) = keys {
                    obj["keys"] = json!(ks);
                }
                obj
            }
            Self::HoldKey { key, duration_ms } => json!({
                "kind": "hold_key",
                "key": key,
                "durationMs": duration_ms,
            }),
            Self::Wait { duration_ms } => json!({
                "kind": "wait",
                "durationMs": duration_ms,
            }),
            Self::ClipboardGet => json!({ "kind": "clipboard_get" }),
            Self::ClipboardSet { text } => json!({ "kind": "clipboard_set", "text": text }),
            Self::ReleaseAll => json!({ "kind": "release_all" }),
        }
    }
}

pub fn parse_actions_spec(raw: &str) -> Result<Vec<CliAction>, Error> {
    let trimmed = raw.trim();
    let payload = if let Some(file_path) = trimmed.strip_prefix('@') {
        let path = file_path.trim();
        if path.is_empty() {
            return Err(usage_error("missing file path after '@' in --actions"));
        }
        std::fs::read_to_string(path).map_err(|err| {
            usage_error(format!("failed to read --actions file '{path}': {err}"))
        })?
    } else {
        trimmed.to_owned()
    };

    let value: Value = serde_json::from_str(&payload)
        .map_err(|err| usage_error(format!("invalid --actions JSON: {err}")))?;

    let actions: Vec<CliAction> = match value {
        Value::Array(_) => serde_json::from_value(value)
            .map_err(|err| usage_error(format!("invalid action entry: {err}")))?,
        Value::Object(ref map) if map.contains_key("actions") => {
            let inner = map
                .get("actions")
                .cloned()
                .ok_or_else(|| usage_error("missing 'actions' array"))?;
            serde_json::from_value(inner)
                .map_err(|err| usage_error(format!("invalid action entry: {err}")))?
        }
        Value::Object(_) => {
            let single: CliAction = serde_json::from_value(value)
                .map_err(|err| usage_error(format!("invalid action object: {err}")))?;
            vec![single]
        }
        _ => {
            return Err(usage_error(
                "--actions must be a JSON array, single action object, or {\"actions\": [...]}",
            ));
        }
    };

    validate_action_batch(&actions)?;
    Ok(actions)
}

pub fn resolve_act_actions(args: &ActArgs) -> Result<Vec<CliAction>, Error> {
    let has_shorthand = args.click.is_some()
        || args.type_text.is_some()
        || args.key.is_some()
        || args.scroll.is_some();
    if args.actions.is_some() && has_shorthand {
        return Err(usage_error(
            "pass either --actions or shorthand flags (--click/--type/--key/--scroll), not both",
        ));
    }
    if let Some(raw) = &args.actions {
        return parse_actions_spec(raw);
    }
    let mut actions = Vec::new();
    if let Some((x, y)) = args.click {
        actions.push(CliAction::Click {
            x,
            y,
            button: Some(args.button.as_str().to_owned()),
            count: Some(args.count),
        });
    }
    if let Some(text) = &args.type_text {
        actions.push(CliAction::Type {
            text: text.clone(),
            submit: args.submit,
            mode: Some("auto".to_owned()),
        });
    }
    if let Some(combo) = &args.key {
        let trimmed = combo.trim();
        if trimmed.is_empty() {
            return Err(usage_error("--key must not be empty"));
        }
        actions.push(CliAction::Key {
            key: Some(trimmed.to_owned()),
            keys: None,
        });
    }
    if let Some((dx, dy)) = args.scroll {
        let (ax, ay) = args.at.unwrap_or((500.0, 500.0));
        actions.push(CliAction::Scroll {
            x: ax,
            y: ay,
            delta_x: Some(dx),
            delta_y: Some(dy),
        });
    }
    validate_action_batch(&actions)?;
    Ok(actions)
}

fn validate_action_batch(actions: &[CliAction]) -> Result<(), Error> {
    if actions.is_empty() {
        return Err(usage_error(
            "provide at least one action via --actions or --click/--type/--key/--scroll",
        ));
    }
    if actions.len() > MAX_CLI_BATCH_ACTIONS {
        return Err(usage_error(format!(
            "at most {MAX_CLI_BATCH_ACTIONS} actions allowed per batch (got {})",
            actions.len()
        )));
    }
    Ok(())
}

fn parse_mouse_button_opt(raw: Option<&str>) -> Result<MouseButton, Error> {
    match raw.unwrap_or("left").to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => Err(usage_error(format!("unsupported mouse button '{other}'"))),
    }
}

fn parse_key_chord_tokens(key: Option<&str>, keys: Option<&[String]>) -> Result<Vec<String>, Error> {
    let tokens: Vec<String> = if let Some(items) = keys {
        items
            .iter()
            .flat_map(|item| item.split('+').map(|part| part.trim().to_owned()))
            .filter(|t| !t.is_empty())
            .collect()
    } else if let Some(text) = key {
        let trimmed = text.trim();
        if trimmed == "+" {
            vec!["PLUS".to_owned()]
        } else {
            trimmed
                .split('+')
                .map(|part| part.trim().to_owned())
                .filter(|t| !t.is_empty())
                .collect()
        }
    } else {
        return Err(usage_error("key action requires 'key' or 'keys'"));
    };
    if tokens.is_empty() {
        return Err(usage_error("key chord must contain at least one key token"));
    }
    Ok(tokens)
}

/// Translates `CliAction`s into canonical `CoreAction`s via `cua_contract::CoordMapper`.
pub fn translate_actions_to_core(
    actions: &[CliAction],
    mapper: &CoordMapper,
) -> Result<Vec<CoreAction>, Error> {
    let mut steps = Vec::with_capacity(actions.len());
    for action in actions {
        match action {
            CliAction::Click {
                x,
                y,
                button,
                count,
            } => {
                let count = count.unwrap_or(1);
                if !(1..=3).contains(&count) {
                    return Err(usage_error(format!("click count must be 1..=3, got {count}")));
                }
                let point = mapper
                    .norm1000_to_source_norm(*x, *y)
                    .map_err(|err| usage_error(err.to_string()))?;
                steps.push(CoreAction::Click {
                    target: Target::Point(point),
                    button: parse_mouse_button_opt(button.as_deref())?,
                    count,
                });
            }
            CliAction::Move { x, y } => {
                let point = mapper
                    .norm1000_to_source_norm(*x, *y)
                    .map_err(|err| usage_error(err.to_string()))?;
                steps.push(CoreAction::Move {
                    target: Target::Point(point),
                });
            }
            CliAction::MouseDown { x, y, button } => {
                let target = match (x, y) {
                    (None, None) => None,
                    (Some(x), Some(y)) => Some(Target::Point(
                        mapper
                            .norm1000_to_source_norm(*x, *y)
                            .map_err(|err| usage_error(err.to_string()))?,
                    )),
                    _ => return Err(usage_error("mouse_down requires both x and y or neither")),
                };
                steps.push(CoreAction::MouseDown {
                    target,
                    button: parse_mouse_button_opt(button.as_deref())?,
                });
            }
            CliAction::MouseUp { x, y, button } => {
                let target = match (x, y) {
                    (None, None) => None,
                    (Some(x), Some(y)) => Some(Target::Point(
                        mapper
                            .norm1000_to_source_norm(*x, *y)
                            .map_err(|err| usage_error(err.to_string()))?,
                    )),
                    _ => return Err(usage_error("mouse_up requires both x and y or neither")),
                };
                steps.push(CoreAction::MouseUp {
                    target,
                    button: parse_mouse_button_opt(button.as_deref())?,
                });
            }
            CliAction::Drag {
                start_x,
                start_y,
                end_x,
                end_y,
                button,
            } => {
                if parse_mouse_button_opt(button.as_deref())? != MouseButton::Left {
                    return Err(usage_error("local drag only supports the left mouse button"));
                }
                let from = mapper
                    .norm1000_to_source_norm(*start_x, *start_y)
                    .map_err(|err| usage_error(err.to_string()))?;
                let to = mapper
                    .norm1000_to_source_norm(*end_x, *end_y)
                    .map_err(|err| usage_error(err.to_string()))?;
                steps.push(CoreAction::Drag {
                    from: Target::Point(from),
                    to: Target::Point(to),
                });
            }
            CliAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let dx = delta_x.unwrap_or(0.0);
                let dy = delta_y.unwrap_or(0.0);
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(usage_error("scroll deltas must be finite"));
                }
                if dx.abs() > 0.001 && dy.abs() <= 0.001 {
                    return Err(usage_error(
                        "local horizontal-only scroll is unsupported by CoreAction::Scroll; pass non-zero deltaY",
                    ));
                }
                if dy.abs() <= 0.001 {
                    return Err(usage_error("scroll requires a non-zero deltaY"));
                }
                let mut notches = (-dy).round();
                if notches == 0.0 {
                    notches = if dy > 0.0 { -1.0 } else { 1.0 };
                }
                let point = mapper
                    .norm1000_to_source_norm(*x, *y)
                    .map_err(|err| usage_error(err.to_string()))?;
                steps.push(CoreAction::Scroll {
                    target: Target::Point(point),
                    delta: notches.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
                });
            }
            CliAction::Type { text, submit, .. } => {
                steps.push(CoreAction::Text(text.clone()));
                if *submit {
                    steps.push(CoreAction::Key {
                        chord: vec!["Enter".to_owned()],
                    });
                }
            }
            CliAction::Key { key, keys } => {
                let chord = parse_key_chord_tokens(key.as_deref(), keys.as_deref())?;
                steps.push(CoreAction::Key { chord });
            }
            CliAction::HoldKey { key, duration_ms } => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    return Err(usage_error("hold_key requires a non-empty key"));
                }
                if *duration_ms > 10_000 {
                    return Err(usage_error("hold_key durationMs must be <= 10000"));
                }
                steps.push(CoreAction::KeyDown {
                    key: trimmed.to_owned(),
                });
                if *duration_ms > 0 {
                    steps.push(CoreAction::WaitMs(*duration_ms));
                }
                steps.push(CoreAction::KeyUp {
                    key: trimmed.to_owned(),
                });
            }
            CliAction::Wait { duration_ms } => {
                if *duration_ms > 10_000 {
                    return Err(usage_error("wait durationMs must be <= 10000"));
                }
                steps.push(CoreAction::WaitMs(*duration_ms));
            }
            CliAction::ClipboardGet | CliAction::ClipboardSet { .. } => {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "clipboard_unsupported_local",
                    "Local CoreAction batch does not expose raw clipboard read/write; use keyboard copy/paste (Ctrl+C/Ctrl+V) or a remote provider target.",
                    true,
                )));
            }
            CliAction::ReleaseAll => steps.push(CoreAction::ReleaseAll),
        }
    }
    Ok(steps)
}

// ---------------------------------------------------------------------------
// Geometry & overlay rendering helpers
// ---------------------------------------------------------------------------

/// Compute a physical pixel ROI strictly contained in `bounds` from a `normalized_1000` zoom rect.
pub fn zoom_rect_to_physical_roi(bounds: Rect, zoom: ZoomRect) -> Result<Rect, Error> {
    bounds
        .validate()
        .map_err(|err| usage_error(format!("invalid target bounds: {err}")))?;
    let x_off = ((zoom.x / 1000.0) * f64::from(bounds.width)).floor() as u32;
    let y_off = ((zoom.y / 1000.0) * f64::from(bounds.height)).floor() as u32;
    let x_off = x_off.min(bounds.width.saturating_sub(1));
    let y_off = y_off.min(bounds.height.saturating_sub(1));
    let max_w = bounds.width.saturating_sub(x_off).max(1);
    let max_h = bounds.height.saturating_sub(y_off).max(1);
    let w = (((zoom.width / 1000.0) * f64::from(bounds.width)).round() as u32)
        .max(1)
        .min(max_w);
    let h = (((zoom.height / 1000.0) * f64::from(bounds.height)).round() as u32)
        .max(1)
        .min(max_h);
    Ok(Rect {
        x: bounds.x.saturating_add_unsigned(x_off),
        y: bounds.y.saturating_add_unsigned(y_off),
        width: w,
        height: h,
    })
}

/// 5x7 bitmap digits matching `cua-kiki-bridge/src/protocol.rs` for crisp ruler & SoM labels.
const DIGITS: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
];

fn blend_rect(image: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
    let (iw, ih) = (image.width() as i32, image.height() as i32);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(iw);
    let y1 = (y + h).min(ih);
    let alpha = f32::from(color[3]) / 255.0;
    let inv = 1.0 - alpha;
    for py in y0..y1 {
        for px in x0..x1 {
            let dst = image.get_pixel_mut(px as u32, py as u32);
            dst[0] = (f32::from(color[0]) * alpha + f32::from(dst[0]) * inv).round() as u8;
            dst[1] = (f32::from(color[1]) * alpha + f32::from(dst[1]) * inv).round() as u8;
            dst[2] = (f32::from(color[2]) * alpha + f32::from(dst[2]) * inv).round() as u8;
            dst[3] = 255;
        }
    }
}

fn draw_number_badge(
    image: &mut RgbaImage,
    x: i32,
    y: i32,
    label: &str,
    bg: [u8; 4],
    fg: [u8; 4],
) {
    let (iw, ih) = (image.width() as i32, image.height() as i32);
    let box_w = label.len() as i32 * 12 + 6;
    let box_h = 18;
    let tx = x.clamp(0, (iw - box_w - 1).max(0));
    let ty = y.clamp(0, (ih - box_h - 1).max(0));
    blend_rect(image, tx, ty, box_w, box_h, bg);
    for (index, ch) in label.chars().enumerate() {
        let Some(digit) = ch.to_digit(10) else {
            continue;
        };
        let glyph = DIGITS[digit as usize];
        let base_x = tx + 3 + index as i32 * 12;
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if bits & (1 << (4 - col)) != 0 {
                    blend_rect(image, base_x + col * 2, ty + 2 + row as i32 * 2, 2, 2, fg);
                }
            }
        }
    }
}

pub fn draw_grid_overlay(image: &mut RgbaImage) {
    let (width, height) = (image.width() as i32, image.height() as i32);
    let minor = [44u8, 94, 79, 175];
    let major = [44u8, 94, 79, 230];
    let label_fg = [246u8, 244, 239, 255];
    let label_bg = [24u8, 24, 22, 220];
    for step in (100..=900).step_by(100) {
        let gx = ((f64::from(step) / 1000.0) * f64::from((width - 1).max(1))).round() as i32;
        let gy = ((f64::from(step) / 1000.0) * f64::from((height - 1).max(1))).round() as i32;
        let color = if step == 500 { major } else { minor };
        blend_rect(image, gx, 0, 1, height, color);
        blend_rect(image, 0, gy, width, 1, color);
        let label = step.to_string();
        draw_number_badge(image, gx + 2, 2, &label, label_bg, label_fg);
        draw_number_badge(image, 2, gy + 2, &label, label_bg, label_fg);
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SomElement {
    pub id: usize,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub center_x: f64,
    pub center_y: f64,
}

/// Draw Set-of-Mark numbered bounding boxes onto `image` for visible accessibility nodes inside `roi`.
pub fn draw_som_overlay(
    image: &mut RgbaImage,
    mapper: &CoordMapper,
    a11y: &AxSummary,
) -> Vec<SomElement> {
    let border = [220u8, 68, 55, 225];
    let badge_bg = [220u8, 68, 55, 235];
    let badge_fg = [255u8, 255, 255, 255];
    let mut elements = Vec::new();
    for node in &a11y.nodes {
        let Some(rect) = node.bounds else {
            continue;
        };
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let cx = f64::from(rect.x) + f64::from(rect.width) * 0.5;
        let cy = f64::from(rect.y) + f64::from(rect.height) * 0.5;
        let Ok((img_cx, img_cy)) = mapper.source_to_content_continuous(cx, cy) else {
            continue;
        };
        let x0 = f64::from(rect.x).max(f64::from(mapper.roi.x));
        let y0 = f64::from(rect.y).max(f64::from(mapper.roi.y));
        let x1 = (f64::from(rect.x) + f64::from(rect.width))
            .min(f64::from(mapper.roi.x) + f64::from(mapper.roi.width) - 1.0);
        let y1 = (f64::from(rect.y) + f64::from(rect.height))
            .min(f64::from(mapper.roi.y) + f64::from(mapper.roi.height) - 1.0);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (Ok((bx0, by0)), Ok((bx1, by1))) = (
            mapper.source_to_content_continuous(x0, y0),
            mapper.source_to_content_continuous(x1, y1),
        ) else {
            continue;
        };
        let id = elements.len() + 1;
        let rx = bx0.round() as i32;
        let ry = by0.round() as i32;
        let rw = (bx1 - bx0).round().max(2.0) as i32;
        let rh = (by1 - by0).round().max(2.0) as i32;
        blend_rect(image, rx, ry, rw, 2, border);
        blend_rect(image, rx, ry + rh - 2, rw, 2, border);
        blend_rect(image, rx, ry, 2, rh, border);
        blend_rect(image, rx + rw - 2, ry, 2, rh, border);
        draw_number_badge(image, rx, (ry - 18).max(0), &id.to_string(), badge_bg, badge_fg);

        let norm_x = ((img_cx / f64::from(mapper.content_rect.width.max(1))) * 1000.0)
            .clamp(0.0, 1000.0);
        let norm_y = ((img_cy / f64::from(mapper.content_rect.height.max(1))) * 1000.0)
            .clamp(0.0, 1000.0);
        elements.push(SomElement {
            id,
            role: node.role.clone(),
            label: node.label.clone(),
            center_x: (norm_x * 10.0).round() / 10.0,
            center_y: (norm_y * 10.0).round() / 10.0,
        });
        if elements.len() >= 99 {
            break;
        }
    }
    elements
}

// ---------------------------------------------------------------------------
// Error & session helpers
// ---------------------------------------------------------------------------

fn usage_error(detail: impl Into<String>) -> Error {
    Box::new(CodedError::with_detail(
        ExitStatusCode::Usage,
        "usage",
        detail,
        true,
    ))
}

fn takeover_error(detail: impl Into<String>) -> Error {
    Box::new(CodedError::with_detail(
        ExitStatusCode::Blocked,
        "human_takeover_active",
        detail,
        true,
    ))
}

fn map_target_error(err: TargetError) -> Error {
    let code = err.code();
    let exit = match &err {
        TargetError::InvalidArguments(_) => ExitStatusCode::Usage,
        TargetError::HumanTakeover { .. }
        | TargetError::Unauthorized { .. }
        | TargetError::ViewOnly { .. } => ExitStatusCode::Blocked,
        TargetError::NotFound { .. } | TargetError::Offline { .. } => ExitStatusCode::Unavailable,
        _ => ExitStatusCode::Runtime,
    };
    Box::new(CodedError::with_detail(exit, code, err.to_string(), true))
}

fn is_session_blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused
            | SessionState::Terminated
            | SessionState::Editing
            | SessionState::Reviewing
    )
}

fn classify_desktop_failure(reason: &str) -> Error {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("uipi_elevated_window") {
        return Box::new(CodedError::with_detail(
            ExitStatusCode::Blocked,
            "uipi_elevated_window",
            reason.to_owned(),
            true,
        ));
    }
    if lower.contains("human_takeover")
        || lower.contains("paused")
        || lower.contains("terminated")
        || lower.contains("cancelled")
    {
        return takeover_error(reason.to_owned());
    }
    Box::new(CodedError::with_detail(
        ExitStatusCode::Runtime,
        "action_failed",
        reason.to_owned(),
        true,
    ))
}

// ---------------------------------------------------------------------------
// Local topology & E1 / desktop helpers
// ---------------------------------------------------------------------------

pub(crate) fn sorted_monitors(mut monitors: Vec<MonitorInfo>) -> Vec<MonitorInfo> {
    monitors.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then(a.bounds.x.cmp(&b.bounds.x))
            .then(a.bounds.y.cmp(&b.bounds.y))
    });
    monitors
}

async fn query_local_topology(ipc_endpoint: &Path) -> Result<(DisplayTopology, Option<SessionState>), Error> {
    let e1 = E1Client::new(ipc_endpoint.to_path_buf());
    if let Ok(status) = e1.status_full().await {
        let session_state = Some(status.session.state);
        if let Ok(CoreIpcResponse::Monitors(topology)) = e1.inner().request(CoreIpcRequest::ListMonitors).await {
            return Ok((topology, session_state));
        }
        if let Ok(obs) = e1.observe_passive(CaptureRequest::default()).await {
            let topology_hash = deskdive::frame::topology_hash(
                &obs.monitors,
                (obs.bounds.width, obs.bounds.height),
                (obs.bounds.width, obs.bounds.height),
            );
            return Ok((
                DisplayTopology {
                    bounds: obs.bounds,
                    monitors: obs.monitors,
                    pointer: obs.pointer,
                    topology_hash,
                },
                session_state,
            ));
        }
    }
    let desktop = platform_desktop()?;
    let topology = desktop.display_topology().await?;
    Ok((topology, None))
}

fn is_local_target_id(target_id: &str) -> bool {
    let trimmed = target_id.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("local")
        || trimmed.to_ascii_lowercase().starts_with("local:")
}

/// Resolve a local display target (`local:primary`, `local:monitor-<N>`, or native monitor id).
fn resolve_local_monitor<'a>(
    target_id: &str,
    monitors: &'a [MonitorInfo],
) -> Option<(usize, &'a MonitorInfo)> {
    if monitors.is_empty() {
        return None;
    }
    let trimmed = target_id.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_TARGET_ID) {
        return monitors
            .iter()
            .enumerate()
            .find(|(_, m)| m.primary)
            .or_else(|| Some((0, &monitors[0])));
    }
    if let Some(rest) = trimmed
        .strip_prefix("local:monitor-")
        .or_else(|| trimmed.strip_prefix("local:monitor:"))
    {
        let idx = rest.parse::<usize>().ok()?;
        return monitors.get(idx).map(|m| (idx, m));
    }
    monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.id.eq_ignore_ascii_case(trimmed))
}

fn parse_window_target_hwnd(target_id: &str) -> Option<String> {
    target_id
        .trim()
        .strip_prefix("local:window:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_hwnd_value(id: &str) -> Option<usize> {
    let trimmed = id.trim();
    let value = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        trimmed.parse::<usize>().ok()?
    };
    (value != 0).then_some(value)
}

fn format_hwnd_hex(raw: usize) -> String {
    format!("0x{raw:X}")
}

// ---------------------------------------------------------------------------
// Remote `kiki.cua.provider.v1` discovery helpers
// ---------------------------------------------------------------------------

struct DiscoveredRemoteTarget {
    client: Arc<UuRemoteBusClient>,
    record: UuBusTargetRecord,
}

/// Bounded timeout for live Android ADB enumeration so hosts without ADB or with
/// a slow ADB server never stall `targets list` or `operator discover`.
pub(crate) const ANDROID_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Enumerate online canonical Android phones (`phone:<serial>`) via `cua-devices-android`,
/// returning real discovery errors (missing `adb`, ADB execution failure, timeout) instead of
/// silently collapsing failures into an empty list.
pub(crate) async fn discover_online_android_phones_checked(
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<cua_devices_android::adb::CanonicalAndroidDevice>, String> {
    let Some((adb, _)) = cua_devices_android::adb::AndroidAdbClient::discover(
        &cua_devices_android::adb::AdbDiscoveryOptions::default(),
    ) else {
        return Err("adb executable not found in PATH or Android SDK".to_owned());
    };
    let child_cancel = cancel.child_token();
    match tokio::time::timeout(timeout, adb.discover_canonical_devices(child_cancel.clone())).await
    {
        Ok(Ok(devices)) => Ok(devices.into_iter().filter(|d| d.is_online()).collect()),
        Ok(Err(err)) => {
            child_cancel.cancel();
            Err(format!("ADB device enumeration failed: {err}"))
        }
        Err(_) => {
            child_cancel.cancel();
            Err(format!(
                "ADB device enumeration timed out after {}ms",
                timeout.as_millis()
            ))
        }
    }
}

fn ipc_endpoints_match(a: &Path, b: &str) -> bool {
    let a_str = a.to_string_lossy();
    #[cfg(windows)]
    {
        a_str.eq_ignore_ascii_case(b.trim())
    }
    #[cfg(not(windows))]
    {
        a_str.as_ref() == b.trim()
    }
}

fn load_matching_device_runtime_discovery(
    status_config_path: Option<&str>,
    expected_endpoint: Option<&Path>,
    expected_runtime_instance: Option<&str>,
) -> Option<crate::device_runtime_file::DeviceIpcRuntimeDiscovery> {
    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    if let Some(cfg) = status_config_path.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_paths.push(
            crate::device_runtime_file::resolve_device_runtime_file_path(Path::new(cfg)),
        );
    }
    if let Ok(cfg_dir) = resolve_config_dir() {
        let p = crate::device_runtime_file::resolve_device_runtime_file_path(
            &cfg_dir.join(deskdive::config::PRIMARY_CONFIG_FILE_NAME),
        );
        if !candidate_paths.contains(&p) {
            candidate_paths.push(p);
        }
    }
    for path in candidate_paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) =
            serde_json::from_str::<crate::device_runtime_file::DeviceIpcRuntimeDiscovery>(&raw)
        else {
            continue;
        };
        if doc.endpoint.trim().is_empty() {
            continue;
        }
        if let Some(ep) = expected_endpoint
            && !ipc_endpoints_match(ep, &doc.endpoint)
        {
            continue;
        }
        if let Some(inst) = expected_runtime_instance
            && !inst.trim().is_empty()
            && doc.runtime_instance != inst
        {
            continue;
        }
        return Some(doc);
    }
    None
}

async fn connect_device_ipc(
    ipc_endpoint: &Path,
    with_host_token: bool,
) -> Option<cua_devices::DeviceIpcClient> {
    use deskdive::daemon::DaemonIpc as _;
    let main_client = deskdive::daemon::LocalIpcClient::new(ipc_endpoint.to_path_buf())
        .with_timeout(Duration::from_secs(2));
    let (device_ep_from_status, status_config_path, status_runtime_instance) =
        match main_client.request(deskdive::daemon::IpcRequest::Status).await {
            Ok(deskdive::daemon::IpcResponse::Status(status)) => (
                status
                    .device_ipc_endpoint
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty()),
                status.config_path,
                status.runtime_instance_id,
            ),
            _ => (None, None, None),
        };
    let discovery = load_matching_device_runtime_discovery(
        status_config_path.as_deref(),
        device_ep_from_status.as_deref(),
        status_runtime_instance.as_deref(),
    );
    let device_ep = device_ep_from_status
        .or_else(|| discovery.as_ref().map(|d| PathBuf::from(&d.endpoint)))?;
    let mut client =
        cua_devices::DeviceIpcClient::new(device_ep).with_timeout(Duration::from_secs(5));
    if with_host_token
        && let Some(token) = discovery
            .as_ref()
            .map(|d| d.host_token.trim())
            .filter(|t| !t.is_empty())
    {
        client = client.with_host_token(token.to_owned());
    }
    client.handshake("kikidive-cli", Vec::new()).await.ok()?;
    Some(client)
}

async fn connect_active_device_ipc(ipc_endpoint: &Path) -> Option<cua_devices::DeviceIpcClient> {
    connect_device_ipc(ipc_endpoint, false).await
}

async fn connect_trusted_device_ipc(ipc_endpoint: &Path) -> Option<cua_devices::DeviceIpcClient> {
    connect_device_ipc(ipc_endpoint, true).await
}

fn find_device_runtime_phone<'a>(
    records: &'a [cua_devices::TargetRecord],
    target_id: &str,
) -> Option<&'a cua_devices::TargetRecord> {
    let trimmed = target_id.trim();
    let canonical = cua_devices::canonicalize_target_key(trimmed);
    let stripped_serial = trimmed
        .strip_prefix("phone:")
        .or_else(|| trimmed.strip_prefix("PHONE:"))
        .or_else(|| trimmed.strip_prefix("android:"))
        .or_else(|| trimmed.strip_prefix("ANDROID:"))
        .unwrap_or(trimmed);
    records.iter().find(|rec| {
        rec.kind == cua_devices::DeviceKind::AndroidPhone
            && (rec.key.eq_ignore_ascii_case(trimmed)
                || rec.key.eq_ignore_ascii_case(&canonical)
                || rec.key.eq_ignore_ascii_case(&format!("phone:{stripped_serial}"))
                || rec.aliases.iter().any(|a| {
                    a.eq_ignore_ascii_case(trimmed)
                        || a.eq_ignore_ascii_case(&canonical)
                        || a.eq_ignore_ascii_case(stripped_serial)
                }))
    })
}

fn device_record_is_online(rec: &cua_devices::TargetRecord) -> bool {
    rec.presence == cua_devices::TargetPresence::Online
        || rec.connection.phase == cua_devices::ConnectionPhase::Ready
}

fn control_holder_str(holder: cua_devices::ControlHolder) -> &'static str {
    match holder {
        cua_devices::ControlHolder::Human => "human",
        cua_devices::ControlHolder::Agent => "agent",
        cua_devices::ControlHolder::Free => "free",
    }
}

fn device_record_capabilities(rec: &cua_devices::TargetRecord) -> Vec<String> {
    if !rec.caps.usable.is_empty() {
        rec.caps.usable.clone()
    } else {
        rec.caps.supported.clone()
    }
}

fn map_device_ipc_error(target_id: &str, err: cua_devices::DeviceError) -> Error {
    match err {
        cua_devices::DeviceError::TargetNotFound { .. } => Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_not_found",
            format!("Phone target '{target_id}' not found in DeviceRuntime"),
            true,
        )),
        cua_devices::DeviceError::TargetUnavailable { reason, .. } => {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_offline",
                format!("Phone target '{target_id}' is unavailable: {reason}"),
                true,
            ))
        }
        cua_devices::DeviceError::HumanTakeoverActive { reason, .. } => {
            takeover_error(format!("Human Takeover is active on '{target_id}': {reason}"))
        }
        cua_devices::DeviceError::EmergencyStopLatched { .. } => Box::new(CodedError::with_detail(
            ExitStatusCode::Blocked,
            "emergency_stop_latched",
            format!("Emergency Stop is latched for '{target_id}'"),
            true,
        )),
        other => Box::new(CodedError::with_detail(
            ExitStatusCode::Runtime,
            "device_runtime_error",
            format!("DeviceRuntime error on '{target_id}': {other}"),
            true,
        )),
    }
}

pub(crate) fn format_android_phone_label(
    dev: &cua_devices_android::adb::CanonicalAndroidDevice,
) -> String {
    let model = dev
        .model
        .as_deref()
        .or(dev.product.as_deref())
        .or(dev.device.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match model {
        Some(name) => format!("{name} ({})", dev.canonical_serial),
        None => format!("Android Phone ({})", dev.canonical_serial),
    }
}

fn is_phone_target_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    lower.starts_with("phone:") || lower.starts_with("android:")
}

async fn discover_remote_targets(
    cancel: CancellationToken,
) -> (Vec<CuaProviderLeaseSummary>, Vec<DiscoveredRemoteTarget>) {
    let clients = discover_default_healthy_providers(
        Duration::from_millis(DEFAULT_BUS_HEALTH_TIMEOUT_MS),
        cancel.clone(),
    )
    .await;
    let mut providers = Vec::with_capacity(clients.len());
    let mut targets = Vec::new();
    for client in clients {
        providers.push(client.summary(true));
        if let Ok(records) = client.list_targets(cancel.clone()).await {
            for record in records {
                targets.push(DiscoveredRemoteTarget {
                    client: Arc::clone(&client),
                    record,
                });
            }
        }
    }
    (providers, targets)
}

async fn find_remote_target(
    target_id: &str,
    cancel: CancellationToken,
) -> Result<DiscoveredRemoteTarget, Error> {
    let (_, targets) = discover_remote_targets(cancel).await;
    targets
        .into_iter()
        .find(|entry| entry.record.id == target_id)
        .ok_or_else(|| {
            map_target_error(TargetError::NotFound {
                target_id: target_id.to_owned(),
            })
        })
}

// ---------------------------------------------------------------------------
// Local Windows metadata enrichment (reusing Win32 APIs & deskdive UIPI)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct DetailedWindowEntry {
    pub hwnd: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dpi: Option<u32>,
    pub elevated: bool,
    pub minimized: bool,
}

#[cfg(target_os = "windows")]
mod win32_window_meta {
    use super::*;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
        SW_RESTORE, ShowWindowAsync,
    };

    const RESTORE_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
    const RESTORE_SETTLE_POLL: Duration = Duration::from_millis(10);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDpiForWindow(hwnd: HWND) -> u32;
    }

    #[derive(Clone, Copy, Debug)]
    pub struct RestoreProbe {
        pub request_accepted: bool,
        pub confirmed: bool,
    }

    pub fn foreground_hwnd() -> Option<String> {
        // SAFETY: GetForegroundWindow takes no arguments and returns a window handle or null.
        let fg = unsafe { GetForegroundWindow() } as usize;
        (fg != 0).then(|| format_hwnd_hex(fg))
    }

    pub fn inspect_hwnd(raw: usize) -> Option<(u32, Option<Rect>, u32, bool, bool)> {
        let hwnd = raw as HWND;
        // SAFETY: IsWindow only checks whether the handle identifies an existing window.
        if unsafe { IsWindow(hwnd) } == 0 {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out pointer for a verified live HWND.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `rect` is a valid out pointer for a verified live HWND.
        let bounds = if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
            let w = rect.right.saturating_sub(rect.left);
            let h = rect.bottom.saturating_sub(rect.top);
            (w > 0 && h > 0).then_some(Rect {
                x: rect.left,
                y: rect.top,
                width: w as u32,
                height: h as u32,
            })
        } else {
            None
        };
        // SAFETY: GetDpiForWindow reads the DPI of a verified live HWND; returns 0 on error.
        let raw_dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi = if raw_dpi == 0 { 96 } else { raw_dpi };
        // Reuse the canonical deskdive Win32 UIPI integrity checker directly.
        let elevated =
            deskdive::desktop::win32::uipi::check_target_integrity(raw as isize, "window_probe")
                .is_err();
        // SAFETY: IsIconic is a read-only window state query on a verified live HWND.
        let minimized = unsafe { IsIconic(hwnd) } != 0;
        Some((pid, bounds, dpi, elevated, minimized))
    }

    pub fn restore_hwnd(raw: usize) -> Result<RestoreProbe, Error> {
        let hwnd = raw as HWND;
        // SAFETY: IsWindow checks window existence before calling ShowWindowAsync.
        if unsafe { IsWindow(hwnd) } == 0 {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "window_not_found",
                format!("Window {} is no longer open", format_hwnd_hex(raw)),
                true,
            )));
        }
        // SAFETY: ShowWindowAsync with SW_RESTORE posts a restore request to a verified live HWND.
        let request_accepted = unsafe { ShowWindowAsync(hwnd, SW_RESTORE) } != 0;
        if !request_accepted {
            return Ok(RestoreProbe {
                request_accepted: false,
                confirmed: false,
            });
        }
        // Poll IsIconic until it clears (0ms when already un-minimized; bounded settle for async message queue).
        let deadline = Instant::now() + RESTORE_SETTLE_TIMEOUT;
        loop {
            // SAFETY: IsWindow / IsIconic are read-only state queries.
            if unsafe { IsWindow(hwnd) } == 0 {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "window_not_found",
                    format!("Window {} closed during restore", format_hwnd_hex(raw)),
                    true,
                )));
            }
            let minimized = unsafe { IsIconic(hwnd) } != 0;
            if !minimized || Instant::now() >= deadline {
                return Ok(RestoreProbe {
                    request_accepted: true,
                    confirmed: !minimized,
                });
            }
            std::thread::sleep(RESTORE_SETTLE_POLL);
        }
    }
}

fn enrich_window(candidate: FocusCandidate) -> DetailedWindowEntry {
    #[cfg(target_os = "windows")]
    {
        if let Some(raw) = parse_hwnd_value(&candidate.id)
            && let Some((pid, bounds, dpi, elevated, minimized)) =
                win32_window_meta::inspect_hwnd(raw)
        {
            return DetailedWindowEntry {
                hwnd: format_hwnd_hex(raw),
                title: candidate.title,
                process_name: candidate.app,
                class_name: candidate.class,
                pid: (pid != 0).then_some(pid),
                bounds,
                dpi: Some(dpi),
                elevated,
                minimized,
            };
        }
    }
    DetailedWindowEntry {
        hwnd: candidate.id,
        title: candidate.title,
        process_name: candidate.app,
        class_name: candidate.class,
        pid: None,
        bounds: None,
        dpi: None,
        elevated: false,
        minimized: false,
    }
}

fn filter_window_entries(
    entries: Vec<DetailedWindowEntry>,
    query: Option<&str>,
) -> Vec<DetailedWindowEntry> {
    let needle = query.map(|q| q.trim().to_lowercase()).unwrap_or_default();
    if needle.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .filter(|entry| {
            entry.title.to_lowercase().contains(&needle)
                || entry
                    .process_name
                    .as_deref()
                    .is_some_and(|p| p.to_lowercase().contains(&needle))
                || entry
                    .class_name
                    .as_deref()
                    .is_some_and(|c| c.to_lowercase().contains(&needle))
                || entry.hwnd.to_lowercase().contains(&needle)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Command 1: `targets`
// ---------------------------------------------------------------------------

pub async fn run_targets(
    action: TargetsAction,
    ipc_endpoint: &Path,
    json_output: bool,
) -> Result<(), Error> {
    let config_dir = resolve_config_dir()?;
    let state_path = cli_state_path_in(&config_dir);
    let mut state = load_cli_state(&state_path)?;
    let cancel = CancellationToken::new();

    match action {
        TargetsAction::List => {
            let (topology, daemon_state) = query_local_topology(ipc_endpoint).await?;
            let monitors = sorted_monitors(topology.monitors);
            let local_takeover =
                state.takeover_active || daemon_state.is_some_and(is_session_blocked);
            let ((providers, remote_targets), device_client_opt) = tokio::join!(
                discover_remote_targets(cancel.clone()),
                connect_active_device_ipc(ipc_endpoint),
            );
            let mut discovery_warnings: Vec<Value> = Vec::new();
            let runtime_snapshot = if let Some(ref client) = device_client_opt {
                match client.snapshot(cua_devices::CatalogScope::default()).await {
                    Ok(snap) => {
                        for (adapter_id, message) in &snap.adapter_errors {
                            let (stage, code) = if adapter_id == "android-phone" {
                                ("android_adb_discover", "adb_discovery_failed")
                            } else {
                                ("device_runtime_adapter_discover", "adapter_discovery_failed")
                            };
                            discovery_warnings.push(json!({
                                "stage": stage,
                                "adapter": adapter_id,
                                "code": code,
                                "message": message,
                            }));
                        }
                        Some(snap)
                    }
                    Err(err) => {
                        discovery_warnings.push(json!({
                            "stage": "device_runtime_snapshot",
                            "code": "device_runtime_snapshot_failed",
                            "message": err.to_string(),
                        }));
                        None
                    }
                }
            } else {
                None
            };
            let runtime_phones: Vec<cua_devices::TargetRecord> = runtime_snapshot
                .as_ref()
                .map(|snap| {
                    snap.records
                        .iter()
                        .filter(|rec| {
                            rec.kind == cua_devices::DeviceKind::AndroidPhone
                                && device_record_is_online(rec)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let android_phones = if runtime_snapshot.is_some() {
                Vec::new()
            } else {
                match discover_online_android_phones_checked(
                    ANDROID_DISCOVERY_TIMEOUT,
                    cancel.clone(),
                )
                .await
                {
                    Ok(phones) => phones,
                    Err(reason) => {
                        discovery_warnings.push(json!({
                            "stage": "android_adb_discover",
                            "code": "adb_discovery_failed",
                            "message": reason,
                        }));
                        Vec::new()
                    }
                }
            };

            let mut listed: Vec<Value> = Vec::new();
            if let Some((_, primary)) = resolve_local_monitor(DEFAULT_TARGET_ID, &monitors) {
                listed.push(json!({
                    "id": DEFAULT_TARGET_ID,
                    "kind": "local_display",
                    "label": format!("Primary Display ({}x{})", primary.bounds.width, primary.bounds.height),
                    "primary": true,
                    "monitor_id": primary.id,
                    "bounds": primary.bounds,
                    "scale_factor": primary.scale_factor,
                    "online": true,
                    "takeover_active": local_takeover,
                    "selected": state.selected_target.eq_ignore_ascii_case(DEFAULT_TARGET_ID),
                }));
            }
            for (idx, monitor) in monitors.iter().enumerate() {
                let id = format!("local:monitor-{idx}");
                listed.push(json!({
                    "id": id,
                    "kind": "local_display",
                    "label": format!("Display {idx} ({}x{}{})", monitor.bounds.width, monitor.bounds.height, if monitor.primary { ", primary" } else { "" }),
                    "primary": monitor.primary,
                    "monitor_id": monitor.id,
                    "bounds": monitor.bounds,
                    "scale_factor": monitor.scale_factor,
                    "online": true,
                    "takeover_active": local_takeover,
                    "selected": state.selected_target.eq_ignore_ascii_case(&id),
                }));
            }
            if let Some(hwnd_str) = parse_window_target_hwnd(&state.selected_target) {
                let mut bounds_val = Value::Null;
                let mut online = true;
                #[cfg(target_os = "windows")]
                if let Some(raw) = parse_hwnd_value(&hwnd_str) {
                    if let Some((_, b, _, _, _)) = win32_window_meta::inspect_hwnd(raw) {
                        bounds_val = serde_json::to_value(b)?;
                    } else {
                        online = false;
                    }
                }
                listed.push(json!({
                    "id": state.selected_target,
                    "kind": "local_window",
                    "label": format!("Pinned Window ({hwnd_str})"),
                    "bounds": bounds_val,
                    "online": online,
                    "takeover_active": local_takeover,
                    "selected": true,
                }));
            }
            for rec in &runtime_phones {
                let serial = rec
                    .key
                    .strip_prefix("phone:")
                    .unwrap_or(&rec.key)
                    .to_owned();
                let takeover_active = rec.control.holder == cua_devices::ControlHolder::Human;
                listed.push(json!({
                    "id": rec.key,
                    "kind": "android_phone",
                    "label": if rec.label.trim().is_empty() { rec.key.clone() } else { rec.label.clone() },
                    "provider": "device-runtime",
                    "serial": serial,
                    "online": true,
                    "takeover_active": takeover_active,
                    "controlled_by": control_holder_str(rec.control.holder),
                    "capabilities": device_record_capabilities(rec),
                    "selected": state.selected_target.eq_ignore_ascii_case(&rec.key),
                }));
            }
            for phone in &android_phones {
                listed.push(json!({
                    "id": phone.target_key,
                    "kind": "android_phone",
                    "label": format_android_phone_label(phone),
                    "provider": "android-adb",
                    "serial": phone.canonical_serial,
                    "model": phone.model,
                    "hardware_verified": phone.hardware_verified,
                    "online": true,
                    "selected": state.selected_target.eq_ignore_ascii_case(&phone.target_key),
                }));
            }
            for remote in &remote_targets {
                let r = &remote.record;
                let info = r.to_target_device_info();
                listed.push(json!({
                    "id": r.id,
                    "kind": "remote_desktop",
                    "label": r.label,
                    "provider": info.provider,
                    "state": info.state,
                    "online": r.online,
                    "takeover_active": r.is_human_takeover(),
                    "bounds": info.bounds,
                    "capabilities": r.capabilities,
                    "selected": state.selected_target == r.id,
                }));
            }

            let mut payload = json!({
                "ok": true,
                "selected_target": state.selected_target,
                "takeover_active": local_takeover,
                "takeover_reason": state.takeover_reason,
                "daemon_state": daemon_state,
                "state_path": state_path,
                "targets": listed,
                "providers": providers,
            });
            if !discovery_warnings.is_empty() {
                payload["discovery_warnings"] = Value::Array(discovery_warnings);
            }
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "selected={}  takeover={}",
                    state.selected_target,
                    if local_takeover { "on" } else { "off" }
                );
                for item in payload["targets"].as_array().into_iter().flatten() {
                    let mark = if item["selected"].as_bool() == Some(true) {
                        "*"
                    } else {
                        " "
                    };
                    let id = item["id"].as_str().unwrap_or("-");
                    let kind = item["kind"].as_str().unwrap_or("-");
                    let label = item["label"].as_str().unwrap_or("-");
                    let takeover = if item["takeover_active"].as_bool() == Some(true) {
                        " [TAKEOVER]"
                    } else {
                        ""
                    };
                    println!("{mark} {id:<36}  {kind:<14}  {label}{takeover}");
                }
            }
            Ok(())
        }
        TargetsAction::Select { target_id } => {
            let trimmed = target_id.trim();
            if trimmed.is_empty() {
                return Err(usage_error("target_id must not be empty"));
            }
            let canonical = if trimmed.eq_ignore_ascii_case(DEFAULT_TARGET_ID) {
                DEFAULT_TARGET_ID.to_owned()
            } else if let Some(hwnd_str) = parse_window_target_hwnd(trimmed) {
                let raw = parse_hwnd_value(&hwnd_str).ok_or_else(|| {
                    usage_error(format!("invalid window handle in target '{trimmed}'"))
                })?;
                #[cfg(target_os = "windows")]
                if win32_window_meta::inspect_hwnd(raw).is_none() {
                    return Err(Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "target_not_found",
                        format!("Window target '{trimmed}' does not refer to an open window"),
                        true,
                    )));
                }
                format!("local:window:{}", format_hwnd_hex(raw))
            } else if is_local_target_id(trimmed) {
                let (topology, _) = query_local_topology(ipc_endpoint).await?;
                let monitors = sorted_monitors(topology.monitors);
                let (idx, _) = resolve_local_monitor(trimmed, &monitors).ok_or_else(|| {
                    Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "target_not_found",
                        format!("Unknown local display target '{trimmed}'"),
                        true,
                    )) as Error
                })?;
                format!("local:monitor-{idx}")
            } else if is_phone_target_id(trimmed) {
                if let Some(client) = connect_active_device_ipc(ipc_endpoint).await {
                    let snap = client
                        .snapshot(cua_devices::CatalogScope::default())
                        .await
                        .map_err(|err| map_device_ipc_error(trimmed, err))?;
                    if let Some(rec) = find_device_runtime_phone(&snap.records, trimmed) {
                        if !device_record_is_online(rec) {
                            return Err(Box::new(CodedError::with_detail(
                                ExitStatusCode::Unavailable,
                                "target_offline",
                                format!("Android phone target '{}' is offline in DeviceRuntime", rec.key),
                                true,
                            )) as Error);
                        }
                        rec.key.clone()
                    } else {
                        let phones = discover_online_android_phones_checked(
                            ANDROID_DISCOVERY_TIMEOUT,
                            cancel,
                        )
                        .await
                        .map_err(|reason| {
                            Box::new(CodedError::with_detail(
                                ExitStatusCode::Unavailable,
                                "target_not_found",
                                format!("Android phone target '{trimmed}' unavailable: {reason}"),
                                true,
                            )) as Error
                        })?;
                        let resolved = cua_devices_android::adb::resolve_phone_target(
                            trimmed,
                            &phones,
                            None,
                            None,
                        )
                        .map_err(|err| {
                            Box::new(CodedError::with_detail(
                                ExitStatusCode::Unavailable,
                                "target_not_found",
                                format!("Android phone target '{trimmed}' unavailable: {err}"),
                                true,
                            )) as Error
                        })?;
                        resolved.target_key.clone()
                    }
                } else {
                    let phones = discover_online_android_phones_checked(
                        ANDROID_DISCOVERY_TIMEOUT,
                        cancel,
                    )
                    .await
                    .map_err(|reason| {
                        Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "target_not_found",
                            format!("Android phone target '{trimmed}' unavailable: {reason}"),
                            true,
                        )) as Error
                    })?;
                    let resolved = cua_devices_android::adb::resolve_phone_target(
                        trimmed,
                        &phones,
                        None,
                        None,
                    )
                    .map_err(|err| {
                        Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "target_not_found",
                            format!("Android phone target '{trimmed}' unavailable: {err}"),
                            true,
                        )) as Error
                    })?;
                    resolved.target_key.clone()
                }
            } else {
                let remote = find_remote_target(trimmed, cancel).await?;
                remote.record.id
            };

            let previous = state.selected_target.clone();
            if previous != canonical {
                state.last_zoom = None;
            }
            state.selected_target = canonical.clone();
            save_cli_state(&state_path, &state)?;

            let payload = json!({
                "ok": true,
                "selected_target": canonical,
                "previous_target": previous,
                "state_path": state_path,
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!("Selected target: {canonical}");
            }
            Ok(())
        }
        TargetsAction::Takeover {
            mode,
            target,
            reason,
        } => {
            let resolved_target = target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&state.selected_target)
                .to_owned();

            if is_phone_target_id(&resolved_target) {
                let device_client = match mode {
                    TakeoverMode::Status => connect_active_device_ipc(ipc_endpoint).await,
                    TakeoverMode::On | TakeoverMode::Off => {
                        connect_trusted_device_ipc(ipc_endpoint).await
                    }
                };
                if let Some(client) = device_client {
                    let snap = client
                        .snapshot(cua_devices::CatalogScope::default())
                        .await
                        .map_err(|err| map_device_ipc_error(&resolved_target, err))?;
                    let Some(rec) = find_device_runtime_phone(&snap.records, &resolved_target)
                    else {
                        return Err(Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "target_offline",
                            format!(
                                "Android phone target '{resolved_target}' is not online in DeviceRuntime (selected target remains frozen)"
                            ),
                            true,
                        )));
                    };
                    if !device_record_is_online(rec) {
                        return Err(Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "target_offline",
                            format!(
                                "Android phone target '{}' is offline (selected target remains frozen)",
                                rec.key
                            ),
                            true,
                        )));
                    }
                    let canonical_key = rec.key.clone();
                    let payload = match mode {
                        TakeoverMode::Status => json!({
                            "ok": true,
                            "target": canonical_key,
                            "takeover_active": rec.control.holder == cua_devices::ControlHolder::Human,
                            "controlled_by": control_holder_str(rec.control.holder),
                            "control_kind": rec.control.kind,
                            "control_epoch": rec.control.epoch,
                            "online": true,
                            "source": "device_runtime",
                        }),
                        TakeoverMode::On => {
                            let receipt = client
                                .takeover(
                                    &canonical_key,
                                    cua_devices::ActorOrigin::Human,
                                    cua_devices::ControlKind::ManualLock,
                                    "kikidive-cli",
                                    reason,
                                )
                                .await
                                .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                            let holder = receipt
                                .control
                                .as_ref()
                                .map(|c| c.holder)
                                .unwrap_or(cua_devices::ControlHolder::Human);
                            json!({
                                "ok": true,
                                "target": canonical_key,
                                "takeover_active": holder == cua_devices::ControlHolder::Human,
                                "controlled_by": control_holder_str(holder),
                                "control_epoch": receipt.control.as_ref().map(|c| c.epoch).unwrap_or(0),
                                "online": true,
                                "source": "device_runtime",
                            })
                        }
                        TakeoverMode::Off => {
                            let receipt = client
                                .release_takeover(
                                    &canonical_key,
                                    cua_devices::ActorOrigin::Human,
                                    Some("kikidive-cli".to_owned()),
                                    reason,
                                )
                                .await
                                .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                            let holder = receipt
                                .control
                                .as_ref()
                                .map(|c| c.holder)
                                .unwrap_or(cua_devices::ControlHolder::Free);
                            json!({
                                "ok": true,
                                "target": canonical_key,
                                "takeover_active": holder == cua_devices::ControlHolder::Human,
                                "controlled_by": control_holder_str(holder),
                                "control_epoch": receipt.control.as_ref().map(|c| c.epoch).unwrap_or(0),
                                "online": true,
                                "source": "device_runtime",
                            })
                        }
                    };
                    if json_output {
                        print_json(&payload)?;
                    } else {
                        println!(
                            "target={}  takeover={}",
                            payload["target"].as_str().unwrap_or(&canonical_key),
                            if payload["takeover_active"].as_bool() == Some(true) {
                                "on"
                            } else {
                                "off"
                            }
                        );
                    }
                    return Ok(());
                }

                // Daemon offline: direct read-only status check via ADB; mutating takeover requires
                // the resident DeviceRuntime to own the control lease.
                let phones =
                    discover_online_android_phones_checked(ANDROID_DISCOVERY_TIMEOUT, cancel)
                        .await
                        .map_err(|err_msg| {
                            Box::new(CodedError::with_detail(
                                ExitStatusCode::Unavailable,
                                "target_offline",
                                format!(
                                    "Android phone target '{resolved_target}' unavailable: {err_msg}"
                                ),
                                true,
                            )) as Error
                        })?;
                let resolved = cua_devices_android::adb::resolve_phone_target(
                    &resolved_target,
                    &phones,
                    None,
                    None,
                )
                .map_err(|err| {
                    Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "target_offline",
                        format!(
                            "Android phone target '{resolved_target}' is offline (selected target remains frozen): {err}"
                        ),
                        true,
                    )) as Error
                })?;
                match mode {
                    TakeoverMode::Status => {
                        let payload = json!({
                            "ok": true,
                            "target": resolved.target_key,
                            "takeover_active": false,
                            "controlled_by": Value::Null,
                            "online": true,
                            "source": "adb_direct",
                        });
                        if json_output {
                            print_json(&payload)?;
                        } else {
                            println!("target={}  takeover=off", resolved.target_key);
                        }
                        return Ok(());
                    }
                    TakeoverMode::On | TakeoverMode::Off => {
                        return Err(Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "service_unavailable",
                            format!(
                                "Resident DeviceRuntime is not running; start it with `kikidive daemon start --json` to toggle Human Takeover on '{}'",
                                resolved.target_key
                            ),
                            true,
                        )));
                    }
                }
            }

            if !is_local_target_id(&resolved_target) {
                let remote = find_remote_target(&resolved_target, cancel.clone()).await?;
                let payload = match mode {
                    TakeoverMode::Status => json!({
                        "ok": true,
                        "target": remote.record.id,
                        "takeover_active": remote.record.is_human_takeover(),
                        "controlled_by": remote.record.controlled_by,
                        "online": remote.record.online,
                    }),
                    TakeoverMode::On | TakeoverMode::Off => {
                        let active = mode == TakeoverMode::On;
                        let resp = remote
                            .client
                            .set_takeover(
                                &UuTakeoverRequest {
                                    target_id: remote.record.id.clone(),
                                    active,
                                    reason,
                                },
                                cancel,
                            )
                            .await
                            .map_err(map_target_error)?;
                        json!({
                            "ok": resp.ok,
                            "target": resp.target_id,
                            "takeover_active": resp.takeover_active,
                            "controlled_by": resp.controlled_by,
                        })
                    }
                };
                if json_output {
                    print_json(&payload)?;
                } else {
                    println!(
                        "target={}  takeover={}",
                        payload["target"].as_str().unwrap_or(&resolved_target),
                        if payload["takeover_active"].as_bool() == Some(true) {
                            "on"
                        } else {
                            "off"
                        }
                    );
                }
                return Ok(());
            }

            let e1 = E1Client::new(ipc_endpoint.to_path_buf());
            let mut daemon_state = e1.status().await.ok().map(|s| s.state);
            match mode {
                TakeoverMode::Status => {}
                TakeoverMode::On => {
                    state.takeover_active = true;
                    state.takeover_reason = reason.or_else(|| Some("manual_cli_takeover".into()));
                    save_cli_state(&state_path, &state)?;
                    if daemon_state.is_some() {
                        let _ = e1.pause().await;
                        daemon_state = e1.status().await.ok().map(|s| s.state);
                    }
                }
                TakeoverMode::Off => {
                    state.takeover_active = false;
                    state.takeover_reason = None;
                    save_cli_state(&state_path, &state)?;
                    if matches!(daemon_state, Some(SessionState::Paused)) {
                        let _ = e1.resume().await;
                        daemon_state = e1.status().await.ok().map(|s| s.state);
                    }
                }
            }
            let effective_takeover =
                state.takeover_active || daemon_state.is_some_and(is_session_blocked);
            let payload = json!({
                "ok": true,
                "target": resolved_target,
                "takeover_active": effective_takeover,
                "cli_takeover_active": state.takeover_active,
                "takeover_reason": state.takeover_reason,
                "daemon_state": daemon_state,
                "state_path": state_path,
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "target={}  takeover={}",
                    resolved_target,
                    if effective_takeover { "on" } else { "off" }
                );
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Command 2: `observe`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
struct CursorJson {
    x: i32,
    y: i32,
    norm_x: f64,
    norm_y: f64,
}

fn project_cursor(pointer: Option<PointerState>, source_bounds: Rect, roi: Rect) -> Option<CursorJson> {
    let pointer = pointer?;
    let (px, py) = pointer.point.to_pixel(source_bounds).ok()?;
    let norm_x = if roi.width <= 1 {
        0.0
    } else {
        ((f64::from(px - roi.x) / f64::from(roi.width - 1)) * 1000.0).clamp(0.0, 1000.0)
    };
    let norm_y = if roi.height <= 1 {
        0.0
    } else {
        ((f64::from(py - roi.y) / f64::from(roi.height - 1)) * 1000.0).clamp(0.0, 1000.0)
    };
    Some(CursorJson {
        x: px,
        y: py,
        norm_x: (norm_x * 10.0).round() / 10.0,
        norm_y: (norm_y * 10.0).round() / 10.0,
    })
}

fn project_active_window(window: Option<&WindowInfo>) -> Value {
    match window {
        Some(win) => json!({
            "hwnd": win.id,
            "title": win.title,
            "process_name": win.app,
            "bounds": win.bounds,
        }),
        None => Value::Null,
    }
}

fn resolve_capture_output_path(
    config_dir: &Path,
    explicit: Option<&Path>,
    prefix: &str,
) -> Result<PathBuf, Error> {
    let path = match explicit {
        Some(p) => {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::path::absolute(p)?
            }
        }
        None => cli_captures_dir_in(config_dir).join(format!("{prefix}-{}.png", now_unix_ms())),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(path)
}

pub async fn run_observe(
    args: ObserveArgs,
    ipc_endpoint: &Path,
    json_output: bool,
) -> Result<(), Error> {
    let payload = execute_observe(args, ipc_endpoint, "observe").await?;
    if json_output {
        print_json(&payload)?;
    } else {
        println!(
            "target={}  image={}x{}  screen={}x{}  path={}",
            payload["target"].as_str().unwrap_or("-"),
            payload["image_width"].as_u64().unwrap_or(0),
            payload["image_height"].as_u64().unwrap_or(0),
            payload["screen_width"].as_u64().unwrap_or(0),
            payload["screen_height"].as_u64().unwrap_or(0),
            payload["screenshot_path"].as_str().unwrap_or("-"),
        );
    }
    Ok(())
}

async fn execute_observe(
    args: ObserveArgs,
    ipc_endpoint: &Path,
    file_prefix: &str,
) -> Result<Value, Error> {
    let config_dir = resolve_config_dir()?;
    let state_path = cli_state_path_in(&config_dir);
    let mut state = load_cli_state(&state_path)?;
    let target_id = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.selected_target)
        .to_owned();
    let out_path = resolve_capture_output_path(&config_dir, args.out.as_deref(), file_prefix)?;

    if is_phone_target_id(&target_id) {
        return observe_phone_target(
            &target_id,
            &args,
            &out_path,
            &state_path,
            &mut state,
            ipc_endpoint,
        )
        .await;
    }

    if !is_local_target_id(&target_id) {
        return observe_remote_target(&target_id, &args, &out_path).await;
    }

    // Local window target (`local:window:<hwnd>`)
    if let Some(hwnd_str) = parse_window_target_hwnd(&target_id) {
        return observe_local_window(
            &target_id,
            &hwnd_str,
            &args,
            &out_path,
            &state_path,
            &mut state,
        )
        .await;
    }

    // Local display target (`local:primary` / `local:monitor-<idx>`)
    let (topology, _) = query_local_topology(ipc_endpoint).await?;
    let monitors = sorted_monitors(topology.monitors);
    let (_, monitor) = resolve_local_monitor(&target_id, &monitors).ok_or_else(|| {
        Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_not_found",
            format!("Unknown local display target '{target_id}'"),
            true,
        )) as Error
    })?;
    let screen_bounds = monitor.bounds;
    let monitor_native_id = Some(monitor.id.clone());
    let roi = match args.zoom {
        Some(zoom) => zoom_rect_to_physical_roi(screen_bounds, zoom)?,
        None => screen_bounds,
    };
    let need_a11y = args.a11y || args.overlay == OverlayKind::Som;
    let max_size = (args.max_width > 0).then_some((args.max_width, u32::MAX));

    // Prefer live E1 daemon when reachable; otherwise capture directly via `platform_desktop()`.
    let (mut img, active_window, pointer, a11y_summary) =
        capture_local_display(ipc_endpoint, monitor_native_id, screen_bounds, roi, max_size, need_a11y).await?;

    let (img_w, img_h) = img.dimensions();
    let mapper = CoordMapper::new(screen_bounds, roi, (img_w, img_h), None)
        .map_err(|err| usage_error(err.to_string()))?;

    let mut som_elements: Option<Vec<SomElement>> = None;
    match args.overlay {
        OverlayKind::None => {}
        OverlayKind::Grid => draw_grid_overlay(&mut img),
        OverlayKind::Som => {
            if let Some(ax) = a11y_summary.as_ref() {
                som_elements = Some(draw_som_overlay(&mut img, &mapper, ax));
            }
        }
    }

    let png_bytes = encode_png_rgba(&img, PngCompression::Fast, PngFilter::Sub)
        .map_err(|err| Box::new(CodedError::with_detail(ExitStatusCode::Runtime, "encode_failed", err, true)) as Error)?;
    std::fs::write(&out_path, &png_bytes)?;

    // Persist or clear last_zoom for subsequent `act --zoom-relative`.
    if args.zoom.is_some() || state.last_zoom.is_some() {
        state.last_zoom = args.zoom.map(|zoom| LastZoomContext {
            target_id: target_id.clone(),
            source_bounds: screen_bounds,
            roi,
            image_width: img_w,
            image_height: img_h,
            zoom,
        });
        save_cli_state(&state_path, &state)?;
    }

    let cursor = project_cursor(pointer, screen_bounds, roi);
    let mut payload = json!({
        "ok": true,
        "target": target_id,
        "screenshot_path": out_path,
        "image_width": img_w,
        "image_height": img_h,
        "screen_width": screen_bounds.width,
        "screen_height": screen_bounds.height,
        "coord_space": "normalized_1000",
        "overlay": args.overlay,
        "cursor": cursor,
        "active_window": project_active_window(active_window.as_ref()),
    });
    if let Some(zoom) = args.zoom {
        payload["zoom"] = serde_json::to_value(zoom)?;
        payload["crop_bounds"] = serde_json::to_value(roi)?;
    }
    if need_a11y {
        payload["a11y"] = serde_json::to_value(&a11y_summary)?;
    }
    if let Some(elements) = som_elements {
        payload["som_elements"] = serde_json::to_value(elements)?;
    }
    Ok(payload)
}

async fn capture_local_display(
    ipc_endpoint: &Path,
    monitor_id: Option<String>,
    screen_bounds: Rect,
    roi: Rect,
    max_size: Option<(u32, u32)>,
    need_a11y: bool,
) -> Result<(RgbaImage, Option<WindowInfo>, Option<PointerState>, Option<AxSummary>), Error> {
    let e1 = E1Client::new(ipc_endpoint.to_path_buf());
    if let Ok(status) = e1.status_full().await
        && status.capabilities.observe_view
        && !is_session_blocked(status.session.state)
    {
        let a11y_cfg = EffectiveA11yConfig::default();
        let req = ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: monitor_id.clone(),
                max_size,
            },
            source_id: None,
            roi: Some(roi),
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: need_a11y,
            max_accessibility_nodes: need_a11y.then_some(a11y_cfg.max_nodes),
            max_accessibility_depth: need_a11y.then_some(a11y_cfg.max_depth),
            accessibility_text_cap_chars: need_a11y.then_some(a11y_cfg.text_cap_chars),
            accessibility_timeout_ms: need_a11y.then_some(a11y_cfg.timeout_ms),
            resize_filter: Some(ResizeFilter::FastBilinear),
            png_compression: Some(PngCompression::Fast),
            png_filter: Some(PngFilter::Sub),
            jpeg_subsampling: None,
        };
        if let Ok((meta, raw_bytes)) = e1.observe_view(req).await {
            let decoded = image::load_from_memory(&raw_bytes)
                .map_err(|err| format!("failed to decode E1 observation PNG: {err}"))?
                .to_rgba8();
            return Ok((decoded, meta.active_window, meta.pointer, meta.accessibility));
        }
    }

    // Standalone direct passive capture through `deskdive::desktop::platform_desktop()`.
    let desktop = platform_desktop()?;
    let obs = desktop
        .observe_passive(CaptureRequest {
            monitor_id,
            max_size: None,
        })
        .await?;
    let offset_x = u32::try_from(roi.x.saturating_sub(obs.bounds.x)).unwrap_or(0);
    let offset_y = u32::try_from(roi.y.saturating_sub(obs.bounds.y)).unwrap_or(0);
    let frame = &obs.frame;
    let crop_w = roi.width.min(frame.width().saturating_sub(offset_x)).max(1);
    let crop_h = roi.height.min(frame.height().saturating_sub(offset_y)).max(1);
    let cropped = if offset_x == 0
        && offset_y == 0
        && crop_w == frame.width()
        && crop_h == frame.height()
    {
        (**frame).clone()
    } else {
        image::imageops::crop_imm(frame.as_ref(), offset_x, offset_y, crop_w, crop_h).to_image()
    };
    let resized = match fit_rgba_inside(&cropped, max_size, ResizeFilter::FastBilinear) {
        Ok(Some(img)) => img,
        Ok(None) => cropped,
        Err(err) => {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "resize_failed",
                err,
                true,
            )));
        }
    };
    let a11y_summary = if need_a11y {
        let win_id = obs.active_window.as_ref().map(|w| w.id.as_str());
        Some(
            desktop
                .accessibility_summary_with_config(win_id, EffectiveA11yConfig::default())
                .await,
        )
    } else {
        None
    };
    // Ensure pointer bounds align with `screen_bounds`.
    let _ = screen_bounds;
    Ok((resized, obs.active_window, obs.pointer, a11y_summary))
}

async fn observe_local_window(
    target_id: &str,
    hwnd_str: &str,
    args: &ObserveArgs,
    out_path: &Path,
    state_path: &Path,
    state: &mut CliTargetState,
) -> Result<Value, Error> {
    #[cfg(target_os = "windows")]
    {
        let raw = parse_hwnd_value(hwnd_str)
            .ok_or_else(|| usage_error(format!("invalid window handle '{hwnd_str}'")))?;
        let captured = tokio::task::spawn_blocking(move || {
            deskdive::desktop::win32::capture::capture_window(raw as isize)
        })
        .await
        .map_err(|err| format!("window capture join failed: {err}"))?
        .map_err(|err| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "window_capture_failed",
                err.to_string(),
                true,
            )) as Error
        })?;

        let (full_w, full_h) = captured.image.dimensions();
        let screen_bounds = Rect {
            x: captured.geometry.left,
            y: captured.geometry.top,
            width: full_w.max(1),
            height: full_h.max(1),
        };
        let local_bounds = Rect {
            x: 0,
            y: 0,
            width: full_w.max(1),
            height: full_h.max(1),
        };
        let local_roi = match args.zoom {
            Some(zoom) => zoom_rect_to_physical_roi(local_bounds, zoom)?,
            None => local_bounds,
        };
        let cropped = if args.zoom.is_some() {
            image::imageops::crop_imm(
                &captured.image,
                local_roi.x.max(0) as u32,
                local_roi.y.max(0) as u32,
                local_roi.width,
                local_roi.height,
            )
            .to_image()
        } else {
            captured.image
        };
        let max_size = (args.max_width > 0).then_some((args.max_width, u32::MAX));
        let mut img = match fit_rgba_inside(&cropped, max_size, ResizeFilter::FastBilinear) {
            Ok(Some(resized)) => resized,
            Ok(None) => cropped,
            Err(err) => return Err(err.into()),
        };
        let (img_w, img_h) = img.dimensions();
        let abs_roi = Rect {
            x: screen_bounds.x + local_roi.x,
            y: screen_bounds.y + local_roi.y,
            width: local_roi.width,
            height: local_roi.height,
        };
        let mapper = CoordMapper::new(screen_bounds, abs_roi, (img_w, img_h), None)
            .map_err(|err| usage_error(err.to_string()))?;

        let need_a11y = args.a11y || args.overlay == OverlayKind::Som;
        let a11y_summary = if need_a11y {
            let desktop = platform_desktop()?;
            let hwnd_hex = format_hwnd_hex(raw);
            Some(
                desktop
                    .accessibility_summary_with_config(
                        Some(&hwnd_hex),
                        EffectiveA11yConfig::default(),
                    )
                    .await,
            )
        } else {
            None
        };

        let mut som_elements = None;
        match args.overlay {
            OverlayKind::None => {}
            OverlayKind::Grid => draw_grid_overlay(&mut img),
            OverlayKind::Som => {
                if let Some(ax) = a11y_summary.as_ref() {
                    som_elements = Some(draw_som_overlay(&mut img, &mapper, ax));
                }
            }
        }
        let png_bytes = encode_png_rgba(&img, PngCompression::Fast, PngFilter::Sub)
            .map_err(|err| Box::new(CodedError::with_detail(ExitStatusCode::Runtime, "encode_failed", err, true)) as Error)?;
        std::fs::write(out_path, &png_bytes)?;

        if args.zoom.is_some() || state.last_zoom.is_some() {
            state.last_zoom = args.zoom.map(|zoom| LastZoomContext {
                target_id: target_id.to_owned(),
                source_bounds: screen_bounds,
                roi: abs_roi,
                image_width: img_w,
                image_height: img_h,
                zoom,
            });
            save_cli_state(state_path, state)?;
        }

        let mut payload = json!({
            "ok": true,
            "target": target_id,
            "screenshot_path": out_path,
            "image_width": img_w,
            "image_height": img_h,
            "screen_width": screen_bounds.width,
            "screen_height": screen_bounds.height,
            "coord_space": "normalized_1000",
            "overlay": args.overlay,
            "capture_backend": captured.backend,
            "cursor": Value::Null,
            "active_window": {
                "hwnd": format_hwnd_hex(raw),
                "bounds": screen_bounds,
            },
        });
        if let Some(zoom) = args.zoom {
            payload["zoom"] = serde_json::to_value(zoom)?;
            payload["crop_bounds"] = serde_json::to_value(abs_roi)?;
        }
        if need_a11y {
            payload["a11y"] = serde_json::to_value(&a11y_summary)?;
        }
        if let Some(elements) = som_elements {
            payload["som_elements"] = serde_json::to_value(elements)?;
        }
        Ok(payload)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (target_id, hwnd_str, args, out_path, state_path, state);
        Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "window_capture_unsupported",
            "Window-targeted capture (local:window:<hwnd>) is currently implemented on Windows.",
            true,
        )))
    }
}

struct FinalizedPhoneImage {
    png_bytes: Vec<u8>,
    image_width: u32,
    image_height: u32,
    screen_width: u32,
    screen_height: u32,
    crop_bounds: Option<Rect>,
}

fn finalize_phone_png(raw_png: &[u8], args: &ObserveArgs) -> Result<FinalizedPhoneImage, Error> {
    if args.overlay == OverlayKind::Som {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Usage,
            "unsupported_overlay",
            "Android phone observe supports --overlay none or grid; som overlay requires accessibility node geometry",
            true,
        )));
    }
    let decoded = image::load_from_memory(raw_png)
        .map_err(|err| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "decode_failed",
                format!("failed to decode phone screenshot PNG: {err}"),
                true,
            )) as Error
        })?
        .to_rgba8();
    let (full_w, full_h) = decoded.dimensions();
    let full_bounds = Rect {
        x: 0,
        y: 0,
        width: full_w.max(1),
        height: full_h.max(1),
    };
    let crop_bounds = match args.zoom {
        Some(zoom) => Some(zoom_rect_to_physical_roi(full_bounds, zoom)?),
        None => None,
    };
    let mut modified = false;
    let cropped = if let Some(roi) = crop_bounds {
        modified = true;
        image::imageops::crop_imm(
            &decoded,
            roi.x.max(0) as u32,
            roi.y.max(0) as u32,
            roi.width,
            roi.height,
        )
        .to_image()
    } else {
        decoded
    };
    let max_size = (args.max_width > 0).then_some((args.max_width, u32::MAX));
    let mut img = match fit_rgba_inside(&cropped, max_size, ResizeFilter::FastBilinear) {
        Ok(Some(resized)) => {
            modified = true;
            resized
        }
        Ok(None) => cropped,
        Err(err) => return Err(err.into()),
    };
    if args.overlay == OverlayKind::Grid {
        draw_grid_overlay(&mut img);
        modified = true;
    }
    let (image_width, image_height) = img.dimensions();
    let png_bytes = if modified {
        encode_png_rgba(&img, PngCompression::Fast, PngFilter::Sub).map_err(|err| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "encode_failed",
                err,
                true,
            )) as Error
        })?
    } else {
        raw_png.to_vec()
    };
    Ok(FinalizedPhoneImage {
        png_bytes,
        image_width,
        image_height,
        screen_width: full_w,
        screen_height: full_h,
        crop_bounds,
    })
}

async fn observe_phone_target(
    target_id: &str,
    args: &ObserveArgs,
    out_path: &Path,
    state_path: &Path,
    state: &mut CliTargetState,
    ipc_endpoint: &Path,
) -> Result<Value, Error> {
    if args.overlay == OverlayKind::Som {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Usage,
            "unsupported_overlay",
            "Android phone observe supports --overlay none or grid; som overlay requires accessibility node geometry",
            true,
        )));
    }
    let cancel = CancellationToken::new();
    if let Some(client) = connect_active_device_ipc(ipc_endpoint).await {
        let snap = client
            .snapshot(cua_devices::CatalogScope::default())
            .await
            .map_err(|err| map_device_ipc_error(target_id, err))?;
        let Some(rec) = find_device_runtime_phone(&snap.records, target_id) else {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_offline",
                format!(
                    "Android phone target '{target_id}' is not online in DeviceRuntime (selected target remains frozen)"
                ),
                true,
            )));
        };
        if !device_record_is_online(rec) {
            return Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_offline",
                format!(
                    "Android phone target '{}' is offline (selected target remains frozen)",
                    rec.key
                ),
                true,
            )));
        }
        let canonical = rec.key.clone();
        // When cropping (`--zoom`) or drawing overlays, request the unscaled frame so
        // zoom coordinates map to full native pixels before applying `--max-width`.
        let ipc_max_size = if args.zoom.is_some() || args.overlay != OverlayKind::None {
            None
        } else {
            (args.max_width > 0).then_some((args.max_width, u32::MAX))
        };
        let obs_opts = cua_devices::ObserveOptions {
            passive: true,
            encoding: cua_devices::FrameEncoding::Png,
            max_size: ipc_max_size,
            include_accessibility: args.a11y,
            ..cua_devices::ObserveOptions::default()
        };
        let frame = client
            .observe(&canonical, obs_opts)
            .await
            .map_err(|err| map_device_ipc_error(&canonical, err))?;
        let (src_w, src_h) = frame.frame_ref.transform.source_px;
        let needs_postprocess = args.zoom.is_some()
            || args.overlay != OverlayKind::None
            || (args.max_width > 0 && frame.width > args.max_width);
        let finalized = if needs_postprocess {
            let mut processed = finalize_phone_png(&frame.bytes, args)?;
            if src_w > 0 && src_h > 0 {
                processed.screen_width = src_w;
                processed.screen_height = src_h;
            }
            processed
        } else {
            FinalizedPhoneImage {
                png_bytes: frame.bytes.to_vec(),
                image_width: frame.width,
                image_height: frame.height,
                screen_width: if src_w > 0 { src_w } else { frame.width },
                screen_height: if src_h > 0 { src_h } else { frame.height },
                crop_bounds: None,
            }
        };
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, &finalized.png_bytes)?;
        if args.zoom.is_some() || state.last_zoom.is_some() {
            let screen_bounds = Rect {
                x: 0,
                y: 0,
                width: finalized.screen_width.max(1),
                height: finalized.screen_height.max(1),
            };
            state.last_zoom = args.zoom.map(|zoom| LastZoomContext {
                target_id: canonical.clone(),
                source_bounds: screen_bounds,
                roi: finalized.crop_bounds.unwrap_or(screen_bounds),
                image_width: finalized.image_width,
                image_height: finalized.image_height,
                zoom,
            });
            save_cli_state(state_path, state)?;
        }
        let mut payload = json!({
            "ok": true,
            "target": canonical,
            "screenshot_path": out_path,
            "image_width": finalized.image_width,
            "image_height": finalized.image_height,
            "screen_width": finalized.screen_width,
            "screen_height": finalized.screen_height,
            "coord_space": "normalized_1000",
            "overlay": args.overlay,
            "frame_seq": frame.frame_ref.source_seq,
            "takeover_active": rec.control.holder == cua_devices::ControlHolder::Human,
            "controlled_by": control_holder_str(rec.control.holder),
            "source": "device_runtime",
        });
        if let Some(zoom) = args.zoom {
            payload["zoom"] = serde_json::to_value(zoom)?;
            if let Some(roi) = finalized.crop_bounds {
                payload["crop_bounds"] = serde_json::to_value(roi)?;
            }
        }
        return Ok(payload);
    }

    // Fallback when resident daemon is offline: direct read-only ADB screencap on the exact
    // canonical phone serial (never snaps back to local desktop or legacy Node provider).
    let phones = discover_online_android_phones_checked(ANDROID_DISCOVERY_TIMEOUT, cancel.clone())
        .await
        .map_err(|reason| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_offline",
                format!("Android phone target '{target_id}' unavailable: {reason}"),
                true,
            )) as Error
        })?;
    let resolved =
        cua_devices_android::adb::resolve_phone_target(target_id, &phones, None, None).map_err(
            |err| {
                Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "target_offline",
                    format!(
                        "Android phone target '{target_id}' is offline (selected target remains frozen): {err}"
                    ),
                    true,
                )) as Error
            },
        )?;
    let Some((adb, _)) = cua_devices_android::adb::AndroidAdbClient::discover(
        &cua_devices_android::adb::AdbDiscoveryOptions::default(),
    ) else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "adb_unavailable",
            "adb executable not found in PATH or Android SDK",
            true,
        )));
    };
    let shot = adb
        .screenshot_png(&resolved.canonical_serial, cancel)
        .await
        .map_err(|err| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "phone_observe_failed",
                format!("ADB screenshot failed on '{}': {err}", resolved.target_key),
                true,
            )) as Error
        })?;
    let needs_postprocess = args.zoom.is_some()
        || args.overlay != OverlayKind::None
        || (args.max_width > 0 && shot.width > args.max_width);
    let finalized = if needs_postprocess {
        finalize_phone_png(&shot.png_bytes, args)?
    } else {
        FinalizedPhoneImage {
            png_bytes: shot.png_bytes,
            image_width: shot.width,
            image_height: shot.height,
            screen_width: shot.width,
            screen_height: shot.height,
            crop_bounds: None,
        }
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, &finalized.png_bytes)?;
    if args.zoom.is_some() || state.last_zoom.is_some() {
        let screen_bounds = Rect {
            x: 0,
            y: 0,
            width: finalized.screen_width.max(1),
            height: finalized.screen_height.max(1),
        };
        state.last_zoom = args.zoom.map(|zoom| LastZoomContext {
            target_id: resolved.target_key.clone(),
            source_bounds: screen_bounds,
            roi: finalized.crop_bounds.unwrap_or(screen_bounds),
            image_width: finalized.image_width,
            image_height: finalized.image_height,
            zoom,
        });
        save_cli_state(state_path, state)?;
    }
    let mut payload = json!({
        "ok": true,
        "target": resolved.target_key,
        "screenshot_path": out_path,
        "image_width": finalized.image_width,
        "image_height": finalized.image_height,
        "screen_width": finalized.screen_width,
        "screen_height": finalized.screen_height,
        "coord_space": "normalized_1000",
        "overlay": args.overlay,
        "takeover_active": false,
        "controlled_by": Value::Null,
        "source": "adb_direct",
    });
    if let Some(zoom) = args.zoom {
        payload["zoom"] = serde_json::to_value(zoom)?;
        if let Some(roi) = finalized.crop_bounds {
            payload["crop_bounds"] = serde_json::to_value(roi)?;
        }
    }
    Ok(payload)
}

async fn observe_remote_target(
    target_id: &str,
    args: &ObserveArgs,
    out_path: &Path,
) -> Result<Value, Error> {
    let cancel = CancellationToken::new();
    let remote = find_remote_target(target_id, cancel.clone()).await?;
    let mut req = UuObserveRequest::for_target(&remote.record.id);
    if args.max_width > 0 {
        req.max_width = Some(args.max_width);
    }
    if args.overlay != OverlayKind::None {
        req.overlay = Some(args.overlay.as_str().to_owned());
    }
    if let Some(zoom) = args.zoom {
        req.zoom = Some(json!({
            "x": zoom.x,
            "y": zoom.y,
            "width": zoom.width,
            "height": zoom.height,
        }));
    }
    let resp = remote
        .client
        .observe(&req, cancel)
        .await
        .map_err(map_target_error)?;

    let b64 = resp
        .get("imageBase64")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "remote_invalid_observe",
                "Remote provider /v1/observe response missing imageBase64",
                true,
            )) as Error
        })?;
    let raw_bytes = BASE64_STANDARD
        .decode(b64)
        .map_err(|err| format!("failed to decode remote imageBase64: {err}"))?;
    let mime = resp
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    let (png_bytes, decoded_w, decoded_h) = if mime.eq_ignore_ascii_case("image/png") {
        let img = image::load_from_memory(&raw_bytes)
            .map_err(|err| format!("remote provider returned invalid PNG: {err}"))?;
        (raw_bytes, img.width(), img.height())
    } else {
        let img = image::load_from_memory(&raw_bytes)
            .map_err(|err| format!("remote provider returned unreadable image: {err}"))?
            .to_rgba8();
        let (w, h) = img.dimensions();
        let png = encode_png_rgba(&img, PngCompression::Fast, PngFilter::Sub)
            .map_err(|err| format!("failed to re-encode remote image as PNG: {err}"))?;
        (png, w, h)
    };
    std::fs::write(out_path, &png_bytes)?;

    let image_width = resp
        .pointer("/imageSize/width")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(decoded_w);
    let image_height = resp
        .pointer("/imageSize/height")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(decoded_h);
    let screen_width = resp
        .pointer("/logicalSize/width")
        .or_else(|| resp.pointer("/dimensions/width"))
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| remote.record.dimensions.as_ref().map(|d| d.width))
        .unwrap_or(image_width);
    let screen_height = resp
        .pointer("/logicalSize/height")
        .or_else(|| resp.pointer("/dimensions/height"))
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| remote.record.dimensions.as_ref().map(|d| d.height))
        .unwrap_or(image_height);

    let mut payload = json!({
        "ok": true,
        "target": remote.record.id,
        "screenshot_path": out_path,
        "image_width": image_width,
        "image_height": image_height,
        "screen_width": screen_width,
        "screen_height": screen_height,
        "coord_space": "normalized_1000",
        "overlay": args.overlay,
        "cursor": resp.get("cursor").cloned().unwrap_or(Value::Null),
        "active_window": resp.get("foregroundWindow").cloned().unwrap_or(Value::Null),
    });
    if let Some(zoom) = args.zoom {
        payload["zoom"] = serde_json::to_value(zoom)?;
    }
    if args.a11y
        && let Some(ax) = resp.get("accessibility").or_else(|| resp.get("accessibilitySummary"))
    {
        payload["a11y"] = ax.clone();
    }
    Ok(payload)
}

// ---------------------------------------------------------------------------
// Command 3: `act`
// ---------------------------------------------------------------------------

pub async fn run_act<F, Fut>(
    args: ActArgs,
    ipc_endpoint: &Path,
    json_output: bool,
    ensure_local_resident: F,
) -> Result<(), Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let config_dir = resolve_config_dir()?;
    let state_path = cli_state_path_in(&config_dir);
    let state = load_cli_state(&state_path)?;
    let target_id = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.selected_target)
        .to_owned();
    let actions = resolve_act_actions(&args)?;
    let action_count = actions.len();

    let exec_summary = if is_phone_target_id(&target_id) {
        execute_phone_act(&target_id, &actions, &state, &args, ipc_endpoint).await?
    } else if !is_local_target_id(&target_id) {
        execute_remote_act(&target_id, &actions, args.zoom_relative).await?
    } else {
        if state.takeover_active && !args.override_takeover {
            return Err(takeover_error(
                state
                    .takeover_reason
                    .clone()
                    .unwrap_or_else(|| "Human Takeover is active for local desktop".to_owned()),
            ));
        }
        // Validate deterministic local action parameters and zoom context BEFORE cold-starting
        // the resident daemon so usage/capability errors never leave a stray resident behind.
        if args.zoom_relative {
            let _ = validate_local_zoom_context(&target_id, &state)?;
        }
        let unit_mapper = CoordMapper::for_bounds(Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        })
        .map_err(|err| usage_error(err.to_string()))?;
        let _ = translate_actions_to_core(&actions, &unit_mapper)?;
        ensure_local_resident().await?;
        execute_local_act(&target_id, &actions, &state, &args, ipc_endpoint).await?
    };

    let mut payload = json!({
        "ok": true,
        "target": target_id,
        "actions_requested": action_count,
        "coord_space": "normalized_1000",
        "zoom_relative": args.zoom_relative,
        "execution": exec_summary,
    });
    if let Some(executed) = exec_summary.get("executed").and_then(Value::as_u64) {
        payload["executed"] = json!(executed);
    }
    if let Some(planned) = exec_summary.get("planned").and_then(Value::as_u64) {
        payload["planned"] = json!(planned);
    }
    if let Some(dry_run) = exec_summary.get("dry_run").and_then(Value::as_bool) {
        payload["dry_run"] = json!(dry_run);
    }

    if args.observe_after {
        if args.settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(args.settle_ms)).await;
        }
        let obs = execute_observe(
            ObserveArgs {
                target: Some(target_id.clone()),
                zoom: None,
                overlay: OverlayKind::None,
                max_width: 1280,
                out: args.out.clone(),
                a11y: false,
            },
            ipc_endpoint,
            "act",
        )
        .await?;
        payload["screenshot_path"] = obs["screenshot_path"].clone();
        payload["image_width"] = obs["image_width"].clone();
        payload["image_height"] = obs["image_height"].clone();
        payload["screen_width"] = obs["screen_width"].clone();
        payload["screen_height"] = obs["screen_height"].clone();
        payload["cursor"] = obs["cursor"].clone();
        payload["active_window"] = obs["active_window"].clone();
    }

    if json_output {
        print_json(&payload)?;
    } else {
        let executed = exec_summary.get("executed").and_then(Value::as_u64);
        let planned = exec_summary.get("planned").and_then(Value::as_u64).unwrap_or(0);
        let accepted = exec_summary.get("accepted").and_then(Value::as_bool) == Some(true);
        if planned > 0 && executed == Some(0) {
            print!("Planned {planned} action(s) on {target_id} (dry-run, 0 executed)");
        } else if planned > 0 {
            print!(
                "Executed {}, planned {planned} action(s) on {target_id}",
                executed.unwrap_or(0)
            );
        } else if accepted && executed == Some(0) {
            print!("Accepted {action_count} action(s) on {target_id} (execution not confirmed)");
        } else {
            let count = executed.unwrap_or(action_count as u64);
            print!("Executed {count} action(s) on {target_id}");
        }
        if let Some(path) = payload["screenshot_path"].as_str() {
            println!("  screenshot={path}");
        } else {
            println!();
        }
    }
    Ok(())
}

fn map_norm1000_point(x: f64, y: f64, zoom: Option<ZoomRect>) -> Result<(f64, f64), Error> {
    if !x.is_finite() || !y.is_finite() || !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y)
    {
        return Err(usage_error(format!(
            "normalized_1000 coordinates ({x}, {y}) must be finite and within [0, 1000]"
        )));
    }
    if let Some(z) = zoom {
        Ok((
            (z.x + (x / 1000.0) * z.width).clamp(0.0, 1000.0),
            (z.y + (y / 1000.0) * z.height).clamp(0.0, 1000.0),
        ))
    } else {
        Ok((x, y))
    }
}

fn translate_actions_to_device_steps(
    actions: &[CliAction],
    zoom: Option<ZoomRect>,
) -> Result<Vec<cua_devices::ActionStep>, Error> {
    let mut steps = Vec::with_capacity(actions.len());
    for action in actions {
        match action {
            CliAction::Click {
                x,
                y,
                button,
                count,
            } => {
                let (mx, my) = map_norm1000_point(*x, *y, zoom)?;
                steps.push(cua_devices::ActionStep::Click {
                    x: mx,
                    y: my,
                    button: parse_mouse_button_opt(button.as_deref())?,
                    count: count.unwrap_or(1).max(1),
                    modifiers: Vec::new(),
                });
            }
            CliAction::Move { x, y } => {
                let (mx, my) = map_norm1000_point(*x, *y, zoom)?;
                steps.push(cua_devices::ActionStep::Move { x: mx, y: my });
            }
            CliAction::MouseDown { x, y, button } => {
                let (mx, my) = match (x, y) {
                    (Some(x), Some(y)) => {
                        let (rx, ry) = map_norm1000_point(*x, *y, zoom)?;
                        (Some(rx), Some(ry))
                    }
                    (None, None) => (None, None),
                    _ => return Err(usage_error("mouse_down requires both x and y or neither")),
                };
                steps.push(cua_devices::ActionStep::MouseDown {
                    x: mx,
                    y: my,
                    button: parse_mouse_button_opt(button.as_deref())?,
                });
            }
            CliAction::MouseUp { x, y, button } => {
                let (mx, my) = match (x, y) {
                    (Some(x), Some(y)) => {
                        let (rx, ry) = map_norm1000_point(*x, *y, zoom)?;
                        (Some(rx), Some(ry))
                    }
                    (None, None) => (None, None),
                    _ => return Err(usage_error("mouse_up requires both x and y or neither")),
                };
                steps.push(cua_devices::ActionStep::MouseUp {
                    x: mx,
                    y: my,
                    button: parse_mouse_button_opt(button.as_deref())?,
                });
            }
            CliAction::Drag {
                start_x,
                start_y,
                end_x,
                end_y,
                button,
            } => {
                let (sx, sy) = map_norm1000_point(*start_x, *start_y, zoom)?;
                let (ex, ey) = map_norm1000_point(*end_x, *end_y, zoom)?;
                steps.push(cua_devices::ActionStep::Drag {
                    start_x: sx,
                    start_y: sy,
                    end_x: ex,
                    end_y: ey,
                    button: parse_mouse_button_opt(button.as_deref())?,
                    duration_ms: None,
                });
            }
            CliAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (mx, my) = map_norm1000_point(*x, *y, zoom)?;
                steps.push(cua_devices::ActionStep::Scroll {
                    x: mx,
                    y: my,
                    delta_x: delta_x.unwrap_or(0.0),
                    delta_y: delta_y.unwrap_or(0.0),
                });
            }
            CliAction::Type { text, submit, .. } => {
                steps.push(cua_devices::ActionStep::Type {
                    text: text.clone(),
                    submit: *submit,
                });
            }
            CliAction::Key { key, keys } => {
                let tokens = parse_key_chord_tokens(key.as_deref(), keys.as_deref())?;
                steps.push(cua_devices::ActionStep::Key { keys: tokens });
            }
            CliAction::HoldKey { key, duration_ms } => {
                steps.push(cua_devices::ActionStep::HoldKey {
                    key: key.clone(),
                    duration_ms: *duration_ms,
                });
            }
            CliAction::Wait { duration_ms } => {
                steps.push(cua_devices::ActionStep::Wait {
                    duration_ms: *duration_ms,
                });
            }
            CliAction::ReleaseAll => {
                steps.push(cua_devices::ActionStep::ReleaseAll);
            }
            CliAction::ClipboardGet | CliAction::ClipboardSet { .. } => {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Usage,
                    "unsupported_action",
                    "clipboard actions are not supported by phone device IPC act steps",
                    true,
                )));
            }
        }
    }
    Ok(steps)
}

async fn execute_phone_act(
    target_id: &str,
    actions: &[CliAction],
    state: &CliTargetState,
    args: &ActArgs,
    ipc_endpoint: &Path,
) -> Result<Value, Error> {
    let active_zoom = if args.zoom_relative {
        let Some(last) = state.last_zoom.as_ref() else {
            return Err(usage_error(
                "--zoom-relative requires a prior `observe --zoom` on this phone target",
            ));
        };
        let canonical_target = cua_devices::canonicalize_target_key(target_id);
        let canonical_last = cua_devices::canonicalize_target_key(&last.target_id);
        if canonical_last != canonical_target {
            return Err(usage_error(format!(
                "--zoom-relative zoom context belongs to '{}', not '{target_id}'",
                last.target_id
            )));
        }
        Some(last.zoom)
    } else {
        None
    };
    let steps = translate_actions_to_device_steps(actions, active_zoom)?;

    // Use an untrusted (non-host-token) DeviceIpcClient so server-side Human ManualLock
    // and EmergencyStop invariants are enforced strictly by DeviceRuntime.
    let Some(client) = connect_active_device_ipc(ipc_endpoint).await else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!(
                "Resident DeviceRuntime is not running for phone target '{target_id}'; start it with `kikidive daemon start --json`"
            ),
            true,
        )));
    };
    let snap = client
        .snapshot(cua_devices::CatalogScope::default())
        .await
        .map_err(|err| map_device_ipc_error(target_id, err))?;
    let Some(rec) = find_device_runtime_phone(&snap.records, target_id) else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_offline",
            format!(
                "Android phone target '{target_id}' is not online in DeviceRuntime (selected target remains frozen)"
            ),
            true,
        )));
    };
    if !device_record_is_online(rec) {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_offline",
            format!(
                "Android phone target '{}' is offline (selected target remains frozen)",
                rec.key
            ),
            true,
        )));
    }
    if rec.control.holder == cua_devices::ControlHolder::Human && !args.override_takeover {
        return Err(takeover_error(format!(
            "Human Takeover is active on Android phone target '{}'",
            rec.key
        )));
    }

    let canonical = rec.key.clone();
    let binding = if let Some(geom) = rec.geometry.as_ref() {
        cua_devices::Binding {
            runtime_instance: snap.runtime_instance,
            key: canonical.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: geom.rev,
        }
    } else {
        let frame = client
            .observe(
                &canonical,
                cua_devices::ObserveOptions {
                    passive: true,
                    encoding: cua_devices::FrameEncoding::Png,
                    ..cua_devices::ObserveOptions::default()
                },
            )
            .await
            .map_err(|err| map_device_ipc_error(&canonical, err))?;
        frame.frame_ref.binding
    };

    let owner_id = format!("kikidive-cli-{}", std::process::id());
    let lease = client
        .claim(
            vec![canonical.clone()],
            owner_id.clone(),
            args.override_takeover,
        )
        .await
        .map_err(|err| map_device_ipc_error(&canonical, err))?;

    let call_id = format!("cli-act-{}", Uuid::new_v4());
    let envelope = cua_devices::ActionEnvelope {
        binding,
        lease_epoch: lease.epoch,
        lease_id: Some(lease.lease_id),
        owner_id,
        frame_ref: None,
        call_id: call_id.clone(),
        coordinate_mode: cua_devices::CoordinateMode::Normalized1000,
        steps,
        observe_after: false,
        override_soft_takeover: args.override_takeover,
    };
    let act_res = client.act(envelope).await;
    let _ = client.release_lease(lease.lease_id).await;
    let receipt = act_res.map_err(|err| map_device_ipc_error(&canonical, err))?;

    let static_act_code = |raw: &str| -> (&'static str, ExitStatusCode) {
        match raw {
            "human_takeover_active" => ("human_takeover_active", ExitStatusCode::Blocked),
            "emergency_stop_latched" => ("emergency_stop_latched", ExitStatusCode::Blocked),
            "target_offline" | "target_unavailable" => {
                ("target_offline", ExitStatusCode::Unavailable)
            }
            "target_not_found" => ("target_not_found", ExitStatusCode::Unavailable),
            "stale_observation" => ("stale_observation", ExitStatusCode::Runtime),
            "unsupported" | "unsupported_capability" | "unsupported_action" => {
                ("unsupported_action", ExitStatusCode::Usage)
            }
            "delivery_unknown" | "cancelled_in_flight" => {
                ("delivery_unknown", ExitStatusCode::Runtime)
            }
            _ => ("phone_act_failed", ExitStatusCode::Runtime),
        }
    };

    match receipt.delivery_status {
        cua_devices::DeliveryStatus::NotDispatched => {
            let raw_code = receipt
                .error_code
                .as_deref()
                .unwrap_or("action_not_dispatched");
            let (code, exit) = static_act_code(raw_code);
            let msg = receipt
                .error_message
                .unwrap_or_else(|| receipt.outcome.clone());
            let detail = if raw_code == code {
                msg
            } else {
                format!("{raw_code}: {msg}")
            };
            Err(Box::new(CodedError::with_detail(exit, code, detail, true)))
        }
        cua_devices::DeliveryStatus::Unknown => {
            let raw_code = receipt.error_code.as_deref().unwrap_or("delivery_unknown");
            let (code, exit) = static_act_code(raw_code);
            let msg = receipt
                .error_message
                .unwrap_or_else(|| format!("delivery status unknown for call_id={call_id}"));
            let detail = if raw_code == code {
                msg
            } else {
                format!("{raw_code}: {msg}")
            };
            Err(Box::new(CodedError::with_detail(exit, code, detail, true)))
        }
        cua_devices::DeliveryStatus::Accepted
        | cua_devices::DeliveryStatus::ExecutedWithEvidence => {
            if let Some(raw_code) = receipt.error_code.as_deref() {
                let (code, exit) = static_act_code(raw_code);
                let msg = receipt
                    .error_message
                    .unwrap_or_else(|| receipt.outcome.clone());
                let detail = if raw_code == code {
                    msg
                } else {
                    format!("{raw_code}: {msg}")
                };
                return Err(Box::new(CodedError::with_detail(exit, code, detail, true)));
            }
            Ok(json!({
                "ok": true,
                "target": canonical,
                "call_id": receipt.call_id,
                "executed": receipt.completed_steps,
                "accepted": receipt.delivery_status == cua_devices::DeliveryStatus::Accepted,
                "delivery_status": receipt.delivery_status,
                "outcome": receipt.outcome,
                "source": "device_runtime",
            }))
        }
    }
}

async fn execute_remote_act(
    target_id: &str,
    actions: &[CliAction],
    zoom_relative: bool,
) -> Result<Value, Error> {
    let cancel = CancellationToken::new();
    let remote = find_remote_target(target_id, cancel.clone()).await?;
    if remote.record.is_human_takeover() {
        return Err(takeover_error(format!(
            "Human Takeover is active on remote target '{}'",
            remote.record.id
        )));
    }
    let wire_actions: Vec<Value> = actions.iter().map(CliAction::to_remote_json).collect();
    let mut req = UuActRequest::new(&remote.record.id, wire_actions);
    if zoom_relative {
        req.zoom_relative = Some(true);
    }
    remote
        .client
        .act(&req, cancel)
        .await
        .map_err(map_target_error)
}

fn validate_local_zoom_context<'a>(
    target_id: &str,
    state: &'a CliTargetState,
) -> Result<&'a LastZoomContext, Error> {
    let zoom_ctx = state.last_zoom.as_ref().ok_or_else(|| {
        Box::new(CodedError::with_detail(
            ExitStatusCode::Usage,
            "stale_zoom_context",
            "No zoomed observe context saved; run `observe --zoom x,y,w,h` before `act --zoom-relative`.",
            true,
        )) as Error
    })?;
    if zoom_ctx.target_id != target_id {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Usage,
            "stale_zoom_context",
            format!(
                "Saved zoom context belongs to '{}', not '{target_id}'. Re-run `observe --zoom` for '{target_id}'.",
                zoom_ctx.target_id
            ),
            true,
        )));
    }
    Ok(zoom_ctx)
}

fn build_local_act_mapper(
    target_id: &str,
    obs_bounds: Rect,
    state: &CliTargetState,
    zoom_relative: bool,
) -> Result<CoordMapper, Error> {
    if zoom_relative {
        let zoom_ctx = validate_local_zoom_context(target_id, state)?;
        return CoordMapper::new(
            obs_bounds,
            zoom_ctx.roi,
            (zoom_ctx.image_width, zoom_ctx.image_height),
            None,
        )
        .map_err(|err| usage_error(format!("zoom context no longer fits display bounds: {err}")));
    }

    if let Some(hwnd_str) = parse_window_target_hwnd(target_id) {
        #[cfg(target_os = "windows")]
        {
            let raw = parse_hwnd_value(&hwnd_str)
                .ok_or_else(|| usage_error(format!("invalid window handle '{hwnd_str}'")))?;
            let Some((_, Some(win_bounds), _, elevated, _)) = win32_window_meta::inspect_hwnd(raw)
            else {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "target_not_found",
                    format!("Pinned window '{target_id}' is unavailable or minimized"),
                    true,
                )));
            };
            if elevated {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Blocked,
                    "uipi_elevated_window",
                    format!("Windows UIPI blocks standard-integrity input into elevated window {hwnd_str}"),
                    true,
                )));
            }
            let x0 = win_bounds.x.max(obs_bounds.x);
            let y0 = win_bounds.y.max(obs_bounds.y);
            let obs_right = i64::from(obs_bounds.x) + i64::from(obs_bounds.width);
            let obs_bottom = i64::from(obs_bounds.y) + i64::from(obs_bounds.height);
            let win_right = (i64::from(win_bounds.x) + i64::from(win_bounds.width)).min(obs_right);
            let win_bottom =
                (i64::from(win_bounds.y) + i64::from(win_bounds.height)).min(obs_bottom);
            let w = (win_right - i64::from(x0)).max(1) as u32;
            let h = (win_bottom - i64::from(y0)).max(1) as u32;
            let clamped = Rect {
                x: x0,
                y: y0,
                width: w,
                height: h,
            };
            return CoordMapper::new(obs_bounds, clamped, (clamped.width, clamped.height), None)
                .map_err(|err| usage_error(err.to_string()));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = hwnd_str;
        }
    }

    CoordMapper::for_bounds(obs_bounds).map_err(|err| usage_error(err.to_string()))
}

pub fn verify_batch_receipt(receipt: &BatchReceipt) -> Result<Value, Error> {
    let mut executed = 0usize;
    let mut planned = 0usize;
    for item in &receipt.items {
        match item.outcome {
            StepOutcome::Executed | StepOutcome::AppliedUnverified => {
                executed += 1;
            }
            StepOutcome::Planned => {
                planned += 1;
            }
            StepOutcome::Failed
            | StepOutcome::Interrupted
            | StepOutcome::Skipped
            | StepOutcome::InFlightUnknown => {
                let reason = match (&item.code, &item.detail) {
                    (Some(code), Some(detail)) => format!("{code}: {detail}"),
                    (Some(code), None) => code.clone(),
                    (None, Some(detail)) => detail.clone(),
                    (None, None) => format!("step {} ended with {:?}", item.index, item.outcome),
                };
                return Err(classify_desktop_failure(&reason));
            }
        }
    }
    Ok(json!({
        "source_observation_id": receipt.source_observation_id,
        "executed": executed,
        "planned": planned,
        "dry_run": planned > 0 && executed == 0,
        "items": receipt.items,
    }))
}

async fn execute_local_act(
    target_id: &str,
    actions: &[CliAction],
    state: &CliTargetState,
    args: &ActArgs,
    ipc_endpoint: &Path,
) -> Result<Value, Error> {
    let e1 = E1Client::new(ipc_endpoint.to_path_buf());
    let snapshot = e1.status_full().await.map_err(|err| match err {
        E1ClientError::Transport(io_err) => Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!("Resident E1 service is unreachable on {}: {io_err}", ipc_endpoint.display()),
            true,
        )) as Error,
        other => classify_desktop_failure(&other.to_string()),
    })?;
    if is_session_blocked(snapshot.session.state) {
        return Err(takeover_error(format!(
            "Resident service session is {:?}; refusing input (human takeover or emergency stop active)",
            snapshot.session.state
        )));
    }
    if snapshot.coexistence.operation_mode == OperationMode::BackgroundStrict {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Blocked,
            "background_strict_denied",
            "Resident service is in background_strict coexistence mode",
            true,
        )));
    }
    let monitor_id = if parse_window_target_hwnd(target_id).is_some() {
        None
    } else {
        let (topology, _) = query_local_topology(ipc_endpoint).await?;
        let monitors = sorted_monitors(topology.monitors);
        let (_, monitor) = resolve_local_monitor(target_id, &monitors).ok_or_else(|| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_not_found",
                format!("Unknown local display target '{target_id}'"),
                true,
            )) as Error
        })?;
        Some(monitor.id.clone())
    };
    let obs = e1
        .observe(CaptureRequest {
            monitor_id,
            max_size: None,
        })
        .await
        .map_err(|err| classify_desktop_failure(&err.to_string()))?;
    let mapper = build_local_act_mapper(target_id, obs.bounds, state, args.zoom_relative)?;
    let steps = translate_actions_to_core(actions, &mapper)?;
    let step_count = steps.len();
    let holder = ClientIdentity::new(
        format!("kikidive-cli:pid-{}", std::process::id()),
        GrantOwner::Cli,
        Some(std::process::id()),
    );
    let lease = e1
        .acquire_lease(holder, InputDomain::local_desktop(), Some(30_000))
        .await
        .map_err(|err| match err {
            E1ClientError::Busy(owner) => Box::new(CodedError::with_detail(
                ExitStatusCode::Blocked,
                "busy",
                format!("Desktop control is busy (owned by {owner:?})"),
                true,
            )) as Error,
            other => classify_desktop_failure(&other.to_string()),
        })?;

    let status = e1
        .status()
        .await
        .map_err(|err| classify_desktop_failure(&err.to_string()))?;
    let envelope = Envelope {
        session_id: status.session_id,
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("cli-act-{}", Uuid::new_v4().simple()),
        seq: status.next_seq,
        observation_id: Some(obs.observation_id),
    };
    let core_action = if steps.len() == 1 && !snapshot.capabilities.desktop_batch {
        steps
            .into_iter()
            .next()
            .ok_or_else(|| usage_error("empty action list"))?
    } else {
        CoreAction::Batch { steps }
    };
    let result = e1.submit(lease.clone(), envelope, core_action).await;
    let _ = e1.release_lease(&lease).await;
    match result {
        Ok(E1SubmitOutcome::BatchSubmitted(receipt)) => verify_batch_receipt(&receipt),
        Ok(E1SubmitOutcome::Submitted(receipt)) => Ok(json!({
            "executed": 1,
            "planned": 0,
            "dry_run": false,
            "observation_id": receipt.observation_id,
            "execution_ms": receipt.execution_ms,
        })),
        Ok(E1SubmitOutcome::Planned {
            observation_id,
            planned_steps,
        }) => Ok(json!({
            "executed": 0,
            "planned": planned_steps.unwrap_or(step_count),
            "dry_run": true,
            "observation_id": observation_id,
        })),
        Ok(E1SubmitOutcome::Accepted) => Ok(json!({
            "executed": 0,
            "planned": 0,
            "accepted": true,
        })),
        Err(err) => Err(classify_desktop_failure(&err.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Command 4: `windows`
// ---------------------------------------------------------------------------

async fn resolve_target_window_candidate(
    desktop: &Arc<dyn DesktopBackend>,
    hwnd: Option<&str>,
    query: Option<&str>,
) -> Result<DetailedWindowEntry, Error> {
    let candidates = desktop
        .list_windows()
        .await?
        .ok_or_else(|| {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "windows_unsupported",
                "This desktop backend does not support window enumeration.",
                true,
            )) as Error
        })?;
    if let Some(raw_hwnd) = hwnd.map(str::trim).filter(|s| !s.is_empty()) {
        let wanted_num = parse_hwnd_value(raw_hwnd);
        if let Some(found) = candidates.into_iter().find(|c| {
            c.id.eq_ignore_ascii_case(raw_hwnd)
                || wanted_num.is_some() && parse_hwnd_value(&c.id) == wanted_num
        }) {
            return Ok(enrich_window(found));
        }
        // Allow restoring/focusing a minimized or unlisted valid HWND on Windows.
        if let Some(raw) = wanted_num {
            return Ok(enrich_window(FocusCandidate {
                id: format_hwnd_hex(raw),
                title: String::new(),
                app: None,
                class: None,
            }));
        }
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "window_not_found",
            format!("No visible window matches HWND '{raw_hwnd}'"),
            true,
        )));
    }
    let query = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| usage_error("pass --hwnd <id> or --query <substr>"))?;
    match deskdive::desktop::focus::pick_focus_window(&candidates, query) {
        FocusMatch::Unique(found) => Ok(enrich_window(found.clone())),
        FocusMatch::Ambiguous(matches) => {
            let ids: Vec<String> = matches
                .iter()
                .map(|m| format!("{} ({})", m.id, m.title))
                .collect();
            Err(Box::new(CodedError::with_detail(
                ExitStatusCode::Usage,
                "ambiguous_window_query",
                format!("Query '{query}' matched multiple windows; pass --hwnd explicitly: {}", ids.join(", ")),
                true,
            )))
        }
        FocusMatch::None => Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "window_not_found",
            format!("No visible window matches query '{query}'"),
            true,
        ))),
    }
}

pub async fn run_windows(action: WindowsAction, json_output: bool) -> Result<(), Error> {
    let desktop = platform_desktop()?;
    match action {
        WindowsAction::List { query } => {
            let candidates = desktop
                .list_windows()
                .await?
                .ok_or_else(|| {
                    Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "windows_unsupported",
                        "This desktop backend does not support window enumeration.",
                        true,
                    )) as Error
                })?;
            let detailed: Vec<DetailedWindowEntry> =
                candidates.into_iter().map(enrich_window).collect();
            let filtered = filter_window_entries(detailed, query.as_deref());
            let payload = json!({
                "ok": true,
                "count": filtered.len(),
                "windows": filtered,
            });
            if json_output {
                print_json(&payload)?;
            } else if filtered.is_empty() {
                println!("No visible windows matched.");
            } else {
                for w in &filtered {
                    let proc_name = w.process_name.as_deref().unwrap_or("-");
                    let dpi = w.dpi.map_or_else(|| "-".to_owned(), |d| d.to_string());
                    let elev = if w.elevated { " [ELEVATED]" } else { "" };
                    println!("{:<12}  {:<22}  dpi={:<3}  {}{}", w.hwnd, proc_name, dpi, w.title, elev);
                }
            }
            Ok(())
        }
        WindowsAction::Focus {
            hwnd,
            query,
            pin_target,
        } => {
            let target =
                resolve_target_window_candidate(&desktop, hwnd.as_deref(), query.as_deref()).await?;
            let focused = desktop.focus_window_by_id(&target.hwnd).await?;
            let refreshed = enrich_window(FocusCandidate {
                id: target.hwnd.clone(),
                title: target.title.clone(),
                app: target.process_name.clone(),
                class: target.class_name.clone(),
            });
            #[cfg(target_os = "windows")]
            let foreground_hwnd = win32_window_meta::foreground_hwnd();
            #[cfg(not(target_os = "windows"))]
            let foreground_hwnd: Option<String> = None;

            if !focused {
                let detail = format!(
                    "OS did not confirm foreground focus for window {} ({}); active foreground is {}",
                    refreshed.hwnd,
                    refreshed.title,
                    foreground_hwnd.as_deref().unwrap_or("unknown")
                );
                let payload = json!({
                    "ok": false,
                    "error": "focus_denied",
                    "detail": detail,
                    "action": "focus",
                    "focused": false,
                    "foreground_hwnd": foreground_hwnd,
                    "window": refreshed,
                    "pinned_target": Value::Null,
                });
                if json_output {
                    print_json(&payload)?;
                } else {
                    eprintln!(
                        "focus hwnd={} focused=false foreground={} title={}",
                        refreshed.hwnd,
                        foreground_hwnd.as_deref().unwrap_or("-"),
                        refreshed.title
                    );
                }
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Blocked,
                    "focus_denied",
                    detail,
                    false,
                )));
            }

            let pinned_target = if pin_target {
                let config_dir = resolve_config_dir()?;
                let state_path = cli_state_path_in(&config_dir);
                let mut state = load_cli_state(&state_path)?;
                let target_id = format!("local:window:{}", refreshed.hwnd);
                state.selected_target = target_id.clone();
                state.last_zoom = None;
                save_cli_state(&state_path, &state)?;
                Some(target_id)
            } else {
                None
            };
            let payload = json!({
                "ok": true,
                "action": "focus",
                "focused": true,
                "foreground_hwnd": foreground_hwnd,
                "window": refreshed,
                "pinned_target": pinned_target,
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "focus hwnd={} focused=true title={}",
                    refreshed.hwnd, refreshed.title
                );
            }
            Ok(())
        }
        WindowsAction::Restore {
            hwnd,
            query,
            pin_target,
        } => {
            let target =
                resolve_target_window_candidate(&desktop, hwnd.as_deref(), query.as_deref()).await?;
            #[cfg(target_os = "windows")]
            let (request_accepted, restored) = {
                let raw = parse_hwnd_value(&target.hwnd).ok_or_else(|| {
                    usage_error(format!("invalid window handle '{}'", target.hwnd))
                })?;
                let probe = win32_window_meta::restore_hwnd(raw)?;
                (probe.request_accepted, probe.confirmed)
            };
            #[cfg(not(target_os = "windows"))]
            let (request_accepted, restored) = {
                let ok = desktop.focus_window_by_id(&target.hwnd).await?;
                (ok, ok)
            };
            let refreshed = enrich_window(FocusCandidate {
                id: target.hwnd.clone(),
                title: target.title.clone(),
                app: target.process_name.clone(),
                class: target.class_name.clone(),
            });
            let confirmed_restored = restored && !refreshed.minimized;
            if !confirmed_restored {
                let code = if !request_accepted {
                    "restore_failed"
                } else {
                    "restore_not_confirmed"
                };
                let detail = if !request_accepted {
                    format!(
                        "OS rejected restore request for window {} ({})",
                        refreshed.hwnd, refreshed.title
                    )
                } else {
                    format!(
                        "Window {} ({}) is still minimized after restore request; target was not pinned",
                        refreshed.hwnd, refreshed.title
                    )
                };
                let payload = json!({
                    "ok": false,
                    "error": code,
                    "detail": detail,
                    "action": "restore",
                    "restored": false,
                    "request_accepted": request_accepted,
                    "window": refreshed,
                    "pinned_target": Value::Null,
                });
                if json_output {
                    print_json(&payload)?;
                } else {
                    eprintln!(
                        "restore hwnd={} restored=false minimized={} title={}",
                        refreshed.hwnd, refreshed.minimized, refreshed.title
                    );
                }
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Blocked,
                    code,
                    detail,
                    false,
                )));
            }

            let pinned_target = if pin_target {
                let config_dir = resolve_config_dir()?;
                let state_path = cli_state_path_in(&config_dir);
                let mut state = load_cli_state(&state_path)?;
                let target_id = format!("local:window:{}", refreshed.hwnd);
                state.selected_target = target_id.clone();
                state.last_zoom = None;
                save_cli_state(&state_path, &state)?;
                Some(target_id)
            } else {
                None
            };
            let payload = json!({
                "ok": true,
                "action": "restore",
                "restored": true,
                "request_accepted": request_accepted,
                "window": refreshed,
                "pinned_target": pinned_target,
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "restored hwnd={} title={}",
                    refreshed.hwnd, refreshed.title
                );
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_spec_validates_bounds_and_maps_to_physical_roi() {
        let zoom = parse_zoom_spec("250,100,500,400").expect("valid zoom");
        assert_eq!(zoom.x, 250.0);
        assert_eq!(zoom.y, 100.0);
        assert_eq!(zoom.width, 500.0);
        assert_eq!(zoom.height, 400.0);

        let bounds = Rect {
            x: -3840,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let roi = zoom_rect_to_physical_roi(bounds, zoom).expect("roi");
        assert_eq!(roi.x, -3840 + 960);
        assert_eq!(roi.y, 216);
        assert_eq!(roi.width, 1920);
        assert_eq!(roi.height, 864);
        assert!(bounds.contains_rect(roi));

        assert!(parse_zoom_spec("200,200,900,100").is_err());
        assert!(parse_zoom_spec("0,0,0,100").is_err());
        assert!(parse_zoom_spec("100,200,300").is_err());
    }

    #[test]
    fn norm_point_and_scroll_parsers_handle_edges_and_negatives() {
        assert_eq!(parse_norm_point_pair("0,1000").expect("edge"), (0.0, 1000.0));
        assert!(parse_norm_point_pair("-1,500").is_err());
        assert!(parse_norm_point_pair("500,1001").is_err());

        assert_eq!(parse_scroll_delta("0,-5").expect("negative dy"), (0.0, -5.0));
        assert_eq!(parse_scroll_delta("2,3").expect("both"), (2.0, 3.0));
        assert!(parse_scroll_delta("0,0").is_err());
    }

    #[test]
    fn cli_state_roundtrips_target_takeover_and_last_zoom() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = cli_state_path_in(dir.path());
        assert_eq!(load_cli_state(&path).expect("default"), CliTargetState::default());

        let saved = CliTargetState {
            selected_target: "local:monitor-1".to_owned(),
            takeover_active: true,
            takeover_reason: Some("user_edit".to_owned()),
            last_zoom: Some(LastZoomContext {
                target_id: "local:monitor-1".to_owned(),
                source_bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                roi: Rect {
                    x: 960,
                    y: 540,
                    width: 1920,
                    height: 1080,
                },
                image_width: 1280,
                image_height: 720,
                zoom: ZoomRect {
                    x: 250.0,
                    y: 250.0,
                    width: 500.0,
                    height: 500.0,
                },
            }),
        };
        save_cli_state(&path, &saved).expect("save state");
        let loaded = load_cli_state(&path).expect("reload state");
        assert_eq!(loaded, saved);
    }

    #[test]
    fn parse_actions_supports_array_envelope_single_and_at_file_and_enforces_limit() {
        let arr = parse_actions_spec(
            r#"[{"kind":"click","x":420,"y":310},{"kind":"type","text":"hi","submit":true}]"#,
        )
        .expect("array");
        assert_eq!(arr.len(), 2);

        let wrapped = parse_actions_spec(r#"{"actions":[{"kind":"key","key":"Ctrl+A"}]}"#)
            .expect("wrapped");
        assert_eq!(wrapped.len(), 1);

        let single = parse_actions_spec(r#"{"kind":"wait","durationMs":100}"#).expect("single");
        assert_eq!(single.len(), 1);

        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("batch.json");
        std::fs::write(&file, r#"[{"kind":"move","x":100,"y":200}]"#).expect("write");
        let from_file = parse_actions_spec(&format!("@{}", file.display())).expect("at file");
        assert_eq!(from_file.len(), 1);

        let too_many: Vec<Value> = (0..17)
            .map(|_| json!({"kind": "wait", "durationMs": 10}))
            .collect();
        assert!(parse_actions_spec(&Value::Array(too_many).to_string()).is_err());
        assert!(parse_actions_spec("[]").is_err());
    }

    #[test]
    fn translate_actions_maps_zoom_relative_coordinates_through_coord_mapper() {
        let source = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let roi = Rect {
            x: 1920,
            y: 1080,
            width: 1920,
            height: 1080,
        };
        let mapper = CoordMapper::new(source, roi, (1280, 720), None).expect("mapper");
        let actions = vec![
            CliAction::Click {
                x: 500.0,
                y: 500.0,
                button: Some("left".into()),
                count: Some(2),
            },
            CliAction::Type {
                text: "hello".into(),
                submit: true,
                mode: None,
            },
            CliAction::HoldKey {
                key: "Shift".into(),
                duration_ms: 150,
            },
        ];
        let core = translate_actions_to_core(&actions, &mapper).expect("translate");
        // Click + Text + Enter + KeyDown + WaitMs + KeyUp = 6 CoreActions
        assert_eq!(core.len(), 6);
        match &core[0] {
            CoreAction::Click {
                target: Target::Point(pt),
                button: MouseButton::Left,
                count: 2,
            } => {
                // Center of bottom-right quadrant should land near (0.75, 0.75) of full 4K screen
                assert!((pt.x - 0.75).abs() < 0.002, "expected ~0.75, got {}", pt.x);
                assert!((pt.y - 0.75).abs() < 0.002, "expected ~0.75, got {}", pt.y);
            }
            other => panic!("expected Click, got {other:?}"),
        }
        assert!(matches!(&core[1], CoreAction::Text(t) if t == "hello"));
        assert!(matches!(&core[2], CoreAction::Key { chord } if chord == &["Enter"]));
        assert!(matches!(&core[3], CoreAction::KeyDown { key } if key == "Shift"));
        assert!(matches!(&core[4], CoreAction::WaitMs(150)));
        assert!(matches!(&core[5], CoreAction::KeyUp { key } if key == "Shift"));
    }

    #[test]
    fn grid_and_som_overlays_render_without_panicking() {
        let mut img = RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255]));
        draw_grid_overlay(&mut img);
        assert_ne!(img.get_pixel(320, 10).0, [20, 20, 20, 255]);

        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let mapper = CoordMapper::new(bounds, bounds, (640, 360), None).expect("mapper");
        let ax = AxSummary {
            status: cua_contract::AxStatus::Ok,
            nodes: vec![cua_contract::AxNodeSummary {
                node_ref: "n1".into(),
                role: "button".into(),
                label: Some("Save".into()),
                value: None,
                states: Vec::new(),
                bounds: Some(Rect {
                    x: 100,
                    y: 200,
                    width: 120,
                    height: 40,
                }),
                is_password: false,
            }],
            ..AxSummary::default()
        };
        let elements = draw_som_overlay(&mut img, &mapper, &ax);
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].id, 1);
        assert_eq!(elements[0].label.as_deref(), Some("Save"));
    }

    #[test]
    fn shorthand_and_actions_mutual_exclusion_is_enforced() {
        let args = ActArgs {
            target: None,
            actions: Some(r#"[{"kind":"wait","durationMs":10}]"#.into()),
            click: Some((100.0, 200.0)),
            button: CliMouseButton::Left,
            count: 1,
            type_text: None,
            submit: false,
            key: None,
            scroll: None,
            at: None,
            observe_after: false,
            settle_ms: 180,
            zoom_relative: false,
            out: None,
            override_takeover: false,
        };
        assert!(resolve_act_actions(&args).is_err());

        let combo = ActArgs {
            actions: None,
            click: Some((420.0, 310.0)),
            type_text: Some("hello".into()),
            submit: true,
            key: Some("Escape".into()),
            scroll: Some((0.0, 3.0)),
            ..args
        };
        let resolved = resolve_act_actions(&combo).expect("shorthand combo");
        assert_eq!(resolved.len(), 4);
    }

    #[test]
    fn build_local_act_mapper_rejects_mismatched_or_missing_zoom_context() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let empty = CliTargetState::default();
        assert!(build_local_act_mapper("local:primary", bounds, &empty, true).is_err());

        let wrong_target = CliTargetState {
            selected_target: "local:monitor-1".into(),
            last_zoom: Some(LastZoomContext {
                target_id: "local:monitor-1".into(),
                source_bounds: bounds,
                roi: Rect {
                    x: 100,
                    y: 100,
                    width: 400,
                    height: 300,
                },
                image_width: 400,
                image_height: 300,
                zoom: ZoomRect {
                    x: 50.0,
                    y: 50.0,
                    width: 200.0,
                    height: 200.0,
                },
            }),
            ..CliTargetState::default()
        };
        assert!(build_local_act_mapper("local:primary", bounds, &wrong_target, true).is_err());
        assert!(build_local_act_mapper("local:monitor-1", bounds, &wrong_target, true).is_ok());
    }

    #[test]
    fn verify_batch_receipt_separates_planned_from_executed() {
        let planned_receipt = BatchReceipt {
            source_observation_id: 7,
            items: vec![
                cua_contract::StepReceipt {
                    index: 0,
                    outcome: StepOutcome::Planned,
                    receipt: None,
                    code: None,
                    detail: None,
                },
                cua_contract::StepReceipt {
                    index: 1,
                    outcome: StepOutcome::Planned,
                    receipt: None,
                    code: None,
                    detail: None,
                },
            ],
            cleanup: cua_contract::BatchCleanup::default(),
            held: cua_contract::HeldInputs::default(),
        };
        let planned_json = verify_batch_receipt(&planned_receipt).expect("planned receipt");
        assert_eq!(planned_json["executed"], 0);
        assert_eq!(planned_json["planned"], 2);
        assert_eq!(planned_json["dry_run"], true);

        let executed_receipt = BatchReceipt {
            source_observation_id: 8,
            items: vec![cua_contract::StepReceipt {
                index: 0,
                outcome: StepOutcome::Executed,
                receipt: None,
                code: None,
                detail: None,
            }],
            cleanup: cua_contract::BatchCleanup::default(),
            held: cua_contract::HeldInputs::default(),
        };
        let executed_json = verify_batch_receipt(&executed_receipt).expect("executed receipt");
        assert_eq!(executed_json["executed"], 1);
        assert_eq!(executed_json["planned"], 0);
        assert_eq!(executed_json["dry_run"], false);
    }

    #[tokio::test]
    async fn execute_local_act_fails_closed_when_e1_unreachable() {
        let args = ActArgs {
            target: Some("local:primary".into()),
            actions: Some(r#"[{"kind":"wait","durationMs":1}]"#.into()),
            click: None,
            button: CliMouseButton::Left,
            count: 1,
            type_text: None,
            submit: false,
            key: None,
            scroll: None,
            at: None,
            observe_after: false,
            settle_ms: 0,
            zoom_relative: false,
            out: None,
            override_takeover: false,
        };
        let actions = resolve_act_actions(&args).expect("actions");
        let missing_pipe = PathBuf::from(format!(
            r"\\.\pipe\kikidive-missing-e1-{}",
            Uuid::new_v4().simple()
        ));
        let err = execute_local_act(
            "local:primary",
            &actions,
            &CliTargetState::default(),
            &args,
            &missing_pipe,
        )
        .await
        .expect_err("unreachable E1 must fail closed without parallel writer");
        let coded = err
            .downcast_ref::<CodedError>()
            .expect("coded service_unavailable error");
        assert_eq!(coded.code, "service_unavailable");
        assert_eq!(coded.exit, ExitStatusCode::Unavailable);
    }

    #[tokio::test]
    async fn native_phone_target_lifecycle_uses_device_runtime_and_freezes_when_offline() {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use cua_devices::{
            ActionStep, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
            CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
            DeviceAdapter, DeviceError, DeviceKind, FrameEncoding, FrameTransform,
            ObserveOptions, TargetGeometry, TargetOrigin, TargetPresence, TargetRecord,
            WriteFence, canonical_domains_for_target, now_unix_ms,
        };
        use futures::future::BoxFuture;

        struct MockPhoneAdapter {
            online: Arc<AtomicBool>,
            png_bytes: Vec<u8>,
            received_steps: Arc<std::sync::Mutex<Vec<ActionStep>>>,
        }

        impl DeviceAdapter for MockPhoneAdapter {
            fn adapter_id(&self) -> &'static str {
                "android-mock"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key == "phone:ux04-mock-999"
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                let is_online = self.online.load(Ordering::SeqCst);
                Box::pin(async move {
                    Ok(vec![TargetRecord {
                        key: "phone:ux04-mock-999".to_owned(),
                        aliases: vec!["ux04-mock-999".to_owned()],
                        kind: DeviceKind::AndroidPhone,
                        label: "Pixel_9 (ux04-mock-999)".to_owned(),
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: if is_online {
                            TargetPresence::Online
                        } else {
                            TargetPresence::Offline
                        },
                        connection: ConnectionState {
                            phase: if is_online {
                                ConnectionPhase::Ready
                            } else {
                                ConnectionPhase::Lost
                            },
                            generation: 1,
                            live_ref: Some("ux04-mock-999".to_owned()),
                            transport: Some("adb".to_owned()),
                            reason: (!is_online).then(|| "usb unplugged".to_owned()),
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".to_owned(), "act".to_owned()],
                            usable: if is_online {
                                vec!["observe".to_owned(), "act".to_owned()]
                            } else {
                                Vec::new()
                            },
                            blocked_by: BTreeMap::new(),
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: Some(TargetGeometry {
                            rev: 1,
                            source_px: (40, 20),
                            logical_px: (40, 20),
                            origin_px: (0, 0),
                            crop: None,
                            content_rect: Rect {
                                x: 0,
                                y: 0,
                                width: 40,
                                height: 20,
                            },
                            rotation: 0,
                            dpi: 96.0,
                            display_id: None,
                        }),
                        input_domains: canonical_domains_for_target("phone:ux04-mock-999"),
                        control: ControlState::default(),
                        revision: 1,
                    }])
                })
            }

            fn connect(
                &self,
                target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Ok(AdapterConnectOutput {
                        live_ref: Some(key),
                        transport: "adb".to_owned(),
                        geometry: None,
                        supported_caps: vec!["observe".to_owned(), "act".to_owned()],
                        usable_caps: vec!["observe".to_owned(), "act".to_owned()],
                        blocked_by: BTreeMap::new(),
                    })
                })
            }

            fn disconnect(
                &self,
                _target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                target_key: &str,
                options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                let is_online = self.online.load(Ordering::SeqCst);
                let bytes = self.png_bytes.clone();
                let max_size = options.max_size;
                let key = target_key.to_owned();
                Box::pin(async move {
                    if !is_online {
                        return Err(DeviceError::TargetUnavailable {
                            target: key,
                            reason: "usb unplugged".to_owned(),
                        });
                    }
                    let (out_w, out_h, out_bytes) = if let Some((max_w, max_h)) = max_size {
                        let decoded = image::load_from_memory(&bytes)
                            .expect("decode mock source PNG")
                            .to_rgba8();
                        match fit_rgba_inside(&decoded, Some((max_w, max_h)), ResizeFilter::FastBilinear)
                            .expect("fit mock PNG")
                        {
                            Some(resized) => {
                                let (rw, rh) = resized.dimensions();
                                let enc = encode_png_rgba(
                                    &resized,
                                    PngCompression::Fast,
                                    PngFilter::Sub,
                                )
                                .expect("encode resized mock PNG");
                                (rw, rh, enc)
                            }
                            None => (40, 20, bytes),
                        }
                    } else {
                        (40, 20, bytes)
                    };
                    Ok(AdapterObserveOutput {
                        observation_id: 1,
                        source_seq: 7,
                        captured_at_ms: now_unix_ms(),
                        encoding: FrameEncoding::Png,
                        width: out_w,
                        height: out_h,
                        geometry: TargetGeometry {
                            rev: 1,
                            source_px: (40, 20),
                            logical_px: (40, 20),
                            origin_px: (0, 0),
                            crop: None,
                            content_rect: Rect {
                                x: 0,
                                y: 0,
                                width: 40,
                                height: 20,
                            },
                            rotation: 0,
                            dpi: 96.0,
                            display_id: None,
                        },
                        bytes: out_bytes.into(),
                        pointer: None,
                        active_window_title: None,
                        crop_applied: None,
                    })
                })
            }

            fn execute_steps(
                &self,
                _target_key: &str,
                _geometry: &TargetGeometry,
                _observation_id: u64,
                _frame_transform: Option<&FrameTransform>,
                _write_fence: Option<&WriteFence>,
                _coordinate_mode: CoordinateMode,
                steps: &[ActionStep],
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                let recorded = Arc::clone(&self.received_steps);
                let batch = steps.to_vec();
                Box::pin(async move {
                    let count = batch.len();
                    recorded.lock().unwrap().extend(batch);
                    AdapterStepOutcome::Executed {
                        completed_steps: count,
                    }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let online_flag = Arc::new(AtomicBool::new(true));
        let received_steps = Arc::new(std::sync::Mutex::new(Vec::<ActionStep>::new()));
        let sample_img = image::RgbaImage::from_pixel(40, 20, image::Rgba([12, 34, 56, 255]));
        let png_bytes = encode_png_rgba(&sample_img, PngCompression::Fast, PngFilter::Sub)
            .expect("encode 40x20 PNG");

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("deskdive.toml");
        let state_path = tmp.path().join("cli-target.json");
        let mut cli_state = CliTargetState::default();
        let main_pipe = PathBuf::from(format!(
            r"\\.\pipe\kikidive-ux04-main-{}",
            Uuid::new_v4().simple()
        ));
        let desktop: Arc<dyn deskdive::desktop::DesktopBackend> = Arc::new(
            deskdive::desktop::FakeDesktop::with_monitors(vec![deskdive::desktop::MonitorInfo {
                id: "primary".into(),
                bounds: deskdive::desktop::Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        );
        let backends = crate::resident_daemon::Backends {
            overlay: Some(Arc::new(deskdive::overlay::NoopOverlay::new())),
            desktop: Some(desktop),
            ..Default::default()
        };
        let (server, _default_runtime) =
            crate::resident_daemon::launch_resident_daemon_with_device_runtime(
                deskdive::config::AppConfig::default(),
                deskdive::overlay::HudOptions::default(),
                Some(tmp.path().to_path_buf()),
                cfg_path.clone(),
                true,
                false,
                backends,
            )
            .await
            .expect("launch resident daemon");
        let runtime = cua_devices::DeviceRuntime::new_in_memory();
        runtime.register_adapter(Arc::new(MockPhoneAdapter {
            online: online_flag.clone(),
            png_bytes,
            received_steps: Arc::clone(&received_steps),
        }));
        runtime
            .refresh_adapter("android-mock", CancellationToken::new())
            .await
            .expect("initial mock phone discovery");
        let ipc_task = crate::resident_daemon::spawn_resident_ipc_servers(
            main_pipe.clone(),
            server.clone(),
            Arc::clone(&runtime),
            cfg_path,
        )
        .expect("spawn resident + device ipc servers");

        // 1. Live untrusted DeviceIpc client sees phone:ux04-mock-999 and is rejected on human takeover
        let client = connect_active_device_ipc(&main_pipe)
            .await
            .expect("connect to live DeviceIpcServer via DaemonServer status");
        let snap = client
            .snapshot(cua_devices::CatalogScope::default())
            .await
            .expect("device snapshot");
        let rec = find_device_runtime_phone(&snap.records, "phone:ux04-mock-999")
            .expect("find online phone");
        assert_eq!(rec.key, "phone:ux04-mock-999");
        assert_eq!(device_record_capabilities(rec), vec!["observe", "act"]);

        // Untrusted client cannot impersonate Human takeover
        assert!(
            client
                .takeover(
                    "phone:ux04-mock-999",
                    cua_devices::ActorOrigin::Human,
                    cua_devices::ControlKind::ManualLock,
                    "untrusted-caller",
                    None,
                )
                .await
                .is_err(),
            "untrusted client without host_token must still be rejected"
        );

        // 2. Trusted CLI IPC path (`connect_trusted_device_ipc`) turns Human Takeover ON via real IPC write boundary
        let trusted_client = connect_trusted_device_ipc(&main_pipe)
            .await
            .expect("connect trusted DeviceIpcClient using device-ipc.runtime.json host_token");
        assert!(trusted_client.has_host_token());
        trusted_client
            .takeover(
                "phone:ux04-mock-999",
                cua_devices::ActorOrigin::Human,
                cua_devices::ControlKind::ManualLock,
                "kikidive-cli",
                Some("ux04 test".into()),
            )
            .await
            .expect("trusted CLI takeover on via real DeviceIpcServer");
        let snap_locked = client
            .snapshot(cua_devices::CatalogScope::default())
            .await
            .expect("locked snapshot");
        let rec_locked = find_device_runtime_phone(&snap_locked.records, "phone:ux04-mock-999")
            .expect("read locked phone");
        assert_eq!(rec_locked.control.holder, cua_devices::ControlHolder::Human);

        // 3. While Human Takeover is active, `execute_phone_act` is blocked and delivers 0 steps!
        let click_action = vec![CliAction::Click {
            x: 250.0,
            y: 750.0,
            button: None,
            count: Some(1),
        }];
        let act_args = ActArgs {
            target: Some("phone:ux04-mock-999".into()),
            actions: None,
            click: None,
            button: CliMouseButton::Left,
            count: 1,
            type_text: None,
            submit: false,
            key: None,
            scroll: None,
            at: None,
            observe_after: false,
            settle_ms: 0,
            zoom_relative: false,
            out: None,
            override_takeover: false,
        };
        let blocked_act = execute_phone_act(
            "phone:ux04-mock-999",
            &click_action,
            &cli_state,
            &act_args,
            &main_pipe,
        )
        .await
        .expect_err("human takeover must block phone act");
        let blocked_coded = blocked_act
            .downcast_ref::<CodedError>()
            .expect("CodedError");
        assert_eq!(blocked_coded.code, "human_takeover_active");
        assert!(received_steps.lock().unwrap().is_empty());

        // 4. Trusted CLI IPC path releases Human Takeover OFF -> independent readback shows Free -> act delivers real step!
        trusted_client
            .release_takeover(
                "phone:ux04-mock-999",
                cua_devices::ActorOrigin::Human,
                Some("kikidive-cli".into()),
                Some("ux04 release".into()),
            )
            .await
            .expect("trusted CLI takeover off via real DeviceIpcServer");
        let snap_free = client
            .snapshot(cua_devices::CatalogScope::default())
            .await
            .expect("free snapshot");
        let rec_free = find_device_runtime_phone(&snap_free.records, "phone:ux04-mock-999")
            .expect("read free phone");
        assert_eq!(rec_free.control.holder, cua_devices::ControlHolder::Free);

        let act_res = execute_phone_act(
            "phone:ux04-mock-999",
            &click_action,
            &cli_state,
            &act_args,
            &main_pipe,
        )
        .await
        .expect("phone act succeeds once human takeover is released");
        assert_eq!(act_res["ok"], true);
        assert_eq!(act_res["executed"], 1);
        assert_eq!(act_res["source"], "device_runtime");
        {
            let got = received_steps.lock().unwrap();
            assert_eq!(got.len(), 1);
            assert!(
                matches!(
                    got[0],
                    ActionStep::Click { x, y, count: 1, .. }
                        if (x - 250.0).abs() < 1e-6 && (y - 750.0).abs() < 1e-6
                ),
                "unexpected phone step delivered: {:?}",
                got[0]
            );
        }

        // 5. Observe phone:ux04-mock-999 with `--zoom 0,0,500,500 --max-width 0` crops to 20x10 PNG and saves last_zoom
        let out_zoom_png = tmp.path().join("phone-zoom.png");
        let zoom_args = ObserveArgs {
            target: Some("phone:ux04-mock-999".into()),
            out: Some(out_zoom_png.clone()),
            max_width: 0,
            overlay: OverlayKind::None,
            zoom: Some(ZoomRect {
                x: 0.0,
                y: 0.0,
                width: 500.0,
                height: 500.0,
            }),
            a11y: false,
        };
        let zoom_val = observe_phone_target(
            "phone:ux04-mock-999",
            &zoom_args,
            &out_zoom_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect("observe phone with zoom via DeviceRuntime");
        assert_eq!(zoom_val["ok"], true);
        assert_eq!(zoom_val["target"], "phone:ux04-mock-999");
        assert_eq!(zoom_val["source"], "device_runtime");
        assert_eq!(zoom_val["image_width"], 20);
        assert_eq!(zoom_val["image_height"], 10);
        assert_eq!(zoom_val["screen_width"], 40);
        assert_eq!(zoom_val["screen_height"], 20);
        let decoded_zoom = image::open(&out_zoom_png).expect("decode zoomed PNG");
        assert_eq!(decoded_zoom.width(), 20);
        assert_eq!(decoded_zoom.height(), 10);
        assert!(cli_state.last_zoom.is_some());

        // Server-side scaled observe without overlay (`--max-width 20 --overlay none`) must still
        // report source screen dimensions from `frame_ref.transform.source_px` (40x20), while the
        // delivered image dimensions equal the scaled PNG (20x10), matching `--overlay grid`.
        let out_scaled_png = tmp.path().join("phone-scaled.png");
        let scaled_args = ObserveArgs {
            target: Some("phone:ux04-mock-999".into()),
            out: Some(out_scaled_png.clone()),
            max_width: 20,
            overlay: OverlayKind::None,
            zoom: None,
            a11y: false,
        };
        let scaled_val = observe_phone_target(
            "phone:ux04-mock-999",
            &scaled_args,
            &out_scaled_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect("observe server-scaled phone without overlay");
        assert_eq!(scaled_val["image_width"], 20);
        assert_eq!(scaled_val["image_height"], 10);
        assert_eq!(scaled_val["screen_width"], 40);
        assert_eq!(scaled_val["screen_height"], 20);
        let decoded_scaled = image::open(&out_scaled_png).expect("decode scaled PNG");
        assert_eq!(decoded_scaled.width(), 20);
        assert_eq!(decoded_scaled.height(), 10);

        let out_scaled_grid_png = tmp.path().join("phone-scaled-grid.png");
        let scaled_grid_args = ObserveArgs {
            overlay: OverlayKind::Grid,
            out: Some(out_scaled_grid_png.clone()),
            ..scaled_args.clone()
        };
        let scaled_grid_val = observe_phone_target(
            "phone:ux04-mock-999",
            &scaled_grid_args,
            &out_scaled_grid_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect("observe scaled phone with grid overlay");
        assert_eq!(scaled_grid_val["image_width"], 20);
        assert_eq!(scaled_grid_val["image_height"], 10);
        assert_eq!(scaled_grid_val["screen_width"], 40);
        assert_eq!(scaled_grid_val["screen_height"], 20);
        let decoded_scaled_grid = image::open(&out_scaled_grid_png).expect("decode scaled grid PNG");
        assert_eq!(decoded_scaled_grid.width(), 20);
        assert_eq!(decoded_scaled_grid.height(), 10);

        // Grid overlay modifies PNG pixels; unsupported SoM overlay fails cleanly instead of fake success
        let out_grid_png = tmp.path().join("phone-grid.png");
        let grid_args = ObserveArgs {
            target: Some("phone:ux04-mock-999".into()),
            out: Some(out_grid_png.clone()),
            max_width: 0,
            overlay: OverlayKind::Grid,
            zoom: None,
            a11y: false,
        };
        let grid_val = observe_phone_target(
            "phone:ux04-mock-999",
            &grid_args,
            &out_grid_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect("observe phone with grid overlay");
        assert_eq!(grid_val["image_width"], 40);
        assert_eq!(grid_val["image_height"], 20);
        let grid_img = image::open(&out_grid_png).expect("decode grid PNG").to_rgba8();
        assert!(
            grid_img.pixels().any(|p| p.0 != [12, 34, 56, 255]),
            "grid overlay must actually paint ruler pixels onto phone PNG"
        );

        let som_args = ObserveArgs {
            overlay: OverlayKind::Som,
            ..grid_args.clone()
        };
        let som_err = observe_phone_target(
            "phone:ux04-mock-999",
            &som_args,
            &out_grid_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect_err("phone --overlay som must not fake success without a11y geometry");
        assert_eq!(
            som_err.downcast_ref::<CodedError>().expect("CodedError").code,
            "unsupported_overlay"
        );

        // 6. UX-06: DeviceRuntime adapter_errors propagate over DeviceIpcClient::snapshot
        runtime.note_adapter_refresh_error("android-phone", "adb binary exited with status 1");
        let snap_err = client
            .snapshot(cua_devices::CatalogScope::default())
            .await
            .expect("snapshot with adapter error");
        assert_eq!(
            snap_err.adapter_errors.get("android-phone").map(String::as_str),
            Some("adb binary exited with status 1")
        );

        // 7. Phone goes offline -> observe returns target_offline (never snaps back to local desktop!)
        online_flag.store(false, Ordering::SeqCst);
        runtime
            .refresh_adapter("android-mock", CancellationToken::new())
            .await
            .expect("refresh offline phone");
        let offline_err = observe_phone_target(
            "phone:ux04-mock-999",
            &zoom_args,
            &out_zoom_png,
            &state_path,
            &mut cli_state,
            &main_pipe,
        )
        .await
        .expect_err("offline phone observe must fail with target_offline");
        let coded = offline_err
            .downcast_ref::<CodedError>()
            .expect("CodedError");
        assert_eq!(coded.code, "target_offline");
        assert_eq!(coded.exit, ExitStatusCode::Unavailable);

        server.cancellation_token().cancel();
        let _ = ipc_task.await;
    }
}
