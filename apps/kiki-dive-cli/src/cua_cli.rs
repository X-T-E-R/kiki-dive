//! CUA-style atomic CLI subcommands (`targets`, `observe`, `act`, `windows`) for
//! external agent harnesses (Claude Code, Codex, OpenCode, Cursor, etc.).
//!
//! Strictly reuses in-repo primitives:
//! - Local desktop topology, passive capture, windows, and UIPI preflight from
//!   `kiki_dive_runtime::desktop` and `kiki_dive_runtime::frame`;
//! - Single resident E1 IPC service via `crate::e1_client::E1Client` (all local
//!   input writes attach-or-start the single resident daemon; zero parallel writers);
//! - Canonical coordinate transforms via `divekit_contract::CoordMapper` / `ViewGeometry`;
//! - Native multi-device discovery, observation, and arbitrated control via
//!   `divekit_devices::DeviceIpcClient` (`DeviceRuntime` + `UnifiedDomainArbiter`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use divekit_contract::{
    AxSummary, BatchReceipt, CaptureRequest, ClientIdentity, CoordMapper, CoreAction,
    CoreIpcRequest, CoreIpcResponse, DisplayTopology, EffectiveA11yConfig, Envelope, GrantOwner,
    ImageFormat, InputDomain, MonitorInfo, MouseButton, ObserveViewRequest, OperationMode,
    PngCompression, PngFilter, PointerState, Rect, ResizeFilter, SessionState, StepOutcome, Target,
    WindowInfo,
};
use cua_targets::TargetError;
use kiki_dive_runtime::cli::ExitStatusCode;
use kiki_dive_runtime::config::default_config_dir;
use divekit_desktop::desktop::{DesktopBackend, FocusCandidate, FocusMatch, platform_desktop};
use divekit_frame::{encode_png_rgba, fit_rgba_inside};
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
pub const MAX_CLI_BATCH_ACTIONS: usize = 128;
/// State file name persisted under `<KIKIDIVE_HOME>/run/`.
pub const CLI_TARGET_STATE_FILE: &str = "cli-target.json";

// ---------------------------------------------------------------------------
// Clap argument types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Subcommand)]
pub enum EstopAction {
    /// Inspect current global Emergency Stop latch state on the resident service.
    Status,
    /// Explicitly clear a latched global Emergency Stop on the resident DeviceRuntime and E1 service.
    Clear {
        /// Optional audit reason recorded when clearing the latch.
        #[arg(long)]
        reason: Option<String>,
    },
}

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
    /// Ordered JSON array of 1..128 actions, or @<file> path to JSON actions.
    /// After independently verifying Android paste consumption, send a new action
    /// {"kind":"confirm_paste","paste":<execution.paste>,"consumed":true} on the same phone.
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
    /// Milliseconds to wait before --observe-after capture (0 captures immediately on new frame).
    #[arg(long, value_name = "MS", default_value_t = 0)]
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
    /// Native zoom is a local crop of this exact delivered writer frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_frame: Option<divekit_devices::FrameRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CliTargetState {
    #[serde(default = "default_target_id_string")]
    pub selected_target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_zoom: Option<LastZoomContext>,
}

impl Default for CliTargetState {
    fn default() -> Self {
        Self {
            selected_target: DEFAULT_TARGET_ID.to_owned(),
            last_zoom: None,
        }
    }
}

pub fn cli_state_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join("run").join(CLI_TARGET_STATE_FILE)
}

/// Returns `(scope_key, legacy_fnv_key, is_default_scope)`.
/// Includes canonical explicit `--config` path when provided so `--config A.toml` and
/// `--config B.toml` in the same directory/cwd never collide on state files (R7-03).
pub fn resolve_cli_scope_keys(explicit_config: Option<&Path>) -> (String, String, bool) {
    let env_scope = std::env::var_os("KIKIDIVE_SCOPE")
        .or_else(|| std::env::var_os("KIKI_SESSION_ID"))
        .map(|raw| raw.to_string_lossy().trim().to_owned())
        .filter(|s| !s.is_empty());
    let base_raw = if let Some(ref explicit) = env_scope {
        explicit.clone()
    } else {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "default".to_owned());
        #[cfg(windows)]
        {
            cwd.to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            cwd
        }
    };
    let scoped_raw = if let Some(cfg) = explicit_config {
        let norm = divekit_contract::atomic_file::normalize_config_identity_path(cfg);
        let cfg_str = norm.to_string_lossy();
        #[cfg(windows)]
        let cfg_norm = cfg_str.to_ascii_lowercase();
        #[cfg(not(windows))]
        let cfg_norm = cfg_str.into_owned();
        format!("{base_raw}|cfg:{cfg_norm}")
    } else {
        base_raw.clone()
    };
    let is_default_scope = env_scope.is_none() && explicit_config.is_none();
    (
        scope_hash_key(&scoped_raw),
        legacy_fnv_scope_hash_key(&scoped_raw),
        is_default_scope,
    )
}

/// Derive a deterministic per-caller scope key (explicit env scope/session or current
/// working directory) so concurrent workspaces never share `selected_target` or `last_zoom`.
pub fn current_cli_scope_key() -> String {
    resolve_cli_scope_keys(None).0
}

pub fn scope_hash_key(raw: &str) -> String {
    let hash = xxhash_rust::xxh3::xxh3_64(raw.as_bytes());
    format!("scope-{hash:016x}")
}

/// Read-only fallback key for pre-xxhash scope files written by earlier builds.
fn legacy_fnv_scope_hash_key(raw: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("scope-{hash:016x}")
}

/// Loads scope-isolated CLI state, with one-time read-only migration:
/// 1. Current xxhash scope file `<config_dir>/run/cli-scopes/<scope_key>.json`;
/// 2. Pre-xxhash FNV scope file if present;
/// 3. For the default scope only (`allow_legacy_target_migration == true`), migrates ONLY
///    `selected_target` from legacy `<config_dir>/run/cli-target.json` (never copying old
///    `last_zoom` or any deleted takeover lock) so upgraded users who pinned e.g. `phone:A`
///    never silently fall back to `local:primary` (R7-02).
pub fn load_cli_state_for_scope(
    config_dir: &Path,
    scope_key: &str,
    legacy_fnv_key: Option<&str>,
    allow_legacy_target_migration: bool,
) -> Result<CliTargetState, Error> {
    let primary_path = cli_state_path_for_scope(config_dir, scope_key);
    if primary_path.exists() {
        return load_cli_state(&primary_path);
    }
    if let Some(old_key) = legacy_fnv_key {
        let old_scope_path = cli_state_path_for_scope(config_dir, old_key);
        if old_scope_path.exists() {
            return load_cli_state(&old_scope_path);
        }
    }
    if allow_legacy_target_migration {
        let legacy_path = cli_state_path_in(config_dir);
        if legacy_path.exists() {
            if let Ok(legacy_state) = load_cli_state(&legacy_path) {
                let target = legacy_state.selected_target.trim();
                if !target.is_empty() {
                    return Ok(CliTargetState {
                        selected_target: target.to_owned(),
                        last_zoom: None,
                    });
                }
            }
        }
    }
    Ok(CliTargetState::default())
}

/// Scope-isolated CLI target & zoom state file under `<config_dir>/run/cli-scopes/`.
pub fn cli_state_path_for_scope(config_dir: &Path, scope_key: &str) -> PathBuf {
    config_dir
        .join("run")
        .join("cli-scopes")
        .join(format!("{scope_key}.json"))
}

pub fn cli_captures_dir_in(config_dir: &Path) -> PathBuf {
    config_dir.join("run").join("captures")
}

fn resolve_config_dir_for(explicit_config: Option<&Path>) -> Result<PathBuf, Error> {
    if let Some(cfg_path) = explicit_config {
        let abs = if cfg_path.is_absolute() {
            cfg_path.to_path_buf()
        } else {
            std::path::absolute(cfg_path)?
        };
        if let Some(parent) = abs.parent().filter(|p| !p.as_os_str().is_empty()) {
            return Ok(parent.to_path_buf());
        }
    }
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
        crate::resident_daemon::fs_ensure_private_dir(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    divekit_contract::atomic_file::replace_unlocked(path, &bytes)?;
    Ok(())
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
    ConfirmPaste {
        paste: divekit_devices::model::PasteReference,
        consumed: bool,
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
            Self::ConfirmPaste { .. } => json!(self),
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

/// Translates `CliAction`s into canonical `CoreAction`s via `divekit_contract::CoordMapper`.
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
            CliAction::ConfirmPaste { .. } => return Err(usage_error("confirm_paste requires an Android phone")),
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

/// Paint the calibrated `normalized_1000` coordinate grid directly onto `image`
/// via the shared `divekit_frame::draw_grid_overlay` pixel primitive.
pub fn draw_grid_overlay(image: &mut RgbaImage) {
    divekit_frame::draw_grid_overlay(image);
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
        divekit_frame::blend_rgba_rect(image, rx, ry, rw, 2, border);
        divekit_frame::blend_rgba_rect(image, rx, ry + rh - 2, rw, 2, border);
        divekit_frame::blend_rgba_rect(image, rx, ry, 2, rh, border);
        divekit_frame::blend_rgba_rect(image, rx + rw - 2, ry, 2, rh, border);
        divekit_frame::draw_number_badge(
            image,
            rx,
            (ry - 18).max(0),
            &id.to_string(),
            badge_bg,
            badge_fg,
        );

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
            let topology_hash = divekit_frame::topology_hash(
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
// Native DeviceRuntime & ADB discovery helpers
// ---------------------------------------------------------------------------

/// Bounded timeout for live Android ADB enumeration so hosts without ADB or with
/// a slow ADB server never stall `targets list` or `operator discover`.
pub(crate) const ANDROID_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Enumerate online canonical Android phones (`phone:<serial>`) via `divekit-devices-android`,
/// returning real discovery errors (missing `adb`, ADB execution failure, timeout) instead of
/// silently collapsing failures into an empty list.
pub(crate) async fn discover_online_android_phones_checked(
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<divekit_devices_android::adb::CanonicalAndroidDevice>, String> {
    let Some((adb, _)) = divekit_devices_android::adb::AndroidAdbClient::discover(
        &divekit_devices_android::adb::AdbDiscoveryOptions::default(),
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
    explicit_config: Option<&Path>,
    status_config_path: Option<&str>,
    expected_endpoint: Option<&Path>,
    expected_runtime_instance: Option<&str>,
) -> Option<crate::device_runtime_file::DeviceRuntimeDescriptor> {
    let mut candidate_paths: Vec<PathBuf> = Vec::new();
    let expected_cfg_norm = explicit_config
        .map(divekit_contract::atomic_file::normalize_config_identity_path);
    if let Some(cfg) = explicit_config {
        let abs = if cfg.is_absolute() {
            cfg.to_path_buf()
        } else {
            std::path::absolute(cfg).unwrap_or_else(|_| cfg.to_path_buf())
        };
        candidate_paths.push(
            crate::device_runtime_file::resolve_device_runtime_file_path(&abs),
        );
    } else {
        if let Some(cfg) = status_config_path.map(str::trim).filter(|s| !s.is_empty()) {
            candidate_paths.push(
                crate::device_runtime_file::resolve_device_runtime_file_path(Path::new(cfg)),
            );
        }
        if let Ok(cfg_dir) = resolve_config_dir_for(None) {
            let p = crate::device_runtime_file::resolve_device_runtime_file_path(
                &cfg_dir.join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME),
            );
            if !candidate_paths.contains(&p) {
                candidate_paths.push(p);
            }
        }
    }
    if expected_endpoint.is_some()
        && expected_runtime_instance.is_some()
        && let Some(base) = crate::device_runtime_file::resolve_device_host_lock_base_override()
            .or_else(|| divekit_devices::device_host_lock_base_path().ok())
    {
        let path = base.with_file_name(divekit_devices::DEVICE_HOST_DISCOVERY_FILE_NAME);
        if !candidate_paths.contains(&path) {
            candidate_paths.push(path);
        }
    }
    for path in candidate_paths {
        let Ok(Some(doc)) = crate::device_runtime_file::DeviceRuntimeDescriptor::read_from(&path)
        else {
            continue;
        };
        if doc.endpoint.trim().is_empty() {
            continue;
        }
        // R7-03: When `--config B.toml` is specified, reject a discovery file belonging to
        // a different config file (`A.toml`) even if both share the same parent directory!
        if let Some(ref req_cfg) = expected_cfg_norm {
            let identity = doc
                .config_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| expected_endpoint.and(expected_runtime_instance).and(status_config_path));
            if !identity
                .is_some_and(|p| divekit_contract::atomic_file::normalize_config_identity_path(Path::new(p)) == *req_cfg)
            {
                continue;
            }
        }
        if let Some(ep) = expected_endpoint
            && !ipc_endpoints_match(ep, &doc.endpoint)
        {
            continue;
        }
        if let Some(inst) = expected_runtime_instance
            && !inst.trim().is_empty()
            && doc.runtime_instance.to_string() != inst
        {
            continue;
        }
        return Some(doc);
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceAccess {
    Agent,
    Trusted,
    ResidentUi,
}

async fn connect_device_ipc(
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    access: DeviceAccess,
) -> Option<divekit_devices::DeviceIpcClient> {
    use kiki_dive_runtime::daemon::DaemonIpc as _;
    let main_client = kiki_dive_runtime::daemon::LocalIpcClient::new(ipc_endpoint.to_path_buf())
        .with_timeout(Duration::from_secs(2));
    let (device_ep_from_status, status_config_path, status_runtime_instance) =
        match main_client.request(kiki_dive_runtime::daemon::IpcRequest::Status).await {
            Ok(kiki_dive_runtime::daemon::IpcResponse::Status(status)) => {
                // R7-03: If explicit `--config B.toml` was requested and the running E1 daemon
                // is bound to `A.toml`, do NOT borrow A's device endpoint or instance ID.
                let cfg_matches = match (explicit_config, status.config_path.as_deref()) {
                    (Some(req), Some(res)) if !res.trim().is_empty() => {
                        divekit_contract::atomic_file::normalize_config_identity_path(req)
                            == divekit_contract::atomic_file::normalize_config_identity_path(
                                Path::new(res),
                            )
                    }
                    _ => true,
                };
                if cfg_matches {
                    (
                        status
                            .device_ipc_endpoint
                            .map(PathBuf::from)
                            .filter(|p| !p.as_os_str().is_empty()),
                        status.config_path,
                        status.runtime_instance_id,
                    )
                } else {
                    return None;
                }
            }
            _ => (None, None, None),
        };
    if access == DeviceAccess::ResidentUi && (device_ep_from_status.is_none() || status_runtime_instance.is_none()) {
        return None;
    }
    let discovery = load_matching_device_runtime_discovery(
        explicit_config,
        status_config_path.as_deref(),
        device_ep_from_status.as_deref(),
        status_runtime_instance.as_deref(),
    );
    let device_ep = if explicit_config.is_some() {
        discovery.as_ref().map(|d| PathBuf::from(&d.endpoint))?
    } else {
        device_ep_from_status
            .or_else(|| discovery.as_ref().map(|d| PathBuf::from(&d.endpoint)))?
    };
    let mut client =
        divekit_devices::DeviceIpcClient::new(device_ep).with_timeout(Duration::from_secs(5));
    if access != DeviceAccess::Agent
        && let Some(token) = discovery
            .as_ref()
            .and_then(|d| d.host_token.as_deref())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    {
        client = client.with_host_token(token.to_owned());
    }
    let ack = client.handshake("kikidive-cli", Vec::new()).await.ok()?;
    if discovery
        .as_ref()
        .is_some_and(|doc| ack.runtime_instance != doc.runtime_instance)
        || status_runtime_instance
            .as_deref()
            .is_some_and(|id| id != ack.runtime_instance.to_string())
    {
        return None;
    }
    Some(client)
}

async fn connect_active_device_ipc(
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
) -> Option<divekit_devices::DeviceIpcClient> {
    connect_device_ipc(ipc_endpoint, explicit_config, DeviceAccess::Agent).await
}

pub async fn connect_resident_ui(ipc_endpoint: &Path) -> Option<divekit_devices::DeviceIpcClient> {
    connect_device_ipc(ipc_endpoint, None, DeviceAccess::ResidentUi).await
}

pub(crate) async fn connect_trusted_device_ipc(
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
) -> Option<divekit_devices::DeviceIpcClient> {
    connect_device_ipc(ipc_endpoint, explicit_config, DeviceAccess::Trusted).await
}

fn find_device_runtime_target<'a>(
    records: &'a [divekit_devices::TargetRecord],
    target_id: &str,
) -> Option<&'a divekit_devices::TargetRecord> {
    let trimmed = target_id.trim();
    let canonical = divekit_devices::canonicalize_target_key(trimmed);
    records.iter().find(|rec| {
        rec.key.eq_ignore_ascii_case(trimmed)
            || rec.key.eq_ignore_ascii_case(&canonical)
            || rec.aliases.iter().any(|a| {
                a.eq_ignore_ascii_case(trimmed) || a.eq_ignore_ascii_case(&canonical)
            })
    })
}

fn find_device_runtime_phone<'a>(
    records: &'a [divekit_devices::TargetRecord],
    target_id: &str,
) -> Option<&'a divekit_devices::TargetRecord> {
    let trimmed = target_id.trim();
    let canonical = divekit_devices::canonicalize_target_key(trimmed);
    let stripped_serial = trimmed
        .strip_prefix("phone:")
        .or_else(|| trimmed.strip_prefix("PHONE:"))
        .or_else(|| trimmed.strip_prefix("android:"))
        .or_else(|| trimmed.strip_prefix("ANDROID:"))
        .unwrap_or(trimmed);
    records.iter().find(|rec| {
        rec.kind == divekit_devices::DeviceKind::AndroidPhone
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

fn device_record_is_online(rec: &divekit_devices::TargetRecord) -> bool {
    rec.presence == divekit_devices::TargetPresence::Online
        || rec.connection.phase == divekit_devices::ConnectionPhase::Ready
}

fn control_holder_str(holder: divekit_devices::ControlHolder) -> &'static str {
    match holder {
        divekit_devices::ControlHolder::Human => "human",
        divekit_devices::ControlHolder::Agent => "agent",
        divekit_devices::ControlHolder::Free => "free",
    }
}

fn device_record_capabilities(rec: &divekit_devices::TargetRecord) -> Vec<String> {
    if !rec.caps.usable.is_empty() {
        rec.caps.usable.clone()
    } else {
        rec.caps.supported.clone()
    }
}

fn map_device_ipc_error(target_id: &str, err: divekit_devices::DeviceError) -> Error {
    match err {
        divekit_devices::DeviceError::TargetNotFound { .. } => Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_not_found",
            format!("Target '{target_id}' not found in DeviceRuntime"),
            true,
        )),
        divekit_devices::DeviceError::TargetUnavailable { reason, .. } => {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "target_offline",
                format!("Target '{target_id}' is unavailable: {reason}"),
                true,
            ))
        }
        divekit_devices::DeviceError::HumanTakeoverActive { reason, .. } => {
            takeover_error(format!("Human Takeover is active on '{target_id}': {reason}"))
        }
        divekit_devices::DeviceError::EmergencyStopLatched { .. } => Box::new(CodedError::with_detail(
            ExitStatusCode::Blocked,
            "emergency_stop_latched",
            format!("Emergency Stop is latched for '{target_id}'"),
            true,
        )),
        divekit_devices::DeviceError::TransportBeforeDispatch { message } => {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Unavailable,
                "transport_before_dispatch",
                format!("Failed before dispatch on '{target_id}': {message}"),
                true,
            ))
        }
        divekit_devices::DeviceError::DeliveryUnknownAfterSend { message } => {
            Box::new(CodedError::with_detail(
                ExitStatusCode::Runtime,
                "delivery_unknown_after_send",
                format!("Delivery unknown after send on '{target_id}' (do not blindly retry): {message}"),
                true,
            ))
        }
        other => Box::new(CodedError::with_detail(
            ExitStatusCode::Runtime,
            "device_runtime_error",
            format!("DeviceRuntime error on '{target_id}': {other}"),
            true,
        )),
    }
}

pub(crate) fn format_android_phone_label(
    dev: &divekit_devices_android::adb::CanonicalAndroidDevice,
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

// ---------------------------------------------------------------------------
// Local Windows metadata enrichment (reusing Win32 APIs & SDK UIPI)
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
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDpiForWindow(hwnd: HWND) -> u32;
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
        // Reuse the canonical SDK Win32 UIPI integrity checker directly.
        let elevated =
            divekit_desktop::desktop::win32::uipi::check_target_integrity(raw as isize, "window_probe")
                .is_err();
        // SAFETY: IsIconic is a read-only window state query on a verified live HWND.
        let minimized = unsafe { IsIconic(hwnd) } != 0;
        Some((pid, bounds, dpi, elevated, minimized))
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

fn unconfirmed_control(detail: impl std::fmt::Display) -> Error {
    Box::new(CodedError::with_detail(
        ExitStatusCode::Runtime,
        "control_unconfirmed",
        format!("Control change unconfirmed: {detail}"),
        true,
    ))
}

pub async fn run_estop_with_config(
    action: EstopAction,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    json_output: bool,
) -> Result<(), Error> {
    let e1 = E1Client::new(ipc_endpoint.to_path_buf());
    match action {
        EstopAction::Status => {
            let device_client = connect_active_device_ipc(ipc_endpoint, explicit_config).await;
            let daemon_state = e1.status().await.ok().map(|s| s.state);
            let mut emergency_latched: Option<bool> = None;
            let mut emergency_epoch: Option<u64> = None;
            if let Some(ref client) = device_client
                && let Ok(snap) = client.snapshot(divekit_devices::CatalogScope::default()).await
            {
                emergency_latched = Some(snap.emergency_latched);
                emergency_epoch = Some(snap.emergency_epoch);
            }
            let payload = json!({
                "ok": true,
                "emergency_latched": emergency_latched,
                "emergency_epoch": emergency_epoch,
                "daemon_state": daemon_state.map(|s| format!("{s:?}").to_ascii_lowercase()),
                "source": if device_client.is_some() { "device_runtime" } else if daemon_state.is_some() { "e1_daemon" } else { "offline" },
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "emergency_latched={}",
                    match emergency_latched {
                        Some(true) => "true",
                        Some(false) => "false",
                        None => "unknown",
                    }
                );
            }
            Ok(())
        }
        EstopAction::Clear { reason } => {
            let client = connect_trusted_device_ipc(ipc_endpoint, explicit_config)
                .await
                .ok_or_else(|| unconfirmed_control("device owner unavailable; emergency_latched=unknown"))?;
            let mut daemon_state = e1.status().await.ok().map(|s| s.state);
            let receipt = client
                .clear_emergency_stop(divekit_devices::ActorOrigin::System)
                .await
                .map_err(|err| map_device_ipc_error("global", err))?;
            if !receipt.emergency_latched
                && matches!(daemon_state, Some(SessionState::Paused | SessionState::Terminated))
            {
                e1.resume()
                    .await
                    .map_err(|err| unconfirmed_control(format!("device latch cleared, E1 Resume failed: {err}")))?;
                daemon_state = Some(e1.status().await.map_err(unconfirmed_control)?.state);
                if matches!(daemon_state, Some(SessionState::Paused | SessionState::Terminated)) {
                    return Err(unconfirmed_control("E1 remains paused or terminated after Resume"));
                }
            }
            let snap = client.snapshot(Default::default()).await.map_err(unconfirmed_control)?;
            let emergency_latched = snap.emergency_latched;
            let emergency_epoch = snap.emergency_epoch;
            let payload = json!({
                "ok": !emergency_latched,
                "action": "estop_clear",
                "reason": reason,
                "emergency_latched": emergency_latched,
                "emergency_epoch": emergency_epoch,
                "daemon_state": daemon_state.map(|s| format!("{s:?}").to_ascii_lowercase()),
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "estop_clear  emergency_latched={}  daemon_state={}",
                    emergency_latched,
                    payload["daemon_state"].as_str().unwrap_or("offline")
                );
            }
            if emergency_latched {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Runtime,
                    "estop_clear_unconfirmed",
                    "Emergency stop latch remained active after clear attempt",
                    false,
                )));
            }
            Ok(())
        }
    }
}

pub async fn run_targets(
    action: TargetsAction,
    ipc_endpoint: &Path,
    json_output: bool,
) -> Result<(), Error> {
    run_targets_with_config(action, ipc_endpoint, None, json_output).await
}

pub async fn run_targets_with_config(
    action: TargetsAction,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    json_output: bool,
) -> Result<(), Error> {
    let config_dir = resolve_config_dir_for(explicit_config)?;
    let (scope_key, legacy_fnv_key, is_default_scope) = resolve_cli_scope_keys(explicit_config);
    let state_path = cli_state_path_for_scope(&config_dir, &scope_key);
    let mut state = load_cli_state_for_scope(
        &config_dir,
        &scope_key,
        Some(&legacy_fnv_key),
        is_default_scope,
    )?;
    let cancel = CancellationToken::new();

    match action {
        TargetsAction::List => {
            let (topology, daemon_state) = query_local_topology(ipc_endpoint).await?;
            let monitors = sorted_monitors(topology.monitors);
            let device_client_opt = connect_active_device_ipc(ipc_endpoint, explicit_config).await;
            let mut discovery_warnings: Vec<Value> = Vec::new();
            let runtime_snapshot = if let Some(ref client) = device_client_opt {
                match client.snapshot(divekit_devices::CatalogScope::default()).await {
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
            let local_takeover = runtime_snapshot
                .as_ref()
                .and_then(|snap| find_device_runtime_target(&snap.records, DEFAULT_TARGET_ID))
                .is_some_and(|rec| rec.control.holder == divekit_devices::ControlHolder::Human)
                || daemon_state.is_some_and(is_session_blocked);
            let runtime_phones: Vec<divekit_devices::TargetRecord> = runtime_snapshot
                .as_ref()
                .map(|snap| {
                    snap.records
                        .iter()
                        .filter(|rec| {
                            rec.kind == divekit_devices::DeviceKind::AndroidPhone
                                && device_record_is_online(rec)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let runtime_remotes: Vec<divekit_devices::TargetRecord> = runtime_snapshot
                .as_ref()
                .map(|snap| {
                    snap.records
                        .iter()
                        .filter(|rec| {
                            rec.kind != divekit_devices::DeviceKind::AndroidPhone
                                && !is_local_target_id(&rec.key)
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
                let takeover_active = rec.control.holder == divekit_devices::ControlHolder::Human;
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
            for rec in &runtime_remotes {
                let takeover_active = rec.control.holder == divekit_devices::ControlHolder::Human;
                let online = device_record_is_online(rec);
                listed.push(json!({
                    "id": rec.key,
                    "kind": "remote_desktop",
                    "label": if rec.label.trim().is_empty() { rec.key.clone() } else { rec.label.clone() },
                    "provider": "device-runtime",
                    "online": online,
                    "takeover_active": takeover_active,
                    "controlled_by": control_holder_str(rec.control.holder),
                    "capabilities": device_record_capabilities(rec),
                    "selected": state.selected_target.eq_ignore_ascii_case(&rec.key),
                }));
            }

            let mut payload = json!({
                "ok": true,
                "selected_target": state.selected_target,
                "takeover_active": local_takeover,
                "daemon_state": daemon_state,
                "scope_key": scope_key,
                "state_path": state_path,
                "targets": listed,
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
                if let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await {
                    let snap = client
                        .snapshot(divekit_devices::CatalogScope::default())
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
                        let resolved = divekit_devices_android::adb::resolve_phone_target(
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
                    let resolved = divekit_devices_android::adb::resolve_phone_target(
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
                let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await else {
                    return Err(Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "service_unavailable",
                        format!(
                            "Resident DeviceRuntime is not running for target '{trimmed}'; start it with `kikidive daemon start --json`"
                        ),
                        true,
                    )));
                };
                let snap = client
                    .snapshot(divekit_devices::CatalogScope::default())
                    .await
                    .map_err(|err| map_device_ipc_error(trimmed, err))?;
                let Some(rec) = find_device_runtime_target(&snap.records, trimmed) else {
                    return Err(map_target_error(TargetError::NotFound {
                        target_id: trimmed.to_owned(),
                    }));
                };
                rec.key.clone()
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
                    TakeoverMode::Status => connect_active_device_ipc(ipc_endpoint, explicit_config).await,
                    TakeoverMode::On | TakeoverMode::Off => {
                        connect_trusted_device_ipc(ipc_endpoint, explicit_config).await
                    }
                };
                if let Some(client) = device_client {
                    let snap = client
                        .snapshot(divekit_devices::CatalogScope::default())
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
                            "takeover_active": rec.control.holder == divekit_devices::ControlHolder::Human,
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
                                    divekit_devices::ActorOrigin::Human,
                                    divekit_devices::ControlKind::ManualLock,
                                    "kikidive-cli",
                                    reason,
                                )
                                .await
                                .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                            let holder = receipt
                                .control
                                .as_ref()
                                .map(|c| c.holder)
                                .unwrap_or(divekit_devices::ControlHolder::Human);
                            json!({
                                "ok": true,
                                "target": canonical_key,
                                "takeover_active": holder == divekit_devices::ControlHolder::Human,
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
                                    divekit_devices::ActorOrigin::Human,
                                    Some("kikidive-cli".to_owned()),
                                    reason,
                                )
                                .await
                                .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                            let holder = receipt
                                .control
                                .as_ref()
                                .map(|c| c.holder)
                                .unwrap_or(divekit_devices::ControlHolder::Free);
                            json!({
                                "ok": true,
                                "target": canonical_key,
                                "takeover_active": holder == divekit_devices::ControlHolder::Human,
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
                let resolved = divekit_devices_android::adb::resolve_phone_target(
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
                            "takeover_active": Value::Null,
                            "control_state": "unknown",
                            "controlled_by": Value::Null,
                            "online": true,
                            "source": "adb_direct",
                        });
                        if json_output {
                            print_json(&payload)?;
                        } else {
                            println!("target={}  takeover=unknown", resolved.target_key);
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
                let device_client = match mode {
                    TakeoverMode::Status => {
                        connect_active_device_ipc(ipc_endpoint, explicit_config).await
                    }
                    TakeoverMode::On | TakeoverMode::Off => {
                        connect_trusted_device_ipc(ipc_endpoint, explicit_config).await
                    }
                };
                let Some(client) = device_client else {
                    return Err(Box::new(CodedError::with_detail(
                        ExitStatusCode::Unavailable,
                        "service_unavailable",
                        format!(
                            "Resident DeviceRuntime is not running for target '{resolved_target}'; start it with `kikidive daemon start --json`"
                        ),
                        true,
                    )));
                };
                let snap = client
                    .snapshot(divekit_devices::CatalogScope::default())
                    .await
                    .map_err(|err| map_device_ipc_error(&resolved_target, err))?;
                let Some(rec) = find_device_runtime_target(&snap.records, &resolved_target) else {
                    return Err(map_target_error(TargetError::NotFound {
                        target_id: resolved_target.clone(),
                    }));
                };
                let canonical_key = rec.key.clone();
                let payload = match mode {
                    TakeoverMode::Status => json!({
                        "ok": true,
                        "target": canonical_key,
                        "takeover_active": rec.control.holder == divekit_devices::ControlHolder::Human,
                        "controlled_by": control_holder_str(rec.control.holder),
                        "control_kind": rec.control.kind,
                        "control_epoch": rec.control.epoch,
                        "online": device_record_is_online(rec),
                        "source": "device_runtime",
                    }),
                    TakeoverMode::On => {
                        let receipt = client
                            .takeover(
                                &canonical_key,
                                divekit_devices::ActorOrigin::Human,
                                divekit_devices::ControlKind::ManualLock,
                                "kikidive-cli",
                                reason,
                            )
                            .await
                            .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                        let holder = receipt
                            .control
                            .as_ref()
                            .map(|c| c.holder)
                            .unwrap_or(divekit_devices::ControlHolder::Human);
                        json!({
                            "ok": true,
                            "target": canonical_key,
                            "takeover_active": holder == divekit_devices::ControlHolder::Human,
                            "controlled_by": control_holder_str(holder),
                            "control_epoch": receipt.control.as_ref().map(|c| c.epoch).unwrap_or(0),
                            "source": "device_runtime",
                        })
                    }
                    TakeoverMode::Off => {
                        let receipt = client
                            .release_takeover(
                                &canonical_key,
                                divekit_devices::ActorOrigin::Human,
                                None,
                                reason,
                            )
                            .await
                            .map_err(|err| map_device_ipc_error(&canonical_key, err))?;
                        let holder = receipt
                            .control
                            .as_ref()
                            .map(|c| c.holder)
                            .unwrap_or(divekit_devices::ControlHolder::Free);
                        json!({
                            "ok": true,
                            "target": canonical_key,
                            "takeover_active": holder == divekit_devices::ControlHolder::Human,
                            "controlled_by": control_holder_str(holder),
                            "control_epoch": receipt.control.as_ref().map(|c| c.epoch).unwrap_or(0),
                            "source": "device_runtime",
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

            // Local target takeover delegates solely to the live DeviceRuntime / E1 authority
            // (no persistent takeover write lock is written into `cli-target.json`).
            let e1 = E1Client::new(ipc_endpoint.to_path_buf());
            let device_client = match mode {
                TakeoverMode::Status => {
                    connect_active_device_ipc(ipc_endpoint, explicit_config).await
                }
                TakeoverMode::On | TakeoverMode::Off => {
                    connect_trusted_device_ipc(ipc_endpoint, explicit_config).await
                }
            };
            let mut daemon_state = e1.status().await.ok().map(|s| s.state);
            let mut emergency_latched = None;
            let mut runtime_takeover = false;
            match mode {
                TakeoverMode::Status => {
                    if let Some(ref client) = device_client
                        && let Ok(snap) = client.snapshot(divekit_devices::CatalogScope::default()).await
                        && let Some(rec) = find_device_runtime_target(&snap.records, DEFAULT_TARGET_ID)
                    {
                        runtime_takeover = rec.control.holder == divekit_devices::ControlHolder::Human;
                        emergency_latched = Some(snap.emergency_latched);
                    }
                }
                TakeoverMode::On => {
                    if let Some(ref client) = device_client {
                        let receipt = client
                            .takeover(
                                DEFAULT_TARGET_ID,
                                divekit_devices::ActorOrigin::Human,
                                divekit_devices::ControlKind::ManualLock,
                                "kikidive-cli",
                                reason.clone(),
                            )
                            .await
                            .map_err(|err| map_device_ipc_error(DEFAULT_TARGET_ID, err))?;
                        runtime_takeover = receipt
                            .control
                            .as_ref()
                            .is_some_and(|c| c.holder == divekit_devices::ControlHolder::Human);
                        emergency_latched = Some(receipt.emergency_latched);
                        if daemon_state.is_some() {
                            e1.pause().await.map_err(unconfirmed_control)?;
                            daemon_state = Some(e1.status().await.map_err(unconfirmed_control)?.state);
                        }
                    } else {
                        return Err(Box::new(CodedError::with_detail(
                            ExitStatusCode::Unavailable,
                            "service_unavailable",
                            "Resident Kiki Dive service is not running; start it with `kikidive daemon start --json` to toggle Human Takeover",
                            true,
                        )));
                    }
                }
                TakeoverMode::Off => {
                    if let Some(ref client) = device_client {
                        let receipt = client
                            .release_takeover(
                                DEFAULT_TARGET_ID,
                                divekit_devices::ActorOrigin::Human,
                                None,
                                reason.clone(),
                            )
                            .await
                            .map_err(|err| map_device_ipc_error(DEFAULT_TARGET_ID, err))?;
                        if !receipt.cleanup_unconfirmed.is_empty() {
                            return Err(unconfirmed_control(receipt.cleanup_unconfirmed.join("; ")));
                        }
                        if !receipt.emergency_latched
                            && matches!(daemon_state, Some(SessionState::Paused | SessionState::Terminated))
                        {
                            e1.resume()
                                .await
                                .map_err(|err| unconfirmed_control(format!("E1 Resume failed: {err}")))?;
                            daemon_state = Some(e1.status().await.map_err(unconfirmed_control)?.state);
                            if matches!(daemon_state, Some(SessionState::Paused | SessionState::Terminated)) {
                                return Err(unconfirmed_control("E1 remains paused or terminated after Resume"));
                            }
                        }
                        let snap = client.snapshot(Default::default()).await.map_err(unconfirmed_control)?;
                        emergency_latched = Some(snap.emergency_latched);
                        runtime_takeover = find_device_runtime_target(&snap.records, DEFAULT_TARGET_ID)
                            .ok_or_else(|| unconfirmed_control("missing local control record"))?
                            .control
                            .holder
                            == divekit_devices::ControlHolder::Human;
                        if runtime_takeover {
                            return Err(unconfirmed_control("local takeover remains active"));
                        }
                    } else {
                        return Err(unconfirmed_control(
                            "device owner unavailable; emergency_latched=unknown",
                        ));
                    }
                }
            }
            let effective_takeover =
                runtime_takeover || (emergency_latched != Some(true) && daemon_state.is_some_and(is_session_blocked));
            let payload = json!({
                "ok": true,
                "target": resolved_target,
                "emergency_latched": emergency_latched,
                "takeover_active": effective_takeover,
                "daemon_state": daemon_state,
                "source": if device_client.is_some() { "device_runtime" } else { "e1_daemon" },
            });
            if json_output {
                print_json(&payload)?;
            } else {
                println!(
                    "target={}  takeover={}  emergency_latched={}",
                    resolved_target,
                    if effective_takeover { "on" } else { "off" },
                    emergency_latched.map_or("unknown", |v| if v { "true" } else { "false" })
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
        None => cli_captures_dir_in(config_dir)
            .join(format!("{prefix}-{}.png", divekit_devices::now_unix_ms())),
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
    run_observe_with_config(args, ipc_endpoint, None, json_output).await
}

pub async fn run_observe_with_config(
    args: ObserveArgs,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    json_output: bool,
) -> Result<(), Error> {
    let payload = execute_observe(args, ipc_endpoint, explicit_config, "observe").await?;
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
    explicit_config: Option<&Path>,
    file_prefix: &str,
) -> Result<Value, Error> {
    let config_dir = resolve_config_dir_for(explicit_config)?;
    let (scope_key, legacy_fnv_key, is_default_scope) = resolve_cli_scope_keys(explicit_config);
    let state_path = cli_state_path_for_scope(&config_dir, &scope_key);
    let mut state = load_cli_state_for_scope(
        &config_dir,
        &scope_key,
        Some(&legacy_fnv_key),
        is_default_scope,
    )?;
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
            explicit_config,
        )
        .await;
    }

    if !is_local_target_id(&target_id) {
        return observe_remote_target(
            &target_id,
            &args,
            &out_path,
            &state_path,
            &mut state,
            ipc_endpoint,
            explicit_config,
        )
        .await;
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
            device_frame: None,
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

    // Standalone direct passive capture through `divekit_desktop::desktop::platform_desktop()`.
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
            divekit_desktop::desktop::win32::capture::capture_window(raw as isize)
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
                device_frame: None,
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
    explicit_config: Option<&Path>,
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
    if let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await {
        let snap = client
            .snapshot(divekit_devices::CatalogScope::default())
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
        // When cropping (`--zoom`), request the unscaled frame so zoom coordinates map
        // to full native pixels before applying `--max-width`. When only `--overlay grid`
        // is requested without zoom, let `DeviceIpcServer` paint the grid server-side
        // onto the scaled raster before encoding (zero redundant decode/re-encode).
        let server_grid = args.zoom.is_none() && args.overlay == OverlayKind::Grid;
        let ipc_max_size = if args.zoom.is_some() {
            None
        } else {
            (args.max_width > 0).then_some((args.max_width, u32::MAX))
        };
        let obs_opts = divekit_devices::ObserveOptions {
            passive: args.zoom.is_none(),
            encoding: divekit_devices::FrameEncoding::Png,
            max_size: ipc_max_size,
            include_accessibility: args.a11y,
            ..divekit_devices::ObserveOptions::default()
        };
        let requested_overlay = server_grid.then_some(divekit_devices::model::ObserveOverlay::Grid);
        let frame = client
            .observe_wire(&canonical, obs_opts, requested_overlay)
            .await
            .map_err(|err| map_device_ipc_error(&canonical, err))?;
        let (src_w, src_h) = frame.frame_ref.transform.source_px;
        let grid_already_applied =
            frame.applied_overlay == Some(divekit_devices::model::ObserveOverlay::Grid);
        let needs_postprocess = args.zoom.is_some()
            || (args.overlay != OverlayKind::None && !grid_already_applied)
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
                png_bytes: frame.bytes,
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
                device_frame: Some(frame.frame_ref.clone()),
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
            "accessibility": frame.accessibility,
            "takeover_active": rec.control.holder == divekit_devices::ControlHolder::Human,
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
        divekit_devices_android::adb::resolve_phone_target(target_id, &phones, None, None).map_err(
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
    let Some((adb, _)) = divekit_devices_android::adb::AndroidAdbClient::discover(
        &divekit_devices_android::adb::AdbDiscoveryOptions::default(),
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
            device_frame: None,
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
        "takeover_active": Value::Null,
        "control_state": "unknown",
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
    state_path: &Path,
    state: &mut CliTargetState,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
) -> Result<Value, Error> {
    let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!(
                "Resident DeviceRuntime is not running for remote target '{target_id}'; start it with `kikidive daemon start --json`"
            ),
            true,
        )));
    };
    let snap = client
        .snapshot(divekit_devices::CatalogScope::default())
        .await
        .map_err(|err| map_device_ipc_error(target_id, err))?;
    let Some(rec) = find_device_runtime_target(&snap.records, target_id) else {
        return Err(map_target_error(TargetError::NotFound {
            target_id: target_id.to_owned(),
        }));
    };
    let canonical = rec.key.clone();
    let server_grid = args.zoom.is_none() && args.overlay == OverlayKind::Grid;
    let ipc_max_size = if args.zoom.is_some() {
        None
    } else {
        (args.max_width > 0).then_some((args.max_width, u32::MAX))
    };
    let obs_opts = divekit_devices::ObserveOptions {
        passive: args.zoom.is_none(),
        encoding: divekit_devices::FrameEncoding::Png,
        max_size: ipc_max_size,
        include_accessibility: args.a11y,
        ..divekit_devices::ObserveOptions::default()
    };
    let requested_overlay = server_grid.then_some(divekit_devices::model::ObserveOverlay::Grid);
    let frame = client
        .observe_wire(&canonical, obs_opts, requested_overlay)
        .await
        .map_err(|err| map_device_ipc_error(&canonical, err))?;
    let (src_w, src_h) = frame.frame_ref.transform.source_px;
    let grid_already_applied =
        frame.applied_overlay == Some(divekit_devices::model::ObserveOverlay::Grid);
    let needs_postprocess = args.zoom.is_some()
        || (args.overlay != OverlayKind::None && !grid_already_applied)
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
            png_bytes: frame.bytes,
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
            device_frame: Some(frame.frame_ref.clone()),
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
        "accessibility": frame.accessibility,
        "takeover_active": rec.control.holder == divekit_devices::ControlHolder::Human,
        "controlled_by": control_holder_str(rec.control.holder),
        "source": "device_runtime",
    });
    if let Some(zoom) = args.zoom {
        payload["zoom"] = serde_json::to_value(zoom)?;
        if let Some(roi) = finalized.crop_bounds {
            payload["crop_bounds"] = serde_json::to_value(roi)?;
        }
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
    run_act_with_config(args, ipc_endpoint, None, json_output, ensure_local_resident).await
}

pub async fn run_act_with_config<F, Fut>(
    args: ActArgs,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    json_output: bool,
    ensure_local_resident: F,
) -> Result<(), Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let config_dir = resolve_config_dir_for(explicit_config)?;
    let (scope_key, legacy_fnv_key, is_default_scope) = resolve_cli_scope_keys(explicit_config);
    let state = load_cli_state_for_scope(
        &config_dir,
        &scope_key,
        Some(&legacy_fnv_key),
        is_default_scope,
    )?;
    let target_id = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.selected_target)
        .to_owned();
    let actions = resolve_act_actions(&args)?;
    let action_count = actions.len();

    let exec_summary = if is_phone_target_id(&target_id) || !is_local_target_id(&target_id) {
        execute_device_runtime_act(
            &target_id,
            &actions,
            &state,
            &args,
            ipc_endpoint,
            explicit_config,
        )
        .await?
    } else {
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

    let mut payload = build_act_payload(&target_id, action_count, args.zoom_relative, &exec_summary);

    if args.observe_after {
        if args.settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(args.settle_ms)).await;
        }
        match execute_observe(
            ObserveArgs {
                target: Some(target_id.clone()),
                zoom: None,
                overlay: OverlayKind::None,
                max_width: 1280,
                out: args.out.clone(),
                a11y: false,
            },
            ipc_endpoint,
            explicit_config,
            "act",
        )
        .await
        {
            Ok(obs) => {
                attach_observe_after_result(&mut payload, Ok(obs));
            }
            Err(obs_err) => {
                // R3-03: Never lose the already-executed action summary if post-action
                // observation or screenshot disk write fails.
                attach_observe_after_result(&mut payload, Err(obs_err.to_string()));
            }
        }
    }

    if json_output {
        print_json(&payload)?;
    } else {
        if let Some(detail) = cleanup_diagnostic(&exec_summary) {
            println!("target={target_id} {detail}");
            return Err(Box::new(CodedError::status(ExitStatusCode::Runtime, false)));
        }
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
        if let Some(reference) = exec_summary.get("paste") {
            print!("  paste={reference}");
        }
        if let Some(path) = payload["screenshot_path"].as_str() {
            println!("  screenshot={path}");
        } else if let Some(obs_err) = payload["observe_after_error"].as_str() {
            println!("  observe_after_error={obs_err}");
        } else {
            println!();
        }
    }
    if payload["ok"].as_bool() == Some(false) {
        return Err(Box::new(CodedError::status(ExitStatusCode::Runtime, false)));
    }
    Ok(())
}

fn cleanup_diagnostic(summary: &Value) -> Option<String> {
    let cleanup = summary["cleanup_unconfirmed"].as_str()?;
    Some(format!(
        "call_id={} delivery_status={} completed_steps={} outcome={} error={} {} cleanup_unconfirmed={cleanup}",
        summary["call_id"].as_str()?,
        summary["delivery_status"].as_str()?,
        summary["executed"],
        summary["outcome"].as_str()?,
        summary["error"].as_str()?,
        summary["error_message"].as_str().unwrap_or_default(),
    ))
}

pub(crate) fn build_act_payload(
    target_id: &str,
    action_count: usize,
    zoom_relative: bool,
    exec_summary: &Value,
) -> Value {
    let cleanup_unconfirmed = exec_summary
        .get("cleanup_unconfirmed")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut payload = json!({
        "ok": cleanup_unconfirmed.is_none(),
        "target": target_id,
        "actions_requested": action_count,
        "coord_space": "normalized_1000",
        "zoom_relative": zoom_relative,
        "execution": exec_summary,
    });
    if let Some(detail) = cleanup_unconfirmed {
        payload["error"] = json!(exec_summary["error"].as_str().unwrap_or("cleanup_unconfirmed"));
        payload["cleanup_unconfirmed"] = json!(detail);
    }
    if let Some(executed) = exec_summary.get("executed").and_then(Value::as_u64) {
        payload["executed"] = json!(executed);
    }
    if let Some(planned) = exec_summary.get("planned").and_then(Value::as_u64) {
        payload["planned"] = json!(planned);
    }
    if let Some(dry_run) = exec_summary.get("dry_run").and_then(Value::as_bool) {
        payload["dry_run"] = json!(dry_run);
    }
    payload
}

pub(crate) fn attach_observe_after_result(payload: &mut Value, obs: Result<Value, String>) {
    match obs {
        Ok(obs) => {
            payload["observe_after_ok"] = json!(true);
            payload["screenshot_path"] = obs["screenshot_path"].clone();
            payload["image_width"] = obs["image_width"].clone();
            payload["image_height"] = obs["image_height"].clone();
            payload["screen_width"] = obs["screen_width"].clone();
            payload["screen_height"] = obs["screen_height"].clone();
            payload["cursor"] = obs["cursor"].clone();
            payload["active_window"] = obs["active_window"].clone();
        }
        Err(err_msg) => {
            payload["observe_after_ok"] = json!(false);
            payload["observe_after_error"] = json!(err_msg);
        }
    }
}

fn map_norm1000_point(x: f64, y: f64, zoom: Option<CoordMapper>) -> Result<(f64, f64), Error> {
    if !x.is_finite() || !y.is_finite() || !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y)
    {
        return Err(usage_error(format!(
            "normalized_1000 coordinates ({x}, {y}) must be finite and within [0, 1000]"
        )));
    }
    if let Some(view) = zoom {
        let (px, py) = view
            .norm1000_to_physical(x, y)
            .map_err(|e| usage_error(e.to_string()))?;
        Ok((f64::from(px), f64::from(py)))
    } else {
        Ok((x, y))
    }
}

fn translate_actions_to_device_steps(
    actions: &[CliAction],
    zoom: Option<CoordMapper>,
) -> Result<Vec<divekit_devices::ActionStep>, Error> {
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
                steps.push(divekit_devices::ActionStep::Click {
                    x: mx,
                    y: my,
                    button: parse_mouse_button_opt(button.as_deref())?,
                    count: count.unwrap_or(1).max(1),
                    modifiers: Vec::new(),
                });
            }
            CliAction::Move { x, y } => {
                let (mx, my) = map_norm1000_point(*x, *y, zoom)?;
                steps.push(divekit_devices::ActionStep::Move { x: mx, y: my });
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
                steps.push(divekit_devices::ActionStep::MouseDown {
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
                steps.push(divekit_devices::ActionStep::MouseUp {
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
                steps.push(divekit_devices::ActionStep::Drag {
                    start_x: sx,
                    start_y: sy,
                    end_x: ex,
                    end_y: ey,
                    button: parse_mouse_button_opt(button.as_deref())?,
                    duration_ms: None,
                    steps: None,
                });
            }
            CliAction::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (mx, my) = map_norm1000_point(*x, *y, zoom)?;
                steps.push(divekit_devices::ActionStep::Scroll {
                    x: Some(mx),
                    y: Some(my),
                    delta_x: delta_x.unwrap_or(0.0),
                    delta_y: delta_y.unwrap_or(0.0),
                });
            }
            CliAction::ConfirmPaste { paste, consumed } => {
                steps.push(divekit_devices::ActionStep::ConfirmPaste { paste: paste.clone(), consumed: *consumed });
            }
            CliAction::Type { text, submit, .. } => {
                steps.push(divekit_devices::ActionStep::Type {
                    text: text.clone(),
                    submit: *submit,
                });
            }
            CliAction::Key { key, keys } => {
                let tokens = parse_key_chord_tokens(key.as_deref(), keys.as_deref())?;
                steps.push(divekit_devices::ActionStep::Key { keys: tokens });
            }
            CliAction::HoldKey { key, duration_ms } => {
                steps.push(divekit_devices::ActionStep::HoldKey {
                    key: key.clone(),
                    duration_ms: *duration_ms,
                });
            }
            CliAction::Wait { duration_ms } => {
                steps.push(divekit_devices::ActionStep::Wait {
                    duration_ms: *duration_ms,
                });
            }
            CliAction::ReleaseAll => {
                steps.push(divekit_devices::ActionStep::ReleaseAll);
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

fn device_action_budget(steps: &[divekit_devices::ActionStep]) -> Duration {
    use divekit_devices::ActionStep::*;
    // Same wire budget as the native IPC transport: envelope overhead, per-step
    // dispatch and explicit input durations. Only act uses this extended deadline.
    steps
        .iter()
        .fold(Duration::from_secs(5), |total, step| {
            let ms = match step {
                Wait { duration_ms }
                | HoldKey { duration_ms, .. }
                | LongPress { duration_ms, .. }
                | Drag {
                    duration_ms: Some(duration_ms),
                    ..
                } => *duration_ms,
                _ => 0,
            };
            total
                .saturating_add(Duration::from_millis(400))
                .saturating_add(Duration::from_millis(ms))
        })
        .max(divekit_devices::DEVICE_IPC_TIMEOUT)
}

pub(crate) async fn execute_device_runtime_act(
    target_id: &str,
    actions: &[CliAction],
    state: &CliTargetState,
    args: &ActArgs,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
) -> Result<Value, Error> {
    let (active_zoom, frame_ref) = if args.zoom_relative {
        let Some(last) = state.last_zoom.as_ref() else {
            return Err(usage_error(
                "--zoom-relative requires a prior `observe --zoom` on this target",
            ));
        };
        let canonical_target = divekit_devices::canonicalize_target_key(target_id);
        let canonical_last = divekit_devices::canonicalize_target_key(&last.target_id);
        if canonical_last != canonical_target {
            return Err(usage_error(format!(
                "--zoom-relative zoom context belongs to '{}', not '{target_id}'",
                last.target_id
            )));
        }
        let frame = last
            .device_frame
            .as_ref()
            .ok_or_else(|| usage_error("--zoom-relative requires a fresh device runtime observe --zoom"))?;
        let (width, height) = frame.transform.delivered_px;
        let view = CoordMapper::new(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            last.roi,
            (last.image_width, last.image_height),
            None,
        )
        .map_err(|e| usage_error(e.to_string()))?;
        (Some(view), Some(frame.clone()))
    } else {
        (None, None)
    };
    let steps = translate_actions_to_device_steps(actions, active_zoom)?;

    // Use an untrusted (non-host-token) DeviceIpcClient so server-side Human ManualLock
    // and EmergencyStop invariants are enforced strictly by DeviceRuntime.
    let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "service_unavailable",
            format!(
                "Resident DeviceRuntime is not running for target '{target_id}'; start it with `kikidive daemon start --json`"
            ),
            true,
        )));
    };
    let snap = client
        .snapshot(divekit_devices::CatalogScope::default())
        .await
        .map_err(|err| map_device_ipc_error(target_id, err))?;
    let rec_opt = if is_phone_target_id(target_id) {
        find_device_runtime_phone(&snap.records, target_id)
    } else {
        find_device_runtime_target(&snap.records, target_id)
    };
    let Some(rec) = rec_opt else {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_not_found",
            format!(
                "Target '{target_id}' is not registered or online in DeviceRuntime (selected target remains frozen)"
            ),
            true,
        )));
    };
    if !device_record_is_online(rec) {
        return Err(Box::new(CodedError::with_detail(
            ExitStatusCode::Unavailable,
            "target_offline",
            format!(
                "Target '{}' is offline (selected target remains frozen)",
                rec.key
            ),
            true,
        )));
    }
    if rec.control.holder == divekit_devices::ControlHolder::Human
        && rec.control.kind == divekit_devices::ControlKind::ManualLock
    {
        return Err(takeover_error(format!(
            "Human ManualLock is active on target '{}'",
            rec.key
        )));
    }
    if rec.control.holder == divekit_devices::ControlHolder::Human
        && !rec.control.policy.last_actor_wins
        && !args.override_takeover
    {
        return Err(takeover_error(format!(
            "Human Takeover is active on target '{}'",
            rec.key
        )));
    }

    let canonical = rec.key.clone();
    let binding = if let Some(frame) = &frame_ref {
        if frame.binding.key != canonical {
            return Err(usage_error("zoom frame target changed; observe again"));
        }
        frame.binding.clone()
    } else if let Some(geom) = rec.geometry.as_ref() {
        divekit_devices::Binding {
            runtime_instance: snap.runtime_instance,
            key: canonical.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: geom.rev,
        }
    } else {
        let frame = client
            .observe(
                &canonical,
                divekit_devices::ObserveOptions {
                    passive: true,
                    encoding: divekit_devices::FrameEncoding::Png,
                    ..divekit_devices::ObserveOptions::default()
                },
            )
            .await
            .map_err(|err| map_device_ipc_error(&canonical, err))?;
        frame.frame_ref.binding
    };

    let owner_id = format!("kikidive-cli-{}", Uuid::new_v4());
    // Independent atomic CLI action delegates transient lease lifecycle to DeviceRuntime
    // (`lease_id: None`) so a crashed CLI process never leaks an orphaned explicit lease (D3).
    let mut envelope = if let Some(frame_ref) = frame_ref {
        crate::surfaces::action_envelope_for_frame(frame_ref, rec.control.epoch, owner_id, steps)
    } else {
        crate::surfaces::action_envelope_for_binding(
            binding,
            rec.control.epoch,
            owner_id,
            "cli-act",
            steps,
        )
    };
    envelope.coordinate_mode = if active_zoom.is_some() {
        divekit_devices::CoordinateMode::ImagePixels
    } else {
        divekit_devices::CoordinateMode::Normalized1000
    };
    envelope.override_human_takeover = args.override_takeover.then_some(true);
    let client = client.with_timeout(device_action_budget(&envelope.steps));
    if rec.kind != divekit_devices::DeviceKind::AndroidPhone {
        let receipt = client.act(envelope).await.map_err(|err| map_device_ipc_error(&canonical, err))?;
        return device_action_summary(&canonical, receipt);
    }
    let mut receipt = crate::surfaces::phone::PhoneRuntimeHandle::Ipc(Arc::new(client))
        .dispatch_agent_action(envelope, CancellationToken::new()).await
        .map_err(|err| map_device_ipc_error(&canonical, err))?;
    let paste = receipt.paste.take();
    if let Some(reference) = &paste
        && receipt.delivery_status == divekit_devices::DeliveryStatus::Unknown
        && let Some(message) = &mut receipt.error_message
    {
        message.push_str(&format!("; paste={}", json!(reference)));
    }
    let mut summary = device_action_summary(&canonical, receipt)?;
    if let Some(reference) = paste {
        summary["paste"] = json!(reference);
    }
    Ok(summary)
}

fn device_action_summary(canonical: &str, receipt: divekit_devices::ActionReceipt) -> Result<Value, Error> {
    let call_id = &receipt.call_id;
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
            _ => ("device_act_failed", ExitStatusCode::Runtime),
        }
    };

    if receipt.cleanup_unconfirmed.is_some() {
        return Ok(json!({
            "ok": false,
            "target": canonical,
            "call_id": receipt.call_id,
            "executed": receipt.completed_steps,
            "accepted": receipt.delivery_status == divekit_devices::DeliveryStatus::Accepted,
            "delivery_status": receipt.delivery_status,
            "outcome": receipt.outcome,
            "source": "device_runtime",
            "first_unknown_step": receipt.first_unknown_step,
            "error": receipt.error_code.as_deref().unwrap_or("cleanup_unconfirmed"),
            "error_message": receipt.error_message,
            "cleanup_unconfirmed": receipt.cleanup_unconfirmed,
        }));
    }
    match receipt.delivery_status {
        divekit_devices::DeliveryStatus::NotDispatched => {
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
        divekit_devices::DeliveryStatus::Unknown => {
            let raw_code = receipt.error_code.as_deref().unwrap_or("delivery_unknown");
            let (code, exit) = static_act_code(raw_code);
            let msg = receipt.error_message.unwrap_or_else(|| receipt.outcome.clone());
            let detail = format!(
                "{raw_code}: {msg} (call_id={call_id}, completed_steps={})",
                receipt.completed_steps
            );
            Err(Box::new(CodedError::with_detail(exit, code, detail, true)))
        }
        divekit_devices::DeliveryStatus::Accepted
        | divekit_devices::DeliveryStatus::ExecutedWithEvidence => {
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
                "accepted": receipt.delivery_status == divekit_devices::DeliveryStatus::Accepted,
                "delivery_status": receipt.delivery_status,
                "outcome": receipt.outcome,
                "source": "device_runtime",
            }))
        }
    }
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
    // F5: In strict background mode, allow non-injecting batches (e.g. pure `Wait` steps)
    // while continuing to block foreground mouse/keyboard/clipboard injection.
    let has_foreground_injection = actions
        .iter()
        .any(|a| !matches!(a, CliAction::Wait { .. }));
    if snapshot.coexistence.operation_mode == OperationMode::BackgroundStrict
        && has_foreground_injection
    {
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
    match divekit_desktop::desktop::focus::pick_focus_window(&candidates, query) {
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
    let ep = kiki_dive_runtime::daemon::default_ipc_endpoint();
    run_windows_with_config(action, &ep, None, json_output, || async { Ok(()) }).await
}

pub async fn run_windows_with_config<F, Fut>(
    action: WindowsAction,
    ipc_endpoint: &Path,
    explicit_config: Option<&Path>,
    json_output: bool,
    ensure_local_resident: F,
) -> Result<(), Error>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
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
            // D1: Route window focus through resident `DeviceRuntime::window_action` so
            // Local Human ManualLock and EmergencyStop are never bypassed by bare Win32 calls.
            ensure_local_resident().await?;
            let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await else {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "service_unavailable",
                    "Resident DeviceRuntime is not running; start it with `kikidive daemon start --json` to focus windows",
                    true,
                )));
            };
            let focused = client
                .window_action(
                    Some(DEFAULT_TARGET_ID.to_owned()),
                    "focus",
                    target.hwnd.clone(),
                )
                .await
                .map_err(|err| map_device_ipc_error(DEFAULT_TARGET_ID, err))?;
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
                let config_dir = resolve_config_dir_for(explicit_config)?;
                let (scope_key, legacy_fnv_key, is_default_scope) =
                    resolve_cli_scope_keys(explicit_config);
                let state_path = cli_state_path_for_scope(&config_dir, &scope_key);
                let mut state = load_cli_state_for_scope(
                    &config_dir,
                    &scope_key,
                    Some(&legacy_fnv_key),
                    is_default_scope,
                )?;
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
            // D1: Route window restore through resident `DeviceRuntime::window_action` so
            // Local Human ManualLock and EmergencyStop are never bypassed.
            ensure_local_resident().await?;
            let Some(client) = connect_active_device_ipc(ipc_endpoint, explicit_config).await else {
                return Err(Box::new(CodedError::with_detail(
                    ExitStatusCode::Unavailable,
                    "service_unavailable",
                    "Resident DeviceRuntime is not running; start it with `kikidive daemon start --json` to restore windows",
                    true,
                )));
            };
            let request_accepted = client
                .window_action(
                    Some(DEFAULT_TARGET_ID.to_owned()),
                    "restore",
                    target.hwnd.clone(),
                )
                .await
                .map_err(|err| map_device_ipc_error(DEFAULT_TARGET_ID, err))?;
            let restored = request_accepted;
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
                let config_dir = resolve_config_dir_for(explicit_config)?;
                let (scope_key, legacy_fnv_key, is_default_scope) =
                    resolve_cli_scope_keys(explicit_config);
                let state_path = cli_state_path_for_scope(&config_dir, &scope_key);
                let mut state = load_cli_state_for_scope(
                    &config_dir,
                    &scope_key,
                    Some(&legacy_fnv_key),
                    is_default_scope,
                )?;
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
    fn device_ipc_errors_identify_any_target_without_a_phone_prefix() {
        use divekit_devices::DeviceError;
        for target in ["v42:abc:desktop", "uu-device:123", "pve:lab:42", "vnc:host:5900", "phone:test"] {
            let missing = map_device_ipc_error(target, DeviceError::TargetNotFound { target: target.into() });
            assert_eq!(missing.to_string(), format!("Target '{target}' not found in DeviceRuntime"));
            assert_eq!(missing.downcast_ref::<CodedError>().unwrap().code, "target_not_found");
            let unavailable = map_device_ipc_error(target, DeviceError::TargetUnavailable {
                target: target.into(),
                reason: "offline".into(),
            });
            assert_eq!(unavailable.to_string(), format!("Target '{target}' is unavailable: offline"));
            assert_eq!(unavailable.downcast_ref::<CodedError>().unwrap().code, "target_offline");
        }
    }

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
            last_zoom: Some(LastZoomContext {
                device_frame: None,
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

        let too_many: Vec<Value> = (0..=MAX_CLI_BATCH_ACTIONS)
            .map(|_| json!({"kind": "wait", "durationMs": 10}))
            .collect();
        assert!(parse_actions_spec(&Value::Array(too_many).to_string()).is_err());
        assert!(parse_actions_spec("[]").is_err());
    }

    #[test]
    fn device_steps_keep_scroll_anchors_and_delegate_drag_interpolation() {
        use divekit_devices::ActionStep;
        let actions = parse_actions_spec(
            r#"[{"kind":"scroll","x":0,"y":1000,"deltaY":-3},
                {"kind":"scroll","deltaX":2},
                {"kind":"drag","startX":5,"startY":6,"endX":10,"endY":12}]"#,
        )
        .expect("parse CLI actions");
        let steps = translate_actions_to_device_steps(&actions, None).expect("device steps");
        assert!(matches!(
            steps.as_slice(),
            [
                ActionStep::Scroll { x: Some(0.0), y: Some(1000.0), delta_y: -3.0, .. },
                ActionStep::Scroll { x: Some(500.0), y: Some(500.0), delta_x: 2.0, .. },
                ActionStep::Drag { steps: None, duration_ms: None, .. },
            ]
        ));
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
            status: divekit_contract::AxStatus::Ok,
            nodes: vec![divekit_contract::AxNodeSummary {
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
                device_frame: None,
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
                divekit_contract::StepReceipt {
                    index: 0,
                    outcome: StepOutcome::Planned,
                    receipt: None,
                    code: None,
                    detail: None,
                },
                divekit_contract::StepReceipt {
                    index: 1,
                    outcome: StepOutcome::Planned,
                    receipt: None,
                    code: None,
                    detail: None,
                },
            ],
            cleanup: divekit_contract::BatchCleanup::default(),
            held: divekit_contract::HeldInputs::default(),
        };
        let planned_json = verify_batch_receipt(&planned_receipt).expect("planned receipt");
        assert_eq!(planned_json["executed"], 0);
        assert_eq!(planned_json["planned"], 2);
        assert_eq!(planned_json["dry_run"], true);

        let executed_receipt = BatchReceipt {
            source_observation_id: 8,
            items: vec![divekit_contract::StepReceipt {
                index: 0,
                outcome: StepOutcome::Executed,
                receipt: None,
                code: None,
                detail: None,
            }],
            cleanup: divekit_contract::BatchCleanup::default(),
            held: divekit_contract::HeldInputs::default(),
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
        use divekit_devices::{
            ActionStep, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
            CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
            DeviceAdapter, DeviceError, DeviceKind, FrameEncoding, FrameTransform,
            ObserveOptions, TargetGeometry, TargetOrigin, TargetPresence, TargetRecord,
            WriteFence, canonical_domains_for_target, now_unix_ms,
        };
        use futures::future::BoxFuture;

        struct MockPhoneAdapter {
            online: Arc<AtomicBool>,
            fail_cleanup: Arc<AtomicBool>,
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
                        accessibility: Default::default(),
                        crop_applied: None,
                        remote: None,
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
                    for (index, step) in batch.into_iter().enumerate() {
                        if let ActionStep::Wait { duration_ms } = &step {
                            tokio::time::sleep(Duration::from_millis(*duration_ms)).await;
                        }
                        recorded.lock().unwrap().push(step);
                        if index == 1 && count == 2 {
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: 1, first_unknown_step: 1,
                                error_code: "delivery_unknown".into(), error_message: "lost phone ack".into(),
                            };
                        }
                    }
                    AdapterStepOutcome::Executed {
                        completed_steps: count,
                    }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async move {
                    if self.fail_cleanup.load(Ordering::SeqCst) {
                        return Err(DeviceError::AdapterFailure { message: "release rejected".into() });
                    }
                    Ok(())
                })
            }
        }

        let fail_cleanup = Arc::new(AtomicBool::new(false));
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
        let (server, mounted) = crate::resident_daemon::startup_tests::isolated_devices(tmp.path(), &main_pipe).await;
        let runtime = mounted.host().runtime().unwrap().clone();
        runtime.register_adapter(Arc::new(MockPhoneAdapter {
            online: online_flag.clone(),
            fail_cleanup: fail_cleanup.clone(),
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
            mounted,
        )
        .await
        .expect("spawn resident + device ipc servers");

        // 1. Live untrusted DeviceIpc client sees phone:ux04-mock-999 and is rejected on human takeover
        let client = connect_active_device_ipc(&main_pipe, None)
            .await
            .expect("connect to live DeviceIpcServer via DaemonServer status");
        let snap = client
            .snapshot(divekit_devices::CatalogScope::default())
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
                    divekit_devices::ActorOrigin::Human,
                    divekit_devices::ControlKind::ManualLock,
                    "untrusted-caller",
                    None,
                )
                .await
                .is_err(),
            "untrusted client without host_token must still be rejected"
        );

        // 2. Trusted CLI IPC path (`connect_trusted_device_ipc`) turns Human Takeover ON via real IPC write boundary
        let trusted_client = connect_trusted_device_ipc(&main_pipe, None)
            .await
            .expect("connect trusted DeviceIpcClient using device-ipc.runtime.json host_token");
        assert!(trusted_client.has_host_token());
        trusted_client
            .takeover(
                "phone:ux04-mock-999",
                divekit_devices::ActorOrigin::Human,
                divekit_devices::ControlKind::ManualLock,
                "kikidive-cli",
                Some("ux04 test".into()),
            )
            .await
            .expect("trusted CLI takeover on via real DeviceIpcServer");
        let snap_locked = client
            .snapshot(divekit_devices::CatalogScope::default())
            .await
            .expect("locked snapshot");
        let rec_locked = find_device_runtime_phone(&snap_locked.records, "phone:ux04-mock-999")
            .expect("read locked phone");
        assert_eq!(rec_locked.control.holder, divekit_devices::ControlHolder::Human);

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
        let blocked_act = execute_device_runtime_act(
            "phone:ux04-mock-999",
            &click_action,
            &cli_state,
            &act_args,
            &main_pipe,
            None,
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
                divekit_devices::ActorOrigin::Human,
                Some("kikidive-cli".into()),
                Some("ux04 release".into()),
            )
            .await
            .expect("trusted CLI takeover off via real DeviceIpcServer");
        let snap_free = client
            .snapshot(divekit_devices::CatalogScope::default())
            .await
            .expect("free snapshot");
        let rec_free = find_device_runtime_phone(&snap_free.records, "phone:ux04-mock-999")
            .expect("read free phone");
        assert_eq!(rec_free.control.holder, divekit_devices::ControlHolder::Free);

        let act_res = execute_device_runtime_act(
            "phone:ux04-mock-999",
            &click_action,
            &cli_state,
            &act_args,
            &main_pipe,
            None,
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

        let text = parse_actions_spec(r#"[{"kind":"type","text":"编辑器"}]"#).unwrap();
        let sent = execute_device_runtime_act("phone:ux04-mock-999", &text, &cli_state, &act_args, &main_pipe, Some(&cfg_path)).await.unwrap();
        assert!(sent.get("paste").is_none(), "a Type without a pending clipboard snapshot has no restore ticket");

        let mut batch = vec![CliAction::Wait { duration_ms: 50 }; 127];
        batch.extend_from_slice(&click_action);
        let summary = execute_device_runtime_act("phone:ux04-mock-999", &batch, &cli_state, &act_args, &main_pipe, Some(&cfg_path)).await.unwrap();
        assert_eq!(summary["executed"], 128);
        assert!(matches!(received_steps.lock().unwrap().last(), Some(ActionStep::Click { .. })));
        for (count, delivery) in [(1, "accepted"), (2, "unknown")] {
            let start = received_steps.lock().unwrap().len();
            fail_cleanup.store(true, Ordering::SeqCst);
            let actions = vec![click_action[0].clone(); count];
            let summary = execute_device_runtime_act("phone:ux04-mock-999", &actions, &cli_state, &act_args, &main_pipe, Some(&cfg_path)).await.unwrap();
            assert_eq!(received_steps.lock().unwrap().len(), start + count);
            assert_eq!(summary["delivery_status"], delivery);
            let text = cleanup_diagnostic(&summary).unwrap();
            assert!(text.contains("completed_steps=1") && text.contains("release rejected"));
            if count == 2 { assert!(text.contains("lost phone ack")); }
            fail_cleanup.store(false, Ordering::SeqCst);
            runtime.retry_release_inputs("phone:ux04-mock-999").await.unwrap();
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
            None,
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
            None,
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
            None,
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
            None,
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
            None,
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
            .snapshot(divekit_devices::CatalogScope::default())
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
            None,
        )
        .await
        .expect_err("offline phone observe must fail with target_offline");
        let coded = offline_err
            .downcast_ref::<CodedError>()
            .expect("CodedError");
        assert_eq!(coded.code, "target_offline");
        assert_eq!(coded.exit, ExitStatusCode::Unavailable);

        server.cancellation_token().cancel();
        ipc_task.await.unwrap().unwrap();
    }

    #[test]
    fn gate_purge_cli_batch_actions_allows_up_to_128() {
        assert_eq!(MAX_CLI_BATCH_ACTIONS, 128);
        let batch_64: Vec<CliAction> = (0..64)
            .map(|_| CliAction::Wait { duration_ms: 1 })
            .collect();
        validate_action_batch(&batch_64).expect("64 actions must pass");

        let batch_128: Vec<CliAction> = (0..128)
            .map(|_| CliAction::Wait { duration_ms: 1 })
            .collect();
        validate_action_batch(&batch_128).expect("128 actions must pass");

        let batch_129: Vec<CliAction> = (0..129)
            .map(|_| CliAction::Wait { duration_ms: 1 })
            .collect();
        assert!(
            validate_action_batch(&batch_129).is_err(),
            "129 actions must fail over MAX_CLI_BATCH_ACTIONS=128"
        );
    }

    #[test]
    fn r3_03_observe_after_write_failure_preserves_executed_action_summary() {
        let exec_summary = json!({
            "ok": true,
            "source": "device_runtime",
            "executed": 2,
            "completed_steps": 2,
            "target": "phone:demo-01"
        });
        let mut payload = build_act_payload("phone:demo-01", 2, false, &exec_summary);

        // Simulate post-action screenshot write failure (e.g. unwritable `--out` path).
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_as_file = tmp.path().join("cannot_write_dir_as_png");
        std::fs::create_dir_all(&dir_as_file).expect("mkdir");
        let write_err = std::fs::write(&dir_as_file, b"png-bytes")
            .expect_err("writing a directory path as file must fail");

        attach_observe_after_result(
            &mut payload,
            Err(format!(
                "failed to write screenshot '{}': {write_err}",
                dir_as_file.display()
            )),
        );

        assert_eq!(payload["ok"], true);
        assert_eq!(payload["executed"], 2);
        assert_eq!(payload["execution"]["executed"], 2);
        assert_eq!(payload["observe_after_ok"], false);
        assert!(
            payload["observe_after_error"]
                .as_str()
                .is_some_and(|s| s.contains("failed to write screenshot")),
            "observe_after_error must preserve failure detail without discarding executed summary: {payload}"
        );
        assert!(payload.get("screenshot_path").is_none());
    }

    #[test]
    fn d2_scope_key_isolates_last_zoom_across_workspaces() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let scope_a = scope_hash_key("C:/Workspaces/project-alpha");
        let scope_b = scope_hash_key("C:/Workspaces/project-beta");
        assert_ne!(scope_a, scope_b);

        let path_a = cli_state_path_for_scope(tmp.path(), &scope_a);
        let path_b = cli_state_path_for_scope(tmp.path(), &scope_b);
        assert_ne!(path_a, path_b);

        let state_a = CliTargetState {
            selected_target: "phone:alpha-01".to_owned(),
            last_zoom: Some(LastZoomContext {
                device_frame: None,
                target_id: "phone:alpha-01".to_owned(),
                source_bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 2000,
                },
                roi: Rect {
                    x: 100,
                    y: 400,
                    width: 300,
                    height: 800,
                },
                image_width: 300,
                image_height: 800,
                zoom: ZoomRect {
                    x: 100.0,
                    y: 200.0,
                    width: 300.0,
                    height: 400.0,
                },
            }),
        };
        save_cli_state(&path_a, &state_a).expect("save scope A");

        let state_b = CliTargetState {
            selected_target: "local:desktop".to_owned(),
            last_zoom: None,
        };
        save_cli_state(&path_b, &state_b).expect("save scope B");

        let loaded_a = load_cli_state(&path_a).expect("load scope A");
        let loaded_b = load_cli_state(&path_b).expect("load scope B");
        assert_eq!(loaded_a.selected_target, "phone:alpha-01");
        assert!(loaded_a.last_zoom.is_some());
        assert_eq!(loaded_b.selected_target, "local:desktop");
        assert!(
            loaded_b.last_zoom.is_none(),
            "workspace B must never inherit workspace A's last_zoom"
        );
    }

    #[test]
    fn r7_02_legacy_target_migration_and_config_scope_isolation() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Write legacy `run/cli-target.json` with a pinned phone target AND an old zoom crop.
        let legacy_path = cli_state_path_in(dir.path());
        save_cli_state(
            &legacy_path,
            &CliTargetState {
                selected_target: "phone:legacy-a".to_owned(),
                last_zoom: Some(LastZoomContext {
                    device_frame: None,
                    target_id: "phone:legacy-a".to_owned(),
                    source_bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 1000,
                        height: 2000,
                    },
                    roi: Rect {
                        x: 100,
                        y: 100,
                        width: 400,
                        height: 400,
                    },
                    image_width: 400,
                    image_height: 400,
                    zoom: ZoomRect {
                        x: 100.0,
                        y: 100.0,
                        width: 400.0,
                        height: 400.0,
                    },
                }),
            },
        )
        .expect("save legacy cli-target.json");

        // 1. Default scope migrates ONLY `selected_target` (never copying old `last_zoom`).
        let migrated =
            load_cli_state_for_scope(dir.path(), "scope-fresh-default", None, true).expect("load");
        assert_eq!(migrated.selected_target, "phone:legacy-a");
        assert!(migrated.last_zoom.is_none());

        // 2. Non-default scope does NOT inherit legacy target.
        let isolated =
            load_cli_state_for_scope(dir.path(), "scope-other-ws", None, false).expect("load");
        assert_eq!(isolated.selected_target, DEFAULT_TARGET_ID);

        // 3. Explicit `--config A.toml` vs `--config B.toml` in the SAME directory produce
        //    distinct scope keys so their target/zoom states never collide (R7-03).
        let cfg_a = dir.path().join("A.toml");
        let cfg_b = dir.path().join("B.toml");
        let (key_a, _, default_a) = resolve_cli_scope_keys(Some(&cfg_a));
        let (key_b, _, default_b) = resolve_cli_scope_keys(Some(&cfg_b));
        assert!(!default_a && !default_b);
        assert_ne!(
            key_a, key_b,
            "same-dir explicit --config A.toml and B.toml must derive distinct scope keys"
        );
    }

    #[test]
    fn w3c_wait_budget_and_cleanup_keep_the_dispatched_prefix() {
        use divekit_devices::{ActionStep, DeliveryStatus::*};
        let waits = vec![ActionStep::Wait { duration_ms: 50 }; 128];
        assert_eq!(device_action_budget(&waits), Duration::from_millis(62_600));
        assert!(device_action_budget(&[ActionStep::Wait { duration_ms: 60_000 }]) > Duration::from_secs(60));
        for (status, code) in [
            (Accepted, None),
            (Unknown, Some("delivery_unknown")),
            (Accepted, Some("adapter_failure")),
        ] {
            let receipt = divekit_devices::ActionReceipt {
                call_id: "prefix-42".into(),
                paste: None,
                delivery_status: status,
                outcome: "prefix sent".into(),
                completed_steps: 2,
                first_unknown_step: (status == Unknown).then_some(2),
                error_code: code.map(str::to_owned),
                error_message: code.map(|_| "third step lost".into()),
                evidence_ref: None,
                deduplicated: false,
                observe_after_error: None,
                cleanup_unconfirmed: Some("release timed out".into()),
            };
            let summary = device_action_summary("phone:demo", receipt).unwrap();
            let payload = build_act_payload("phone:demo", 3, false, &summary);
            assert_eq!(payload["ok"], false);
            assert_eq!(payload["execution"]["delivery_status"], json!(status));
            assert_eq!(payload["executed"], 2);
            assert_eq!(payload["error"], code.unwrap_or("cleanup_unconfirmed"));
            assert_eq!(payload["cleanup_unconfirmed"], "release timed out");
            let text = cleanup_diagnostic(&summary).unwrap();
            assert!(
                text.contains("completed_steps=2") && text.contains("prefix-42") && text.contains("release timed out")
            );
            if let Some(code) = code {
                assert!(text.contains(code) && text.contains("third step lost"));
            }
        }
    }

    #[test]
    fn r3_03_build_act_payload_surfaces_cleanup_unconfirmed() {
        let exec_summary = json!({
            "ok": false,
            "target": "phone:demo",
            "executed": 2,
            "error": "cleanup_unconfirmed",
            "cleanup_unconfirmed": "release_all timed out on adb transport",
        });
        let payload = build_act_payload("phone:demo", 2, false, &exec_summary);
        assert_eq!(payload["ok"].as_bool(), Some(false));
        assert_eq!(payload["error"].as_str(), Some("cleanup_unconfirmed"));
        assert_eq!(
            payload["cleanup_unconfirmed"].as_str(),
            Some("release_all timed out on adb transport")
        );
        assert_eq!(payload["execution"]["executed"].as_u64(), Some(2));
    }
}
