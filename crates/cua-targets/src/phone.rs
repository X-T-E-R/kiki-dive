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
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
use divekit_contract::{JpegSubsampling, PngCompression, PngFilter, ResizeFilter};
use divekit_devices_android::AndroidError;
use divekit_devices_android::adb::{AdbDeviceState, AdbDiscoveryOptions, AndroidAdbClient};
use divekit_frame::{encode_jpeg_rgba, encode_png_rgba, fit_rgba_inside};
use futures::future::BoxFuture;
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
/// Maximum allowed swipe duration in milliseconds.
pub const MAX_SWIPE_DURATION_MS: u32 = 10_000;
/// Maximum text length accepted by `phone_text` (256 KiB).
pub const MAX_PHONE_TEXT_BYTES: usize = 262_144;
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

/// Unified runtime bridge allowing hosts (such as `apps/kiki-dive-cli`) to back
/// [`AndroidPhoneAdapter`] directly with the single shared `divekit-devices`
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

/// Discovers the local `adb` binary by delegating to `divekit_devices_android::adb::discover_adb_path`.
pub fn discover_adb_path() -> Option<PathBuf> {
    divekit_devices_android::adb::discover_adb_path(&AdbDiscoveryOptions::default())
        .map(|found| found.path)
}

/// Projects a [`divekit_devices_android::AndroidError`] into the product [`TargetError`] boundary.
#[must_use]
pub fn map_android_error(err: AndroidError) -> TargetError {
    match err {
        AndroidError::NotStarted { binary, reason } => {
            let lower = reason.to_ascii_lowercase();
            let missing = lower.contains("not found")
                || lower.contains("no such file")
                || lower.contains("cannot find the file")
                || lower.contains("os error 2");
            TargetError::NotStarted {
                program: binary,
                missing,
                reason,
            }
        }
        AndroidError::Cancelled { operation } => TargetError::Cancelled { operation },
        AndroidError::Timeout {
            operation,
            timeout_ms,
        } => TargetError::Timeout {
            operation,
            timeout_ms,
        },
        AndroidError::InvalidArguments(msg) => TargetError::InvalidArguments(msg),
        AndroidError::UnsupportedUnicodeText(msg) => TargetError::UnsupportedUnicodeText(msg),
        AndroidError::Unauthorized { target_id, reason } => {
            TargetError::Unauthorized { target_id, reason }
        }
        AndroidError::Offline { target_id, reason } => TargetError::Offline { target_id, reason },
        AndroidError::Protocol(msg) => TargetError::Protocol(msg),
        AndroidError::ExecutionFailed(msg) => TargetError::ExecutionFailed(msg),
        AndroidError::Transport(msg) => TargetError::Transport(msg),
        other => TargetError::ExecutionFailed(other.to_string()),
    }
}

fn raw_adb_record_to_device_record(
    raw: divekit_devices_android::adb::RawAdbDeviceRecord,
) -> AndroidDeviceRecord {
    let state = match raw.state {
        AdbDeviceState::Device => TargetDeviceState::OnlineObserved,
        AdbDeviceState::Unauthorized => TargetDeviceState::Unauthorized,
        AdbDeviceState::Offline | AdbDeviceState::Other => TargetDeviceState::Offline,
    };
    AndroidDeviceRecord {
        serial: raw.serial,
        raw_state: raw.raw_state,
        state,
        product: raw.product,
        model: raw.model,
        device: raw.device,
        transport_id: raw.transport_id,
        screen_on: None,
        awake: None,
    }
}

/// Read-only ADB device discovery directly via `divekit_devices_android::adb::AndroidAdbClient`
/// (used only when no `DeviceRuntime` is mounted). Returns `None` when `adb` is not installed.
pub async fn probe_adb_devices_via_sdk(
    timeout: Duration,
    cancel: CancellationToken,
) -> Option<Result<Vec<AndroidDeviceRecord>, TargetError>> {
    let (client, _) = AndroidAdbClient::discover(&AdbDiscoveryOptions::default())?;
    let res = client
        .with_timeout(timeout)
        .list_raw_devices(cancel)
        .await
        .map(|records| {
            records
                .into_iter()
                .filter(|raw| validate_android_serial(&raw.serial).is_ok())
                .map(raw_adb_record_to_device_record)
                .collect()
        })
        .map_err(map_android_error);
    Some(res)
}

/// Connects a wireless Android phone (`host:port`) via `divekit_devices_android::adb::AndroidAdbClient`
/// and confirms it appears in `adb devices -l`.
pub async fn connect_wireless_phone_with_client(
    client: &AndroidAdbClient,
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
    let receipt = client
        .connect_wireless(address, cancel)
        .await
        .map_err(map_android_error)?;
    let state = match receipt.adb_state {
        AdbDeviceState::Device => TargetDeviceState::OnlineObserved,
        AdbDeviceState::Unauthorized => TargetDeviceState::Unauthorized,
        AdbDeviceState::Offline | AdbDeviceState::Other => TargetDeviceState::Offline,
    };
    Ok(AndroidDeviceRecord {
        serial: receipt.address,
        raw_state: receipt.raw_state,
        state,
        product: None,
        model: None,
        device: None,
        transport_id: None,
        screen_on: None,
        awake: None,
    })
}

/// Discovers `adb` via `divekit-devices-android` and connects one wireless endpoint (`host:port`).
/// Returns `None` when `adb` is not installed.
pub async fn connect_wireless_phone_via_sdk(
    address: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Option<Result<AndroidDeviceRecord, TargetError>> {
    let (client, _) = AndroidAdbClient::discover(&AdbDiscoveryOptions::default())?;
    let client = client.with_timeout(timeout);
    Some(connect_wireless_phone_with_client(&client, address, cancel).await)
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

/// Parses `adb devices -l` stdout into structured [`AndroidDeviceRecord`]s by
/// delegating line parsing to `divekit_devices_android::adb::parse_adb_devices_l`.
///
/// Maps ADB `device` -> [`TargetDeviceState::OnlineObserved`] (never claiming
/// verified input controllability from enumeration alone), `unauthorized` /
/// `no permissions` -> `Unauthorized`, and `offline` -> `Offline`.
pub fn parse_adb_devices_l(stdout: &str) -> Vec<AndroidDeviceRecord> {
    divekit_devices_android::adb::parse_adb_devices_l(stdout)
        .into_iter()
        .filter(|raw| validate_android_serial(&raw.serial).is_ok())
        .map(raw_adb_record_to_device_record)
        .collect()
}

/// Parses `adb shell wm size` output into `(width, height)` via
/// `divekit_devices_android::adb::parse_wm_size`.
pub fn parse_wm_size(stdout: &str) -> Option<(u32, u32)> {
    divekit_devices_android::adb::parse_wm_size(stdout)
}

/// Validates an Android ADB serial by delegating directly to `divekit_devices_android::adb::validate_android_serial`.
pub fn validate_android_serial(serial: &str) -> Result<(), TargetError> {
    divekit_devices_android::adb::validate_android_serial(serial)
        .map_err(|err| TargetError::InvalidArguments(err.to_string()))
}

/// Validates an Android keyevent argument via `divekit_devices_android::adb::validate_android_keyevent`,
/// preserving the `0..=999` numeric bound and `<= 64`-byte `KEYCODE_*` product contract.
pub fn validate_android_keyevent(keycode: &str) -> Result<String, TargetError> {
    let trimmed = keycode.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(TargetError::InvalidArguments(
            "keyevent must be a non-empty keycode integer (0..=999) or KEYCODE_* constant"
                .to_owned(),
        ));
    }
    let validated = divekit_devices_android::adb::validate_android_keyevent(trimmed)
        .map_err(|err| TargetError::InvalidArguments(err.to_string()))?;
    if let Ok(num) = validated.parse::<u32>()
        && num > 999
    {
        return Err(TargetError::InvalidArguments(format!(
            "numeric keyevent {num} exceeds maximum 999"
        )));
    }
    Ok(validated)
}

/// Encodes plain printable ASCII text safely for `adb shell input text` via
/// `divekit_devices_android::adb::encode_android_input_text`.
pub fn encode_android_input_text(text: &str) -> Result<String, TargetError> {
    if text.is_empty() || text.len() > MAX_PHONE_TEXT_BYTES {
        return Err(TargetError::InvalidArguments(format!(
            "text must be 1..={MAX_PHONE_TEXT_BYTES} UTF-8 bytes"
        )));
    }
    divekit_devices_android::adb::encode_android_input_text(text).map_err(|err| match err {
        AndroidError::UnsupportedUnicodeText(msg) => TargetError::UnsupportedUnicodeText(msg),
        other => TargetError::InvalidArguments(other.to_string()),
    })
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

/// Encodes an RGBA image as JPEG (4:4:4 chroma subsampling) via `divekit_frame::encode_jpeg_rgba`,
/// stepping down quality only when the complete JSON payload would exceed
/// [`PHONE_SCREENSHOT_JSON_SOFT_LIMIT_BYTES`].
fn encode_jpeg_with_budget(
    rgba: &RgbaImage,
    requested_quality: u8,
) -> Result<Vec<u8>, TargetError> {
    if rgba.width() == 0 || rgba.height() == 0 {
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
        let encoded = encode_jpeg_rgba(rgba, quality, JpegSubsampling::S444).map_err(|err| {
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
    let max_size = (max_edge > 0).then_some((max_edge, max_edge));

    if use_jpeg {
        let rgba = decoded.into_rgba8();
        let resized: Cow<'_, RgbaImage> = match fit_rgba_inside(
            &rgba,
            max_size,
            ResizeFilter::FastBilinear,
        )
        .map_err(|err| TargetError::Protocol(format!("phone screenshot resize failed: {err}")))?
        {
            Some(img) => Cow::Owned(img),
            None => Cow::Borrowed(&rgba),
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
        let rgba = decoded.into_rgba8();
        let maybe_resized = fit_rgba_inside(&rgba, max_size, ResizeFilter::FastBilinear)
            .map_err(|err| TargetError::Protocol(format!("phone screenshot resize failed: {err}")))?;
        let (png_bytes, image_width, image_height) = match maybe_resized {
            Some(resized) => {
                let (w, h) = resized.dimensions();
                let bytes = encode_png_rgba(&resized, PngCompression::Fast, PngFilter::Sub)
                    .map_err(|err| {
                        TargetError::Protocol(format!("phone screenshot PNG encode failed: {err}"))
                    })?;
                (bytes, w, h)
            }
            None => (shot.png_bytes.clone(), shot.width, shot.height),
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        Ok(json!({
            "serial": serial,
            "width": shot.width,
            "height": shot.height,
            "image_width": image_width,
            "image_height": image_height,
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

/// Android Phone Use adapter backed exclusively by a unified [`PhoneRuntimeBridge`]
/// (zero standalone ADB execution or direct-input bypass).
///
/// Online phones are controllable by default once connected (`device` state). Users may
/// optionally disable specific serials via [`Self::revoke_serial`] / [`Self::with_blocked_serials`]
/// or install an explicit allowlist via [`Self::with_allowed_serials`]. `unauthorized` and
/// `offline` devices always fail honestly.
#[derive(Clone)]
pub struct AndroidPhoneAdapter {
    runtime_bridge: Arc<dyn PhoneRuntimeBridge>,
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
    wireless_addresses: Vec<String>,
}

impl AndroidPhoneAdapter {
    /// Creates an adapter backed directly by a unified [`PhoneRuntimeBridge`]
    /// (sole production phone tool transport; zero standalone ADB stack).
    pub fn from_runtime_bridge(bridge: Arc<dyn PhoneRuntimeBridge>) -> Self {
        Self {
            runtime_bridge: bridge,
            authorized_serials: Arc::new(RwLock::new(BTreeSet::new())),
            blocked_serials: Arc::new(RwLock::new(BTreeSet::new())),
            pinned_serials: Arc::new(RwLock::new(None)),
            observe_only: false,
            verified: Arc::new(RwLock::new(VerificationState::default())),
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

    /// Lists discovered Android devices via the mounted [`PhoneRuntimeBridge`].
    pub async fn discover_devices(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<AndroidDeviceRecord>, TargetError> {
        self.runtime_bridge.discover_devices(cancel).await
    }

    /// Connects a phone over the network (`host:port`) via the mounted [`PhoneRuntimeBridge`].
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
        self.runtime_bridge.connect_wireless(address, cancel).await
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

    /// Captures a raw PNG screenshot via [`PhoneRuntimeBridge`] and verifies size cap,
    /// PNG magic bytes, and full decoded dimensions.
    pub async fn screenshot_png(
        &self,
        serial: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneScreenshot, TargetError> {
        self.require_online_observable_device(serial, cancel.clone())
            .await?;
        let shot = self.runtime_bridge.screenshot_png(serial, cancel).await?;
        let verified_shot = validate_png_screenshot(&shot.serial, shot.png_bytes)?;
        self.verified
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .screenshot_verified
            .insert(serial.to_owned());
        Ok(verified_shot)
    }

    /// Dispatches one tap at `(x, y)` exclusively via [`PhoneRuntimeBridge`].
    pub async fn tap_with_receipt(
        &self,
        serial: &str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let receipt = self.runtime_bridge.tap(serial, x, y, cancel).await?;
        if receipt.ok && receipt.acked {
            self.record_input_verified_if_still_authorized(serial);
        }
        Ok(receipt)
    }

    /// Dispatches one tap at `(x, y)` via [`PhoneRuntimeBridge`].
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

    /// Dispatches one swipe gesture exclusively via [`PhoneRuntimeBridge`] and returns its
    /// structured [`PhoneActionReceipt`].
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
        let receipt = self
            .runtime_bridge
            .swipe(serial, x1, y1, x2, y2, duration_ms, cancel)
            .await?;
        if receipt.ok && receipt.acked {
            self.record_input_verified_if_still_authorized(serial);
        }
        Ok(receipt)
    }

    /// Dispatches one swipe gesture via [`PhoneRuntimeBridge`].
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

    /// Types text exclusively via [`PhoneRuntimeBridge`] and returns its structured
    /// [`PhoneActionReceipt`] so callers can inspect `acked` / `delivery_status` / `error_code`.
    pub async fn text_with_receipt(
        &self,
        serial: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        if text.is_empty() || text.len() > MAX_PHONE_TEXT_BYTES {
            return Err(TargetError::InvalidArguments(format!(
                "text length must be 1..={MAX_PHONE_TEXT_BYTES} bytes"
            )));
        }
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let receipt = self.runtime_bridge.text(serial, text, cancel).await?;
        if receipt.ok && receipt.acked {
            self.record_input_verified_if_still_authorized(serial);
        }
        Ok(receipt)
    }

    /// Types text via [`PhoneRuntimeBridge`].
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

    /// Sends one Android keyevent exclusively via [`PhoneRuntimeBridge`] and returns its
    /// structured [`PhoneActionReceipt`].
    pub async fn keyevent_with_receipt(
        &self,
        serial: &str,
        keycode: &str,
        cancel: CancellationToken,
    ) -> Result<PhoneActionReceipt, TargetError> {
        let validated_key = validate_android_keyevent(keycode)?;
        self.require_authorized_input_device(serial, cancel.clone())
            .await?;
        let receipt = self
            .runtime_bridge
            .keyevent(serial, &validated_key, cancel)
            .await?;
        if receipt.ok && receipt.acked {
            self.record_input_verified_if_still_authorized(serial);
        }
        Ok(receipt)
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
                    self.require_online_observable_device(serial, cancel.clone())
                        .await?;
                    if let Some(payload) = self
                        .runtime_bridge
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

    struct MockPhoneBridge {
        devices: Vec<AndroidDeviceRecord>,
        screenshot_bytes: Vec<u8>,
        recorded_calls: Mutex<Vec<String>>,
    }

    impl MockPhoneBridge {
        fn new(devices_stdout: &str, screenshot_bytes: Vec<u8>) -> Self {
            Self {
                devices: parse_adb_devices_l(devices_stdout),
                screenshot_bytes,
                recorded_calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.recorded_calls.lock().expect("lock").clone()
        }
    }

    impl PhoneRuntimeBridge for MockPhoneBridge {
        fn discover_devices<'a>(
            &'a self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
            Box::pin(async move {
                self.recorded_calls.lock().expect("lock").push("discover".to_owned());
                Ok(self.devices.clone())
            })
        }

        fn connect_wireless<'a>(
            &'a self,
            address: &'a str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AndroidDeviceRecord, TargetError>> {
            let addr = address.to_owned();
            Box::pin(async move {
                self.recorded_calls
                    .lock()
                    .expect("lock")
                    .push(format!("connect:{addr}"));
                if let Some(rec) = self.devices.iter().find(|d| d.serial == addr).cloned() {
                    Ok(rec)
                } else {
                    Err(TargetError::Offline {
                        target_id: format!("android:{addr}"),
                        reason: "device not listed".to_owned(),
                    })
                }
            })
        }

        fn screenshot_png<'a>(
            &'a self,
            serial: &'a str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
            let s = serial.to_owned();
            Box::pin(async move {
                self.recorded_calls
                    .lock()
                    .expect("lock")
                    .push(format!("screenshot:{s}"));
                Ok(PhoneScreenshot {
                    serial: s,
                    width: 0,
                    height: 0,
                    png_bytes: self.screenshot_bytes.clone(),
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
                self.recorded_calls
                    .lock()
                    .expect("lock")
                    .push(format!("tap:{s}:{x}:{y}"));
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
                self.recorded_calls
                    .lock()
                    .expect("lock")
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
            Box::pin(async move {
                self.recorded_calls
                    .lock()
                    .expect("lock")
                    .push(format!("text:{s}:{t}"));
                Ok(PhoneActionReceipt::confirmed())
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
                self.recorded_calls
                    .lock()
                    .expect("lock")
                    .push(format!("keyevent:{s}:{k}"));
                Ok(PhoneActionReceipt::confirmed())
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
    async fn an_online_phone_takes_input_by_default_until_its_serial_is_revoked() {
        let mock = Arc::new(MockPhoneBridge::new(
            "List of devices attached\nonline1 device model:TestPhone\n",
            make_valid_png(16, 32),
        ));
        let adapter =
            AndroidPhoneAdapter::from_runtime_bridge(Arc::clone(&mock) as Arc<dyn PhoneRuntimeBridge>);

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
        let mock = Arc::new(MockPhoneBridge::new(
            "\
List of devices attached
online1 device model:Pixel
unauth1 unauthorized
offline1 offline
",
            make_valid_png(16, 32),
        ));
        let adapter =
            AndroidPhoneAdapter::from_runtime_bridge(Arc::clone(&mock) as Arc<dyn PhoneRuntimeBridge>)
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
            mock.calls().iter().all(|c| !c.starts_with("tap:")),
            "refused actions must never invoke bridge input: {:?}",
            mock.calls()
        );
    }

    #[tokio::test]
    async fn authorized_device_dispatches_safe_args_and_upgrades_to_controllable_after_verification()
    {
        let mock = Arc::new(MockPhoneBridge::new(
            "List of devices attached\nonline1 device model:TestPhone\n",
            make_valid_png(64, 128),
        ));
        let adapter =
            AndroidPhoneAdapter::from_runtime_bridge(Arc::clone(&mock) as Arc<dyn PhoneRuntimeBridge>)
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
        assert!(calls.contains(&"tap:online1:100:200".to_owned()));
        assert!(calls.contains(&"swipe:online1:10:20:300:400:250".to_owned()));
        assert!(calls.contains(&"text:online1:hello; world".to_owned()));
        assert!(calls.contains(&"keyevent:online1:KEYCODE_BACK".to_owned()));
    }

    #[tokio::test]
    async fn rejects_corrupt_or_oversized_png_payload() {
        let mock = Arc::new(MockPhoneBridge::new(
            "List of devices attached\nonline1 device\n",
            b"not a png at all".to_vec(),
        ));
        let adapter = AndroidPhoneAdapter::from_runtime_bridge(mock);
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
    async fn wireless_phone_counts_as_connected_only_when_sdk_adb_lists_it() {
        use divekit_devices_android::adb::{
            AdbCommandOutput as SdkAdbOutput, AdbExecutor as SdkAdbExecutor,
        };

        struct SdkMockAdb {
            devices_stdout: String,
            calls: Mutex<Vec<Vec<String>>>,
        }

        impl SdkAdbExecutor for SdkMockAdb {
            fn run_adb<'a>(
                &'a self,
                args: &'a [String],
                _stdin: Option<&'a [u8]>,
                _timeout: Duration,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<SdkAdbOutput, AndroidError>> {
                let owned = args.to_vec();
                Box::pin(async move {
                    self.calls.lock().unwrap().push(owned.clone());
                    let stdout = if owned.first().map(String::as_str) == Some("devices") {
                        self.devices_stdout.as_bytes().to_vec()
                    } else {
                        Vec::new()
                    };
                    Ok(SdkAdbOutput {
                        status_code: Some(0),
                        stdout,
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    })
                })
            }
        }

        let reachable_exec = Arc::new(SdkMockAdb {
            devices_stdout: "List of devices attached\n192.168.1.9:5555 device model:Pixel\n"
                .to_owned(),
            calls: Mutex::new(Vec::new()),
        });
        let reachable_client =
            AndroidAdbClient::with_executor(Arc::clone(&reachable_exec) as Arc<dyn SdkAdbExecutor>);
        let record = connect_wireless_phone_with_client(
            &reachable_client,
            " 192.168.1.9:5555 ",
            CancellationToken::new(),
        )
        .await
        .expect("listed phone");
        assert!(record.is_adb_online());
        assert_eq!(
            reachable_exec.calls.lock().unwrap()[0],
            ["connect", "192.168.1.9:5555"]
        );

        let unreachable_exec = Arc::new(SdkMockAdb {
            devices_stdout: "List of devices attached\n".to_owned(),
            calls: Mutex::new(Vec::new()),
        });
        let unreachable_client = AndroidAdbClient::with_executor(
            Arc::clone(&unreachable_exec) as Arc<dyn SdkAdbExecutor>,
        );
        let error = connect_wireless_phone_with_client(
            &unreachable_client,
            "192.168.1.9:5555",
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "target_offline");
        assert!(
            connect_wireless_phone_with_client(
                &unreachable_client,
                "192.168.1.9",
                CancellationToken::new(),
            )
            .await
            .is_err()
        );

        // And through AndroidPhoneAdapter::from_runtime_bridge, saved wireless addresses trigger
        // bridge.connect_wireless on demand during phone_devices.
        let bridge = Arc::new(MockPhoneBridge::new("List of devices attached\n", Vec::new()));
        let adapter = AndroidPhoneAdapter::from_runtime_bridge(
            Arc::clone(&bridge) as Arc<dyn PhoneRuntimeBridge>,
        )
        .with_wireless_addresses(vec!["192.168.1.9:5555".to_owned()]);
        let listed = adapter
            .invoke(PHONE_DEVICES_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("phone_devices");
        assert_eq!(listed["devices"], json!([]));
        assert!(
            bridge
                .calls()
                .iter()
                .any(|call| call == "connect:192.168.1.9:5555"),
            "a saved wireless phone is reconnected on demand via PhoneRuntimeBridge"
        );
    }

    #[tokio::test]
    async fn revocation_during_async_device_discovery_blocks_input_dispatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        struct PausingBridge {
            discovery_entered: Arc<Notify>,
            release_discovery: Arc<Notify>,
            input_dispatches: Arc<AtomicUsize>,
        }

        impl PhoneRuntimeBridge for PausingBridge {
            fn discover_devices<'a>(
                &'a self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
                Box::pin(async move {
                    self.discovery_entered.notify_one();
                    self.release_discovery.notified().await;
                    Ok(parse_adb_devices_l(
                        "List of devices attached\nonline1 device model:TestPhone\n",
                    ))
                })
            }

            fn screenshot_png<'a>(
                &'a self,
                _serial: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
                Box::pin(async { Err(TargetError::Protocol("unused".to_owned())) })
            }

            fn tap<'a>(
                &'a self,
                _serial: &'a str,
                _x: u32,
                _y: u32,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                self.input_dispatches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(PhoneActionReceipt::confirmed()) })
            }

            fn swipe<'a>(
                &'a self,
                _serial: &'a str,
                _x1: u32,
                _y1: u32,
                _x2: u32,
                _y2: u32,
                _duration_ms: u32,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                self.input_dispatches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(PhoneActionReceipt::confirmed()) })
            }

            fn text<'a>(
                &'a self,
                _serial: &'a str,
                _text: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                self.input_dispatches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(PhoneActionReceipt::confirmed()) })
            }

            fn keyevent<'a>(
                &'a self,
                _serial: &'a str,
                _keycode: &'a str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                self.input_dispatches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(PhoneActionReceipt::confirmed()) })
            }
        }

        let discovery_entered = Arc::new(Notify::new());
        let release_discovery = Arc::new(Notify::new());
        let input_dispatches = Arc::new(AtomicUsize::new(0));
        let bridge = Arc::new(PausingBridge {
            discovery_entered: Arc::clone(&discovery_entered),
            release_discovery: Arc::clone(&release_discovery),
            input_dispatches: Arc::clone(&input_dispatches),
        });
        let adapter = AndroidPhoneAdapter::from_runtime_bridge(bridge)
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

        // Wait until discovery is in-flight, then revoke authorization before it finishes.
        discovery_entered.notified().await;
        assert!(adapter.revoke_serial("online1"));
        assert!(adapter.authorized_serials().is_empty());
        assert_eq!(adapter.descriptors().len(), 6);

        // Release discovery and confirm NO input command is ever dispatched.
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
    async fn live_readonly_android_discovery_when_online() {
        let Some(res) = probe_adb_devices_via_sdk(
            Duration::from_millis(DEFAULT_ADB_TIMEOUT_MS),
            CancellationToken::new(),
        )
        .await
        else {
            eprintln!("skipping live Android read-only check: adb not found");
            return;
        };
        let devices = match res {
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
        assert_eq!(online.state, TargetDeviceState::OnlineObserved);
        let info = online.to_target_device_info(false);
        assert_eq!(info.state, TargetDeviceState::OnlineObserved);
        assert!(!info.capabilities.input);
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
        let mock = Arc::new(MockPhoneBridge::new(
            "List of devices attached\nphone-sim-01 device model:TestPhone\n",
            make_valid_png(64, 128),
        ));
        let adapter =
            AndroidPhoneAdapter::from_runtime_bridge(Arc::clone(&mock) as Arc<dyn PhoneRuntimeBridge>);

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
        encode_jpeg_rgba(rgba, quality, JpegSubsampling::S444).expect("direct jpeg encode")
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

        let (exp_w, exp_h) = (576u32, 1280u32);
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

        // Same-fixture isolated timing A/B: divekit-frame resize/encode vs image baseline.
        let rgba = decoded_reference_rgba(&shot);
        for _ in 0..2 {
            std::hint::black_box(
                divekit_frame::resize_rgba(&rgba, exp_w, exp_h, ResizeFilter::FastBilinear)
                    .expect("divekit-frame resize"),
            );
        }
        let mut fir_t = Vec::new();
        let mut tri_t = Vec::new();
        let mut simd_jpeg_t = Vec::new();
        let mut img_jpeg_t = Vec::new();
        for _ in 0..8 {
            let t0 = std::time::Instant::now();
            std::hint::black_box(
                divekit_frame::resize_rgba(&rgba, exp_w, exp_h, ResizeFilter::FastBilinear)
                    .expect("divekit-frame resize"),
            );
            fir_t.push(t0.elapsed());

            let t1 = std::time::Instant::now();
            std::hint::black_box(image::imageops::resize(
                &rgba,
                exp_w,
                exp_h,
                image::imageops::FilterType::Triangle,
            ));
            tri_t.push(t1.elapsed());

            let resized = divekit_frame::resize_rgba(&rgba, exp_w, exp_h, ResizeFilter::FastBilinear)
                .expect("divekit-frame resize");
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
        let (exp_w, exp_h) = (405u32, 720u32);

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
        let expected_resized =
            divekit_frame::resize_rgba(&src_rgba, exp_w, exp_h, ResizeFilter::FastBilinear)
                .expect("divekit-frame resize");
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
