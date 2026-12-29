//! Official ADB lifecycle, USB/wireless hardware identity canonicalization,
//! legacy `kiki-phone` config migration, power/secure-keyguard readback, IME
//! restoration, shell argv quoting, and Tier-S-gated accessibility tree access.
//!
//! Transplanted and upgraded from `crates/cua-targets/src/phone.rs` and aligned
//! with `kiki-phone/lib/{adb.mjs,phone-run.mjs,preview-service.mjs}`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::error::{AndroidError, redact_secret};
use crate::vision_guard::{ForegroundState, VisionGuard};
use crate::win_process::configure_hidden_tokio_command;

/// Type-erased Send future returned by [`AdbExecutor`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// PNG 8-byte signature.
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Default ADB command timeout (15 s).
pub const DEFAULT_ADB_TIMEOUT_MS: u64 = 15_000;
/// Default generous timeout for `adb push` file transfers (60 s) unless overridden via `with_timeout`.
pub const DEFAULT_ADB_PUSH_TIMEOUT_MS: u64 = 60_000;
/// Default generous timeout for `adb install` APK installations (120 s) unless overridden via `with_timeout`.
pub const DEFAULT_ADB_INSTALL_TIMEOUT_MS: u64 = 120_000;
/// Maximum allowed PNG screenshot payload (32 MiB).
pub const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum captured stderr bytes from ADB.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Maximum allowed Android serial / address length.
const MAX_SERIAL_BYTES: usize = 160;
/// Default cache TTL for `ro.serialno` alias resolution (10 s).
const DEFAULT_SERIAL_CACHE_TTL: Duration = Duration::from_secs(10);
/// Monotonic sequence counter for unique `/data/local/tmp/dive_window_dump_*.xml` paths.
static A11Y_DUMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Raw output of one `adb` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbCommandOutput {
    pub status_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub stdout_exceeded_limit: bool,
}

impl AdbCommandOutput {
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        matches!(self.status_code, Some(0))
    }

    #[must_use]
    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Testable execution boundary for invoking official `adb` with an argument array
/// and optional stdin payload (used for `adb pair` so pairing codes never appear in argv).
pub trait AdbExecutor: Send + Sync {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        stdin_payload: Option<&'a [u8]>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>>;

    /// Filesystem path to the underlying `adb` binary when backed by a real CLI.
    fn adb_path(&self) -> Option<&Path> {
        None
    }
}

/// Real `adb` CLI executor using `tokio::process::Command` argument arrays and
/// `CREATE_NO_WINDOW` on Windows.
#[derive(Clone, Debug)]
pub struct SystemAdbExecutor {
    adb_path: PathBuf,
}

impl SystemAdbExecutor {
    #[must_use]
    pub fn new(adb_path: impl Into<PathBuf>) -> Self {
        Self {
            adb_path: adb_path.into(),
        }
    }

    #[must_use]
    pub fn adb_path(&self) -> &Path {
        &self.adb_path
    }
}

impl AdbExecutor for SystemAdbExecutor {
    fn adb_path(&self) -> Option<&Path> {
        Some(&self.adb_path)
    }

    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        stdin_payload: Option<&'a [u8]>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(AndroidError::Cancelled {
                    operation: "adb".to_owned(),
                });
            }
            let mut cmd = Command::new(&self.adb_path);
            for arg in args {
                cmd.arg(arg);
            }
            configure_hidden_tokio_command(&mut cmd);
            cmd.stdin(if stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

            let mut child = cmd
                .spawn()
                .map_err(|err| AndroidError::not_started(self.adb_path.display().to_string(), &err))?;

            if let (Some(payload), Some(mut stdin)) = (stdin_payload, child.stdin.take()) {
                let _ = stdin.write_all(payload).await;
                let _ = stdin.flush().await;
                drop(stdin);
            }

            let stdout_task = child
                .stdout
                .take()
                .map(|pipe| tokio::spawn(read_pipe_bounded(pipe, MAX_SCREENSHOT_BYTES)));
            let stderr_task = child
                .stderr
                .take()
                .map(|pipe| tokio::spawn(read_pipe_bounded(pipe, MAX_STDERR_BYTES)));

            let wait_result = if timeout.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                        if let Some(t) = stdout_task { t.abort(); }
                        if let Some(t) = stderr_task { t.abort(); }
                        return Err(AndroidError::Cancelled {
                            operation: "adb".to_owned(),
                        });
                    }
                    res = child.wait() => res.map_err(|err| {
                        AndroidError::Transport(format!("failed waiting for adb: {err}"))
                    })?,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                        if let Some(t) = stdout_task { t.abort(); }
                        if let Some(t) = stderr_task { t.abort(); }
                        return Err(AndroidError::Cancelled {
                            operation: "adb".to_owned(),
                        });
                    }
                    _ = tokio::time::sleep(timeout) => {
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                        if let Some(t) = stdout_task { t.abort(); }
                        if let Some(t) = stderr_task { t.abort(); }
                        return Err(AndroidError::Timeout {
                            operation: format!("adb {}", args.first().map(String::as_str).unwrap_or("")),
                            timeout_ms: timeout.as_millis() as u64,
                        });
                    }
                    res = child.wait() => res.map_err(|err| {
                        AndroidError::Transport(format!("failed waiting for adb: {err}"))
                    })?,
                }
            };

            let (stdout, stdout_exceeded_limit) = match stdout_task {
                Some(task) => task.await.unwrap_or_default(),
                None => (Vec::new(), false),
            };
            let (stderr_bytes, _) = match stderr_task {
                Some(task) => task.await.unwrap_or_default(),
                None => (Vec::new(), false),
            };

            Ok(AdbCommandOutput {
                status_code: wait_result.code(),
                stdout,
                stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
                stdout_exceeded_limit,
            })
        })
    }
}

async fn read_pipe_bounded(mut pipe: impl AsyncReadExt + Unpin, limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut exceeded = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < limit {
                    let keep = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..keep]);
                    if keep < n {
                        exceeded = true;
                    }
                } else {
                    exceeded = true;
                }
            }
        }
    }
    (out, exceeded)
}

/// Source that resolved the active `adb` binary path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdbPathSource {
    Explicit,
    EnvVar,
    LegacyAdbJson,
    AndroidSdk,
    Path,
}

/// Result of resolving the `adb` binary path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbPathResolution {
    pub path: PathBuf,
    pub source: AdbPathSource,
}

/// Inputs controlling `adb` binary path discovery (testable without mutating process env).
#[derive(Clone, Debug, Default)]
pub struct AdbDiscoveryOptions {
    pub explicit_path: Option<PathBuf>,
    pub legacy_kiki_phone_dir: Option<PathBuf>,
}

/// Read-only import snapshot from legacy `kiki-phone` local config files
/// (`adb.json`, `selected-device.json`, `remote-leases.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyPhoneConfigImport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adb_path_candidate: Option<PathBuf>,
    pub adb_path_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_device_id: Option<String>,
    pub persisted_takeover_keys: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyAdbJson {
    #[serde(rename = "adbPath")]
    adb_path: Option<String>,
}

#[derive(Deserialize)]
struct LegacySelectedDeviceJson {
    id: Option<String>,
    platform: Option<String>,
}

#[derive(Deserialize)]
struct LegacyRemoteLeasesJson {
    #[serde(default)]
    takeovers: HashMap<String, serde_json::Value>,
}

/// Performs a read-only dry-run import of legacy `kiki-phone` config files from `dir`.
///
/// Never mutates or deletes legacy files, never reads or stores pairing codes,
/// and isolates malformed JSON entries into `warnings`.
#[must_use]
pub fn import_legacy_phone_config(dir: &Path) -> LegacyPhoneConfigImport {
    let mut out = LegacyPhoneConfigImport::default();

    let adb_json_path = dir.join("adb.json");
    if adb_json_path.is_file() {
        match std::fs::read_to_string(&adb_json_path) {
            Ok(raw) => match serde_json::from_str::<LegacyAdbJson>(&raw) {
                Ok(parsed) => {
                    if let Some(p) = parsed.adb_path.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
                        let candidate = PathBuf::from(p);
                        out.adb_path_valid = candidate.is_file();
                        out.adb_path_candidate = Some(candidate);
                    }
                }
                Err(err) => out.warnings.push(format!("malformed adb.json: {err}")),
            },
            Err(err) => out.warnings.push(format!("failed reading adb.json: {err}")),
        }
    }

    let selected_path = dir.join("selected-device.json");
    if selected_path.is_file() {
        match std::fs::read_to_string(&selected_path) {
            Ok(raw) => match serde_json::from_str::<LegacySelectedDeviceJson>(&raw) {
                Ok(parsed) => {
                    let is_android = parsed
                        .platform
                        .as_deref()
                        .is_none_or(|p| p.eq_ignore_ascii_case("android"));
                    if is_android
                        && let Some(id) = parsed.id.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
                        && validate_android_serial(&id).is_ok()
                    {
                        out.selected_device_id = Some(id);
                    }
                }
                Err(err) => out.warnings.push(format!("malformed selected-device.json: {err}")),
            },
            Err(err) => out.warnings.push(format!("failed reading selected-device.json: {err}")),
        }
    }

    let leases_path = dir.join("remote-leases.json");
    if leases_path.is_file() {
        match std::fs::read_to_string(&leases_path) {
            Ok(raw) => match serde_json::from_str::<LegacyRemoteLeasesJson>(&raw) {
                Ok(parsed) => {
                    let mut keys: Vec<String> = parsed.takeovers.into_keys().collect();
                    keys.sort();
                    out.persisted_takeover_keys = keys;
                }
                Err(err) => out.warnings.push(format!("malformed remote-leases.json: {err}")),
            },
            Err(err) => out.warnings.push(format!("failed reading remote-leases.json: {err}")),
        }
    }

    out
}

/// Discovers the local `adb` binary using explicit path -> `ADB_PATH` -> legacy `adb.json`
/// candidate verification -> Android SDK platform-tools -> `PATH`.
#[must_use]
pub fn discover_adb_path(options: &AdbDiscoveryOptions) -> Option<AdbPathResolution> {
    if let Some(explicit) = options.explicit_path.as_ref()
        && explicit.is_file()
    {
        return Some(AdbPathResolution {
            path: explicit.clone(),
            source: AdbPathSource::Explicit,
        });
    }

    if let Some(raw) = std::env::var_os("ADB_PATH") {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(AdbPathResolution {
                    path: p,
                    source: AdbPathSource::EnvVar,
                });
            }
        }
    }

    let legacy_dir = options.legacy_kiki_phone_dir.clone().or_else(default_legacy_kiki_phone_dir);
    if let Some(dir) = legacy_dir {
        let imported = import_legacy_phone_config(&dir);
        if imported.adb_path_valid
            && let Some(candidate) = imported.adb_path_candidate
        {
            return Some(AdbPathResolution {
                path: candidate,
                source: AdbPathSource::LegacyAdbJson,
            });
        }
    }

    let mut sdk_dirs = Vec::new();
    for sdk_var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(sdk_var) {
            sdk_dirs.push(PathBuf::from(sdk).join("platform-tools"));
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        sdk_dirs.push(
            PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools"),
        );
    }
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        let home_path = PathBuf::from(home);
        sdk_dirs.push(home_path.join("Android").join("Sdk").join("platform-tools"));
        sdk_dirs.push(
            home_path
                .join("Library")
                .join("Android")
                .join("sdk")
                .join("platform-tools"),
        );
    }

    #[cfg(windows)]
    let name_tiers: &[&str] = &["adb.exe", "adb.cmd", "adb.bat"];
    #[cfg(not(windows))]
    let name_tiers: &[&str] = &["adb"];

    for name in name_tiers {
        for dir in &sdk_dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(AdbPathResolution {
                    path: candidate,
                    source: AdbPathSource::AndroidSdk,
                });
            }
        }
    }

    let mut path_dirs = Vec::new();
    for home_var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(home_var) {
            path_dirs.push(PathBuf::from(home).join(".local").join("bin"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        path_dirs.extend(std::env::split_paths(&path));
    }
    for name in name_tiers {
        for dir in &path_dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(AdbPathResolution {
                    path: candidate,
                    source: AdbPathSource::Path,
                });
            }
        }
    }

    None
}

/// Alias for [`import_legacy_phone_config`] matching Wave 3 assembly naming.
pub use import_legacy_phone_config as import_legacy_kiki_phone_config;

/// Default host directory where legacy `kiki-phone` stored `adb.json`,
/// `selected-device.json`, and `remote-leases.json`.
#[must_use]
pub fn default_legacy_kiki_phone_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("kiki-phone"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share").join("kiki-phone"))
    }
}

/// Raw ADB connection state reported by `adb devices -l`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdbDeviceState {
    /// ADB reports `device` (transport online and RSA accepted; does NOT alone prove input/unlock).
    Device,
    /// USB debugging RSA dialog unconfirmed or missing OS permissions.
    Unauthorized,
    /// Transport offline or disconnected.
    Offline,
    /// Recovery / sideload / bootloader / unknown non-operational state.
    Other,
}

impl AdbDeviceState {
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Device)
    }
}

/// Transport classification of one ADB endpoint string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AndroidTransportKind {
    Usb,
    WirelessTcp,
    WirelessMdns,
}

/// Raw entry parsed from `adb devices -l`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAdbDeviceRecord {
    pub serial: String,
    pub raw_state: String,
    pub state: AdbDeviceState,
    pub transport: AndroidTransportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_id: Option<String>,
}

/// One transport endpoint attached to a canonical physical Android device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndroidEndpoint {
    pub adb_serial: String,
    pub transport: AndroidTransportKind,
    pub state: AdbDeviceState,
    pub raw_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_id: Option<String>,
    /// Whether this exact endpoint proved its physical hardware serial (`ro.serialno` /
    /// `ro.boot.serialno`) during the current transport generation.
    #[serde(default)]
    pub hardware_verified: bool,
}

/// Canonical physical Android device with USB + wireless endpoints unified
/// under a verified hardware identity (`phone:<canonical_serial>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalAndroidDevice {
    /// Stable external target key: `phone:<canonical_serial>`.
    pub target_key: String,
    /// Canonical hardware serial (from `ro.serialno` / mDNS extraction / USB serial).
    pub canonical_serial: String,
    /// Independent input arbitration domain (`phone:<canonical_serial>`).
    pub input_domain: String,
    /// Whether `canonical_serial` was verified via device property or mDNS serial.
    pub hardware_verified: bool,
    pub endpoints: Vec<AndroidEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_size: Option<(u32, u32)>,
}

impl CanonicalAndroidDevice {
    /// Returns `true` when at least one endpoint is currently in ADB `device` state.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.endpoints.iter().any(|e| e.state.is_online())
    }

    /// Returns `true` when at least one online endpoint has verified physical identity
    /// (online USB, or online wireless endpoint whose current transport generation proved
    /// `ro.serialno` / `ro.boot.serialno`).
    #[must_use]
    pub fn has_verified_online_endpoint(&self) -> bool {
        self.endpoints.iter().any(|e| {
            e.state.is_online()
                && (e.transport == AndroidTransportKind::Usb || e.hardware_verified)
        })
    }

    /// A discovery alias can name a transport without identifying a physical phone.
    #[must_use]
    pub fn has_verified_online_identity(&self) -> bool {
        self.has_verified_online_endpoint() && !is_wireless_tcp_address(&self.canonical_serial)
    }

    /// Selects the preferred active ADB serial:
    /// online USB > online hardware-verified wireless > (only on unverified catalog entries) any online.
    /// Never routes a hardware-verified device onto an unverified wireless endpoint.
    #[must_use]
    pub fn preferred_online_serial(&self) -> Option<&str> {
        self.endpoints
            .iter()
            .find(|e| e.state.is_online() && e.transport == AndroidTransportKind::Usb)
            .or_else(|| {
                self.endpoints
                    .iter()
                    .find(|e| e.state.is_online() && e.hardware_verified)
            })
            .or_else(|| {
                if self.hardware_verified {
                    None
                } else {
                    self.endpoints.iter().find(|e| e.state.is_online())
                }
            })
            .map(|e| e.adb_serial.as_str())
    }

    /// Checks whether `query` matches this device's target key, `android:` alias,
    /// canonical serial, or any attached endpoint serial.
    #[must_use]
    pub fn matches_identifier(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed == self.target_key || trimmed == self.canonical_serial {
            return true;
        }
        if let Some(stripped) = trimmed
            .strip_prefix("phone:")
            .or_else(|| trimmed.strip_prefix("android:"))
            && (stripped == self.canonical_serial
                || self.endpoints.iter().any(|e| e.adb_serial == stripped))
        {
            return true;
        }
        self.endpoints.iter().any(|e| e.adb_serial == trimmed)
    }
}

/// Receipt returned by [`AndroidAdbClient::pair`]. Never contains the pairing code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairReceipt {
    pub address: String,
    pub paired: bool,
    pub detail: String,
}

/// Receipt returned by [`AndroidAdbClient::connect`].
///
/// `adb connect` exit code 0 alone NEVER sets `authorized = true` or `controllable = true`;
/// `adb_state` comes from mandatory post-connect re-enumeration via `adb devices -l`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectReceipt {
    pub address: String,
    pub adb_state: AdbDeviceState,
    pub raw_state: String,
    pub authorized: bool,
    pub controllable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_serial: Option<String>,
    pub detail: String,
}

/// Receipt returned by [`AndroidAdbClient::disconnect_wireless`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisconnectReceipt {
    pub address: String,
    pub disconnected: bool,
    pub remaining_endpoints: usize,
    pub detail: String,
}

/// Receipt returned by [`AndroidAdbClient::shell`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellReceipt {
    pub serial: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub root_requested: bool,
    pub root_denied: bool,
}

/// Parsed power & keyguard state from `dumpsys power` + `dumpsys window policy` + `wm size`.
///
/// `showing`, `occluded`, and `secure` are `Option<bool>` so missing fields or permission-denied
/// dumpsys output are NEVER conflated with explicit `false`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndroidScreenState {
    pub awake: bool,
    /// Independent display panel power state parsed from `Display Power: state=ON/OFF`
    /// or `mScreenState=ON/OFF` (`None` when not present in `dumpsys power`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_on: Option<bool>,
    pub wakefulness: String,
    pub locked: bool,
    pub showing: Option<bool>,
    pub occluded: Option<bool>,
    pub secure: Option<bool>,
    pub width: u32,
    pub height: u32,
}

/// Outcome of [`AndroidAdbClient::wake`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeOutcome {
    pub state: AndroidScreenState,
    pub unlocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// IME status snapshot on an Android device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImeState {
    pub current: String,
    pub installed: Vec<String>,
}

/// Outcome of [`AndroidAdbClient::ensure_clean_ime`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureCleanImeOutcome {
    pub changed: bool,
    pub previous: String,
    pub current: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Device rotation modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRotation {
    Auto,
    Portrait,
    Landscape,
    ReversePortrait,
    ReverseLandscape,
}

/// Notification / quick-settings shade action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadeAction {
    ExpandNotifications,
    ExpandSettings,
    Collapse,
}

/// System UI dark/light mode setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearanceMode {
    Light,
    Dark,
    Auto,
}

/// Verified PNG screenshot captured via `adb exec-out screencap -p`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidScreenshot {
    pub serial: String,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

/// Structured node parsed from Android UIAutomator accessibility XML.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yNode {
    pub text: String,
    pub content_desc: String,
    pub resource_id: String,
    pub class_name: String,
    pub package_name: String,
    /// `[left, top, right, bottom]` in screen pixels.
    pub bounds: [i32; 4],
    pub clickable: bool,
    pub enabled: bool,
    pub checked: bool,
    pub focused: bool,
}

/// Result of an explicit Tier-S-gated accessibility tree dump.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yTreeDump {
    pub serial: String,
    pub foreground: ForegroundState,
    pub nodes: Vec<A11yNode>,
}

/// Classifies an ADB serial string into USB, wireless TCP `host:port`, or mDNS TLS alias.
#[must_use]
pub fn classify_transport(serial: &str) -> AndroidTransportKind {
    if extract_canonical_mdns_serial(serial).is_some()
        || serial.contains("._adb-tls-")
        || serial.contains("._adb.")
    {
        AndroidTransportKind::WirelessMdns
    } else if is_wireless_tcp_address(serial) {
        AndroidTransportKind::WirelessTcp
    } else {
        AndroidTransportKind::Usb
    }
}

/// Returns `true` if `addr` is a syntactically valid `host:port` wireless TCP address.
#[must_use]
pub fn is_wireless_tcp_address(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return false;
    }
    let (host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once("]:") else {
            return false;
        };
        (h, tail)
    } else {
        let Some((h, p)) = trimmed.rsplit_once(':') else {
            return false;
        };
        if h.contains(':') {
            return false;
        }
        (h, p)
    };
    if host.is_empty() {
        return false;
    }
    port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Extracts the canonical hardware serial from an Android wireless debugging mDNS alias,
/// matching `kiki-phone/lib/phone-run.mjs:48` (`^adb-([A-Za-z0-9._-]+)-[A-Za-z0-9]+\._adb-tls-connect\._tcp\.?$`).
#[must_use]
pub fn extract_canonical_mdns_serial(raw_id: &str) -> Option<String> {
    let trimmed = raw_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    let suffix = if lower.ends_with("._adb-tls-connect._tcp.") {
        "._adb-tls-connect._tcp."
    } else if lower.ends_with("._adb-tls-connect._tcp") {
        "._adb-tls-connect._tcp"
    } else {
        return None;
    };
    if !lower.starts_with("adb-") {
        return None;
    }
    let body = &trimmed[4..trimmed.len() - suffix.len()];
    let (serial_part, random_suffix) = body.rsplit_once('-')?;
    if serial_part.is_empty()
        || random_suffix.is_empty()
        || !random_suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        || !serial_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(serial_part.to_owned())
}

/// Validates an Android ADB serial / wireless endpoint against empty values,
/// leading `-` option injection, whitespace, NUL, and shell metacharacters.
pub fn validate_android_serial(serial: &str) -> Result<(), AndroidError> {
    if serial.is_empty() || serial.len() > MAX_SERIAL_BYTES {
        return Err(AndroidError::InvalidArguments(format!(
            "Android serial must be 1..={MAX_SERIAL_BYTES} bytes"
        )));
    }
    if serial.starts_with('-') {
        return Err(AndroidError::InvalidArguments(format!(
            "Android serial '{serial}' must not start with '-'"
        )));
    }
    if !serial.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'[' | b']')
    }) {
        return Err(AndroidError::InvalidArguments(format!(
            "Android serial '{serial}' contains illegal characters"
        )));
    }
    Ok(())
}

/// Validates a wireless `host:port` address (used for `pair`, `connect`, and `disconnect`).
pub fn validate_wireless_address(address: &str) -> Result<String, AndroidError> {
    let trimmed = address.trim();
    validate_android_serial(trimmed)?;
    if !is_wireless_tcp_address(trimmed) {
        return Err(AndroidError::InvalidArguments(format!(
            "wireless address '{trimmed}' must be a non-empty host:port"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validates a wireless pairing code without echoing it in error messages.
pub fn validate_pairing_code(code: &str) -> Result<String, AndroidError> {
    let trimmed = code.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(AndroidError::InvalidArguments(
            "pairing code must be a non-empty printable string without control characters"
                .to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// POSIX single-quote helper matching `kiki-phone/lib/adb.mjs:343`.
#[must_use]
pub fn posix_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Builds the device-side `adb shell` command string from `argv`, applying a second
/// POSIX quoting level for `su -c` when `root = true` (`kiki-phone/lib/adb.mjs:356-362`).
pub fn build_shell_command(argv: &[String], root: bool) -> Result<String, AndroidError> {
    if argv.is_empty() || argv[0].is_empty() || argv.iter().any(|a| a.contains('\0')) {
        return Err(AndroidError::InvalidArguments(
            "argv must contain a non-empty command followed by string arguments without NUL"
                .to_owned(),
        ));
    }
    let command = argv
        .iter()
        .map(|arg| posix_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    if root {
        Ok(format!("su -c {}", posix_single_quote(&command)))
    } else {
        Ok(command)
    }
}

/// Encodes printable ASCII text safely for `adb shell input text`.
///
/// Android's `InputShellCommand.sendText` calls `KeyCharacterMap.getEvents()` which returns
/// `null` for non-ASCII / Unicode characters and throws a `NullPointerException` (exit 255).
/// Reject non-ASCII deterministically before spawning `adb` so callers route through scrcpy's
/// `SET_CLIPBOARD(paste=true)` control channel instead.
pub fn encode_android_input_text(text: &str) -> Result<String, AndroidError> {
    if text.is_empty() {
        return Err(AndroidError::InvalidArguments(
            "text must not be empty".to_owned(),
        ));
    }
    if !text.is_ascii() {
        return Err(AndroidError::UnsupportedUnicodeText(
            "adb shell input text only supports printable ASCII (0x20..=0x7E); enable scrcpy control channel for Chinese/Unicode text"
                .to_owned(),
        ));
    }
    if text.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AndroidError::InvalidArguments(
            "text must not contain control characters or newlines".to_owned(),
        ));
    }
    let mut escaped = String::with_capacity(text.len() + 2);
    escaped.push('\'');
    for ch in text.chars() {
        match ch {
            ' ' => escaped.push_str("%s"),
            '\'' => escaped.push_str("'\\''"),
            other => escaped.push(other),
        }
    }
    escaped.push('\'');
    Ok(escaped)
}

/// Validates an Android keyevent (non-negative integer keycode or `KEYCODE_[A-Z0-9_]+`).
pub fn validate_android_keyevent(keycode: &str) -> Result<String, AndroidError> {
    let trimmed = keycode.trim();
    if trimmed.is_empty() {
        return Err(AndroidError::InvalidArguments(
            "keyevent must be a numeric code or KEYCODE_* constant".to_owned(),
        ));
    }
    if let Ok(num) = trimmed.parse::<u32>() {
        return Ok(num.to_string());
    }
    if trimmed.starts_with("KEYCODE_")
        && trimmed.len() > "KEYCODE_".len()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Ok(trimmed.to_owned());
    }
    Err(AndroidError::InvalidArguments(format!(
        "invalid Android keyevent '{trimmed}'"
    )))
}

/// Parses `adb devices -l` stdout into structured [`RawAdbDeviceRecord`]s.
#[must_use]
pub fn parse_adb_devices_l(stdout: &str) -> Vec<RawAdbDeviceRecord> {
    let mut records = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("List of devices attached")
            || line.starts_with("* daemon ")
        {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(serial) = tokens.next() else {
            continue;
        };
        if serial.is_empty() || serial.starts_with('-') || serial.contains('\0') {
            continue;
        }
        let Some(raw_state_tok) = tokens.next() else {
            continue;
        };
        let (raw_state, rest_tokens): (String, Vec<&str>) = if raw_state_tok == "no" {
            let mut rest: Vec<&str> = tokens.collect();
            if rest.first().copied() == Some("permissions") {
                rest.remove(0);
                ("no permissions".to_owned(), rest)
            } else {
                (raw_state_tok.to_owned(), rest)
            }
        } else {
            (raw_state_tok.to_owned(), tokens.collect())
        };

        let state = match raw_state.as_str() {
            "device" => AdbDeviceState::Device,
            "unauthorized" | "no permissions" => AdbDeviceState::Unauthorized,
            "offline" => AdbDeviceState::Offline,
            _ => AdbDeviceState::Other,
        };

        let mut product = None;
        let mut model = None;
        let mut device = None;
        let mut transport_id = None;
        for token in rest_tokens {
            if let Some((k, v)) = token.split_once(':') {
                match k {
                    "product" => product = Some(v.to_owned()),
                    "model" => model = Some(v.to_owned()),
                    "device" => device = Some(v.to_owned()),
                    "transport_id" => transport_id = Some(v.to_owned()),
                    _ => {}
                }
            }
        }

        records.push(RawAdbDeviceRecord {
            serial: serial.to_owned(),
            raw_state,
            state,
            transport: classify_transport(serial),
            product,
            model,
            device,
            transport_id,
        });
    }
    records
}

/// Parses `adb shell wm size` output (`Override size` takes precedence over `Physical size`).
#[must_use]
pub fn parse_wm_size(stdout: &str) -> Option<(u32, u32)> {
    let mut physical: Option<(u32, u32)> = None;
    let mut override_size: Option<(u32, u32)> = None;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        let Some((label, dims_raw)) = line.split_once(':') else {
            continue;
        };
        let label_lower = label.trim().to_ascii_lowercase();
        let Some((w_str, h_str)) = dims_raw.trim().split_once(['x', 'X']) else {
            continue;
        };
        let (Ok(w), Ok(h)) = (w_str.trim().parse::<u32>(), h_str.trim().parse::<u32>()) else {
            continue;
        };
        if w == 0 || h == 0 {
            continue;
        }
        if label_lower.contains("override") {
            override_size = Some((w, h));
        } else if label_lower.contains("physical") {
            physical = Some((w, h));
        }
    }
    override_size.or(physical)
}

/// Parses `SurfaceOrientation: <0|1|2|3>` (or `mCurrentOrientation=<0|1|2|3>`) into degrees
/// (`0`, `90`, `180`, `270`).
#[must_use]
pub fn parse_surface_orientation_deg(text: &str) -> Option<u16> {
    for needle in ["SurfaceOrientation:", "mCurrentOrientation=", "orientation="] {
        if let Some(idx) = text.find(needle) {
            let rest = text[idx + needle.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = digits.parse::<u16>() {
                return match code {
                    0 => Some(0),
                    1 => Some(90),
                    2 => Some(180),
                    3 => Some(270),
                    90 | 180 | 270 => Some(code),
                    _ => None,
                };
            }
        }
    }
    None
}

/// Parses `dumpsys power`, `dumpsys window policy`, and `wm size` into [`AndroidScreenState`]
/// (aligned with `kiki-phone/lib/phone-run.mjs:189-207`).
#[must_use]
pub fn parse_android_screen_state(
    power: &str,
    policy: &str,
    wm_size: &str,
    fallback_size: Option<(u32, u32)>,
) -> AndroidScreenState {
    let screen_on = if let Some(dp) = extract_kv_alpha(power, "Display Power: state=") {
        match dp.to_ascii_uppercase().as_str() {
            "ON" => Some(true),
            "OFF" | "DOZE" | "DOZING" => Some(false),
            _ => None,
        }
    } else if let Some(ms) = extract_kv_alpha(power, "mScreenState=") {
        match ms.to_ascii_uppercase().as_str() {
            "ON" => Some(true),
            "OFF" | "DOZE" | "DOZING" => Some(false),
            _ => None,
        }
    } else {
        None
    };

    let wakefulness = extract_kv_alpha(power, "mWakefulness=").unwrap_or_else(|| {
        match screen_on {
            Some(true) => "Awake".to_owned(),
            Some(false) => "Asleep".to_owned(),
            None => "Unknown".to_owned(),
        }
    });
    let awake = matches!(wakefulness.as_str(), "Awake" | "Dreaming");

    let keyguard_section = policy
        .find("KeyguardServiceDelegate")
        .map(|idx| {
            let mut end = (idx + 600).min(policy.len());
            while end > idx && !policy.is_char_boundary(end) {
                end -= 1;
            }
            &policy[idx..end]
        })
        .unwrap_or(policy);

    let showing = extract_kv_bool(keyguard_section, "showing=")
        .or_else(|| extract_kv_bool(policy, "mShowingLockscreen="));
    let occluded = extract_kv_bool(keyguard_section, "occluded=");
    let secure = extract_kv_bool(keyguard_section, "secure=")
        .or_else(|| extract_kv_bool(policy, "mIsSecure="));
    // Fail-closed: when EITHER `showing` OR `secure` cannot be parsed (e.g. permission error
    // text or partial policy output, even if `occluded=true`), treat as locked rather than
    // fabricating `unlocked = true`.
    let locked = if showing.is_none() || secure.is_none() {
        true
    } else {
        match showing {
            Some(true) => occluded != Some(true),
            Some(false) => false,
            None => true,
        }
    };

    let (width, height) = parse_wm_size(wm_size)
        .or(fallback_size)
        .unwrap_or((1080, 2400));

    AndroidScreenState {
        awake,
        screen_on,
        wakefulness,
        locked,
        showing,
        occluded,
        secure,
        width,
        height,
    }
}

fn extract_kv_alpha(text: &str, key: &str) -> Option<String> {
    let idx = text.find(key)?;
    let rest = &text[idx + key.len()..];
    let val: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    (!val.is_empty()).then_some(val)
}

fn extract_kv_bool(text: &str, key: &str) -> Option<bool> {
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(key) {
        let start = search_from + rel;
        let boundary_ok = start == 0
            || !text.as_bytes()[start - 1].is_ascii_alphanumeric()
                && text.as_bytes()[start - 1] != b'_';
        let rest = &text[start + key.len()..];
        if boundary_ok {
            if rest.starts_with("true")
                && !rest.as_bytes().get(4).is_some_and(u8::is_ascii_alphanumeric)
            {
                return Some(true);
            }
            if rest.starts_with("false")
                && !rest.as_bytes().get(5).is_some_and(u8::is_ascii_alphanumeric)
            {
                return Some(false);
            }
        }
        search_from = start + key.len();
    }
    None
}

/// Parses foreground package & activity from `dumpsys window` (`mCurrentFocus` / `mFocusedApp`).
///
/// Independently inspects `mCurrentFocus=` and `mFocusedApp=` so transient windows
/// (`mCurrentFocus=null`), system overlays (`NotificationShade`/`Keyguard`), or
/// package mismatches between focus and focused app fail closed as [`ForegroundState::Transitioning`].
#[must_use]
pub fn parse_foreground_from_dumpsys(dumpsys: &str) -> ForegroundState {
    // When `dumpsys window displays` includes virtual mirror displays (e.g. scrcpy's
    // `Display: mDisplayId=2758` listed before physical `Display: mDisplayId=0`),
    // scope focus extraction to primary display `mDisplayId=0` so a virtual display's
    // `mCurrentFocus=null` never masks the real physical display's focus.
    let scoped = if let Some(start) = find_primary_display_section(dumpsys) {
        let tail = &dumpsys[start..];
        let rest_after_header = &tail["Display: mDisplayId=0".len()..];
        if let Some(next_disp) = rest_after_header.find("Display: mDisplayId=") {
            &tail[.."Display: mDisplayId=0".len() + next_disp]
        } else {
            tail
        }
    } else {
        dumpsys
    };

    let mut current_focus_seen = false;
    let mut current_focus: Option<(String, String)> = None;
    let mut focused_app: Option<(String, String)> = None;

    for line in scoped.lines() {
        let trimmed = line.trim();
        if !current_focus_seen && trimmed.contains("mCurrentFocus=") {
            current_focus_seen = true;
            current_focus = extract_pkg_activity(trimmed);
        } else if focused_app.is_none() && trimmed.contains("mFocusedApp=") {
            focused_app = extract_pkg_activity(trimmed);
        }
    }

    if current_focus_seen {
        match current_focus {
            None => ForegroundState::Transitioning {
                target_package: focused_app.map(|(pkg, _)| pkg),
            },
            Some((cur_pkg, cur_act)) => {
                if let Some((app_pkg, _)) = focused_app
                    && app_pkg != cur_pkg
                {
                    return ForegroundState::Transitioning {
                        target_package: Some(app_pkg),
                    };
                }
                ForegroundState::Settled {
                    package: cur_pkg,
                    activity: Some(cur_act),
                }
            }
        }
    } else if let Some((app_pkg, _)) = focused_app {
        ForegroundState::Transitioning {
            target_package: Some(app_pkg),
        }
    } else {
        ForegroundState::Unknown
    }
}

fn find_primary_display_section(dumpsys: &str) -> Option<usize> {
    const NEEDLE: &str = "Display: mDisplayId=0";
    let mut from = 0;
    while let Some(rel) = dumpsys[from..].find(NEEDLE) {
        let idx = from + rel;
        let next_byte = dumpsys.as_bytes().get(idx + NEEDLE.len());
        if !next_byte.is_some_and(u8::is_ascii_digit) {
            return Some(idx);
        }
        from = idx + NEEDLE.len();
    }
    None
}

fn extract_pkg_activity(line: &str) -> Option<(String, String)> {
    // Typical formats:
    //   mCurrentFocus=Window{abc u0 com.android.settings/com.android.settings.Settings}
    //   mFocusedApp=ActivityRecord{abc u0 com.taobao.taobao/.TaoMainActivity t12}
    for token in line.split(|c: char| c.is_whitespace() || c == '{' || c == '}') {
        if let Some((pkg, act)) = token.split_once('/')
            && !pkg.is_empty()
            && !act.is_empty()
            && pkg.contains('.')
            && !pkg.contains(':')
            && pkg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
        {
            return Some((pkg.to_owned(), act.to_owned()));
        }
    }
    None
}

/// Validates PNG 8-byte magic, 32 MiB ceiling, and IHDR chunk width/height without needing
/// full pixel decompression on the ADB hot path.
pub fn validate_png_screenshot(
    serial: &str,
    bytes: Vec<u8>,
) -> Result<AndroidScreenshot, AndroidError> {
    if bytes.len() > MAX_SCREENSHOT_BYTES {
        return Err(AndroidError::Protocol(format!(
            "adb screencap for '{serial}' exceeded {MAX_SCREENSHOT_BYTES} bytes (got {})",
            bytes.len()
        )));
    }
    if bytes.len() < 24 || bytes[..8] != PNG_MAGIC {
        return Err(AndroidError::Protocol(format!(
            "adb screencap for '{serial}' did not return valid PNG header (len={})",
            bytes.len()
        )));
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len < 13 || &bytes[12..16] != b"IHDR" {
        return Err(AndroidError::Protocol(format!(
            "adb screencap for '{serial}' missing valid PNG IHDR chunk"
        )));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err(AndroidError::Protocol(format!(
            "adb screencap for '{serial}' reported zero PNG dimensions ({width}x{height})"
        )));
    }
    Ok(AndroidScreenshot {
        serial: serial.to_owned(),
        width,
        height,
        png_bytes: bytes,
    })
}

/// Parses Android UIAutomator XML (`[left,top][right,bottom]` bounds) via `roxmltree`.
pub fn parse_uiautomator_xml(xml: &str) -> Result<Vec<A11yNode>, AndroidError> {
    let start = xml.find("<?xml").or_else(|| xml.find("<hierarchy")).unwrap_or(0);
    let cleaned = xml[start..].trim();
    if cleaned.is_empty() {
        return Err(AndroidError::Protocol(
            "uiautomator returned empty XML hierarchy".to_owned(),
        ));
    }
    let doc = roxmltree::Document::parse(cleaned)
        .map_err(|err| AndroidError::Protocol(format!("failed parsing uiautomator XML: {err}")))?;
    let mut nodes = Vec::new();
    for node in doc.descendants() {
        if node.tag_name().name() != "node" {
            continue;
        }
        let bounds = node
            .attribute("bounds")
            .and_then(parse_android_bounds)
            .unwrap_or([0, 0, 0, 0]);
        nodes.push(A11yNode {
            text: node.attribute("text").unwrap_or_default().to_owned(),
            content_desc: node.attribute("content-desc").unwrap_or_default().to_owned(),
            resource_id: node.attribute("resource-id").unwrap_or_default().to_owned(),
            class_name: node.attribute("class").unwrap_or_default().to_owned(),
            package_name: node.attribute("package").unwrap_or_default().to_owned(),
            bounds,
            clickable: node.attribute("clickable") == Some("true"),
            enabled: node.attribute("enabled") != Some("false"),
            checked: node.attribute("checked") == Some("true"),
            focused: node.attribute("focused") == Some("true"),
        });
    }
    Ok(nodes)
}

fn parse_android_bounds(raw: &str) -> Option<[i32; 4]> {
    let trimmed = raw.trim().strip_prefix('[')?.strip_suffix(']')?;
    let (first, second) = trimmed.split_once("][")?;
    let (l, t) = first.split_once(',')?;
    let (r, b) = second.split_once(',')?;
    Some([
        l.trim().parse().ok()?,
        t.trim().parse().ok()?,
        r.trim().parse().ok()?,
        b.trim().parse().ok()?,
    ])
}

/// Resolves `phone:auto` or an explicit phone target against canonical online devices.
///
/// Rules (aligned with `unified_dive_design_63a.md` §4.2 & §5.2):
/// - If already bound (`locked_canonical = Some(serial)`), NEVER silently switches to another phone
///   when the bound phone disconnects; returns `AndroidError::Offline`.
/// - Otherwise for `phone:auto`: prefers `selected_canonical` if online -> sole online device ->
///   returns `AndroidError::AmbiguousTarget` listing all online candidates when >= 2 phones exist
///   and none is selected (NEVER picks the first phone blindly).
pub fn resolve_phone_target<'a>(
    requested: &str,
    devices: &'a [CanonicalAndroidDevice],
    selected_canonical: Option<&str>,
    locked_canonical: Option<&str>,
) -> Result<&'a CanonicalAndroidDevice, AndroidError> {
    let trimmed = requested.trim();
    let is_auto = trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("phone:auto")
        || trimmed.eq_ignore_ascii_case("android:auto")
        || trimmed.eq_ignore_ascii_case("auto");

    if !is_auto {
        if let Some(dev) = devices
            .iter()
            .find(|d| d.matches_identifier(trimmed) && d.has_verified_online_endpoint())
            .or_else(|| devices.iter().find(|d| d.matches_identifier(trimmed) && d.is_online()))
            .or_else(|| devices.iter().find(|d| d.matches_identifier(trimmed)))
        {
            if dev.is_online() {
                return Ok(dev);
            }
            return Err(AndroidError::Offline {
                target_id: dev.target_key.clone(),
                reason: "requested Android device has no online ADB endpoint".to_owned(),
            });
        }
        return Err(AndroidError::Offline {
            target_id: trimmed.to_owned(),
            reason: "requested Android device is not attached".to_owned(),
        });
    }

    if let Some(locked) = locked_canonical {
        let locked_serial = locked
            .trim()
            .strip_prefix("phone:")
            .or_else(|| locked.trim().strip_prefix("android:"))
            .unwrap_or(locked.trim());
        // A reusable wireless IP:port address can NEVER serve as a physical identity lock,
        // and locked continuation matches ONLY `canonical_serial` (never volatile endpoint aliases).
        if !locked_serial.is_empty()
            && !is_wireless_tcp_address(locked_serial)
            && let Some(dev) = devices.iter().find(|d| {
                d.canonical_serial == locked_serial && d.has_verified_online_endpoint()
            })
        {
            return Ok(dev);
        }
        return Err(AndroidError::Offline {
            target_id: if locked.starts_with("phone:") {
                locked.to_owned()
            } else {
                format!("phone:{locked}")
            },
            reason: "bound Android device went offline or failed hardware identity verification; refusing to silently switch to another phone"
                .to_owned(),
        });
    }

    // `phone:auto` only hands out devices with verified physical identity (online USB or online
    // wireless endpoint proven via `ro.serialno`), NEVER a reusable unverified `IP:port`.
    let online: Vec<&CanonicalAndroidDevice> = devices
        .iter()
        .filter(|d| d.has_verified_online_identity())
        .collect();
    if online.is_empty() {
        return Err(AndroidError::Offline {
            target_id: "phone:auto".to_owned(),
            reason: "no hardware-verified online Android devices attached".to_owned(),
        });
    }

    if let Some(sel) = selected_canonical
        && let Some(dev) = online.iter().copied().find(|d| d.matches_identifier(sel))
    {
        return Ok(dev);
    }

    if online.len() == 1 {
        return Ok(online[0]);
    }

    Err(AndroidError::AmbiguousTarget {
        requested: "phone:auto".to_owned(),
        candidates: online.iter().map(|d| d.target_key.clone()).collect(),
    })
}

#[derive(Clone, Debug)]
struct CachedSerial {
    canonical: String,
    verified: bool,
    at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemporaryImeChange {
    pub original_ime: String,
    pub temporary_ime: String,
    /// `true` ONLY when this tool itself ran `ime enable <temporary_ime>` on an IME that
    /// was previously disabled; when `false`, restoration switches back to `original_ime`
    /// without disabling `temporary_ime`.
    pub was_enabled_by_tool: bool,
}

/// Pure Rust Android ADB driver client covering lifecycle, hardware identity
/// canonicalization, lockscreen/IME/shell, and Tier-S-gated accessibility tree.
#[derive(Clone)]
pub struct AndroidAdbClient {
    executor: Arc<dyn AdbExecutor>,
    timeout: Duration,
    custom_timeout: bool,
    serial_cache: Arc<RwLock<HashMap<(String, String), CachedSerial>>>,
    attached_usb_sessions: Arc<RwLock<BTreeSet<String>>>,
    temporary_ime_changes: Arc<RwLock<HashMap<String, TemporaryImeChange>>>,
}

impl AndroidAdbClient {
    /// Creates a client targeting an explicit `adb` binary path.
    #[must_use]
    pub fn from_adb_path(adb_path: impl Into<PathBuf>) -> Self {
        Self::with_executor(Arc::new(SystemAdbExecutor::new(adb_path)))
    }

    /// Discovers `adb` using [`discover_adb_path`] and returns a client if found.
    #[must_use]
    pub fn discover(options: &AdbDiscoveryOptions) -> Option<(Self, AdbPathResolution)> {
        let resolved = discover_adb_path(options)?;
        let client = Self::from_adb_path(&resolved.path);
        Some((client, resolved))
    }

    /// Creates a client backed by a custom [`AdbExecutor`] (ideal for mock tests).
    #[must_use]
    pub fn with_executor(executor: Arc<dyn AdbExecutor>) -> Self {
        Self {
            executor,
            timeout: Duration::from_millis(DEFAULT_ADB_TIMEOUT_MS),
            custom_timeout: false,
            serial_cache: Arc::new(RwLock::new(HashMap::new())),
            attached_usb_sessions: Arc::new(RwLock::new(BTreeSet::new())),
            temporary_ime_changes: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Overrides the per-command ADB timeout (pass `Duration::ZERO` for no timeout).
    /// Also applies to `push_file` and `install_apk` when explicitly configured.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.custom_timeout = true;
        self
    }

    /// Returns the underlying `adb` executable path when backed by [`SystemAdbExecutor`].
    #[must_use]
    pub fn adb_path(&self) -> Option<&Path> {
        self.executor.adb_path()
    }

    /// Returns the underlying executor handle.
    #[must_use]
    pub fn executor(&self) -> &Arc<dyn AdbExecutor> {
        &self.executor
    }

    /// Marks a USB serial as having an active logical session.
    pub fn attach_usb_session(&self, usb_serial: &str) {
        self.attached_usb_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(usb_serial.to_owned());
    }

    /// Detaches ONLY the local logical USB session without calling `adb disconnect`,
    /// preserving any co-existing wireless endpoint on the same or another phone.
    pub fn detach_usb_session(&self, usb_serial: &str) -> bool {
        self.attached_usb_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(usb_serial)
    }

    /// Lists currently attached logical USB sessions.
    #[must_use]
    pub fn active_usb_sessions(&self) -> BTreeSet<String> {
        self.attached_usb_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Pairs a wireless debugging endpoint via official `adb pair <address>`, passing
    /// `code` ONLY through stdin (never argv, never logs, never disk) and scrubbing
    /// all outputs/errors of `code`.
    pub async fn pair(
        &self,
        address: &str,
        code: &str,
        cancel: CancellationToken,
    ) -> Result<PairReceipt, AndroidError> {
        let addr = validate_wireless_address(address)?;
        let secret_code = validate_pairing_code(code)?;
        let args = vec!["pair".to_owned(), addr.clone()];
        let stdin_line = format!("{secret_code}\n");

        let out = self
            .executor
            .run_adb(&args, Some(stdin_line.as_bytes()), self.timeout, cancel)
            .await
            .map_err(|err| err.redacted(&secret_code))?;

        let combined = redact_secret(
            &format!("{}\n{}", out.stdout_string(), out.stderr),
            &secret_code,
        );
        let lower = combined.to_ascii_lowercase();
        let failed_text = lower.contains("failed:") || lower.contains("error:");
        let paired = out.succeeded() && !failed_text && lower.contains("successfully paired");

        if !paired {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb pair {addr} failed (exit {:?}): {}",
                out.status_code,
                combined.trim()
            )));
        }

        tracing::info!(address = %addr, "android wireless pairing succeeded");
        Ok(PairReceipt {
            address: addr,
            paired: true,
            detail: combined.trim().to_owned(),
        })
    }

    /// Connects a wireless ADB endpoint (`adb connect <address>`) and ALWAYS
    /// re-enumerates `adb devices -l` to verify actual authorization / online status.
    pub async fn connect_wireless(
        &self,
        address: &str,
        cancel: CancellationToken,
    ) -> Result<ConnectReceipt, AndroidError> {
        let addr = validate_wireless_address(address)?;
        let args = vec!["connect".to_owned(), addr.clone()];
        let out = self
            .executor
            .run_adb(&args, None, self.timeout, cancel.clone())
            .await?;

        let raw_devices = self.list_raw_devices(cancel.clone()).await?;
        let Some(record) = raw_devices.into_iter().find(|r| r.serial == addr) else {
            let stdout = out.stdout_string();
            let reason = [stdout.trim(), out.stderr.trim()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("endpoint did not appear in `adb devices -l` after `adb connect`")
                .to_owned();
            return Err(AndroidError::Offline {
                target_id: format!("phone:{addr}"),
                reason,
            });
        };

        let canonical_serial = if record.state.is_online() {
            Some(self.resolve_canonical_serial(&record, cancel).await.0)
        } else {
            None
        };

        let detail = match record.state {
            AdbDeviceState::Device => format!("connected and RSA-authorized as {}", record.serial),
            AdbDeviceState::Unauthorized => {
                "endpoint connected in ADB but awaits on-device RSA debugging authorization"
                    .to_owned()
            }
            AdbDeviceState::Offline => "endpoint listed by ADB in offline state".to_owned(),
            AdbDeviceState::Other => format!("endpoint listed in state '{}'", record.raw_state),
        };

        Ok(ConnectReceipt {
            address: addr,
            adb_state: record.state,
            raw_state: record.raw_state,
            authorized: record.state == AdbDeviceState::Device,
            // Connection + `adb devices` never proves unlocked/verified input controllability.
            controllable: false,
            canonical_serial,
            detail,
        })
    }

    /// Disconnects ONE specific wireless endpoint (`adb disconnect <address>`).
    ///
    /// Rejects empty addresses and USB serials so bare `adb disconnect` is never
    /// executed and unrelated USB/wireless connections are never killed.
    pub async fn disconnect_wireless(
        &self,
        address: &str,
        cancel: CancellationToken,
    ) -> Result<DisconnectReceipt, AndroidError> {
        let trimmed = address.trim();
        if trimmed.is_empty() {
            return Err(AndroidError::InvalidArguments(
                "disconnect_wireless requires a non-empty wireless address; refusing bare `adb disconnect`"
                    .to_owned(),
            ));
        }
        let is_mdns = extract_canonical_mdns_serial(trimmed).is_some()
            || trimmed.contains("._adb-tls-");
        if !is_mdns && !is_wireless_tcp_address(trimmed) {
            return Err(AndroidError::InvalidArguments(format!(
                "'{trimmed}' is not a wireless endpoint; use detach_usb_session for USB devices"
            )));
        }
        validate_android_serial(trimmed)?;

        let args = vec!["disconnect".to_owned(), trimmed.to_owned()];
        let out = self
            .executor
            .run_adb(&args, None, self.timeout, cancel.clone())
            .await?;

        self.serial_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(serial, _), _| serial != trimmed);

        let after = self.list_raw_devices(cancel).await?;
        let still_present = after.iter().any(|r| r.serial == trimmed);
        let detail = format!(
            "{} {}",
            out.stdout_string().trim(),
            out.stderr.trim()
        )
        .trim()
        .to_owned();

        Ok(DisconnectReceipt {
            address: trimmed.to_owned(),
            disconnected: out.succeeded() && !still_present,
            remaining_endpoints: after.len(),
            detail,
        })
    }

    /// Runs `adb devices -l` and returns raw endpoint records.
    pub async fn list_raw_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<RawAdbDeviceRecord>, AndroidError> {
        let args = vec!["devices".to_owned(), "-l".to_owned()];
        let out = self.executor.run_adb(&args, None, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb devices -l failed (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(parse_adb_devices_l(&out.stdout_string()))
    }

    /// Queries `ro.serialno` (fallback `ro.boot.serialno`) to obtain a device's
    /// canonical hardware serial so USB and wireless endpoints merge onto one entity.
    ///
    /// Cache entries are strictly keyed by `(adb_serial, transport_id)` so port/address
    /// reuse across reconnects or different physical devices never reuses a stale identity.
    /// mDNS serial strings are treated ONLY as unverified clues when offline or when
    /// `getprop` cannot be read.
    async fn resolve_canonical_serial(
        &self,
        record: &RawAdbDeviceRecord,
        cancel: CancellationToken,
    ) -> (String, bool) {
        if record.state.is_online() {
            if let Some(ref tid) = record.transport_id {
                let cache = self.serial_cache.read().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.get(&(record.serial.clone(), tid.clone()))
                    && entry.at.elapsed() < DEFAULT_SERIAL_CACHE_TTL
                {
                    return (entry.canonical.clone(), entry.verified);
                }
            }

            let prop_timeout = if self.timeout.is_zero() {
                Duration::ZERO
            } else {
                self.timeout.min(Duration::from_secs(2))
            };

            for prop in ["ro.serialno", "ro.boot.serialno"] {
                let args = vec![
                    "-s".to_owned(),
                    record.serial.clone(),
                    "shell".to_owned(),
                    "getprop".to_owned(),
                    prop.to_owned(),
                ];
                if let Ok(out) = self
                    .executor
                    .run_adb(&args, None, prop_timeout, cancel.clone())
                    .await
                    && out.succeeded()
                {
                    let hw = out
                        .stdout_string()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    if !hw.is_empty()
                        && hw != "unknown"
                        && validate_android_serial(&hw).is_ok()
                        && !is_wireless_tcp_address(&hw)
                    {
                        if let Some(ref tid) = record.transport_id {
                            self.serial_cache
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(
                                    (record.serial.clone(), tid.clone()),
                                    CachedSerial {
                                        canonical: hw.clone(),
                                        verified: true,
                                        at: Instant::now(),
                                    },
                                );
                        }
                        return (hw, true);
                    }
                }
            }
        }

        // Online wireless endpoints whose `getprop` probes failed keep their raw endpoint
        // serial (`verified = false`) so unverified mDNS names never claim a physical serial.
        if !record.state.is_online()
            && let Some(mdns_serial) = extract_canonical_mdns_serial(&record.serial)
        {
            return (mdns_serial, false);
        }

        (record.serial.clone(), false)
    }

    /// Enumerates all attached ADB endpoints in parallel and merges USB + wireless endpoints
    /// belonging to the same verified physical device into one [`CanonicalAndroidDevice`].
    ///
    /// Two physical phones with identical resolution (e.g. two 1080x2400 Xiaomis)
    /// always produce two distinct [`CanonicalAndroidDevice`] entries with independent
    /// `input_domain` keys.
    pub async fn discover_canonical_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<CanonicalAndroidDevice>, AndroidError> {
        let raw = self.list_raw_devices(cancel.clone()).await?;

        // Invalidate cache entries for endpoints that disconnected, went offline, or changed transport_id.
        let active_keys: HashSet<(String, String)> = raw
            .iter()
            .filter(|r| r.state.is_online())
            .filter_map(|r| {
                r.transport_id
                    .as_ref()
                    .map(|tid| (r.serial.clone(), tid.clone()))
            })
            .collect();
        self.serial_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, v| active_keys.contains(k) && v.at.elapsed() < DEFAULT_SERIAL_CACHE_TTL);

        // Probe all online endpoints in parallel so slow wireless endpoints do not stall USB discovery.
        let mut resolved: Vec<Option<(String, bool)>> = vec![None; raw.len()];
        let mut probes = JoinSet::new();
        for (idx, rec) in raw.iter().enumerate() {
            if rec.state.is_online() {
                let client = self.clone();
                let rec_cloned = rec.clone();
                let task_cancel = cancel.clone();
                probes.spawn(async move {
                    let res = client.resolve_canonical_serial(&rec_cloned, task_cancel).await;
                    (idx, res)
                });
            } else {
                let fallback = extract_canonical_mdns_serial(&rec.serial)
                    .unwrap_or_else(|| rec.serial.clone());
                resolved[idx] = Some((fallback, false));
            }
        }
        while let Some(joined) = probes.join_next().await {
            if let Ok((idx, res)) = joined {
                resolved[idx] = Some(res);
            }
        }
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "discover_canonical_devices".to_owned(),
            });
        }

        // Merge ONLY hardware-verified endpoints (or physical USB endpoints) by `canonical_serial`.
        // Unverified wireless endpoints stay isolated catalog clues so a verified TCP endpoint
        // never propagates `hardware_verified = true` onto an unverified mDNS endpoint.
        let mut grouped: BTreeMap<(bool, String), CanonicalAndroidDevice> = BTreeMap::new();
        for (idx, rec) in raw.into_iter().enumerate() {
            let (canonical_serial, verified) = resolved[idx]
                .take()
                .unwrap_or_else(|| (rec.serial.clone(), false));
            let is_verified_group = verified || rec.transport == AndroidTransportKind::Usb;
            let group_key = if is_verified_group {
                (false, canonical_serial.clone())
            } else {
                (true, rec.serial.clone())
            };
            let endpoint = AndroidEndpoint {
                adb_serial: rec.serial.clone(),
                transport: rec.transport,
                state: rec.state,
                raw_state: rec.raw_state.clone(),
                transport_id: rec.transport_id.clone(),
                hardware_verified: verified,
            };
            let entry = grouped
                .entry(group_key)
                .or_insert_with(|| CanonicalAndroidDevice {
                    target_key: format!("phone:{canonical_serial}"),
                    canonical_serial: canonical_serial.clone(),
                    input_domain: format!("phone:{canonical_serial}"),
                    hardware_verified: verified,
                    endpoints: Vec::new(),
                    model: rec.model.clone(),
                    product: rec.product.clone(),
                    device: rec.device.clone(),
                    display_size: None,
                });
            entry.hardware_verified |= verified;
            if entry.model.is_none() {
                entry.model = rec.model;
            }
            if entry.product.is_none() {
                entry.product = rec.product;
            }
            if entry.device.is_none() {
                entry.device = rec.device;
            }
            entry.endpoints.push(endpoint);
        }

        Ok(grouped.into_values().collect())
    }

    /// Executes an explicit argv command via `adb -s <serial> shell ...`, with optional
    /// double-quoted `su -c` when `root = true`.
    pub async fn shell(
        &self,
        serial: &str,
        argv: &[String],
        root: bool,
        cancel: CancellationToken,
    ) -> Result<ShellReceipt, AndroidError> {
        validate_android_serial(serial)?;
        let cmd = build_shell_command(argv, root)?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            cmd,
        ];
        let out = self.executor.run_adb(&args, None, self.timeout, cancel).await?;
        let stdout = out.stdout_string();
        let lower_err = format!("{stdout}\n{}", out.stderr).to_ascii_lowercase();
        let root_denied = root
            && !out.succeeded()
            && (lower_err.contains("permission denied")
                || lower_err.contains("not found")
                || lower_err.contains("inaccessible")
                || lower_err.contains("su: "));

        Ok(ShellReceipt {
            serial: serial.to_owned(),
            exit_code: out.status_code,
            stdout,
            stderr: out.stderr,
            stdout_truncated: out.stdout_exceeded_limit,
            root_requested: root,
            root_denied,
        })
    }

    async fn run_raw_shell(
        &self,
        serial: &str,
        shell_args: &[&str],
        cancel: CancellationToken,
    ) -> Result<AdbCommandOutput, AndroidError> {
        validate_android_serial(serial)?;
        let mut args = Vec::with_capacity(shell_args.len() + 3);
        args.push("-s".to_owned());
        args.push(serial.to_owned());
        args.push("shell".to_owned());
        for a in shell_args {
            args.push((*a).to_owned());
        }
        self.executor.run_adb(&args, None, self.timeout, cancel).await
    }

    /// Queries active display size via `wm size` (`Override size` > `Physical size`).
    pub async fn query_display_size(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<(u32, u32), AndroidError> {
        let out = self.run_raw_shell(serial, &["wm", "size"], cancel).await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb wm size failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        let stdout = out.stdout_string();
        parse_wm_size(&stdout).ok_or_else(|| {
            AndroidError::Protocol(format!(
                "unparseable wm size output for '{serial}': {}",
                stdout.trim()
            ))
        })
    }

    /// Queries the live Android build fingerprint/ID (`ro.build.fingerprint` falling back to `ro.build.id`).
    pub async fn query_android_build(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<String, AndroidError> {
        let out = self
            .run_raw_shell(serial, &["getprop", "ro.build.fingerprint"], cancel.clone())
            .await?;
        if out.succeeded() {
            let fp = out.stdout_string().trim().to_owned();
            if !fp.is_empty() {
                return Ok(fp);
            }
        }
        let id_out = self
            .run_raw_shell(serial, &["getprop", "ro.build.id"], cancel)
            .await?;
        check_adb_exit(serial, "getprop ro.build.id", &id_out)?;
        Ok(id_out.stdout_string().trim().to_owned())
    }

    /// Queries live logical display rotation in degrees (`0` / `90` / `180` / `270`) from
    /// `dumpsys input` (`SurfaceOrientation:`). Returns `None` if unavailable.
    pub async fn query_display_rotation(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<Option<u16>, AndroidError> {
        let out = self
            .run_raw_shell(serial, &["dumpsys", "input"], cancel)
            .await?;
        if !out.succeeded() {
            return Ok(None);
        }
        Ok(parse_surface_orientation_deg(&out.stdout_string()))
    }

    /// Reads live power, awake, lockscreen, and secure-keyguard state.
    pub async fn screen_state(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidScreenState, AndroidError> {
        let (power_res, policy_res, wm_res) = tokio::join!(
            self.run_raw_shell(serial, &["dumpsys", "power"], cancel.clone()),
            self.run_raw_shell(serial, &["dumpsys", "window", "policy"], cancel.clone()),
            self.run_raw_shell(serial, &["wm", "size"], cancel),
        );
        let power_out = power_res?;
        check_adb_exit(serial, "dumpsys power", &power_out)?;
        let policy_out = policy_res?;
        check_adb_exit(serial, "dumpsys window policy", &policy_out)?;
        let wm_out = wm_res?;
        check_adb_exit(serial, "wm size", &wm_out)?;

        Ok(parse_android_screen_state(
            &power_out.stdout_string(),
            &policy_out.stdout_string(),
            &wm_out.stdout_string(),
            None,
        ))
    }

    async fn poll_screen_state_until<F>(
        &self,
        serial: &str,
        max_wait: Duration,
        interval: Duration,
        predicate: F,
        cancel: &CancellationToken,
    ) -> Result<AndroidScreenState, AndroidError>
    where
        F: Fn(&AndroidScreenState) -> bool,
    {
        let deadline = Instant::now() + max_wait;
        loop {
            let state = self.screen_state(serial, cancel.clone()).await?;
            if predicate(&state) {
                return Ok(state);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(state);
            }
            sleep_cancellable(interval.min(remaining), cancel, "screen_state_poll").await?;
        }
    }

    /// Wakes the screen and optionally dismisses a NON-SECURE keyguard.
    ///
    /// If the lockscreen is protected by PIN/password/pattern (`secure = true`),
    /// stops immediately BEFORE running `wm dismiss-keyguard` or swiping, and reports
    /// `reason = Some("secure_keyguard")`.
    pub async fn wake(
        &self,
        serial: &str,
        unlock: bool,
        cancel: CancellationToken,
    ) -> Result<WakeOutcome, AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "wake".to_owned(),
            });
        }
        let mut state = self.screen_state(serial, cancel.clone()).await?;
        if !state.awake {
            let out = self
                .run_raw_shell(serial, &["input", "keyevent", "224"], cancel.clone())
                .await?;
            check_adb_exit(serial, "input keyevent 224", &out)?;
            state = self
                .poll_screen_state_until(
                    serial,
                    Duration::from_millis(600),
                    Duration::from_millis(50),
                    |s| s.awake,
                    &cancel,
                )
                .await?;
        }
        if !unlock {
            let reason = if state.showing.is_none() {
                Some("keyguard_state_unknown".to_owned())
            } else if state.secure.is_none() {
                Some("keyguard_security_unknown".to_owned())
            } else {
                None
            };
            let unlocked = reason.is_none() && !state.locked;
            return Ok(WakeOutcome {
                unlocked,
                reason,
                state,
            });
        }
        if state.showing.is_none() {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("keyguard_state_unknown".to_owned()),
            });
        }
        if state.secure.is_none() {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("keyguard_security_unknown".to_owned()),
            });
        }
        if !state.locked {
            return Ok(WakeOutcome {
                state,
                unlocked: true,
                reason: None,
            });
        }
        if state.secure == Some(true) {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("secure_keyguard".to_owned()),
            });
        }

        let dismiss_out = self
            .run_raw_shell(serial, &["wm", "dismiss-keyguard"], cancel.clone())
            .await?;
        if !dismiss_out.succeeded() && is_offline_stderr(&dismiss_out.stderr) {
            check_adb_exit(serial, "wm dismiss-keyguard", &dismiss_out)?;
        }
        state = self
            .poll_screen_state_until(
                serial,
                Duration::from_millis(300),
                Duration::from_millis(50),
                |s| !s.locked,
                &cancel,
            )
            .await?;
        if state.showing.is_none() {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("keyguard_state_unknown".to_owned()),
            });
        }
        if state.secure.is_none() {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("keyguard_security_unknown".to_owned()),
            });
        }
        if !state.locked {
            return Ok(WakeOutcome {
                state,
                unlocked: true,
                reason: None,
            });
        }
        if state.secure == Some(true) {
            return Ok(WakeOutcome {
                state,
                unlocked: false,
                reason: Some("secure_keyguard".to_owned()),
            });
        }

        let x = (state.width / 2).to_string();
        let y_start = ((state.height as f64) * 0.82).round().to_string();
        let y_end = ((state.height as f64) * 0.25).round().to_string();
        let swipe_out = self
            .run_raw_shell(
                serial,
                &["input", "swipe", &x, &y_start, &x, &y_end, "200"],
                cancel.clone(),
            )
            .await?;
        check_adb_exit(serial, "input swipe unlock", &swipe_out)?;
        state = self
            .poll_screen_state_until(
                serial,
                Duration::from_millis(500),
                Duration::from_millis(50),
                |s| !s.locked,
                &cancel,
            )
            .await?;
        if state.locked && state.showing == Some(true) && state.secure == Some(false) {
            let menu_out = self
                .run_raw_shell(serial, &["input", "keyevent", "82"], cancel.clone())
                .await?;
            check_adb_exit(serial, "input keyevent 82", &menu_out)?;
            state = self
                .poll_screen_state_until(
                    serial,
                    Duration::from_millis(350),
                    Duration::from_millis(50),
                    |s| !s.locked,
                    &cancel,
                )
                .await?;
        }
        let reason = if state.showing.is_none() {
            Some("keyguard_state_unknown".to_owned())
        } else if state.secure.is_none() {
            Some("keyguard_security_unknown".to_owned())
        } else if state.locked {
            Some("keyguard_remained_locked".to_owned())
        } else {
            None
        };
        let unlocked = reason.is_none() && !state.locked;
        Ok(WakeOutcome {
            unlocked,
            reason,
            state,
        })
    }

    /// Puts the screen to sleep (`KEYCODE_SLEEP = 223`) and reads back power state.
    pub async fn sleep(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidScreenState, AndroidError> {
        let out = self
            .run_raw_shell(serial, &["input", "keyevent", "223"], cancel.clone())
            .await?;
        check_adb_exit(serial, "input keyevent 223", &out)?;
        self.poll_screen_state_until(
            serial,
            Duration::from_millis(500),
            Duration::from_millis(50),
            |s| !s.awake,
            &cancel,
        )
        .await
    }

    /// Queries the current default IME and installed IME IDs.
    pub async fn query_ime(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<ImeState, AndroidError> {
        let cur_out = self
            .run_raw_shell(
                serial,
                &["settings", "get", "secure", "default_input_method"],
                cancel.clone(),
            )
            .await?;
        check_adb_exit(serial, "settings get default_input_method", &cur_out)?;
        let list_out = self
            .run_raw_shell(serial, &["ime", "list", "-s"], cancel)
            .await?;
        check_adb_exit(serial, "ime list -s", &list_out)?;
        let current = cur_out.stdout_string().trim().to_owned();
        let installed = list_out
            .stdout_string()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(ImeState { current, installed })
    }

    /// Explicitly switches the active IME (POSIX single-quoted to protect inner-class `$`
    /// identifiers) and reads back the resulting `default_input_method`.
    pub async fn set_ime(
        &self,
        serial: &str,
        ime_id: &str,
        cancel: CancellationToken,
    ) -> Result<ImeState, AndroidError> {
        let trimmed = ime_id.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.chars().any(char::is_whitespace)
            || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
        {
            return Err(AndroidError::InvalidArguments(
                "ime_id must be a non-empty printable identifier without whitespace".to_owned(),
            ));
        }
        let cmd = build_shell_command(
            &["ime".to_owned(), "set".to_owned(), trimmed.to_owned()],
            false,
        )?;
        let out = self.run_raw_shell(serial, &[&cmd], cancel.clone()).await?;
        check_adb_exit(serial, "ime set", &out)?;
        self.query_ime(serial, cancel).await
    }

    /// Records that this tool temporarily switched `serial` from `original_ime` to
    /// `temporary_ime` without having enabled `temporary_ime` itself (so restoration
    /// switches back via `ime set` without disabling an already-enabled IME).
    pub fn record_temporary_ime_change(
        &self,
        serial: &str,
        original_ime: impl Into<String>,
        temporary_ime: impl Into<String>,
    ) {
        self.record_temporary_ime_change_with_enabled(serial, original_ime, temporary_ime, false);
    }

    /// Records a temporary IME switch with explicit `was_enabled_by_tool` tracking.
    pub fn record_temporary_ime_change_with_enabled(
        &self,
        serial: &str,
        original_ime: impl Into<String>,
        temporary_ime: impl Into<String>,
        was_enabled_by_tool: bool,
    ) {
        self.temporary_ime_changes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                serial.to_owned(),
                TemporaryImeChange {
                    original_ime: original_ime.into(),
                    temporary_ime: temporary_ime.into(),
                    was_enabled_by_tool,
                },
            );
    }

    /// Returns `true` if `serial` has an unrestored temporary IME change recorded by this tool.
    #[must_use]
    pub fn has_pending_temporary_ime_change(&self, serial: &str) -> bool {
        self.temporary_ime_changes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(serial)
    }

    /// Restores ONLY a temporary IME change previously recorded by this tool on `serial`.
    ///
    /// - Zero ADB calls when this tool never changed the IME on `serial`.
    /// - If the user already switched away from `temporary_ime`, clears the pending record
    ///   and leaves the user's current IME untouched (`reason: "user_switched_ime"`).
    /// - Prefers restoring the exact recorded `original_ime` (when installed) and disables
    ///   ONLY `temporary_ime` after readback confirms the switch applied.
    pub async fn ensure_clean_ime_if_tool_changed(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<EnsureCleanImeOutcome, AndroidError> {
        let pending = self
            .temporary_ime_changes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial)
            .cloned();
        let Some(change) = pending else {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: String::new(),
                current: String::new(),
                restored: None,
                reason: Some("no_tool_ime_change".to_owned()),
            });
        };

        let ime = self.query_ime(serial, cancel.clone()).await?;
        if ime.current != change.temporary_ime {
            self.temporary_ime_changes
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(serial);
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current.clone(),
                current: ime.current,
                restored: None,
                reason: Some("user_switched_ime".to_owned()),
            });
        }

        let target = if !change.original_ime.is_empty()
            && ime.installed.iter().any(|id| id == &change.original_ime)
        {
            change.original_ime.clone()
        } else if let Some(fallback) = ime
            .installed
            .iter()
            .find(|id| *id != &change.temporary_ime && !is_adb_ime(id))
            .cloned()
        {
            fallback
        } else {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current.clone(),
                current: ime.current,
                restored: None,
                reason: Some("no_alternative_ime".to_owned()),
            });
        };

        let set_cmd = build_shell_command(
            &["ime".to_owned(), "set".to_owned(), target.clone()],
            false,
        )?;
        let set_out = self
            .run_raw_shell(serial, &[&set_cmd], cancel.clone())
            .await?;
        check_adb_exit(serial, &format!("ime set {target}"), &set_out)?;

        let readback = self.query_ime(serial, cancel.clone()).await?;
        if readback.current != target {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current,
                current: readback.current,
                restored: None,
                reason: Some("ime_switch_not_applied".to_owned()),
            });
        }

        if change.was_enabled_by_tool {
            let disable_cmd = build_shell_command(
                &[
                    "ime".to_owned(),
                    "disable".to_owned(),
                    change.temporary_ime.clone(),
                ],
                false,
            )?;
            let disable_out = self
                .run_raw_shell(serial, &[&disable_cmd], cancel)
                .await?;
            check_adb_exit(
                serial,
                &format!("ime disable {}", change.temporary_ime),
                &disable_out,
            )?;
        }
        self.temporary_ime_changes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(serial);
        Ok(EnsureCleanImeOutcome {
            changed: true,
            previous: change.temporary_ime,
            current: readback.current,
            restored: Some(target),
            reason: None,
        })
    }

    /// Restores a native system IME if `AdbKeyboard`/`AdbIME` is currently active.
    ///
    /// Never disables the current IME when no alternative IME is installed OR when the
    /// readback after `ime set` shows the switch did not take effect.
    pub async fn ensure_clean_ime(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<EnsureCleanImeOutcome, AndroidError> {
        let ime = self.query_ime(serial, cancel.clone()).await?;
        if !is_adb_ime(&ime.current) {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current.clone(),
                current: ime.current,
                restored: None,
                reason: None,
            });
        }
        let Some(restored) = ime
            .installed
            .iter()
            .find(|id| !is_adb_ime(id))
            .cloned()
        else {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current.clone(),
                current: ime.current,
                restored: None,
                reason: Some("no_alternative_ime".to_owned()),
            });
        };

        let set_cmd = build_shell_command(
            &["ime".to_owned(), "set".to_owned(), restored.clone()],
            false,
        )?;
        let set_out = self
            .run_raw_shell(serial, &[&set_cmd], cancel.clone())
            .await?;
        check_adb_exit(serial, &format!("ime set {restored}"), &set_out)?;

        // Verify the restored IME actually took effect BEFORE disabling the previous ADB IME.
        let readback = self.query_ime(serial, cancel.clone()).await?;
        if readback.current != restored || is_adb_ime(&readback.current) {
            return Ok(EnsureCleanImeOutcome {
                changed: false,
                previous: ime.current,
                current: readback.current,
                restored: None,
                reason: Some("ime_switch_not_applied".to_owned()),
            });
        }

        let disable_cmd = build_shell_command(
            &["ime".to_owned(), "disable".to_owned(), ime.current.clone()],
            false,
        )?;
        let disable_out = self
            .run_raw_shell(serial, &[&disable_cmd], cancel)
            .await?;
        check_adb_exit(serial, &format!("ime disable {}", ime.current), &disable_out)?;
        Ok(EnsureCleanImeOutcome {
            changed: true,
            previous: ime.current,
            current: readback.current,
            restored: Some(restored),
            reason: None,
        })
    }

    /// Queries the current foreground package/activity via `dumpsys window displays`
    /// (Android 14+ / HyperOS place `mCurrentFocus` and `mFocusedApp` under `displays`).
    pub async fn current_foreground(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<ForegroundState, AndroidError> {
        let out = self
            .run_raw_shell(serial, &["dumpsys", "window", "displays"], cancel.clone())
            .await?;
        if out.succeeded() {
            let fg = parse_foreground_from_dumpsys(&out.stdout_string());
            if !matches!(fg, ForegroundState::Unknown) {
                return Ok(fg);
            }
        }
        let fallback = self
            .run_raw_shell(serial, &["dumpsys", "window"], cancel)
            .await?;
        if !fallback.succeeded() {
            return Ok(ForegroundState::Unknown);
        }
        Ok(parse_foreground_from_dumpsys(&fallback.stdout_string()))
    }

    /// Launches an installed Android app by package name via `monkey`.
    pub async fn launch_app(
        &self,
        serial: &str,
        package: &str,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let pkg = package.trim();
        if pkg.is_empty()
            || !pkg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
        {
            return Err(AndroidError::InvalidArguments(format!(
                "invalid Android package name '{pkg}'"
            )));
        }
        let out = self
            .run_raw_shell(
                serial,
                &[
                    "monkey",
                    "-p",
                    pkg,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
                cancel,
            )
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "failed launching package '{pkg}' on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Opens a URL/deep-link via `am start -a android.intent.action.VIEW -d <url>`.
    pub async fn open_url(
        &self,
        serial: &str,
        url: &str,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let trimmed = url.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
            return Err(AndroidError::InvalidArguments(
                "url must be non-empty without control characters".to_owned(),
            ));
        }
        let quoted = posix_single_quote(trimmed);
        let cmd = format!("am start -a android.intent.action.VIEW -d {quoted}");
        let out = self.run_raw_shell(serial, &[&cmd], cancel).await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "failed opening URL on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Sets device rotation mode via `settings put system accelerometer_rotation` / `user_rotation`.
    pub async fn set_rotation(
        &self,
        serial: &str,
        rotation: DeviceRotation,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        match rotation {
            DeviceRotation::Auto => {
                let out = self
                    .run_raw_shell(
                        serial,
                        &["settings", "put", "system", "accelerometer_rotation", "1"],
                        cancel,
                    )
                    .await?;
                check_adb_exit(serial, "settings put accelerometer_rotation 1", &out)?;
            }
            fixed => {
                let val = match fixed {
                    DeviceRotation::Portrait => "0",
                    DeviceRotation::Landscape => "1",
                    DeviceRotation::ReversePortrait => "2",
                    DeviceRotation::ReverseLandscape => "3",
                    DeviceRotation::Auto => unreachable!(),
                };
                let out1 = self
                    .run_raw_shell(
                        serial,
                        &["settings", "put", "system", "accelerometer_rotation", "0"],
                        cancel.clone(),
                    )
                    .await?;
                check_adb_exit(serial, "settings put accelerometer_rotation 0", &out1)?;
                let out2 = self
                    .run_raw_shell(
                        serial,
                        &["settings", "put", "system", "user_rotation", val],
                        cancel,
                    )
                    .await?;
                check_adb_exit(serial, "settings put user_rotation", &out2)?;
            }
        }
        Ok(())
    }

    /// Expands or collapses the Android notification / quick-settings shade.
    pub async fn control_shade(
        &self,
        serial: &str,
        action: ShadeAction,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let sub = match action {
            ShadeAction::ExpandNotifications => "expand-notifications",
            ShadeAction::ExpandSettings => "expand-settings",
            ShadeAction::Collapse => "collapse",
        };
        let out = self
            .run_raw_shell(serial, &["cmd", "statusbar", sub], cancel)
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "statusbar {sub} failed on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Sets system light/dark appearance via `cmd uimode night`.
    pub async fn set_appearance(
        &self,
        serial: &str,
        mode: AppearanceMode,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let val = match mode {
            AppearanceMode::Light => "no",
            AppearanceMode::Dark => "yes",
            AppearanceMode::Auto => "auto",
        };
        let out = self
            .run_raw_shell(serial, &["cmd", "uimode", "night", val], cancel)
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "uimode night {val} failed on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Captures a PNG screenshot via `adb -s <serial> exec-out screencap -p`.
    pub async fn screenshot_png(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidScreenshot, AndroidError> {
        validate_android_serial(serial)?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "exec-out".to_owned(),
            "screencap".to_owned(),
            "-p".to_owned(),
        ];
        let out = self.executor.run_adb(&args, None, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb screencap failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        if out.stdout_exceeded_limit {
            return Err(AndroidError::Protocol(format!(
                "adb screencap for '{serial}' exceeded {MAX_SCREENSHOT_BYTES} bytes"
            )));
        }
        validate_png_screenshot(serial, out.stdout)
    }

    /// Dispatches a direct ADB `input tap <x> <y>`.
    pub async fn input_tap(
        &self,
        serial: &str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let xs = x.to_string();
        let ys = y.to_string();
        let out = self
            .run_raw_shell(serial, &["input", "tap", &xs, &ys], cancel)
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb input tap failed on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Dispatches a direct ADB `input swipe <x1> <y1> <x2> <y2> [duration_ms]`.
    /// When `duration_ms == 0`, omits the duration argument so Android uses its default.
    pub async fn input_swipe(
        &self,
        serial: &str,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let x1s = x1.to_string();
        let y1s = y1.to_string();
        let x2s = x2.to_string();
        let y2s = y2.to_string();
        let out = if duration_ms == 0 {
            self.run_raw_shell(serial, &["input", "swipe", &x1s, &y1s, &x2s, &y2s], cancel)
                .await?
        } else {
            let ds = duration_ms.to_string();
            self.run_raw_shell(
                serial,
                &["input", "swipe", &x1s, &y1s, &x2s, &y2s, &ds],
                cancel,
            )
            .await?
        };
        check_adb_exit(serial, "input swipe", &out)?;
        Ok(())
    }

    /// Dispatches `adb shell input keyevent <keycode>`.
    pub async fn input_keyevent(
        &self,
        serial: &str,
        keycode: &str,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let validated = validate_android_keyevent(keycode)?;
        let out = self
            .run_raw_shell(serial, &["input", "keyevent", &validated], cancel)
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb input keyevent failed on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Dispatches `adb shell input text <encoded>`.
    pub async fn input_text(
        &self,
        serial: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        let encoded = encode_android_input_text(text)?;
        let out = self
            .run_raw_shell(serial, &["input", "text", &encoded], cancel)
            .await?;
        if !out.succeeded() {
            return Err(AndroidError::ExecutionFailed(format!(
                "adb input text failed on '{serial}': {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Pushes a local file to the Android device via `adb -s <serial> push`.
    /// Uses a generous 60 s default timeout unless overridden via [`Self::with_timeout`]
    /// (including `Duration::ZERO` for no timeout).
    pub async fn push_file(
        &self,
        serial: &str,
        local_path: &Path,
        remote_path: &str,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        validate_android_serial(serial)?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "push".to_owned(),
            local_path.to_string_lossy().into_owned(),
            remote_path.to_owned(),
        ];
        let timeout = if self.custom_timeout {
            self.timeout
        } else {
            Duration::from_millis(DEFAULT_ADB_PUSH_TIMEOUT_MS)
        };
        let out = self
            .executor
            .run_adb(&args, None, timeout, cancel)
            .await?;
        check_adb_exit(serial, "push", &out)?;
        Ok(())
    }

    /// Installs an APK via `adb -s <serial> install -r <apk_path>`.
    /// Uses a generous 120 s default timeout unless overridden via [`Self::with_timeout`]
    /// (including `Duration::ZERO` for no timeout).
    pub async fn install_apk(
        &self,
        serial: &str,
        apk_path: &Path,
        cancel: CancellationToken,
    ) -> Result<String, AndroidError> {
        validate_android_serial(serial)?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "install".to_owned(),
            "-r".to_owned(),
            apk_path.to_string_lossy().into_owned(),
        ];
        let timeout = if self.custom_timeout {
            self.timeout
        } else {
            Duration::from_millis(DEFAULT_ADB_INSTALL_TIMEOUT_MS)
        };
        let out = self
            .executor
            .run_adb(&args, None, timeout, cancel)
            .await?;
        check_adb_exit(serial, "install", &out)?;
        Ok(out.stdout_string().trim().to_owned())
    }

    /// Explicitly dumps the Android accessibility hierarchy via `uiautomator dump`,
    /// strictly gated by [`VisionGuard`].
    ///
    /// ALWAYS checks live [`Self::current_foreground`] against `guard` first; an optional
    /// `foreground_override` can only further tighten the gate and NEVER bypasses live focus.
    /// Every real `uiautomator dump` attempt (including fallback to a unique temp file)
    /// re-checks live foreground and increments `guard.a11y_requests_count()`.
    pub async fn dump_accessibility_tree(
        &self,
        serial: &str,
        guard: &VisionGuard,
        foreground_override: Option<ForegroundState>,
        cancel: CancellationToken,
    ) -> Result<A11yTreeDump, AndroidError> {
        validate_android_serial(serial)?;
        let live_fg = self.current_foreground(serial, cancel.clone()).await?;
        guard.check_a11y_allowed(&live_fg)?;
        if let Some(ref extra_fg) = foreground_override {
            guard.check_a11y_allowed(extra_fg)?;
        }
        guard.record_a11y_request();

        let dump_out = self
            .run_raw_shell(serial, &["uiautomator", "dump", "/dev/tty"], cancel.clone())
            .await?;
        let mut xml = dump_out.stdout_string();
        let mut effective_fg = live_fg;
        if !(dump_out.succeeded() && xml.contains("<hierarchy")) {
            // Re-verify live foreground before invoking fallback uiautomator dump.
            let recheck_fg = self.current_foreground(serial, cancel.clone()).await?;
            guard.check_a11y_allowed(&recheck_fg)?;
            if let Some(ref extra_fg) = foreground_override {
                guard.check_a11y_allowed(extra_fg)?;
            }
            guard.record_a11y_request();
            effective_fg = recheck_fg;

            let seq = A11Y_DUMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = format!("/data/local/tmp/dive_window_dump_{}_{seq}.xml", std::process::id());
            let dump2_res = self
                .run_raw_shell(serial, &["uiautomator", "dump", &tmp_path], cancel.clone())
                .await;
            let dump2_out = match dump2_res {
                Ok(out) => out,
                Err(err) => {
                    let _ = self
                        .run_raw_shell(serial, &["rm", "-f", &tmp_path], CancellationToken::new())
                        .await;
                    return Err(err);
                }
            };
            if !dump2_out.succeeded() {
                let _ = self
                    .run_raw_shell(serial, &["rm", "-f", &tmp_path], CancellationToken::new())
                    .await;
                return Err(AndroidError::ExecutionFailed(format!(
                    "uiautomator fallback dump failed on '{serial}' (exit {:?}): {}",
                    dump2_out.status_code,
                    dump2_out.stderr.trim()
                )));
            }
            let cat_res = self
                .run_raw_shell(serial, &["cat", &tmp_path], cancel.clone())
                .await;
            let _ = self
                .run_raw_shell(serial, &["rm", "-f", &tmp_path], CancellationToken::new())
                .await;
            let cat_out = cat_res?;
            check_adb_exit(serial, "cat uiautomator dump", &cat_out)?;
            xml = cat_out.stdout_string();
        }
        let nodes = parse_uiautomator_xml(&xml)?;
        Ok(A11yTreeDump {
            serial: serial.to_owned(),
            foreground: effective_fg,
            nodes,
        })
    }
}

fn is_offline_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("device offline")
        || lower.contains("not found")
        || lower.contains("device unauthorized")
        || lower.contains("closed")
}

fn check_adb_exit(serial: &str, op: &str, out: &AdbCommandOutput) -> Result<(), AndroidError> {
    if out.succeeded() {
        return Ok(());
    }
    let detail = if out.stderr.trim().is_empty() {
        out.stdout_string().trim().to_owned()
    } else {
        out.stderr.trim().to_owned()
    };
    if is_offline_stderr(&detail) {
        return Err(AndroidError::Offline {
            target_id: format!("phone:{serial}"),
            reason: format!("adb {op} failed (exit {:?}): {detail}", out.status_code),
        });
    }
    Err(AndroidError::ExecutionFailed(format!(
        "adb {op} failed on '{serial}' (exit {:?}): {detail}",
        out.status_code
    )))
}

async fn sleep_cancellable(
    duration: Duration,
    cancel: &CancellationToken,
    op: &str,
) -> Result<(), AndroidError> {
    if duration.is_zero() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AndroidError::Cancelled {
            operation: op.to_owned(),
        }),
        _ = tokio::time::sleep(duration) => Ok(()),
    }
}

fn is_adb_ime(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("adbkeyboard") || lower.contains("adbime")
}
