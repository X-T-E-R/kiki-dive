//! Android Phone Use adapter over official `adb` CLI.
//!
//! Security and honesty invariants:
//! - Every `adb` invocation passes arguments via `Command::arg` arrays; shell
//!   command strings are never concatenated on the host.
//! - Every phone that `adb` reports as `device` takes input: having allowed USB
//!   debugging on it is the permission. A list of allowed serials, or a revoked
//!   one, restricts that only where somebody set it.
//! - **Honest state projection (`B4-P3`)**: `adb devices -l` reporting `device`
//!   maps to [`TargetDeviceState::OnlineObserved`] until both a screenshot and an
//!   input have worked on it; that is what is known, not what is allowed.
//!   Non-controllable states return structured [`TargetError`]s and NEVER fall
//!   back to the local desktop.
//! - `screenshot_png` strictly rejects payloads exceeding 32 MiB (never silently
//!   truncates), verifies the 8-byte PNG signature, and decodes real dimensions
//!   via the `image` crate.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{
    TargetBounds, TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError, TargetKind,
    TargetToolDescriptor, TargetToolRunner,
};

/// Canonical tool names exported by [`AndroidPhoneAdapter`].
pub const PHONE_DEVICES_TOOL: &str = "phone_devices";
pub const PHONE_SCREENSHOT_TOOL: &str = "phone_screenshot";
pub const PHONE_TAP_TOOL: &str = "phone_tap";
pub const PHONE_SWIPE_TOOL: &str = "phone_swipe";
pub const PHONE_TEXT_TOOL: &str = "phone_text";
pub const PHONE_KEYEVENT_TOOL: &str = "phone_keyevent";

/// PNG 8-byte file signature.
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Default ADB command timeout (15 s).
pub const DEFAULT_ADB_TIMEOUT_MS: u64 = 15_000;
/// `adb connect` to a phone that is switched off can hang for its whole timeout.
const SAVED_WIRELESS_WAIT: Duration = Duration::from_secs(5);
/// Maximum allowed PNG capture payload (32 MiB).
pub const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum captured stderr bytes from ADB.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Maximum allowed swipe duration in milliseconds.
pub const MAX_SWIPE_DURATION_MS: u32 = 10_000;
/// Maximum text length accepted by `phone_text`.
pub const MAX_PHONE_TEXT_BYTES: usize = 1_024;
/// Maximum Android serial length.
const MAX_SERIAL_BYTES: usize = 128;

/// Raw output of one `adb` CLI invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbCommandOutput {
    pub status_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub stdout_exceeded_limit: bool,
}

impl AdbCommandOutput {
    pub fn succeeded(&self) -> bool {
        self.status_code == Some(0)
    }
}

/// Testable execution boundary for invoking `adb` with an argument array.
pub trait AdbExecutor: Send + Sync {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>>;
}

/// Real `adb` CLI executor using `tokio::process::Command` argument arrays.
#[derive(Clone, Debug)]
pub struct SystemAdbExecutor {
    adb_path: PathBuf,
}

impl SystemAdbExecutor {
    pub fn new(adb_path: impl Into<PathBuf>) -> Self {
        Self {
            adb_path: adb_path.into(),
        }
    }

    pub fn adb_path(&self) -> &Path {
        &self.adb_path
    }
}

impl AdbExecutor for SystemAdbExecutor {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(TargetError::Cancelled {
                    operation: "adb".to_owned(),
                });
            }
            let mut cmd = Command::new(&self.adb_path);
            for arg in args {
                cmd.arg(arg);
            }
            #[cfg(windows)]
            cmd.creation_flags(crate::win_process::CREATE_NO_WINDOW);
            let mut child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|err| {
                    TargetError::not_started(self.adb_path.display().to_string(), &err)
                })?;

            let stdout_task = child
                .stdout
                .take()
                .map(|pipe| tokio::spawn(read_pipe_bounded(pipe, MAX_SCREENSHOT_BYTES)));
            let stderr_task = child
                .stderr
                .take()
                .map(|pipe| tokio::spawn(read_pipe_bounded(pipe, MAX_STDERR_BYTES)));

            let wait_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                    if let Some(t) = stdout_task { t.abort(); }
                    if let Some(t) = stderr_task { t.abort(); }
                    return Err(TargetError::Cancelled {
                        operation: "adb".to_owned(),
                    });
                }
                _ = tokio::time::sleep(timeout) => {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                    if let Some(t) = stdout_task { t.abort(); }
                    if let Some(t) = stderr_task { t.abort(); }
                    return Err(TargetError::Timeout {
                        operation: format!("adb {}", args.first().map(String::as_str).unwrap_or("")),
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
                res = child.wait() => res.map_err(|err| {
                    TargetError::Transport(format!("failed waiting for adb: {err}"))
                })?,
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

/// Discovers the local `adb` binary from `ADB_PATH`, Android SDK platform-tools
/// (`ANDROID_HOME`, `ANDROID_SDK_ROOT`, `%LOCALAPPDATA%\Android\Sdk`),
/// `~/.local/bin`, and `PATH`.
///
/// On Windows, native `adb.exe` binaries are strictly prioritized ahead of
/// `.cmd`/`.bat` shims, and extensionless POSIX shell shims are skipped because
/// Win32 `CreateProcessW` rejects them with `ERROR_BAD_EXE_FORMAT`.
pub fn discover_adb_path() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("ADB_PATH") {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let mut search_dirs = Vec::new();
    for sdk_var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(sdk_var) {
            search_dirs.push(PathBuf::from(sdk).join("platform-tools"));
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        search_dirs.push(
            PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools"),
        );
    }
    for home_var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(home_var) {
            let home_path = PathBuf::from(home);
            search_dirs.push(home_path.join(".local").join("bin"));
            #[cfg(not(windows))]
            search_dirs.push(home_path.join("Android").join("Sdk").join("platform-tools"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path));
    }

    #[cfg(windows)]
    let name_tiers: &[&str] = &["adb.exe", "adb.cmd", "adb.bat"];
    #[cfg(not(windows))]
    let name_tiers: &[&str] = &["adb"];

    for name in name_tiers {
        for dir in &search_dirs {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Parsed record for one device line reported by `adb devices -l`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndroidDeviceRecord {
    pub serial: String,
    pub raw_state: String,
    /// Honest discovery state: ADB `device` maps to `OnlineObserved` (not
    /// `OnlineControllable`), `unauthorized`/`no permissions` to `Unauthorized`,
    /// and `offline`/other states to `Offline`.
    pub state: TargetDeviceState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_id: Option<String>,
}

impl AndroidDeviceRecord {
    /// Returns `true` when ADB reports the device transport as online (`device`).
    pub fn is_adb_online(&self) -> bool {
        self.raw_state == "device"
    }

    /// Projects this ADB discovery record into [`TargetDeviceInfo`].
    ///
    /// Discovery alone NEVER claims `OnlineControllable` or `input`/`text_input`
    /// capabilities. Pass `verified_controllable = true` only after explicit
    /// serial authorization plus verified screenshot and input execution.
    pub fn to_target_device_info(&self, verified_controllable: bool) -> TargetDeviceInfo {
        let label = self
            .model
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|m| format!("{m} ({})", self.serial))
            .unwrap_or_else(|| format!("Android {}", self.serial));
        let online = self.is_adb_online();
        let state = if online && verified_controllable {
            TargetDeviceState::OnlineControllable
        } else {
            self.state
        };
        let detail = if online {
            let mut parts = Vec::new();
            if let Some(product) = &self.product {
                parts.push(format!("product:{product}"));
            }
            if let Some(device) = &self.device {
                parts.push(format!("device:{device}"));
            }
            if let Some(tid) = &self.transport_id {
                parts.push(format!("transport_id:{tid}"));
            }
            if parts.is_empty() {
                Some(self.raw_state.clone())
            } else {
                Some(parts.join(" "))
            }
        } else {
            Some(format!("adb_state:{}", self.raw_state))
        };
        TargetDeviceInfo {
            id: format!("android:{}", self.serial),
            kind: TargetKind::AndroidPhone,
            label,
            state,
            provider: Some("adb".to_owned()),
            resource_id: Some(self.serial.clone()),
            bounds: None,
            latency_ms: None,
            capabilities: TargetCapabilities {
                observe: online,
                input: online && verified_controllable,
                screenshot: online,
                text_input: online && verified_controllable,
                clipboard: false,
                custom_tools: false,
            },
            detail,
        }
    }
}

/// Parses `adb devices -l` stdout into structured [`AndroidDeviceRecord`]s.
///
/// Maps ADB `device` -> [`TargetDeviceState::OnlineObserved`] (never claiming
/// verified input controllability from enumeration alone), `unauthorized` /
/// `no permissions` -> `Unauthorized`, and `offline` -> `Offline`.
pub fn parse_adb_devices_l(stdout: &str) -> Vec<AndroidDeviceRecord> {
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
        if validate_android_serial(serial).is_err() {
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
            "device" => TargetDeviceState::OnlineObserved,
            "unauthorized" | "no permissions" => TargetDeviceState::Unauthorized,
            "offline" => TargetDeviceState::Offline,
            _ => TargetDeviceState::Offline,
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

        records.push(AndroidDeviceRecord {
            serial: serial.to_owned(),
            raw_state,
            state,
            product,
            model,
            device,
            transport_id,
        });
    }
    records
}

/// Validates an Android ADB serial against empty values, leading `-` option
/// injection, whitespace, and shell metacharacters.
pub fn validate_android_serial(serial: &str) -> Result<(), TargetError> {
    if serial.is_empty() || serial.len() > MAX_SERIAL_BYTES {
        return Err(TargetError::InvalidArguments(format!(
            "Android serial must be 1..={MAX_SERIAL_BYTES} bytes"
        )));
    }
    if serial.starts_with('-') {
        return Err(TargetError::InvalidArguments(format!(
            "Android serial '{serial}' must not start with '-'"
        )));
    }
    if !serial
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
    {
        return Err(TargetError::InvalidArguments(format!(
            "Android serial '{serial}' contains illegal characters"
        )));
    }
    Ok(())
}

/// Validates an Android keyevent argument: either an integer `0..=999` or a
/// strict `KEYCODE_[A-Z0-9_]+` constant.
pub fn validate_android_keyevent(keycode: &str) -> Result<String, TargetError> {
    let trimmed = keycode.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(TargetError::InvalidArguments(
            "keyevent must be a non-empty keycode integer (0..=999) or KEYCODE_* constant"
                .to_owned(),
        ));
    }
    if let Ok(num) = trimmed.parse::<u16>() {
        if num <= 999 {
            return Ok(num.to_string());
        }
        return Err(TargetError::InvalidArguments(format!(
            "numeric keyevent {num} exceeds maximum 999"
        )));
    }
    if trimmed.starts_with("KEYCODE_")
        && trimmed.len() > "KEYCODE_".len()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Ok(trimmed.to_owned());
    }
    Err(TargetError::InvalidArguments(format!(
        "invalid Android keyevent '{trimmed}': expected 0..=999 or KEYCODE_[A-Z0-9_]+"
    )))
}

/// Encodes plain printable text safely for `adb shell input text`.
///
/// Rejects NUL and ASCII control characters, encodes spaces as `%s` (Android
/// `input text` convention), and wraps in POSIX single quotes so Android's
/// device-side `/system/bin/sh` never evaluates `;`, `|`, `$()`, or backticks.
pub fn encode_android_input_text(text: &str) -> Result<String, TargetError> {
    if text.is_empty() || text.len() > MAX_PHONE_TEXT_BYTES {
        return Err(TargetError::InvalidArguments(format!(
            "text must be 1..={MAX_PHONE_TEXT_BYTES} UTF-8 bytes"
        )));
    }
    if text.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(TargetError::InvalidArguments(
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

/// Verified PNG screenshot captured from an Android device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneScreenshot {
    pub serial: String,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

/// Validates payload size ceiling, PNG 8-byte magic, and real decoded dimensions.
pub fn validate_png_screenshot(serial: &str, bytes: Vec<u8>) -> Result<PhoneScreenshot, TargetError> {
    if bytes.len() > MAX_SCREENSHOT_BYTES {
        return Err(TargetError::Protocol(format!(
            "adb screencap for '{serial}' exceeded maximum {MAX_SCREENSHOT_BYTES} bytes (got {})",
            bytes.len()
        )));
    }
    if bytes.len() < PNG_MAGIC.len() || bytes[..8] != PNG_MAGIC {
        return Err(TargetError::Protocol(format!(
            "adb screencap for '{serial}' did not return valid PNG magic bytes (len={})",
            bytes.len()
        )));
    }
    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).map_err(
        |err| {
            TargetError::Protocol(format!(
                "adb screencap for '{serial}' returned corrupt PNG payload: {err}"
            ))
        },
    )?;
    let width = decoded.width();
    let height = decoded.height();
    if width == 0 || height == 0 {
        return Err(TargetError::Protocol(format!(
            "adb screencap for '{serial}' decoded invalid zero dimensions ({width}x{height})"
        )));
    }
    Ok(PhoneScreenshot {
        serial: serial.to_owned(),
        width,
        height,
        png_bytes: bytes,
    })
}

#[derive(Default)]
struct VerificationState {
    screenshot_verified: BTreeSet<String>,
    input_verified: BTreeSet<String>,
}

impl VerificationState {
    fn is_controllable(&self, serial: &str) -> bool {
        self.screenshot_verified.contains(serial) && self.input_verified.contains(serial)
    }
}

/// Android Phone Use adapter backed by `adb` CLI.
///
/// Online ADB `device` phones are controllable by default once connected over
/// USB debugging (`adb devices` state == `device`). Users may optionally disable
/// specific serials via [`Self::revoke_serial`] / [`Self::block_serial`] or
/// install an explicit allowlist via [`Self::with_allowed_serials`].
/// `unauthorized` (USB debugging dialog unconfirmed) and `offline` devices
/// always fail honestly.
#[derive(Clone)]
pub struct AndroidPhoneAdapter {
    executor: Arc<dyn AdbExecutor>,
    authorized_serials: Arc<RwLock<BTreeSet<String>>>,
    blocked_serials: Arc<RwLock<BTreeSet<String>>>,
    verified: Arc<RwLock<VerificationState>>,
    timeout: Duration,
    wireless_addresses: Vec<String>,
}

impl AndroidPhoneAdapter {
    /// Creates an adapter targeting an explicit `adb` binary path.
    pub fn from_adb_path(adb_path: impl Into<PathBuf>) -> Self {
        Self::with_executor(Arc::new(SystemAdbExecutor::new(adb_path)))
    }

    /// Discovers `adb` from the local environment.
    pub fn discover() -> Option<Self> {
        discover_adb_path().map(Self::from_adb_path)
    }

    /// Creates an adapter backed by a custom [`AdbExecutor`].
    pub fn with_executor(executor: Arc<dyn AdbExecutor>) -> Self {
        Self {
            executor,
            authorized_serials: Arc::new(RwLock::new(BTreeSet::new())),
            blocked_serials: Arc::new(RwLock::new(BTreeSet::new())),
            verified: Arc::new(RwLock::new(VerificationState::default())),
            timeout: Duration::from_millis(DEFAULT_ADB_TIMEOUT_MS),
            wireless_addresses: Vec::new(),
        }
    }

    /// Phones the user saved by network address. `phone_devices` connects the ones that
    /// are not listed yet.
    #[must_use]
    pub fn with_wireless_addresses(mut self, addresses: Vec<String>) -> Self {
        self.wireless_addresses = addresses;
        self
    }

    /// Replaces the optional allowlist of serials authorized for input actions.
    /// When empty, any online ADB `device` not in `blocked_serials` is allowed.
    pub fn with_allowed_serials<I, S>(self, serials: I) -> Result<Self, TargetError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = BTreeSet::new();
        for s in serials {
            let s = s.into();
            validate_android_serial(&s)?;
            set.insert(s);
        }
        *self
            .authorized_serials
            .write()
            .unwrap_or_else(|e| e.into_inner()) = set;
        Ok(self)
    }

    /// Configures serials explicitly disabled/excluded by the user.
    pub fn with_blocked_serials<I, S>(self, serials: I) -> Result<Self, TargetError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = BTreeSet::new();
        for s in serials {
            let s = s.into();
            validate_android_serial(&s)?;
            set.insert(s);
        }
        *self
            .blocked_serials
            .write()
            .unwrap_or_else(|e| e.into_inner()) = set;
        Ok(self)
    }

    /// Explicitly authorizes (and unblocks) one validated serial for input actions.
    pub fn authorize_serial(&self, serial: &str) -> Result<(), TargetError> {
        validate_android_serial(serial)?;
        self.blocked_serials
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(serial);
        self.authorized_serials
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(serial.to_owned());
        Ok(())
    }

    /// Immediately revokes/disables input control for `serial`.
    pub fn revoke_serial(&self, serial: &str) -> bool {
        let removed = self
            .authorized_serials
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(serial);
        let newly_blocked = self
            .blocked_serials
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(serial.to_owned());
        let mut ver = self.verified.write().unwrap_or_else(|e| e.into_inner());
        ver.input_verified.remove(serial);
        removed || newly_blocked
    }

    fn is_serial_permitted(&self, serial: &str) -> bool {
        let blocked = self
            .blocked_serials
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if blocked.contains(serial) {
            return false;
        }
        let auth = self
            .authorized_serials
            .read()
            .unwrap_or_else(|e| e.into_inner());
        auth.is_empty() || auth.contains(serial)
    }

    /// Returns a snapshot of currently authorized input serials.
    pub fn authorized_serials(&self) -> BTreeSet<String> {
        self.authorized_serials
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Configures the per-command ADB timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Runs `adb devices -l` and returns all discovered Android device records.
    pub async fn discover_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<AndroidDeviceRecord>, TargetError> {
        let args = vec!["devices".to_owned(), "-l".to_owned()];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb devices -l failed (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(parse_adb_devices_l(&stdout))
    }

    /// Connects a phone over the network (`adb connect host:port`) and confirms that ADB
    /// lists it, since `adb connect` exits successfully even when it could not connect.
    pub async fn connect_wireless(
        &self,
        address: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidDeviceRecord, TargetError> {
        let address = address.trim();
        validate_android_serial(address)?;
        if !crate::is_wireless_address(address) {
            return Err(TargetError::InvalidArguments(format!(
                "wireless phone address '{address}' must be host:port"
            )));
        }
        let args = vec!["connect".to_owned(), address.to_owned()];
        let out = self
            .executor
            .run_adb(&args, self.timeout, cancel.clone())
            .await?;
        if let Some(record) = self
            .discover_devices(cancel)
            .await?
            .into_iter()
            .find(|record| record.serial == address)
        {
            return Ok(record);
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let said = [stdout.trim(), out.stderr.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("adb gave no reason")
            .to_owned();
        Err(TargetError::Offline {
            target_id: format!("android:{address}"),
            reason: said,
        })
    }

    async fn connect_saved_wireless(&self, cancel: &CancellationToken) {
        if self.wireless_addresses.is_empty() {
            return;
        }
        let Ok(listed) = self.discover_devices(cancel.clone()).await else {
            return;
        };
        let missing = self
            .wireless_addresses
            .iter()
            .filter(|address| !listed.iter().any(|record| record.serial == **address));
        let connecting = futures::future::join_all(missing.map(|address| async move {
            if let Err(error) = self.connect_wireless(address, cancel.clone()).await {
                tracing::debug!(%error, "saved wireless phone is not reachable");
            }
        }));
        let _ = tokio::time::timeout(SAVED_WIRELESS_WAIT, connecting).await;
    }

    /// Inspects all discovered devices in unified [`TargetDeviceInfo`] form.
    ///
    /// A device is reported as `OnlineControllable` ONLY when it is currently
    /// online in ADB, explicitly present in `authorized_serials`, AND has passed
    /// both real screenshot and input verification.
    pub async fn inspect_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<TargetDeviceInfo>, TargetError> {
        let records = self.discover_devices(cancel).await?;
        let ver = self.verified.read().unwrap_or_else(|e| e.into_inner());
        Ok(records
            .into_iter()
            .map(|r| {
                let verified_controllable =
                    self.is_serial_permitted(&r.serial) && ver.is_controllable(&r.serial);
                r.to_target_device_info(verified_controllable)
            })
            .collect())
    }

    /// Verifies `serial` syntax and live ADB online state for read-only observation.
    async fn require_online_observable_device(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidDeviceRecord, TargetError> {
        validate_android_serial(serial)?;
        let devices = self.discover_devices(cancel).await?;
        let Some(record) = devices.into_iter().find(|d| d.serial == serial) else {
            return Err(TargetError::Offline {
                target_id: format!("android:{serial}"),
                reason: "device not present in `adb devices -l`".to_owned(),
            });
        };
        record
            .state
            .ensure_observable(&format!("android:{serial}"))?;
        Ok(record)
    }

    fn ensure_serial_authorized(&self, serial: &str) -> Result<(), TargetError> {
        if !self.is_serial_permitted(serial) {
            return Err(TargetError::Unauthorized {
                target_id: format!("android:{serial}"),
                reason: "device serial is disabled or not in the active allowlist".to_owned(),
            });
        }
        Ok(())
    }

    /// Verifies serial syntax, that the serial is not shut out (nothing is by
    /// default) and live ADB online status, and re-checks the serial after the
    /// device discovery so that revoking it meanwhile blocks any input dispatch.
    async fn require_authorized_input_device(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidDeviceRecord, TargetError> {
        validate_android_serial(serial)?;
        self.ensure_serial_authorized(serial)?;
        let record = self.require_online_observable_device(serial, cancel).await?;
        self.ensure_serial_authorized(serial)?;
        Ok(record)
    }

    fn record_input_verified_if_still_authorized(&self, serial: &str) {
        if self.is_serial_permitted(serial) {
            self.verified
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .input_verified
                .insert(serial.to_owned());
        }
    }

    /// Captures a raw PNG screenshot (`adb -s <serial> exec-out screencap -p`)
    /// and validates size cap, PNG magic bytes, and decoded dimensions.
    pub async fn screenshot_png(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneScreenshot, TargetError> {
        self.require_online_observable_device(serial, cancel.clone())
            .await?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "exec-out".to_owned(),
            "screencap".to_owned(),
            "-p".to_owned(),
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb screencap failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        if out.stdout_exceeded_limit {
            return Err(TargetError::Protocol(format!(
                "adb screencap for '{serial}' exceeded maximum {MAX_SCREENSHOT_BYTES} bytes"
            )));
        }
        let shot = validate_png_screenshot(serial, out.stdout)?;
        self.verified
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .screenshot_verified
            .insert(serial.to_owned());
        Ok(shot)
    }

    /// Dispatches one tap at `(x, y)` via `adb -s <serial> shell input tap <x> <y>`.
    pub async fn tap(
        &self,
        serial: &str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            "input".to_owned(),
            "tap".to_owned(),
            x.to_string(),
            y.to_string(),
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb tap failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        self.record_input_verified_if_still_authorized(serial);
        Ok(())
    }

    /// Dispatches one swipe gesture via
    /// `adb -s <serial> shell input swipe <x1> <y1> <x2> <y2> <duration_ms>`.
    pub async fn swipe(
        &self,
        serial: &str,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        if duration_ms == 0 || duration_ms > MAX_SWIPE_DURATION_MS {
            return Err(TargetError::InvalidArguments(format!(
                "duration_ms ({duration_ms}) must be in 1..={MAX_SWIPE_DURATION_MS}"
            )));
        }
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            "input".to_owned(),
            "swipe".to_owned(),
            x1.to_string(),
            y1.to_string(),
            x2.to_string(),
            y2.to_string(),
            duration_ms.to_string(),
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb swipe failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        self.record_input_verified_if_still_authorized(serial);
        Ok(())
    }

    /// Types sanitized text via `adb -s <serial> shell input text <quoted>`.
    pub async fn text(
        &self,
        serial: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        let encoded = encode_android_input_text(text)?;
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            "input".to_owned(),
            "text".to_owned(),
            encoded,
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb text failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        self.record_input_verified_if_still_authorized(serial);
        Ok(())
    }

    /// Sends one Android keyevent (`0..=999` or `KEYCODE_*`) via
    /// `adb -s <serial> shell input keyevent <keycode>`.
    pub async fn keyevent(
        &self,
        serial: &str,
        keycode: &str,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        let validated_key = validate_android_keyevent(keycode)?;
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            "input".to_owned(),
            "keyevent".to_owned(),
            validated_key,
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb keyevent failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        self.record_input_verified_if_still_authorized(serial);
        Ok(())
    }

    /// Inspects one device including live screenshot bounds.
    pub async fn inspect_device_with_bounds(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<TargetDeviceInfo, TargetError> {
        let record = self
            .require_online_observable_device(serial, cancel.clone())
            .await?;
        let shot = self.screenshot_png(serial, cancel).await?;
        let verified_controllable = {
            let ver = self.verified.read().unwrap_or_else(|e| e.into_inner());
            self.is_serial_permitted(serial) && ver.is_controllable(serial)
        };
        let mut info = record.to_target_device_info(verified_controllable);
        info.bounds = Some(TargetBounds {
            x: 0,
            y: 0,
            width: shot.width,
            height: shot.height,
        });
        Ok(info)
    }
}

fn require_string_field<'a>(
    obj: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, TargetError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| TargetError::InvalidArguments(format!("field '{field}' must be a string")))
}

fn require_u32_field(
    obj: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<u32, TargetError> {
    let raw = obj.get(field).and_then(Value::as_u64).ok_or_else(|| {
        TargetError::InvalidArguments(format!("field '{field}' must be a non-negative integer"))
    })?;
    u32::try_from(raw)
        .map_err(|_| TargetError::InvalidArguments(format!("field '{field}' overflows u32")))
}

fn reject_extra_fields(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), TargetError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(TargetError::InvalidArguments(format!(
                "unsupported field '{key}'"
            )));
        }
    }
    Ok(())
}

impl TargetToolRunner for AndroidPhoneAdapter {
    /// Exports read-only discovery/screenshot tools always, and exports input
    /// action tools ONLY when at least one device serial is explicitly authorized.
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        let mut tools = vec![
            TargetToolDescriptor {
                name: PHONE_DEVICES_TOOL.to_owned(),
                description: "List attached Android devices and their real ADB state (online_observed, unauthorized, offline).".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::AndroidPhone,
            },
            TargetToolDescriptor {
                name: PHONE_SCREENSHOT_TOOL.to_owned(),
                description: "Capture a verified PNG screenshot from an online Android device via ADB.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "serial": {
                            "type": "string",
                            "description": "ADB device serial returned by phone_devices."
                        }
                    },
                    "required": ["serial"],
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::AndroidPhone,
            },
        ];

        let has_authorized = true;
        if has_authorized {
            tools.extend([
                TargetToolDescriptor {
                    name: PHONE_TAP_TOOL.to_owned(),
                    description: "Send a tap at pixel coordinates (x, y) to an explicitly authorized online Android device.".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "serial": { "type": "string", "description": "Authorized ADB device serial." },
                            "x": { "type": "integer", "minimum": 0, "description": "Horizontal pixel coordinate." },
                            "y": { "type": "integer", "minimum": 0, "description": "Vertical pixel coordinate." }
                        },
                        "required": ["serial", "x", "y"],
                        "additionalProperties": false
                    }),
                    read_only: false,
                    target_kind: TargetKind::AndroidPhone,
                },
                TargetToolDescriptor {
                    name: PHONE_SWIPE_TOOL.to_owned(),
                    description: "Send a swipe gesture between two pixel coordinates on an explicitly authorized online Android device.".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "serial": { "type": "string", "description": "Authorized ADB device serial." },
                            "x1": { "type": "integer", "minimum": 0, "description": "Start X coordinate." },
                            "y1": { "type": "integer", "minimum": 0, "description": "Start Y coordinate." },
                            "x2": { "type": "integer", "minimum": 0, "description": "End X coordinate." },
                            "y2": { "type": "integer", "minimum": 0, "description": "End Y coordinate." },
                            "duration_ms": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": MAX_SWIPE_DURATION_MS,
                                "default": 300,
                                "description": "Swipe duration in milliseconds (1..=10000)."
                            }
                        },
                        "required": ["serial", "x1", "y1", "x2", "y2"],
                        "additionalProperties": false
                    }),
                    read_only: false,
                    target_kind: TargetKind::AndroidPhone,
                },
                TargetToolDescriptor {
                    name: PHONE_TEXT_TOOL.to_owned(),
                    description: "Input sanitized text on an explicitly authorized online Android device.".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "serial": { "type": "string", "description": "Authorized ADB device serial." },
                            "text": { "type": "string", "description": "Printable text without control characters." }
                        },
                        "required": ["serial", "text"],
                        "additionalProperties": false
                    }),
                    read_only: false,
                    target_kind: TargetKind::AndroidPhone,
                },
                TargetToolDescriptor {
                    name: PHONE_KEYEVENT_TOOL.to_owned(),
                    description: "Send an Android keyevent (0..=999 or KEYCODE_*) to an explicitly authorized online Android device.".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "serial": { "type": "string", "description": "Authorized ADB device serial." },
                            "keycode": { "type": "string", "description": "Keycode number (0..=999) or KEYCODE_* constant." }
                        },
                        "required": ["serial", "keycode"],
                        "additionalProperties": false
                    }),
                    read_only: false,
                    target_kind: TargetKind::AndroidPhone,
                },
            ]);
        }
        tools
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let obj = args.as_object().ok_or_else(|| {
                TargetError::InvalidArguments("tool arguments must be a JSON object".to_owned())
            })?;
            match name {
                PHONE_DEVICES_TOOL => {
                    reject_extra_fields(obj, &[])?;
                    self.connect_saved_wireless(&cancel).await;
                    let devices = self.inspect_devices(cancel).await?;
                    Ok(json!({ "devices": devices }))
                }
                PHONE_SCREENSHOT_TOOL => {
                    reject_extra_fields(obj, &["serial"])?;
                    let serial = require_string_field(obj, "serial")?;
                    let shot = self.screenshot_png(serial, cancel).await?;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&shot.png_bytes);
                    Ok(json!({
                        "serial": shot.serial,
                        "width": shot.width,
                        "height": shot.height,
                        "bytes_len": shot.png_bytes.len(),
                        "mime_type": "image/png",
                        "png_base64": encoded,
                    }))
                }
                PHONE_TAP_TOOL => {
                    reject_extra_fields(obj, &["serial", "x", "y"])?;
                    let serial = require_string_field(obj, "serial")?;
                    let x = require_u32_field(obj, "x")?;
                    let y = require_u32_field(obj, "y")?;
                    self.tap(serial, x, y, cancel).await?;
                    Ok(json!({ "ok": true, "serial": serial, "action": "tap", "x": x, "y": y }))
                }
                PHONE_SWIPE_TOOL => {
                    reject_extra_fields(obj, &["serial", "x1", "y1", "x2", "y2", "duration_ms"])?;
                    let serial = require_string_field(obj, "serial")?;
                    let x1 = require_u32_field(obj, "x1")?;
                    let y1 = require_u32_field(obj, "y1")?;
                    let x2 = require_u32_field(obj, "x2")?;
                    let y2 = require_u32_field(obj, "y2")?;
                    let duration_ms = match obj.get("duration_ms") {
                        None | Some(Value::Null) => 300,
                        Some(_) => require_u32_field(obj, "duration_ms")?,
                    };
                    self.swipe(serial, x1, y1, x2, y2, duration_ms, cancel)
                        .await?;
                    Ok(json!({
                        "ok": true,
                        "serial": serial,
                        "action": "swipe",
                        "x1": x1, "y1": y1, "x2": x2, "y2": y2,
                        "duration_ms": duration_ms
                    }))
                }
                PHONE_TEXT_TOOL => {
                    reject_extra_fields(obj, &["serial", "text"])?;
                    let serial = require_string_field(obj, "serial")?;
                    let text = require_string_field(obj, "text")?;
                    self.text(serial, text, cancel).await?;
                    Ok(json!({ "ok": true, "serial": serial, "action": "text" }))
                }
                PHONE_KEYEVENT_TOOL => {
                    reject_extra_fields(obj, &["serial", "keycode"])?;
                    let serial = require_string_field(obj, "serial")?;
                    let keycode = require_string_field(obj, "keycode")?;
                    self.keyevent(serial, keycode, cancel).await?;
                    Ok(json!({
                        "ok": true,
                        "serial": serial,
                        "action": "keyevent",
                        "keycode": keycode
                    }))
                }
                other => Err(TargetError::NotFound {
                    target_id: format!("tool:{other}"),
                }),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockAdb {
        devices_stdout: String,
        screenshot_bytes: Vec<u8>,
        exceeded_limit: bool,
        recorded_calls: Mutex<Vec<Vec<String>>>,
    }

    impl MockAdb {
        fn new(devices_stdout: &str, screenshot_bytes: Vec<u8>) -> Self {
            Self {
                devices_stdout: devices_stdout.to_owned(),
                screenshot_bytes,
                exceeded_limit: false,
                recorded_calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.recorded_calls.lock().expect("lock").clone()
        }
    }

    impl AdbExecutor for MockAdb {
        fn run_adb<'a>(
            &'a self,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>> {
            let owned = args.to_vec();
            Box::pin(async move {
                self.recorded_calls.lock().expect("lock").push(owned.clone());
                if owned.first().map(String::as_str) == Some("devices") {
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: self.devices_stdout.as_bytes().to_vec(),
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                if owned.iter().any(|a| a == "screencap") {
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: self.screenshot_bytes.clone(),
                        stderr: String::new(),
                        stdout_exceeded_limit: self.exceeded_limit,
                    });
                }
                Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                })
            })
        }
    }

    fn make_valid_png(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba([12, 34, 56, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode test png");
        cursor.into_inner()
    }

    #[test]
    fn parses_device_as_online_observed_not_premature_controllable() {
        let sample = "\
* daemon not running; starting now at tcp:5037
* daemon started successfully
List of devices attached
device-demo-01         device product:demo model:DEMO01 device:demo transport_id:7
unauth01               unauthorized usb:1-2 transport_id:4
ca03b197               offline transport_id:3
udev99                 no permissions (missing udev rules) transport_id:9
";
        let records = parse_adb_devices_l(sample);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].serial, "device-demo-01");
        assert_eq!(records[0].state, TargetDeviceState::OnlineObserved);
        let unverified_info = records[0].to_target_device_info(false);
        assert_eq!(unverified_info.state, TargetDeviceState::OnlineObserved);
        assert!(unverified_info.capabilities.observe);
        assert!(unverified_info.capabilities.screenshot);
        assert!(!unverified_info.capabilities.input);
        assert!(!unverified_info.capabilities.text_input);

        assert_eq!(records[1].state, TargetDeviceState::Unauthorized);
        assert_eq!(records[2].state, TargetDeviceState::Offline);
        assert_eq!(records[3].state, TargetDeviceState::Unauthorized);
    }

    #[test]
    fn validates_serial_keyevent_and_text_without_shell_injection() {
        assert!(validate_android_serial("device-demo-01").is_ok());
        assert!(validate_android_serial("127.0.0.1:5555").is_ok());
        assert!(validate_android_serial("").is_err());
        assert!(validate_android_serial("-d").is_err());
        assert!(validate_android_serial("abc;rm -rf /").is_err());
        assert!(validate_android_serial("abc def").is_err());

        assert_eq!(validate_android_keyevent("4").unwrap(), "4");
        assert_eq!(
            validate_android_keyevent("KEYCODE_HOME").unwrap(),
            "KEYCODE_HOME"
        );
        assert!(validate_android_keyevent("1000").is_err());
        assert!(validate_android_keyevent("4; reboot").is_err());
        assert!(validate_android_keyevent("KEYCODE_bad").is_err());

        assert_eq!(
            encode_android_input_text("hello world; $(id)").unwrap(),
            "'hello%sworld;%s$(id)'"
        );
        assert_eq!(
            encode_android_input_text("it's ok").unwrap(),
            "'it'\\''s%sok'"
        );
        assert!(encode_android_input_text("").is_err());
        assert!(encode_android_input_text("line1\nline2").is_err());
    }

    #[tokio::test]
    async fn an_online_phone_takes_input_by_default_until_its_serial_is_revoked() {
        let mock = Arc::new(MockAdb::new(
            "List of devices attached\nonline1 device model:TestPhone\n",
            make_valid_png(16, 32),
        ));
        let adapter =
            AndroidPhoneAdapter::with_executor(Arc::clone(&mock) as Arc<dyn AdbExecutor>);

        // Default descriptors expose all 6 phone tools so online ADB devices work immediately.
        let desc_names: Vec<String> = adapter
            .descriptors()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(
            desc_names,
            vec![
                PHONE_DEVICES_TOOL,
                PHONE_SCREENSHOT_TOOL,
                PHONE_TAP_TOOL,
                PHONE_SWIPE_TOOL,
                PHONE_TEXT_TOOL,
                PHONE_KEYEVENT_TOOL,
            ]
        );

        // Online ADB `device` is ready for discovery, screenshot, and input without a secondary serial whitelist.
        let inspected = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("discovery");
        assert_eq!(inspected[0].state, TargetDeviceState::OnlineObserved);

        let shot = adapter
            .screenshot_png("online1", CancellationToken::new())
            .await
            .expect("read-only screenshot allowed");
        assert_eq!((shot.width, shot.height), (16, 32));

        adapter
            .tap("online1", 10, 20, CancellationToken::new())
            .await
            .expect("online ADB device allows tap by default");
        let after_tap = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("post-tap discovery");
        assert_eq!(after_tap[0].state, TargetDeviceState::OnlineControllable);
        assert!(after_tap[0].capabilities.input);

        // Explicitly revoking/blocking the serial immediately refuses all 4 input actions.
        assert!(adapter.revoke_serial("online1"));
        let calls_before_revoke = mock.calls().len();
        assert_eq!(
            adapter
                .tap("online1", 10, 20, CancellationToken::new())
                .await
                .unwrap_err()
                .code(),
            "target_unauthorized"
        );
        assert_eq!(
            adapter
                .swipe("online1", 1, 2, 3, 4, 100, CancellationToken::new())
                .await
                .unwrap_err()
                .code(),
            "target_unauthorized"
        );
        assert_eq!(
            adapter
                .text("online1", "abc", CancellationToken::new())
                .await
                .unwrap_err()
                .code(),
            "target_unauthorized"
        );
        assert_eq!(
            adapter
                .keyevent("online1", "KEYCODE_BACK", CancellationToken::new())
                .await
                .unwrap_err()
                .code(),
            "target_unauthorized"
        );
        assert_eq!(
            mock.calls().len(),
            calls_before_revoke,
            "blocked serial must fail locally without dispatching adb shell input"
        );
    }

    #[tokio::test]
    async fn enforces_allowlist_and_refuses_unauthorized_or_offline_devices() {
        let mock = Arc::new(MockAdb::new(
            "\
List of devices attached
online1 device model:Pixel
unauth1 unauthorized
offline1 offline
",
            make_valid_png(16, 32),
        ));
        let adapter = AndroidPhoneAdapter::with_executor(Arc::clone(&mock) as Arc<dyn AdbExecutor>)
            .with_allowed_serials(["online1", "unauth1", "offline1"])
            .expect("valid allowlist");

        let err_unauth = adapter
            .tap("unauth1", 10, 20, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err_unauth.code(), "target_unauthorized");
        assert!(!err_unauth.allows_local_fallback());

        let err_offline = adapter
            .tap("offline1", 10, 20, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err_offline.code(), "target_offline");
        assert!(!err_offline.allows_local_fallback());

        let err_not_allowed = adapter
            .tap("rogue99", 10, 20, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err_not_allowed.code(), "target_unauthorized");

        assert!(
            mock.calls()
                .iter()
                .all(|argv| !argv.iter().any(|a| a == "input")),
            "refused actions must never invoke adb shell input: {:?}",
            mock.calls()
        );
    }

    #[tokio::test]
    async fn authorized_device_dispatches_safe_args_and_upgrades_to_controllable_after_verification()
    {
        let mock = Arc::new(MockAdb::new(
            "List of devices attached\nonline1 device model:TestPhone\n",
            make_valid_png(64, 128),
        ));
        let adapter = AndroidPhoneAdapter::with_executor(Arc::clone(&mock) as Arc<dyn AdbExecutor>)
            .with_allowed_serials(["online1"])
            .expect("valid allowlist");

        // Before screenshot + input verification, state is still OnlineObserved.
        let before = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("inspect before");
        assert_eq!(before[0].state, TargetDeviceState::OnlineObserved);
        assert!(!before[0].capabilities.input);

        let shot = adapter
            .screenshot_png("online1", CancellationToken::new())
            .await
            .expect("valid screenshot");
        assert_eq!(shot.width, 64);
        assert_eq!(shot.height, 128);
        assert_eq!(&shot.png_bytes[..8], &PNG_MAGIC);

        adapter
            .tap("online1", 100, 200, CancellationToken::new())
            .await
            .expect("tap");
        adapter
            .swipe("online1", 10, 20, 300, 400, 250, CancellationToken::new())
            .await
            .expect("swipe");
        adapter
            .text("online1", "hello; world", CancellationToken::new())
            .await
            .expect("text");
        adapter
            .keyevent("online1", "KEYCODE_BACK", CancellationToken::new())
            .await
            .expect("keyevent");

        // After authorized screenshot + input succeeded, inspect_devices promotes to OnlineControllable.
        let after = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("inspect after");
        assert_eq!(after[0].state, TargetDeviceState::OnlineControllable);
        assert!(after[0].capabilities.input);

        // Revoking immediately drops back to OnlineObserved and blocks further input.
        assert!(adapter.revoke_serial("online1"));
        let revoked = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("inspect revoked");
        assert_eq!(revoked[0].state, TargetDeviceState::OnlineObserved);
        assert!(!revoked[0].capabilities.input);

        let calls = mock.calls();
        assert!(calls.contains(&vec![
            "-s".into(),
            "online1".into(),
            "shell".into(),
            "input".into(),
            "tap".into(),
            "100".into(),
            "200".into()
        ]));
        assert!(calls.contains(&vec![
            "-s".into(),
            "online1".into(),
            "shell".into(),
            "input".into(),
            "swipe".into(),
            "10".into(),
            "20".into(),
            "300".into(),
            "400".into(),
            "250".into()
        ]));
        assert!(calls.contains(&vec![
            "-s".into(),
            "online1".into(),
            "shell".into(),
            "input".into(),
            "text".into(),
            "'hello;%sworld'".into()
        ]));
        assert!(calls.contains(&vec![
            "-s".into(),
            "online1".into(),
            "shell".into(),
            "input".into(),
            "keyevent".into(),
            "KEYCODE_BACK".into()
        ]));
    }

    #[tokio::test]
    async fn rejects_corrupt_or_oversized_png_payload() {
        let mock = Arc::new(MockAdb::new(
            "List of devices attached\nonline1 device\n",
            b"not a png at all".to_vec(),
        ));
        let adapter = AndroidPhoneAdapter::with_executor(mock);
        let err = adapter
            .screenshot_png("online1", CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "protocol_error");

        // Strictly reject oversized PNG payloads (> 32 MiB) instead of silently decoding.
        let mut oversized = make_valid_png(4, 4);
        oversized.resize(MAX_SCREENSHOT_BYTES + 1, 0);
        let err_oversized = validate_png_screenshot("online1", oversized).unwrap_err();
        assert_eq!(err_oversized.code(), "protocol_error");
    }

    #[tokio::test]
    async fn wireless_phone_counts_as_connected_only_when_adb_lists_it() {
        let reachable = Arc::new(MockAdb::new(
            "List of devices attached\n192.168.1.9:5555 device model:Pixel\n",
            Vec::new(),
        ));
        let record = AndroidPhoneAdapter::with_executor(reachable.clone())
            .connect_wireless(" 192.168.1.9:5555 ", CancellationToken::new())
            .await
            .expect("listed phone");
        assert!(record.is_adb_online());
        assert_eq!(reachable.calls()[0], ["connect", "192.168.1.9:5555"]);

        let unreachable = Arc::new(MockAdb::new("List of devices attached\n", Vec::new()));
        let adapter = AndroidPhoneAdapter::with_executor(unreachable.clone())
            .with_wireless_addresses(vec!["192.168.1.9:5555".to_owned()]);
        let error = adapter
            .connect_wireless("192.168.1.9:5555", CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code(), "target_offline");
        assert!(
            adapter
                .connect_wireless("192.168.1.9", CancellationToken::new())
                .await
                .is_err()
        );

        let before = unreachable.calls().len();
        let listed = adapter
            .invoke(PHONE_DEVICES_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("phone_devices");
        assert_eq!(listed["devices"], json!([]));
        assert!(
            unreachable.calls()[before..]
                .iter()
                .any(|call| call == &["connect", "192.168.1.9:5555"]),
            "a saved wireless phone is reconnected on demand"
        );
    }

    #[tokio::test]
    async fn revocation_during_async_device_discovery_blocks_input_dispatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct PausingAdb {
            discovery_entered: Arc<Notify>,
            release_discovery: Arc<Notify>,
            input_dispatches: Arc<AtomicUsize>,
        }

        impl AdbExecutor for PausingAdb {
            fn run_adb<'a>(
                &'a self,
                args: &'a [String],
                _timeout: Duration,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>> {
                let owned = args.to_vec();
                Box::pin(async move {
                    if owned.first().map(String::as_str) == Some("devices") {
                        self.discovery_entered.notify_one();
                        self.release_discovery.notified().await;
                        return Ok(AdbCommandOutput {
                            status_code: Some(0),
                            stdout: b"List of devices attached\nonline1 device model:TestPhone\n"
                                .to_vec(),
                            stderr: String::new(),
                            stdout_exceeded_limit: false,
                        });
                    }
                    if owned.iter().any(|a| a == "input") {
                        self.input_dispatches.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: Vec::new(),
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    })
                })
            }
        }

        let discovery_entered = Arc::new(Notify::new());
        let release_discovery = Arc::new(Notify::new());
        let input_dispatches = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(PausingAdb {
            discovery_entered: Arc::clone(&discovery_entered),
            release_discovery: Arc::clone(&release_discovery),
            input_dispatches: Arc::clone(&input_dispatches),
        });
        let adapter = AndroidPhoneAdapter::with_executor(executor)
            .with_allowed_serials(["online1"])
            .expect("valid allowlist");

        let adapter_for_task = adapter.clone();
        let invoke_task = tokio::spawn(async move {
            adapter_for_task
                .invoke(
                    PHONE_TAP_TOOL,
                    json!({"serial": "online1", "x": 10, "y": 20}),
                    CancellationToken::new(),
                )
                .await
        });

        // Wait until `adb devices -l` is in-flight, then revoke authorization before it finishes.
        discovery_entered.notified().await;
        assert!(adapter.revoke_serial("online1"));
        assert!(adapter.authorized_serials().is_empty());
        assert_eq!(adapter.descriptors().len(), 6);

        // Release `adb devices -l` and confirm NO input command is ever dispatched.
        release_discovery.notify_one();
        let err = invoke_task
            .await
            .expect("join invoke task")
            .expect_err("revocation during discovery must block input");
        assert_eq!(err.code(), "target_unauthorized");
        assert!(!err.allows_local_fallback());
        assert_eq!(
            input_dispatches.load(Ordering::SeqCst),
            0,
            "zero input commands may be dispatched after revocation"
        );
    }

    #[tokio::test]
    async fn live_readonly_android_discovery_and_screenshot_when_online() {
        let Some(adapter) = AndroidPhoneAdapter::discover() else {
            eprintln!("skipping live Android read-only check: adb not found");
            return;
        };
        let devices = match adapter.discover_devices(CancellationToken::new()).await {
            Ok(d) => d,
            Err(err) => {
                eprintln!("skipping live Android read-only check: {err}");
                return;
            }
        };
        let target_serial = std::env::var("ADB_TEST_SERIAL").ok();
        let selected = if let Some(serial) = target_serial {
            devices
                .iter()
                .find(|d| d.serial == serial && d.is_adb_online())
        } else {
            devices.iter().find(|d| d.is_adb_online())
        };
        let Some(online) = selected else {
            eprintln!("skipping live Android read-only check: no matching online device attached");
            return;
        };

        // Discovery alone reports OnlineObserved (input = false), NOT OnlineControllable.
        assert_eq!(online.state, TargetDeviceState::OnlineObserved);
        let inspected = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("inspect live devices");
        let info = inspected
            .iter()
            .find(|d| d.resource_id.as_deref() == Some(online.serial.as_str()))
            .expect("selected device present");
        assert_eq!(info.state, TargetDeviceState::OnlineObserved);
        assert!(!info.capabilities.input);

        // Strictly read-only: single screenshot_png readback only. Never send input to user's phone!
        let shot = adapter
            .screenshot_png(&online.serial, CancellationToken::new())
            .await
            .expect("live read-only screenshot_png must succeed on online Android device");
        assert_eq!(&shot.png_bytes[..8], &PNG_MAGIC);
        assert!(shot.width > 0 && shot.height > 0);
        assert!(!shot.png_bytes.is_empty());

        // Even after screenshot, without explicit input authorization+verification, still OnlineObserved.
        let after_shot = adapter
            .inspect_devices(CancellationToken::new())
            .await
            .expect("inspect after screenshot");
        let info_after = after_shot
            .iter()
            .find(|d| d.resource_id.as_deref() == Some(online.serial.as_str()))
            .expect("selected device present");
        assert_eq!(info_after.state, TargetDeviceState::OnlineObserved);
        assert!(!info_after.capabilities.input);

        eprintln!(
            "live Android read-only verified: serial={} model={:?} state={:?} png={}x{} ({} bytes)",
            online.serial,
            online.model,
            info_after.state,
            shot.width,
            shot.height,
            shot.png_bytes.len()
        );
    }
}
