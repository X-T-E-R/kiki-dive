//! Native `uuyc-cli` thin probe and device lifecycle wrapper.
//!
//! Mapped from `crates/cua-targets/src/uu_remote.rs:1550-2186` and
//! `kiki-uu-remote/lib/uuyc-cli.mjs:29-475`.
//!
//! Hard safety invariant: `device disconnect` is NEVER invoked without a
//! validated, non-empty, non-`-`-prefixed, control-character-free positional
//! `device_id`, because omitting `device_id` disconnects ALL active sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{RemoteDriverError, redact_diagnostic_text};

/// Maximum captured stdout bytes from `uuyc-cli` (8 MiB).
pub const MAX_CLI_STDOUT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum captured stderr bytes from `uuyc-cli` (256 KiB).
pub const MAX_CLI_STDERR_BYTES: usize = 256 * 1024;
/// Maximum time to wait for a killed CLI child to be reaped.
pub const CLI_KILL_WAIT: Duration = Duration::from_secs(2);
/// Default timeout for `device list` / `device status` queries.
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(6);
/// Default timeout for `device connect`.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Default timeout for `device disconnect`.
pub const DEFAULT_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Configurable timeout policy and discovery options for `uuyc-cli`.
///
/// `Duration::ZERO` disables the per-command timeout (waits until the child
/// exits or the cancellation token fires) instead of being clamped to 1 ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UuycCliConfig {
    pub query_timeout: Duration,
    pub connect_timeout: Duration,
    pub disconnect_timeout: Duration,
    /// Whether `discover_uuyc_cli_with_config` may probe Windows registry keys
    /// (runs `reg.exe` with `CREATE_NO_WINDOW` lazily once and caches the result).
    pub probe_windows_registry: bool,
}

impl Default for UuycCliConfig {
    fn default() -> Self {
        Self {
            query_timeout: DEFAULT_QUERY_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            disconnect_timeout: DEFAULT_DISCONNECT_TIMEOUT,
            probe_windows_registry: true,
        }
    }
}

/// Strips a leading UTF-8 BOM (`\u{FEFF}`) if present.
#[must_use]
pub fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Validates a `uuyc-cli` device ID.
///
/// Rejects empty/whitespace values, leading `-` (argument injection such as
/// `--all`), and any ASCII or Unicode control character.
pub fn validate_uuyc_device_id(device_id: &str) -> Result<String, RemoteDriverError> {
    // Check control characters on the ORIGINAL input before trimming so trailing
    // `\r`/`\n`/`\0` injection can never be silently absorbed by `trim()`.
    if device_id.chars().any(char::is_control) {
        return Err(RemoteDriverError::InvalidArguments(
            "invalid uuyc device_id: control characters are not permitted".to_owned(),
        ));
    }
    let trimmed = device_id.trim();
    if trimmed.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "uuyc-cli requires a non-empty device_id".to_owned(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "invalid uuyc device_id '{trimmed}': cannot start with '-'"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Parses JSON output from `uuyc-cli`, stripping any leading UTF-8 BOM or
/// diagnostic banner lines before the first `[` or `{`.
pub fn parse_uuyc_json_output(stdout: &str) -> Result<Value, RemoteDriverError> {
    let cleaned = strip_utf8_bom(stdout).trim();
    if cleaned.is_empty() {
        return Err(RemoteDriverError::Protocol(
            "uuyc-cli returned empty stdout when JSON was expected".to_owned(),
        ));
    }
    if let Ok(val) = serde_json::from_str::<Value>(cleaned) {
        return Ok(val);
    }
    if let Some(idx) = cleaned.find(['[', '{'])
        && idx > 0
        && let Ok(val) = serde_json::from_str::<Value>(&cleaned[idx..])
    {
        return Ok(val);
    }
    Err(RemoteDriverError::Protocol(
        "uuyc-cli output did not contain valid JSON".to_owned(),
    ))
}

/// Result of locating the native `uuyc-cli` binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuycCliDiscovery {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub source: String,
}

/// One paired device returned by `uuyc-cli device list --json` / `device status --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuycDeviceRecord {
    pub device_id: String,
    pub name: String,
    pub online: bool,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

/// Raw CLI output returned by [`UuycCliExecutor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UuycCommandOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl UuycCommandOutput {
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.status_code == Some(0)
    }
}

/// Testable command execution boundary for `uuyc-cli` using argument arrays.
pub trait UuycCliExecutor: Send + Sync {
    fn run_uuyc<'a>(
        &'a self,
        cli_path: &'a Path,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>>;
}

/// Real `uuyc-cli` process executor using `tokio::process::Command::arg` arrays
/// and `CREATE_NO_WINDOW` on Windows so no console flashes.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemUuycCliExecutor;

impl UuycCliExecutor for SystemUuycCliExecutor {
    fn run_uuyc<'a>(
        &'a self,
        cli_path: &'a Path,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, RemoteDriverError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(RemoteDriverError::Cancelled {
                    operation: "uuyc-cli".to_owned(),
                });
            }
            let mut cmd = Command::new(cli_path);
            for arg in args {
                cmd.arg(arg);
            }
            // Only the CLI process itself is terminated on timeout/cancel; any
            // GameViewer client it spawned belongs to the user.
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            cmd.creation_flags(crate::CREATE_NO_WINDOW);

            let mut child = cmd.spawn().map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => {
                    RemoteDriverError::NotFound(cli_path.display().to_string())
                }
                _ => RemoteDriverError::Transport(format!(
                    "failed to spawn {}: {err}",
                    cli_path.display()
                )),
            })?;

            let mut stdout_pipe = child.stdout.take();
            let mut stderr_pipe = child.stderr.take();

            let read_stdout = async move {
                let mut buf = Vec::new();
                if let Some(mut pipe) = stdout_pipe.take() {
                    let mut limited = (&mut pipe).take((MAX_CLI_STDOUT_BYTES + 1) as u64);
                    if let Err(err) = limited.read_to_end(&mut buf).await {
                        tracing::debug!(error = %err, "uuyc-cli stdout read ended early");
                    }
                }
                buf
            };
            let read_stderr = async move {
                let mut buf = Vec::new();
                if let Some(mut pipe) = stderr_pipe.take() {
                    let mut limited = (&mut pipe).take(MAX_CLI_STDERR_BYTES as u64);
                    if let Err(err) = limited.read_to_end(&mut buf).await {
                        tracing::debug!(error = %err, "uuyc-cli stderr read ended early");
                    }
                }
                buf
            };

            let run_fut = async {
                let (status, stdout_bytes, stderr_bytes) =
                    tokio::join!(child.wait(), read_stdout, read_stderr);
                let status = status.map_err(|err| {
                    RemoteDriverError::Transport(format!("failed waiting on uuyc-cli: {err}"))
                })?;
                if stdout_bytes.len() > MAX_CLI_STDOUT_BYTES {
                    return Err(RemoteDriverError::Protocol(
                        "uuyc-cli stdout exceeded 8 MiB limit".to_owned(),
                    ));
                }
                Ok(UuycCommandOutput {
                    status_code: status.code(),
                    stdout: strip_utf8_bom(&String::from_utf8_lossy(&stdout_bytes)).to_owned(),
                    stderr: strip_utf8_bom(&String::from_utf8_lossy(&stderr_bytes)).to_owned(),
                })
            };

            // `Duration::ZERO` means "no timeout" (never clamp to 1 ms); only a
            // non-zero duration wraps the child in `tokio::time::timeout`.
            if timeout.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tokio::time::timeout(CLI_KILL_WAIT, child.kill()).await;
                        let _ = tokio::time::timeout(CLI_KILL_WAIT, child.wait()).await;
                        Err(RemoteDriverError::Cancelled {
                            operation: "uuyc-cli".to_owned(),
                        })
                    }
                    res = run_fut => res,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = tokio::time::timeout(CLI_KILL_WAIT, child.kill()).await;
                        let _ = tokio::time::timeout(CLI_KILL_WAIT, child.wait()).await;
                        Err(RemoteDriverError::Cancelled {
                            operation: "uuyc-cli".to_owned(),
                        })
                    }
                    res = tokio::time::timeout(timeout, run_fut) => {
                        match res {
                            Ok(inner) => inner,
                            Err(_) => {
                                let _ = tokio::time::timeout(CLI_KILL_WAIT, child.kill()).await;
                                let _ = tokio::time::timeout(CLI_KILL_WAIT, child.wait()).await;
                                Err(RemoteDriverError::Timeout {
                                    operation: "uuyc-cli".to_owned(),
                                    timeout_ms: timeout.as_millis() as u64,
                                })
                            }
                        }
                    }
                }
            }
        })
    }
}

#[cfg(windows)]
fn query_windows_uuyc_registry_dirs() -> Vec<PathBuf> {
    use std::os::windows::process::CommandExt;

    const KEYS: &[(&str, &str)] = &[
        (r"HKCU\Software\Netease\GameViewer", "instDir"),
        (r"HKLM\SOFTWARE\Netease\GameViewerSetup", "instDir"),
        (r"HKLM\SOFTWARE\Netease\GameViewerSetup", "Path"),
        (r"HKLM\SOFTWARE\WOW6432Node\Netease\GameViewerSetup", "instDir"),
        (r"HKLM\SOFTWARE\WOW6432Node\Netease\GameViewerSetup", "Path"),
    ];
    let mut dirs = Vec::new();
    for &(reg_key, value_name) in KEYS {
        let mut cmd = std::process::Command::new("reg.exe");
        cmd.args(["query", reg_key, "/v", value_name])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let Ok(output) = cmd.output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            let mut parts = trimmed.splitn(3, char::is_whitespace);
            let Some(name) = parts.next() else {
                continue;
            };
            if !name.eq_ignore_ascii_case(value_name) {
                continue;
            }
            let rest = trimmed[name.len()..].trim_start();
            let Some(reg_type) = rest.split_whitespace().next() else {
                continue;
            };
            if !reg_type.to_ascii_uppercase().starts_with("REG_") {
                continue;
            }
            let val = rest[reg_type.len()..].trim().trim_matches('"');
            if !val.is_empty() {
                dirs.push(PathBuf::from(val));
            }
        }
    }
    dirs
}

#[cfg(not(windows))]
fn query_windows_uuyc_registry_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// Lazily probes the Windows registry at most once per process (when enabled by
/// configuration) so repeated discovery calls never re-spawn `reg.exe`.
#[cfg(windows)]
fn cached_windows_uuyc_registry_dirs() -> Vec<PathBuf> {
    static REGISTRY_DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    REGISTRY_DIRS
        .get_or_init(query_windows_uuyc_registry_dirs)
        .clone()
}

#[cfg(not(windows))]
fn cached_windows_uuyc_registry_dirs() -> Vec<PathBuf> {
    Vec::new()
}

fn find_on_path(bin_names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in bin_names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Discovers the native NetEase UU Remote CLI (`uuyc-cli.exe` / `uuyc-cli`) using
/// the same lookup sequence as `uuyc-cli.mjs` with default [`UuycCliConfig`]:
/// 1. Explicit `cli_path`
/// 2. Sibling of explicit `executable_path`
/// 3. Windows Registry (`GameViewer` / `GameViewerSetup`) via `reg.exe` with `CREATE_NO_WINDOW`
///    (lazily cached per process; skipped when `config.probe_windows_registry == false`)
/// 4. Standard installation paths (`Program Files/NetEase/GameViewer/bin` or macOS `/Applications`)
/// 5. `PATH`
#[must_use]
pub fn discover_uuyc_cli(
    explicit_cli_path: Option<&Path>,
    explicit_exe_path: Option<&Path>,
) -> UuycCliDiscovery {
    discover_uuyc_cli_with_config(
        explicit_cli_path,
        explicit_exe_path,
        &UuycCliConfig::default(),
    )
}

/// Same lookup sequence as [`discover_uuyc_cli`] with explicit [`UuycCliConfig`]
/// controlling whether Windows registry probing is allowed.
#[must_use]
pub fn discover_uuyc_cli_with_config(
    explicit_cli_path: Option<&Path>,
    explicit_exe_path: Option<&Path>,
    config: &UuycCliConfig,
) -> UuycCliDiscovery {
    let bin_name = if cfg!(windows) {
        "uuyc-cli.exe"
    } else {
        "uuyc-cli"
    };

    if let Some(cli) = explicit_cli_path.filter(|p| !p.as_os_str().is_empty()) {
        return if cli.is_file() {
            UuycCliDiscovery {
                available: true,
                path: Some(cli.to_path_buf()),
                source: "settings.cliPath".to_owned(),
            }
        } else {
            UuycCliDiscovery {
                available: false,
                path: None,
                source: "settings.cliPath_missing".to_owned(),
            }
        };
    }

    let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Some(exe) = explicit_exe_path.filter(|p| !p.as_os_str().is_empty())
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push((exe_dir.join(bin_name), "executablePath_dir"));
        candidates.push((exe_dir.join("bin").join(bin_name), "executablePath_bin"));
    }

    if cfg!(windows) {
        if config.probe_windows_registry {
            for dir in cached_windows_uuyc_registry_dirs() {
                candidates.push((dir.join("bin").join("uuyc-cli.exe"), "registry"));
                candidates.push((dir.join("uuyc-cli.exe"), "registry"));
            }
        }
        let program_files = std::env::var("ProgramFiles")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| r"C:\Program Files".to_owned());
        let program_files_x86 = std::env::var("ProgramFiles(x86)")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| r"C:\Program Files (x86)".to_owned());
        candidates.push((
            PathBuf::from(program_files)
                .join("NetEase")
                .join("GameViewer")
                .join("bin")
                .join("uuyc-cli.exe"),
            "standard_path",
        ));
        candidates.push((
            PathBuf::from(program_files_x86)
                .join("NetEase")
                .join("GameViewer")
                .join("bin")
                .join("uuyc-cli.exe"),
            "standard_path",
        ));
    } else if cfg!(target_os = "macos") {
        candidates.push((
            PathBuf::from("/Applications/UURemote.app/Contents/MacOS/uuyc-cli"),
            "standard_path",
        ));
        candidates.push((
            PathBuf::from("/Applications/UU远程.app/Contents/MacOS/uuyc-cli"),
            "standard_path",
        ));
        candidates.push((
            PathBuf::from("/Applications/GameViewer.app/Contents/MacOS/uuyc-cli"),
            "standard_path",
        ));
    }

    for (path, source) in candidates {
        if path.is_file() {
            return UuycCliDiscovery {
                available: true,
                path: Some(path),
                source: source.to_owned(),
            };
        }
    }

    let path_names: &[&str] = if cfg!(windows) {
        &["uuyc-cli.exe", "uuyc-cli"]
    } else {
        &["uuyc-cli"]
    };
    if let Some(found) = find_on_path(path_names) {
        return UuycCliDiscovery {
            available: true,
            path: Some(found),
            source: "PATH".to_owned(),
        };
    }

    UuycCliDiscovery {
        available: false,
        path: None,
        source: "not_found".to_owned(),
    }
}

/// Connection state of one specific `device_id` as reported by `uuyc-cli device status --json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UuycConnectionState {
    Connected,
    Disconnected,
    StatusUnavailable,
}

/// Per-device status snapshot that never conflates a failed/unavailable status
/// query with an explicit `disconnected` readback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuycDeviceStatusSnapshot {
    pub device_id: String,
    /// True when `uuyc-cli device status --json` could not be executed or parsed.
    pub status_unavailable: bool,
    /// True only when a successful status readback lists this device ID as active.
    pub connected: bool,
    /// True when this specific device ID appeared in the parsed status list.
    pub listed_explicitly: bool,
    /// All device IDs reported as connected in the same status readback.
    pub connected_device_ids: Vec<String>,
    /// Official window handle associations reported for all connected device
    /// rows in the same status readback (`device_id -> hwnd`).
    #[serde(default)]
    pub connected_window_hwnds: BTreeMap<String, isize>,
    /// Authoritative official window handle for this device if `device status`
    /// explicitly reported one (e.g. `window_hwnd` / `windowHwnd` / `hwnd`).
    pub official_window_hwnd: Option<isize>,
    pub error: Option<String>,
}

impl UuycDeviceStatusSnapshot {
    #[must_use]
    pub fn status_unavailable(device_id: impl Into<String>, error: impl Into<String>) -> Self {
        let raw: String = error.into();
        Self {
            device_id: device_id.into(),
            status_unavailable: true,
            connected: false,
            listed_explicitly: false,
            connected_device_ids: Vec::new(),
            connected_window_hwnds: BTreeMap::new(),
            official_window_hwnd: None,
            error: Some(redact_diagnostic_text(&raw, [])),
        }
    }

    #[must_use]
    pub fn state(&self) -> UuycConnectionState {
        if self.status_unavailable {
            UuycConnectionState::StatusUnavailable
        } else if self.connected {
            UuycConnectionState::Connected
        } else {
            UuycConnectionState::Disconnected
        }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.state() == UuycConnectionState::Connected
    }

    /// True only for a successful status readback that explicitly reports this
    /// device as not connected (as opposed to status unavailable).
    #[must_use]
    pub fn is_explicitly_disconnected(&self) -> bool {
        self.state() == UuycConnectionState::Disconnected
    }

    #[must_use]
    pub fn is_status_unavailable(&self) -> bool {
        self.status_unavailable
    }
}

/// Semantics of an extracted array payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionListSemantics {
    /// Payload came from an explicit `connections` / `sessions` list, where an
    /// item without any per-item status field denotes an active connection.
    ActiveConnections,
    /// Generic list (`devices` / `items` / direct array): items must carry an
    /// explicit state field; missing or unrecognized state is `Unknown`.
    Generic,
}

fn semantics_for_key(key: &str) -> ConnectionListSemantics {
    if matches!(key, "connections" | "sessions") {
        ConnectionListSemantics::ActiveConnections
    } else {
        ConnectionListSemantics::Generic
    }
}

fn value_is_non_empty_error(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Number(_) => false,
    }
}

fn object_error_detail(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let mut parts = Vec::new();
    if obj.get("ok").and_then(Value::as_bool) == Some(false) {
        parts.push("response reported ok=false".to_owned());
    }
    if obj.get("success").and_then(Value::as_bool) == Some(false) {
        parts.push("response reported success=false".to_owned());
    }
    if let Some(err) = obj.get("error").filter(|val| value_is_non_empty_error(val)) {
        let detail = match err {
            Value::String(s) => s.trim().to_owned(),
            other => other.to_string(),
        };
        parts.push(format!("uuyc-cli error: {detail}"));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Detects explicit CLI error structures at the top level or inside `data`.
fn response_error_detail(parsed: &Value) -> Option<String> {
    let obj = parsed.as_object()?;
    if let Some(detail) = object_error_detail(obj) {
        return Some(detail);
    }
    obj.get("data")
        .and_then(Value::as_object)
        .and_then(object_error_detail)
}

fn find_array_payload<'a>(
    parsed: &'a Value,
    keys: &[&str],
) -> Result<(&'a [Value], ConnectionListSemantics), String> {
    if let Some(arr) = parsed.as_array() {
        return Ok((arr, ConnectionListSemantics::Generic));
    }
    let Some(obj) = parsed.as_object() else {
        return Err("uuyc-cli response is not a JSON object or array".to_owned());
    };
    for &key in keys {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            return Ok((arr, semantics_for_key(key)));
        }
        if let Some(arr) = obj
            .get("data")
            .and_then(Value::as_object)
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
        {
            return Ok((arr, semantics_for_key(key)));
        }
    }
    if let Some(arr) = obj.get("data").and_then(Value::as_array) {
        return Ok((arr, ConnectionListSemantics::Generic));
    }
    Err(format!(
        "uuyc-cli response missing list field ({})",
        keys.join("/")
    ))
}

fn extract_explicit_device_id(obj: &serde_json::Map<String, Value>) -> Option<String> {
    obj.get("device_id")
        .or_else(|| obj.get("deviceId"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
}

fn extract_device_id(obj: &serde_json::Map<String, Value>) -> Option<String> {
    extract_explicit_device_id(obj).or_else(|| {
        obj.get("id").and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
    })
}

fn extract_official_hwnd(obj: &serde_json::Map<String, Value>) -> Option<isize> {
    const KEYS: &[&str] = &[
        "window_hwnd",
        "windowHwnd",
        "hwnd",
        "window_hwnd_id",
        "windowHandle",
    ];
    for key in KEYS {
        let Some(val) = obj.get(*key) else {
            continue;
        };
        let parsed = match val {
            Value::Number(n) => n.as_i64().map(|v| v as isize),
            Value::String(s) => s.trim().parse::<isize>().ok(),
            _ => None,
        };
        if let Some(hwnd) = parsed.filter(|v| *v != 0) {
            return Some(hwnd);
        }
    }
    None
}

fn normalize_uuyc_device(raw: &Value) -> Option<UuycDeviceRecord> {
    let obj = raw.as_object()?;
    let id = extract_device_id(obj)?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("deviceName"))
        .or_else(|| obj.get("device_name"))
        .or_else(|| obj.get("alias"))
        .or_else(|| obj.get("hostname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_owned();
    let online = obj
        .get("online")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("isOnline").and_then(Value::as_bool))
        .or_else(|| obj.get("is_online").and_then(Value::as_bool))
        .unwrap_or_else(|| {
            let status = obj
                .get("status")
                .or_else(|| obj.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            matches!(
                status.to_ascii_lowercase().as_str(),
                "online" | "connected" | "ready" | "1" | "true"
            )
        });
    let connected = obj
        .get("connected")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("isConnected").and_then(Value::as_bool))
        .or_else(|| obj.get("is_connected").and_then(Value::as_bool))
        .or_else(|| obj.get("isControlling").and_then(Value::as_bool))
        .or_else(|| obj.get("is_controlling").and_then(Value::as_bool))
        .unwrap_or_else(|| {
            let status = obj
                .get("connectionState")
                .or_else(|| obj.get("connectionStatus"))
                .or_else(|| obj.get("connection_state"))
                .or_else(|| obj.get("connection_status"))
                .or_else(|| obj.get("status"))
                .or_else(|| obj.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            matches!(
                status.to_ascii_lowercase().as_str(),
                "connected" | "streaming" | "in_session"
            )
        });
    let os = obj
        .get("os")
        .or_else(|| obj.get("platform"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Some(UuycDeviceRecord {
        device_id: id,
        name,
        online,
        connected,
        os,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemConnectionState {
    Connected,
    Disconnected,
    Unknown,
}

fn item_connection_state(
    obj: &serde_json::Map<String, Value>,
    semantics: ConnectionListSemantics,
) -> ItemConnectionState {
    let connected_flag = obj
        .get("connected")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("isConnected").and_then(Value::as_bool))
        .or_else(|| obj.get("is_connected").and_then(Value::as_bool))
        .or_else(|| obj.get("isControlling").and_then(Value::as_bool))
        .or_else(|| obj.get("is_controlling").and_then(Value::as_bool));
    let status_word = obj
        .get("connectionState")
        .or_else(|| obj.get("connectionStatus"))
        .or_else(|| obj.get("connection_state"))
        .or_else(|| obj.get("connection_status"))
        .or_else(|| obj.get("status"))
        .or_else(|| obj.get("state"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let word_is_disconnected = status_word
        .as_deref()
        .is_some_and(|s| matches!(s, "disconnected" | "closed" | "idle" | "false" | "offline"));
    let word_is_connected = status_word.as_deref().is_some_and(|s| {
        matches!(
            s,
            "connected" | "streaming" | "in_session" | "online" | "ready"
        )
    });
    if connected_flag == Some(false) || word_is_disconnected {
        return ItemConnectionState::Disconnected;
    }
    if connected_flag == Some(true) || word_is_connected {
        return ItemConnectionState::Connected;
    }
    // Only an explicit connection-list key (`connections` / `sessions`) with no
    // per-item state field carries implicit "listed means connected" semantics.
    if connected_flag.is_none() && status_word.is_none() {
        return match semantics {
            ConnectionListSemantics::ActiveConnections => ItemConnectionState::Connected,
            ConnectionListSemantics::Generic => ItemConnectionState::Unknown,
        };
    }
    ItemConnectionState::Unknown
}

struct ParsedStatus {
    connected_ids: BTreeSet<String>,
    connected_window_hwnds: BTreeMap<String, isize>,
    listed_explicitly: bool,
    official_window_hwnd: Option<isize>,
    /// Present when the response contained an unattributable active row or an
    /// unknown state for `target_device_id`. Positive evidence parsed from
    /// other valid rows in the same response (such as `connected_window_hwnds`)
    /// is intentionally preserved so binding reuse cannot ignore a proven
    /// conflicting owner while status remains `status_unavailable = true`.
    unavailable_reason: Option<String>,
}

fn parse_status_for_device(
    parsed: &Value,
    target_device_id: &str,
) -> Result<ParsedStatus, String> {
    let (items, semantics) =
        find_array_payload(parsed, &["connections", "sessions", "devices", "items"])?;
    let mut connected_ids = BTreeSet::new();
    let mut connected_window_hwnds = BTreeMap::new();
    let mut listed_explicitly = false;
    let mut official_hwnd = None;
    let mut target_unknown = false;
    let mut unattributable_active = false;
    for item in items {
        let Some(obj) = item.as_object() else {
            // A non-object row cannot be attributed to any device and is not
            // explicitly disconnected; treat it as an unattributable active row.
            unattributable_active = true;
            continue;
        };
        let state = item_connection_state(obj, semantics);
        let Some(id) = extract_device_id(obj) else {
            // Rows without a parsable device_id are only ignorable when they
            // explicitly report disconnected; connected/unknown rows mean an
            // active connection exists that cannot be attributed, so status
            // must be reported unavailable instead of silently empty.
            if state != ItemConnectionState::Disconnected {
                unattributable_active = true;
            }
            continue;
        };
        if id == target_device_id {
            listed_explicitly = true;
            match state {
                ItemConnectionState::Connected => {
                    if official_hwnd.is_none() {
                        official_hwnd = extract_official_hwnd(obj);
                    }
                }
                ItemConnectionState::Disconnected => {}
                ItemConnectionState::Unknown => {
                    target_unknown = true;
                }
            }
        }
        if state == ItemConnectionState::Connected {
            if let Some(hwnd) = extract_official_hwnd(obj) {
                connected_window_hwnds.entry(id.clone()).or_insert(hwnd);
            }
            connected_ids.insert(id);
        }
    }
    let unavailable_reason = if unattributable_active {
        Some(format!(
            "uuyc-cli status response contains an active connection entry without an attributable device_id while querying '{target_device_id}'"
        ))
    } else if target_unknown {
        Some(format!(
            "unrecognized connection state for device '{target_device_id}' in uuyc-cli status response"
        ))
    } else {
        None
    };
    Ok(ParsedStatus {
        connected_ids,
        connected_window_hwnds,
        listed_explicitly,
        official_window_hwnd: official_hwnd,
        unavailable_reason,
    })
}

fn exec_failure_detail(out: &UuycCommandOutput) -> String {
    let raw = if !out.stderr.trim().is_empty() {
        out.stderr.trim().to_owned()
    } else if !out.stdout.trim().is_empty() {
        out.stdout.trim().to_owned()
    } else {
        format!("exit code {:?}", out.status_code)
    };
    redact_diagnostic_text(&raw, [])
}

fn validate_successful_response(parsed: &Value) -> Result<(), String> {
    if let Some(detail) = response_error_detail(parsed) {
        return Err(redact_diagnostic_text(&detail, []));
    }
    Ok(())
}

async fn exec_uuyc_json<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    args: &[String],
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    let out = executor.run_uuyc(cli_path, args, timeout, cancel).await?;
    if !out.succeeded() {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "uuyc-cli failed: {}",
            exec_failure_detail(&out)
        )));
    }
    let parsed = parse_uuyc_json_output(&out.stdout)?;
    validate_successful_response(&parsed).map_err(RemoteDriverError::ExecutionFailed)?;
    Ok(parsed)
}

/// Queries `uuyc-cli device status --json` for one specific device ID.
///
/// A transport error, timeout (not cancellation), non-zero exit, or malformed
/// JSON produces an `Ok` snapshot with `status_unavailable = true`, keeping it
/// strictly distinct from an explicit `disconnected` readback.
pub async fn query_status_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    let safe_id = validate_uuyc_device_id(device_id)?;
    let args = vec![
        "device".to_owned(),
        "status".to_owned(),
        "--json".to_owned(),
    ];
    let out = match executor
        .run_uuyc(cli_path, &args, timeout, cancel)
        .await
    {
        Ok(out) => out,
        Err(RemoteDriverError::Cancelled { operation }) => {
            return Err(RemoteDriverError::Cancelled { operation });
        }
        Err(err) => {
            return Ok(UuycDeviceStatusSnapshot::status_unavailable(
                safe_id,
                err.to_string(),
            ));
        }
    };
    if !out.succeeded() {
        return Ok(UuycDeviceStatusSnapshot::status_unavailable(
            safe_id,
            format!("uuyc-cli status failed: {}", exec_failure_detail(&out)),
        ));
    }
    let parsed = match parse_uuyc_json_output(&out.stdout) {
        Ok(val) => val,
        Err(err) => {
            return Ok(UuycDeviceStatusSnapshot::status_unavailable(
                safe_id,
                err.to_string(),
            ));
        }
    };
    if let Some(detail) = response_error_detail(&parsed) {
        return Ok(UuycDeviceStatusSnapshot::status_unavailable(
            safe_id,
            redact_diagnostic_text(&detail, []),
        ));
    }
    let parsed_status = match parse_status_for_device(&parsed, &safe_id) {
        Ok(status) => status,
        Err(detail) => {
            return Ok(UuycDeviceStatusSnapshot::status_unavailable(
                safe_id,
                redact_diagnostic_text(&detail, []),
            ));
        }
    };
    if let Some(reason) = parsed_status.unavailable_reason {
        return Ok(UuycDeviceStatusSnapshot {
            device_id: safe_id,
            status_unavailable: true,
            connected: false,
            listed_explicitly: parsed_status.listed_explicitly,
            connected_device_ids: parsed_status.connected_ids.into_iter().collect(),
            connected_window_hwnds: parsed_status.connected_window_hwnds,
            official_window_hwnd: parsed_status.official_window_hwnd,
            error: Some(redact_diagnostic_text(&reason, [])),
        });
    }
    let connected = parsed_status.connected_ids.contains(&safe_id);
    Ok(UuycDeviceStatusSnapshot {
        device_id: safe_id,
        status_unavailable: false,
        connected,
        listed_explicitly: parsed_status.listed_explicitly,
        connected_device_ids: parsed_status.connected_ids.into_iter().collect(),
        connected_window_hwnds: parsed_status.connected_window_hwnds,
        official_window_hwnd: parsed_status.official_window_hwnd,
        error: None,
    })
}

/// Queries `uuyc-cli device status --json` via the system CLI executable.
pub async fn query_status(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    query_status_with_executor(&SystemUuycCliExecutor, cli_path, device_id, timeout, cancel).await
}

/// Queries status using the configured `query_timeout`.
pub async fn query_status_with_config<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    config: &UuycCliConfig,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    query_status_with_executor(executor, cli_path, device_id, config.query_timeout, cancel).await
}

/// Lists paired UU Remote devices using `uuyc-cli device list --json` and merges
/// active connection status from `uuyc-cli device status --json`.
pub async fn list_devices_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, RemoteDriverError> {
    let list_args = vec![
        "device".to_owned(),
        "list".to_owned(),
        "--json".to_owned(),
    ];
    let status_args = vec![
        "device".to_owned(),
        "status".to_owned(),
        "--json".to_owned(),
    ];
    let (list_res, status_res) = tokio::join!(
        exec_uuyc_json(executor, cli_path, &list_args, timeout, cancel.clone()),
        exec_uuyc_json(executor, cli_path, &status_args, timeout, cancel),
    );
    let list_val = list_res?;
    let (list_items, _) = find_array_payload(&list_val, &["devices", "items", "list"])
        .map_err(RemoteDriverError::Protocol)?;

    let mut connected_ids = BTreeSet::new();
    if let Ok(status_val) = &status_res
        && response_error_detail(status_val).is_none()
        && let Ok((items, semantics)) =
            find_array_payload(status_val, &["connections", "sessions", "devices", "items"])
    {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(id) = extract_device_id(obj) else {
                continue;
            };
            if item_connection_state(obj, semantics) == ItemConnectionState::Connected {
                connected_ids.insert(id);
            }
        }
    }

    let mut devices = Vec::new();
    for raw in list_items {
        if let Some(mut dev) = normalize_uuyc_device(raw) {
            if connected_ids.contains(&dev.device_id) {
                dev.connected = true;
            }
            devices.push(dev);
        }
    }
    Ok(devices)
}

/// Lists paired devices using the configured `query_timeout`.
pub async fn list_devices_with_config<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    config: &UuycCliConfig,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, RemoteDriverError> {
    list_devices_with_executor(executor, cli_path, config.query_timeout, cancel).await
}

/// Lists paired UU Remote devices via the system `uuyc-cli` executable.
pub async fn list_devices(
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, RemoteDriverError> {
    list_devices_with_executor(&SystemUuycCliExecutor, cli_path, timeout, cancel).await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn list_uuyc_devices_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, RemoteDriverError> {
    list_devices_with_executor(executor, cli_path, timeout, cancel).await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn list_uuyc_devices(
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, RemoteDriverError> {
    list_devices(cli_path, timeout, cancel).await
}

/// Connects to one specific paired UU Remote device (`uuyc-cli device connect <id> --json`).
///
/// Validates `device_id` before invoking the executor so invalid IDs produce
/// zero CLI invocations.
pub async fn connect_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    let safe_id = validate_uuyc_device_id(device_id)?;
    let args = vec![
        "device".to_owned(),
        "connect".to_owned(),
        safe_id,
        "--json".to_owned(),
    ];
    exec_uuyc_json(executor, cli_path, &args, timeout, cancel).await
}

/// Connects to one specific paired UU Remote device via system `uuyc-cli`.
pub async fn connect_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    connect_device_with_executor(&SystemUuycCliExecutor, cli_path, device_id, timeout, cancel)
        .await
}

/// Connects using the configured `connect_timeout`.
pub async fn connect_device_with_config<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    config: &UuycCliConfig,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    connect_device_with_executor(
        executor,
        cli_path,
        device_id,
        config.connect_timeout,
        cancel,
    )
    .await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn connect_uuyc_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    connect_device_with_executor(executor, cli_path, device_id, timeout, cancel).await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn connect_uuyc_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, RemoteDriverError> {
    connect_device(cli_path, device_id, timeout, cancel).await
}

/// Disconnects one specific paired UU Remote device (`uuyc-cli device disconnect <id> --json`)
/// and re-reads `device status --json` for that same device ID.
///
/// Hard safety invariant: NEVER runs `device disconnect` without a validated
/// positional `device_id`, because omitting it disconnects all active sessions.
/// Invalid IDs fail BEFORE any executor invocation.
pub async fn disconnect_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    let safe_id = validate_uuyc_device_id(device_id)?;
    let args = vec![
        "device".to_owned(),
        "disconnect".to_owned(),
        safe_id.clone(),
        "--json".to_owned(),
    ];
    let _disconnect_response =
        exec_uuyc_json(executor, cli_path, &args, timeout, cancel.clone()).await?;
    query_status_with_executor(executor, cli_path, &safe_id, timeout, cancel).await
}

/// Disconnects one specific paired UU Remote device via system `uuyc-cli`.
pub async fn disconnect_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    disconnect_device_with_executor(&SystemUuycCliExecutor, cli_path, device_id, timeout, cancel)
        .await
}

/// Disconnects using the configured `disconnect_timeout` for the disconnect
/// command and `query_timeout` for the post-disconnect status readback.
pub async fn disconnect_device_with_config<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    config: &UuycCliConfig,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    let safe_id = validate_uuyc_device_id(device_id)?;
    let args = vec![
        "device".to_owned(),
        "disconnect".to_owned(),
        safe_id.clone(),
        "--json".to_owned(),
    ];
    let _disconnect_response = exec_uuyc_json(
        executor,
        cli_path,
        &args,
        config.disconnect_timeout,
        cancel.clone(),
    )
    .await?;
    query_status_with_executor(executor, cli_path, &safe_id, config.query_timeout, cancel).await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn disconnect_uuyc_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    disconnect_device_with_executor(executor, cli_path, device_id, timeout, cancel).await
}

/// Alias matching the `cua-targets` donor symbol name.
pub async fn disconnect_uuyc_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<UuycDeviceStatusSnapshot, RemoteDriverError> {
    disconnect_device(cli_path, device_id, timeout, cancel).await
}

/// Extracts an authoritative official window handle from a `device connect --json`
/// response ONLY when the response explicitly associates the current requested
/// `requested_device_id` (or carries no conflicting device_id) and reports no error.
///
/// A response carrying a different `device_id` (at top-level or inside `data`)
/// is rejected outright so an unrelated window handle can never be mistaken for
/// an official association with the requested device.
#[must_use]
pub fn extract_connect_official_hwnd(
    connect_response: &Value,
    requested_device_id: &str,
) -> Option<isize> {
    let requested = requested_device_id.trim();
    if requested.is_empty() {
        return None;
    }
    let obj = connect_response.as_object()?;
    if response_error_detail(connect_response).is_some() {
        return None;
    }
    if let Some(top_id) = extract_explicit_device_id(obj)
        && top_id != requested
    {
        return None;
    }
    let data_obj = obj.get("data").and_then(Value::as_object);
    if let Some(data) = data_obj
        && let Some(data_id) = extract_explicit_device_id(data)
        && data_id != requested
    {
        return None;
    }
    if let Some(hwnd) = extract_official_hwnd(obj) {
        return Some(hwnd);
    }
    data_obj.and_then(extract_official_hwnd)
}
