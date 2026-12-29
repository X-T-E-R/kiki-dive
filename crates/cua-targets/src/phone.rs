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

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
use fast_image_resize::images::{Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{
    FilterType as FirFilterType, PixelType as FirPixelType, ResizeAlg as FirResizeAlg,
    ResizeOptions as FirResizeOptions, Resizer as FirResizer,
};
use futures::future::BoxFuture;
use image::RgbaImage;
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
/// Maximum text length accepted by `phone_text` (256 KiB).
pub const MAX_PHONE_TEXT_BYTES: usize = 262_144;
/// Maximum Android serial length.
const MAX_SERIAL_BYTES: usize = 128;
/// Default long-edge ceiling for `phone_screenshot` wire previews.
pub const DEFAULT_SCREENSHOT_MAX_EDGE: u32 = 1280;
/// Default JPEG quality for `phone_screenshot` when `format = "jpeg"`.
pub const DEFAULT_SCREENSHOT_JPEG_QUALITY: u8 = 82;
/// Soft ceiling for the complete JSON-serialized `phone_screenshot` payload
/// (768 KiB), leaving ample headroom below a 1 MiB tool-result limit.
pub const PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES: usize = 768 * 1024;
/// Fixed overhead reserved for JSON keys/values around `image_base64`.
const PHONE_SCREENSHOT_JSON_FIXED_OVERHEAD_BYTES: usize = 4 * 1024;
/// Graceful JPEG quality fallback ladder used only when the initial encode
/// would push the serialized tool result past 768 KiB.
const JPEG_QUALITY_RETRY_LADDER: &[u8] = &[68, 55, 42, 30, 20];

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

    /// Optional filesystem path to the underlying `adb` binary when backed by a real CLI.
    fn adb_path(&self) -> Option<&Path> {
        None
    }
}

/// Structured delivery receipt returned by [`PhoneRuntimeBridge`] input operations
/// so unconfirmed/unacked deliveries (e.g. clipboard paste ACK timeout) are NEVER masked
/// behind a bare `{"ok": true}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneActionReceipt {
    pub ok: bool,
    pub acked: bool,
    pub delivery_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl PhoneActionReceipt {
    #[must_use]
    pub fn confirmed() -> Self {
        Self {
            ok: true,
            acked: true,
            delivery_status: "confirmed".to_owned(),
            error_code: None,
            error_message: None,
        }
    }

    #[must_use]
    pub fn uncertain(error_code: impl Into<String>, error_message: impl Into<String>) -> Self {
        Self {
            ok: false,
            acked: false,
            delivery_status: "uncertain_after_dispatch".to_owned(),
            error_code: Some(error_code.into()),
            error_message: Some(error_message.into()),
        }
    }
}

/// Unified runtime bridge allowing hosts (such as `apps/rust-cua`) to back
/// [`AndroidPhoneAdapter`] directly with the single shared `cua-devices`
/// (`DeviceRuntime` + `AndroidDeviceAdapter` + scrcpy v4 + L1–L4 anti-detect)
/// session instead of running a second direct-ADB transport stack.
pub trait PhoneRuntimeBridge: Send + Sync {
    fn discover_devices<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>>;

    /// Connects a saved wireless endpoint (`host:port`) through the unified runtime
    /// so cold-start wireless phones remain reachable when a runtime bridge is mounted.
    fn connect_wireless<'a>(
        &'a self,
        address: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AndroidDeviceRecord, TargetError>> {
        let addr = address.to_owned();
        Box::pin(async move {
            Err(TargetError::Offline {
                target_id: format!("android:{addr}"),
                reason: "runtime bridge does not implement wireless connect".to_owned(),
            })
        })
    }

    fn screenshot_png<'a>(
        &'a self,
        serial: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>>;

    /// Optional single-pass encoded screenshot returning a complete `phone_screenshot` JSON
    /// payload where `width`/`height` reflect physical screen pixels and `image_width`/`image_height`
    /// reflect the encoded preview image (avoiding PNG decode -> re-encode overhead).
    fn screenshot_payload<'a>(
        &'a self,
        _serial: &'a str,
        _max_edge: u32,
        _quality: u8,
        _format: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Option<Value>, TargetError>> {
        Box::pin(async { Ok(None) })
    }

    fn tap<'a>(
        &'a self,
        serial: &'a str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>>;

    #[allow(clippy::too_many_arguments)]
    fn swipe<'a>(
        &'a self,
        serial: &'a str,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>>;

    fn text<'a>(
        &'a self,
        serial: &'a str,
        text: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>>;

    fn keyevent<'a>(
        &'a self,
        serial: &'a str,
        keycode: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>>;
}

struct BridgeOnlyAdbExecutor;

impl AdbExecutor for BridgeOnlyAdbExecutor {
    fn run_adb<'a>(
        &'a self,
        _args: &'a [String],
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>> {
        Box::pin(async {
            Err(TargetError::Transport(
                "direct ADB execution is disabled when AndroidPhoneAdapter runs on a PhoneRuntimeBridge"
                    .to_owned(),
            ))
        })
    }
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
    fn adb_path(&self) -> Option<&Path> {
        Some(&self.adb_path)
    }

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
    if let Some(home_path) = std::env::home_dir() {
        search_dirs.push(home_path.join(".local").join("bin"));
        #[cfg(not(windows))]
        search_dirs.push(home_path.join("Android").join("Sdk").join("platform-tools"));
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
    /// Live screen power state when reported by the unified phone runtime (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_on: Option<bool>,
    /// Live wakefulness state (`Awake`/`Dreaming`) when reported (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awake: Option<bool>,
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
            if self.screen_on == Some(false) || self.awake == Some(false) {
                parts.push("screen_off".to_owned());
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
            screen_on: None,
            awake: None,
        });
    }
    records
}

/// Parses `adb shell wm size` output into `(width, height)`.
///
/// Android `input tap/swipe` and `screencap` operate in the active display size:
/// `Override size` takes precedence over `Physical size` when both are reported.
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

/// Encodes plain printable ASCII text safely for `adb shell input text`.
///
/// Android's `InputShellCommand.sendText` calls `KeyCharacterMap.getEvents()`, which returns
/// `null` for non-ASCII / Unicode characters and throws a `NullPointerException` (exit 255).
/// Reject non-ASCII deterministically before spawning `adb` with
/// [`TargetError::UnsupportedUnicodeText`] (`unicode_input_requires_scrcpy`) so callers route
/// Chinese/Unicode text through scrcpy's `SET_CLIPBOARD(paste=true)` control channel instead.
///
/// Also rejects NUL and ASCII control characters, encodes spaces as `%s` (Android
/// `input text` convention), and wraps in POSIX single quotes so Android's
/// device-side `/system/bin/sh` never evaluates `;`, `|`, `$()`, or backticks.
pub fn encode_android_input_text(text: &str) -> Result<String, TargetError> {
    if text.is_empty() || text.len() > MAX_PHONE_TEXT_BYTES {
        return Err(TargetError::InvalidArguments(format!(
            "text must be 1..={MAX_PHONE_TEXT_BYTES} UTF-8 bytes"
        )));
    }
    if !text.is_ascii() {
        return Err(TargetError::UnsupportedUnicodeText(
            "adb shell input text only supports printable ASCII (0x20..=0x7E); use scrcpy control channel SET_CLIPBOARD for Chinese/Unicode text"
                .to_owned(),
        ));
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

/// Computes proportional target dimensions capped at `max_edge` on the long
/// edge. `max_edge = 0` or an already-small image leaves dimensions unchanged.
fn scaled_screenshot_dims(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    if max_edge == 0 || width.max(height) <= max_edge {
        return (width, height);
    }
    let (w, h) = (u64::from(width), u64::from(height));
    let edge = u64::from(max_edge);
    if w >= h {
        let target_h = ((h * edge + w / 2) / w).max(1);
        (max_edge, target_h as u32)
    } else {
        let target_w = ((w * edge + h / 2) / h).max(1);
        (target_w as u32, max_edge)
    }
}

thread_local! {
    static PHONE_THREAD_RESIZER: RefCell<FirResizer> = RefCell::new(FirResizer::new());
}

/// Matches `src/frame.rs` opaque scan so alpha premultiplication is skipped on
/// opaque phone frames while transparent pixels still resample cleanly.
#[inline]
fn is_fully_opaque_rgba(source: &RgbaImage) -> bool {
    const ALPHA_MASK_U64: u64 = 0xff00_0000_ff00_0000;
    let raw = source.as_raw();
    let mut blocks = raw.chunks_exact(64);
    for block in &mut blocks {
        let w0 = u64::from_le_bytes(block[0..8].try_into().unwrap_or([0u8; 8]));
        let w1 = u64::from_le_bytes(block[8..16].try_into().unwrap_or([0u8; 8]));
        let w2 = u64::from_le_bytes(block[16..24].try_into().unwrap_or([0u8; 8]));
        let w3 = u64::from_le_bytes(block[24..32].try_into().unwrap_or([0u8; 8]));
        let w4 = u64::from_le_bytes(block[32..40].try_into().unwrap_or([0u8; 8]));
        let w5 = u64::from_le_bytes(block[40..48].try_into().unwrap_or([0u8; 8]));
        let w6 = u64::from_le_bytes(block[48..56].try_into().unwrap_or([0u8; 8]));
        let w7 = u64::from_le_bytes(block[56..64].try_into().unwrap_or([0u8; 8]));
        if ((w0 & w1 & w2 & w3 & w4 & w5 & w6 & w7) & ALPHA_MASK_U64) != ALPHA_MASK_U64 {
            return false;
        }
    }
    blocks.remainder().chunks_exact(4).all(|px| px[3] == 255)
}

/// SIMD `fast_image_resize` U8x4 Bilinear resize with thread-local `Resizer`.
fn resize_rgba_bilinear(source: &RgbaImage, dst_w: u32, dst_h: u32) -> RgbaImage {
    if dst_w == 0 || dst_h == 0 {
        return RgbaImage::new(dst_w, dst_h);
    }
    let (src_w, src_h) = source.dimensions();
    if src_w == 0 || src_h == 0 {
        return RgbaImage::new(dst_w, dst_h);
    }
    let fallback = |src: &RgbaImage| {
        image::imageops::resize(src, dst_w, dst_h, image::imageops::FilterType::Triangle)
    };
    let Some(total_bytes) = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return fallback(source);
    };
    let mut dst_buf = vec![0u8; total_bytes];
    let Ok(mut dst) = FirImage::from_slice_u8(dst_w, dst_h, &mut dst_buf, FirPixelType::U8x4)
    else {
        return fallback(source);
    };
    let Ok(src_ref) = FirImageRef::new(src_w, src_h, source.as_raw(), FirPixelType::U8x4) else {
        return fallback(source);
    };
    let opaque = is_fully_opaque_rgba(source);
    let options = FirResizeOptions::new()
        .resize_alg(FirResizeAlg::Convolution(FirFilterType::Bilinear))
        .use_alpha(!opaque);
    let resized = PHONE_THREAD_RESIZER.with(|cell| {
        let mut resizer = cell.borrow_mut();
        resizer.resize(&src_ref, &mut dst, &options)
    });
    if resized.is_err() {
        return fallback(source);
    }
    RgbaImage::from_raw(dst_w, dst_h, dst_buf).unwrap_or_else(|| fallback(source))
}

/// Encodes an RGBA image as JPEG (alpha channel ignored) using SIMD
/// `jpeg-encoder`, preserving `image::codecs::jpeg::JpegEncoder`'s 4:4:4 chroma
/// subsampling and stepping down quality only when the complete JSON payload
/// would exceed [`PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES`].
fn encode_jpeg_with_budget(
    rgba: &RgbaImage,
    requested_quality: u8,
) -> Result<Vec<u8>, TargetError> {
    let width = u16::try_from(rgba.width()).map_err(|_| {
        TargetError::Protocol(format!(
            "phone screenshot JPEG width {} exceeds u16::MAX",
            rgba.width()
        ))
    })?;
    let height = u16::try_from(rgba.height()).map_err(|_| {
        TargetError::Protocol(format!(
            "phone screenshot JPEG height {} exceeds u16::MAX",
            rgba.height()
        ))
    })?;
    if width == 0 || height == 0 {
        return Err(TargetError::Protocol(format!(
            "phone screenshot JPEG invalid zero dimensions ({}x{})",
            rgba.width(),
            rgba.height()
        )));
    }
    let mut qualities = vec![requested_quality];
    for &candidate in JPEG_QUALITY_RETRY_LADDER {
        if candidate < requested_quality {
            qualities.push(candidate);
        }
    }
    let mut last_encoded: Option<Vec<u8>> = None;
    for quality in qualities {
        let mut encoded = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut encoded, quality);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
        encoder
            .encode(rgba.as_raw(), width, height, jpeg_encoder::ColorType::Rgba)
            .map_err(|err| {
                TargetError::Protocol(format!("phone screenshot JPEG encode failed: {err}"))
            })?;
        let base64_len = encoded.len().div_ceil(3) * 4;
        let estimated_json_len =
            base64_len.saturating_add(PHONE_SCREENSHOT_JSON_FIXED_OVERHEAD_BYTES);
        last_encoded = Some(encoded);
        if estimated_json_len <= PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES {
            break;
        }
    }
    last_encoded.ok_or_else(|| {
        TargetError::Protocol("phone screenshot JPEG encode produced no output".to_owned())
    })
}

/// Encodes a validated phone screenshot into a transport-safe JSON tool payload.
///
/// `width`/`height` always report the device's physical pixel dimensions so
/// coordinate tools (`phone_tap`, `phone_swipe`) remain exact even when the
/// transmitted preview is downscaled; `image_width`/`image_height` report the
/// actual dimensions of the encoded `image_base64` image. JPEG is the compact
/// default (long edge capped at `DEFAULT_SCREENSHOT_MAX_EDGE`); `format = "png"`
/// keeps lossless output and the legacy `png_base64` alias.
pub fn encode_phone_screenshot_payload(
    serial: &str,
    shot: &PhoneScreenshot,
    max_edge: u32,
    quality: u8,
    format: &str,
) -> Result<Value, TargetError> {
    if !(1..=100).contains(&quality) {
        return Err(TargetError::InvalidArguments(format!(
            "quality ({quality}) must be in 1..=100"
        )));
    }
    let normalized_format = format.trim().to_ascii_lowercase();
    let use_jpeg = match normalized_format.as_str() {
        "jpeg" => true,
        "png" => false,
        other => {
            return Err(TargetError::InvalidArguments(format!(
                "unsupported format '{other}': expected \"jpeg\" or \"png\""
            )));
        }
    };
    if shot.width == 0 || shot.height == 0 {
        return Err(TargetError::Protocol(format!(
            "screenshot for '{serial}' has invalid zero dimensions ({}x{})",
            shot.width, shot.height
        )));
    }
    let decoded = image::load_from_memory_with_format(&shot.png_bytes, image::ImageFormat::Png)
        .map_err(|err| {
            TargetError::Protocol(format!(
                "screenshot for '{serial}' could not be decoded as PNG: {err}"
            ))
        })?;
    if decoded.width() != shot.width || decoded.height() != shot.height {
        return Err(TargetError::Protocol(format!(
            "screenshot for '{serial}' dimension mismatch: metadata {}x{} vs decoded {}x{}",
            shot.width,
            shot.height,
            decoded.width(),
            decoded.height()
        )));
    }
    let original_png_bytes_len = shot.png_bytes.len();
    let (target_width, target_height) = scaled_screenshot_dims(shot.width, shot.height, max_edge);
    let resized_png = (target_width, target_height) != (shot.width, shot.height);

    if use_jpeg {
        let rgba = decoded.into_rgba8();
        let resized: Cow<'_, RgbaImage> = if resized_png {
            Cow::Owned(resize_rgba_bilinear(&rgba, target_width, target_height))
        } else {
            Cow::Borrowed(&rgba)
        };
        let jpeg_bytes = encode_jpeg_with_budget(resized.as_ref(), quality)?;
        let image_width = resized.width();
        let image_height = resized.height();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        Ok(json!({
            "serial": serial,
            "width": shot.width,
            "height": shot.height,
            "image_width": image_width,
            "image_height": image_height,
            "bytes_len": jpeg_bytes.len(),
            "original_png_bytes_len": original_png_bytes_len,
            "mime_type": "image/jpeg",
            "image_base64": encoded,
        }))
    } else {
        let png_bytes = if resized_png {
            use image::ImageEncoder;
            use image::codecs::png::{CompressionType, FilterType, PngEncoder};

            let rgba = decoded.into_rgba8();
            let resized = resize_rgba_bilinear(&rgba, target_width, target_height);
            let mut bytes = Vec::new();
            PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, FilterType::Sub)
                .write_image(
                    resized.as_raw(),
                    target_width,
                    target_height,
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|err| {
                    TargetError::Protocol(format!("phone screenshot PNG encode failed: {err}"))
                })?;
            bytes
        } else {
            shot.png_bytes.clone()
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        Ok(json!({
            "serial": serial,
            "width": shot.width,
            "height": shot.height,
            "image_width": target_width,
            "image_height": target_height,
            "bytes_len": png_bytes.len(),
            "original_png_bytes_len": original_png_bytes_len,
            "mime_type": "image/png",
            "image_base64": encoded.clone(),
            "png_base64": encoded,
        }))
    }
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
    /// Optional strict scope: when `Some(set)`, enumeration (`phone_devices`), screenshot,
    /// and all input actions are restricted strictly to serials in `set` (empty `Some({})`
    /// allows zero devices instead of meaning "all").
    pinned_serials: Arc<RwLock<Option<BTreeSet<String>>>>,
    /// When true, input tools (`phone_tap`, `phone_swipe`, `phone_text`, `phone_keyevent`)
    /// are omitted from descriptors and rejected at invocation time (`observe` mode).
    observe_only: bool,
    verified: Arc<RwLock<VerificationState>>,
    timeout: Duration,
    wireless_addresses: Vec<String>,
    runtime_bridge: Option<Arc<dyn PhoneRuntimeBridge>>,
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

    /// Creates an adapter backed directly by a unified [`PhoneRuntimeBridge`]
    /// (zero standalone ADB stack).
    pub fn from_runtime_bridge(bridge: Arc<dyn PhoneRuntimeBridge>) -> Self {
        Self::with_executor(Arc::new(BridgeOnlyAdbExecutor)).with_runtime_bridge(bridge)
    }

    /// Creates an adapter backed by a custom [`AdbExecutor`].
    pub fn with_executor(executor: Arc<dyn AdbExecutor>) -> Self {
        Self {
            executor,
            authorized_serials: Arc::new(RwLock::new(BTreeSet::new())),
            blocked_serials: Arc::new(RwLock::new(BTreeSet::new())),
            pinned_serials: Arc::new(RwLock::new(None)),
            observe_only: false,
            verified: Arc::new(RwLock::new(VerificationState::default())),
            timeout: Duration::from_millis(DEFAULT_ADB_TIMEOUT_MS),
            wireless_addresses: Vec::new(),
            runtime_bridge: None,
        }
    }

    /// Attaches a unified [`PhoneRuntimeBridge`] so all discovery, screenshot, and input
    /// operations share the single `cua-devices` scrcpy v4 + L1–L4 session.
    #[must_use]
    pub fn with_runtime_bridge(mut self, bridge: Arc<dyn PhoneRuntimeBridge>) -> Self {
        self.runtime_bridge = Some(bridge);
        self
    }

    /// Phones the user saved by network address. `phone_devices` connects the ones that
    /// are not listed yet.
    #[must_use]
    pub fn with_wireless_addresses(mut self, addresses: Vec<String>) -> Self {
        self.wireless_addresses = addresses;
        self
    }

    /// Pin this adapter strictly to a fixed set of serials for enumeration, observation,
    /// and input. Unlike `with_allowed_serials`, an empty set here allows ZERO devices.
    pub fn with_pinned_serials<I, S>(self, serials: I) -> Result<Self, TargetError>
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
            .pinned_serials
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(set);
        Ok(self)
    }

    /// Restrict this adapter to read-only discovery and screenshot tools only (`observe` mode).
    #[must_use]
    pub fn with_observe_only(mut self, observe_only: bool) -> Self {
        self.observe_only = observe_only;
        self
    }

    fn ensure_serial_in_scope(&self, serial: &str) -> Result<(), TargetError> {
        let guard = self
            .pinned_serials
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pinned) = guard.as_ref()
            && !pinned.contains(serial)
        {
            return Err(TargetError::Unauthorized {
                target_id: format!("android:{serial}"),
                reason: format!("serial '{serial}' is outside this task's pinned phone scope"),
            });
        }
        Ok(())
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

    /// Returns the resolved `adb` executable path when backed by [`SystemAdbExecutor`].
    pub fn adb_path(&self) -> Option<&Path> {
        self.executor.adb_path()
    }

    /// Queries the active touch/display resolution via `adb -s <serial> shell wm size`,
    /// preferring `Override size` over `Physical size` to match `adb input tap/swipe`.
    pub async fn query_display_size(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<(u32, u32), TargetError> {
        validate_android_serial(serial)?;
        let args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            "wm".to_owned(),
            "size".to_owned(),
        ];
        let out = self.executor.run_adb(&args, self.timeout, cancel).await?;
        if !out.succeeded() {
            return Err(TargetError::ExecutionFailed(format!(
                "adb wm size failed on '{serial}' (exit {:?}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_wm_size(&stdout).ok_or_else(|| {
            TargetError::Protocol(format!(
                "adb wm size for '{serial}' returned unparseable output: {}",
                stdout.trim()
            ))
        })
    }

    /// Runs `adb devices -l` (or delegates to the mounted [`PhoneRuntimeBridge`]) and returns
    /// all discovered Android device records.
    pub async fn discover_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<AndroidDeviceRecord>, TargetError> {
        if let Some(ref bridge) = self.runtime_bridge {
            return bridge.discover_devices(cancel).await;
        }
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
        if let Some(ref bridge) = self.runtime_bridge {
            return bridge.connect_wireless(address, cancel).await;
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
            .filter(|r| self.ensure_serial_in_scope(&r.serial).is_ok())
            .map(|r| {
                let verified_controllable =
                    !self.observe_only && self.is_serial_permitted(&r.serial) && ver.is_controllable(&r.serial);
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

    /// Captures a raw PNG screenshot (delegating to [`PhoneRuntimeBridge`] scrcpy RGBA cache
    /// when mounted, or `adb -s <serial> exec-out screencap -p` otherwise) and validates size
    /// cap, PNG magic bytes, and decoded dimensions.
    pub async fn screenshot_png(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneScreenshot, TargetError> {
        self.require_online_observable_device(serial, cancel.clone())
            .await?;
        if let Some(ref bridge) = self.runtime_bridge {
            let shot = bridge.screenshot_png(serial, cancel).await?;
            self.verified
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .screenshot_verified
                .insert(serial.to_owned());
            return Ok(shot);
        }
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

    /// Dispatches one tap at `(x, y)` via `PhoneRuntimeBridge` (or `adb shell input tap`).
    pub async fn tap_with_receipt(
        &self,
        serial: &str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        if let Some(ref bridge) = self.runtime_bridge {
            let receipt = bridge.tap(serial, x, y, cancel).await?;
            if receipt.ok && receipt.acked {
                self.record_input_verified_if_still_authorized(serial);
            }
            return Ok(receipt);
        }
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
        Ok(PhoneActionReceipt::confirmed())
    }

    /// Dispatches one tap at `(x, y)` via `adb -s <serial> shell input tap <x> <y>`.
    pub async fn tap(
        &self,
        serial: &str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        let receipt = self.tap_with_receipt(serial, x, y, cancel).await?;
        if !receipt.ok {
            return Err(TargetError::ExecutionFailed(
                receipt
                    .error_message
                    .unwrap_or_else(|| receipt.delivery_status),
            ));
        }
        Ok(())
    }

    /// Dispatches one swipe gesture and returns its structured [`PhoneActionReceipt`].
    #[allow(clippy::too_many_arguments)]
    pub async fn swipe_with_receipt(
        &self,
        serial: &str,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        if duration_ms == 0 {
            return Err(TargetError::InvalidArguments(format!(
                "duration_ms ({duration_ms}) must be >= 1"
            )));
        }
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        if let Some(ref bridge) = self.runtime_bridge {
            let receipt = bridge
                .swipe(serial, x1, y1, x2, y2, duration_ms, cancel)
                .await?;
            if receipt.ok && receipt.acked {
                self.record_input_verified_if_still_authorized(serial);
            }
            return Ok(receipt);
        }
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
        Ok(PhoneActionReceipt::confirmed())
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
        let receipt = self
            .swipe_with_receipt(serial, x1, y1, x2, y2, duration_ms, cancel)
            .await?;
        if !receipt.ok {
            return Err(TargetError::ExecutionFailed(
                receipt
                    .error_message
                    .unwrap_or_else(|| receipt.delivery_status),
            ));
        }
        Ok(())
    }

    /// Types text and returns its structured [`PhoneActionReceipt`] so callers can inspect
    /// `acked` / `delivery_status` / `error_code` instead of assuming `ok: true`.
    pub async fn text_with_receipt(
        &self,
        serial: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        if let Some(ref bridge) = self.runtime_bridge {
            if text.is_empty() || text.len() > MAX_PHONE_TEXT_BYTES {
                return Err(TargetError::InvalidArguments(format!(
                    "text length must be 1..={MAX_PHONE_TEXT_BYTES} bytes"
                )));
            }
            self.require_authorized_input_device(serial, cancel.clone())
                .await?;
            let receipt = bridge.text(serial, text, cancel).await?;
            if receipt.ok && receipt.acked {
                self.record_input_verified_if_still_authorized(serial);
            }
            return Ok(receipt);
        }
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
        Ok(PhoneActionReceipt::confirmed())
    }

    /// Types sanitized text (delegating Unicode-capable scrcpy input to [`PhoneRuntimeBridge`]
    /// when mounted, or sanitized ASCII `adb shell input text` otherwise).
    pub async fn text(
        &self,
        serial: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        let receipt = self.text_with_receipt(serial, text, cancel).await?;
        if !receipt.ok {
            return Err(TargetError::ExecutionFailed(
                receipt
                    .error_message
                    .unwrap_or_else(|| receipt.delivery_status),
            ));
        }
        Ok(())
    }

    /// Sends one Android keyevent and returns its structured [`PhoneActionReceipt`].
    pub async fn keyevent_with_receipt(
        &self,
        serial: &str,
        keycode: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        let validated_key = validate_android_keyevent(keycode)?;
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        if let Some(ref bridge) = self.runtime_bridge {
            let receipt = bridge.keyevent(serial, &validated_key, cancel).await?;
            if receipt.ok && receipt.acked {
                self.record_input_verified_if_still_authorized(serial);
            }
            return Ok(receipt);
        }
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
        Ok(PhoneActionReceipt::confirmed())
    }

    /// Sends one Android keyevent (`0..=999` or `KEYCODE_*`) via
    /// `adb -s <serial> shell input keyevent <keycode>`.
    pub async fn keyevent(
        &self,
        serial: &str,
        keycode: &str,
        cancel: CancellationToken,
    ) -> Result<(), TargetError> {
        let receipt = self.keyevent_with_receipt(serial, keycode, cancel).await?;
        if !receipt.ok {
            return Err(TargetError::ExecutionFailed(
                receipt
                    .error_message
                    .unwrap_or_else(|| receipt.delivery_status),
            ));
        }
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
                description: "Capture a verified screenshot from an online Android device via ADB. Returns a compact JPEG by default (long edge capped at max_edge=1280) so results stay well below model tool-output limits; pass format=\"png\" for lossless PNG or max_edge=0 for full resolution. Coordinates for phone_tap/phone_swipe always use the reported physical width x height pixels, while image_width x image_height describe the transmitted preview image.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "serial": {
                            "type": "string",
                            "description": "ADB device serial returned by phone_devices."
                        },
                        "max_edge": {
                            "type": "integer",
                            "minimum": 0,
                            "default": DEFAULT_SCREENSHOT_MAX_EDGE,
                            "description": "Longest edge of the transmitted preview image in pixels; 0 disables resizing."
                        },
                        "quality": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 100,
                            "default": DEFAULT_SCREENSHOT_JPEG_QUALITY,
                            "description": "JPEG quality (1..=100) when format is \"jpeg\"."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["jpeg", "png"],
                            "default": "jpeg",
                            "description": "Transmitted image encoding: \"jpeg\" (compact default) or \"png\" (lossless)."
                        }
                    },
                    "required": ["serial"],
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::AndroidPhone,
            },
        ];

        let has_authorized = !self.observe_only
            && self
                .pinned_serials
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_none_or(|set| !set.is_empty());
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
                                "default": 300,
                                "description": "Swipe duration in milliseconds (>= 1)."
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
                    self.connect_saved_wireless(&cancel).await;
                    let records = self.discover_devices(cancel).await?;
                    let ver = self.verified.read().unwrap_or_else(|e| e.into_inner());
                    let devices: Vec<Value> = records
                        .into_iter()
                        .filter(|r| self.ensure_serial_in_scope(&r.serial).is_ok())
                        .map(|r| {
                            let verified_controllable = !self.observe_only
                                && self.is_serial_permitted(&r.serial)
                                && ver.is_controllable(&r.serial);
                            let info = r.to_target_device_info(verified_controllable);
                            let mut val = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
                            if let Some(map) = val.as_object_mut() {
                                if let Some(screen_on) = r.screen_on {
                                    map.insert("screen_on".to_owned(), json!(screen_on));
                                }
                                if let Some(awake) = r.awake {
                                    map.insert("awake".to_owned(), json!(awake));
                                }
                            }
                            val
                        })
                        .collect();
                    Ok(json!({ "devices": devices }))
                }
                PHONE_SCREENSHOT_TOOL => {
                    let serial = require_string_field(obj, "serial")?;
                    self.ensure_serial_in_scope(serial)?;
                    let max_edge = match obj.get("max_edge") {
                        None | Some(Value::Null) => DEFAULT_SCREENSHOT_MAX_EDGE,
                        Some(_) => require_u32_field(obj, "max_edge")?,
                    };
                    let quality = match obj.get("quality") {
                        None | Some(Value::Null) => DEFAULT_SCREENSHOT_JPEG_QUALITY,
                        Some(_) => {
                            let raw = require_u32_field(obj, "quality")?;
                            if !(1..=100).contains(&raw) {
                                return Err(TargetError::InvalidArguments(format!(
                                    "field 'quality' must be in 1..=100 (got {raw})"
                                )));
                            }
                            raw as u8
                        }
                    };
                    let format = match obj.get("format") {
                        None | Some(Value::Null) => "jpeg",
                        Some(Value::String(value)) => value.as_str(),
                        Some(_) => {
                            return Err(TargetError::InvalidArguments(
                                "field 'format' must be the string \"jpeg\" or \"png\""
                                    .to_owned(),
                            ));
                        }
                    };
                    if let Some(ref bridge) = self.runtime_bridge {
                        self.require_online_observable_device(serial, cancel.clone())
                            .await?;
                        if let Some(payload) = bridge
                            .screenshot_payload(serial, max_edge, quality, format, cancel.clone())
                            .await?
                        {
                            self.verified
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .screenshot_verified
                                .insert(serial.to_owned());
                            return Ok(payload);
                        }
                    }
                    let shot = self.screenshot_png(serial, cancel).await?;
                    encode_phone_screenshot_payload(&shot.serial, &shot, max_edge, quality, format)
                }
                PHONE_TAP_TOOL => {
                    if self.observe_only {
                        return Err(TargetError::Unauthorized {
                            target_id: "android".to_owned(),
                            reason: "phone_tap is disabled in observe-only mode".to_owned(),
                        });
                    }
                    let serial = require_string_field(obj, "serial")?;
                    self.ensure_serial_in_scope(serial)?;
                    let x = require_u32_field(obj, "x")?;
                    let y = require_u32_field(obj, "y")?;
                    let receipt = self.tap_with_receipt(serial, x, y, cancel).await?;
                    let mut out = json!({
                        "ok": receipt.ok,
                        "acked": receipt.acked,
                        "delivery_status": receipt.delivery_status,
                        "serial": serial,
                        "action": "tap",
                        "x": x,
                        "y": y
                    });
                    if let Some(code) = receipt.error_code {
                        out["error_code"] = json!(code);
                    }
                    if let Some(msg) = receipt.error_message {
                        out["error_message"] = json!(msg);
                    }
                    Ok(out)
                }
                PHONE_SWIPE_TOOL => {
                    if self.observe_only {
                        return Err(TargetError::Unauthorized {
                            target_id: "android".to_owned(),
                            reason: "phone_swipe is disabled in observe-only mode".to_owned(),
                        });
                    }
                    let serial = require_string_field(obj, "serial")?;
                    self.ensure_serial_in_scope(serial)?;
                    let x1 = require_u32_field(obj, "x1")?;
                    let y1 = require_u32_field(obj, "y1")?;
                    let x2 = require_u32_field(obj, "x2")?;
                    let y2 = require_u32_field(obj, "y2")?;
                    let duration_ms = match obj.get("duration_ms") {
                        None | Some(Value::Null) => 300,
                        Some(_) => require_u32_field(obj, "duration_ms")?,
                    };
                    let receipt = self
                        .swipe_with_receipt(serial, x1, y1, x2, y2, duration_ms, cancel)
                        .await?;
                    let mut out = json!({
                        "ok": receipt.ok,
                        "acked": receipt.acked,
                        "delivery_status": receipt.delivery_status,
                        "serial": serial,
                        "action": "swipe",
                        "x1": x1, "y1": y1, "x2": x2, "y2": y2,
                        "duration_ms": duration_ms
                    });
                    if let Some(code) = receipt.error_code {
                        out["error_code"] = json!(code);
                    }
                    if let Some(msg) = receipt.error_message {
                        out["error_message"] = json!(msg);
                    }
                    Ok(out)
                }
                PHONE_TEXT_TOOL => {
                    if self.observe_only {
                        return Err(TargetError::Unauthorized {
                            target_id: "android".to_owned(),
                            reason: "phone_text is disabled in observe-only mode".to_owned(),
                        });
                    }
                    let serial = require_string_field(obj, "serial")?;
                    self.ensure_serial_in_scope(serial)?;
                    let text = require_string_field(obj, "text")?;
                    let receipt = self.text_with_receipt(serial, text, cancel).await?;
                    let mut out = json!({
                        "ok": receipt.ok,
                        "acked": receipt.acked,
                        "effect_confirmed": receipt.ok,
                        "delivery_status": receipt.delivery_status,
                        "serial": serial,
                        "action": "text"
                    });
                    if let Some(code) = receipt.error_code {
                        out["error_code"] = json!(code);
                    }
                    if let Some(msg) = receipt.error_message {
                        out["error_message"] = json!(msg);
                    }
                    Ok(out)
                }
                PHONE_KEYEVENT_TOOL => {
                    if self.observe_only {
                        return Err(TargetError::Unauthorized {
                            target_id: "android".to_owned(),
                            reason: "phone_keyevent is disabled in observe-only mode".to_owned(),
                        });
                    }
                    let serial = require_string_field(obj, "serial")?;
                    self.ensure_serial_in_scope(serial)?;
                    let keycode = require_string_field(obj, "keycode")?;
                    let receipt = self.keyevent_with_receipt(serial, keycode, cancel).await?;
                    let mut out = json!({
                        "ok": receipt.ok,
                        "acked": receipt.acked,
                        "delivery_status": receipt.delivery_status,
                        "serial": serial,
                        "action": "keyevent",
                        "keycode": keycode
                    });
                    if let Some(code) = receipt.error_code {
                        out["error_code"] = json!(code);
                    }
                    if let Some(msg) = receipt.error_message {
                        out["error_message"] = json!(msg);
                    }
                    Ok(out)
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
phone-sim-01           device product:sim_phone model:Pixel_9 device:sim transport_id:7
unauth01               unauthorized usb:1-2 transport_id:4
offline-sim-02         offline transport_id:3
udev99                 no permissions (missing udev rules) transport_id:9
";
        let records = parse_adb_devices_l(sample);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].serial, "phone-sim-01");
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
        assert!(validate_android_serial("phone-sim-01").is_ok());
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
        let unicode_err = encode_android_input_text("150 手动风量调节阀")
            .expect_err("non-ASCII text must be rejected pre-dispatch");
        assert_eq!(unicode_err.code(), "unicode_input_requires_scrcpy");
        assert!(matches!(unicode_err, TargetError::UnsupportedUnicodeText(_)));
    }

    #[tokio::test]
    async fn adb_text_rejects_unicode_pre_dispatch_with_zero_subprocess_and_allows_ascii() {
        let mock = Arc::new(MockAdb::new(
            "List of devices attached\ndemo_phone_01 device model:TestPhone\n",
            make_valid_png(16, 32),
        ));
        let adapter =
            AndroidPhoneAdapter::with_executor(Arc::clone(&mock) as Arc<dyn AdbExecutor>);

        // Non-ASCII Chinese text MUST fail pre-dispatch with `unicode_input_requires_scrcpy`
        // and ZERO `adb` subprocess invocations (never triggering Android NPE exit 255).
        let err = adapter
            .text("demo_phone_01", "150 手动风量调节阀", CancellationToken::new())
            .await
            .expect_err("Chinese text must fail pre-dispatch on pure ADB");
        assert_eq!(err.code(), "unicode_input_requires_scrcpy");
        assert!(matches!(err, TargetError::UnsupportedUnicodeText(_)));
        assert!(
            mock.calls().is_empty(),
            "pure ADB must spawn ZERO subprocesses when rejecting non-ASCII text"
        );

        // Symmetric positive control: printable ASCII still executes `adb shell input text`.
        adapter
            .text("demo_phone_01", "hello 150", CancellationToken::new())
            .await
            .expect("printable ASCII must succeed over ADB");
        let calls = mock.calls();
        let input_calls: Vec<&Vec<String>> = calls
            .iter()
            .filter(|c| c.get(2).map(String::as_str) == Some("shell"))
            .collect();
        assert_eq!(input_calls.len(), 1);
        assert_eq!(
            input_calls[0],
            &vec![
                "-s".to_owned(),
                "demo_phone_01".to_owned(),
                "shell".to_owned(),
                "input".to_owned(),
                "text".to_owned(),
                "'hello%s150'".to_owned(),
            ]
        );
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
            devices
                .iter()
                .find(|d| d.serial == "phone-sim-01" && d.is_adb_online())
                .or_else(|| devices.iter().find(|d| d.is_adb_online()))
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

    /// Deterministic 1440x3200 gradient + textured-noise PNG mimicking a real
    /// high-resolution phone screenshot whose raw PNG payload exceeds 1 MiB.
    fn make_phone_screenshot_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbImage::new(width, height);
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let grad_r = (x * 255 / width.max(1)) as u8;
            let grad_g = (y * 255 / height.max(1)) as u8;
            let band = if ((x / 48) + (y / 96)) % 2 == 0 { 20 } else { 0 };
            let texture = ((state as u32) ^ (x.wrapping_mul(7) ^ y.wrapping_mul(13))) & 0x07;
            *pixel = image::Rgb([
                grad_r.wrapping_add(band).wrapping_add((texture & 0x01) as u8),
                grad_g.wrapping_add(band / 2).wrapping_add(((texture >> 1) & 0x01) as u8),
                128u8.wrapping_add(((texture >> 2) & 0x03) as u8),
            ]);
        }
        let mut cursor = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode high-entropy test png");
        cursor.into_inner()
    }

    #[test]
    fn phone_screenshot_payload_downscales_and_reencodes_large_capture_as_compact_jpeg() {
        let png_bytes = make_phone_screenshot_png(1440, 3200);
        assert!(
            png_bytes.len() > 1_048_576,
            "fixture must exceed 1 MiB like a real 1440x3200 phone screenshot (got {} bytes)",
            png_bytes.len()
        );
        let shot = validate_png_screenshot("phone-sim-01", png_bytes.clone()).expect("valid png");
        assert_eq!((shot.width, shot.height), (1440, 3200));

        let payload = encode_phone_screenshot_payload(
            "phone-sim-01",
            &shot,
            DEFAULT_SCREENSHOT_MAX_EDGE,
            DEFAULT_SCREENSHOT_JPEG_QUALITY,
            "jpeg",
        )
        .expect("encode jpeg payload");

        let serialized = serde_json::to_vec(&payload).expect("serialize payload");
        assert!(
            serialized.len() < 512_000,
            "serialized phone_screenshot JSON must stay far below 1 MiB (got {} bytes)",
            serialized.len()
        );
        assert_eq!(payload["serial"], json!("phone-sim-01"));
        assert_eq!(payload["width"], json!(1440));
        assert_eq!(payload["height"], json!(3200));
        assert_eq!(payload["image_width"], json!(576));
        assert_eq!(payload["image_height"], json!(1280));
        assert_eq!(payload["mime_type"], json!("image/jpeg"));
        assert_eq!(payload["original_png_bytes_len"], json!(png_bytes.len()));
        assert!(payload.get("png_base64").is_none());

        let encoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(payload["image_base64"].as_str().expect("image_base64 string"))
            .expect("valid base64");
        assert_eq!(payload["bytes_len"], json!(encoded_bytes.len()));
        assert!(
            encoded_bytes.starts_with(&[0xFF, 0xD8]),
            "encoded preview must carry JPEG SOI magic"
        );
        let decoded = image::load_from_memory_with_format(&encoded_bytes, image::ImageFormat::Jpeg)
            .expect("valid JPEG preview");
        assert_eq!((decoded.width(), decoded.height()), (576, 1280));
    }

    #[test]
    fn phone_screenshot_payload_max_edge_zero_keeps_full_resolution_and_validates_parameters() {
        let png_bytes = make_phone_screenshot_png(1440, 3200);
        let shot = validate_png_screenshot("phone-sim-01", png_bytes).expect("valid png");

        // max_edge = 0 disables resizing while still reporting physical dimensions.
        let full = encode_phone_screenshot_payload("phone-sim-01", &shot, 0, 82, "jpeg")
            .expect("max_edge=0 jpeg");
        assert_eq!(full["width"], json!(1440));
        assert_eq!(full["height"], json!(3200));
        assert_eq!(full["image_width"], json!(1440));
        assert_eq!(full["image_height"], json!(3200));
        assert_eq!(full["mime_type"], json!("image/jpeg"));
        let full_bytes = base64::engine::general_purpose::STANDARD
            .decode(full["image_base64"].as_str().expect("image_base64 string"))
            .expect("valid base64");
        let full_decoded =
            image::load_from_memory_with_format(&full_bytes, image::ImageFormat::Jpeg)
                .expect("valid full-resolution JPEG");
        assert_eq!((full_decoded.width(), full_decoded.height()), (1440, 3200));

        // Invalid parameters are rejected explicitly.
        let err_q0 = encode_phone_screenshot_payload("phone-sim-01", &shot, 1280, 0, "jpeg")
            .expect_err("quality 0 must be rejected");
        assert_eq!(err_q0.code(), "invalid_arguments");
        let err_q101 = encode_phone_screenshot_payload("phone-sim-01", &shot, 1280, 101, "jpeg")
            .expect_err("quality 101 must be rejected");
        assert_eq!(err_q101.code(), "invalid_arguments");
        let err_bmp = encode_phone_screenshot_payload("phone-sim-01", &shot, 1280, 82, "bmp")
            .expect_err("format bmp must be rejected");
        assert_eq!(err_bmp.code(), "invalid_arguments");

        // PNG format stays lossless and keeps the legacy `png_base64` field.
        let png_payload = encode_phone_screenshot_payload("phone-sim-01", &shot, 1280, 82, "png")
            .expect("png payload");
        assert_eq!(png_payload["mime_type"], json!("image/png"));
        assert_eq!(png_payload["image_width"], json!(576));
        assert_eq!(png_payload["image_height"], json!(1280));
        assert_eq!(png_payload["image_base64"], png_payload["png_base64"]);
        let png_decoded = base64::engine::general_purpose::STANDARD
            .decode(png_payload["image_base64"].as_str().expect("image_base64 string"))
            .expect("valid base64");
        assert!(png_decoded.starts_with(&PNG_MAGIC));
        let decoded_png = image::load_from_memory_with_format(&png_decoded, image::ImageFormat::Png)
            .expect("valid resized png");
        assert_eq!((decoded_png.width(), decoded_png.height()), (576, 1280));
    }

    #[tokio::test]
    async fn phone_screenshot_invoke_defaults_are_backward_compatible_and_accept_options() {
        let mock = Arc::new(MockAdb::new(
            "List of devices attached\nphone-sim-01 device model:TestPhone\n",
            make_valid_png(64, 128),
        ));
        let adapter = AndroidPhoneAdapter::with_executor(Arc::clone(&mock) as Arc<dyn AdbExecutor>);

        // Legacy call with only `serial` keeps working and now returns compact JPEG by default.
        let legacy = adapter
            .invoke(
                PHONE_SCREENSHOT_TOOL,
                json!({"serial": "phone-sim-01"}),
                CancellationToken::new(),
            )
            .await
            .expect("legacy phone_screenshot call");
        assert_eq!(legacy["serial"], json!("phone-sim-01"));
        assert_eq!(legacy["width"], json!(64));
        assert_eq!(legacy["height"], json!(128));
        assert_eq!(legacy["image_width"], json!(64));
        assert_eq!(legacy["image_height"], json!(128));
        assert_eq!(legacy["mime_type"], json!("image/jpeg"));
        assert!(legacy.get("image_base64").and_then(Value::as_str).is_some());
        assert!(legacy.get("png_base64").is_none());

        // Optional max_edge / format options are honored through the real invoke entry.
        let png = adapter
            .invoke(
                PHONE_SCREENSHOT_TOOL,
                json!({"serial": "phone-sim-01", "max_edge": 32, "format": "png"}),
                CancellationToken::new(),
            )
            .await
            .expect("png option call");
        assert_eq!(png["width"], json!(64));
        assert_eq!(png["height"], json!(128));
        assert_eq!(png["image_width"], json!(16));
        assert_eq!(png["image_height"], json!(32));
        assert_eq!(png["mime_type"], json!("image/png"));
        assert_eq!(png["image_base64"], png["png_base64"]);

        // Invalid quality / format are rejected explicitly through invoke.
        let err_quality = adapter
            .invoke(
                PHONE_SCREENSHOT_TOOL,
                json!({"serial": "phone-sim-01", "quality": 0}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_quality.code(), "invalid_arguments");
        let err_format = adapter
            .invoke(
                PHONE_SCREENSHOT_TOOL,
                json!({"serial": "phone-sim-01", "format": "bmp"}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_format.code(), "invalid_arguments");
    }

    #[test]
    fn parse_wm_size_prefers_override_over_physical_and_rejects_invalid() {
        assert_eq!(
            parse_wm_size("Physical size: 1440x3200\r\n"),
            Some((1440, 3200))
        );
        assert_eq!(
            parse_wm_size("Physical size: 1440x3200\r\nOverride size: 1080x2400\r\n"),
            Some((1080, 2400))
        );
        assert_eq!(parse_wm_size("Physical size: 0x2400\n"), None);
        assert_eq!(parse_wm_size("error: device not found"), None);
    }

    fn encode_direct_jpeg_444(rgba: &RgbaImage, quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut out, quality);
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
        enc.encode(
            rgba.as_raw(),
            u16::try_from(rgba.width()).expect("w fits u16"),
            u16::try_from(rgba.height()).expect("h fits u16"),
            jpeg_encoder::ColorType::Rgba,
        )
        .expect("direct jpeg encode");
        out
    }

    fn estimated_jpeg_json_len(jpeg_bytes: usize) -> usize {
        (jpeg_bytes.div_ceil(3) * 4).saturating_add(PHONE_SCREENSHOT_JSON_FIXED_OVERHEAD_BYTES)
    }

    #[test]
    fn p1_5b_phone_screenshot_jpeg_soi_eoi_decode_dims_and_budget_ladder() {
        let png_bytes = make_phone_screenshot_png(1440, 3200);
        let shot = validate_png_screenshot("phone-jpeg-01", png_bytes).expect("valid png");
        let payload = encode_phone_screenshot_payload(
            "phone-jpeg-01",
            &shot,
            DEFAULT_SCREENSHOT_MAX_EDGE,
            DEFAULT_SCREENSHOT_JPEG_QUALITY,
            "jpeg",
        )
        .expect("jpeg payload");

        let (exp_w, exp_h) =
            scaled_screenshot_dims(shot.width, shot.height, DEFAULT_SCREENSHOT_MAX_EDGE);
        assert_eq!(payload["serial"], json!("phone-jpeg-01"));
        assert_eq!(payload["width"], json!(shot.width));
        assert_eq!(payload["height"], json!(shot.height));
        assert_eq!(payload["image_width"], json!(exp_w));
        assert_eq!(payload["image_height"], json!(exp_h));
        assert_eq!(payload["mime_type"], json!("image/jpeg"));
        assert_eq!(payload["original_png_bytes_len"], json!(shot.png_bytes.len()));
        assert!(payload.get("png_base64").is_none());

        let jpeg_bytes = base64::engine::general_purpose::STANDARD
            .decode(payload["image_base64"].as_str().expect("image_base64"))
            .expect("valid base64");
        assert_eq!(payload["bytes_len"], json!(jpeg_bytes.len()));
        assert_eq!(&jpeg_bytes[..2], &[0xFF, 0xD8], "JPEG SOI marker");
        assert_eq!(
            &jpeg_bytes[jpeg_bytes.len() - 2..],
            &[0xFF, 0xD9],
            "JPEG EOI marker"
        );
        assert!(
            estimated_jpeg_json_len(jpeg_bytes.len())
                <= PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES
        );
        let decoded = image::load_from_memory_with_format(&jpeg_bytes, image::ImageFormat::Jpeg)
            .expect("independent JPEG decode");
        assert_eq!((decoded.width(), decoded.height()), (exp_w, exp_h));

        // Same-fixture isolated timing A/B: FIR vs Triangle, SIMD jpeg-encoder vs image JpegEncoder.
        let rgba = decoded_reference_rgba(&shot);
        for _ in 0..2 {
            std::hint::black_box(resize_rgba_bilinear(&rgba, exp_w, exp_h));
        }
        let mut fir_t = Vec::new();
        let mut tri_t = Vec::new();
        let mut simd_jpeg_t = Vec::new();
        let mut img_jpeg_t = Vec::new();
        for _ in 0..8 {
            let t0 = std::time::Instant::now();
            std::hint::black_box(resize_rgba_bilinear(&rgba, exp_w, exp_h));
            fir_t.push(t0.elapsed());

            let t1 = std::time::Instant::now();
            std::hint::black_box(image::imageops::resize(
                &rgba,
                exp_w,
                exp_h,
                image::imageops::FilterType::Triangle,
            ));
            tri_t.push(t1.elapsed());

            let resized = resize_rgba_bilinear(&rgba, exp_w, exp_h);
            let t2 = std::time::Instant::now();
            std::hint::black_box(encode_jpeg_with_budget(&resized, 82).expect("simd jpeg"));
            simd_jpeg_t.push(t2.elapsed());

            let rgb = image::DynamicImage::ImageRgba8(resized.clone()).to_rgb8();
            let t3 = std::time::Instant::now();
            let mut legacy = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut legacy, 82)
                .encode_image(&rgb)
                .expect("legacy jpeg");
            std::hint::black_box(legacy);
            img_jpeg_t.push(t3.elapsed());
        }
        fir_t.sort();
        tri_t.sort();
        simd_jpeg_t.sort();
        img_jpeg_t.sort();
        eprintln!(
            "P1-5b phone 1440x3200->{exp_w}x{exp_h} p50: FIR={:.3} ms vs Triangle={:.3} ms; JPEG q82 SIMD={:.3} ms vs image JpegEncoder={:.3} ms",
            fir_t[4].as_secs_f64() * 1000.0,
            tri_t[4].as_secs_f64() * 1000.0,
            simd_jpeg_t[4].as_secs_f64() * 1000.0,
            img_jpeg_t[4].as_secs_f64() * 1000.0
        );

        // First-rung quality is used unchanged when under budget (byte-identical to direct q82).
        let small = RgbaImage::from_pixel(64, 64, image::Rgba([40, 120, 200, 255]));
        assert_eq!(
            encode_jpeg_with_budget(&small, 82).expect("small jpeg"),
            encode_direct_jpeg_444(&small, 82),
            "under-budget payload must keep requested first-rung quality"
        );

        // Budget ladder steps down on an over-budget high-entropy frame until under soft limit.
        let mut noise = RgbaImage::new(1280, 960);
        let mut state: u64 = 0x243F_6A88_85A3_08D3;
        for px in noise.pixels_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            px.0 = [state as u8, (state >> 16) as u8, (state >> 32) as u8, 255];
        }
        let q100_only = encode_direct_jpeg_444(&noise, 100);
        assert!(
            estimated_jpeg_json_len(q100_only.len()) > PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES,
            "fixture q100 must exceed soft limit so ladder is genuinely exercised"
        );
        let budgeted = encode_jpeg_with_budget(&noise, 100).expect("budgeted noise jpeg");
        assert_eq!(&budgeted[..2], &[0xFF, 0xD8]);
        assert_eq!(&budgeted[budgeted.len() - 2..], &[0xFF, 0xD9]);
        assert!(
            estimated_jpeg_json_len(budgeted.len()) <= PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES,
            "ladder must reach a quality within PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES (got {} jpeg bytes)",
            budgeted.len()
        );
        assert_ne!(
            budgeted, q100_only,
            "over-budget frame must step down from q100"
        );
        let decoded_budgeted =
            image::load_from_memory_with_format(&budgeted, image::ImageFormat::Jpeg)
                .expect("budgeted jpeg decodes independently");
        assert_eq!((decoded_budgeted.width(), decoded_budgeted.height()), (1280, 960));
    }

    fn decoded_reference_rgba(shot: &PhoneScreenshot) -> RgbaImage {
        image::load_from_memory_with_format(&shot.png_bytes, image::ImageFormat::Png)
            .expect("decode source png")
            .into_rgba8()
    }

    #[test]
    fn p1_5b_phone_screenshot_png_fast_sub_lossless_and_alias_fields() {
        let (src_w, src_h) = (900u32, 1600u32);
        let src_rgba = RgbaImage::from_fn(src_w, src_h, |x, y| {
            image::Rgba([
                (x * 255 / src_w) as u8,
                (y * 255 / src_h) as u8,
                ((x ^ y) & 0xff) as u8,
                ((x + y) % 256) as u8,
            ])
        });
        let mut png_cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(src_rgba.clone())
            .write_to(&mut png_cursor, image::ImageFormat::Png)
            .expect("encode RGBA fixture png");
        let src_png = png_cursor.into_inner();
        let shot = validate_png_screenshot("phone-png-01", src_png).expect("valid RGBA png");

        let max_edge = 720u32;
        let payload =
            encode_phone_screenshot_payload("phone-png-01", &shot, max_edge, 82, "png")
                .expect("png payload");
        let (exp_w, exp_h) = scaled_screenshot_dims(src_w, src_h, max_edge);
        assert_eq!((exp_w, exp_h), (405, 720));

        assert_eq!(payload["serial"], json!("phone-png-01"));
        assert_eq!(payload["width"], json!(src_w));
        assert_eq!(payload["height"], json!(src_h));
        assert_eq!(payload["image_width"], json!(exp_w));
        assert_eq!(payload["image_height"], json!(exp_h));
        assert_eq!(payload["mime_type"], json!("image/png"));
        assert_eq!(payload["original_png_bytes_len"], json!(shot.png_bytes.len()));
        assert_eq!(payload["image_base64"], payload["png_base64"]);

        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(payload["png_base64"].as_str().expect("png_base64"))
            .expect("valid base64");
        assert_eq!(payload["bytes_len"], json!(png_bytes.len()));
        assert!(png_bytes.starts_with(&PNG_MAGIC));
        let decoded_png = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
            .expect("independent PNG decode");
        assert_eq!((decoded_png.width(), decoded_png.height()), (exp_w, exp_h));
        let expected_resized = resize_rgba_bilinear(&src_rgba, exp_w, exp_h);
        assert_eq!(
            decoded_png.to_rgba8().as_raw(),
            expected_resized.as_raw(),
            "Fast+Sub PNG must be lossless for exact resized RGBA pixels (including alpha)"
        );

        // Unscaled PNG returns original bytes untouched and preserves all fields.
        let full = encode_phone_screenshot_payload("phone-png-01", &shot, 0, 82, "png")
            .expect("unscaled png");
        assert_eq!(full["image_width"], json!(src_w));
        assert_eq!(full["image_height"], json!(src_h));
        assert_eq!(full["image_base64"], full["png_base64"]);
        let full_bytes = base64::engine::general_purpose::STANDARD
            .decode(full["png_base64"].as_str().expect("png_base64"))
            .expect("valid base64");
        assert_eq!(full_bytes, shot.png_bytes);
    }

    #[tokio::test]
    async fn phone_runtime_bridge_routes_all_tools_including_unicode_and_power_state() {
        struct MockBridge {
            calls: Mutex<Vec<String>>,
            png: Vec<u8>,
            wireless_online: Mutex<Vec<String>>,
            unacked_text: bool,
        }

        impl PhoneRuntimeBridge for MockBridge {
            fn discover_devices<'a>(
                &'a self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
                Box::pin(async move {
                    self.calls.lock().unwrap().push("discover".to_owned());
                    let mut out = vec![AndroidDeviceRecord {
                        serial: "BRIDGE_01".to_owned(),
                        raw_state: "device".to_owned(),
                        state: TargetDeviceState::OnlineObserved,
                        product: None,
                        model: Some("Mi14".to_owned()),
                        device: None,
                        transport_id: None,
                        screen_on: Some(false),
                        awake: Some(false),
                    }];
                    for addr in self.wireless_online.lock().unwrap().iter() {
                        out.push(AndroidDeviceRecord {
                            serial: addr.clone(),
                            raw_state: "device".to_owned(),
                            state: TargetDeviceState::OnlineObserved,
                            product: None,
                            model: Some("WirelessMi".to_owned()),
                            device: None,
                            transport_id: None,
                            screen_on: Some(true),
                            awake: Some(true),
                        });
                    }
                    Ok(out)
                })
            }

            fn connect_wireless<'a>(
                &'a self,
                address: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<AndroidDeviceRecord, TargetError>> {
                let addr = address.to_owned();
                Box::pin(async move {
                    self.calls
                        .lock()
                        .unwrap()
                        .push(format!("connect_wireless:{addr}"));
                    self.wireless_online.lock().unwrap().push(addr.clone());
                    Ok(AndroidDeviceRecord {
                        serial: addr,
                        raw_state: "device".to_owned(),
                        state: TargetDeviceState::OnlineObserved,
                        product: None,
                        model: Some("WirelessMi".to_owned()),
                        device: None,
                        transport_id: None,
                        screen_on: Some(true),
                        awake: Some(true),
                    })
                })
            }

            fn screenshot_png<'a>(
                &'a self,
                serial: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
                let s = serial.to_owned();
                let png = self.png.clone();
                Box::pin(async move {
                    self.calls.lock().unwrap().push(format!("screenshot:{s}"));
                    Ok(PhoneScreenshot {
                        serial: s,
                        width: 64,
                        height: 64,
                        png_bytes: png,
                    })
                })
            }

            fn tap<'a>(
                &'a self,
                serial: &'a str,
                x: u32,
                y: u32,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                let s = serial.to_owned();
                Box::pin(async move {
                    self.calls.lock().unwrap().push(format!("tap:{s}:{x}:{y}"));
                    Ok(PhoneActionReceipt::confirmed())
                })
            }

            fn swipe<'a>(
                &'a self,
                serial: &'a str,
                x1: u32,
                y1: u32,
                x2: u32,
                y2: u32,
                duration_ms: u32,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                let s = serial.to_owned();
                Box::pin(async move {
                    self.calls
                        .lock()
                        .unwrap()
                        .push(format!("swipe:{s}:{x1}:{y1}:{x2}:{y2}:{duration_ms}"));
                    Ok(PhoneActionReceipt::confirmed())
                })
            }

            fn text<'a>(
                &'a self,
                serial: &'a str,
                text: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                let s = serial.to_owned();
                let t = text.to_owned();
                let unacked = self.unacked_text;
                Box::pin(async move {
                    self.calls.lock().unwrap().push(format!("text:{s}:{t}"));
                    if unacked {
                        Ok(PhoneActionReceipt::uncertain(
                            "clipboard_paste_unacked",
                            "clipboard ACK timed out",
                        ))
                    } else {
                        Ok(PhoneActionReceipt::confirmed())
                    }
                })
            }

            fn keyevent<'a>(
                &'a self,
                serial: &'a str,
                keycode: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                let s = serial.to_owned();
                let k = keycode.to_owned();
                Box::pin(async move {
                    self.calls.lock().unwrap().push(format!("key:{s}:{k}"));
                    Ok(PhoneActionReceipt::confirmed())
                })
            }
        }

        let png = make_phone_screenshot_png(64, 64);
        let bridge = Arc::new(MockBridge {
            calls: Mutex::new(Vec::new()),
            png: png.clone(),
            wireless_online: Mutex::new(Vec::new()),
            unacked_text: false,
        });
        let adapter = AndroidPhoneAdapter::from_runtime_bridge(
            Arc::clone(&bridge) as Arc<dyn PhoneRuntimeBridge>,
        )
        .with_wireless_addresses(vec!["192.168.1.99:5555".to_owned()]);

        let devs = adapter
            .invoke(PHONE_DEVICES_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("phone_devices");
        let dev_arr = devs["devices"].as_array().expect("devices array");
        assert_eq!(
            dev_arr.len(),
            2,
            "bridge must still connect saved wireless endpoints during phone_devices: {devs}"
        );
        let dev0 = &dev_arr[0];
        assert_eq!(dev0["resource_id"], json!("BRIDGE_01"));
        assert_eq!(dev0["screen_on"], json!(false));
        assert_eq!(dev0["awake"], json!(false));
        assert!(
            dev0["detail"]
                .as_str()
                .is_some_and(|d| d.contains("screen_off")),
            "asleep device must carry screen_off detail, got {dev0}"
        );

        let shot = adapter
            .invoke(
                PHONE_SCREENSHOT_TOOL,
                json!({"serial": "BRIDGE_01", "format": "png"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_screenshot");
        assert_eq!(shot["width"], json!(64));
        assert_eq!(shot["height"], json!(64));

        adapter
            .invoke(
                PHONE_TAP_TOOL,
                json!({"serial": "BRIDGE_01", "x": 120, "y": 340}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_tap");
        adapter
            .invoke(
                PHONE_SWIPE_TOOL,
                json!({"serial": "BRIDGE_01", "x1": 10, "y1": 20, "x2": 30, "y2": 40, "duration_ms": 200}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_swipe");
        // Unicode CJK flows cleanly through the runtime bridge instead of failing ASCII-only check.
        let text_ok = adapter
            .invoke(
                PHONE_TEXT_TOOL,
                json!({"serial": "BRIDGE_01", "text": "你好世界"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_text unicode");
        assert_eq!(text_ok["ok"], json!(true));
        assert_eq!(text_ok["acked"], json!(true));
        adapter
            .invoke(
                PHONE_KEYEVENT_TOOL,
                json!({"serial": "BRIDGE_01", "keycode": "KEYCODE_FORWARD_DEL"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_keyevent");

        let recorded = bridge.calls.lock().unwrap().clone();
        assert!(recorded.iter().any(|c| c == "connect_wireless:192.168.1.99:5555"));
        assert!(recorded.iter().any(|c| c == "screenshot:BRIDGE_01"));
        assert!(recorded.iter().any(|c| c == "tap:BRIDGE_01:120:340"));
        assert!(recorded.iter().any(|c| c == "swipe:BRIDGE_01:10:20:30:40:200"));
        assert!(recorded.iter().any(|c| c == "text:BRIDGE_01:你好世界"));
        assert!(recorded.iter().any(|c| c == "key:BRIDGE_01:KEYCODE_FORWARD_DEL"));

        // A04 falsifiable check: unacked clipboard paste MUST NOT return ok:true!
        let unacked_bridge = Arc::new(MockBridge {
            calls: Mutex::new(Vec::new()),
            png,
            wireless_online: Mutex::new(Vec::new()),
            unacked_text: true,
        });
        let unacked_adapter = AndroidPhoneAdapter::from_runtime_bridge(
            unacked_bridge as Arc<dyn PhoneRuntimeBridge>,
        );
        let unacked_resp = unacked_adapter
            .invoke(
                PHONE_TEXT_TOOL,
                json!({"serial": "BRIDGE_01", "text": "未确认文本"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_text returns structured receipt");
        assert_eq!(unacked_resp["ok"], json!(false));
        assert_eq!(unacked_resp["acked"], json!(false));
        assert_eq!(unacked_resp["error_code"], json!("clipboard_paste_unacked"));

        // Gate-purge regressions: unknown extra fields ignored, swipe duration > 10_000 ms allowed,
        // and text > 1_024 bytes allowed up to MAX_PHONE_TEXT_BYTES (262_144).
        assert_eq!(MAX_PHONE_TEXT_BYTES, 262_144);
        adapter
            .invoke(
                PHONE_DEVICES_TOOL,
                json!({"future_flag": true}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_devices must ignore unknown extra fields");
        adapter
            .invoke(
                PHONE_TAP_TOOL,
                json!({"serial": "BRIDGE_01", "x": 10, "y": 20, "extra_meta": "ignored"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_tap must ignore unknown extra fields");
        adapter
            .invoke(
                PHONE_SWIPE_TOOL,
                json!({"serial": "BRIDGE_01", "x1": 1, "y1": 2, "x2": 3, "y2": 4, "duration_ms": 25_000, "extra": 1}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_swipe must allow duration_ms > 10_000 and ignore unknown fields");
        let err_zero_swipe = adapter
            .invoke(
                PHONE_SWIPE_TOOL,
                json!({"serial": "BRIDGE_01", "x1": 1, "y1": 2, "x2": 3, "y2": 4, "duration_ms": 0}),
                CancellationToken::new(),
            )
            .await
            .expect_err("phone_swipe must still reject duration_ms == 0");
        assert!(matches!(err_zero_swipe, TargetError::InvalidArguments(_)));
        let long_text = "a".repeat(4_096);
        adapter
            .invoke(
                PHONE_TEXT_TOOL,
                json!({"serial": "BRIDGE_01", "text": long_text, "extra_hint": "ok"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_text must allow > 1024 bytes and ignore unknown fields");
        adapter
            .invoke(
                PHONE_KEYEVENT_TOOL,
                json!({"serial": "BRIDGE_01", "keycode": "KEYCODE_BACK", "extra": 42}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_keyevent must ignore unknown extra fields");
    }
}
