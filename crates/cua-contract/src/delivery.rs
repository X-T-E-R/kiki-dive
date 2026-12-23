//! Full-build user-message delivery, TTS, audio-input, and duplex-gate contracts.
//!
//! Strictly gated behind the default-off `delivery` feature so the model-free bridge
//! (`cua-kiki-bridge` and `deskdive --no-default-features`) stays zero-polluted.
//! All enums, defaults, four-layer resolution rules, and hard validation bounds
//! follow the user-message delivery contract §2–§4 verbatim.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::runtime_event::{ConfigLayer, ResolvedConfig, looks_like_secret_text};

/// Minimum metadata overhead reserved in `visible_bytes` alongside one max-sized message.
pub const MIN_WINDOW_METADATA_BYTES: usize = 64;

/// Hard floor for `opus_bitrate_bps`.
pub const MIN_OPUS_BITRATE_BPS: u32 = 6_000;
/// Hard ceiling for `opus_bitrate_bps`.
pub const MAX_OPUS_BITRATE_BPS: u32 = 510_000;

/// User-selected text/audio presentation mode for `send_user_message`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    TextOnly,
    AsyncTextFirst,
    SyncWithAudio,
    AudioOnly,
}

/// Queueing policy for ordinary (`continue_work: true, severity: normal`) progress messages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogPolicy {
    #[default]
    SupersedeProgress,
    Queue,
}

/// Severity of a user message. `Alert` is protected regardless of `continue_work`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "delivery-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeliverySeverity {
    #[default]
    Normal,
    Alert,
}

/// Structured artifact surface kind aligned with `nb-speak` protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "delivery-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Code,
    Markdown,
    Diff,
    Table,
}

/// Configured TTS synthesis backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsBackendKind {
    #[default]
    Disabled,
    Winrt,
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    #[serde(rename = "voice_hub")]
    VoiceHub,
    Elevenlabs,
    Bridge,
}

/// Explicit response format negotiated with an OpenAI-compatible TTS endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsResponseFormat {
    #[default]
    Pcm,
    Wav,
    Mp3,
}

/// User-selected microphone input mode (independent of `delivery.mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicMode {
    #[default]
    Off,
    Ptt,
    Continuous,
}

/// Anti-self-excitation duplex mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplexMode {
    #[default]
    Gate,
    AecDuplex,
}

/// Outbound redaction level for sinks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactPolicy {
    #[default]
    Strict,
    Standard,
}

/// One visible entry projected onto the read-only `user.message` runtime event window.
///
/// Deliberately carries no `mode`, `turn_id`, `shown`, `audio_url`, `speaking`,
/// raw tool args, or artifact body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserMessageItem {
    Progress { id: String, text: String },
    Final { id: String, text: String },
    Alert { id: String, text: String },
    Artifact { id: String, title: String },
}

impl UserMessageItem {
    pub fn id(&self) -> &str {
        match self {
            Self::Progress { id, .. }
            | Self::Final { id, .. }
            | Self::Alert { id, .. }
            | Self::Artifact { id, .. } => id,
        }
    }

    pub fn numeric_id(&self) -> Option<u64> {
        self.id().parse::<u64>().ok()
    }

    pub fn projected_bytes(&self) -> usize {
        match self {
            Self::Progress { id, text }
            | Self::Final { id, text }
            | Self::Alert { id, text } => id.len() + text.len(),
            Self::Artifact { id, title } => id.len() + title.len(),
        }
    }
}

/// Full-window replacement frame emitted on `RuntimeEventTopic::UserMessage`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMessageWindow {
    pub items: Vec<UserMessageItem>,
}

/// Named global TTS endpoint/voice profile (trusted global config only;
/// channel/call patches may only select an approved profile name).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsProfileConfig {
    pub backend: TtsBackendKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(default)]
    pub format: TtsResponseFormat,
    /// Explicitly verified as 24 kHz mono s16le streaming PCM.
    #[serde(default)]
    pub verified_pcm_24k_stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_ref: Option<String>,
}

/// Sparse patch for `[delivery.tts]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<TtsBackendKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_parallelism: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_pcm_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_audio_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuffer_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffered_ms_per_job: Option<u64>,
}

/// Effective resolved `[delivery.tts]` configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveTts {
    pub backend: TtsBackendKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub local_fallback: bool,
    pub output_device: String,
    pub synthesis_parallelism: usize,
    pub first_pcm_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    pub start_deadline_ms: u64,
    pub max_audio_ms: u64,
    pub max_response_bytes: usize,
    pub prebuffer_ms: u64,
    pub buffered_ms_per_job: u64,
}

impl Default for EffectiveTts {
    fn default() -> Self {
        Self {
            backend: TtsBackendKind::Disabled,
            profile: None,
            local_fallback: false,
            output_device: "default".to_owned(),
            synthesis_parallelism: 2,
            first_pcm_timeout_ms: 15_000,
            stream_idle_timeout_ms: 10_000,
            start_deadline_ms: 60_000,
            max_audio_ms: 30_000,
            max_response_bytes: 2_097_152,
            prebuffer_ms: 40,
            buffered_ms_per_job: 240,
        }
    }
}

/// Sparse patch for `[delivery.sinks]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SinksPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redact: Option<RedactPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toast: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chime: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub im: Option<bool>,
}

/// Effective resolved `[delivery.sinks]` configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSinks {
    pub redact: RedactPolicy,
    pub toast: bool,
    pub chime: bool,
    pub webhook: bool,
    pub im: bool,
}

impl Default for EffectiveSinks {
    fn default() -> Self {
        Self {
            redact: RedactPolicy::Strict,
            toast: false,
            chime: false,
            webhook: false,
            im: false,
        }
    }
}

/// Sparse patch for `[delivery]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeliveryPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<DeliveryMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog: Option<BacklogPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_hold_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_min_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_dedupe_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_text_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_artifact_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_reserve: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_items: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_readout: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_match_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts: Option<TtsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sinks: Option<SinksPatch>,
}

/// Effective resolved `[delivery]` configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveDelivery {
    /// Requested delivery mode before global TTS-disabled / mute downgrade.
    pub configured_mode: DeliveryMode,
    /// Actual effective mode (always `TextOnly` when `tts.backend == Disabled` or muted).
    pub mode: DeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_downgrade_reason: Option<String>,
    pub backlog: BacklogPolicy,
    pub sync_hold_timeout_ms: u64,
    pub progress_ttl_ms: u64,
    pub progress_min_interval_ms: u64,
    pub progress_dedupe_ms: u64,
    pub max_text_bytes: usize,
    pub max_artifact_bytes: usize,
    pub pending_limit: usize,
    pub protected_reserve: usize,
    pub visible_items: usize,
    pub visible_bytes: usize,
    pub label_readout: bool,
    pub label_match_ms: u64,
    pub tts: EffectiveTts,
    pub sinks: EffectiveSinks,
}

impl Default for EffectiveDelivery {
    fn default() -> Self {
        Self {
            configured_mode: DeliveryMode::TextOnly,
            mode: DeliveryMode::TextOnly,
            mode_downgrade_reason: None,
            backlog: BacklogPolicy::SupersedeProgress,
            sync_hold_timeout_ms: 6_000,
            progress_ttl_ms: 0,
            progress_min_interval_ms: 0,
            progress_dedupe_ms: 0,
            max_text_bytes: 4_096,
            max_artifact_bytes: 32_768,
            pending_limit: 16,
            protected_reserve: 4,
            visible_items: 12,
            visible_bytes: 16_384,
            label_readout: false,
            label_match_ms: 2_000,
            tts: EffectiveTts::default(),
            sinks: EffectiveSinks::default(),
        }
    }
}

/// Sparse patch for `[audio_input.duplex]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuplexPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<DuplexMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barge_in: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo_tail_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_window_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_voiced_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_max_gap_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_preroll_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_end_rms_ratio_pct: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_priority_hold_ms: Option<u64>,
}

/// Effective resolved `[audio_input.duplex]` configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveDuplex {
    pub mode: DuplexMode,
    pub barge_in: bool,
    pub gate_timeout_ms: u64,
    pub echo_tail_ms: u64,
    pub onset_window_ms: u64,
    pub onset_voiced_ms: u64,
    pub onset_max_gap_ms: u64,
    pub clean_preroll_ms: u64,
    pub near_end_rms_ratio_pct: u32,
    pub mic_priority_hold_ms: u64,
}

impl Default for EffectiveDuplex {
    fn default() -> Self {
        Self {
            mode: DuplexMode::AecDuplex,
            barge_in: true,
            gate_timeout_ms: 1_500,
            echo_tail_ms: 0,
            onset_window_ms: 10,
            onset_voiced_ms: 100,
            onset_max_gap_ms: 100,
            clean_preroll_ms: 300,
            near_end_rms_ratio_pct: 150,
            mic_priority_hold_ms: 400,
        }
    }
}

/// Sparse patch for `[audio_input]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioInputPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_mode: Option<MicMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptt_shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_while_typing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frame_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opus_bitrate_bps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplex: Option<DuplexPatch>,
}

/// Effective resolved `[audio_input]` configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveAudioInput {
    pub mic_mode: MicMode,
    pub mic_device: String,
    pub ptt_shortcut: String,
    pub system_audio: bool,
    pub system_device: String,
    pub pause_while_typing: bool,
    pub max_frame_age_ms: u64,
    pub opus_bitrate_bps: u32,
    pub duplex: EffectiveDuplex,
}

impl Default for EffectiveAudioInput {
    fn default() -> Self {
        Self {
            mic_mode: MicMode::Off,
            mic_device: "default".to_owned(),
            ptt_shortcut: String::new(),
            system_audio: false,
            system_device: "default".to_owned(),
            pause_while_typing: true,
            max_frame_age_ms: 60,
            opus_bitrate_bps: 32_000,
            duplex: EffectiveDuplex::default(),
        }
    }
}

/// Per-channel override table under `[channels.<name>]` — unified with
/// [`crate::settings::ChannelOverride`] (`media` + `a11y` + `delivery` + `audio_input`).
pub type ChannelDeliveryOverride = crate::settings::ChannelOverride;

/// Field-specific validation error returned by delivery & audio-input resolvers.
/// Invalid values are always rejected rather than silently clamped.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("invalid {field}: {reason}")]
pub struct DeliveryValidationError {
    pub field: String,
    pub reason: String,
}

impl DeliveryValidationError {
    pub fn new(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

fn validate_device_id(field: &str, value: &str) -> Result<(), DeliveryValidationError> {
    if value.trim().is_empty() || value.chars().any(|c| c.is_control()) {
        return Err(DeliveryValidationError::new(
            field,
            "must be non-empty and contain no control characters",
        ));
    }
    Ok(())
}

impl EffectiveDelivery {
    /// Strict validation of all §4 bounds; never silently clamps.
    pub fn validate(&self) -> Result<(), DeliveryValidationError> {
        if self.max_text_bytes == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.max_text_bytes",
                "must be greater than 0",
            ));
        }
        if self.max_artifact_bytes == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.max_artifact_bytes",
                "must be greater than 0",
            ));
        }
        if self.pending_limit == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.pending_limit",
                "must be greater than 0",
            ));
        }
        if self.protected_reserve >= self.pending_limit {
            return Err(DeliveryValidationError::new(
                "delivery.protected_reserve",
                "must be strictly less than delivery.pending_limit",
            ));
        }
        if self.visible_items == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.visible_items",
                "must be greater than 0",
            ));
        }
        let min_visible_bytes = self
            .max_text_bytes
            .saturating_add(MIN_WINDOW_METADATA_BYTES);
        if self.visible_bytes < min_visible_bytes {
            return Err(DeliveryValidationError::new(
                "delivery.visible_bytes",
                format!("must be at least max_text_bytes + {MIN_WINDOW_METADATA_BYTES} ({min_visible_bytes})"),
            ));
        }
        if self.tts.synthesis_parallelism == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.tts.synthesis_parallelism",
                "must be greater than 0",
            ));
        }
        // `0` explicitly disables `first_pcm_timeout_ms`, `stream_idle_timeout_ms`,
        // `start_deadline_ms`, and `sync_hold_timeout_ms`. When both `sync_hold_timeout_ms`
        // and `start_deadline_ms` are active (> 0), hold must not exceed start deadline.
        if self.sync_hold_timeout_ms > 0
            && self.tts.start_deadline_ms > 0
            && self.sync_hold_timeout_ms > self.tts.start_deadline_ms
        {
            return Err(DeliveryValidationError::new(
                "delivery.sync_hold_timeout_ms",
                "must not exceed delivery.tts.start_deadline_ms",
            ));
        }
        // `max_audio_ms == 0` and `max_response_bytes == 0` explicitly mean unlimited
        // (matching custom script/API and long-form local TTS paths; chunked backpressure
        // bounds memory without truncating synthesis).
        // `prebuffer_ms == 0` means auto/default prebuffer; only the upper bound
        // relative to the per-job buffered budget is enforced.
        if self.tts.buffered_ms_per_job == 0 {
            return Err(DeliveryValidationError::new(
                "delivery.tts.buffered_ms_per_job",
                "must be greater than 0",
            ));
        }
        if self.tts.prebuffer_ms > self.tts.buffered_ms_per_job {
            return Err(DeliveryValidationError::new(
                "delivery.tts.prebuffer_ms",
                "must not exceed delivery.tts.buffered_ms_per_job",
            ));
        }
        validate_device_id("delivery.tts.output_device", &self.tts.output_device)?;
        if let Some(profile) = self.tts.profile.as_deref() {
            if profile.trim().is_empty() || profile.chars().any(|c| c.is_control()) {
                return Err(DeliveryValidationError::new(
                    "delivery.tts.profile",
                    "must be non-empty without control characters",
                ));
            }
        }
        if matches!(
            self.tts.backend,
            TtsBackendKind::Elevenlabs | TtsBackendKind::Bridge
        ) {
            return Err(DeliveryValidationError::new(
                "delivery.tts.backend",
                "selected TTS backend is not installed in this build",
            ));
        }
        if self.sinks.toast {
            return Err(DeliveryValidationError::new(
                "delivery.sinks.toast",
                "toast sink backend is not installed",
            ));
        }
        if self.sinks.chime {
            return Err(DeliveryValidationError::new(
                "delivery.sinks.chime",
                "chime sink backend is not installed",
            ));
        }
        if self.sinks.webhook {
            return Err(DeliveryValidationError::new(
                "delivery.sinks.webhook",
                "webhook sink backend is not installed",
            ));
        }
        if self.sinks.im {
            return Err(DeliveryValidationError::new(
                "delivery.sinks.im",
                "im sink backend is not installed",
            ));
        }
        Ok(())
    }
}

impl EffectiveAudioInput {
    /// Validate §4 audio-input and duplex bounds.
    ///
    /// Full-duplex `DuplexMode::AecDuplex` and `echo_tail_ms == 0` are freely configurable
    /// (for headphones and unconstrained barge-in) without requiring loopback hardware gating.
    pub fn validate(&self, _aec_hardware_verified: bool) -> Result<(), DeliveryValidationError> {
        validate_device_id("audio_input.mic_device", &self.mic_device)?;
        validate_device_id("audio_input.system_device", &self.system_device)?;
        if self.ptt_shortcut.chars().any(|c| c.is_control()) {
            return Err(DeliveryValidationError::new(
                "audio_input.ptt_shortcut",
                "must not contain control characters",
            ));
        }
        if self.max_frame_age_ms < 20 {
            return Err(DeliveryValidationError::new(
                "audio_input.max_frame_age_ms",
                "must be at least 20 ms (one 20 ms frame)",
            ));
        }
        if !(MIN_OPUS_BITRATE_BPS..=MAX_OPUS_BITRATE_BPS).contains(&self.opus_bitrate_bps) {
            return Err(DeliveryValidationError::new(
                "audio_input.opus_bitrate_bps",
                format!("must be within {MIN_OPUS_BITRATE_BPS}..={MAX_OPUS_BITRATE_BPS}"),
            ));
        }
        // `gate_timeout_ms == 0` disables the hard gate timeout; `echo_tail_ms == 0` disables
        // post-playback echo tail delay for full-duplex / headset usage.
        if self.duplex.onset_window_ms == 0 {
            return Err(DeliveryValidationError::new(
                "audio_input.duplex.onset_window_ms",
                "must be greater than 0",
            ));
        }
        if self.duplex.onset_voiced_ms == 0 {
            return Err(DeliveryValidationError::new(
                "audio_input.duplex.onset_voiced_ms",
                "must be greater than 0",
            ));
        }
        if self.duplex.near_end_rms_ratio_pct < 100 {
            return Err(DeliveryValidationError::new(
                "audio_input.duplex.near_end_rms_ratio_pct",
                "must be at least 100%",
            ));
        }
        Ok(())
    }
}

fn init_delivery_provenance() -> BTreeMap<String, ConfigLayer> {
    let keys = [
        "delivery.mode",
        "delivery.backlog",
        "delivery.sync_hold_timeout_ms",
        "delivery.progress_ttl_ms",
        "delivery.progress_min_interval_ms",
        "delivery.progress_dedupe_ms",
        "delivery.max_text_bytes",
        "delivery.max_artifact_bytes",
        "delivery.pending_limit",
        "delivery.protected_reserve",
        "delivery.visible_items",
        "delivery.visible_bytes",
        "delivery.label_readout",
        "delivery.label_match_ms",
        "delivery.tts.backend",
        "delivery.tts.profile",
        "delivery.tts.local_fallback",
        "delivery.tts.output_device",
        "delivery.tts.synthesis_parallelism",
        "delivery.tts.first_pcm_timeout_ms",
        "delivery.tts.stream_idle_timeout_ms",
        "delivery.tts.start_deadline_ms",
        "delivery.tts.max_audio_ms",
        "delivery.tts.max_response_bytes",
        "delivery.tts.prebuffer_ms",
        "delivery.tts.buffered_ms_per_job",
        "delivery.sinks.redact",
        "delivery.sinks.toast",
        "delivery.sinks.chime",
        "delivery.sinks.webhook",
        "delivery.sinks.im",
    ];
    keys.into_iter()
        .map(|k| (k.to_owned(), ConfigLayer::Default))
        .collect()
}

fn apply_delivery_patch(
    effective: &mut EffectiveDelivery,
    provenance: &mut BTreeMap<String, ConfigLayer>,
    patch: &DeliveryPatch,
    layer: ConfigLayer,
) {
    macro_rules! set_opt {
        ($opt:expr, $dst:expr, $key:literal) => {
            if let Some(val) = $opt {
                $dst = val;
                provenance.insert($key.to_owned(), layer);
            }
        };
    }

    set_opt!(patch.mode, effective.configured_mode, "delivery.mode");
    set_opt!(patch.backlog, effective.backlog, "delivery.backlog");
    set_opt!(
        patch.sync_hold_timeout_ms,
        effective.sync_hold_timeout_ms,
        "delivery.sync_hold_timeout_ms"
    );
    set_opt!(
        patch.progress_ttl_ms,
        effective.progress_ttl_ms,
        "delivery.progress_ttl_ms"
    );
    set_opt!(
        patch.progress_min_interval_ms,
        effective.progress_min_interval_ms,
        "delivery.progress_min_interval_ms"
    );
    set_opt!(
        patch.progress_dedupe_ms,
        effective.progress_dedupe_ms,
        "delivery.progress_dedupe_ms"
    );
    set_opt!(
        patch.max_text_bytes,
        effective.max_text_bytes,
        "delivery.max_text_bytes"
    );
    set_opt!(
        patch.max_artifact_bytes,
        effective.max_artifact_bytes,
        "delivery.max_artifact_bytes"
    );
    set_opt!(
        patch.pending_limit,
        effective.pending_limit,
        "delivery.pending_limit"
    );
    set_opt!(
        patch.protected_reserve,
        effective.protected_reserve,
        "delivery.protected_reserve"
    );
    set_opt!(
        patch.visible_items,
        effective.visible_items,
        "delivery.visible_items"
    );
    set_opt!(
        patch.visible_bytes,
        effective.visible_bytes,
        "delivery.visible_bytes"
    );
    set_opt!(
        patch.label_readout,
        effective.label_readout,
        "delivery.label_readout"
    );
    set_opt!(
        patch.label_match_ms,
        effective.label_match_ms,
        "delivery.label_match_ms"
    );

    if let Some(tts) = &patch.tts {
        set_opt!(tts.backend, effective.tts.backend, "delivery.tts.backend");
        if let Some(profile) = &tts.profile {
            effective.tts.profile = Some(profile.clone());
            provenance.insert("delivery.tts.profile".to_owned(), layer);
        }
        set_opt!(
            tts.local_fallback,
            effective.tts.local_fallback,
            "delivery.tts.local_fallback"
        );
        if let Some(dev) = &tts.output_device {
            effective.tts.output_device = dev.clone();
            provenance.insert("delivery.tts.output_device".to_owned(), layer);
        }
        set_opt!(
            tts.synthesis_parallelism,
            effective.tts.synthesis_parallelism,
            "delivery.tts.synthesis_parallelism"
        );
        set_opt!(
            tts.first_pcm_timeout_ms,
            effective.tts.first_pcm_timeout_ms,
            "delivery.tts.first_pcm_timeout_ms"
        );
        set_opt!(
            tts.stream_idle_timeout_ms,
            effective.tts.stream_idle_timeout_ms,
            "delivery.tts.stream_idle_timeout_ms"
        );
        set_opt!(
            tts.start_deadline_ms,
            effective.tts.start_deadline_ms,
            "delivery.tts.start_deadline_ms"
        );
        set_opt!(
            tts.max_audio_ms,
            effective.tts.max_audio_ms,
            "delivery.tts.max_audio_ms"
        );
        set_opt!(
            tts.max_response_bytes,
            effective.tts.max_response_bytes,
            "delivery.tts.max_response_bytes"
        );
        set_opt!(
            tts.prebuffer_ms,
            effective.tts.prebuffer_ms,
            "delivery.tts.prebuffer_ms"
        );
        set_opt!(
            tts.buffered_ms_per_job,
            effective.tts.buffered_ms_per_job,
            "delivery.tts.buffered_ms_per_job"
        );
    }

    if let Some(sinks) = &patch.sinks {
        set_opt!(sinks.redact, effective.sinks.redact, "delivery.sinks.redact");
        set_opt!(sinks.toast, effective.sinks.toast, "delivery.sinks.toast");
        set_opt!(sinks.chime, effective.sinks.chime, "delivery.sinks.chime");
        set_opt!(
            sinks.webhook,
            effective.sinks.webhook,
            "delivery.sinks.webhook"
        );
        set_opt!(sinks.im, effective.sinks.im, "delivery.sinks.im");
    }
}

/// Resolve `[delivery]` across the 4 authoritative layers:
/// `Default -> Global -> channels.<name>.delivery -> trusted call_patch`.
///
/// Tracks explicit field provenance (including explicit `false`, `0`, or values
/// equal to defaults) and enforces every §4 hard validation rule without clamping.
/// When `tts.backend == Disabled` or `muted == true`, `effective.mode` resolves
/// to `DeliveryMode::TextOnly` (never leaving silent+textless `AudioOnly`).
pub fn resolve_delivery_with_sources(
    global: Option<&DeliveryPatch>,
    channels: &BTreeMap<String, ChannelDeliveryOverride>,
    channel_name: Option<&str>,
    call_patch: Option<&DeliveryPatch>,
    muted: bool,
) -> Result<ResolvedConfig<EffectiveDelivery>, DeliveryValidationError> {
    let mut effective = EffectiveDelivery::default();
    let mut provenance = init_delivery_provenance();

    if let Some(patch) = global {
        apply_delivery_patch(&mut effective, &mut provenance, patch, ConfigLayer::Global);
    }
    if let Some(ch_patch) = channel_name
        .and_then(|name| channels.get(name))
        .and_then(|entry| entry.delivery.as_ref())
    {
        apply_delivery_patch(&mut effective, &mut provenance, ch_patch, ConfigLayer::Channel);
    }
    if let Some(patch) = call_patch {
        apply_delivery_patch(&mut effective, &mut provenance, patch, ConfigLayer::Request);
    }

    // VoiceHub backends (local/custom scripts, HTTP APIs, audio.cpp, Sherpa) own their own
    // timeouts (including `timeoutMs = 0` unlimited). Never impose the 15s / 10s / 60s cloud
    // defaults unless the user/channel/request explicitly configured a timeout.
    if effective.tts.backend == TtsBackendKind::VoiceHub {
        if provenance.get("delivery.tts.first_pcm_timeout_ms") == Some(&ConfigLayer::Default) {
            effective.tts.first_pcm_timeout_ms = 0;
        }
        if provenance.get("delivery.tts.stream_idle_timeout_ms") == Some(&ConfigLayer::Default) {
            effective.tts.stream_idle_timeout_ms = 0;
        }
        if provenance.get("delivery.tts.start_deadline_ms") == Some(&ConfigLayer::Default) {
            effective.tts.start_deadline_ms = 0;
        }
    }

    if muted {
        if effective.configured_mode != DeliveryMode::TextOnly {
            effective.mode_downgrade_reason = Some("muted".to_owned());
        }
        effective.mode = DeliveryMode::TextOnly;
    } else if effective.tts.backend == TtsBackendKind::Disabled {
        if effective.configured_mode != DeliveryMode::TextOnly {
            effective.mode_downgrade_reason = Some("tts_backend_disabled".to_owned());
        }
        effective.mode = DeliveryMode::TextOnly;
    } else {
        effective.mode = effective.configured_mode;
        effective.mode_downgrade_reason = None;
    }

    effective.validate()?;

    Ok(ResolvedConfig {
        effective,
        provenance,
    })
}

fn init_audio_input_provenance() -> BTreeMap<String, ConfigLayer> {
    let keys = [
        "audio_input.mic_mode",
        "audio_input.mic_device",
        "audio_input.ptt_shortcut",
        "audio_input.system_audio",
        "audio_input.system_device",
        "audio_input.pause_while_typing",
        "audio_input.max_frame_age_ms",
        "audio_input.opus_bitrate_bps",
        "audio_input.duplex.mode",
        "audio_input.duplex.barge_in",
        "audio_input.duplex.gate_timeout_ms",
        "audio_input.duplex.echo_tail_ms",
        "audio_input.duplex.onset_window_ms",
        "audio_input.duplex.onset_voiced_ms",
        "audio_input.duplex.onset_max_gap_ms",
        "audio_input.duplex.clean_preroll_ms",
        "audio_input.duplex.near_end_rms_ratio_pct",
        "audio_input.duplex.mic_priority_hold_ms",
    ];
    keys.into_iter()
        .map(|k| (k.to_owned(), ConfigLayer::Default))
        .collect()
}

fn apply_audio_input_patch(
    effective: &mut EffectiveAudioInput,
    provenance: &mut BTreeMap<String, ConfigLayer>,
    patch: &AudioInputPatch,
    layer: ConfigLayer,
) {
    macro_rules! set_opt {
        ($opt:expr, $dst:expr, $key:literal) => {
            if let Some(val) = $opt {
                $dst = val;
                provenance.insert($key.to_owned(), layer);
            }
        };
    }

    set_opt!(patch.mic_mode, effective.mic_mode, "audio_input.mic_mode");
    if let Some(dev) = &patch.mic_device {
        effective.mic_device = dev.clone();
        provenance.insert("audio_input.mic_device".to_owned(), layer);
    }
    if let Some(shortcut) = &patch.ptt_shortcut {
        effective.ptt_shortcut = shortcut.clone();
        provenance.insert("audio_input.ptt_shortcut".to_owned(), layer);
    }
    set_opt!(
        patch.system_audio,
        effective.system_audio,
        "audio_input.system_audio"
    );
    if let Some(dev) = &patch.system_device {
        effective.system_device = dev.clone();
        provenance.insert("audio_input.system_device".to_owned(), layer);
    }
    set_opt!(
        patch.pause_while_typing,
        effective.pause_while_typing,
        "audio_input.pause_while_typing"
    );
    set_opt!(
        patch.max_frame_age_ms,
        effective.max_frame_age_ms,
        "audio_input.max_frame_age_ms"
    );
    set_opt!(
        patch.opus_bitrate_bps,
        effective.opus_bitrate_bps,
        "audio_input.opus_bitrate_bps"
    );
    if let Some(duplex) = &patch.duplex {
        set_opt!(duplex.mode, effective.duplex.mode, "audio_input.duplex.mode");
        set_opt!(
            duplex.barge_in,
            effective.duplex.barge_in,
            "audio_input.duplex.barge_in"
        );
        set_opt!(
            duplex.gate_timeout_ms,
            effective.duplex.gate_timeout_ms,
            "audio_input.duplex.gate_timeout_ms"
        );
        set_opt!(
            duplex.echo_tail_ms,
            effective.duplex.echo_tail_ms,
            "audio_input.duplex.echo_tail_ms"
        );
        set_opt!(
            duplex.onset_window_ms,
            effective.duplex.onset_window_ms,
            "audio_input.duplex.onset_window_ms"
        );
        set_opt!(
            duplex.onset_voiced_ms,
            effective.duplex.onset_voiced_ms,
            "audio_input.duplex.onset_voiced_ms"
        );
        set_opt!(
            duplex.onset_max_gap_ms,
            effective.duplex.onset_max_gap_ms,
            "audio_input.duplex.onset_max_gap_ms"
        );
        set_opt!(
            duplex.clean_preroll_ms,
            effective.duplex.clean_preroll_ms,
            "audio_input.duplex.clean_preroll_ms"
        );
        set_opt!(
            duplex.near_end_rms_ratio_pct,
            effective.duplex.near_end_rms_ratio_pct,
            "audio_input.duplex.near_end_rms_ratio_pct"
        );
        set_opt!(
            duplex.mic_priority_hold_ms,
            effective.duplex.mic_priority_hold_ms,
            "audio_input.duplex.mic_priority_hold_ms"
        );
    }
}

/// Resolve `[audio_input]` across the 4 layers:
/// `Default -> Global -> channels.<name>.audio_input -> trusted call_patch`.
pub fn resolve_audio_input_with_sources(
    global: Option<&AudioInputPatch>,
    channels: &BTreeMap<String, ChannelDeliveryOverride>,
    channel_name: Option<&str>,
    call_patch: Option<&AudioInputPatch>,
    aec_hardware_verified: bool,
) -> Result<ResolvedConfig<EffectiveAudioInput>, DeliveryValidationError> {
    let mut effective = EffectiveAudioInput::default();
    let mut provenance = init_audio_input_provenance();

    if let Some(patch) = global {
        apply_audio_input_patch(&mut effective, &mut provenance, patch, ConfigLayer::Global);
    }
    if let Some(ch_patch) = channel_name
        .and_then(|name| channels.get(name))
        .and_then(|entry| entry.audio_input.as_ref())
    {
        apply_audio_input_patch(&mut effective, &mut provenance, ch_patch, ConfigLayer::Channel);
    }
    if let Some(patch) = call_patch {
        apply_audio_input_patch(&mut effective, &mut provenance, patch, ConfigLayer::Request);
    }

    effective.validate(aec_hardware_verified)?;

    Ok(ResolvedConfig {
        effective,
        provenance,
    })
}

/// Sanitize user-facing message text while strictly preserving indentation,
/// line endings, and internal whitespace (never collapsing whitespace like
/// `redact_inline_tokens`).
///
/// Strips URL query strings / fragments / embedded userinfo and redacts
/// credentials, API keys, Bearer tokens, and standalone 6–8 digit OTPs.
#[must_use]
pub fn sanitize_preserving_whitespace(input: &str, mask_sensitive_text: bool) -> String {
    if !mask_sensitive_text {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    let mut redact_next_word = false;

    while idx < bytes.len() {
        let rest = &input[idx..];
        let mut ch_iter = rest.char_indices();
        let Some((_, first_ch)) = ch_iter.next() else {
            break;
        };
        if first_ch.is_whitespace() {
            // Preserve exact whitespace characters (spaces, tabs, \r, \n).
            let mut end = first_ch.len_utf8();
            for (offset, ch) in ch_iter {
                if ch.is_whitespace() {
                    end = offset + ch.len_utf8();
                } else {
                    break;
                }
            }
            let ws = &rest[..end];
            out.push_str(ws);
            if ws.contains('\n') {
                redact_next_word = false;
            }
            idx += end;
        } else {
            let mut end = rest.len();
            for (offset, ch) in rest.char_indices() {
                if ch.is_whitespace() {
                    end = offset;
                    break;
                }
            }
            let token = &rest[..end];
            if redact_next_word {
                out.push_str("[REDACTED]");
                redact_next_word = false;
            } else if token.eq_ignore_ascii_case("bearer") {
                out.push_str(token);
                redact_next_word = true;
            } else if token.contains("://") {
                out.push_str(&sanitize_url_token(token));
            } else if looks_like_secret_text(token) || looks_like_inline_kv_secret(token) {
                out.push_str("[REDACTED]");
            } else {
                out.push_str(token);
            }
            idx += end;
        }
    }
    out
}

fn looks_like_inline_kv_secret(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | ']' | '['));
    looks_like_secret_text(trimmed)
}

fn sanitize_url_token(token: &str) -> String {
    let trimmed = token.trim_end_matches(|c: char| matches!(c, ';' | ',' | ')' | ']' | '"' | '\''));
    let trailing = &token[trimmed.len()..];
    let stripped_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let cleaned = if let Some((scheme, rest)) = stripped_query.split_once("://") {
        if let Some((_auth, host_path)) = rest.split_once('@') {
            format!("{scheme}://{host_path}")
        } else {
            stripped_query.to_owned()
        }
    } else {
        stripped_query.to_owned()
    };
    format!("{cleaned}{trailing}")
}

/// Sanitize every item in a [`UserMessageWindow`] while preserving code/text whitespace.
#[must_use]
pub fn sanitize_user_message_window(
    mut window: UserMessageWindow,
    mask_sensitive_text: bool,
) -> UserMessageWindow {
    for item in &mut window.items {
        match item {
            UserMessageItem::Progress { text, .. }
            | UserMessageItem::Final { text, .. }
            | UserMessageItem::Alert { text, .. } => {
                *text = sanitize_preserving_whitespace(text, mask_sensitive_text);
            }
            UserMessageItem::Artifact { title, .. } => {
                *title = sanitize_preserving_whitespace(title, mask_sensitive_text);
            }
        }
    }
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_delivery_spec() {
        let resolved =
            resolve_delivery_with_sources(None, &BTreeMap::new(), None, None, false).unwrap();
        let d = &resolved.effective;
        assert_eq!(d.mode, DeliveryMode::TextOnly);
        assert_eq!(d.backlog, BacklogPolicy::SupersedeProgress);
        assert_eq!(d.sync_hold_timeout_ms, 6_000);
        assert_eq!(d.progress_ttl_ms, 0);
        assert_eq!(d.progress_min_interval_ms, 0);
        assert_eq!(d.progress_dedupe_ms, 0);
        assert_eq!(d.max_text_bytes, 4_096);
        assert_eq!(d.max_artifact_bytes, 32_768);
        assert_eq!(d.pending_limit, 16);
        assert_eq!(d.protected_reserve, 4);
        assert_eq!(d.visible_items, 12);
        assert_eq!(d.visible_bytes, 16_384);
        assert!(!d.label_readout);
        assert_eq!(d.label_match_ms, 2_000);
        assert_eq!(d.tts.backend, TtsBackendKind::Disabled);
        assert!(!d.tts.local_fallback);
        assert_eq!(d.tts.output_device, "default");
        assert_eq!(d.tts.synthesis_parallelism, 2);
        assert_eq!(d.tts.first_pcm_timeout_ms, 15_000);
        assert_eq!(d.tts.stream_idle_timeout_ms, 10_000);
        assert_eq!(d.tts.start_deadline_ms, 60_000);
        assert_eq!(d.tts.max_audio_ms, 30_000);
        assert_eq!(d.tts.max_response_bytes, 2_097_152);
        assert_eq!(d.tts.prebuffer_ms, 40);
        assert_eq!(d.tts.buffered_ms_per_job, 240);
        assert_eq!(d.sinks.redact, RedactPolicy::Strict);
        assert!(!d.sinks.toast);
        assert!(!d.sinks.chime);
        assert!(!d.sinks.webhook);
        assert!(!d.sinks.im);

        let audio =
            resolve_audio_input_with_sources(None, &BTreeMap::new(), None, None, false).unwrap();
        let a = &audio.effective;
        assert_eq!(a.mic_mode, MicMode::Off);
        assert_eq!(a.mic_device, "default");
        assert_eq!(a.ptt_shortcut, "");
        assert!(!a.system_audio);
        assert_eq!(a.system_device, "default");
        assert!(a.pause_while_typing);
        assert_eq!(a.max_frame_age_ms, 60);
        assert_eq!(a.opus_bitrate_bps, 32_000);
        assert_eq!(a.duplex.mode, DuplexMode::AecDuplex);
        assert!(a.duplex.barge_in);
        assert_eq!(a.duplex.gate_timeout_ms, 1_500);
        assert_eq!(a.duplex.echo_tail_ms, 0);
        assert_eq!(a.duplex.onset_window_ms, 10);
        assert_eq!(a.duplex.onset_voiced_ms, 100);
        assert_eq!(a.duplex.onset_max_gap_ms, 100);
        assert_eq!(a.duplex.clean_preroll_ms, 300);
        assert_eq!(a.duplex.near_end_rms_ratio_pct, 150);
        assert_eq!(a.duplex.mic_priority_hold_ms, 400);
    }

    #[test]
    fn explicit_false_zero_and_default_equal_values_record_exact_provenance() {
        let global = DeliveryPatch {
            mode: Some(DeliveryMode::TextOnly), // same as default, explicitly specified
            progress_ttl_ms: Some(0),           // explicit 0 disables progress expiry
            label_readout: Some(false),         // explicit false
            tts: Some(TtsPatch {
                backend: Some(TtsBackendKind::Winrt),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut channels = BTreeMap::new();
        channels.insert(
            "skydive".to_owned(),
            ChannelDeliveryOverride {
                delivery: Some(DeliveryPatch {
                    mode: Some(DeliveryMode::SyncWithAudio),
                    sync_hold_timeout_ms: Some(2_000), // equal to default, set at Channel layer
                    ..Default::default()
                }),
                audio_input: None,
                ..Default::default()
            },
        );
        let call_patch = DeliveryPatch {
            progress_ttl_ms: Some(3_000),
            ..Default::default()
        };

        let resolved = resolve_delivery_with_sources(
            Some(&global),
            &channels,
            Some("skydive"),
            Some(&call_patch),
            false,
        )
        .unwrap();

        assert_eq!(resolved.effective.mode, DeliveryMode::SyncWithAudio);
        assert_eq!(resolved.effective.progress_ttl_ms, 3_000);
        assert_eq!(
            resolved.provenance.get("delivery.mode"),
            Some(&ConfigLayer::Channel)
        );
        assert_eq!(
            resolved.provenance.get("delivery.sync_hold_timeout_ms"),
            Some(&ConfigLayer::Channel)
        );
        assert_eq!(
            resolved.provenance.get("delivery.progress_ttl_ms"),
            Some(&ConfigLayer::Request)
        );
        assert_eq!(
            resolved.provenance.get("delivery.label_readout"),
            Some(&ConfigLayer::Global)
        );
        assert_eq!(
            resolved.provenance.get("delivery.visible_items"),
            Some(&ConfigLayer::Default)
        );
    }

    #[test]
    fn disabled_tts_never_leaves_silent_textless_audio_only() {
        let global = DeliveryPatch {
            mode: Some(DeliveryMode::AudioOnly),
            tts: Some(TtsPatch {
                backend: Some(TtsBackendKind::Disabled),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved =
            resolve_delivery_with_sources(Some(&global), &BTreeMap::new(), None, None, false)
                .unwrap();
        assert_eq!(resolved.effective.configured_mode, DeliveryMode::AudioOnly);
        assert_eq!(resolved.effective.mode, DeliveryMode::TextOnly);
        assert_eq!(
            resolved.effective.mode_downgrade_reason.as_deref(),
            Some("tts_backend_disabled")
        );
    }

    #[test]
    fn hard_validation_rejects_invalid_values_without_clamping() {
        // protected_reserve >= pending_limit
        let bad_reserve = DeliveryPatch {
            pending_limit: Some(4),
            protected_reserve: Some(4),
            ..Default::default()
        };
        assert_eq!(
            resolve_delivery_with_sources(Some(&bad_reserve), &BTreeMap::new(), None, None, false)
                .unwrap_err()
                .field,
            "delivery.protected_reserve"
        );

        // sync_hold_timeout_ms > start_deadline_ms (when both > 0)
        let bad_hold = DeliveryPatch {
            sync_hold_timeout_ms: Some(61_000),
            ..Default::default()
        };
        assert_eq!(
            resolve_delivery_with_sources(Some(&bad_hold), &BTreeMap::new(), None, None, false)
                .unwrap_err()
                .field,
            "delivery.sync_hold_timeout_ms"
        );

        // Explicit 0 disables all configurable timeout & media caps and records exact provenance
        let zero_caps = DeliveryPatch {
            sync_hold_timeout_ms: Some(0),
            tts: Some(TtsPatch {
                backend: Some(TtsBackendKind::VoiceHub),
                first_pcm_timeout_ms: Some(0),
                stream_idle_timeout_ms: Some(0),
                start_deadline_ms: Some(0),
                max_audio_ms: Some(0),
                max_response_bytes: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved_zero =
            resolve_delivery_with_sources(Some(&zero_caps), &BTreeMap::new(), None, None, false)
                .unwrap();
        assert_eq!(resolved_zero.effective.sync_hold_timeout_ms, 0);
        assert_eq!(resolved_zero.effective.tts.backend, TtsBackendKind::VoiceHub);
        assert_eq!(resolved_zero.effective.tts.first_pcm_timeout_ms, 0);
        assert_eq!(resolved_zero.effective.tts.stream_idle_timeout_ms, 0);
        assert_eq!(resolved_zero.effective.tts.start_deadline_ms, 0);
        assert_eq!(resolved_zero.effective.tts.max_audio_ms, 0);
        assert_eq!(resolved_zero.effective.tts.max_response_bytes, 0);
        assert_eq!(
            resolved_zero.provenance.get("delivery.sync_hold_timeout_ms"),
            Some(&ConfigLayer::Global)
        );
        assert_eq!(
            resolved_zero.provenance.get("delivery.tts.first_pcm_timeout_ms"),
            Some(&ConfigLayer::Global)
        );

        let zero_gate = AudioInputPatch {
            duplex: Some(DuplexPatch {
                gate_timeout_ms: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved_gate = resolve_audio_input_with_sources(
            Some(&zero_gate),
            &BTreeMap::new(),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(resolved_gate.effective.duplex.gate_timeout_ms, 0);
        assert_eq!(
            resolved_gate.provenance.get("audio_input.duplex.gate_timeout_ms"),
            Some(&ConfigLayer::Global)
        );

        // prebuffer_ms > buffered_ms_per_job
        let bad_prebuf = DeliveryPatch {
            tts: Some(TtsPatch {
                prebuffer_ms: Some(300),
                buffered_ms_per_job: Some(240),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_delivery_with_sources(Some(&bad_prebuf), &BTreeMap::new(), None, None, false)
                .unwrap_err()
                .field,
            "delivery.tts.prebuffer_ms"
        );

        // visible_bytes too small to hold max_text_bytes + metadata
        let bad_window = DeliveryPatch {
            max_text_bytes: Some(4_096),
            visible_bytes: Some(4_096),
            ..Default::default()
        };
        assert_eq!(
            resolve_delivery_with_sources(Some(&bad_window), &BTreeMap::new(), None, None, false)
                .unwrap_err()
                .field,
            "delivery.visible_bytes"
        );

        // echo_tail_ms == 0 is allowed for headset / full-duplex configurations
        let zero_tail = AudioInputPatch {
            duplex: Some(DuplexPatch {
                echo_tail_ms: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved_zero_tail = resolve_audio_input_with_sources(
            Some(&zero_tail),
            &BTreeMap::new(),
            None,
            None,
            false,
        )
        .expect("echo_tail_ms == 0 must be accepted");
        assert_eq!(resolved_zero_tail.effective.duplex.echo_tail_ms, 0);

        // aec_duplex is freely configurable even without loopback hardware verification
        let unverified_aec = AudioInputPatch {
            duplex: Some(DuplexPatch {
                mode: Some(DuplexMode::AecDuplex),
                echo_tail_ms: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved_aec = resolve_audio_input_with_sources(
            Some(&unverified_aec),
            &BTreeMap::new(),
            None,
            None,
            false,
        )
        .expect("aec_duplex must be accepted without hardware calibration gate");
        assert_eq!(resolved_aec.effective.duplex.mode, DuplexMode::AecDuplex);
        assert_eq!(resolved_aec.effective.duplex.echo_tail_ms, 0);
        assert!(
            resolve_audio_input_with_sources(
                Some(&unverified_aec),
                &BTreeMap::new(),
                None,
                None,
                true,
            )
            .is_ok()
        );
    }

    #[test]
    fn whitespace_preserving_sanitization_keeps_code_indentation_and_redacts_secrets() {
        let raw = "line1:\n    fn main() {\n        let url = https://user:pass@example.com/a?token=xyz;\n        // Bearer secret-abc-123\n        let key = sk-live-999999999;\n    }";
        let sanitized = sanitize_preserving_whitespace(raw, true);
        assert!(sanitized.contains("line1:\n    fn main() {\n        let url = https://example.com/a;"));
        assert!(sanitized.contains("// Bearer [REDACTED]\n"));
        assert!(sanitized.contains("let key = [REDACTED]"));
        assert!(!sanitized.contains("pass"));
        assert!(!sanitized.contains("token=xyz"));
        assert!(!sanitized.contains("secret-abc-123"));
        assert!(!sanitized.contains("sk-live-999999999"));
    }

    #[test]
    fn user_message_window_json_matches_wire_shape() {
        let window = UserMessageWindow {
            items: vec![
                UserMessageItem::Progress {
                    id: "41".into(),
                    text: "已导出两张图".into(),
                },
                UserMessageItem::Artifact {
                    id: "42".into(),
                    title: "失败清单.csv".into(),
                },
                UserMessageItem::Final {
                    id: "43".into(),
                    text: "缺少一种字体，记录在卡片里。".into(),
                },
            ],
        };
        let value = serde_json::to_value(&window).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "items": [
                    {"id": "41", "kind": "progress", "text": "已导出两张图"},
                    {"id": "42", "kind": "artifact", "title": "失败清单.csv"},
                    {"id": "43", "kind": "final", "text": "缺少一种字体，记录在卡片里。"}
                ]
            })
        );
    }
}
