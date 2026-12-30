use divekit_contract::{
    A11Y_MAX_DEPTH_CAP, A11Y_MAX_NODES_CAP, ConfigLayer, EffectiveA11yConfig, EffectiveMediaConfig, JpegSubsampling,
    ResolvedConfig,
};
use serde::{Deserialize, Serialize};

/// Default longest-edge cap (pixels) for BYOK desktop vision observations when
/// no layer explicitly configures any dimension bound (including `0`).
pub const DEFAULT_BYOK_VISION_MAX_EDGE: u32 = 1280;
/// Default JPEG quality for BYOK desktop vision observations when no layer
/// overrides `media.jpeg_quality`.
pub const DEFAULT_BYOK_JPEG_QUALITY: u8 = 76;
/// Default JPEG chroma subsampling for BYOK desktop vision observations when no
/// layer overrides `media.jpeg_subsampling`.
pub const DEFAULT_BYOK_JPEG_SUBSAMPLING: JpegSubsampling = JpegSubsampling::S420;
/// Default compact UIA traversal depth budget in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_MAX_DEPTH: u32 = 4;
/// Default compact UIA returned node budget in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_MAX_NODES: u32 = 40;
/// Default compact UIA per-field text truncation cap in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_TEXT_CAP_CHARS: usize = 80;
/// Default compact UIA snapshot timeout in milliseconds in BYOK vision mode.
pub const DEFAULT_VISION_A11Y_TIMEOUT_MS: u64 = 180;

/// Default media budget for BYOK desktop vision turns (`1280 px` longest
/// edge, JPEG Q76, 4:2:0 subsampling) when no explicit user override is present.
#[must_use]
pub fn default_byok_vision() -> EffectiveMediaConfig {
    EffectiveMediaConfig {
        max_edge: Some(DEFAULT_BYOK_VISION_MAX_EDGE),
        jpeg_quality: DEFAULT_BYOK_JPEG_QUALITY,
        jpeg_subsampling: DEFAULT_BYOK_JPEG_SUBSAMPLING,
        ..EffectiveMediaConfig::default()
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

/// Per-channel override table (`[channels.<name>]` in `config.toml`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelOverride {
    #[serde(flatten)]
    pub device: divekit_contract::ChannelOverride,
    #[cfg(feature = "delivery")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<crate::delivery::DeliveryPatch>,
    #[cfg(feature = "delivery")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_input: Option<crate::delivery::AudioInputPatch>,
}

pub trait ByokVisionDefaults {
    #[must_use]
    fn with_byok_vision_defaults(self) -> Self;
}

impl ByokVisionDefaults for ResolvedConfig<EffectiveMediaConfig> {
    /// Apply BYOK desktop vision defaults (`1280 px` longest edge, JPEG Q76, 4:2:0)
    /// only to fields still at [`ConfigLayer::Default`]. Any explicit user
    /// override—including `0` to disable scaling or explicit `S444`—is preserved untouched.
    fn with_byok_vision_defaults(mut self) -> Self {
        let is_default =
            |key: &str| self.provenance.get(key).copied().unwrap_or(ConfigLayer::Default) == ConfigLayer::Default;
        if is_default("media.max_edge") && is_default("media.max_width") && is_default("media.max_height") {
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

    use divekit_contract::{A11yPatch, ConfigResolver, DEFAULT_JPEG_QUALITY, MediaPatch};
    use std::collections::BTreeMap;

    #[cfg(feature = "delivery")]
    #[test]
    fn split_channel_flat_wire_keeps_product_and_sdk_settings() {
        let json = serde_json::json!({"media":{"max_edge":0}, "a11y":{"max_depth":3},
            "delivery":{"mode":"sync_with_audio"},"audio_input":{}});
        let channel: ChannelOverride = serde_json::from_value(json).unwrap();
        assert_eq!(channel.device.media.max_edge, Some(0));
        assert_eq!(channel.device.a11y.max_depth, Some(3));
        let saved = serde_json::to_value(channel).unwrap();
        assert_eq!(saved["media"]["max_edge"], 0);
        assert_eq!(saved["delivery"]["mode"], "sync_with_audio");
        assert!(saved["audio_input"].is_object());
        assert!(saved.get("device").is_none());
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
        assert_eq!(default_byok_vision(), unset.effective);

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
        assert_eq!(explicit_zero_global.effective.jpeg_quality, DEFAULT_BYOK_JPEG_QUALITY);
        assert_eq!(explicit_zero_global.effective.jpeg_subsampling, JpegSubsampling::S444);

        let mut channels = BTreeMap::new();
        channels.insert(
            "byok".to_owned(),
            divekit_contract::ChannelOverride {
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
        assert_eq!(explicit_zero_channel.effective.jpeg_subsampling, JpegSubsampling::S444);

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
        assert_eq!(explicit_request.effective.jpeg_subsampling, JpegSubsampling::S444);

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
        let custom: VisionA11ySettings =
            serde_json::from_str(r#"{"max_nodes": 24, "max_depth": 3, "text_cap_chars": 60, "timeout_ms": 120}"#)
                .expect("parse custom");
        let custom_budget = custom.effective_budget().expect("custom budget");
        assert_eq!(custom_budget.max_nodes, 24);
        assert_eq!(custom_budget.max_depth, 3);
        assert_eq!(custom_budget.text_cap_chars, 60);
        assert_eq!(custom_budget.timeout_ms, 120);
    }
}
