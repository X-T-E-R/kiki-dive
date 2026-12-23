//! Entry protocols for the Form A bridge: the Kiki driver stdio JSON-RPC 2.0
//! protocol and the keyless stdio MCP mode, plus CLI parsing.
//!
//! Ported from integrations/kiki-cua/lib/win32-bridge.mjs:29-329 and
//! integrations/kiki-cua/lib/win32-native.cs:1891-2075 (ready line, method
//! names and response shapes), and src/mcp.rs:79-129 (out-of-band stop lane,
//! now with a bounded ordinary queue that never stops reading stdin).

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cua_contract::{
    A11yPatch, BatchReceipt, CaptureRequest, ChannelOverride, ClientIdentity, CoexistencePolicy, ConfigLayer,
    ConfigResolver, ControlStatus, CoordMapper, CoreAction, EffectiveA11yConfig, EffectiveMediaConfig, Envelope,
    GrantOwner, ImageFormat, InputDomain, JPEG_QUALITY_MAX, JPEG_QUALITY_MIN, JpegSubsampling, LeaseToken,
    MAX_BATCH_STEPS, MediaPatch, MergePatch, MonitorInfo, MouseButton, NormPoint, ObservationMeta,
    ObserveViewRequest, OperationMode, PngCompression, PngFilter, PointerState, Rect, ResizeFilter,
    ServiceCapabilities, SessionState, StepOutcome, Target, ViewGeometry, WindowInfo,
};
use deskdive::ui_copy::ERR_MCP_BLOCKED;
use image::RgbaImage;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::backend::{
    BackendMode, BridgeBackend, BridgeError, EmbeddedBackend, EmbeddedOptions, IpcBackend, ObservationFrame,
    SubmitOutcome, blocked, default_holder, state_wire_name,
};
use deskdive::daemon::CoreLocalIpcClient;

pub const BRIDGE_NAME: &str = "cua-kiki-bridge";
pub const BRIDGE_PROTOCOL: &str = "rust-cua-bridge-v1";
pub const BRIDGE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const IPC_ENDPOINT_ENV: &str = "RUSTCUA_IPC_ENDPOINT";

/// Ordinary requests allowed to wait behind the active request. The reader
/// never stops draining stdin once this is full: overflow is rejected at once
/// so a later `session_stop` (or Kiki `stop`) is always read immediately.
pub const MAX_ORDINARY_QUEUE: usize = 32;
pub const OVERLOAD_CODE: i32 = -32003;
pub const OVERLOAD_MESSAGE: &str = "Request queue full (32 pending); wait for in-flight work or send session_stop";

// ---------------------------------------------------------------------------
// CLI (manual parser: clap is a forbidden Form A dependency per A2)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryMode {
    Kiki,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    Embedded,
    Ipc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliOptions {
    pub mode: EntryMode,
    pub backend: BackendChoice,
    pub ipc_endpoint: Option<PathBuf>,
    pub version: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            mode: EntryMode::Kiki,
            backend: BackendChoice::Auto,
            ipc_endpoint: None,
            version: false,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    #[error("unknown argument: {0}")]
    UnknownArgument(String),
    #[error("missing value for {0}")]
    MissingValue(&'static str),
    #[error("invalid value for {flag}: {value}")]
    InvalidValue { flag: &'static str, value: String },
}

impl CliOptions {
    /// The `--ipc-endpoint` flag, `RUSTCUA_IPC_ENDPOINT`, else the default.
    pub fn endpoint(&self) -> PathBuf {
        if let Some(path) = &self.ipc_endpoint {
            return path.clone();
        }
        self.explicit_env_endpoint()
            .unwrap_or_else(deskdive::daemon::default_ipc_endpoint)
    }

    fn explicit_env_endpoint(&self) -> Option<PathBuf> {
        std::env::var_os(IPC_ENDPOINT_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    /// Whether the caller explicitly pinned an endpoint (no auto fallback).
    pub fn has_explicit_endpoint(&self) -> bool {
        self.ipc_endpoint.is_some() || self.explicit_env_endpoint().is_some()
    }
}

/// Parse the four fixed Form A flags. `clap` is listed in
/// `FORM_A_FORBIDDEN_CRATES` (check_architecture.py:69 / CODING_STANDARDS §3),
/// so the argument surface stays a small hand-written loop.
pub fn parse_cli<I>(args: I) -> Result<CliOptions, CliError>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut options = CliOptions::default();
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let text = raw.to_string_lossy().into_owned();
        match text.as_str() {
            "--mode" => {
                let value = iter
                    .next()
                    .ok_or(CliError::MissingValue("--mode"))?
                    .to_string_lossy()
                    .into_owned();
                options.mode = parse_mode(&value)?;
            }
            "--ipc-endpoint" => {
                let value = iter.next().ok_or(CliError::MissingValue("--ipc-endpoint"))?;
                if value.is_empty() {
                    return Err(CliError::InvalidValue {
                        flag: "--ipc-endpoint",
                        value: String::new(),
                    });
                }
                options.ipc_endpoint = Some(PathBuf::from(value));
                if options.backend == BackendChoice::Auto {
                    options.backend = BackendChoice::Ipc;
                }
            }
            "--embedded" => options.backend = BackendChoice::Embedded,
            "--version" | "-V" => options.version = true,
            other => {
                if let Some(value) = other.strip_prefix("--mode=") {
                    options.mode = parse_mode(value)?;
                } else if let Some(value) = other.strip_prefix("--ipc-endpoint=") {
                    if value.is_empty() {
                        return Err(CliError::InvalidValue {
                            flag: "--ipc-endpoint",
                            value: String::new(),
                        });
                    }
                    options.ipc_endpoint = Some(PathBuf::from(value));
                    if options.backend == BackendChoice::Auto {
                        options.backend = BackendChoice::Ipc;
                    }
                } else {
                    return Err(CliError::UnknownArgument(text));
                }
            }
        }
    }
    Ok(options)
}

fn parse_mode(value: &str) -> Result<EntryMode, CliError> {
    match value {
        "kiki" => Ok(EntryMode::Kiki),
        "mcp" => Ok(EntryMode::Mcp),
        other => Err(CliError::InvalidValue {
            flag: "--mode",
            value: other.to_owned(),
        }),
    }
}

pub fn usage() -> String {
    format!(
        "{BRIDGE_NAME} {BRIDGE_VERSION}\n\
         Usage: {BRIDGE_NAME} [--mode kiki|mcp] [--ipc-endpoint <path>] [--embedded] [--version]\n\
         \n\
         --mode kiki          Kiki driver stdio JSON-RPC 2.0 bridge (default)\n\
         --mode mcp           Keyless stdio MCP server over the model-free backend\n\
         --ipc-endpoint PATH  Connect to the external E1 core IPC service\n\
         --embedded           Run the in-process model-free ControlOwner directly\n\
         --version            Print version and exit"
    )
}

// ---------------------------------------------------------------------------
// Backend selection and protocol errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Bridge(#[from] BridgeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Choose IPC (default, falling back to embedded only when no resident
/// daemon answers on the default endpoint) or an explicit embedded owner.
pub async fn open_backend(options: &CliOptions) -> Result<Arc<dyn BridgeBackend>, ProtocolError> {
    match options.backend {
        BackendChoice::Embedded => Ok(Arc::new(
            EmbeddedBackend::start_local(EmbeddedOptions::default()).await?,
        )),
        BackendChoice::Ipc => {
            let endpoint = options.endpoint();
            let ipc = IpcBackend::new(
                CoreLocalIpcClient::new(endpoint),
                default_holder(),
                InputDomain::local_desktop(),
            );
            ipc.status().await?;
            Ok(Arc::new(ipc))
        }
        BackendChoice::Auto if options.has_explicit_endpoint() => {
            let endpoint = options.endpoint();
            let ipc = IpcBackend::new(
                CoreLocalIpcClient::new(endpoint),
                default_holder(),
                InputDomain::local_desktop(),
            );
            ipc.status().await?;
            Ok(Arc::new(ipc))
        }
        BackendChoice::Auto => {
            let ipc = IpcBackend::new(
                CoreLocalIpcClient::connect_default(),
                default_holder(),
                InputDomain::local_desktop(),
            );
            match ipc.status().await {
                Ok(snapshot) => {
                    tracing::info!(
                        mode = "ipc",
                        endpoint = %ipc.client().endpoint().display(),
                        instance_pid = snapshot.instance.pid,
                        "connected to resident core IPC service"
                    );
                    Ok(Arc::new(ipc))
                }
                Err(BridgeError::ConnectionRefused(reason)) => {
                    tracing::info!(
                        %reason,
                        "no resident core IPC service; starting the embedded model-free owner"
                    );
                    Ok(Arc::new(
                        EmbeddedBackend::start_local(EmbeddedOptions::default()).await?,
                    ))
                }
                Err(error) => Err(error.into()),
            }
        }
    }
}

/// JSON-RPC error object from a bridge failure.
pub fn rpc_error_from_bridge(error: &BridgeError) -> Value {
    json!({
        "code": error.rpc_code(),
        "message": error.to_string(),
        "data": error.data(),
    })
}

fn blocked_mcp_error(state: SessionState) -> Value {
    let message = ERR_MCP_BLOCKED.replacen("{}", state_wire_name(state), 1);
    json!({
        "code": -32001,
        "message": message,
        "data": {"state": state},
    })
}

fn plain_error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

async fn write_line(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<(), ProtocolError> {
    let mut encoded = serde_json::to_vec(value)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Image helpers (capture result assembly)
// ---------------------------------------------------------------------------

/// Crop a virtual-desktop-relative rectangle from the observation frame.
fn crop_frame(obs: &ObservationFrame, x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage, BridgeError> {
    let offset_x = u32::try_from(x.saturating_sub(obs.bounds.x))
        .map_err(|_| BridgeError::InvalidParams("capture region outside display bounds".into()))?;
    let offset_y = u32::try_from(y.saturating_sub(obs.bounds.y))
        .map_err(|_| BridgeError::InvalidParams("capture region outside display bounds".into()))?;
    let frame = &obs.frame;
    if offset_x >= frame.width() || offset_y >= frame.height() {
        return Err(BridgeError::InvalidParams(format!(
            "capture region ({x},{y},{width}x{height}) is outside frame bounds {:?}",
            obs.bounds
        )));
    }
    let w = width.min(frame.width() - offset_x).max(1);
    let h = height.min(frame.height() - offset_y).max(1);
    Ok(image::imageops::crop_imm(frame.as_ref(), offset_x, offset_y, w, h).to_image())
}

/// Scale an image so it fits inside `max_size` preserving aspect ratio using
/// the shared `deskdive::frame` SIMD resizer.
fn fit_inside(
    image: RgbaImage,
    max_size: Option<(u32, u32)>,
    filter: ResizeFilter,
) -> Result<RgbaImage, BridgeError> {
    match deskdive::frame::fit_rgba_inside(&image, max_size, filter) {
        Ok(Some(resized)) => Ok(resized),
        Ok(None) => Ok(image),
        Err(error) => Err(BridgeError::Control(format!("image resize failed: {error}"))),
    }
}

/// Encode an RGBA raster through the shared `deskdive::frame` encoders using
/// the resolved media options.
fn encode_capture_image(
    image: &RgbaImage,
    format: ImageFormat,
    media: &EffectiveMediaConfig,
) -> Result<Vec<u8>, BridgeError> {
    match format {
        ImageFormat::Png => deskdive::frame::encode_png_rgba(image, media.png_compression, media.png_filter),
        ImageFormat::Jpeg => deskdive::frame::encode_jpeg_rgba(image, media.jpeg_quality, media.jpeg_subsampling),
    }
    .map_err(BridgeError::Control)
}

const KIKI_BRIDGE_CHANNEL: &str = "kiki_bridge";

fn normalize_media_token(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !matches!(ch, '_' | '-' | ':' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

fn parse_resize_filter(raw: &str) -> Option<ResizeFilter> {
    match normalize_media_token(raw).as_str() {
        "fastbilinear" | "bilinear" => Some(ResizeFilter::FastBilinear),
        "triangle" => Some(ResizeFilter::Triangle),
        "catmullrom" => Some(ResizeFilter::CatmullRom),
        "lanczos3" => Some(ResizeFilter::Lanczos3),
        _ => None,
    }
}

fn parse_png_compression(raw: &str) -> Option<PngCompression> {
    match normalize_media_token(raw).as_str() {
        "fast" => Some(PngCompression::Fast),
        "default" => Some(PngCompression::Default),
        "best" => Some(PngCompression::Best),
        _ => None,
    }
}

fn parse_png_filter(raw: &str) -> Option<PngFilter> {
    match normalize_media_token(raw).as_str() {
        "sub" => Some(PngFilter::Sub),
        "adaptive" => Some(PngFilter::Adaptive),
        "up" => Some(PngFilter::Up),
        "paeth" => Some(PngFilter::Paeth),
        "none" | "nofilter" => Some(PngFilter::None),
        _ => None,
    }
}

fn parse_jpeg_subsampling(raw: &str) -> Option<JpegSubsampling> {
    match normalize_media_token(raw).as_str() {
        "s444" | "444" => Some(JpegSubsampling::S444),
        "s420" | "420" => Some(JpegSubsampling::S420),
        _ => None,
    }
}

fn parse_image_format(raw: &str) -> Option<ImageFormat> {
    match normalize_media_token(raw).as_str() {
        "jpeg" | "jpg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        _ => None,
    }
}

fn env_media_override(name: &str) -> Option<String> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn warn_invalid_env_override(name: &str, raw: &str) {
    tracing::warn!(env = name, value = %raw, "ignoring invalid kiki bridge config environment override");
}

fn env_media_choice<T>(name: &str, parse: fn(&str) -> Option<T>) -> Option<T> {
    let raw = env_media_override(name)?;
    let parsed = parse(&raw);
    if parsed.is_none() {
        warn_invalid_env_override(name, &raw);
    }
    parsed
}

fn env_u32(name: &str) -> Option<u32> {
    let raw = env_media_override(name)?;
    match raw.parse::<u32>() {
        Ok(value) => Some(value),
        Err(_) => {
            warn_invalid_env_override(name, &raw);
            None
        }
    }
}

fn env_usize(name: &str) -> Option<usize> {
    let raw = env_media_override(name)?;
    match raw.parse::<usize>() {
        Ok(value) => Some(value),
        Err(_) => {
            warn_invalid_env_override(name, &raw);
            None
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    let raw = env_media_override(name)?;
    match raw.parse::<u64>() {
        Ok(value) => Some(value),
        Err(_) => {
            warn_invalid_env_override(name, &raw);
            None
        }
    }
}

fn env_media_jpeg_quality(name: &str) -> Option<u8> {
    let raw = env_media_override(name)?;
    match raw.parse::<i64>() {
        Ok(value) => Some(value.clamp(i64::from(JPEG_QUALITY_MIN), i64::from(JPEG_QUALITY_MAX)) as u8),
        Err(_) => {
            warn_invalid_env_override(name, &raw);
            None
        }
    }
}

/// Optional lightweight JSON global/channel config for Form A without pulling
/// in the Form B TOML/model configuration stack.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BridgeJsonConfig {
    media: MediaPatch,
    a11y: A11yPatch,
    channels: BTreeMap<String, ChannelOverride>,
}

fn load_bridge_json_config() -> BridgeJsonConfig {
    let Some(raw) = env_media_override("CUA_BRIDGE_CONFIG_JSON") else {
        return BridgeJsonConfig::default();
    };
    match serde_json::from_str::<BridgeJsonConfig>(&raw) {
        Ok(cfg) => cfg,
        Err(error) => {
            tracing::warn!(%error, "ignoring invalid CUA_BRIDGE_CONFIG_JSON");
            BridgeJsonConfig::default()
        }
    }
}

/// Optional process-level `CUA_MEDIA_*` global overrides.
fn env_media_patch() -> MediaPatch {
    MediaPatch {
        max_width: env_u32("CUA_MEDIA_MAX_WIDTH"),
        max_height: env_u32("CUA_MEDIA_MAX_HEIGHT"),
        max_edge: env_u32("CUA_MEDIA_MAX_EDGE"),
        format: env_media_choice("CUA_MEDIA_FORMAT", parse_image_format),
        jpeg_quality: env_media_jpeg_quality("CUA_MEDIA_JPEG_QUALITY"),
        resize_filter: env_media_choice("CUA_MEDIA_RESIZE_FILTER", parse_resize_filter),
        png_compression: env_media_choice("CUA_MEDIA_PNG_COMPRESSION", parse_png_compression),
        png_filter: env_media_choice("CUA_MEDIA_PNG_FILTER", parse_png_filter),
        jpeg_subsampling: env_media_choice("CUA_MEDIA_JPEG_SUBSAMPLING", parse_jpeg_subsampling),
        ..Default::default()
    }
}

/// Optional process-level `CUA_A11Y_*` global overrides.
fn env_a11y_patch() -> A11yPatch {
    A11yPatch {
        max_depth: env_u32("CUA_A11Y_MAX_DEPTH"),
        max_nodes: env_u32("CUA_A11Y_MAX_NODES"),
        text_cap_chars: env_usize("CUA_A11Y_TEXT_CAP_CHARS"),
        timeout_ms: env_u64("CUA_A11Y_TIMEOUT_MS"),
    }
}

/// Build the unified Form A `ConfigResolver` from optional JSON config plus
/// `CUA_MEDIA_*` / `CUA_A11Y_*` environment layers.
fn bridge_config_resolver() -> ConfigResolver {
    let base = load_bridge_json_config();
    ConfigResolver::new(
        base.media.merge_over(env_media_patch()),
        base.a11y.merge_over(env_a11y_patch()),
        base.channels,
    )
}

fn optional_media_dimension(params: &Value, name: &str) -> Result<Option<u32>, BridgeError> {
    let Some(value) = optional_number(params, name)? else {
        return Ok(None);
    };
    let rounded = value.round();
    if rounded <= 0.0 {
        // Explicit 0 (or legacy negative) disables the dimension limit.
        return Ok(Some(0));
    }
    if rounded > f64::from(u32::MAX) {
        return Err(BridgeError::InvalidParams(format!("parameter '{name}' is out of range")));
    }
    Ok(Some(rounded as u32))
}

fn optional_media_quality(params: &Value) -> Result<Option<u8>, BridgeError> {
    let Some(value) = optional_number(params, "quality")? else {
        return Ok(None);
    };
    let clamped = value
        .round()
        .clamp(f64::from(JPEG_QUALITY_MIN), f64::from(JPEG_QUALITY_MAX));
    Ok(Some(clamped as u8))
}

fn optional_media_choice<T>(
    params: &Value,
    name: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, BridgeError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => parse(raw)
            .map(Some)
            .ok_or_else(|| BridgeError::InvalidParams(format!("unsupported {name} value: {raw}"))),
        Some(_) => Err(BridgeError::InvalidParams(format!(
            "parameter '{name}' must be a string"
        ))),
    }
}

fn optional_a11y_u32(params: &Value, name: &str) -> Result<Option<u32>, BridgeError> {
    match optional_u64(params, name)? {
        Some(value) => Ok(Some(u32::try_from(value).unwrap_or(u32::MAX))),
        None => Ok(None),
    }
}

/// Resolve the effective media and accessibility settings for one capture call
/// through the shared four-layer `ConfigResolver`:
/// `Default -> Global (JSON + CUA_MEDIA_*/CUA_A11Y_*) -> Channel("kiki_bridge") -> Request`.
///
/// Unconfigured Form A preserves its legacy `1280x900 / png / q80` defaults only
/// for fields whose resolved provenance remains `ConfigLayer::Default`.
fn resolve_capture_config(
    params: &Value,
) -> Result<(EffectiveMediaConfig, EffectiveA11yConfig, &'static str), BridgeError> {
    let resolver = bridge_config_resolver();
    let call_format = optional_media_choice(params, "format", parse_image_format)?;
    let call_media = MediaPatch {
        max_width: optional_media_dimension(params, "maxWidth")?,
        max_height: optional_media_dimension(params, "maxHeight")?,
        max_edge: optional_media_dimension(params, "maxEdge")?,
        jpeg_quality: optional_media_quality(params)?,
        resize_filter: optional_media_choice(params, "resizeFilter", parse_resize_filter)?,
        png_compression: optional_media_choice(params, "pngCompression", parse_png_compression)?,
        png_filter: optional_media_choice(params, "pngFilter", parse_png_filter)?,
        jpeg_subsampling: optional_media_choice(params, "jpegSubsampling", parse_jpeg_subsampling)?,
        format: call_format,
        ..Default::default()
    };
    let resolved_media = resolver
        .resolve_media_with_sources(Some(KIKI_BRIDGE_CHANNEL), None, Some(&call_media))
        .map_err(|error| BridgeError::InvalidParams(error.to_string()))?;
    let mut media = resolved_media.effective;
    let is_default = |key: &str| {
        resolved_media.provenance.get(key).copied() == Some(ConfigLayer::Default)
    };
    if is_default("media.max_edge") {
        if is_default("media.max_width") {
            media.max_width = Some(1280);
        }
        if is_default("media.max_height") {
            media.max_height = Some(900);
        }
    }
    if is_default("media.format") {
        media.format = ImageFormat::Png;
    }
    if is_default("media.jpeg_quality") {
        media.jpeg_quality = 80;
    }

    let call_a11y = A11yPatch {
        max_depth: optional_a11y_u32(params, "maxAccessibilityDepth")?,
        max_nodes: optional_a11y_u32(params, "maxAccessibilityNodes")?,
        text_cap_chars: optional_u64(params, "accessibilityTextCapChars")?
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX)),
        timeout_ms: optional_u64(params, "accessibilityTimeoutMs")?,
    };
    let a11y = resolver
        .resolve_a11y(Some(KIKI_BRIDGE_CHANNEL), Some(&call_a11y))
        .map_err(|error| BridgeError::InvalidParams(error.to_string()))?;

    let mime_type = match media.format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
    };
    Ok((media, a11y, mime_type))
}

fn cursor_json_from_pointer(pointer: Option<PointerState>, bounds: Rect) -> Option<Value> {
    let pointer = pointer?;
    let (x, y) = pointer.point.to_pixel(bounds).ok()?;
    Some(json!({"x": x, "y": y}))
}

/// 5x7 bitmap glyphs for the `100`..`900` grid labels drawn by win32-native.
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

fn fill_rect(image: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
    let (iw, ih) = (image.width() as i32, image.height() as i32);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(iw);
    let y1 = (y + h).min(ih);
    for py in y0..y1 {
        for px in x0..x1 {
            image.put_pixel(px as u32, py as u32, image::Rgba(color));
        }
    }
}

fn draw_grid_overlay(image: &mut RgbaImage) {
    let (width, height) = (image.width() as i32, image.height() as i32);
    let minor = [44u8, 94, 79, 175];
    let major = [44u8, 94, 79, 230];
    let label_fg = [246u8, 244, 239, 255];
    let label_bg = [24u8, 24, 22, 220];
    for step in (100..=900).step_by(100) {
        let gx = ((f64::from(step) / 1000.0) * f64::from((width - 1).max(1))).round() as i32;
        let gy = ((f64::from(step) / 1000.0) * f64::from((height - 1).max(1))).round() as i32;
        let color = if step == 500 { major } else { minor };
        fill_rect(image, gx, 0, 1, height, color);
        fill_rect(image, 0, gy, width, 1, color);
        let label = step.to_string();
        let box_w = label.len() as i32 * 12 + 4;
        let box_h = 18;
        let tx = (gx + 2).min(width - box_w - 4).max(0);
        let ty = 2;
        fill_rect(image, tx, ty, box_w, box_h, label_bg);
        for (index, ch) in label.chars().enumerate() {
            let Some(digit) = ch.to_digit(10) else {
                continue;
            };
            let glyph = DIGITS[digit as usize];
            let base_x = tx + 2 + index as i32 * 12;
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        fill_rect(image, base_x + col * 2, ty + 2 + row as i32 * 2, 2, 2, label_fg);
                    }
                }
            }
        }
        // Y-axis label under the left edge.
        let ly = (gy + 2).min(height - box_h - 2).max(0);
        fill_rect(image, 2, ly, box_w, box_h, label_bg);
        for (index, ch) in label.chars().enumerate() {
            let Some(digit) = ch.to_digit(10) else {
                continue;
            };
            let glyph = DIGITS[digit as usize];
            let base_x = 4 + index as i32 * 12;
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        fill_rect(image, base_x + col * 2, ly + 2 + row as i32 * 2, 2, 2, label_fg);
                    }
                }
            }
        }
    }
}

fn cursor_json(obs: &ObservationFrame) -> Option<Value> {
    cursor_json_from_pointer(obs.pointer, obs.bounds)
}

fn cursor_json_from_meta(meta: &ObservationMeta) -> Option<Value> {
    cursor_json_from_pointer(meta.pointer, meta.geometry.source_bounds)
}

fn window_json(window: &WindowInfo) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("hwnd".into(), json!(window.id));
    object.insert("windowId".into(), json!(window.id));
    object.insert("title".into(), json!(window.title));
    if let Some(app) = &window.app {
        object.insert("processName".into(), json!(app));
        object.insert("app".into(), json!(app));
    }
    if let Some(editable) = window.editable {
        object.insert("editable".into(), json!(editable));
    }
    if let Some(bounds) = window.bounds {
        object.insert("bounds".into(), json!(bounds));
    }
    Value::Object(object)
}

// ---------------------------------------------------------------------------
// Kiki driver stdio JSON-RPC 2.0 bridge
// ---------------------------------------------------------------------------

struct ActiveLease {
    token: LeaseToken,
    domain: InputDomain,
    target_id: String,
    client_id: String,
    expires_at: Instant,
}

struct KikiSession {
    bounds: Option<Rect>,
    /// Last non-zero display topology hash observed from the backend; a change
    /// invalidates cached bounds and view geometry immediately.
    last_topology_hash: Option<u64>,
    /// Bounded cache of delivered view geometry keyed by source observation id.
    geometries: VecDeque<(u64, ViewGeometry)>,
    leases: HashMap<u64, ActiveLease>,
    human_panel_token: String,
    shutdown: bool,
}

impl KikiSession {
    fn new(human_panel_token: String) -> Self {
        Self {
            bounds: None,
            last_topology_hash: None,
            geometries: VecDeque::new(),
            leases: HashMap::new(),
            human_panel_token,
            shutdown: false,
        }
    }

    /// True only when the caller presents this session's exact panel token.
    fn is_human_panel(&self, params: &Value) -> bool {
        params
            .get("humanPanelToken")
            .and_then(Value::as_str)
            .is_some_and(|token| token == self.human_panel_token)
    }
}

/// Baseline capabilities the embedded Form A bridge implements regardless of
/// backend feature flags. `executeBatch` is appended only when the active
/// backend reports `ServiceCapabilities::desktop_batch`.
pub const KIKI_CAPABILITIES: [&str; 12] = [
    "screenshot",
    "zoom",
    "grid",
    "click",
    "move",
    "drag",
    "scroll",
    "type",
    "key",
    "takeover",
    "windows_list",
    "windows_focus",
];

/// IPC mode cannot enumerate/activate windows yet (the E1 service contract
/// lists those calls as unsupported), so it must not advertise them.
pub const KIKI_IPC_CAPABILITIES: [&str; 10] = [
    "screenshot",
    "zoom",
    "grid",
    "click",
    "move",
    "drag",
    "scroll",
    "type",
    "key",
    "takeover",
];

/// Capability list for the active backend, gated on live service capabilities
/// rather than mode constants so older resident daemons never over-advertise.
pub fn kiki_capabilities_for(mode: BackendMode, capabilities: &ServiceCapabilities) -> Vec<&'static str> {
    let mut list = match mode {
        BackendMode::Embedded => KIKI_CAPABILITIES.to_vec(),
        BackendMode::Ipc => KIKI_IPC_CAPABILITIES.to_vec(),
    };
    if capabilities.desktop_batch {
        list.push("executeBatch");
    }
    list
}

#[derive(Debug)]
struct KikiRequest {
    id: Value,
    method: String,
    params: Value,
}

enum KikiDecoded {
    Urgent(KikiRequest),
    Ordinary(KikiRequest),
    Malformed(Value),
    Ignored,
}

const KIKI_URGENT_METHODS: &[&str] = &[
    "stop",
    "takeover",
    "releaseAll",
    "resume",
    "pause",
    "shutdown",
    "setCoexistence",
    "acquireRemoteLease",
    "releaseRemoteLease",
];

fn decode_kiki(line: &mut Vec<u8>) -> KikiDecoded {
    let parsed: Result<Value, _> = serde_json::from_slice(line);
    line.clear();
    let Ok(value) = parsed else {
        return KikiDecoded::Malformed(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": -32700, "message": "Parse error"},
        }));
    };
    let Some(method) = value.get("method").and_then(Value::as_str) else {
        return KikiDecoded::Malformed(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": -32600, "message": "Invalid Request"},
        }));
    };
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    if id.is_null() {
        if method == "notifications/cancelled" {
            return KikiDecoded::Urgent(KikiRequest {
                id: Value::Null,
                method: method.to_owned(),
                params: value.get("params").cloned().unwrap_or_else(|| json!({})),
            });
        }
        return KikiDecoded::Ignored;
    }
    let params = value
        .get("params")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let request = KikiRequest {
        id,
        method: method.to_owned(),
        params,
    };
    if KIKI_URGENT_METHODS.contains(&method) {
        KikiDecoded::Urgent(request)
    } else {
        KikiDecoded::Ordinary(request)
    }
}

fn kiki_ready_line(human_panel_token: &str, capabilities: &[&str]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "ready",
        "params": {
            "backend": BRIDGE_NAME,
            "version": BRIDGE_VERSION,
            "protocol": BRIDGE_PROTOCOL,
            "capabilities": capabilities,
            "humanPanelToken": human_panel_token,
        },
    })
}

fn overload_response(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": OVERLOAD_CODE, "message": OVERLOAD_MESSAGE},
    })
}

/// Serve the Kiki driver stdio protocol over any reader/writer pair.
///
/// Out-of-band methods (`stop`, `takeover`, `releaseAll`, lease and session
/// controls) run immediately even while an ordinary request such as `capture`
/// or an action is in flight. Ordinary requests keep FIFO order behind the
/// active request and overflow is rejected at once instead of stalling stdin.
pub async fn serve_kiki(
    backend: Arc<dyn BridgeBackend>,
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<(), ProtocolError> {
    let human_panel_token = uuid::Uuid::new_v4().simple().to_string();
    let session = Arc::new(tokio::sync::Mutex::new(KikiSession::new(human_panel_token.clone())));
    let capabilities = match backend.status().await {
        Ok(snapshot) => kiki_capabilities_for(backend.mode(), &snapshot.capabilities),
        Err(error) => {
            tracing::warn!(%error, "status probe failed before ready; advertising conservative capabilities");
            kiki_capabilities_for(backend.mode(), &ServiceCapabilities::default())
        }
    };
    write_line(&mut writer, &kiki_ready_line(&human_panel_token, &capabilities)).await?;
    let mut line = Vec::new();
    let mut queue: VecDeque<KikiRequest> = VecDeque::new();
    let mut eof = false;
    loop {
        let next = match queue.pop_front() {
            Some(request) => request,
            None if eof => break,
            None => {
                if reader.read_until(b'\n', &mut line).await? == 0 {
                    break;
                }
                match decode_kiki(&mut line) {
                    KikiDecoded::Urgent(request) => {
                        if let Some(response) = handle_kiki(backend.as_ref(), &session, request).await {
                            write_line(&mut writer, &response).await?;
                        }
                        if session.lock().await.shutdown {
                            break;
                        }
                        continue;
                    }
                    KikiDecoded::Ordinary(request) => request,
                    KikiDecoded::Malformed(response) => {
                        write_line(&mut writer, &response).await?;
                        continue;
                    }
                    KikiDecoded::Ignored => continue,
                }
            }
        };
        let active = handle_kiki(backend.as_ref(), &session, next);
        tokio::pin!(active);
        loop {
            tokio::select! {
                biased;
                response = &mut active => {
                    if let Some(response) = response {
                        write_line(&mut writer, &response).await?;
                    }
                    break;
                }
                read = reader.read_until(b'\n', &mut line), if !eof => {
                    if read? == 0 {
                        eof = true;
                        continue;
                    }
                    match decode_kiki(&mut line) {
                        KikiDecoded::Urgent(request) => {
                            // Out-of-band lane: never waits behind queued work.
                            let shutdown = request.method == "shutdown";
                            if let Some(response) = handle_kiki(backend.as_ref(), &session, request).await {
                                write_line(&mut writer, &response).await?;
                            }
                            if shutdown || session.lock().await.shutdown {
                                eof = true;
                            }
                        }
                        KikiDecoded::Ordinary(request) => {
                            if queue.len() >= MAX_ORDINARY_QUEUE {
                                write_line(&mut writer, &overload_response(request.id)).await?;
                            } else {
                                queue.push_back(request);
                            }
                        }
                        KikiDecoded::Malformed(response) => {
                            write_line(&mut writer, &response).await?;
                        }
                        KikiDecoded::Ignored => {}
                    }
                }
            }
        }
        if session.lock().await.shutdown {
            break;
        }
    }
    Ok(())
}

async fn handle_kiki(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    request: KikiRequest,
) -> Option<Value> {
    let is_notification = request.id.is_null() && request.method == "notifications/cancelled";
    if is_notification {
        if let Err(error) = backend.stop().await {
            tracing::warn!(%error, "out-of-band cancel stop failed");
        }
        return None;
    }
    let outcome = kiki_dispatch(backend, session, &request.method, &request.params).await;
    Some(match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": request.id, "result": result}),
        Err(error) => json!({
            "jsonrpc": "2.0",
            "id": request.id,
            "error": rpc_error_from_bridge(&error),
        }),
    })
}

async fn kiki_dispatch(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    method: &str,
    params: &Value,
) -> Result<Value, BridgeError> {
    match method {
        "ping" => Ok(json!({
            "ok": true,
            "pid": std::process::id(),
            "backend": BRIDGE_NAME,
            "version": BRIDGE_VERSION,
            "protocol": BRIDGE_PROTOCOL,
        })),
        "status" => {
            let snapshot = backend.status().await?;
            let capabilities = kiki_capabilities_for(backend.mode(), &snapshot.capabilities);
            Ok(json!({
                "ok": true,
                "backend": BRIDGE_NAME,
                "protocol": BRIDGE_PROTOCOL,
                "version": BRIDGE_VERSION,
                "mode": backend.mode().as_str(),
                "capabilities": capabilities,
                "session": snapshot.session,
                "coexistence": snapshot.coexistence,
                "instance": snapshot.instance,
            }))
        }
        "setCoexistence" => {
            let current = backend.status().await?.coexistence;
            let policy = parse_coexistence(params, current)?;
            let applied = backend.update_coexistence(policy).await?;
            Ok(json!({"ok": true, "coexistence": applied}))
        }
        "listMonitors" => kiki_list_monitors(backend, session).await,
        "getCursorPos" => {
            let topology = backend.list_monitors().await?;
            sync_topology(session, topology.bounds, topology.topology_hash).await;
            let cursor = cursor_json_from_pointer(topology.pointer, topology.bounds)
                .ok_or_else(|| BridgeError::Control("pointer position unavailable".into()))?;
            Ok(cursor)
        }
        "listWindows" => {
            let query = params
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let windows = backend.list_windows(query).await?;
            Ok(json!({"windows": windows}))
        }
        "focusWindow" => {
            let human_panel = ensure_write_allowed(backend, session, params).await?;
            let hwnd = required_string(params, "hwnd")?;
            let window = backend.focus_window(hwnd).await?;
            Ok(with_human_panel_flag(serde_json::to_value(window)?, human_panel))
        }
        "restoreWindow" => {
            let human_panel = ensure_write_allowed(backend, session, params).await?;
            let hwnd = required_string(params, "hwnd")?;
            let window = backend.restore_window(hwnd).await?;
            Ok(with_human_panel_flag(serde_json::to_value(window)?, human_panel))
        }
        "capture" => kiki_capture(backend, session, params).await,
        "mouseMove" => {
            let human_panel = ensure_write_allowed(backend, session, params).await?;
            let bounds = ensure_bounds(backend, session).await?;
            let (x, y) = (int_param(params, "screenX")?, int_param(params, "screenY")?);
            let target = Target::Point(NormPoint::from_pixel(bounds, x, y)?);
            let action = CoreAction::Move { target };
            if human_panel {
                backend.submit_human_panel_action(action).await?;
                return Ok(json!({
                    "ok": true,
                    "blocked": false,
                    "humanPanel": true,
                    "requestedPoint": {"x": x, "y": y},
                }));
            }
            let outcome = submit_kiki_action(backend, session, action, params, None).await?;
            Ok(json!({
                "ok": true,
                "blocked": false,
                "requestedPoint": {"x": x, "y": y},
                "outcome": outcome,
            }))
        }
        "mouseClick" => kiki_mouse_click(backend, session, params).await,
        "executeBatch" => kiki_execute_batch(backend, session, params).await,
        "mouseDown" | "mouseUp" => Err(BridgeError::Unsupported(format!(
            "{method} cannot be expressed by CoreAction v2 (no press/release split); use mouseDrag or mouseClick"
        ))),
        "mouseDrag" => kiki_mouse_drag(backend, session, params).await,
        "mouseScroll" => kiki_mouse_scroll(backend, session, params).await,
        "keyChord" => {
            let human_panel = ensure_write_allowed(backend, session, params).await?;
            let chord = parse_key_chord(params.get("keys"))?;
            let action = CoreAction::Key { chord };
            if human_panel {
                backend.submit_human_panel_action(action).await?;
                return Ok(json!({"ok": true, "blocked": false, "humanPanel": true}));
            }
            let outcome = submit_kiki_action(backend, session, action, params, None).await?;
            Ok(json!({"ok": true, "blocked": false, "outcome": outcome}))
        }
        "holdKey" => {
            let _key = required_string(params, "key")?;
            Err(BridgeError::Unsupported(
                "holdKey cannot be expressed by CoreAction v2 (no key-down/up split or hold window)".into(),
            ))
        }
        "typeText" => kiki_type_text(backend, session, params).await,
        "clipboardGet" => {
            let text = backend.clipboard_get().await?;
            Ok(json!({"text": text}))
        }
        "clipboardSet" => {
            let human_panel = ensure_write_allowed(backend, session, params).await?;
            let text = required_string(params, "text")?;
            backend.clipboard_set(text).await?;
            Ok(with_human_panel_flag(json!({"ok": true}), human_panel))
        }
        "releaseAll" => {
            backend.release_all_inputs().await?;
            Ok(json!({"ok": true}))
        }
        "acquireRemoteLease" => {
            let client_id = params
                .get("client_id")
                .or_else(|| params.get("clientId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let mut holder = default_holder();
            if let Some(client_id) = &client_id {
                holder = ClientIdentity::new(client_id.clone(), GrantOwner::Mcp, holder.pid);
            }
            let ttl_ms = optional_u64(params, "ttl_ms")?.or(optional_u64(params, "ttlMs")?);
            let (domain, target_id) = lease_domain(params);
            release_expired_leases(backend, session).await;
            {
                let guard = session.lock().await;
                if let Some(existing) = guard.leases.values().find(|active| active.domain == domain) {
                    return Err(BridgeError::Busy(existing.token.holder.owner));
                }
            }
            let token = backend.acquire_lease(holder, ttl_ms, Some(domain.clone())).await?;
            let lease_id = token.lease_id.0;
            let expires_at = Instant::now() + Duration::from_millis(ttl_ms.unwrap_or(30_000));
            let client_id = token.holder.client_id.clone();
            let mut guard = session.lock().await;
            if let Some(existing) = guard.leases.values().find(|active| active.domain == domain) {
                let owner = existing.token.holder.owner;
                drop(guard);
                let _ = backend.release_lease(token).await;
                return Err(BridgeError::Busy(owner));
            }
            tracing::debug!(lease_id, target_id = %target_id, domain = %domain.as_str(), "acquired bridge lease");
            guard.leases.insert(
                lease_id,
                ActiveLease {
                    token: token.clone(),
                    domain,
                    target_id,
                    client_id,
                    expires_at,
                },
            );
            Ok(json!({"ok": true, "lease": token}))
        }
        "releaseRemoteLease" => {
            let lease_id = parse_lease_id(params)?;
            let client_id = params
                .get("client_id")
                .or_else(|| params.get("clientId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            release_expired_leases(backend, session).await;
            let removed = {
                let mut guard = session.lock().await;
                match guard.leases.get(&lease_id) {
                    Some(active) if client_id.as_deref().is_none_or(|cid| active.client_id == cid) => {
                        guard.leases.remove(&lease_id)
                    }
                    _ => None,
                }
            };
            let Some(active) = removed else {
                return Ok(json!({"ok": true, "released": false}));
            };
            tracing::debug!(lease_id, target_id = %active.target_id, "releasing bridge lease");
            let token = active.token.clone();
            match backend.release_lease(token).await {
                Ok(()) => Ok(json!({"ok": true, "released": true})),
                Err(error) => {
                    session.lock().await.leases.insert(lease_id, active);
                    Err(error)
                }
            }
        }
        "stop" | "takeover" => {
            let status = backend.stop().await?;
            Ok(json!({
                "ok": true,
                "stopped": true,
                "state": status.state,
                "session": status,
            }))
        }
        "pause" => {
            let status = backend.pause().await?;
            Ok(json!({"ok": true, "state": status.state, "session": status}))
        }
        "resume" => {
            // Resuming an out-of-band stop clears the lock that protects the user
            // from ordinary tools; only the verified panel identity may do it.
            let snapshot = backend.status().await?;
            if !session.lock().await.is_human_panel(params) {
                return Err(BridgeError::Blocked(snapshot.session.state));
            }
            let status = backend.resume().await?;
            Ok(json!({"ok": true, "state": status.state, "session": status}))
        }
        "shutdown" => {
            let tokens: Vec<LeaseToken> = {
                let mut guard = session.lock().await;
                guard.leases.drain().map(|(_, active)| active.token).collect()
            };
            for token in tokens {
                if let Err(error) = backend.release_lease(token).await {
                    tracing::warn!(%error, "failed to release an in-flight lease on shutdown");
                }
            }
            let _ = backend.shutdown().await;
            session.lock().await.shutdown = true;
            Ok(json!({"ok": true, "shutdown": true}))
        }
        other => Err(BridgeError::InvalidParams(format!("unknown bridge method: {other}"))),
    }
}

async fn cache_bounds(session: &tokio::sync::Mutex<KikiSession>, bounds: Rect) {
    let mut guard = session.lock().await;
    guard.bounds = Some(bounds);
}

/// Record the current display topology. A changed non-zero topology hash
/// (hot-plug, DPI, rotation or virtual-desktop origin change) immediately
/// refreshes the cached bounds and invalidates every cached view geometry so
/// stale coordinates can never be reused against the new layout.
async fn sync_topology(session: &tokio::sync::Mutex<KikiSession>, bounds: Rect, topology_hash: u64) {
    let mut guard = session.lock().await;
    guard.bounds = Some(bounds);
    if topology_hash == 0 || guard.last_topology_hash == Some(topology_hash) {
        return;
    }
    guard.last_topology_hash = Some(topology_hash);
    guard.geometries.clear();
}

const MAX_CACHED_GEOMETRIES: usize = 16;

async fn cache_observation_geometry(
    session: &tokio::sync::Mutex<KikiSession>,
    observation_id: u64,
    geometry: ViewGeometry,
) {
    if observation_id == 0 {
        return;
    }
    let mut guard = session.lock().await;
    guard.geometries.retain(|(id, _)| *id != observation_id);
    guard.geometries.push_back((observation_id, geometry));
    while guard.geometries.len() > MAX_CACHED_GEOMETRIES {
        guard.geometries.pop_front();
    }
}

async fn lookup_observation_geometry(
    session: &tokio::sync::Mutex<KikiSession>,
    observation_id: u64,
) -> Option<ViewGeometry> {
    let guard = session.lock().await;
    guard
        .geometries
        .iter()
        .rev()
        .find(|(id, _)| *id == observation_id)
        .map(|(_, geometry)| geometry.clone())
}

fn with_human_panel_flag(mut value: Value, human_panel: bool) -> Value {
    if human_panel && let Some(object) = value.as_object_mut() {
        object.insert("humanPanel".into(), Value::Bool(true));
    }
    value
}

/// Shared write gate for every Kiki mutation. Verified human-panel requests
/// bypass the agent lock and coexistence policy; everything else must observe
/// the current session state and `background_strict` before touching the
/// backend or desktop driver.
async fn ensure_write_allowed(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<bool, BridgeError> {
    let expected = ExpectedSession::from_params(params)?;
    let human_panel = session.lock().await.is_human_panel(params);
    if human_panel {
        if expected.any() {
            let snapshot = backend.status().await?;
            expected.check(&snapshot.session)?;
        }
        return Ok(true);
    }
    let snapshot = backend.status().await?;
    expected.check(&snapshot.session)?;
    if blocked(snapshot.session.state) {
        return Err(BridgeError::Blocked(snapshot.session.state));
    }
    if snapshot.coexistence.operation_mode == OperationMode::BackgroundStrict {
        return Err(BridgeError::BackgroundStrictDenied);
    }
    Ok(false)
}

/// Optional generation/epoch fence supplied by a caller that assembled a batch
/// against an earlier session view. A stale fence is rejected instead of being
/// re-signed with the newest generation.
#[derive(Clone, Copy, Debug, Default)]
struct ExpectedSession {
    generation_id: Option<u64>,
    execution_epoch: Option<u64>,
}

impl ExpectedSession {
    fn from_params(params: &Value) -> Result<Self, BridgeError> {
        let generation_id = match optional_u64(params, "expectedGenerationId")? {
            Some(value) => Some(value),
            None => optional_u64(params, "expected_generation_id")?,
        };
        let execution_epoch = match optional_u64(params, "expectedExecutionEpoch")? {
            Some(value) => Some(value),
            None => optional_u64(params, "expected_execution_epoch")?,
        };
        Ok(Self {
            generation_id,
            execution_epoch,
        })
    }

    fn any(self) -> bool {
        self.generation_id.is_some() || self.execution_epoch.is_some()
    }

    fn check(self, status: &ControlStatus) -> Result<(), BridgeError> {
        let stale = self.generation_id.is_some_and(|expected| expected != status.generation_id)
            || self.execution_epoch.is_some_and(|expected| expected != status.execution_epoch.0);
        if !stale {
            return Ok(());
        }
        const REASON: &str = "stale generation or execution epoch";
        Err(BridgeError::ActionFailed {
            nack: true,
            reason: REASON.into(),
            outcome: SubmitOutcome::Nack {
                reason: REASON.into(),
                current_generation: status.generation_id,
                current_revision: status.scene_revision,
            },
        })
    }
}

fn local_or_target_domain(raw: &str) -> InputDomain {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("local")
        || trimmed.eq_ignore_ascii_case("local:desktop")
        || trimmed.eq_ignore_ascii_case("local_desktop")
        || trimmed.to_ascii_lowercase().starts_with("local:")
    {
        InputDomain::local_desktop()
    } else {
        InputDomain::new(trimmed)
    }
}

fn lease_domain(params: &Value) -> (InputDomain, String) {
    let explicit_domain = params
        .get("domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let raw_target = params
        .get("targetId")
        .or_else(|| params.get("target_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let target_id = raw_target.unwrap_or_default().to_owned();
    let domain = match explicit_domain.or(raw_target) {
        Some(value) => local_or_target_domain(value),
        None => InputDomain::local_desktop(),
    };
    (domain, target_id)
}

fn parse_lease_id(params: &Value) -> Result<u64, BridgeError> {
    fn id_from_value(value: &Value) -> Option<u64> {
        match value {
            Value::Number(_) => value.as_u64(),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            Value::Object(map) => map
                .get("0")
                .or_else(|| map.get("lease_id"))
                .and_then(Value::as_u64),
            _ => None,
        }
    }
    for key in ["leaseId", "lease_id"] {
        if let Some(value) = params.get(key).filter(|value| !value.is_null()) {
            return id_from_value(value).ok_or_else(|| {
                BridgeError::InvalidParams("releaseRemoteLease leaseId must be a non-negative integer".into())
            });
        }
    }
    Err(BridgeError::InvalidParams(
        "releaseRemoteLease requires leaseId".into(),
    ))
}

async fn ensure_bounds(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
) -> Result<Rect, BridgeError> {
    // Lightweight topology query only: zero screen captures. Re-querying each
    // time lets hot-plug, DPI, rotation or origin changes refresh bounds now.
    let topology = backend.list_monitors().await?;
    sync_topology(session, topology.bounds, topology.topology_hash).await;
    Ok(topology.bounds)
}

async fn release_expired_leases(backend: &dyn BridgeBackend, session: &tokio::sync::Mutex<KikiSession>) {
    let expired: Vec<LeaseToken> = {
        let mut guard = session.lock().await;
        let now = Instant::now();
        let ids: Vec<u64> = guard
            .leases
            .iter()
            .filter(|(_, active)| now >= active.expires_at)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| guard.leases.remove(&id))
            .map(|active| active.token)
            .collect()
    };
    for token in expired {
        if let Err(error) = backend.release_lease(token).await {
            tracing::warn!(%error, "failed to release an expired in-flight lease");
        }
    }
}

async fn submit_kiki_action(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    action: CoreAction,
    params: &Value,
    pinned_observation_id: Option<u64>,
) -> Result<SubmitOutcome, BridgeError> {
    let expected = ExpectedSession::from_params(params)?;
    let snapshot = backend.status().await?;
    let status = &snapshot.session;
    expected.check(status)?;
    if blocked(status.state) {
        return Err(BridgeError::Blocked(status.state));
    }
    if snapshot.coexistence.operation_mode == OperationMode::BackgroundStrict {
        return Err(BridgeError::BackgroundStrictDenied);
    }
    let envelope = Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: if pinned_observation_id.is_some() {
            format!("kiki-batch-{}", status.next_seq)
        } else {
            format!("kiki-{}", status.next_seq)
        },
        seq: status.next_seq,
        observation_id: pinned_observation_id.or(status.observation_id),
    };
    release_expired_leases(backend, session).await;
    // Only a local-desktop lease may authorize local input; remote-domain
    // permits are never borrowed for local actions.
    let lease = {
        let guard = session.lock().await;
        guard
            .leases
            .values()
            .find(|active| active.domain == InputDomain::local_desktop())
            .map(|active| active.token.clone())
    };
    let outcome = backend.submit(lease, envelope, action).await?;
    match outcome {
        SubmitOutcome::Failed { reason } => Err(BridgeError::ActionFailed {
            nack: false,
            outcome: SubmitOutcome::Failed { reason: reason.clone() },
            reason,
        }),
        SubmitOutcome::Nack {
            reason,
            current_generation,
            current_revision,
        } => Err(BridgeError::ActionFailed {
            nack: true,
            outcome: SubmitOutcome::Nack {
                reason: reason.clone(),
                current_generation,
                current_revision,
            },
            reason,
        }),
        other => Ok(other),
    }
}

fn parse_coexistence(params: &Value, current: CoexistencePolicy) -> Result<CoexistencePolicy, BridgeError> {
    let source = params.get("coexistence").unwrap_or(params);
    if !source.is_object() {
        return Err(BridgeError::InvalidParams(
            "setCoexistence expects a policy object".into(),
        ));
    }
    // CoexistencePolicy itself has `#[serde(default)]`, so always merge the
    // patch onto the current policy instead of deserializing it standalone.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Patch {
        #[serde(default)]
        operation_mode: Option<OperationMode>,
        #[serde(default)]
        auto_yield: Option<bool>,
        #[serde(default)]
        deadband_px: Option<u32>,
    }
    let patch: Patch = serde_json::from_value(source.clone())
        .map_err(|error| BridgeError::InvalidParams(format!("invalid coexistence policy: {error}")))?;
    Ok(CoexistencePolicy {
        operation_mode: patch.operation_mode.unwrap_or(current.operation_mode),
        auto_yield: patch.auto_yield.unwrap_or(current.auto_yield),
        deadband_px: patch.deadband_px.unwrap_or(current.deadband_px),
    })
}

fn required_string(params: &Value, name: &str) -> Result<String, BridgeError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| BridgeError::InvalidParams(format!("missing string parameter '{name}'")))
}

fn number_param(params: &Value, name: &str) -> Result<f64, BridgeError> {
    params
        .get(name)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(|| BridgeError::InvalidParams(format!("missing numeric parameter '{name}'")))
}

fn optional_number(params: &Value, name: &str) -> Result<Option<f64>, BridgeError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| BridgeError::InvalidParams(format!("parameter '{name}' must be a number"))),
    }
}

fn optional_bool(params: &Value, name: &str, default: bool) -> Result<bool, BridgeError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| BridgeError::InvalidParams(format!("parameter '{name}' must be a boolean"))),
    }
}

fn optional_u64(params: &Value, name: &str) -> Result<Option<u64>, BridgeError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| BridgeError::InvalidParams(format!("parameter '{name}' must be a non-negative integer"))),
    }
}

fn int_param(params: &Value, name: &str) -> Result<i32, BridgeError> {
    let value = number_param(params, name)?.round();
    if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(BridgeError::InvalidParams(format!(
            "parameter '{name}' is out of range"
        )));
    }
    Ok(value as i32)
}

fn int_param_or(params: &Value, name: &str, default: i32) -> Result<i32, BridgeError> {
    match optional_number(params, name)? {
        Some(value) => {
            let rounded = value.round();
            if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
                return Err(BridgeError::InvalidParams(format!(
                    "parameter '{name}' is out of range"
                )));
            }
            Ok(rounded as i32)
        }
        None => Ok(default),
    }
}

fn parse_button(params: &Value) -> Result<MouseButton, BridgeError> {
    button_from_str(params.get("button").and_then(Value::as_str))
}

fn button_from_str(raw: Option<&str>) -> Result<MouseButton, BridgeError> {
    match raw.unwrap_or("left") {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => Err(BridgeError::InvalidParams(format!("unsupported mouse button: {other}"))),
    }
}

/// Mirrors integrations/kiki-cua/lib/win32-bridge.mjs parseKeyChordTokens.
fn parse_key_chord(raw: Option<&Value>) -> Result<Vec<String>, BridgeError> {
    let tokens: Vec<String> = match raw {
        Some(Value::Array(items)) => items
            .iter()
            .flat_map(|item| match item {
                Value::String(text) => text.split('+').map(|part| part.trim().to_owned()).collect::<Vec<_>>(),
                other => vec![other.to_string().trim().to_owned()],
            })
            .filter(|token| !token.is_empty())
            .collect(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed == "+" {
                vec!["PLUS".to_owned()]
            } else {
                trimmed
                    .split('+')
                    .map(|part| part.trim().to_owned())
                    .filter(|token| !token.is_empty())
                    .collect()
            }
        }
        _ => return Err(BridgeError::InvalidParams("missing key chord 'keys'".into())),
    };
    if tokens.is_empty() {
        return Err(BridgeError::InvalidParams("Key chord has no valid keys".into()));
    }
    Ok(tokens)
}

async fn kiki_list_monitors(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
) -> Result<Value, BridgeError> {
    // Native topology query only: zero captures and zero image encoding.
    let topology = backend.list_monitors().await?;
    sync_topology(session, topology.bounds, topology.topology_hash).await;
    let mut monitors: Vec<MonitorInfo> = topology.monitors.clone();
    monitors.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then(a.bounds.x.cmp(&b.bounds.x))
            .then(a.bounds.y.cmp(&b.bounds.y))
    });
    let list: Vec<Value> = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            let dpi = (monitor.scale_factor * 96.0).round() as i32;
            json!({
                "id": monitor.id,
                "index": index,
                "deviceName": monitor.id,
                "primary": monitor.primary,
                "bounds": monitor.bounds,
                "workArea": monitor.work_area.unwrap_or(monitor.bounds),
                "dpiX": dpi,
                "dpiY": dpi,
                "scaleFactor": monitor.scale_factor,
            })
        })
        .collect();
    let cursor = cursor_json_from_pointer(topology.pointer, topology.bounds)
        .unwrap_or_else(|| json!({"x": topology.bounds.x, "y": topology.bounds.y}));
    Ok(json!({
        "monitors": list,
        "virtualScreen": topology.bounds,
        "cursor": cursor,
        "selfElevated": false,
    }))
}

struct CaptureGeometry {
    origin_x: i32,
    origin_y: i32,
    target_w: u32,
    target_h: u32,
    has_crop: bool,
    view_x: i32,
    view_y: i32,
    view_w: u32,
    view_h: u32,
}

fn parse_capture_geometry(
    params: &Value,
    bounds: Rect,
    validate_bounds: Option<Rect>,
) -> Result<CaptureGeometry, BridgeError> {
    let origin_x = int_param_or(params, "originX", bounds.x)?;
    let origin_y = int_param_or(params, "originY", bounds.y)?;
    let target_w = int_param_or(params, "targetW", bounds.width as i32)?;
    let target_h = int_param_or(params, "targetH", bounds.height as i32)?;
    if target_w <= 0 || target_h <= 0 {
        return Err(BridgeError::InvalidParams(format!(
            "capture target size {target_w}x{target_h} must be positive"
        )));
    }
    let (target_w, target_h) = (target_w as u32, target_h as u32);
    let region = Rect {
        x: origin_x,
        y: origin_y,
        width: target_w,
        height: target_h,
    };
    if let Some(validate_bounds) = validate_bounds
        && !validate_bounds.contains_rect(region)
    {
        return Err(BridgeError::InvalidParams(format!(
            "capture target region {region:?} is outside display bounds {validate_bounds:?}"
        )));
    }

    let has_crop = optional_bool(params, "hasCrop", false)?;
    let (crop_x, crop_y, crop_w, crop_h) = if has_crop {
        (
            int_param_or(params, "cropX", 0)?,
            int_param_or(params, "cropY", 0)?,
            int_param_or(params, "cropW", 0)?,
            int_param_or(params, "cropH", 0)?,
        )
    } else {
        (0, 0, 0, 0)
    };
    let (view_x, view_y, view_w, view_h) = if has_crop {
        let vx = crop_x.clamp(0, target_w as i32 - 1);
        let vy = crop_y.clamp(0, target_h as i32 - 1);
        let vw = crop_w.clamp(1, target_w as i32 - vx);
        let vh = crop_h.clamp(1, target_h as i32 - vy);
        (vx, vy, vw as u32, vh as u32)
    } else {
        (0, 0, target_w, target_h)
    };
    Ok(CaptureGeometry {
        origin_x,
        origin_y,
        target_w,
        target_h,
        has_crop,
        view_x,
        view_y,
        view_w,
        view_h,
    })
}

fn capture_geometry_is_explicit(params: &Value) -> bool {
    ["originX", "originY", "targetW", "targetH"]
        .iter()
        .all(|key| params.get(*key).is_some_and(Value::is_number))
}

async fn kiki_capture(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    if let Some(hwnd) = params.get("hwnd").and_then(Value::as_str)
        && !hwnd.trim().is_empty()
    {
        return Err(BridgeError::Unsupported(
            "window-targeted capture requires WinIO window frames; pass an empty hwnd for displays".into(),
        ));
    }
    let overlay = params.get("overlay").and_then(Value::as_str).unwrap_or("none");
    match overlay {
        "none" | "grid" => {}
        "som" => {
            return Err(BridgeError::Unsupported(
                "som overlay is not supported by cua-kiki-bridge without a perception/a11y backend".into(),
            ));
        }
        other => {
            return Err(BridgeError::InvalidParams(format!(
                "unsupported capture overlay: {other}"
            )));
        }
    }
    let include_accessibility = optional_bool(params, "includeAccessibility", false)?;
    let monitor_id = params
        .get("monitorId")
        .or_else(|| params.get("monitor_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let source_observation_id = match params
        .get("sourceObservationId")
        .or_else(|| params.get("source_observation_id"))
    {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().filter(|id| *id > 0).ok_or_else(|| {
            BridgeError::InvalidParams("sourceObservationId must be a positive integer".into())
        })?),
    };
    let preview = optional_bool(params, "preview", false)?;
    if preview && source_observation_id.is_some() {
        return Err(BridgeError::InvalidParams(
            "preview capture cannot derive from sourceObservationId".into(),
        ));
    }

    let (media, a11y, mime_type) = resolve_capture_config(params)?;
    let image_format = media.format;

    if preview {
        if include_accessibility {
            let snapshot = backend.status().await?;
            if !snapshot.capabilities.observe_view {
                return Err(BridgeError::Unsupported(
                    "Resident daemon does not support observe_view; upgrade daemon".into(),
                ));
            }
        }
        // Preview frames use the passive driver path (never publish an execution
        // observation); non-preview captures go through `observe_view` and
        // advance the session's execution observation for later actions.
        let observation = backend
            .observe_preview(CaptureRequest {
                monitor_id: monitor_id.clone(),
                max_size: None,
            })
            .await?;
        cache_bounds(session, observation.bounds).await;
        let geometry = parse_capture_geometry(params, observation.bounds, Some(observation.bounds))?;
        let absolute_x = geometry.origin_x + geometry.view_x;
        let absolute_y = geometry.origin_y + geometry.view_y;
        let mut image = crop_frame(&observation, absolute_x, absolute_y, geometry.view_w, geometry.view_h)?;
        image = fit_inside(image, media.max_size(), media.resize_filter)?;
        if overlay == "grid" {
            draw_grid_overlay(&mut image);
        }
        let bytes = encode_capture_image(&image, image_format, &media)?;
        let (out_w, out_h) = image.dimensions();
        let pixel_hash = deskdive::frame::sampled_pixel_hash(&image);
        let byte_length = bytes.len();
        let encoded = STANDARD.encode(&bytes);
        let crop_bounds = if geometry.has_crop {
            json!({
                "x": geometry.view_x,
                "y": geometry.view_y,
                "width": geometry.view_w,
                "height": geometry.view_h,
            })
        } else {
            Value::Null
        };
        let cursor = cursor_json(&observation);
        let foreground = observation
            .active_window
            .as_ref()
            .map(window_json)
            .unwrap_or(Value::Null);
        let view_geometry = ViewGeometry {
            source_bounds: observation.bounds,
            roi: Rect {
                x: absolute_x,
                y: absolute_y,
                width: geometry.view_w,
                height: geometry.view_h,
            },
            image_width: out_w,
            image_height: out_h,
            content_rect: None,
        };
        return Ok(json!({
            "mimeType": mime_type,
            "pixelHash": pixel_hash,
            "imageBase64": encoded,
            "byteLength": byte_length,
            "imageSize": {"width": out_w, "height": out_h},
            "logicalSize": {"width": geometry.target_w, "height": geometry.target_h},
            "targetOrigin": {"x": geometry.origin_x, "y": geometry.origin_y},
            "cropBounds": crop_bounds,
            "geometry": view_geometry,
            "cursor": cursor,
            "foregroundWindow": foreground,
            "accessibility": [],
            "accessibilitySummary": Value::Null,
            "observationId": Value::Null,
            "derivedFromSource": false,
            "sameFrameZoomAvailable": false,
        }));
    }

    let snapshot = backend.status().await?;
    let capabilities = snapshot.capabilities;

    if capabilities.observe_view {
        let bounds = if capture_geometry_is_explicit(params) {
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }
        } else if let Some(wanted_monitor) = monitor_id.as_deref() {
            // Resolve monitor bounds from the lightweight topology query instead
            // of capturing the whole desktop through a hidden preview.
            let topology = backend.list_monitors().await?;
            sync_topology(session, topology.bounds, topology.topology_hash).await;
            let monitor = topology
                .monitors
                .iter()
                .find(|monitor| monitor.id == wanted_monitor)
                .or_else(|| {
                    topology
                        .monitors
                        .iter()
                        .find(|monitor| monitor.id.eq_ignore_ascii_case(wanted_monitor))
                })
                .ok_or_else(|| BridgeError::InvalidParams(format!("unknown monitor id: {wanted_monitor}")))?;
            monitor.bounds
        } else {
            ensure_bounds(backend, session).await?
        };
        let geometry = parse_capture_geometry(params, bounds, None)?;
        let view_roi = Rect {
            x: geometry.origin_x + geometry.view_x,
            y: geometry.origin_y + geometry.view_y,
            width: geometry.view_w,
            height: geometry.view_h,
        };
        let request = ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: monitor_id.clone(),
                max_size: media.max_size(),
            },
            source_id: source_observation_id,
            roi: Some(view_roi),
            format: image_format,
            quality: Some(media.jpeg_quality),
            include_accessibility,
            max_accessibility_nodes: include_accessibility.then_some(a11y.max_nodes),
            max_accessibility_depth: include_accessibility.then_some(a11y.max_depth),
            accessibility_text_cap_chars: include_accessibility.then_some(a11y.text_cap_chars),
            accessibility_timeout_ms: include_accessibility.then_some(a11y.timeout_ms),
            resize_filter: Some(media.resize_filter),
            png_compression: Some(media.png_compression),
            png_filter: Some(media.png_filter),
            jpeg_subsampling: Some(media.jpeg_subsampling),
        };
        let (meta, raw_bytes) = backend.observe_view(request).await?;
        let source_bounds = meta.geometry.source_bounds;
        if monitor_id.is_none() {
            // Keep the session topology baseline current for virtual-desktop
            // views so cached geometry invalidates on the exact same hash the
            // native display-topology query reports.
            let topology_hash = deskdive::frame::topology_hash(
                &meta.monitors,
                (source_bounds.width, source_bounds.height),
                (source_bounds.width, source_bounds.height),
            );
            sync_topology(session, source_bounds, topology_hash).await;
        }
        cache_observation_geometry(session, meta.observation_id, meta.geometry.clone()).await;

        // Lossless PNG views without a grid overlay carry the daemon's sampled
        // pixel digest for the exact delivered raster, so deliver the bytes
        // verbatim without decoding and re-hashing the PNG.
        let passthrough_hash = (overlay != "grid" && image_format == ImageFormat::Png)
            .then(|| meta.sampled_pixel_hash.clone())
            .flatten();
        let (bytes, out_w, out_h, pixel_hash) = match passthrough_hash {
            Some(hash) => (
                raw_bytes,
                meta.geometry.image_width,
                meta.geometry.image_height,
                hash,
            ),
            None => {
                let mut image = image::load_from_memory(&raw_bytes)
                    .map_err(|error| BridgeError::Control(format!("failed to decode observation view image: {error}")))?
                    .to_rgba8();
                let mut bytes = raw_bytes;
                if overlay == "grid" {
                    draw_grid_overlay(&mut image);
                    bytes = encode_capture_image(&image, image_format, &media)?;
                }
                let (out_w, out_h) = image.dimensions();
                let pixel_hash = deskdive::frame::sampled_pixel_hash(&image);
                (bytes, out_w, out_h, pixel_hash)
            }
        };
        let byte_length = bytes.len();
        let encoded = STANDARD.encode(&bytes);
        let crop_bounds = if geometry.has_crop {
            json!({
                "x": geometry.view_x,
                "y": geometry.view_y,
                "width": geometry.view_w,
                "height": geometry.view_h,
            })
        } else {
            Value::Null
        };
        let cursor = cursor_json_from_meta(&meta);
        let foreground = meta.active_window.as_ref().map(window_json).unwrap_or(Value::Null);
        let (accessibility_nodes, accessibility_summary) = match &meta.accessibility {
            Some(ax) => (serde_json::to_value(&ax.nodes)?, serde_json::to_value(ax)?),
            None => (json!([]), Value::Null),
        };
        let geometry_json = serde_json::to_value(&meta.geometry)?;
        return Ok(json!({
            "mimeType": mime_type,
            "pixelHash": pixel_hash,
            "imageBase64": encoded,
            "byteLength": byte_length,
            "imageSize": {"width": out_w, "height": out_h},
            "logicalSize": {"width": geometry.target_w, "height": geometry.target_h},
            "targetOrigin": {"x": geometry.origin_x, "y": geometry.origin_y},
            "cropBounds": crop_bounds,
            "geometry": geometry_json,
            "cursor": cursor,
            "foregroundWindow": foreground,
            "accessibility": accessibility_nodes,
            "accessibilitySummary": accessibility_summary,
            "observationId": meta.observation_id,
            "derivedFromSource": meta.derived_from_source,
            "sameFrameZoomAvailable": meta.same_frame_zoom_available,
        }));
    }

    if source_observation_id.is_some() || include_accessibility {
        return Err(BridgeError::Unsupported(
            "Resident daemon does not support observe_view; upgrade daemon".into(),
        ));
    }

    // Legacy v2 daemon fallback: ordinary capture through `observe` plus local
    // crop/resize/encode. Advanced observe_view features are rejected above.
    let observation = backend
        .observe(CaptureRequest {
            monitor_id: monitor_id.clone(),
            max_size: None,
        })
        .await?;
    cache_bounds(session, observation.bounds).await;
    let geometry = parse_capture_geometry(params, observation.bounds, Some(observation.bounds))?;
    let absolute_x = geometry.origin_x + geometry.view_x;
    let absolute_y = geometry.origin_y + geometry.view_y;
    let mut image = crop_frame(&observation, absolute_x, absolute_y, geometry.view_w, geometry.view_h)?;
    image = fit_inside(image, media.max_size(), media.resize_filter)?;
    if overlay == "grid" {
        draw_grid_overlay(&mut image);
    }
    let bytes = encode_capture_image(&image, image_format, &media)?;
    let (out_w, out_h) = image.dimensions();
    let pixel_hash = deskdive::frame::sampled_pixel_hash(&image);
    let byte_length = bytes.len();
    let encoded = STANDARD.encode(&bytes);
    let crop_bounds = if geometry.has_crop {
        json!({
            "x": geometry.view_x,
            "y": geometry.view_y,
            "width": geometry.view_w,
            "height": geometry.view_h,
        })
    } else {
        Value::Null
    };
    let view_geometry = ViewGeometry {
        source_bounds: observation.bounds,
        roi: Rect {
            x: absolute_x,
            y: absolute_y,
            width: geometry.view_w,
            height: geometry.view_h,
        },
        image_width: out_w,
        image_height: out_h,
        content_rect: None,
    };
    cache_observation_geometry(session, observation.observation_id, view_geometry.clone()).await;
    let cursor = cursor_json(&observation);
    let foreground = observation
        .active_window
        .as_ref()
        .map(window_json)
        .unwrap_or(Value::Null);
    Ok(json!({
        "mimeType": mime_type,
        "pixelHash": pixel_hash,
        "imageBase64": encoded,
        "byteLength": byte_length,
        "imageSize": {"width": out_w, "height": out_h},
        "logicalSize": {"width": geometry.target_w, "height": geometry.target_h},
        "targetOrigin": {"x": geometry.origin_x, "y": geometry.origin_y},
        "cropBounds": crop_bounds,
        "geometry": view_geometry,
        "cursor": cursor,
        "foregroundWindow": foreground,
        "accessibility": [],
        "accessibilitySummary": Value::Null,
        "observationId": observation.observation_id,
        "derivedFromSource": false,
        "sameFrameZoomAvailable": false,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchCoordinateMode {
    Normalized1000,
    Normalized01,
    TargetPixels,
    ImagePixels,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum BatchStepParam {
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        count: Option<f64>,
        #[serde(default)]
        modifiers: Option<Vec<Value>>,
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
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
        #[serde(default)]
        button: Option<String>,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: Option<f64>,
        #[serde(default)]
        delta_y: Option<f64>,
    },
    Key {
        #[serde(default)]
        keys: Option<Value>,
        #[serde(default)]
        key: Option<Value>,
        #[serde(default)]
        chord: Option<Vec<String>>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    Type {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        mode: Option<String>,
    },
    Wait {
        #[serde(default)]
        duration_ms: Option<f64>,
    },
    ReleaseAll,
}

fn batch_int(value: f64, field: &str) -> Result<i32, BridgeError> {
    if !value.is_finite() {
        return Err(BridgeError::InvalidParams(format!(
            "batch step '{field}' must be a finite number"
        )));
    }
    let rounded = value.round();
    if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return Err(BridgeError::InvalidParams(format!(
            "batch step '{field}' is out of range"
        )));
    }
    Ok(rounded as i32)
}

fn batch_coord_point(
    mapper: &CoordMapper,
    mode: BatchCoordinateMode,
    x: f64,
    y: f64,
    x_field: &str,
    y_field: &str,
) -> Result<Target, BridgeError> {
    if !x.is_finite() {
        return Err(BridgeError::InvalidParams(format!(
            "batch step '{x_field}' must be a finite number"
        )));
    }
    if !y.is_finite() {
        return Err(BridgeError::InvalidParams(format!(
            "batch step '{y_field}' must be a finite number"
        )));
    }
    let point = match mode {
        BatchCoordinateMode::Normalized1000 => mapper.norm1000_to_source_norm(x, y)?,
        BatchCoordinateMode::Normalized01 => mapper.unit_to_source_norm(x, y)?,
        BatchCoordinateMode::TargetPixels => {
            let px = batch_int(x, x_field)?;
            let py = batch_int(y, y_field)?;
            mapper.target_pixel_to_source_norm(px, py)?
        }
        BatchCoordinateMode::ImagePixels => mapper.image_pixel_to_source_norm(x, y)?,
    };
    Ok(Target::Point(point))
}

fn batch_step_to_action(
    mapper: &CoordMapper,
    mode: BatchCoordinateMode,
    step: BatchStepParam,
) -> Result<CoreAction, BridgeError> {
    match step {
        BatchStepParam::Click {
            x,
            y,
            button,
            count,
            modifiers,
        } => {
            if modifiers.as_ref().is_some_and(|items| !items.is_empty()) {
                return Err(BridgeError::Unsupported(
                    "mouseClick modifiers cannot be expressed by CoreAction v2; send keyChord separately".into(),
                ));
            }
            let count = match count {
                None => 1,
                Some(value) => {
                    let rounded = value.round();
                    if !value.is_finite() || !(1.0..=255.0).contains(&rounded) {
                        return Err(BridgeError::InvalidParams(
                            "click count must be between 1 and 255".into(),
                        ));
                    }
                    rounded as u8
                }
            };
            Ok(CoreAction::Click {
                target: batch_coord_point(mapper, mode, x, y, "x", "y")?,
                button: button_from_str(button.as_deref())?,
                count,
            })
        }
        BatchStepParam::Move { x, y } => Ok(CoreAction::Move {
            target: batch_coord_point(mapper, mode, x, y, "x", "y")?,
        }),
        BatchStepParam::MouseDown { x, y, button } => {
            let target = match (x, y) {
                (None, None) => None,
                (Some(x), Some(y)) => Some(batch_coord_point(mapper, mode, x, y, "x", "y")?),
                _ => {
                    return Err(BridgeError::InvalidParams(
                        "mouse_down requires both x and y or neither".into(),
                    ));
                }
            };
            Ok(CoreAction::MouseDown {
                target,
                button: button_from_str(button.as_deref())?,
            })
        }
        BatchStepParam::MouseUp { x, y, button } => {
            let target = match (x, y) {
                (None, None) => None,
                (Some(x), Some(y)) => Some(batch_coord_point(mapper, mode, x, y, "x", "y")?),
                _ => {
                    return Err(BridgeError::InvalidParams(
                        "mouse_up requires both x and y or neither".into(),
                    ));
                }
            };
            Ok(CoreAction::MouseUp {
                target,
                button: button_from_str(button.as_deref())?,
            })
        }
        BatchStepParam::Drag {
            start_x,
            start_y,
            end_x,
            end_y,
            button,
        } => {
            if button_from_str(button.as_deref())? != MouseButton::Left {
                return Err(BridgeError::Unsupported(
                    "mouseDrag only supports the left button in CoreAction v2".into(),
                ));
            }
            Ok(CoreAction::Drag {
                from: batch_coord_point(mapper, mode, start_x, start_y, "startX", "startY")?,
                to: batch_coord_point(mapper, mode, end_x, end_y, "endX", "endY")?,
            })
        }
        BatchStepParam::Scroll { x, y, delta_x, delta_y } => {
            let delta_x = delta_x.unwrap_or(0.0);
            let delta_y = delta_y.unwrap_or(0.0);
            if !delta_x.is_finite() || !delta_y.is_finite() {
                return Err(BridgeError::InvalidParams(
                    "mouseScroll delta must be finite".into(),
                ));
            }
            if delta_x.abs() > 0.001 {
                return Err(BridgeError::Unsupported(
                    "horizontal mouseScroll cannot be expressed by CoreAction::Scroll (single axis)".into(),
                ));
            }
            if delta_y.abs() <= 0.001 {
                return Err(BridgeError::InvalidParams(
                    "mouseScroll requires a non-zero deltaY".into(),
                ));
            }
            let mut notches = (-delta_y).round();
            if notches == 0.0 {
                notches = if delta_y > 0.0 { -1.0 } else { 1.0 };
            }
            if notches < f64::from(i32::MIN) || notches > f64::from(i32::MAX) {
                return Err(BridgeError::InvalidParams("mouseScroll deltaY is out of range".into()));
            }
            Ok(CoreAction::Scroll {
                target: batch_coord_point(mapper, mode, x, y, "x", "y")?,
                delta: notches as i32,
            })
        }
        BatchStepParam::Key { keys, key, chord } => {
            let chord = if let Some(chord) = chord {
                if chord.is_empty() || chord.iter().any(|token| token.trim().is_empty()) {
                    return Err(BridgeError::InvalidParams("Key chord has no valid keys".into()));
                }
                chord
            } else if let Some(raw) = keys.as_ref().or(key.as_ref()) {
                parse_key_chord(Some(raw))?
            } else {
                return Err(BridgeError::InvalidParams("missing key chord 'keys'".into()));
            };
            Ok(CoreAction::Key { chord })
        }
        BatchStepParam::KeyDown { key } => {
            if key.trim().is_empty() {
                return Err(BridgeError::InvalidParams("Key must be non-empty".into()));
            }
            Ok(CoreAction::KeyDown { key })
        }
        BatchStepParam::KeyUp { key } => {
            if key.trim().is_empty() {
                return Err(BridgeError::InvalidParams("Key must be non-empty".into()));
            }
            Ok(CoreAction::KeyUp { key })
        }
        BatchStepParam::Type { text, mode } => {
            let text = text.unwrap_or_default();
            let mode = mode.unwrap_or_else(|| "auto".into());
            if mode.eq_ignore_ascii_case("clipboard") {
                return Err(BridgeError::Unsupported(
                    "typeText mode=clipboard requires WinIO clipboard support".into(),
                ));
            }
            if !mode.is_empty() && !matches!(mode.to_ascii_lowercase().as_str(), "auto" | "unicode") {
                return Err(BridgeError::InvalidParams(format!("unsupported typeText mode: {mode}")));
            }
            Ok(CoreAction::Text(text))
        }
        BatchStepParam::Wait { duration_ms } => {
            let raw = duration_ms.unwrap_or(250.0);
            if !raw.is_finite() || !(0.0..=10_000.0).contains(&raw) {
                return Err(BridgeError::InvalidParams(
                    "wait durationMs must be between 0 and 10000".into(),
                ));
            }
            Ok(CoreAction::WaitMs(raw.round() as u64))
        }
        BatchStepParam::ReleaseAll => Ok(CoreAction::ReleaseAll),
    }
}

fn batch_executed_count(receipt: &BatchReceipt) -> usize {
    receipt
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.outcome,
                StepOutcome::Executed | StepOutcome::Planned | StepOutcome::AppliedUnverified
            )
        })
        .count()
}

fn batch_receipt_json(receipt: BatchReceipt) -> Value {
    let executed = batch_executed_count(&receipt);
    json!({
        "ok": true,
        "sourceObservationId": receipt.source_observation_id,
        "items": receipt.items,
        "cleanup": receipt.cleanup,
        "held": receipt.held,
        "executed": executed,
    })
}

async fn kiki_execute_batch(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    let human_panel = ensure_write_allowed(backend, session, params).await?;
    if human_panel {
        return Err(BridgeError::Unsupported(
            "human panel channel accepts single desktop input actions only".into(),
        ));
    }
    let snapshot = backend.status().await?;
    if !snapshot.capabilities.desktop_batch {
        return Err(BridgeError::Unsupported(
            "Resident daemon does not support desktop_batch; upgrade daemon".into(),
        ));
    }
    let raw_steps = params
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| BridgeError::InvalidParams("executeBatch requires a non-empty steps array".into()))?;
    if raw_steps.is_empty() {
        return Err(BridgeError::InvalidParams(
            "executeBatch requires a non-empty steps array".into(),
        ));
    }
    if raw_steps.len() > MAX_BATCH_STEPS {
        return Err(BridgeError::InvalidParams(format!(
            "executeBatch accepts at most {MAX_BATCH_STEPS} steps"
        )));
    }
    let source_observation_id = params
        .get("sourceObservationId")
        .or_else(|| params.get("source_observation_id"))
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            BridgeError::InvalidParams("executeBatch requires sourceObservationId from a prior capture".into())
        })?;
    let coordinate_mode = match params
        .get("coordinateMode")
        .and_then(Value::as_str)
        .unwrap_or("normalized_1000")
    {
        "normalized_1000" => BatchCoordinateMode::Normalized1000,
        "normalized_01" => BatchCoordinateMode::Normalized01,
        "target_pixels" => BatchCoordinateMode::TargetPixels,
        "image_pixels" => BatchCoordinateMode::ImagePixels,
        other => {
            return Err(BridgeError::InvalidParams(format!(
                "unsupported executeBatch coordinateMode: {other}"
            )));
        }
    };
    let zoom_relative = optional_bool(params, "zoomRelative", false)?;
    let provided_geometry = match params.get("viewGeometry") {
        None | Some(Value::Null) => None,
        Some(value) => Some(serde_json::from_value::<ViewGeometry>(value.clone()).map_err(|error| {
            BridgeError::InvalidParams(format!("invalid viewGeometry: {error}"))
        })?),
    };
    let cached_geometry = lookup_observation_geometry(session, source_observation_id).await;
    let geometry = match (provided_geometry, cached_geometry) {
        (Some(provided), Some(cached)) => {
            if provided.source_bounds != cached.source_bounds {
                return Err(BridgeError::InvalidParams(format!(
                    "viewGeometry source_bounds does not match sourceObservationId {source_observation_id}"
                )));
            }
            provided
        }
        (Some(provided), None) => provided,
        (None, Some(cached)) => cached,
        (None, None) => {
            return Err(BridgeError::StaleBinding(format!(
                "unknown observation geometry for sourceObservationId {source_observation_id}"
            )));
        }
    };
    // Validate the delivered view geometry with the contract mapper before use.
    geometry.mapper()?;
    let is_zoomed = geometry.roi != geometry.source_bounds;
    if zoom_relative && !is_zoomed {
        return Err(BridgeError::InvalidParams(
            "zoomRelative=true requires a prior zoomed cua_observe".into(),
        ));
    }
    let (active_roi, image_size, content_rect) = if zoom_relative {
        (
            geometry.roi,
            (geometry.image_width, geometry.image_height),
            geometry.content_rect,
        )
    } else if is_zoomed {
        (
            geometry.source_bounds,
            (geometry.source_bounds.width, geometry.source_bounds.height),
            None,
        )
    } else {
        (
            geometry.source_bounds,
            (geometry.image_width, geometry.image_height),
            geometry.content_rect,
        )
    };
    let mapper = CoordMapper::new(geometry.source_bounds, active_roi, image_size, content_rect)?;
    let mut actions = Vec::with_capacity(raw_steps.len());
    for (index, raw_step) in raw_steps.iter().enumerate() {
        let step: BatchStepParam = serde_json::from_value(raw_step.clone())
            .map_err(|error| BridgeError::InvalidParams(format!("invalid batch step {index}: {error}")))?;
        actions.push(batch_step_to_action(&mapper, coordinate_mode, step)?);
    }
    let outcome = submit_kiki_action(
        backend,
        session,
        CoreAction::Batch { steps: actions },
        params,
        Some(source_observation_id),
    )
    .await?;
    match outcome {
        SubmitOutcome::Batch { receipt } => Ok(batch_receipt_json(receipt)),
        other => Err(BridgeError::ProtocolMismatch(format!(
            "unexpected executeBatch outcome: {other:?}"
        ))),
    }
}

async fn kiki_mouse_click(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    let human_panel = ensure_write_allowed(backend, session, params).await?;
    let bounds = ensure_bounds(backend, session).await?;
    let (x, y) = (int_param(params, "screenX")?, int_param(params, "screenY")?);
    let button = parse_button(params)?;
    let count = match optional_number(params, "count")? {
        None => 1,
        Some(value) => {
            let rounded = value.round();
            if !(1.0..=255.0).contains(&rounded) {
                return Err(BridgeError::InvalidParams(
                    "click count must be between 1 and 255".into(),
                ));
            }
            rounded as u8
        }
    };
    let modifiers_empty = match params.get("modifiers") {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        _ => false,
    };
    if !modifiers_empty {
        return Err(BridgeError::Unsupported(
            "mouseClick modifiers cannot be expressed by CoreAction v2; send keyChord separately".into(),
        ));
    }
    let target = Target::Point(NormPoint::from_pixel(bounds, x, y)?);
    let action = CoreAction::Click { target, button, count };
    if human_panel {
        backend.submit_human_panel_action(action).await?;
        return Ok(json!({
            "ok": true,
            "blocked": false,
            "humanPanel": true,
            "requestedPoint": {"x": x, "y": y},
        }));
    }
    let outcome = submit_kiki_action(backend, session, action, params, None).await?;
    Ok(json!({
        "ok": true,
        "blocked": false,
        "requestedPoint": {"x": x, "y": y},
        "outcome": outcome,
    }))
}

async fn kiki_mouse_drag(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    let human_panel = ensure_write_allowed(backend, session, params).await?;
    let bounds = ensure_bounds(backend, session).await?;
    let button = parse_button(params)?;
    if button != MouseButton::Left {
        return Err(BridgeError::Unsupported(
            "mouseDrag only supports the left button in CoreAction v2".into(),
        ));
    }
    let (start_x, start_y) = (int_param(params, "startX")?, int_param(params, "startY")?);
    let (end_x, end_y) = (int_param(params, "endX")?, int_param(params, "endY")?);
    let from = Target::Point(NormPoint::from_pixel(bounds, start_x, start_y)?);
    let to = Target::Point(NormPoint::from_pixel(bounds, end_x, end_y)?);
    let action = CoreAction::Drag { from, to };
    if human_panel {
        backend.submit_human_panel_action(action).await?;
        return Ok(json!({
            "ok": true,
            "blocked": false,
            "humanPanel": true,
            "requestedStart": {"x": start_x, "y": start_y},
            "requestedEnd": {"x": end_x, "y": end_y},
        }));
    }
    let outcome = submit_kiki_action(backend, session, action, params, None).await?;
    Ok(json!({
        "ok": true,
        "blocked": false,
        "requestedStart": {"x": start_x, "y": start_y},
        "requestedEnd": {"x": end_x, "y": end_y},
        "outcome": outcome,
    }))
}

async fn kiki_mouse_scroll(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    let human_panel = ensure_write_allowed(backend, session, params).await?;
    let bounds = ensure_bounds(backend, session).await?;
    let (x, y) = (int_param(params, "screenX")?, int_param(params, "screenY")?);
    let delta_x = optional_number(params, "deltaX")?.unwrap_or(0.0);
    let delta_y = optional_number(params, "deltaY")?.unwrap_or(0.0);
    if delta_x.abs() > 0.001 {
        return Err(BridgeError::Unsupported(
            "horizontal mouseScroll cannot be expressed by CoreAction::Scroll (single axis)".into(),
        ));
    }
    if delta_y.abs() <= 0.001 {
        return Err(BridgeError::InvalidParams(
            "mouseScroll requires a non-zero deltaY".into(),
        ));
    }
    // Kiki deltaY is wheel notches (positive = down); Primitive::Scroll delta
    // counts notches with win32 wheel sign (positive = up).
    let mut notches = (-delta_y).round();
    if notches == 0.0 {
        notches = if delta_y > 0.0 { -1.0 } else { 1.0 };
    }
    if notches < f64::from(i32::MIN) || notches > f64::from(i32::MAX) {
        return Err(BridgeError::InvalidParams("mouseScroll deltaY is out of range".into()));
    }
    let target = Target::Point(NormPoint::from_pixel(bounds, x, y)?);
    let action = CoreAction::Scroll {
        target,
        delta: notches as i32,
    };
    if human_panel {
        backend.submit_human_panel_action(action).await?;
        return Ok(json!({
            "ok": true,
            "blocked": false,
            "humanPanel": true,
            "requestedPoint": {"x": x, "y": y},
        }));
    }
    let outcome = submit_kiki_action(backend, session, action, params, None).await?;
    Ok(json!({
        "ok": true,
        "blocked": false,
        "requestedPoint": {"x": x, "y": y},
        "outcome": outcome,
    }))
}

async fn kiki_type_text(
    backend: &dyn BridgeBackend,
    session: &tokio::sync::Mutex<KikiSession>,
    params: &Value,
) -> Result<Value, BridgeError> {
    let human_panel = ensure_write_allowed(backend, session, params).await?;
    let text = required_string(params, "text")?;
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("auto");
    if mode.eq_ignore_ascii_case("clipboard") {
        return Err(BridgeError::Unsupported(
            "typeText mode=clipboard requires WinIO clipboard support".into(),
        ));
    }
    if !mode.is_empty() && !matches!(mode.to_ascii_lowercase().as_str(), "auto" | "unicode") {
        return Err(BridgeError::InvalidParams(format!("unsupported typeText mode: {mode}")));
    }
    let submit = optional_bool(params, "submit", false)?;
    if human_panel {
        backend
            .submit_human_panel_action(CoreAction::Text(text))
            .await?;
        if submit {
            backend
                .submit_human_panel_action(CoreAction::Key {
                    chord: vec!["Enter".to_owned()],
                })
                .await?;
        }
        return Ok(json!({"ok": true, "blocked": false, "humanPanel": true}));
    }
    let outcome = submit_kiki_action(backend, session, CoreAction::Text(text), params, None).await?;
    if submit {
        let enter = submit_kiki_action(
            backend,
            session,
            CoreAction::Key {
                chord: vec!["Enter".to_owned()],
            },
            params,
            None,
        )
        .await?;
        return Ok(json!({"ok": true, "blocked": false, "outcome": enter}));
    }
    Ok(json!({"ok": true, "blocked": false, "outcome": outcome}))
}

// ---------------------------------------------------------------------------
// Keyless stdio MCP mode over the model-free backend
// ---------------------------------------------------------------------------

const MCP_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const MCP_DEFAULT_PROTOCOL: &str = "2025-11-25";

enum McpPacket {
    Request(Value),
    Response(Value),
}

impl McpPacket {
    fn calls(&self, tool: &str) -> bool {
        matches!(self, Self::Request(value)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }

    fn is_valid_notification(&self) -> bool {
        matches!(self, Self::Request(value)
            if value["jsonrpc"] == "2.0"
                && value.get("id").is_none()
                && value.get("method").and_then(Value::as_str).is_some())
    }

    fn request_id(&self) -> Option<Value> {
        match self {
            Self::Request(value) => value
                .get("id")
                .filter(|id| id.is_string() || id.is_i64() || id.is_u64())
                .cloned(),
            Self::Response(_) => None,
        }
    }

    /// `Some(None)` for a cancel notification without `requestId`, `Some(Some(id))`
    /// when it names a request, and `None` for every other packet.
    fn cancelled_target(&self) -> Option<Option<Value>> {
        match self {
            Self::Request(value) if value["method"] == "notifications/cancelled" && value.get("id").is_none() => {
                let target = value
                    .get("params")
                    .and_then(|params| params.get("requestId").or_else(|| params.get("request_id")))
                    .cloned();
                Some(target)
            }
            _ => None,
        }
    }
}

enum McpPreempt {
    Cancelled,
    Stop { reply: Option<Value> },
}

enum McpIngested {
    Continue,
    Preempted(McpPreempt),
}

enum McpQueued {
    Pending(McpPacket),
    Ready(Value),
}

struct McpSentView {
    id: u64,
}

fn decode_mcp(line: &mut Vec<u8>) -> McpPacket {
    let parsed = serde_json::from_slice(line);
    line.clear();
    match parsed {
        Ok(value) => McpPacket::Request(value),
        Err(_) => McpPacket::Response(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": plain_error(-32700, "Parse error"),
        })),
    }
}

/// Serve the keyless MCP stdio protocol with the same non-blocking 32-entry
/// queue and out-of-band `session_stop` rules as src/mcp/scheduler.rs.
pub async fn serve_mcp(
    backend: Arc<dyn BridgeBackend>,
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<(), ProtocolError> {
    let mut line = Vec::new();
    let mut last_view: Option<McpSentView> = None;
    let mut queue: VecDeque<McpQueued> = VecDeque::new();
    let mut eof = false;
    loop {
        let next = match queue.pop_front() {
            Some(McpQueued::Ready(value)) => {
                write_line(&mut writer, &value).await?;
                continue;
            }
            Some(McpQueued::Pending(packet)) => packet,
            None if eof => break,
            None => {
                if reader.read_until(b'\n', &mut line).await? == 0 {
                    break;
                }
                let packet = decode_mcp(&mut line);
                if let Some(target) = packet.cancelled_target() {
                    // Without an active request only a global cancellation (no
                    // requestId) targets the owner; a named cancellation of an
                    // unknown/queued id is ignored here.
                    if target.is_none() {
                        if let Err(error) = backend.stop().await {
                            tracing::warn!(%error, "out-of-band cancel stop failed");
                        }
                    }
                    continue;
                }
                packet
            }
        };
        let active_id = next.request_id();
        let active_is_observe = next.calls("desktop_observe");
        let active = mcp_frame(backend.as_ref(), next, &mut last_view);
        tokio::pin!(active);
        let preempted = loop {
            tokio::select! {
                biased;
                response = &mut active => {
                    if let Some(response) = response {
                        write_line(&mut writer, &response).await?;
                    }
                    break None;
                }
                read = reader.read_until(b'\n', &mut line), if !eof => {
                    if read? == 0 {
                        eof = true;
                        continue;
                    }
                    let packet = decode_mcp(&mut line);
                    match mcp_ingest(
                        backend.as_ref(),
                        packet,
                        &active_id,
                        active_is_observe,
                        &mut queue,
                        &mut writer,
                    )
                    .await?
                    {
                        McpIngested::Continue => {}
                        McpIngested::Preempted(preempt) => break Some(preempt),
                    }
                }
            }
        };
        // The active future is dropped at the end of its scope: a cancelled or
        // preempted capture never finishes encoding or reaches stdout.
        if let Some(preempt) = preempted {
            let state = match backend.status().await {
                Ok(snapshot) => snapshot.session.state,
                Err(error) => {
                    tracing::warn!(%error, "status after out-of-band stop failed");
                    SessionState::Terminated
                }
            };
            if let Some(id) = active_id {
                // Minimal blocked error only; strictly zero image bytes.
                write_line(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": blocked_mcp_error(state),
                    }),
                )
                .await?;
            }
            if let McpPreempt::Stop { reply } = preempt
                && let Some(reply) = reply
            {
                queue.push_back(McpQueued::Ready(reply));
            }
            tracing::debug!(active_is_observe, "dropped preempted MCP request");
        }
    }
    Ok(())
}

fn cancelled_mcp_error() -> Value {
    json!({
        "code": -32001,
        "message": "Request cancelled before execution",
        "data": {"state": "cancelled"},
    })
}

fn cancel_queued_mcp(queue: &mut VecDeque<McpQueued>, target_id: &Value) {
    for item in queue.iter_mut() {
        if let McpQueued::Pending(packet) = item
            && packet.request_id().as_ref() == Some(target_id)
        {
            *item = McpQueued::Ready(json!({
                "jsonrpc": "2.0",
                "id": target_id,
                "error": cancelled_mcp_error(),
            }));
        }
    }
}

async fn mcp_ingest(
    backend: &dyn BridgeBackend,
    packet: McpPacket,
    active_id: &Option<Value>,
    active_is_observe: bool,
    queue: &mut VecDeque<McpQueued>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<McpIngested, ProtocolError> {
    if let Some(target) = packet.cancelled_target() {
        match target {
            // A global cancel (or one naming the active request) stops the
            // owner and preempts the in-flight request immediately.
            None => {
                if let Err(error) = backend.stop().await {
                    tracing::warn!(%error, "out-of-band cancel stop failed");
                }
                return Ok(McpIngested::Preempted(McpPreempt::Cancelled));
            }
            Some(target_id) if active_id.as_ref() == Some(&target_id) => {
                if let Err(error) = backend.stop().await {
                    tracing::warn!(%error, "out-of-band cancel stop failed");
                }
                return Ok(McpIngested::Preempted(McpPreempt::Cancelled));
            }
            // A named cancel for a queued request replaces its slot in place
            // with a minimal error: zero capture, zero image, FIFO preserved,
            // and the innocent active request keeps running.
            Some(target_id) => {
                cancel_queued_mcp(queue, &target_id);
                return Ok(McpIngested::Continue);
            }
        }
    }
    if packet.calls("session_stop") {
        // The model-free core handles an in-flight Observe inline, so its
        // control lane (including Status) is unavailable until the capture
        // stops. An active observation only started in a non-blocked state,
        // so stop first instead of deadlocking on a status round trip.
        let already_locked = if active_is_observe {
            false
        } else {
            let snapshot = backend.status().await?;
            matches!(
                snapshot.session.state,
                SessionState::Paused | SessionState::Terminated | SessionState::Editing
            )
        };
        if !already_locked {
            // Out-of-band stop runs immediately; its reply keeps FIFO order
            // behind work that was already queued.
            let reply = mcp_frame(backend, packet, &mut None).await;
            return Ok(McpIngested::Preempted(McpPreempt::Stop { reply }));
        }
    }
    if packet.is_valid_notification() {
        // Notifications carry no id and never run fire-and-forget mutations.
        return Ok(McpIngested::Continue);
    }
    let has_id = matches!(&packet, McpPacket::Request(value) if value.get("id").is_some())
        || matches!(&packet, McpPacket::Response(_));
    if !has_id {
        // Structurally invalid requests still get a serialized error reply.
        if let Some(reply) = mcp_frame(backend, packet, &mut None).await {
            write_line(writer, &reply).await?;
        }
        return Ok(McpIngested::Continue);
    }
    let pending = queue
        .iter()
        .filter(|item| matches!(item, McpQueued::Pending(_)))
        .count();
    if pending >= MAX_ORDINARY_QUEUE {
        // Never block stdin: reject at once so the next session_stop is read.
        let id = match &packet {
            McpPacket::Request(value) => value.get("id").cloned().unwrap_or(Value::Null),
            McpPacket::Response(value) => value.get("id").cloned().unwrap_or(Value::Null),
        };
        write_line(writer, &overload_response(id)).await?;
        return Ok(McpIngested::Continue);
    }
    queue.push_back(McpQueued::Pending(packet));
    Ok(McpIngested::Continue)
}

async fn mcp_frame(backend: &dyn BridgeBackend, packet: McpPacket, last: &mut Option<McpSentView>) -> Option<Value> {
    let request = match packet {
        McpPacket::Request(request) => request,
        McpPacket::Response(response) => return Some(response),
    };
    let id = request.get("id");
    let method = request.get("method").and_then(Value::as_str);
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
    {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": plain_error(-32600, "Invalid Request"),
        }));
    }
    let id = id?;
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = match mcp_dispatch(backend, method?, params, last).await {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    };
    Some(response)
}

async fn mcp_dispatch(
    backend: &dyn BridgeBackend,
    method: &str,
    params: Value,
    last: &mut Option<McpSentView>,
) -> Result<Value, Value> {
    if !params.is_object() {
        return Err(plain_error(-32602, "Invalid params"));
    }
    match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|value| MCP_PROTOCOL_VERSIONS.contains(value))
                .unwrap_or(MCP_DEFAULT_PROTOCOL);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": BRIDGE_NAME, "version": BRIDGE_VERSION},
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": mcp_tools()})),
        "tools/call" => mcp_call(backend, params, last).await,
        _ => Err(plain_error(-32601, "Method not found")),
    }
}

fn positive_integer() -> Value {
    json!({"type": "integer", "minimum": 1})
}

fn empty_schema() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn mcp_tools() -> Value {
    let text = json!({"type": "string"});
    let number = json!({"type": "integer", "minimum": 0});
    let point = json!({
        "type": "object", "required": ["x", "y"],
        "properties": {
            "x": {"type": "number", "minimum": 0, "maximum": 1},
            "y": {"type": "number", "minimum": 0, "maximum": 1},
        },
    });
    let target = json!({
        "type": "object", "minProperties": 1, "maxProperties": 1, "additionalProperties": false,
        "properties": {"point": point, "query": text},
    });
    let rect = json!({
        "type": "object", "required": ["x", "y", "width", "height"],
        "properties": {
            "x": {"type": "integer"}, "y": {"type": "integer"},
            "width": positive_integer(), "height": positive_integer(),
        },
    });
    let envelope = json!({
        "type": "object",
        "required": ["session_id", "generation_id", "seq", "command_id", "scene_revision"],
        "properties": {
            "session_id": text, "generation_id": number, "seq": number, "command_id": text,
            "observation_id": {"type": ["integer", "null"]}, "scene_revision": number,
        },
    });
    let action = json!({
        "type": "object",
        "description": "Exactly one action key. The model-free bridge accepts text, key, click, move, drag, scroll, inspect and wait.",
        "minProperties": 1,
        "maxProperties": 1,
        "additionalProperties": false,
        "properties": {
            "text": {"type": "string"},
            "key": {
                "type": "object", "required": ["chord"],
                "properties": {"chord": {"type": "array", "items": text, "minItems": 1}},
            },
            "click": {
                "type": "object", "required": ["target", "button", "count"],
                "properties": {
                    "target": target, "button": {"type": "string", "enum": ["left", "right", "middle"]},
                    "count": {"type": "integer", "minimum": 1, "maximum": 255},
                },
            },
            "move": {"type": "object", "required": ["target"], "properties": {"target": target}},
            "drag": {"type": "object", "required": ["from", "to"], "properties": {"from": target, "to": target}},
            "scroll": {"type": "object", "required": ["target", "delta"], "properties": {"target": target, "delta": {"type": "integer"}}},
            "inspect": {"type": "object", "properties": {"target": target}},
            "wait": {"type": "object", "required": ["secs", "nanos"], "properties": {"secs": number, "nanos": number}},
        },
    });
    let update = json!({
        "type": "object", "minProperties": 1, "maxProperties": 1, "additionalProperties": false,
        "properties": {"ready": action},
    });
    json!([
        {
            "name": "desktop_observe",
            "description": "Capture a HUD-free JPEG through the model-free backend. Optional roi crops virtual desktop pixels before max_size scaling. Keep using full source bounds for normalized desktop_act points.",
            "inputSchema": {
                "type": "object", "additionalProperties": false,
                "properties": {
                    "monitor_id": {"type": "string", "minLength": 1},
                    "max_size": {"type": "array", "items": positive_integer(), "minItems": 2, "maxItems": 2},
                    "roi": rect,
                },
            },
        },
        {
            "name": "desktop_act",
            "description": "Submit one action or update with the observed envelope. Guide blocks desktop input. StepConfirm waits for the local user to approve the action. Other modes run it without asking.",
            "inputSchema": {
                "type": "object", "additionalProperties": false,
                "properties": {"envelope": envelope, "action": action, "update": update},
            },
        },
        {"name": "session_status", "description": "Read the current session state and revision counters.", "inputSchema": empty_schema()},
        {"name": "session_resume", "description": "Check whether local control has resumed. This read-only check cannot clear a pause, stop, edit or pending review.", "inputSchema": empty_schema()},
        {"name": "session_stop", "description": "Stop automation, release held input and flush audio.", "inputSchema": empty_schema()},
    ])
}

fn tool_result(data: Value, failed: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": data.to_string()}],
        "structuredContent": data,
        "isError": failed,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserveArgs {
    #[serde(default)]
    monitor_id: Option<String>,
    #[serde(default)]
    max_size: Option<(u32, u32)>,
    #[serde(default)]
    roi: Option<Rect>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActArgs {
    #[serde(default)]
    envelope: Option<Envelope>,
    #[serde(default)]
    action: Option<ActionArgs>,
    #[serde(default)]
    update: Option<UpdateArgs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArgs {
    #[serde(default)]
    ready: Option<ActionArgs>,
    #[serde(default)]
    semantic_action: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionArgs {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    key: Option<KeyArgs>,
    #[serde(default)]
    click: Option<ClickArgs>,
    #[serde(default)]
    r#move: Option<MoveArgs>,
    #[serde(default)]
    drag: Option<DragArgs>,
    #[serde(default)]
    scroll: Option<ScrollArgs>,
    #[serde(default)]
    inspect: Option<InspectArgs>,
    #[serde(default)]
    wait: Option<WaitArgs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyArgs {
    chord: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickArgs {
    target: Target,
    button: MouseButton,
    count: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    target: Target,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragArgs {
    from: Target,
    to: Target,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScrollArgs {
    target: Target,
    delta: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    #[serde(default)]
    target: Option<Target>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    secs: u64,
    nanos: u32,
}

fn action_from_args(args: ActionArgs) -> Result<CoreAction, Value> {
    let mut count = 0u8;
    for present in [
        args.text.is_some(),
        args.key.is_some(),
        args.click.is_some(),
        args.r#move.is_some(),
        args.drag.is_some(),
        args.scroll.is_some(),
        args.inspect.is_some(),
        args.wait.is_some(),
    ] {
        if present {
            count += 1;
        }
    }
    if count != 1 {
        return Err(plain_error(-32602, "Provide exactly one action"));
    }
    if let Some(text) = args.text {
        return Ok(CoreAction::Text(text));
    }
    if let Some(key) = args.key {
        if key.chord.is_empty() {
            return Err(plain_error(-32602, "Key chord must be non-empty"));
        }
        return Ok(CoreAction::Key { chord: key.chord });
    }
    if let Some(click) = args.click {
        if click.count == 0 {
            return Err(plain_error(-32602, "Click count must be >= 1"));
        }
        return Ok(CoreAction::Click {
            target: click.target,
            button: click.button,
            count: click.count,
        });
    }
    if let Some(movement) = args.r#move {
        return Ok(CoreAction::Move {
            target: movement.target,
        });
    }
    if let Some(drag) = args.drag {
        return Ok(CoreAction::Drag {
            from: drag.from,
            to: drag.to,
        });
    }
    if let Some(scroll) = args.scroll {
        return Ok(CoreAction::Scroll {
            target: scroll.target,
            delta: scroll.delta,
        });
    }
    if let Some(inspect) = args.inspect {
        return Ok(CoreAction::Inspect { target: inspect.target });
    }
    if let Some(wait) = args.wait {
        let millis = wait
            .secs
            .saturating_mul(1_000)
            .saturating_add(u64::from(wait.nanos / 1_000_000));
        return Ok(CoreAction::WaitMs(millis));
    }
    Err(plain_error(-32602, "Provide one action or semantic update"))
}

fn parse_args<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|error| plain_error(-32602, error.to_string()))
}

fn blocked_or_mcp_error(error: BridgeError) -> Value {
    match error {
        BridgeError::Blocked(state) => blocked_mcp_error(state),
        other => rpc_error_from_bridge(&other),
    }
}

async fn mcp_call(backend: &dyn BridgeBackend, request: Value, last: &mut Option<McpSentView>) -> Result<Value, Value> {
    let name = request["name"]
        .as_str()
        .ok_or_else(|| plain_error(-32602, "Expected a tool name"))?;
    let args = request.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(plain_error(-32602, "Expected an arguments object"));
    }
    match name {
        "session_status" | "session_stop" | "session_resume" => {
            if args != json!({}) {
                return Err(plain_error(-32602, "This tool takes no arguments"));
            }
            if name == "session_stop" {
                backend.stop().await.map_err(blocked_or_mcp_error)?;
            }
            let snapshot = backend.status().await.map_err(blocked_or_mcp_error)?;
            let status = snapshot.session;
            if name == "session_resume" && blocked(status.state) {
                return Err(blocked_mcp_error(status.state));
            }
            return Ok(tool_result(json!(status), false));
        }
        "desktop_observe" | "desktop_act" => {}
        _ => return Err(plain_error(-32602, "Unknown tool")),
    }

    let snapshot = backend.status().await.map_err(blocked_or_mcp_error)?;
    let status = snapshot.session;
    if blocked(status.state) {
        return Err(blocked_mcp_error(status.state));
    }
    let before_session_id = status.session_id.clone();
    let before_generation_id = status.generation_id;
    let implicit = || {
        let mut header = Envelope {
            session_id: status.session_id.clone(),
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            command_id: format!("mcp-{}", status.next_seq),
            seq: status.next_seq,
            observation_id: status.observation_id,
        };
        if let Some(view) = last.as_ref() {
            header.observation_id = Some(view.id);
        }
        header
    };
    match name {
        "desktop_observe" => {
            if args
                .as_object()
                .is_some_and(|fields| fields.values().any(Value::is_null))
            {
                return Err(plain_error(
                    -32602,
                    "Omit unused capture options instead of passing null",
                ));
            }
            let observe: ObserveArgs = parse_args(args)?;
            if observe.monitor_id.as_ref().is_some_and(|id| id.trim().is_empty())
                || matches!(observe.max_size, Some((0, _) | (_, 0)))
                || observe.roi.is_some_and(|roi| roi.width == 0 || roi.height == 0)
            {
                return Err(plain_error(-32602, "Invalid capture region or size"));
            }
            let capture = CaptureRequest {
                monitor_id: observe.monitor_id.clone(),
                max_size: None,
            };
            let frame = backend.observe(capture).await.map_err(blocked_or_mcp_error)?;
            let bounds = frame.bounds;
            let cropped = match observe.roi {
                Some(roi) => {
                    if roi.width == 0 || roi.height == 0 || !bounds.contains_rect(roi) {
                        return Err(json!({
                            "code": -32602,
                            "message": "roi must fit inside the display bounds in virtual desktop pixels",
                            "data": {"monitor_id": observe.monitor_id, "bounds": bounds},
                        }));
                    }
                    crop_frame(&frame, roi.x, roi.y, roi.width, roi.height)
                        .map_err(|error| rpc_error_from_bridge(&error))?
                }
                None => (*frame.frame).clone(),
            };
            let call_media = MediaPatch {
                max_width: observe.max_size.map(|(w, _)| w),
                max_height: observe.max_size.map(|(_, h)| h),
                ..Default::default()
            };
            let media = bridge_config_resolver()
                .resolve_media(Some(KIKI_BRIDGE_CHANNEL), None, Some(&call_media))
                .map_err(|error| plain_error(-32602, &error.to_string()))?;
            let image = fit_inside(cropped, media.max_size(), media.resize_filter)
                .map_err(|error| rpc_error_from_bridge(&error))?;
            let (width, height) = image.dimensions();
            let encoded = encode_capture_image(&image, media.format, &media)
                .map_err(|error| rpc_error_from_bridge(&error))?;
            let data = STANDARD.encode(encoded);
            // Double defense: a stop/cancel that lands while the frame was
            // captured or encoded must discard the image and leave `last_view`
            // untouched.
            let after = backend.status().await.map_err(blocked_or_mcp_error)?.session;
            if blocked(after.state)
                || after.session_id != before_session_id
                || after.generation_id != before_generation_id
            {
                return Err(blocked_mcp_error(after.state));
            }
            let mut header = implicit();
            header.observation_id = Some(frame.observation_id);
            *last = Some(McpSentView {
                id: frame.observation_id,
            });
            let monitor_id = observe
                .monitor_id
                .or_else(|| frame.monitors.first().map(|monitor| monitor.id.clone()));
            let meta = json!({
                "monitor_id": monitor_id,
                "max_size": observe.max_size,
                "roi": observe.roi,
                "bounds": bounds,
                "monitors": frame.monitors,
                "active_window": frame.active_window,
                "pointer": frame.pointer,
                "width": width,
                "height": height,
                "observation_id": frame.observation_id,
                "envelope": header,
            });
            // Codex CLI drops the sibling image if structuredContent is present.
            Ok(json!({
                "content": [
                    {"type": "text", "text": meta.to_string()},
                    {"type": "image", "mimeType": media.format.mime_type(), "data": data},
                ],
                "isError": false,
            }))
        }
        _ => {
            let act: ActArgs = parse_args(args)?;
            let action = match (act.action, act.update) {
                (Some(action), None) => action_from_args(action)?,
                (None, Some(update)) => match (update.ready, update.semantic_action) {
                    (Some(action), None) => action_from_args(action)?,
                    (None, Some(_)) => {
                        return Err(plain_error(
                            -32004,
                            "semantic_action requires the BYOK model layer; the model-free bridge accepts ready actions only",
                        ));
                    }
                    _ => {
                        return Err(plain_error(-32602, "Provide one action or semantic update"));
                    }
                },
                _ => return Err(plain_error(-32602, "Provide one action or semantic update")),
            };
            let header = act.envelope.unwrap_or_else(implicit);
            let outcome = backend
                .submit(None, header, action)
                .await
                .map_err(blocked_or_mcp_error)?;
            let (data, failed) = match outcome {
                SubmitOutcome::Executed {
                    observation_id,
                    queued_ms,
                    execution_ms,
                } => (
                    json!({
                        "status": "executed",
                        "observation_id": observation_id,
                        "timings": {"queued_ms": queued_ms, "execution_ms": execution_ms},
                    }),
                    false,
                ),
                SubmitOutcome::Accepted { observation_id } => {
                    (json!({"status": "accepted", "observation_id": observation_id}), false)
                }
                SubmitOutcome::Failed { reason } => (json!({"status": "failed", "reason": reason}), true),
                SubmitOutcome::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => (
                    json!({
                        "status": "nack",
                        "reason": reason,
                        "current_generation": current_generation,
                        "current_revision": current_revision,
                    }),
                    true,
                ),
                SubmitOutcome::Batch { receipt } => {
                    let executed = batch_executed_count(&receipt);
                    let failed = receipt.items.iter().any(|item| {
                        matches!(
                            item.outcome,
                            StepOutcome::Failed | StepOutcome::Interrupted | StepOutcome::InFlightUnknown
                        )
                    });
                    (
                        json!({
                            "status": "batch",
                            "sourceObservationId": receipt.source_observation_id,
                            "items": receipt.items,
                            "cleanup": receipt.cleanup,
                            "held": receipt.held,
                            "executed": executed,
                        }),
                        failed,
                    )
                }
            };
            Ok(tool_result(data, failed))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_the_four_fixed_form_a_flags() {
        let options = parse_cli([
            std::ffi::OsString::from("--mode"),
            std::ffi::OsString::from("mcp"),
            std::ffi::OsString::from("--embedded"),
        ])
        .expect("parse mcp embedded");
        assert_eq!(options.mode, EntryMode::Mcp);
        assert_eq!(options.backend, BackendChoice::Embedded);

        let options = parse_cli([
            std::ffi::OsString::from("--ipc-endpoint"),
            std::ffi::OsString::from(r"\\.\pipe\core-test"),
        ])
        .expect("parse endpoint");
        assert_eq!(options.mode, EntryMode::Kiki);
        assert_eq!(options.backend, BackendChoice::Ipc);
        assert_eq!(options.ipc_endpoint, Some(PathBuf::from(r"\\.\pipe\core-test")));

        let options = parse_cli([std::ffi::OsString::from("--version")]).expect("parse version");
        assert!(options.version);

        assert!(parse_cli([std::ffi::OsString::from("--mode")]).is_err());
        assert!(parse_cli([std::ffi::OsString::from("--mode=cli")]).is_err());
        assert!(parse_cli([std::ffi::OsString::from("--with-byok")]).is_err());
    }

    #[test]
    fn key_chord_tokens_match_the_kiki_driver_parser() {
        assert_eq!(
            parse_key_chord(Some(&json!(["Ctrl", "Shift+S"]))).expect("array chord"),
            vec!["Ctrl", "Shift", "S"]
        );
        assert_eq!(
            parse_key_chord(Some(&json!("Ctrl+Alt+Delete"))).expect("string chord"),
            vec!["Ctrl", "Alt", "Delete"]
        );
        assert_eq!(parse_key_chord(Some(&json!("+"))).expect("plus key"), vec!["PLUS"]);
        assert!(parse_key_chord(Some(&json!([]))).is_err());
        assert!(parse_key_chord(None).is_err());
    }

    #[test]
    fn ready_line_matches_the_kiki_bridge_contract() {
        let embedded = kiki_capabilities_for(
            BackendMode::Embedded,
            &ServiceCapabilities {
                ego_v1: false,
                desktop_batch: true,
                observe_view: true,
            },
        );
        let ready = kiki_ready_line("0123456789abcdef0123456789abcdef", &embedded);
        assert_eq!(ready["jsonrpc"], "2.0");
        assert_eq!(ready["method"], "ready");
        assert_eq!(ready["params"]["backend"], "cua-kiki-bridge");
        assert_eq!(ready["params"]["version"], "0.1.0");
        assert_eq!(ready["params"]["protocol"], "rust-cua-bridge-v1");
        assert_eq!(ready["params"]["capabilities"], json!(embedded));
        assert_eq!(ready["params"]["humanPanelToken"], "0123456789abcdef0123456789abcdef");
        let capabilities = ready["params"]["capabilities"]
            .as_array()
            .expect("capabilities array");
        assert_eq!(capabilities.len(), 13);
        assert!(capabilities.iter().any(|entry| entry == "executeBatch"));
        for unsupported in ["som", "clipboard", "window_capture", "windows_restore"] {
            assert!(!capabilities.iter().any(|entry| entry == unsupported));
        }
        let legacy = kiki_capabilities_for(BackendMode::Ipc, &ServiceCapabilities::default());
        assert_eq!(legacy.len(), 10);
        assert!(!legacy.contains(&"executeBatch"));
        assert!(!legacy.contains(&"windows_list"));
        assert!(!legacy.contains(&"windows_focus"));
        let ipc = kiki_capabilities_for(
            BackendMode::Ipc,
            &ServiceCapabilities {
                ego_v1: false,
                desktop_batch: true,
                observe_view: true,
            },
        );
        assert_eq!(ipc.len(), 11);
        assert!(ipc.contains(&"executeBatch"));
        for unsupported in ["windows_list", "windows_focus", "som", "clipboard"] {
            assert!(!ipc.contains(&unsupported));
        }
    }

    #[test]
    fn lease_domain_and_lease_id_parse_exact_identifiers() {
        assert_eq!(lease_domain(&json!({})).0, InputDomain::local_desktop());
        assert_eq!(
            lease_domain(&json!({"targetId": "local:monitor-0"})).0,
            InputDomain::local_desktop()
        );
        assert_eq!(
            lease_domain(&json!({"targetId": "pve:vm-7"})).0,
            InputDomain::new("pve:vm-7")
        );
        assert!(parse_lease_id(&json!({})).is_err());
        assert!(parse_lease_id(&json!({"leaseId": null})).is_err());
        assert_eq!(parse_lease_id(&json!({"leaseId": 42})).expect("numeric leaseId"), 42);
        assert_eq!(parse_lease_id(&json!({"lease_id": 7})).expect("snake lease_id"), 7);
    }

    #[test]
    fn coordinate_mapping_delegates_to_contract_coord_mapper_and_norm_point() {
        let bounds = Rect {
            x: -80,
            y: 10,
            width: 80,
            height: 40,
        };
        let mapper = CoordMapper::for_bounds(bounds).expect("valid bounds");
        for (x, y) in [(-80, 10), (-40, 30), (-1, 49)] {
            let norm = mapper.physical_to_source_norm(x, y).expect("inside bounds");
            assert_eq!(norm, NormPoint::from_pixel(bounds, x, y).expect("from_pixel"));
            assert_eq!(norm.to_pixel(bounds).expect("to_pixel"), (x, y));
        }
        assert!(NormPoint::from_pixel(bounds, 0, 10).is_err());
        assert!(NormPoint::from_pixel(bounds, -80, 50).is_err());
        assert!(!bounds.contains_rect(Rect {
            x: -80,
            y: 10,
            width: 81,
            height: 40
        }));

        // Cropped view maps delivered image pixels through CoordMapper to
        // full-source normalized points without double-scaling by the ROI.
        let cropped = CoordMapper::new(bounds, Rect { x: -40, y: 20, width: 40, height: 20 }, (40, 20), None)
            .expect("cropped mapper");
        let center = cropped.image_pixel_to_source_norm(20.0, 10.0).expect("center inside roi");
        assert_eq!(center, NormPoint::from_pixel(bounds, -20, 30).expect("full-source norm"));
    }
}
