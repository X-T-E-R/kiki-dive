//! Product contracts. The standalone ASR worker uses only the framed wire protocol.

#[cfg(feature = "product")]
pub mod atomic_file;
#[cfg(feature = "delivery")]
pub mod delivery;
#[cfg(feature = "product")]
pub mod runtime_event;
#[cfg(feature = "product")]
pub mod settings;
pub mod transcribe_wire;
#[cfg(feature = "delivery")]
pub mod voice_hub;

#[cfg(feature = "delivery")]
pub use delivery::{
    ArtifactKind, AudioInputPatch, BacklogPolicy, ChannelDeliveryOverride, DeliveryMode, DeliveryPatch,
    DeliverySeverity, DeliveryValidationError, DuplexMode, DuplexPatch, EffectiveAudioInput, EffectiveDelivery,
    EffectiveDuplex, EffectiveSinks, EffectiveTts, MAX_OPUS_BITRATE_BPS, MIN_OPUS_BITRATE_BPS,
    MIN_WINDOW_METADATA_BYTES, MicMode, RedactPolicy, SinksPatch, TtsBackendKind, TtsPatch, TtsProfileConfig,
    TtsResponseFormat, UserMessageItem, UserMessageWindow, resolve_audio_input_with_sources,
    resolve_delivery_with_sources, sanitize_preserving_whitespace, sanitize_user_message_window,
};
#[cfg(feature = "product")]
pub use runtime_event::{
    PluginManifest, PluginPlacement, PluginSettingField, PluginSettingType, PluginSettings, PluginSlot, PluginTier,
    REPLACEABLE_NATIVE_FEEDBACK_KEYS, RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic, effective_native_feedback,
    looks_like_secret_text, mask_secret_last4, redact_inline_tokens, sanitize_browser_summary, sanitize_text_event,
};
#[cfg(feature = "product")]
pub use settings::{
    ByokVisionDefaults, ChannelOverride, DEFAULT_BYOK_JPEG_QUALITY, DEFAULT_BYOK_JPEG_SUBSAMPLING,
    DEFAULT_BYOK_VISION_MAX_EDGE, DEFAULT_VISION_A11Y_MAX_DEPTH, DEFAULT_VISION_A11Y_MAX_NODES,
    DEFAULT_VISION_A11Y_TEXT_CAP_CHARS, DEFAULT_VISION_A11Y_TIMEOUT_MS, DEFAULT_VISION_HISTORY_HIGH_WATER,
    DEFAULT_VISION_HISTORY_LOW_WATER, ThinkingPolicyMode, VisionA11ySettings, VisionHistoryHysteresisConfig,
    default_byok_vision,
};
