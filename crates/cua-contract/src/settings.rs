//! Single source of truth for deterministic four-layer configuration and
//! validation (`Default -> Global -> Channel/Provider -> Request`) shared across
//! Form A (`cua-kiki-bridge`), Form B (`deskdive` / `cua-brain` / CLI), native
//! HUD (`cua-hud-overlay`), and the desktop app (`apps/kiki-dive`).
//!
//! Pure serde data types and pure validation only: zero OS, HTTP, image, or
//! async dependencies so Form A remains completely isolated.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observation::ImageFormat;

/// Minimum allowed JPEG quality for `EffectiveMediaConfig` and `MediaTransformConfig`.
pub const JPEG_QUALITY_MIN: u8 = 1;
/// Maximum allowed JPEG quality for `EffectiveMediaConfig` and `MediaTransformConfig`.
pub const JPEG_QUALITY_MAX: u8 = 100;
/// Default JPEG quality when no layer overrides it.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;
/// Default longest-edge cap (pixels) for BYOK desktop vision observations when
/// no layer explicitly configures any dimension bound (including `0`).
pub const DEFAULT_BYOK_VISION_MAX_EDGE: u32 = 1280;
/// Default JPEG quality for BYOK desktop vision observations when no layer
/// overrides `media.jpeg_quality`.
pub const DEFAULT_BYOK_JPEG_QUALITY: u8 = 76;
/// Default JPEG chroma subsampling for BYOK desktop vision observations when no
/// layer overrides `media.jpeg_subsampling`.
pub const DEFAULT_BYOK_JPEG_SUBSAMPLING: JpegSubsampling = JpegSubsampling::S420;
/// Default UIA traversal depth budget.
pub const DEFAULT_A11Y_MAX_DEPTH: u32 = 5;
/// Hard ceiling on UIA traversal depth.
pub const A11Y_MAX_DEPTH_CAP: u32 = 32;
/// Default UIA returned node budget.
pub const DEFAULT_A11Y_MAX_NODES: u32 = 64;
/// Hard ceiling on UIA returned nodes.
pub const A11Y_MAX_NODES_CAP: u32 = 256;
/// Default per-field UIA text truncation cap.
pub const DEFAULT_A11Y_TEXT_CAP_CHARS: usize = 160;
/// Default UIA snapshot timeout in milliseconds.
pub const DEFAULT_A11Y_TIMEOUT_MS: u64 = 1_500;
/// Hard ceiling on UIA snapshot timeout in milliseconds.
pub const A11Y_MAX_TIMEOUT_MS: u64 = 15_000;
/// Default compact UIA traversal depth budget in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_MAX_DEPTH: u32 = 4;
/// Default compact UIA returned node budget in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_MAX_NODES: u32 = 40;
/// Default compact UIA per-field text truncation cap in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_TEXT_CAP_CHARS: usize = 80;
/// Default compact UIA snapshot timeout in milliseconds in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_TIMEOUT_MS: u64 = 180;
/// Minimum and maximum allowed explicit fixed refresh rate (Hz). `0` is also
/// accepted as an alias for [`RefreshMode::Auto`].
/// Active rendering defaults to [`RefreshMode::Auto`] (monitor VSync / native
/// refresh rate) and drops to 0 Hz on-demand dirty frames when idle.
pub const MIN_FIXED_REFRESH_HZ: u16 = 1;
pub const MAX_FIXED_REFRESH_HZ: u16 = 1_000;

/// Canonical four-layer precedence provenance (`Default -> Global -> Channel -> Request`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigLayer {
    Default,
    Global,
    Channel,
    Request,
}

/// Resolution result carrying both the final effective value and per-field provenance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedConfig<T> {
    pub effective: T,
    pub provenance: BTreeMap<String, ConfigLayer>,
}

/// Deterministic layer overlay: higher layers replace `Some(_)` fields only.
pub trait MergePatch: Default + Clone {
    fn merge_over(self, higher: Self) -> Self;
}

/// CPU downscaling filter mapped to `fast_image_resize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResizeFilter {
    /// SIMD bilinear convolution (`fast_image_resize`), ~15× faster than Triangle
    /// with <= 1 LSB max channel delta on 4K->720p/1080p.
    #[default]
    FastBilinear,
    Triangle,
    CatmullRom,
    Lanczos3,
}

/// PNG deflate compression trade-off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PngCompression {
    /// Interactive `fdeflate` fast compression.
    #[default]
    Fast,
    Default,
    Best,
}

/// PNG scanline predictor filter (always lossless).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PngFilter {
    /// Lossless `Sub` filter (~10.6× faster than Adaptive on 4K UI frames).
    #[default]
    Sub,
    Adaptive,
    Up,
    Paeth,
    None,
}

/// JPEG chroma subsampling mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JpegSubsampling {
    /// Full chroma (4:4:4) preserving colored UI text edges by default.
    #[default]
    S444,
    /// Chroma subsampled (4:2:0) for smaller wire bytes when opted in.
    S420,
}

/// Refresh pacing for the native HUD overlay during active animations.
///
/// When no animation is active, the HUD always drops to 0 Hz on-demand dirty
/// frames (zero idle redraws).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RefreshMode {
    /// Follow target monitor's real refresh rate / OS VSync (`DwmFlush` on Windows).
    #[default]
    Auto,
    /// Explicit user or layer-configured cap in Hz (`15..=360`).
    Fixed { hz: u16 },
}

impl RefreshMode {
    pub fn validate(self) -> Result<(), String> {
        match self {
            Self::Auto => Ok(()),
            Self::Fixed { hz } => {
                if hz == 0 || (MIN_FIXED_REFRESH_HZ..=MAX_FIXED_REFRESH_HZ).contains(&hz) {
                    Ok(())
                } else {
                    Err(format!(
                        "fixed refresh rate must be 0 (auto) or between {MIN_FIXED_REFRESH_HZ} and {MAX_FIXED_REFRESH_HZ} Hz"
                    ))
                }
            }
        }
    }
}

/// Partial override patch for image capture scaling and encoding.
///
/// `None` inherits the lower layer; `Some(0)` on `max_width`, `max_height`, or
/// `max_edge` explicitly disables that dimension limit (native resolution).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_edge: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resize_filter: Option<ResizeFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<ImageFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpeg_subsampling: Option<JpegSubsampling>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_compression: Option<PngCompression>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_filter: Option<PngFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

impl MergePatch for MediaPatch {
    fn merge_over(self, higher: Self) -> Self {
        Self {
            max_width: higher.max_width.or(self.max_width),
            max_height: higher.max_height.or(self.max_height),
            max_edge: higher.max_edge.or(self.max_edge),
            resize_filter: higher.resize_filter.or(self.resize_filter),
            format: higher.format.or(self.format),
            jpeg_quality: higher.jpeg_quality.or(self.jpeg_quality),
            jpeg_subsampling: higher.jpeg_subsampling.or(self.jpeg_subsampling),
            png_compression: higher.png_compression.or(self.png_compression),
            png_filter: higher.png_filter.or(self.png_filter),
            max_bytes: higher.max_bytes.or(self.max_bytes),
        }
    }
}

/// Validated, strongly-typed media configuration consumed directly on hot paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveMediaConfig {
    /// `None` means unbounded width (native).
    pub max_width: Option<u32>,
    /// `None` means unbounded height (native).
    pub max_height: Option<u32>,
    /// `None` means unbounded longest edge.
    pub max_edge: Option<u32>,
    pub resize_filter: ResizeFilter,
    pub format: ImageFormat,
    /// Validated to `1..=100`.
    pub jpeg_quality: u8,
    pub jpeg_subsampling: JpegSubsampling,
    pub png_compression: PngCompression,
    pub png_filter: PngFilter,
    pub max_bytes: Option<usize>,
}

impl Default for EffectiveMediaConfig {
    fn default() -> Self {
        Self {
            max_width: None,
            max_height: None,
            max_edge: None,
            resize_filter: ResizeFilter::FastBilinear,
            format: ImageFormat::Jpeg,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            jpeg_subsampling: JpegSubsampling::S444,
            png_compression: PngCompression::Fast,
            png_filter: PngFilter::Sub,
            max_bytes: None,
        }
    }
}

impl EffectiveMediaConfig {
    /// Default media budget for BYOK desktop vision turns (`1280 px` longest
    /// edge, JPEG Q76, 4:2:0 subsampling) when no explicit user override is present.
    #[must_use]
    pub fn default_byok_vision() -> Self {
        Self {
            max_edge: Some(DEFAULT_BYOK_VISION_MAX_EDGE),
            jpeg_quality: DEFAULT_BYOK_JPEG_QUALITY,
            jpeg_subsampling: DEFAULT_BYOK_JPEG_SUBSAMPLING,
            ..Self::default()
        }
    }

    /// Effective `(max_width, max_height)` bounding box, combining explicit
    /// width/height bounds with `max_edge` when set.
    pub fn max_size(&self) -> Option<(u32, u32)> {
        let w = match (self.max_width, self.max_edge) {
            (Some(w), Some(e)) => Some(w.min(e)),
            (Some(w), None) => Some(w),
            (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        let h = match (self.max_height, self.max_edge) {
            (Some(h), Some(e)) => Some(h.min(e)),
            (Some(h), None) => Some(h),
            (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        match (w, h) {
            (Some(w), Some(h)) => Some((w, h)),
            (Some(w), None) => Some((w, u32::MAX)),
            (None, Some(h)) => Some((u32::MAX, h)),
            (None, None) => None,
        }
    }
}

const EXPLICIT_MAX_WIDTH: u8 = 1 << 0;
const EXPLICIT_MAX_HEIGHT: u8 = 1 << 1;
const EXPLICIT_MAX_EDGE_PX: u8 = 1 << 2;
const EXPLICIT_JPEG_QUALITY: u8 = 1 << 4;
const EXPLICIT_FORMAT: u8 = 1 << 5;
const EXPLICIT_TARGET_FPS: u8 = 1 << 6;
const EXPLICIT_PRESERVE_ASPECT_RATIO: u8 = 1 << 7;

/// Configurable image capture & media conversion settings of the desktop app
/// (`AppConfig.ui.media_transform`), bridged into [`ConfigResolver`].
///
/// Supports 4-layer resolution: `Defaults -> Global -> Channel/Scene -> Per-Request`.
#[derive(Clone, Debug, Serialize)]
pub struct MediaTransformConfig {
    /// Optional explicit max width in pixels (`None` uses `max_edge_px`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    /// Optional explicit max height in pixels (`None` uses `max_edge_px`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Longest-edge cap applied when `max_width`/`max_height` are omitted.
    pub max_edge_px: u32,
    /// JPEG encoder quality (`1..=100`).
    pub jpeg_quality: u8,
    /// Output encoding format (`ImageFormat::Jpeg` or `ImageFormat::Png`).
    pub format: ImageFormat,
    /// Optional capture frame-rate cap (`None` = on-demand / adaptive).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_fps: Option<u16>,
    pub preserve_aspect_ratio: bool,
    /// Per-channel / per-scene overrides (`skydive`, `byok`, `ego`, `preview`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channel_overrides: BTreeMap<String, MediaTransformOverrides>,
    /// Tracks fields explicitly present during deserialization/override so
    /// explicit settings matching UI defaults (e.g. `max_edge_px = 1920`) remain
    /// distinguishable from an omitted legacy `[ui.media_transform]` section.
    #[serde(skip)]
    explicit_fields: u8,
}

impl PartialEq for MediaTransformConfig {
    fn eq(&self, other: &Self) -> bool {
        self.max_width == other.max_width
            && self.max_height == other.max_height
            && self.max_edge_px == other.max_edge_px
            && self.jpeg_quality == other.jpeg_quality
            && self.format == other.format
            && self.target_fps == other.target_fps
            && self.preserve_aspect_ratio == other.preserve_aspect_ratio
            && self.channel_overrides == other.channel_overrides
    }
}

impl Eq for MediaTransformConfig {}

impl<'de> Deserialize<'de> for MediaTransformConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawMediaTransformConfig {
            #[serde(default)]
            max_width: Option<u32>,
            #[serde(default)]
            max_height: Option<u32>,
            #[serde(default)]
            max_edge_px: Option<u32>,
            #[serde(default)]
            jpeg_quality: Option<u8>,
            #[serde(default)]
            format: Option<ImageFormat>,
            #[serde(default)]
            target_fps: Option<u16>,
            #[serde(default)]
            preserve_aspect_ratio: Option<bool>,
            #[serde(default)]
            channel_overrides: Option<BTreeMap<String, MediaTransformOverrides>>,
        }

        let raw = RawMediaTransformConfig::deserialize(deserializer)?;
        let defaults = Self::default();
        let mut explicit_fields = 0u8;
        if raw.max_width.is_some() {
            explicit_fields |= EXPLICIT_MAX_WIDTH;
        }
        if raw.max_height.is_some() {
            explicit_fields |= EXPLICIT_MAX_HEIGHT;
        }
        if raw.max_edge_px.is_some() {
            explicit_fields |= EXPLICIT_MAX_EDGE_PX;
        }
        if raw.jpeg_quality.is_some() {
            explicit_fields |= EXPLICIT_JPEG_QUALITY;
        }
        if raw.format.is_some() {
            explicit_fields |= EXPLICIT_FORMAT;
        }
        if raw.target_fps.is_some() {
            explicit_fields |= EXPLICIT_TARGET_FPS;
        }
        if raw.preserve_aspect_ratio.is_some() {
            explicit_fields |= EXPLICIT_PRESERVE_ASPECT_RATIO;
        }

        Ok(Self {
            max_width: raw.max_width,
            max_height: raw.max_height,
            max_edge_px: raw.max_edge_px.unwrap_or(defaults.max_edge_px),
            jpeg_quality: raw.jpeg_quality.unwrap_or(defaults.jpeg_quality),
            format: raw.format.unwrap_or(defaults.format),
            target_fps: raw.target_fps,
            preserve_aspect_ratio: raw
                .preserve_aspect_ratio
                .unwrap_or(defaults.preserve_aspect_ratio),
            channel_overrides: raw.channel_overrides.unwrap_or_default(),
            explicit_fields,
        })
    }
}

impl Default for MediaTransformConfig {
    fn default() -> Self {
        Self {
            max_width: None,
            max_height: None,
            max_edge_px: 1920,
            jpeg_quality: 82,
            format: ImageFormat::Jpeg,
            target_fps: None,
            preserve_aspect_ratio: true,
            channel_overrides: BTreeMap::new(),
            explicit_fields: 0,
        }
    }
}

impl MediaTransformConfig {
    #[inline]
    fn has_explicit(&self, bit: u8) -> bool {
        (self.explicit_fields & bit) != 0
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_width.is_some_and(|w| w != 0 && !(1..=32768).contains(&w)) {
            return Err("max_width must be 0 (unlimited) or between 1 and 32768".into());
        }
        if self.max_height.is_some_and(|h| h != 0 && !(1..=32768).contains(&h)) {
            return Err("max_height must be 0 (unlimited) or between 1 and 32768".into());
        }
        if self.max_edge_px != 0 && !(1..=32768).contains(&self.max_edge_px) {
            return Err("max_edge_px must be 0 (unlimited) or between 1 and 32768".into());
        }
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&self.jpeg_quality) {
            return Err(format!(
                "jpeg_quality must be between {JPEG_QUALITY_MIN} and {JPEG_QUALITY_MAX}"
            ));
        }
        if self.target_fps.is_some_and(|fps| !(1..=360).contains(&fps)) {
            return Err("target_fps must be between 1 and 360".into());
        }
        for (channel, patch) in &self.channel_overrides {
            if channel.trim().is_empty() {
                return Err("channel_overrides key must not be empty".into());
            }
            patch.validate()?;
        }
        Ok(())
    }

    #[must_use]
    pub fn apply_overrides(&self, patch: &MediaTransformOverrides) -> Self {
        let mut out = self.clone();
        if let Some(v) = patch.max_width {
            out.max_width = v;
            out.explicit_fields |= EXPLICIT_MAX_WIDTH;
        }
        if let Some(v) = patch.max_height {
            out.max_height = v;
            out.explicit_fields |= EXPLICIT_MAX_HEIGHT;
        }
        if let Some(v) = patch.max_edge_px {
            out.max_edge_px = v;
            out.explicit_fields |= EXPLICIT_MAX_EDGE_PX;
        }
        if let Some(v) = patch.jpeg_quality {
            out.jpeg_quality = v;
            out.explicit_fields |= EXPLICIT_JPEG_QUALITY;
        }
        if let Some(v) = patch.format {
            out.format = v;
            out.explicit_fields |= EXPLICIT_FORMAT;
        }
        if let Some(v) = patch.target_fps {
            out.target_fps = v;
            out.explicit_fields |= EXPLICIT_TARGET_FPS;
        }
        if let Some(v) = patch.preserve_aspect_ratio {
            out.preserve_aspect_ratio = v;
            out.explicit_fields |= EXPLICIT_PRESERVE_ASPECT_RATIO;
        }
        out
    }

    /// Project explicitly configured or mutated global fields into a
    /// [`MediaPatch`] for [`ConfigResolver`].
    #[must_use]
    pub fn to_media_patch(&self) -> MediaPatch {
        let defaults = Self::default();
        MediaPatch {
            max_width: if self.has_explicit(EXPLICIT_MAX_WIDTH) || self.max_width != defaults.max_width {
                self.max_width
            } else {
                None
            },
            max_height: if self.has_explicit(EXPLICIT_MAX_HEIGHT) || self.max_height != defaults.max_height {
                self.max_height
            } else {
                None
            },
            max_edge: (self.has_explicit(EXPLICIT_MAX_EDGE_PX) || self.max_edge_px != defaults.max_edge_px)
                .then_some(self.max_edge_px),
            format: (self.has_explicit(EXPLICIT_FORMAT) || self.format != defaults.format)
                .then_some(self.format),
            jpeg_quality: (self.has_explicit(EXPLICIT_JPEG_QUALITY)
                || self.jpeg_quality != defaults.jpeg_quality)
                .then_some(self.jpeg_quality),
            ..Default::default()
        }
    }

    /// Project this UI media-transform configuration and its channel overrides
    /// into a [`ConfigResolver`].
    #[must_use]
    pub fn to_config_resolver(&self) -> ConfigResolver {
        let channels = self
            .channel_overrides
            .iter()
            .map(|(name, patch)| {
                (
                    name.clone(),
                    ChannelOverride {
                        media: patch.to_media_patch(),
                        a11y: A11yPatch::default(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        ConfigResolver::new(self.to_media_patch(), A11yPatch::default(), channels)
    }
}

/// Partial `Option<T>` override layer for [`MediaTransformConfig`].
///
/// Double-option fields (`Option<Option<u32>>`) distinguish "not specified in
/// this layer" (`None`) from "explicitly clear back to auto/unbounded"
/// (`Some(None)`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaTransformOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge_px: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ImageFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_fps: Option<Option<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_aspect_ratio: Option<bool>,
}

impl MediaTransformOverrides {
    pub fn validate(&self) -> Result<(), String> {
        MediaTransformConfig::default()
            .apply_overrides(self)
            .validate()
    }

    /// Convert into a [`MediaPatch`], mapping explicit `Some(None)` clears to
    /// `Some(0)` so [`ConfigResolver`] unbounds that dimension.
    #[must_use]
    pub fn to_media_patch(&self) -> MediaPatch {
        MediaPatch {
            max_width: self.max_width.map(|opt| opt.unwrap_or(0)),
            max_height: self.max_height.map(|opt| opt.unwrap_or(0)),
            max_edge: self.max_edge_px,
            format: self.format,
            jpeg_quality: self.jpeg_quality,
            ..Default::default()
        }
    }
}

/// Partial override patch for accessibility traversal budgets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct A11yPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_cap_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl MergePatch for A11yPatch {
    fn merge_over(self, higher: Self) -> Self {
        Self {
            max_depth: higher.max_depth.or(self.max_depth),
            max_nodes: higher.max_nodes.or(self.max_nodes),
            text_cap_chars: higher.text_cap_chars.or(self.text_cap_chars),
            timeout_ms: higher.timeout_ms.or(self.timeout_ms),
        }
    }
}

/// Validated, strongly-typed accessibility traversal budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveA11yConfig {
    pub max_depth: u32,
    pub max_nodes: u32,
    pub text_cap_chars: usize,
    pub timeout_ms: u64,
}

impl Default for EffectiveA11yConfig {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_A11Y_MAX_DEPTH,
            max_nodes: DEFAULT_A11Y_MAX_NODES,
            text_cap_chars: DEFAULT_A11Y_TEXT_CAP_CHARS,
            timeout_ms: DEFAULT_A11Y_TIMEOUT_MS,
        }
    }
}

/// Configurable compact UIA interactive control summary budget for BYOK vision mode.
///
/// Enabled by default (`max_nodes = 40`, `max_depth = 4`, `timeout_ms = 180`).
/// Setting `enabled = false` or setting `max_nodes`, `max_depth`, or `timeout_ms`
/// to `0` cleanly disables vision-mode UIA without affecting non-vision UIA budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionA11ySettings {
    pub enabled: bool,
    pub max_depth: u32,
    pub max_nodes: u32,
    pub text_cap_chars: usize,
    pub timeout_ms: u64,
}

impl Default for VisionA11ySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_depth: DEFAULT_VISION_A11Y_MAX_DEPTH,
            max_nodes: DEFAULT_VISION_A11Y_MAX_NODES,
            text_cap_chars: DEFAULT_VISION_A11Y_TEXT_CAP_CHARS,
            timeout_ms: DEFAULT_VISION_A11Y_TIMEOUT_MS,
        }
    }
}

impl VisionA11ySettings {
    /// Explicitly disabled compact vision UIA configuration.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Returns `true` when compact vision UIA is enabled and all required budgets are non-zero.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.enabled && self.max_depth > 0 && self.max_nodes > 0 && self.timeout_ms > 0
    }

    /// Resolve the effective compact UIA budget for vision mode, or `None` when disabled.
    #[must_use]
    pub fn effective_budget(&self) -> Option<EffectiveA11yConfig> {
        if !self.is_active() {
            return None;
        }
        Some(EffectiveA11yConfig {
            max_depth: self.max_depth.clamp(1, A11Y_MAX_DEPTH_CAP),
            max_nodes: self.max_nodes.clamp(1, A11Y_MAX_NODES_CAP),
            text_cap_chars: if self.text_cap_chars == 0 {
                DEFAULT_VISION_A11Y_TEXT_CAP_CHARS
            } else {
                self.text_cap_chars
            },
            timeout_ms: self.timeout_ms,
        })
    }
}

/// Default high-water mark for historical full-screen vision frames before batch trim.
pub const DEFAULT_VISION_HISTORY_HIGH_WATER: usize = 5;
/// Default low-water mark retained after a batch trim of historical vision frames.
pub const DEFAULT_VISION_HISTORY_LOW_WATER: usize = 2;

/// Single-source policy mode governing whether per-step reasoning effort stays fixed
/// or adapts between a baseline tier and a non-zero lightweight cruise tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingPolicyMode {
    /// Strictly keep the route's configured thinking / reasoning effort.
    #[default]
    Fixed,
    /// Dynamically step down to a non-zero cruise effort during steady verified progress
    /// and immediately escalate back to baseline on obstacles (never disables thinking).
    Adaptive,
}

/// Single-source hysteresis retention policy for historical full-screen vision frames.
///
/// Library default is disabled (`enabled = false`, `5/2`) so low-level callers opt in
/// explicitly; application Chat config uses [`Self::enabled_default`] (`enabled = true`, `5/2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionHistoryHysteresisConfig {
    /// Retain sent full-screen frames in-place inside a stable prefix window when `true`.
    pub enabled: bool,
    /// Maximum historical frames retained before triggering a single batch trim (`0` disables).
    pub high_water_frames: usize,
    /// Number of newest historical frames retained immediately after a batch trim.
    pub low_water_frames: usize,
}

impl Default for VisionHistoryHysteresisConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            high_water_frames: DEFAULT_VISION_HISTORY_HIGH_WATER,
            low_water_frames: DEFAULT_VISION_HISTORY_LOW_WATER,
        }
    }
}

impl VisionHistoryHysteresisConfig {
    /// Enabled default hysteresis window: grow up to 5 frames, then trim once to 2.
    #[must_use]
    pub const fn enabled_default() -> Self {
        Self {
            enabled: true,
            high_water_frames: DEFAULT_VISION_HISTORY_HIGH_WATER,
            low_water_frames: DEFAULT_VISION_HISTORY_LOW_WATER,
        }
    }

    /// Construct an enabled hysteresis policy (`low_water_frames` clamped to `high_water_frames`;
    /// `high_water_frames == 0` disables retention).
    #[must_use]
    pub const fn new(high_water_frames: usize, low_water_frames: usize) -> Self {
        let clamped_low = if low_water_frames > high_water_frames {
            high_water_frames
        } else {
            low_water_frames
        };
        Self {
            enabled: high_water_frames > 0,
            high_water_frames,
            low_water_frames: clamped_low,
        }
    }

    /// Return a normalized copy where `high_water_frames == 0` disables retention and
    /// `low_water_frames <= high_water_frames`.
    #[must_use]
    pub const fn normalized(mut self) -> Self {
        if self.high_water_frames == 0 {
            self.enabled = false;
            self.low_water_frames = 0;
        } else if self.low_water_frames > self.high_water_frames {
            self.low_water_frames = self.high_water_frames;
        }
        self
    }
}

/// Per-channel override table (`[channels.<name>]` in `deskdive.toml`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelOverride {
    #[serde(default)]
    pub media: MediaPatch,
    #[serde(default)]
    pub a11y: A11yPatch,
    #[cfg(feature = "delivery")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<crate::delivery::DeliveryPatch>,
    #[cfg(feature = "delivery")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_input: Option<crate::delivery::AudioInputPatch>,
}

/// Validation failure surfaced at configuration load/resolve time.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConfigResolveError {
    #[error("configuration value for `{field}` is out of range: {detail}")]
    OutOfRange { field: &'static str, detail: String },
}

/// Canonical four-layer resolver: `Default -> Global -> Channel/Provider -> Request`.
#[derive(Clone, Debug, Default)]
pub struct ConfigResolver {
    pub global_media: MediaPatch,
    pub global_a11y: A11yPatch,
    pub channels: BTreeMap<String, ChannelOverride>,
}

impl ConfigResolver {
    pub fn new(
        global_media: MediaPatch,
        global_a11y: A11yPatch,
        channels: BTreeMap<String, ChannelOverride>,
    ) -> Self {
        Self {
            global_media,
            global_a11y,
            channels,
        }
    }

    /// Resolve effective media configuration across `Default -> Global -> Channel/Provider -> Request`.
    pub fn resolve_media(
        &self,
        channel: Option<&str>,
        provider_patch: Option<&MediaPatch>,
        call_patch: Option<&MediaPatch>,
    ) -> Result<EffectiveMediaConfig, ConfigResolveError> {
        Ok(self
            .resolve_media_with_sources(channel, provider_patch, call_patch)?
            .effective)
    }

    /// Fold one scalar field across `Default -> Global -> Channel -> Provider -> Request`.
    fn fold_field<T: Copy>(
        default: T,
        global: Option<T>,
        channel: Option<T>,
        provider: Option<T>,
        request: Option<T>,
    ) -> (T, ConfigLayer) {
        let mut val = default;
        let mut layer = ConfigLayer::Default;
        if let Some(v) = global {
            val = v;
            layer = ConfigLayer::Global;
        }
        if let Some(v) = channel {
            val = v;
            layer = ConfigLayer::Channel;
        }
        if let Some(v) = provider {
            val = v;
            layer = ConfigLayer::Channel;
        }
        if let Some(v) = request {
            val = v;
            layer = ConfigLayer::Request;
        }
        (val, layer)
    }

    /// Fold one optional upper-bound field where `Some(0)` clears the limit back to `None`.
    fn fold_opt_limit<T: Copy + PartialOrd + From<u8>>(
        default: Option<T>,
        global: Option<T>,
        channel: Option<T>,
        provider: Option<T>,
        request: Option<T>,
    ) -> (Option<T>, ConfigLayer) {
        let zero = T::from(0u8);
        let (raw, layer) = Self::fold_field(
            None,
            global.map(Some),
            channel.map(Some),
            provider.map(Some),
            request.map(Some),
        );
        match raw {
            Some(v) => ((v > zero).then_some(v), layer),
            None => (default, layer),
        }
    }

    /// Core four-layer media folding shared by [`Self::resolve_media_with_sources`]
    /// and [`Self::resolve_media_transform`].
    fn fold_media_layers(
        &self,
        channel: Option<&str>,
        provider_patch: Option<&MediaPatch>,
        call_patch: Option<&MediaPatch>,
    ) -> ResolvedConfig<EffectiveMediaConfig> {
        let mut provenance = BTreeMap::new();
        let channel_patch = channel
            .and_then(|name| self.channels.get(name))
            .map(|c| &c.media);

        macro_rules! pick {
            ($key:literal, $field:ident, $default:expr) => {{
                let (val, layer) = Self::fold_field(
                    $default,
                    self.global_media.$field,
                    channel_patch.and_then(|p| p.$field),
                    provider_patch.and_then(|p| p.$field),
                    call_patch.and_then(|p| p.$field),
                );
                provenance.insert($key.to_owned(), layer);
                val
            }};
        }

        macro_rules! pick_opt_limit {
            ($key:literal, $field:ident, $default:expr) => {{
                let (val, layer) = Self::fold_opt_limit(
                    $default,
                    self.global_media.$field,
                    channel_patch.and_then(|p| p.$field),
                    provider_patch.and_then(|p| p.$field),
                    call_patch.and_then(|p| p.$field),
                );
                provenance.insert($key.to_owned(), layer);
                val
            }};
        }

        let defaults = EffectiveMediaConfig::default();
        let max_width = pick_opt_limit!("media.max_width", max_width, defaults.max_width);
        let max_height = pick_opt_limit!("media.max_height", max_height, defaults.max_height);
        let max_edge = pick_opt_limit!("media.max_edge", max_edge, defaults.max_edge);
        let resize_filter = pick!("media.resize_filter", resize_filter, defaults.resize_filter);
        let format = pick!("media.format", format, defaults.format);
        let jpeg_quality = pick!("media.jpeg_quality", jpeg_quality, defaults.jpeg_quality);
        let jpeg_subsampling = pick!(
            "media.jpeg_subsampling",
            jpeg_subsampling,
            defaults.jpeg_subsampling
        );
        let png_compression = pick!(
            "media.png_compression",
            png_compression,
            defaults.png_compression
        );
        let png_filter = pick!("media.png_filter", png_filter, defaults.png_filter);
        let max_bytes = pick_opt_limit!("media.max_bytes", max_bytes, defaults.max_bytes);

        ResolvedConfig {
            effective: EffectiveMediaConfig {
                max_width,
                max_height,
                max_edge,
                resize_filter,
                format,
                jpeg_quality,
                jpeg_subsampling,
                png_compression,
                png_filter,
                max_bytes,
            },
            provenance,
        }
    }

    /// Resolve effective media configuration along with per-field [`ConfigLayer`] provenance.
    pub fn resolve_media_with_sources(
        &self,
        channel: Option<&str>,
        provider_patch: Option<&MediaPatch>,
        call_patch: Option<&MediaPatch>,
    ) -> Result<ResolvedConfig<EffectiveMediaConfig>, ConfigResolveError> {
        let resolved = self.fold_media_layers(channel, provider_patch, call_patch);
        let jpeg_quality = resolved.effective.jpeg_quality;
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&jpeg_quality) {
            return Err(ConfigResolveError::OutOfRange {
                field: "media.jpeg_quality",
                detail: format!(
                    "jpeg_quality {jpeg_quality} must be in {JPEG_QUALITY_MIN}..={JPEG_QUALITY_MAX}"
                ),
            });
        }
        Ok(resolved)
    }

    /// Resolve effective accessibility traversal budget across `Default -> Global -> Channel -> Request`.
    pub fn resolve_a11y(
        &self,
        channel: Option<&str>,
        call_patch: Option<&A11yPatch>,
    ) -> Result<EffectiveA11yConfig, ConfigResolveError> {
        Ok(self.resolve_a11y_with_sources(channel, call_patch)?.effective)
    }

    /// Resolve effective accessibility traversal budget along with per-field [`ConfigLayer`] provenance.
    pub fn resolve_a11y_with_sources(
        &self,
        channel: Option<&str>,
        call_patch: Option<&A11yPatch>,
    ) -> Result<ResolvedConfig<EffectiveA11yConfig>, ConfigResolveError> {
        let mut provenance = BTreeMap::new();
        let channel_patch = channel
            .and_then(|name| self.channels.get(name))
            .map(|c| &c.a11y);

        macro_rules! pick_a11y {
            ($key:literal, $field:ident, $default:expr) => {{
                let (val, layer) = Self::fold_field(
                    $default,
                    self.global_a11y.$field,
                    channel_patch.and_then(|p| p.$field),
                    None,
                    call_patch.and_then(|p| p.$field),
                );
                provenance.insert($key.to_owned(), layer);
                val
            }};
        }

        let defaults = EffectiveA11yConfig::default();
        let mut max_depth = pick_a11y!("a11y.max_depth", max_depth, defaults.max_depth);
        let mut max_nodes = pick_a11y!("a11y.max_nodes", max_nodes, defaults.max_nodes);
        let mut text_cap_chars = pick_a11y!(
            "a11y.text_cap_chars",
            text_cap_chars,
            defaults.text_cap_chars
        );
        let mut timeout_ms = pick_a11y!("a11y.timeout_ms", timeout_ms, defaults.timeout_ms);

        // `0` selects the safe runtime default; excessive values are clamped so a
        // deep UI tree can never reject a saved config or stall the chat turn.
        if max_depth == 0 {
            max_depth = defaults.max_depth;
        }
        max_depth = max_depth.clamp(1, A11Y_MAX_DEPTH_CAP);
        if max_nodes == 0 {
            max_nodes = defaults.max_nodes;
        }
        max_nodes = max_nodes.clamp(1, A11Y_MAX_NODES_CAP);
        if text_cap_chars == 0 {
            text_cap_chars = defaults.text_cap_chars;
        }
        if timeout_ms == 0 {
            timeout_ms = defaults.timeout_ms;
        }

        Ok(ResolvedConfig {
            effective: EffectiveA11yConfig {
                max_depth,
                max_nodes,
                text_cap_chars,
                timeout_ms,
            },
            provenance,
        })
    }

    /// Resolve [`MediaTransformConfig`] across `Default -> Global -> Channel -> Request`
    /// with per-field [`ConfigLayer`] provenance.
    #[must_use]
    pub fn resolve_media_transform(
        global: &MediaTransformConfig,
        channel: Option<&str>,
        request: Option<&MediaTransformOverrides>,
    ) -> ResolvedConfig<MediaTransformConfig> {
        let defaults = MediaTransformConfig::default();
        let req_media_patch = request.map(MediaTransformOverrides::to_media_patch);
        let media = global
            .to_config_resolver()
            .fold_media_layers(channel, None, req_media_patch.as_ref());

        let layer_of = |key: &str| {
            media
                .provenance
                .get(key)
                .copied()
                .unwrap_or(ConfigLayer::Default)
        };
        let max_width_layer = layer_of("media.max_width");
        let max_height_layer = layer_of("media.max_height");
        let max_edge_layer = layer_of("media.max_edge");
        let jpeg_quality_layer = layer_of("media.jpeg_quality");
        let format_layer = layer_of("media.format");

        let ch_patch = channel.and_then(|name| global.channel_overrides.get(name));
        let (target_fps, fps_layer) = Self::fold_field(
            defaults.target_fps,
            (global.has_explicit(EXPLICIT_TARGET_FPS) || global.target_fps != defaults.target_fps)
                .then_some(global.target_fps),
            ch_patch.and_then(|p| p.target_fps),
            None,
            request.and_then(|p| p.target_fps),
        );
        let (preserve_aspect_ratio, aspect_layer) = Self::fold_field(
            defaults.preserve_aspect_ratio,
            (global.has_explicit(EXPLICIT_PRESERVE_ASPECT_RATIO)
                || global.preserve_aspect_ratio != defaults.preserve_aspect_ratio)
                .then_some(global.preserve_aspect_ratio),
            ch_patch.and_then(|p| p.preserve_aspect_ratio),
            None,
            request.and_then(|p| p.preserve_aspect_ratio),
        );

        let mut provenance = BTreeMap::new();
        provenance.insert("max_width".into(), max_width_layer);
        provenance.insert("max_height".into(), max_height_layer);
        provenance.insert("max_edge_px".into(), max_edge_layer);
        provenance.insert("jpeg_quality".into(), jpeg_quality_layer);
        provenance.insert("format".into(), format_layer);
        provenance.insert("target_fps".into(), fps_layer);
        provenance.insert("preserve_aspect_ratio".into(), aspect_layer);

        let effective = MediaTransformConfig {
            max_width: media.effective.max_width,
            max_height: media.effective.max_height,
            max_edge_px: if max_edge_layer == ConfigLayer::Default {
                defaults.max_edge_px
            } else {
                media.effective.max_edge.unwrap_or(defaults.max_edge_px)
            },
            jpeg_quality: if jpeg_quality_layer == ConfigLayer::Default {
                defaults.jpeg_quality
            } else {
                media.effective.jpeg_quality
            },
            format: if format_layer == ConfigLayer::Default {
                defaults.format
            } else {
                media.effective.format
            },
            target_fps,
            preserve_aspect_ratio,
            channel_overrides: global.channel_overrides.clone(),
            explicit_fields: global.explicit_fields,
        };

        ResolvedConfig {
            effective,
            provenance,
        }
    }
}

impl ResolvedConfig<EffectiveMediaConfig> {
    /// Apply BYOK desktop vision defaults (`1280 px` longest edge, JPEG Q76, 4:2:0)
    /// only to fields still at [`ConfigLayer::Default`]. Any explicit user
    /// override—including `0` to disable scaling or explicit `S444`—is preserved untouched.
    #[must_use]
    pub fn with_byok_vision_defaults(mut self) -> Self {
        let is_default = |key: &str| {
            self.provenance
                .get(key)
                .copied()
                .unwrap_or(ConfigLayer::Default)
                == ConfigLayer::Default
        };
        if is_default("media.max_edge")
            && is_default("media.max_width")
            && is_default("media.max_height")
        {
            self.effective.max_edge = Some(DEFAULT_BYOK_VISION_MAX_EDGE);
        }
        if is_default("media.jpeg_quality") {
            self.effective.jpeg_quality = DEFAULT_BYOK_JPEG_QUALITY;
        }
        if is_default("media.jpeg_subsampling") {
            self.effective.jpeg_subsampling = DEFAULT_BYOK_JPEG_SUBSAMPLING;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_layer_precedence_and_zero_unbounds_dimension() {
        let mut channels = BTreeMap::new();
        channels.insert(
            "kiki_bridge".to_owned(),
            ChannelOverride {
                media: MediaPatch {
                    max_width: Some(1280),
                    max_height: Some(900),
                    format: Some(ImageFormat::Png),
                    ..Default::default()
                },
                a11y: A11yPatch {
                    max_depth: Some(6),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let resolver = ConfigResolver::new(
            MediaPatch {
                max_width: Some(1920),
                max_height: Some(1080),
                jpeg_quality: Some(80),
                ..Default::default()
            },
            A11yPatch {
                max_nodes: Some(32),
                ..Default::default()
            },
            channels,
        );

        let provider = MediaPatch {
            jpeg_quality: Some(90),
            ..Default::default()
        };
        let call = MediaPatch {
            max_width: Some(0), // Explicitly disable width limit (native)
            png_filter: Some(PngFilter::Adaptive),
            ..Default::default()
        };
        let resolved = resolver
            .resolve_media_with_sources(Some("kiki_bridge"), Some(&provider), Some(&call))
            .expect("valid media config");

        assert_eq!(resolved.effective.max_width, None);
        assert_eq!(resolved.effective.max_height, Some(900));
        assert_eq!(resolved.effective.format, ImageFormat::Png);
        assert_eq!(resolved.effective.jpeg_quality, 90);
        assert_eq!(resolved.effective.png_filter, PngFilter::Adaptive);
        assert_eq!(resolved.effective.resize_filter, ResizeFilter::FastBilinear);
        assert_eq!(resolved.provenance["media.max_width"], ConfigLayer::Request);
        assert_eq!(resolved.provenance["media.max_height"], ConfigLayer::Channel);
        assert_eq!(resolved.provenance["media.jpeg_quality"], ConfigLayer::Channel);
        assert_eq!(resolved.provenance["media.resize_filter"], ConfigLayer::Default);

        let a11y = resolver
            .resolve_a11y_with_sources(
                Some("kiki_bridge"),
                Some(&A11yPatch {
                    max_nodes: Some(12),
                    ..Default::default()
                }),
            )
            .expect("valid a11y config");
        assert_eq!(a11y.effective.max_depth, 6);
        assert_eq!(a11y.effective.max_nodes, 12);
        assert_eq!(a11y.provenance["a11y.max_depth"], ConfigLayer::Channel);
        assert_eq!(a11y.provenance["a11y.max_nodes"], ConfigLayer::Request);
        assert_eq!(a11y.provenance["a11y.timeout_ms"], ConfigLayer::Default);
    }

    #[test]
    fn rejects_invalid_quality_and_refresh_mode() {
        let resolver = ConfigResolver::default();
        for invalid in [0u8, 101u8] {
            let err = resolver
                .resolve_media(
                    None,
                    None,
                    Some(&MediaPatch {
                        jpeg_quality: Some(invalid),
                        ..Default::default()
                    }),
                )
                .expect_err("out-of-range quality must fail");
            assert!(matches!(
                err,
                ConfigResolveError::OutOfRange {
                    field: "media.jpeg_quality",
                    ..
                }
            ));
        }
        for valid in [1u8, 82u8, 96u8, 98u8, 100u8] {
            let eff = resolver
                .resolve_media(
                    None,
                    None,
                    Some(&MediaPatch {
                        jpeg_quality: Some(valid),
                        ..Default::default()
                    }),
                )
                .expect("quality 1..=100 must succeed");
            assert_eq!(eff.jpeg_quality, valid);
        }

        assert!(RefreshMode::Auto.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 60 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 360 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 1000 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 0 }.validate().is_ok(), "0 aliases auto");
        assert!(RefreshMode::Fixed { hz: 1001 }.validate().is_err());
    }

    #[test]
    fn media_transform_bridges_cleanly_into_config_resolver() {
        let mut ui_media = MediaTransformConfig::default();
        ui_media.max_edge_px = 1440;
        ui_media.channel_overrides.insert(
            "ego".into(),
            MediaTransformOverrides {
                max_width: Some(None),
                jpeg_quality: Some(100),
                ..Default::default()
            },
        );
        let eff = ui_media
            .to_config_resolver()
            .resolve_media(Some("ego"), None, None)
            .expect("bridged media config");
        assert_eq!(eff.max_edge, Some(1440));
        assert_eq!(eff.max_width, None);
        assert_eq!(eff.jpeg_quality, 100);
    }

    #[test]
    fn explicit_default_valued_ui_media_transform_is_preserved_distinct_from_omitted() {
        // Default-constructed (omitted `[ui.media_transform]` section) leaves max_edge unbounded.
        let omitted = MediaTransformConfig::default();
        let omitted_eff = omitted
            .to_config_resolver()
            .resolve_media(Some("byok"), None, None)
            .expect("omitted default resolves");
        assert_eq!(omitted_eff.max_edge, None);

        // Explicitly deserialized `max_edge_px = 1920` (matching the UI default value)
        // must remain active as a Global override rather than collapsing to None.
        let explicit: MediaTransformConfig =
            serde_json::from_str(r#"{"max_edge_px": 1920, "jpeg_quality": 82, "format": "jpeg"}"#)
                .expect("deserialize explicit MediaTransformConfig");
        assert_eq!(explicit, MediaTransformConfig::default());
        let resolved = explicit
            .to_config_resolver()
            .resolve_media_with_sources(Some("byok"), None, None)
            .expect("explicit 1920 resolves");
        assert_eq!(resolved.effective.max_edge, Some(1920));
        assert_eq!(resolved.effective.jpeg_quality, 82);
        assert_eq!(resolved.effective.format, ImageFormat::Jpeg);
        assert_eq!(resolved.provenance["media.max_edge"], ConfigLayer::Global);
        assert_eq!(resolved.provenance["media.jpeg_quality"], ConfigLayer::Global);
        assert_eq!(resolved.provenance["media.format"], ConfigLayer::Global);
    }

    #[test]
    fn byok_vision_defaults_apply_1280_q76_s420_when_unset_and_honor_explicit_overrides() {
        // 1. Completely unset -> defaults to 1280px longest edge, JPEG Q76, 4:2:0 subsampling.
        let unset = ConfigResolver::default()
            .resolve_media_with_sources(Some("byok"), None, None)
            .expect("unset resolves")
            .with_byok_vision_defaults();
        assert_eq!(unset.effective.max_edge, Some(DEFAULT_BYOK_VISION_MAX_EDGE));
        assert_eq!(unset.effective.max_size(), Some((1280, 1280)));
        assert_eq!(unset.effective.jpeg_quality, DEFAULT_BYOK_JPEG_QUALITY);
        assert_eq!(unset.effective.jpeg_quality, 76);
        assert_eq!(unset.effective.jpeg_subsampling, JpegSubsampling::S420);
        assert_eq!(
            EffectiveMediaConfig::default_byok_vision(),
            unset.effective
        );

        // 2. Explicit max_edge = 0 at global or channel layer -> unbounded (None).
        let explicit_zero_global = ConfigResolver::new(
            MediaPatch {
                max_edge: Some(0),
                jpeg_subsampling: Some(JpegSubsampling::S444),
                ..Default::default()
            },
            A11yPatch::default(),
            BTreeMap::new(),
        )
        .resolve_media_with_sources(Some("byok"), None, None)
        .expect("explicit zero global resolves")
        .with_byok_vision_defaults();
        assert_eq!(explicit_zero_global.effective.max_edge, None);
        assert_eq!(explicit_zero_global.effective.max_size(), None);
        assert_eq!(
            explicit_zero_global.effective.jpeg_quality,
            DEFAULT_BYOK_JPEG_QUALITY
        );
        assert_eq!(
            explicit_zero_global.effective.jpeg_subsampling,
            JpegSubsampling::S444
        );

        let mut channels = BTreeMap::new();
        channels.insert(
            "byok".to_owned(),
            ChannelOverride {
                media: MediaPatch {
                    max_edge: Some(0),
                    jpeg_quality: Some(95),
                    jpeg_subsampling: Some(JpegSubsampling::S444),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let explicit_zero_channel = ConfigResolver::new(
            MediaPatch {
                max_edge: Some(1920),
                ..Default::default()
            },
            A11yPatch::default(),
            channels,
        )
        .resolve_media_with_sources(Some("byok"), None, None)
        .expect("explicit zero channel resolves")
        .with_byok_vision_defaults();
        assert_eq!(explicit_zero_channel.effective.max_edge, None);
        assert_eq!(explicit_zero_channel.effective.max_size(), None);
        assert_eq!(explicit_zero_channel.effective.jpeg_quality, 95);
        assert_eq!(
            explicit_zero_channel.effective.jpeg_subsampling,
            JpegSubsampling::S444
        );

        // 3. Explicit request-layer override beats BYOK defaults.
        let explicit_request = ConfigResolver::default()
            .resolve_media_with_sources(
                Some("byok"),
                None,
                Some(&MediaPatch {
                    max_edge: Some(1600),
                    jpeg_quality: Some(88),
                    jpeg_subsampling: Some(JpegSubsampling::S444),
                    ..Default::default()
                }),
            )
            .expect("explicit request resolves")
            .with_byok_vision_defaults();
        assert_eq!(explicit_request.effective.max_edge, Some(1600));
        assert_eq!(explicit_request.effective.jpeg_quality, 88);
        assert_eq!(
            explicit_request.effective.jpeg_subsampling,
            JpegSubsampling::S444
        );

        // 4. Explicit max_width only -> do not shrink with default max_edge 1280.
        let width_only = ConfigResolver::new(
            MediaPatch {
                max_width: Some(1920),
                ..Default::default()
            },
            A11yPatch::default(),
            BTreeMap::new(),
        )
        .resolve_media_with_sources(Some("byok"), None, None)
        .expect("width only resolves")
        .with_byok_vision_defaults();
        assert_eq!(width_only.effective.max_edge, None);
        assert_eq!(width_only.effective.max_size(), Some((1920, u32::MAX)));
        assert_eq!(width_only.effective.jpeg_subsampling, JpegSubsampling::S420);
    }

    #[test]
    fn form_a_default_media_is_isolated_from_byok_vision_defaults() {
        let form_a_default = EffectiveMediaConfig::default();
        assert_eq!(form_a_default.max_edge, None);
        assert_eq!(form_a_default.max_size(), None);
        assert_eq!(form_a_default.jpeg_quality, DEFAULT_JPEG_QUALITY);
        assert_eq!(form_a_default.jpeg_quality, 85);
        assert_eq!(form_a_default.jpeg_subsampling, JpegSubsampling::S444);

        let kiki_bridge_resolved = ConfigResolver::default()
            .resolve_media(Some("kiki_bridge"), None, None)
            .expect("kiki_bridge default resolves");
        assert_eq!(kiki_bridge_resolved, form_a_default);
    }

    #[test]
    fn vision_a11y_settings_defaults_zero_disable_and_backward_compat() {
        let def: VisionA11ySettings = serde_json::from_str("{}").expect("empty object uses defaults");
        assert_eq!(def, VisionA11ySettings::default());
        assert!(def.is_active());
        let budget = def.effective_budget().expect("active budget");
        assert_eq!(budget.max_nodes, 40);
        assert_eq!(budget.max_depth, 4);
        assert_eq!(budget.text_cap_chars, 80);
        assert_eq!(budget.timeout_ms, 180);

        // Setting enabled=false or any core budget field to 0 disables vision UIA.
        assert!(!VisionA11ySettings::disabled().is_active());
        assert!(VisionA11ySettings::disabled().effective_budget().is_none());

        for raw in [
            r#"{"enabled": false}"#,
            r#"{"max_nodes": 0}"#,
            r#"{"max_depth": 0}"#,
            r#"{"timeout_ms": 0}"#,
        ] {
            let parsed: VisionA11ySettings = serde_json::from_str(raw).expect("parse zero/disabled");
            assert!(!parsed.is_active(), "expected disabled for {raw}");
            assert!(parsed.effective_budget().is_none(), "expected None budget for {raw}");
        }

        // Custom compact values are honored cleanly.
        let custom: VisionA11ySettings = serde_json::from_str(
            r#"{"max_nodes": 24, "max_depth": 3, "text_cap_chars": 60, "timeout_ms": 120}"#,
        )
        .expect("parse custom");
        let custom_budget = custom.effective_budget().expect("custom budget");
        assert_eq!(custom_budget.max_nodes, 24);
        assert_eq!(custom_budget.max_depth, 3);
        assert_eq!(custom_budget.text_cap_chars, 60);
        assert_eq!(custom_budget.timeout_ms, 120);
    }
}
