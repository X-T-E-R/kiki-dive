//! Versioned provider settings. Runtime v0.3 routing remains in `models`.

use crate::{
    control::{ActionPacing, ControlConfig, ControlValidation, ExecutionMode},
    desktop::Rect,
    models::{ModelError, ProfileConfig, RoutingConfig},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub mod credentials;
pub mod legacy;
pub mod lenient;
pub mod memory;
pub mod migrate;
pub mod persist;

pub use cua_brain::key_ref::KeyRef;
pub use cua_brain::routing::{
    CuaDialect, ProviderCacheConfig, ProviderConfig, QwenRegion, RoleRoute, RoleRoutes,
};
pub use divekit_contract::{CoexistencePolicy, InputFeedbackConfig, InputFeedbackOverrides, LayeredConfigResolver, MediaTransformConfig, MediaTransformOverrides, OperationMode, RefreshMode, ResolvedConfig};
pub use kiki_dive_contract::{AudioInputPatch, ChannelDeliveryOverride, DeliveryPatch, EffectiveAudioInput, EffectiveDelivery, PluginSettings, TtsProfileConfig, VisionA11ySettings, resolve_audio_input_with_sources, resolve_delivery_with_sources};
pub use lenient::{
    InvalidField, LoadedConfig, load_app_config_announced, load_app_config_lenient,
    load_app_config_lenient_str,
};
pub use credentials::{CredentialsStore, EnvFileStore, SecretSource, SecretValue};
pub use memory::{
    EpochSnapshot, MemoryConfig, MemoryProfileId, MemoryRevision, MemorySnapshot, MemoryStore,
};

pub use divekit_contract::atomic_file::{normalize_config_identity_path, run_dir_for_config_path};
pub use kiki_dive_contract::atomic_file::{HOME_DIR_NAME, KIKIDIVE_HOME_ENV, LEGACY_CONFIG_FILE_NAME, PRIMARY_CONFIG_FILE_NAME, RUSTCUA_CONFIG_DIR_ENV, default_config_dir, default_config_dir_with, legacy_config_dir, legacy_fallback_path_for, resolve_readable_config_path, resolve_readable_config_toml, resolve_readable_config_toml_in};

/// Read-only fallback from `~/.kikidive/<filename>` to legacy `~/.config/deskdive/<filename>`.
/// Only activates when `config_dir` is the default `~/.kikidive` directory (never leaks into
/// explicit `KIKIDIVE_HOME` / `RUSTCUA_CONFIG_DIR` or isolated test directories).
#[must_use]
pub fn legacy_config_fallback_path(config_dir: &Path, filename: &str) -> Option<PathBuf> {
    let default_home = std::env::home_dir()?.join(HOME_DIR_NAME);
    if config_dir != default_home {
        return None;
    }
    let legacy_dir = legacy_config_dir()?;
    legacy_fallback_path_for(config_dir, &legacy_dir, filename)
}

/// Resolves `config_dir/<filename>` first, falling back read-only to `~/.config/deskdive/<filename>`
/// when `config_dir` is the default `~/.kikidive` home.
#[must_use]
pub fn resolve_readable_config_file(config_dir: &Path, filename: &str) -> Option<(PathBuf, bool)> {
    let primary = config_dir.join(filename);
    if primary.exists() {
        return Some((primary, false));
    }
    legacy_config_fallback_path(config_dir, filename).map(|legacy| (legacy, true))
}

/// Loads configuration for a target config file path using [`resolve_readable_config_path`].
///
/// Returns `Ok(None)` when neither the target file nor any legacy fallback exists yet.
/// An unreadable or syntactically broken file returns `Err` and never silently falls
/// back to defaults.
pub fn load_readable_config_from_path(
    configured_path: &Path,
) -> Result<Option<(LoadedConfig, PathBuf, bool)>, ModelError> {
    let Some((source_path, legacy_fallback)) = resolve_readable_config_path(configured_path) else {
        return Ok(None);
    };
    let loaded = load_app_config_lenient(&source_path)?;
    Ok(Some((loaded, source_path, legacy_fallback)))
}

/// Read-only fallback path to `~/.config/deskdive/env` when `config_dir` is the
/// default `~/.kikidive` home. Activates even if `~/.kikidive/env` already exists
/// so keys still residing in the legacy store remain readable until migrated;
/// writes always target `config_dir/env` exclusively.
#[must_use]
pub fn legacy_env_fallback_path(config_dir: &Path) -> Option<PathBuf> {
    let default_home = std::env::home_dir()?.join(HOME_DIR_NAME);
    if config_dir != default_home {
        return None;
    }
    let legacy_dir = legacy_config_dir()?;
    if config_dir == legacy_dir {
        return None;
    }
    let candidate = legacy_dir.join("env");
    candidate.exists().then_some(candidate)
}

// These names are single directory entries on every supported platform.
macro_rules! local_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self("default".into())
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !(1..=48).contains(&value.len())
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    || $crate::config::looks_secret(&value)
                {
                    return Err(concat!("Invalid ", stringify!($name)));
                }
                Ok(Self(value))
            }
        }

        impl std::str::FromStr for $name {
            type Err = &'static str;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }
    };
}
use local_id;

local_id!(SkinId);

/// Local session trace retention policy (`[session_retention]`).
///
/// A value of `0` for `max_age_days`, `max_sessions`, or `max_disk_mb`
/// disables that individual limit while leaving the others active.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRetentionPolicy {
    // Files written before carry `enabled = true` whether or not the user chose it.
    #[serde(rename = "auto_delete")]
    pub enabled: bool,
    pub max_age_days: u32,
    pub max_sessions: usize,
    pub max_disk_mb: u64,
    pub protect_pinned: bool,
}

impl Default for SessionRetentionPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_age_days: 30,
            max_sessions: 200,
            max_disk_mb: 1024,
            protect_pinned: true,
        }
    }
}

/// Wave 3 `[voice]` configuration section (optional; omitted from TOML when default).
///
/// Stores non-secret selection bindings, residency TTLs, and references (`spec_ref`)
/// to private versioned custom provider definitions stored in `EnvFileStore`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refiner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts: Option<String>,
    #[serde(default = "default_voice_idle_unload_secs")]
    pub default_idle_unload_secs: u64,
    #[serde(default)]
    pub selection_revision: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, VoiceProfileConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_engine: BTreeMap<String, VoiceEngineOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mic_routes: BTreeMap<String, kiki_dive_contract::voice_hub::MicRoute>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub desired_bindings: BTreeMap<String, kiki_dive_contract::voice_hub::VoiceBinding>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_idle_unload_secs: BTreeMap<String, u64>,
}

fn default_voice_idle_unload_secs() -> u64 {
    300
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            asr: None,
            refiner: None,
            tts: None,
            default_idle_unload_secs: default_voice_idle_unload_secs(),
            selection_revision: 0,
            profiles: BTreeMap::new(),
            by_engine: BTreeMap::new(),
            mic_routes: BTreeMap::new(),
            desired_bindings: BTreeMap::new(),
            slot_idle_unload_secs: BTreeMap::new(),
        }
    }
}

impl VoiceConfig {
    pub fn slot_key(
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        slot: kiki_dive_contract::voice_hub::VoiceSlot,
    ) -> String {
        let s = match scope {
            kiki_dive_contract::voice_hub::VoiceScope::All => "all",
            kiki_dive_contract::voice_hub::VoiceScope::Chat => "chat",
            kiki_dive_contract::voice_hub::VoiceScope::Skydive => "skydive",
        };
        let sl = match slot {
            kiki_dive_contract::voice_hub::VoiceSlot::Asr => "asr",
            kiki_dive_contract::voice_hub::VoiceSlot::Refiner => "refiner",
            kiki_dive_contract::voice_hub::VoiceSlot::Tts => "tts",
        };
        format!("{s}:{sl}")
    }

    pub fn desired_binding(
        &self,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        slot: kiki_dive_contract::voice_hub::VoiceSlot,
    ) -> kiki_dive_contract::voice_hub::VoiceBinding {
        let key = Self::slot_key(scope, slot);
        if let Some(b) = self.desired_bindings.get(&key) {
            return b.clone();
        }
        if scope == kiki_dive_contract::voice_hub::VoiceScope::All {
            let profile_name = match slot {
                kiki_dive_contract::voice_hub::VoiceSlot::Asr => self.asr.as_deref(),
                kiki_dive_contract::voice_hub::VoiceSlot::Refiner => self.refiner.as_deref(),
                kiki_dive_contract::voice_hub::VoiceSlot::Tts => self.tts.as_deref(),
            };
            if let Some(name) = profile_name
                && let Some(p) = self.profiles.get(name)
            {
                return p.to_binding(name);
            }
        }
        kiki_dive_contract::voice_hub::VoiceBinding::Disabled
    }

    pub fn set_desired_binding(
        &mut self,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        slot: kiki_dive_contract::voice_hub::VoiceSlot,
        binding: kiki_dive_contract::voice_hub::VoiceBinding,
    ) {
        self.desired_bindings
            .insert(Self::slot_key(scope, slot), binding);
    }

    pub fn idle_unload_secs_for(
        &self,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        slot: kiki_dive_contract::voice_hub::VoiceSlot,
    ) -> u64 {
        self.slot_idle_unload_secs
            .get(&Self::slot_key(scope, slot))
            .copied()
            .unwrap_or(self.default_idle_unload_secs)
    }

    pub fn set_idle_unload_secs(
        &mut self,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        slot: kiki_dive_contract::voice_hub::VoiceSlot,
        secs: u64,
    ) {
        self.slot_idle_unload_secs
            .insert(Self::slot_key(scope, slot), secs);
    }

    pub fn mic_route_for(
        &self,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
    ) -> kiki_dive_contract::voice_hub::MicRoute {
        let key = match scope {
            kiki_dive_contract::voice_hub::VoiceScope::All => "all",
            kiki_dive_contract::voice_hub::VoiceScope::Chat => "chat",
            kiki_dive_contract::voice_hub::VoiceScope::Skydive => "skydive",
        };
        if let Some(r) = self.mic_routes.get(key) {
            return *r;
        }
        match self.desired_binding(scope, kiki_dive_contract::voice_hub::VoiceSlot::Asr) {
            kiki_dive_contract::voice_hub::VoiceBinding::Package { .. }
            | kiki_dive_contract::voice_hub::VoiceBinding::Profile { .. } => {
                kiki_dive_contract::voice_hub::MicRoute::SpeechText
            }
            _ => kiki_dive_contract::voice_hub::MicRoute::EngineAudio,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceProfileConfig {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_ref: Option<String>,
    #[serde(default = "default_voice_idle_unload_secs")]
    pub idle_unload_secs: u64,
}

impl VoiceProfileConfig {
    pub fn to_binding(&self, fallback_id: &str) -> kiki_dive_contract::voice_hub::VoiceBinding {
        match self.kind.as_str() {
            "sherpa" | "transcribe_cpp" | "audio_cpp" => {
                if let Some(raw) = self.package.as_deref()
                    && let Some(pkg) = kiki_dive_contract::voice_hub::PackageRef::parse_canonical_key(raw)
                {
                    let rt = self
                        .runtime
                        .as_deref()
                        .and_then(kiki_dive_contract::voice_hub::PackageRef::parse_canonical_key);
                    return kiki_dive_contract::voice_hub::VoiceBinding::Package {
                        package: pkg,
                        runtime: rt,
                        options: BTreeMap::new(),
                    };
                }
                kiki_dive_contract::voice_hub::VoiceBinding::Disabled
            }
            "script" | "http" => kiki_dive_contract::voice_hub::VoiceBinding::Profile {
                profile_id: self
                    .spec_ref
                    .clone()
                    .unwrap_or_else(|| fallback_id.to_owned()),
            },
            "winrt" | "system_voice" => kiki_dive_contract::voice_hub::VoiceBinding::SystemVoice {
                voice: None,
            },
            "native" | "native_engine" => kiki_dive_contract::voice_hub::VoiceBinding::NativeEngine,
            _ => kiki_dive_contract::voice_hub::VoiceBinding::Disabled,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceEngineOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refiner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_route: Option<kiki_dive_contract::voice_hub::MicRoute>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct AppConfig {
    pub version: Option<u32>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub routing: RoleRoutes,
    #[serde(default)]
    pub control: ControlSettings,
    /// Force every resolved route into strict loopback-only egress.
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub recording: RecordingSettings,
    #[serde(default)]
    pub watch: WatchConfig,
    #[serde(default)]
    pub uplinks: BTreeMap<String, UplinkConfig>,
    #[serde(default)]
    pub media: divekit_contract::MediaPatch,
    #[serde(default)]
    pub a11y: divekit_contract::A11yPatch,
    #[serde(default)]
    pub delivery: DeliveryPatch,
    #[serde(default)]
    pub audio_input: AudioInputPatch,
    #[serde(default)]
    pub tts_profiles: BTreeMap<String, TtsProfileConfig>,
    #[serde(default)]
    pub channels: BTreeMap<String, kiki_dive_contract::ChannelOverride>,
    #[serde(default)]
    pub skydive: SkydiveSettings,
    #[serde(default)]
    pub chat: ChatSettings,
    #[serde(default)]
    pub assist: AssistSettings,
    #[serde(default)]
    pub targets: TargetsSettings,
    #[serde(default)]
    pub tools: ToolsSettings,
    #[serde(default)]
    pub session_retention: SessionRetentionPolicy,
    #[serde(default)]
    pub voice: VoiceConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Some(1),
            providers: BTreeMap::new(),
            routing: RoleRoutes::default(),
            control: ControlSettings::default(),
            local_only: false,
            ui: UiSettings::default(),
            memory: MemoryConfig::default(),
            recording: RecordingSettings::default(),
            watch: WatchConfig::default(),
            uplinks: BTreeMap::new(),
            media: divekit_contract::MediaPatch::default(),
            a11y: divekit_contract::A11yPatch::default(),
            delivery: DeliveryPatch::default(),
            audio_input: AudioInputPatch::default(),
            tts_profiles: BTreeMap::new(),
            channels: BTreeMap::new(),
            skydive: SkydiveSettings::default(),
            chat: ChatSettings::default(),
            assist: AssistSettings::default(),
            targets: TargetsSettings::default(),
            tools: ToolsSettings::default(),
            session_retention: SessionRetentionPolicy::default(),
            voice: VoiceConfig::default(),
        }
    }
}

impl AppConfig {
    /// Build the unified four-layer [`divekit_contract::ConfigResolver`] from this config,
    /// folding `[ui.media_transform]` as the base layer beneath `[media]` and `[channels]`.
    pub fn config_resolver(&self) -> divekit_contract::ConfigResolver {
        use divekit_contract::MergePatch;
        let mut resolver = self.ui.media_transform.to_config_resolver();
        resolver.global_media = resolver.global_media.merge_over(self.media.clone());
        resolver.global_a11y = resolver.global_a11y.merge_over(self.a11y.clone());
        for (name, override_cfg) in &self.channels {
            let entry = resolver.channels.entry(name.clone()).or_default();
            entry.media = entry.media.clone().merge_over(override_cfg.device.media.clone());
            entry.a11y = entry.a11y.clone().merge_over(override_cfg.device.a11y.clone());
        }
        resolver
    }

    /// Restore the shipped screenshot/media defaults. `[media]` and
    /// `[channels.*.media]` outrank `[ui.media_transform]`, so resetting only
    /// the latter would leave the old values in force. Accessibility, delivery
    /// and audio settings of a channel are untouched.
    ///
    /// Returns the config keys the caller must report as edited when saving
    /// through [`persist::save_app_config_lenient`].
    pub fn reset_media_defaults(&mut self) -> Vec<String> {
        self.ui.media_transform = MediaTransformConfig::default();
        self.media = divekit_contract::MediaPatch::default();
        let mut edited = vec!["ui.media_transform".to_owned(), "media".to_owned()];
        for (name, channel) in &mut self.channels {
            channel.device.media = divekit_contract::MediaPatch::default();
            edited.push(lenient::dotted(&["channels", name, "media"]));
        }
        edited
    }

    /// Resolve effective media configuration for a channel and optional named provider,
    /// folding legacy `ProviderConfig.vision_max_edge` automatically into the provider layer.
    pub fn resolve_media(
        &self,
        channel: Option<&str>,
        provider_name: Option<&str>,
        call_patch: Option<&divekit_contract::MediaPatch>,
    ) -> Result<divekit_contract::EffectiveMediaConfig, divekit_contract::ConfigResolveError> {
        Ok(self.resolve_media_with_sources(channel, provider_name, call_patch)?.effective)
    }

    pub fn resolve_media_with_sources(
        &self,
        channel: Option<&str>,
        provider_name: Option<&str>,
        call_patch: Option<&divekit_contract::MediaPatch>,
    ) -> Result<divekit_contract::ResolvedConfig<divekit_contract::EffectiveMediaConfig>, divekit_contract::ConfigResolveError> {
        let provider_patch = provider_name
            .and_then(|name| self.providers.get(name))
            .and_then(|p| p.vision_max_edge)
            .map(|edge| divekit_contract::MediaPatch {
                max_edge: Some(edge),
                ..Default::default()
            });
        self.config_resolver()
            .resolve_media_with_sources(channel, provider_patch.as_ref(), call_patch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultEngine {
    Skydive,
    Chat,
}

/// Default total wall-clock budget for Operator tasks (15 minutes).
/// `0` in contract or config selects the automatic finite default without clamping explicit larger values.
pub const DEFAULT_OPERATOR_TIMEOUT_MS: u64 = 900_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_engine: Option<DefaultEngine>,
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    #[serde(default)]
    pub coexistence: CoexistencePolicy,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    pub max_session_micro_usd: Option<u64>,
    pub model_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_timeout_ms: Option<u64>,
    pub monitor_id: Option<String>,
    pub verify_roi: Option<Rect>,
    pub action_block_enabled: bool,
    pub x11_repeat_key_gap_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_eot: Option<SpeechEotConfig>,
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            default_engine: None,
            execution_mode: ExecutionMode::default(),
            pacing: ActionPacing::default(),
            coexistence: CoexistencePolicy::default(),
            wake_enabled: false,
            wake_words: Vec::new(),
            early_asr_ms: 250,
            min_silence_ms: 600,
            min_speech_ms: 100,
            max_session_micro_usd: None,
            model_timeout_secs: None,
            operator_timeout_ms: None,
            monitor_id: None,
            verify_roi: None,
            action_block_enabled: false,
            x11_repeat_key_gap_ms: None,
            speech_eot: None,
        }
    }
}

impl ControlSettings {
    /// Resolve the monotonic task timeout in milliseconds for an Operator task.
    ///
    /// Precedence (design §2.5 + configurable override):
    /// 1. Explicit `contract_timeout_ms` (`Some(0)` disables artificial wall-clock cap;
    ///    positive values are never clamped to 600s).
    /// 2. Explicit positive engine-level task timeout (e.g. SkyDive `timeout_secs * 1000`).
    /// 3. Configured `control.operator_timeout_ms` (`Some(0)` disables artificial wall-clock cap;
    ///    `Some(ms)` uses that cap).
    /// 4. Fallback `DEFAULT_OPERATOR_TIMEOUT_MS` (900_000 ms).
    #[must_use]
    pub fn effective_operator_timeout_ms(
        &self,
        contract_timeout_ms: Option<u64>,
        engine_timeout_ms: Option<u64>,
    ) -> u64 {
        if let Some(ms) = contract_timeout_ms {
            return ms;
        }
        if let Some(ms) = engine_timeout_ms.filter(|&ms| ms > 0) {
            return ms;
        }
        if let Some(ms) = self.operator_timeout_ms {
            return ms;
        }
        DEFAULT_OPERATOR_TIMEOUT_MS
    }
}

#[cfg(feature = "byok")]
impl AppConfig {
    /// Resolve the effective Operator task timeout in milliseconds for `engine` using the
    /// single canonical precedence (`contract > engine > global control.operator_timeout_ms`,
    /// where `0` means unlimited). Shared by direct launches and queued-turn admission/dequeue
    /// so queued turns never override engine budgets with the global fallback (R4-05).
    #[must_use]
    pub fn effective_operator_timeout_ms_for_engine(
        &self,
        engine: crate::daemon::OperatorEngine,
        contract_timeout_ms: Option<u64>,
    ) -> u64 {
        let engine_timeout = match engine {
            crate::daemon::OperatorEngine::Byok => None,
            crate::daemon::OperatorEngine::Skydive => (self.skydive.timeout_secs > 0)
                .then_some(self.skydive.timeout_secs.saturating_mul(1_000)),
        };
        self.control
            .effective_operator_timeout_ms(contract_timeout_ms, engine_timeout)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeechEotConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub allow_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_ms: 2_000,
            allow_remote: false,
            max_calls: None,
            condition: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudAnchor {
    TopLeft,
    #[default]
    TopRight,
    MiddleLeft,
    MiddleRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudStyle {
    Companion,
    #[default]
    Pill,
    TrayOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapsuleAnchor {
    Left,
    #[default]
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiTheme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveMediaMode {
    #[default]
    CprRelay,
    Direct,
    ServiceDefault,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveAccessMethod {
    #[default]
    LocalOauth,
    Relay,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveDrawingProfile {
    #[default]
    Ink,
    Vector,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveCursorSpeed {
    #[default]
    Balanced,
    Careful,
    Instant,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveDisplayStrategy {
    PrimaryOnly,
    #[default]
    MainWithStrip,
    FollowPointer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveDisplayScope {
    #[default]
    Desktop,
    App,
    Window,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveVideoQualityPolicy {
    #[default]
    Manual,
    Adaptive,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveDrawingSettings {
    pub profile: SkydiveDrawingProfile,
    pub canvases: bool,
    pub label_preview: bool,
}

impl Default for SkydiveDrawingSettings {
    fn default() -> Self {
        Self {
            profile: SkydiveDrawingProfile::Ink,
            canvases: true,
            label_preview: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveDisplaySettings {
    pub strategy: SkydiveDisplayStrategy,
    /// `None` = default all detected monitors allowed; `Some(vec![])` = explicitly
    /// zero monitors allowed; `Some(ids)` = explicit monitor allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_monitor_ids: Option<Vec<String>>,
    pub scope: SkydiveDisplayScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// Optional explicit window identifier/title/process token when `scope == Window`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_window_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveCaptureSettings {
    pub include_cursor: bool,
}

impl Default for SkydiveCaptureSettings {
    fn default() -> Self {
        Self {
            include_cursor: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveVideoSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub intra_frame_period: u32,
    pub quality_policy: SkydiveVideoQualityPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_patches: Option<u64>,
}

impl Default for SkydiveVideoSettings {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 15,
            bitrate_bps: 3_000_000,
            intra_frame_period: 30,
            quality_policy: SkydiveVideoQualityPolicy::Manual,
            max_patches: None,
        }
    }
}

/// Structured SkyDive runtime preferences persisted in `config.toml` (63A §4.1/4.5/4.9).
/// Raw tokens and API keys are never persisted here; only non-secret references.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveSettings {
    pub access_method: SkydiveAccessMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
    pub model: String,
    pub reasoning_effort: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_directory: Option<String>,
    pub history_retention_days: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_db: Option<String>,
    pub drawing: SkydiveDrawingSettings,
    pub cursor_speed: SkydiveCursorSpeed,
    pub cursor_points_per_sec: u32,
    pub stroke_settle_ms: u64,
    /// Escaped SkyDive tool-result bytes. Omitted uses the client default; 0 uses the channel limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_result_bytes: Option<usize>,
    pub elapsed_credit: bool,
    pub instant_connect: bool,
    pub primary_dot_lookup: bool,
    pub frame_telemetry: bool,
    pub session_created_timeout_ms: u64,
    pub timeout_secs: u64,
    pub headless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_path: Option<String>,
    pub display: SkydiveDisplaySettings,
    pub capture: SkydiveCaptureSettings,
    pub video: SkydiveVideoSettings,
}

impl Default for SkydiveSettings {
    fn default() -> Self {
        Self {
            access_method: SkydiveAccessMethod::LocalOauth,
            account_ref: None,
            model: "sd-fast".to_owned(),
            reasoning_effort: "medium".to_owned(),
            instructions: String::new(),
            save_directory: None,
            history_retention_days: 0,
            state_db: None,
            drawing: SkydiveDrawingSettings::default(),
            cursor_speed: SkydiveCursorSpeed::Balanced,
            cursor_points_per_sec: 5200,
            stroke_settle_ms: 16,
            max_tool_result_bytes: None,
            elapsed_credit: true,
            instant_connect: true,
            primary_dot_lookup: true,
            frame_telemetry: true,
            session_created_timeout_ms: 8_000,
            timeout_secs: 0,
            headless: false,
            trace_path: None,
            display: SkydiveDisplaySettings::default(),
            capture: SkydiveCaptureSettings::default(),
            video: SkydiveVideoSettings::default(),
        }
    }
}

/// Least-privilege tool policy for the embedded general-chat engine (63A §4.6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatToolsSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    pub enable_read_builtins: bool,
    pub enable_write_builtins: bool,
    pub enable_run_command: bool,
    pub enable_host_delivery: bool,
    /// Advertise non-desktop capabilities by name until requested.
    pub defer_other_tools: bool,
    /// Additional tool schemas to show immediately in desktop chat.
    pub inline_tools: Vec<String>,
}

impl Default for ChatToolsSettings {
    fn default() -> Self {
        Self {
            workspace_root: None,
            enable_read_builtins: true,
            enable_write_builtins: true,
            enable_run_command: true,
            enable_host_delivery: true,
            defer_other_tools: true,
            inline_tools: Vec::new(),
        }
    }
}

pub const DEFAULT_AUTO_COMPACT_TOKENS: u64 = 250_000;

/// Post-action observation settle strategy (`[chat.post_action] mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostActionMode {
    #[default]
    Adaptive,
    Fixed,
}

/// Initial desktop pre-capture strategy before the first Chat model turn (`[chat] initial_screen_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialScreenMode {
    /// Skip initial desktop capture for clearly pure-text chat prompts; pre-capture when
    /// visual/desktop/action intent is present or in Operator mode.
    #[default]
    Auto,
    /// Always pre-capture the initial desktop frame before the first turn (legacy behavior).
    Always,
    /// Never pre-capture before the first turn (`desktop_observe` remains available on demand).
    Never,
}

/// Re-export single-source adaptive thinking mode from `divekit-contract`.
pub use kiki_dive_contract::ThinkingPolicyMode;
/// Re-export single-source vision history hysteresis config from `divekit-contract`.
pub use kiki_dive_contract::VisionHistoryHysteresisConfig;

const fn default_chat_thinking_mode() -> ThinkingPolicyMode {
    ThinkingPolicyMode::Adaptive
}

const fn default_chat_vision_history_hysteresis() -> VisionHistoryHysteresisConfig {
    VisionHistoryHysteresisConfig::enabled_default()
}

fn deserialize_chat_vision_history_hysteresis<'de, D>(
    deserializer: D,
) -> Result<VisionHistoryHysteresisConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct PartialHysteresis {
        enabled: Option<bool>,
        high_water_frames: Option<usize>,
        low_water_frames: Option<usize>,
    }
    let raw = PartialHysteresis::deserialize(deserializer)?;
    let defaults = default_chat_vision_history_hysteresis();
    Ok(VisionHistoryHysteresisConfig {
        enabled: raw.enabled.unwrap_or(defaults.enabled),
        high_water_frames: raw.high_water_frames.unwrap_or(defaults.high_water_frames),
        low_water_frames: raw.low_water_frames.unwrap_or(defaults.low_water_frames),
    })
}

/// Configurable non-zero adaptive thinking policy (`[chat.adaptive_thinking]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdaptiveThinkingSettings {
    #[serde(default = "default_chat_thinking_mode")]
    pub mode: ThinkingPolicyMode,
    /// Optional explicit baseline effort override; when omitted, inherits the route's
    /// configured non-zero reasoning effort (or `"medium"` when the model supports reasoning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_effort: Option<String>,
    /// Non-zero lightweight effort used during steady verified progress (never `"none"`/`"off"`).
    pub cruise_effort: String,
    /// Minimum verified-progress steps held at baseline after escalation (`0` disables stickiness).
    pub sticky_steps: u32,
    /// Consecutive verified-progress steps (after sticky expiry) before stepping down to cruise
    /// (`0` disables automatic step-down).
    pub calm_steps: u32,
}

impl Default for AdaptiveThinkingSettings {
    fn default() -> Self {
        Self {
            mode: default_chat_thinking_mode(),
            baseline_effort: None,
            cruise_effort: "low".to_owned(),
            sticky_steps: 2,
            calm_steps: 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatSettings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_prompt: String,
    /// Proactive auto-compaction trigger threshold in input tokens; `0` disables proactive compaction.
    pub auto_compact_tokens: u64,
    /// Cursor compositing mode on model-bound screenshots (`native` | `high_contrast` | `off`).
    pub cursor_mode: divekit_contract::CursorCompositionMode,
    /// Whether to pre-capture the initial desktop screenshot before the first Chat turn (`auto` | `always` | `never`).
    pub initial_screen_mode: InitialScreenMode,
    /// Compact UIA interactive control budget attached alongside screenshots in vision mode.
    pub vision_a11y: kiki_dive_contract::VisionA11ySettings,
    /// Bounded non-zero adaptive thinking policy for BYOK routes.
    pub adaptive_thinking: AdaptiveThinkingSettings,
    /// Hysteresis retention window for historical full-screen vision frames.
    #[serde(
        default = "default_chat_vision_history_hysteresis",
        deserialize_with = "deserialize_chat_vision_history_hysteresis"
    )]
    pub vision_history_hysteresis: VisionHistoryHysteresisConfig,
    /// Pre-execute pure read-only tool calls as soon as `ToolCallReady` arrives during SSE streaming.
    pub streaming_readonly_tool_prefetch: bool,
    pub tools: ChatToolsSettings,
    pub post_action: PostActionSettings,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            auto_compact_tokens: DEFAULT_AUTO_COMPACT_TOKENS,
            cursor_mode: divekit_contract::CursorCompositionMode::Native,
            initial_screen_mode: InitialScreenMode::Auto,
            vision_a11y: kiki_dive_contract::VisionA11ySettings::default(),
            adaptive_thinking: AdaptiveThinkingSettings::default(),
            vision_history_hysteresis: default_chat_vision_history_hysteresis(),
            streaming_readonly_tool_prefetch: true,
            tools: ChatToolsSettings::default(),
            post_action: PostActionSettings::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PostActionSettings {
    /// Settle polling mode (`adaptive` default; `fixed` preserves legacy constant delay).
    pub mode: PostActionMode,
    /// Required quiet duration after the latest relevant change before returning `stable` (ms).
    pub stable_ms: u64,
    /// Elapsed threshold with no relevant change before returning `no_change` (ms).
    pub nochange_ms: u64,
    /// Maximum adaptive settle budget before returning `animating` (ms); `0` captures once immediately.
    pub max_wait_ms: u64,
    /// Clean-frame polling cadence during adaptive settle (ms); `0` relies on event/immediate single sample.
    pub sample_ms: u64,
    /// Legacy fixed-mode settle delay; zero captures immediately.
    pub settle_ms: u64,
    /// Legacy fixed-mode unchanged recheck elapsed time after injection; zero disables it.
    pub recheck_unchanged_ms: u64,
    /// Include the pre-action image even after a clearly visible change.
    pub always_compare_images: bool,
}

impl<'de> Deserialize<'de> for PostActionSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawPostActionSettings {
            mode: Option<PostActionMode>,
            stable_ms: Option<u64>,
            nochange_ms: Option<u64>,
            max_wait_ms: Option<u64>,
            sample_ms: Option<u64>,
            settle_ms: Option<u64>,
            recheck_unchanged_ms: Option<u64>,
            always_compare_images: Option<bool>,
        }
        let raw = RawPostActionSettings::deserialize(deserializer)?;
        let defaults = Self::default();
        // Respect legacy configs that explicitly opted into zero-wait fixed capture
        // (`settle_ms = 0`, `recheck_unchanged_ms = 0`) without setting `mode`.
        let mode = match raw.mode {
            Some(explicit) => explicit,
            None if raw.settle_ms == Some(0) && raw.recheck_unchanged_ms == Some(0) => {
                PostActionMode::Fixed
            }
            None => defaults.mode,
        };
        Ok(Self {
            mode,
            stable_ms: raw.stable_ms.unwrap_or(defaults.stable_ms),
            nochange_ms: raw.nochange_ms.unwrap_or(defaults.nochange_ms),
            max_wait_ms: raw.max_wait_ms.unwrap_or(defaults.max_wait_ms),
            sample_ms: raw.sample_ms.unwrap_or(defaults.sample_ms),
            settle_ms: raw.settle_ms.unwrap_or(defaults.settle_ms),
            recheck_unchanged_ms: raw
                .recheck_unchanged_ms
                .unwrap_or(defaults.recheck_unchanged_ms),
            always_compare_images: raw
                .always_compare_images
                .unwrap_or(defaults.always_compare_images),
        })
    }
}

impl Default for PostActionSettings {
    fn default() -> Self {
        Self {
            mode: PostActionMode::Adaptive,
            stable_ms: 70,
            nochange_ms: 200,
            max_wait_ms: 400,
            sample_ms: 32,
            settle_ms: 50,
            recheck_unchanged_ms: 180,
            always_compare_images: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<RoleRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr: Option<RoleRoute>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetDeviceKind {
    Android,
    Remote,
    Isolated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDeviceConfig {
    pub kind: TargetDeviceKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetsSettings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub devices: BTreeMap<String, TargetDeviceConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EgoToolSettings {
    pub timeout_ms: u64,
}

impl Default for EgoToolSettings {
    fn default() -> Self {
        Self {
            timeout_ms: 120_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKind {
    #[default]
    Stdio,
    Http,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerEntryConfig {
    pub name: String,
    pub transport: McpTransportKind,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_refs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
}

impl Default for McpServerEntryConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            transport: McpTransportKind::Stdio,
            enabled: true,
            command: None,
            args: Vec::new(),
            env_refs: BTreeMap::new(),
            url: None,
            credential_ref: None,
            allowed_tools: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpToolsSettings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, McpServerEntryConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsSettings {
    pub ego: EgoToolSettings,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub permissions: BTreeMap<String, BTreeMap<String, bool>>,
    pub mcp: McpToolsSettings,
}

/// Non-secret Skydive / CPR gateway display settings persisted in `config.toml`.
/// Raw credentials remain in `CredentialsStore` / environment variables only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkydiveGatewayUiConfig {
    pub enabled: bool,
    pub base_url: String,
    pub media_mode: SkydiveMediaMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
}

impl Default for SkydiveGatewayUiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: String::new(),
            media_mode: SkydiveMediaMode::CprRelay,
            key_env: Some("CPR_SKYDIVE_CLIENT_KEY".to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiHotkeys {
    pub summon: String,
    pub takeover: String,
    pub estop: String,
    pub double_escape_estop: bool,
}

impl Default for UiHotkeys {
    fn default() -> Self {
        Self {
            summon: "Ctrl+Shift+Space".to_owned(),
            takeover: "Alt+T".to_owned(),
            estop: "Ctrl+Alt+Shift+Backspace".to_owned(),
            double_escape_estop: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// The capsule's shape while it is folded away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapsuleStyle {
    #[default]
    Bar,
    Orb,
}

/// Saved logical coordinates for a freely dragged floating capsule.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapsulePosition {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub locale: Option<String>,
    pub hud_scale: Option<f32>,
    pub skin: SkinId,
    #[serde(default = "default_true")]
    pub motion_trail: bool,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub onboarding_completed: bool,
    #[serde(default)]
    pub theme: UiTheme,
    #[serde(default = "default_true")]
    pub capsule_visible: bool,
    #[serde(default)]
    pub capsule_anchor: CapsuleAnchor,
    #[serde(default)]
    pub capsule_style: CapsuleStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capsule_position: Option<CapsulePosition>,
    /// The assistant's messages are shown but not read out.
    #[serde(default)]
    pub speaker_muted: bool,
    #[serde(default)]
    pub hotkeys: UiHotkeys,
    #[serde(default)]
    pub skydive_gateway: SkydiveGatewayUiConfig,
    #[serde(default)]
    pub feedback: InputFeedbackConfig,
    #[serde(default)]
    pub plugins: PluginSettings,
    #[serde(default, skip_serializing_if = "media_transform_is_unset")]
    pub media_transform: MediaTransformConfig,
}

/// Writing the untouched section back would turn its display defaults into
/// explicit overrides on the next load.
fn media_transform_is_unset(media: &MediaTransformConfig) -> bool {
    *media == MediaTransformConfig::default()
        && media.to_media_patch() == divekit_contract::MediaPatch::default()
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            locale: None,
            hud_scale: None,
            skin: SkinId::default(),
            motion_trail: true,
            hud_anchor: HudAnchor::default(),
            hud_style: HudStyle::default(),
            onboarding_completed: false,
            theme: UiTheme::default(),
            capsule_visible: true,
            capsule_anchor: CapsuleAnchor::default(),
            capsule_style: CapsuleStyle::default(),
            capsule_position: None,
            speaker_muted: false,
            hotkeys: UiHotkeys::default(),
            skydive_gateway: SkydiveGatewayUiConfig::default(),
            feedback: InputFeedbackConfig::default(),
            plugins: PluginSettings::default(),
            media_transform: MediaTransformConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    pub output_dir: Option<String>,
    pub include_hud: bool,
    pub max_disk_mb: Option<u64>,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            output_dir: None,
            include_hud: true,
            max_disk_mb: None,
        }
    }
}

impl RecordingSettings {
    pub fn resolved_dir(&self) -> Option<PathBuf> {
        self.output_dir
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| default_config_dir().map(|dir| dir.join("recordings")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UplinkKind {
    Acp,
    LocalStream,
    CodexAppServer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkConfig {
    #[serde(default)]
    pub enabled: bool,
    pub kind: UplinkKind,
    pub executable: String,
    #[serde(default)]
    pub argv: Vec<String>,
}

fn invalid(message: &str) -> ModelError {
    ModelError::Config(message.into())
}

fn config_detail(error: ModelError) -> String {
    match error {
        ModelError::Config(message) => message,
        other => other.to_string(),
    }
}

/// One broken configuration rule: the TOML key it belongs to, the English
/// detail used in `ModelError`, and the sentence shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FieldIssue {
    pub segments: Vec<String>,
    pub detail: String,
    pub human: String,
}

impl FieldIssue {
    fn new(path: &str, detail: &str, human: &str) -> Self {
        Self {
            segments: path.split('.').map(str::to_owned).collect(),
            detail: detail.to_owned(),
            human: human.to_owned(),
        }
    }

    fn at<const N: usize>(segments: [&str; N], detail: &str, human: &str) -> Self {
        Self {
            segments: segments.map(str::to_owned).to_vec(),
            detail: detail.to_owned(),
            human: human.to_owned(),
        }
    }

    fn nested(path: &str, detail: String) -> Self {
        let human = lenient::human_rule(&detail);
        Self::new(path, &detail, &human)
    }

    fn nested_at<const N: usize>(segments: [&str; N], detail: String) -> Self {
        let human = lenient::human_rule(&detail);
        Self::at(segments, &detail, &human)
    }

    fn credential_ref<const N: usize>(segments: [&str; N]) -> Self {
        Self::at(
            segments,
            "expected a credential reference, never a literal secret",
            "这里只能填密钥名称，不能填密钥原文",
        )
    }

    // Not `From`: a second conversion into `ModelError` makes `?` ambiguous
    // for callers that rely on inference.
    fn into_error(self) -> ModelError {
        ModelError::Config(format!("{}: {}", self.segments.join("."), self.detail))
    }

    fn delivery(channel: Option<&str>, error: &kiki_dive_contract::DeliveryValidationError) -> Self {
        let mut segments = Vec::new();
        if let Some(name) = channel {
            segments.extend(["channels".to_owned(), name.to_owned()]);
        }
        segments.extend(error.field.split('.').map(str::to_owned));
        Self {
            segments,
            detail: error.reason.clone(),
            human: lenient::human_rule(&error.reason),
        }
    }
}


fn route_is_builtin(role: &str, name: &str) -> bool {
    matches!(
        (role, name),
        (_, "disabled")
            | ("speech", "passthrough")
            | ("decide", "local")
            | ("motor", "direct")
            | ("verify", "os")
    )
}

/// An explicit, credential-free endpoint on loopback (`127.0.0.0/8`, `localhost`,
/// `::1`) or private LAN (RFC1918 `10/8`, `172.16/12`, `192.168/16`, IPv6 ULA `fc00::/7`)
/// qualifies as a local/LAN route under `local_only`.
pub(crate) fn is_strict_loopback_endpoint(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() || ((ip.segments()[0] & 0xfe00) == 0xfc00)
        }
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Strict loopback check further constrained to HTTP(S) schemes (for TTS REST endpoints).
pub(crate) fn is_strict_loopback_http_url(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && is_strict_loopback_endpoint(endpoint)
}

fn looks_secret(value: &str) -> bool {
    cua_brain::key_ref::contains_secret_literal(value)
}

/// Explicit known secret literal check for free-form user prose (`chat.system_prompt`,
/// `skydive.instructions`, `watch.condition`). Blocks only unambiguous credential formats
/// (PEM private keys, explicit provider key prefixes, and literal `Authorization: Bearer`
/// headers) without false-positiving on ordinary long text or numbers.
fn prose_has_secret(text: &str) -> bool {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    if contains_authorization_bearer_literal(text) {
        return true;
    }
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '='
                    | ':'
                    | '#'
                    | '?'
                    | '&'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '\''
                    | '"'
                    | ','
                    | ';'
                    | '`'
            )
    })
    .any(is_known_secret_token)
}

fn contains_authorization_bearer_literal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let needle = "authorization:";
    let mut from = 0usize;
    while let Some(offset) = lower.get(from..).and_then(|rest| rest.find(needle)) {
        let start = from + offset + needle.len();
        from = start;
        let rest = text[start..].trim_start_matches([' ', '\t']);
        let Some(after_bearer) = rest
            .get(..6)
            .filter(|p| p.eq_ignore_ascii_case("bearer"))
            .map(|_| &rest[6..])
        else {
            continue;
        };
        if !after_bearer.starts_with([' ', '\t']) {
            continue;
        }
        let token = after_bearer
            .trim_start_matches([' ', '\t'])
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}'))
            .next()
            .unwrap_or("");
        if token.len() >= 16
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~' | b'+' | b'/' | b'='))
            && token.bytes().any(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn is_known_secret_token(token: &str) -> bool {
    if let Some(rest) = token.strip_prefix("AIza") {
        return rest.len() >= 20
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    }
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            return rest.len() >= 20 && rest.bytes().all(|b| b.is_ascii_alphanumeric());
        }
    }
    if let Some(rest) = token.strip_prefix("github_pat_") {
        return rest.len() >= 20
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    for prefix in ["xoxb-", "xoxp-", "xoxa-", "xoxr-"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            return rest.len() >= 16
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && rest.bytes().any(|b| b.is_ascii_digit());
        }
    }
    for prefix in ["sk_live_", "sk_test_"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            return rest.len() >= 16 && rest.bytes().all(|b| b.is_ascii_alphanumeric());
        }
    }
    for prefix in [
        "sk-proj-",
        "sk-ant-",
        "sk-live-",
        "sk-test-",
        "sk-or-v1-",
        "sk-svcacct-",
        "sk-admin-",
    ] {
        if let Some(rest) = token.strip_prefix(prefix) {
            return rest.len() >= 12
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && rest.bytes().any(|b| b.is_ascii_digit());
        }
    }
    if let Some(rest) = token.strip_prefix("sk-") {
        return rest.len() >= 20
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && rest.bytes().any(|b| b.is_ascii_alphabetic())
            && rest.bytes().any(|b| b.is_ascii_digit());
    }
    false
}

fn reference(name: &str, env: bool) -> Result<(), ModelError> {
    if name.is_empty()
        || looks_secret(name)
        || (env && name.starts_with(|c: char| c.is_ascii_digit()))
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || (!env && matches!(b, b'.' | b'-')))
    {
        return Err(invalid(
            "Expected a credential reference, never a literal secret",
        ));
    }
    Ok(())
}

pub const PROVIDER_KINDS: [&str; 15] = [
    "openai-compat",
    "openai-responses",
    "anthropic",
    "deepseek-chat",
    "gemini-live",
    "gemini-http",
    "qwen-omni-realtime",
    "ollama",
    "sglang-omni",
    "systemone",
    "openai-decisions",
    "openai-transcribe",
    "openai-grounding",
    "vla-msgpack",
    "aggregate",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelEdit {
    Add {
        name: String,
        provider: ProviderConfig,
    },
    Edit {
        original: String,
        name: String,
        provider: ProviderConfig,
    },
    Remove {
        name: String,
    },
    Bind {
        role: String,
        route: RoleRoute,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    AuthRequired,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    Endpoint,
    Dns,
    Tcp,
    Tls,
    Http,
    Websocket,
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProbeResult {
    pub status: ProbeStatus,
    pub latency_ms: Option<u64>,
    pub stage: ProbeStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

pub fn effective_model_id(provider: &ProviderConfig) -> Option<&str> {
    crate::models::Catalog::builtin().effective_model(provider)
}

/// DeskDive-only helpers layered over the canonical `cua_brain` provider config.
pub trait ProviderConfigExt {
    /// Whether this provider can serve `role` under the builtin catalog.
    fn supports_role(&self, role: &str) -> bool;

    /// Compatibility projection into the runtime v0.3 `ProfileConfig`.
    ///
    /// Named `legacy_profile` because `cua_brain::routing::ProviderConfig`
    /// already has an inherent `profile()` returning its own `ProfileConfig`.
    fn legacy_profile(&self) -> ProfileConfig;
}

impl ProviderConfigExt for ProviderConfig {
    fn supports_role(&self, role: &str) -> bool {
        crate::models::CapabilityRole::from_name(role)
            .is_some_and(|r| crate::models::Catalog::builtin().supports_role(self, r))
    }

    fn legacy_profile(&self) -> ProfileConfig {
        let profile = ProviderConfig::profile(self);
        ProfileConfig {
            cache: profile.cache,
            adapter: profile.adapter,
            model: profile.model,
            endpoint: profile.endpoint,
            api_key_env: profile.api_key_env.map(|key| key.as_str().to_owned()),
            thinking: profile.thinking,
            reasoning_effort: profile.reasoning_effort,
            timeout_secs: profile.timeout_secs,
            vision_max_edge: profile.vision_max_edge,
        }
    }
}

/// Runtime-only. The provider keeps its credential references, never the value.
#[derive(Debug)]
pub struct ResolvedRole {
    pub provider: ProviderConfig,
    pub credential: Option<SecretValue>,
    pub source: SecretSource,
    pub timeout: Duration,
}

/// Keep unversioned v0.3 profiles and v1-only sections on the same parser
/// regardless of whether the caller needs the full app or only the routes.
pub(crate) fn is_v1(doc: &toml_edit::DocumentMut) -> bool {
    !doc.contains_key("profiles")
        && !doc.contains_key("verify_roi")
        && ([
            "version",
            "providers",
            "control",
            "local_only",
            "ui",
            "memory",
            "recording",
            "watch",
            "uplinks",
            "delivery",
            "audio_input",
            "tts_profiles",
            "channels",
            "skydive",
            "chat",
            "assist",
            "targets",
            "tools",
            "session_retention",
            "media",
            "a11y",
            "voice",
        ]
        .iter()
        .any(|key| doc.contains_key(key))
            || doc
                .get("routing")
                .and_then(toml_edit::Item::as_table_like)
                .is_some_and(|routing| routing.contains_key("decide")))
}

impl AppConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ModelError> {
        let source = fs::read_to_string(path)
            .map_err(|e| invalid(&format!("Cannot read configuration ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    pub fn from_toml_str(source: &str) -> Result<Self, ModelError> {
        let doc = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| invalid("Invalid configuration TOML"))?;
        if !is_v1(&doc) {
            return legacy::normalize_v03(&RoutingConfig::from_toml_str(source)?);
        }
        lenient::parse_strict(source).map_err(|problem| problem.into_strict_error())
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        self.first_issue().map_err(FieldIssue::into_error)
    }

    /// The first rule it breaks, as `path：reason` for the user.
    #[must_use]
    pub fn broken_rule(&self) -> Option<String> {
        let issue = self.first_issue().err()?;
        Some(format!("{}：{}", lenient::dotted(&issue.segments), issue.human))
    }

    /// The first rule the typed configuration breaks, addressed by TOML key so
    /// the lenient loader can isolate exactly that entry.
    pub(crate) fn first_issue(&self) -> Result<(), FieldIssue> {
        if self.version.is_some_and(|v| v != 1) {
            return Err(FieldIssue::new("version", "unsupported configuration version (expected 1)", "不支持的配置版本，应为 1"));
        }
        ControlValidation::model_timeout_secs(self.control.model_timeout_secs)
            .map_err(|_| FieldIssue::new("control.model_timeout_secs", "must be positive", "必须大于 0"))?;
        if self
            .control
            .verify_roi
            .is_some_and(|r| r.width == 0 || r.height == 0)
        {
            return Err(FieldIssue::new("control.verify_roi", "width and height must be positive", "宽和高必须大于 0"));
        }
        if self.ui.hud_scale.is_some_and(|s| !s.is_finite() || s <= 0.) {
            return Err(FieldIssue::new("ui.hud_scale", "must be a finite positive number", "必须是大于 0 的数字"));
        }
        if self
            .ui
            .capsule_position
            .is_some_and(|p| !p.x.is_finite() || !p.y.is_finite())
        {
            return Err(FieldIssue::new("ui.capsule_position", "coordinates must be finite numbers", "坐标必须是有效数字"));
        }
        for (field, has_secret) in [
            (
                "control.monitor_id",
                self.control.monitor_id.as_deref().is_some_and(looks_secret),
            ),
            ("ui.locale", self.ui.locale.as_deref().is_some_and(looks_secret)),
            (
                "ui.skydive_gateway.base_url",
                looks_secret(&self.ui.skydive_gateway.base_url),
            ),
            (
                "ui.skydive_gateway.key_env",
                self.ui
                    .skydive_gateway
                    .key_env
                    .as_deref()
                    .is_some_and(looks_secret),
            ),
            (
                "control.wake_words",
                self.control.wake_words.iter().any(|word| looks_secret(word)),
            ),
        ] {
            if has_secret {
                return Err(FieldIssue::new(
                    field,
                    "remove literal credentials from settings",
                    "疑似包含密钥，请移除",
                ));
            }
        }
        self.ui
            .feedback
            .validate()
            .map_err(|msg| FieldIssue::nested("ui.feedback", msg))?;
        self.ui
            .plugins
            .validate()
            .map_err(|msg| FieldIssue::nested("ui.plugins", msg))?;
        self.ui
            .media_transform
            .validate()
            .map_err(|msg| FieldIssue::nested("ui.media_transform", msg))?;
        if self.control.wake_words.iter().any(|word| word.trim().is_empty()) {
            return Err(FieldIssue::new("control.wake_words", "wake words must not be blank", "唤醒词不能为空"));
        }
        if self.recording.output_dir.as_deref().is_some_and(|dir| {
            dir.trim().is_empty() || dir.contains(['\0', '\r', '\n']) || looks_secret(dir)
        }) {
            return Err(FieldIssue::new("recording.output_dir", "invalid recording directory", "录制目录无效"));
        }
        if let Some(eot) = &self.control.speech_eot {
            if eot
                .threshold
                .is_some_and(|t| !t.is_finite() || !(0.0..=1.0).contains(&t))
            {
                return Err(FieldIssue::new("control.speech_eot.threshold", "must be within 0.0..=1.0", "需在 0 到 1 之间"));
            }
            if let Some(endpoint) = eot.endpoint.as_deref() {
                let url = url::Url::parse(endpoint)
                    .map_err(|_| FieldIssue::new("control.speech_eot.endpoint", "invalid URL", "地址无效"))?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(FieldIssue::new("control.speech_eot.endpoint", "must be an http(s) URL without credentials, query or fragment", "需为 http(s) 地址，且不带账号、查询参数或锚点"));
                }
            } else if eot.enabled {
                return Err(FieldIssue::new("control.speech_eot.endpoint", "required when control.speech_eot.enabled is true", "启用断句服务时必须填写地址"));
            }
        }
        if self
            .watch
            .condition
            .as_deref()
            .is_some_and(|c| c.trim().is_empty() || c.contains('\0') || prose_has_secret(c))
        {
            return Err(FieldIssue::new("watch.condition", "must be non-blank without NUL or credentials", "不能为空，也不能包含密钥"));
        }
        for (name, uplink) in &self.uplinks {
            if name.trim().is_empty() {
                return Err(FieldIssue::new("uplinks", "invalid uplink name", "协作程序名称不能为空"));
            }
            if uplink.executable.trim().is_empty()
                || [name, &uplink.executable]
                    .into_iter()
                    .chain(&uplink.argv)
                    .any(|s| s.contains(['\0', '\r', '\n']) || looks_secret(s))
            {
                return Err(FieldIssue::at(
                    ["uplinks", name],
                    "invalid executable or arguments",
                    "启动命令无效或疑似包含密钥",
                ));
            }
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() || looks_secret(name) {
                return Err(FieldIssue::new("providers", "invalid provider name", "服务名称无效"));
            }
            // Canonical validation lives in `cua_brain::routing::ProviderConfig`.
            provider
                .validate()
                .map_err(|error| FieldIssue::nested_at(["providers", name], error.to_string()))?;
        }
        // Validate brain fallback order (63A §4.2): known providers, no duplicates or self-reference.
        {
            let mut seen = std::collections::BTreeSet::new();
            let primary = self.routing.brain.provider();
            for fallback in &self.routing.brain_fallbacks {
                let name = fallback.provider();
                if name.trim().is_empty() || route_is_builtin("brain", name) {
                    return Err(FieldIssue::new("routing.brain_fallbacks", "cannot reference built-in or empty providers", "备用服务不能为空，也不能是内置项"));
                }
                if name == primary && matches!(self.routing.brain, RoleRoute::Named(_)) && matches!(fallback, RoleRoute::Named(_)) {
                    return Err(FieldIssue::new("routing.brain_fallbacks", "cannot duplicate the primary brain route", "备用服务不能与首选服务相同"));
                }
                if !self.providers.contains_key(name) {
                    return Err(FieldIssue::new("routing.brain_fallbacks", "refers to an unknown provider", "指向的服务不存在"));
                }
                let dedupe_key = match fallback {
                    RoleRoute::Named(p) => (p.as_str(), ""),
                    RoleRoute::WithModel { provider, model } => (provider.as_str(), model.as_str()),
                };
                if !seen.insert(dedupe_key) {
                    return Err(FieldIssue::new("routing.brain_fallbacks", "contains duplicate entries", "备用服务有重复项"));
                }
            }
        }
        // Validate assist slots (63A §4.3).
        for (slot_name, slot) in [
            ("assist.vision", self.assist.vision.as_ref()),
            ("assist.ocr", self.assist.ocr.as_ref()),
        ] {
            if let Some(slot) = slot {
                let name = slot.provider();
                if name != "disabled" && !self.providers.contains_key(name) {
                    return Err(FieldIssue::new(
                        slot_name,
                        "refers to an unknown provider",
                        "指向的服务不存在",
                    ));
                }
            }
        }
        // Validate SkyDive settings (63A §4.1/4.5).
        for (field, has_secret) in [
            ("skydive.model", looks_secret(&self.skydive.model)),
            (
                "skydive.reasoning_effort",
                looks_secret(&self.skydive.reasoning_effort),
            ),
            (
                "skydive.instructions",
                prose_has_secret(&self.skydive.instructions),
            ),
            (
                "skydive.account_ref",
                self.skydive.account_ref.as_deref().is_some_and(looks_secret),
            ),
            (
                "skydive.save_directory",
                self.skydive
                    .save_directory
                    .as_deref()
                    .is_some_and(looks_secret),
            ),
            (
                "skydive.state_db",
                self.skydive.state_db.as_deref().is_some_and(looks_secret),
            ),
            (
                "skydive.trace_path",
                self.skydive.trace_path.as_deref().is_some_and(looks_secret),
            ),
            (
                "skydive.display.app_id",
                self.skydive
                    .display
                    .app_id
                    .as_deref()
                    .is_some_and(looks_secret),
            ),
            (
                "skydive.display.bound_window_id",
                self.skydive
                    .display
                    .bound_window_id
                    .as_deref()
                    .is_some_and(looks_secret),
            ),
            (
                "skydive.display.allowed_monitor_ids",
                self.skydive
                    .display
                    .allowed_monitor_ids
                    .as_deref()
                    .is_some_and(|ids| ids.iter().any(|m| looks_secret(m))),
            ),
        ] {
            if has_secret {
                return Err(FieldIssue::new(
                    field,
                    "remove literal credentials from settings",
                    "疑似包含密钥，请移除",
                ));
            }
        }
        if self.skydive.model.trim().is_empty() {
            return Err(FieldIssue::new("skydive.model", "must not be empty", "模型不能为空"));
        }
        // `history_retention_days` accepts any u16: 0 = unlimited, custom values allowed.
        // `video` accepts 0 (auto) dimensions/fps/bitrate: width/height 0 or even >= 2,
        // fps 0 (auto) or <= 240, bitrate_bps 0 (auto).
        {
            let video = &self.skydive.video;
            if video.width != 0 && (video.width < 2 || video.width % 2 != 0) {
                return Err(FieldIssue::new("skydive.video.width", "must be 0 (auto) or an even integer >= 2", "需为 0（自动）或不小于 2 的偶数"));
            }
            if video.height != 0 && (video.height < 2 || video.height % 2 != 0) {
                return Err(FieldIssue::new("skydive.video.height", "must be 0 (auto) or an even integer >= 2", "需为 0（自动）或不小于 2 的偶数"));
            }
            if video.fps > 240 {
                return Err(FieldIssue::new("skydive.video.fps", "must be 0 (auto) or at most 240", "需为 0（自动）或不超过 240"));
            }
        }
        // Validate chat settings (63A §4.2/4.6).
        if prose_has_secret(&self.chat.system_prompt) {
            return Err(FieldIssue::new("chat.system_prompt", "remove literal credentials from settings", "疑似包含密钥，请移除"));
        }
        if self
            .chat
            .tools
            .workspace_root
            .as_deref()
            .is_some_and(|w| w.contains('\0') || looks_secret(w))
        {
            return Err(FieldIssue::new("chat.tools.workspace_root", "invalid or secret-bearing path", "路径无效或疑似包含密钥"));
        }
        // Validate targets & tools settings (63A §4.6).
        for (id, dev) in &self.targets.devices {
            if id.trim().is_empty() {
                return Err(FieldIssue::new("targets.devices", "invalid target device id", "设备标识不能为空"));
            }
            if dev.label.trim().is_empty()
                || [
                    Some(id.as_str()),
                    Some(dev.label.as_str()),
                    dev.serial.as_deref(),
                    dev.provider.as_deref(),
                    dev.resource_id.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(looks_secret)
            {
                return Err(FieldIssue::at(
                    ["targets", "devices", id],
                    "invalid target device entry",
                    "设备信息不完整或疑似包含密钥",
                ));
            }
            if let Some(cred) = dev.credential_ref.as_deref() {
                reference(cred, true).map_err(|_| {
                    FieldIssue::credential_ref(["targets", "devices", id, "credential_ref"])
                })?;
            }
        }
        // `tools.ego.timeout_ms == 0` disables the per-call timeout cap; any
        // non-zero value is clamped by the Ego adapter at mount time.
        for (server_id, server) in &self.tools.mcp.servers {
            if server_id.trim().is_empty() {
                return Err(FieldIssue::at(
                    ["tools", "mcp", "servers", server_id],
                    "server id must be non-empty",
                    "服务标识不能为空",
                ));
            }
            if server.name.trim().is_empty() {
                return Err(FieldIssue::at(
                    ["tools", "mcp", "servers", server_id, "name"],
                    "server name must be non-empty",
                    "服务名称不能为空",
                ));
            }
            let command_or_url = server
                .command
                .as_deref()
                .into_iter()
                .chain(server.url.as_deref());
            if [Some(server_id.as_str()), Some(server.name.as_str())]
                .into_iter()
                .flatten()
                .chain(command_or_url)
                .chain(server.args.iter().map(String::as_str))
                .chain(server.allowed_tools.iter().map(String::as_str))
                .any(|s| s.contains('\0') || looks_secret(s))
            {
                return Err(FieldIssue::at(
                    ["tools", "mcp", "servers", server_id],
                    "invalid or secret-bearing configuration",
                    "内容无效或疑似包含密钥",
                ));
            }
            if let Some(cred) = server.credential_ref.as_deref() {
                reference(cred, true).map_err(|_| {
                    FieldIssue::credential_ref([
                        "tools",
                        "mcp",
                        "servers",
                        server_id,
                        "credential_ref",
                    ])
                })?;
            }
            for (k, v) in &server.env_refs {
                if k.trim().is_empty() || looks_secret(k) {
                    return Err(FieldIssue::at(
                        ["tools", "mcp", "servers", server_id, "env_refs"],
                        "invalid environment reference key",
                        "环境变量名无效",
                    ));
                }
                reference(v, true).map_err(|_| {
                    FieldIssue::credential_ref([
                        "tools", "mcp", "servers", server_id, "env_refs", k,
                    ])
                })?;
            }
        }
        // Validate Form B delivery, audio-input, per-channel overrides, and TTS profiles.
        let global_delivery =
            resolve_delivery_with_sources(Some(&self.delivery), &self.channels, None, None, false)
                .map_err(|e| FieldIssue::delivery(None, &e))?;
        if global_delivery.effective.mode != kiki_dive_contract::DeliveryMode::TextOnly {
            self.tts_binding_issue(None, &global_delivery.effective)?;
        }
        resolve_audio_input_with_sources(
            Some(&self.audio_input),
            &self.channels,
            None,
            None,
            false,
        )
        .map_err(|e| FieldIssue::delivery(None, &e))?;
        for channel_name in self.channels.keys() {
            if channel_name.trim().is_empty() || looks_secret(channel_name) {
                return Err(FieldIssue::new("channels", "invalid channel override name", "通道名称无效"));
            }
            let ch_delivery = resolve_delivery_with_sources(
                Some(&self.delivery),
                &self.channels,
                Some(channel_name),
                None,
                false,
            )
            .map_err(|e| FieldIssue::delivery(Some(channel_name), &e))?;
            if ch_delivery.effective.mode != kiki_dive_contract::DeliveryMode::TextOnly {
                self.tts_binding_issue(Some(channel_name), &ch_delivery.effective)?;
            }
            resolve_audio_input_with_sources(
                Some(&self.audio_input),
                &self.channels,
                Some(channel_name),
                None,
                false,
            )
            .map_err(|e| FieldIssue::delivery(Some(channel_name), &e))?;
        }
        for (name, profile) in &self.tts_profiles {
            if name.trim().is_empty() || looks_secret(name) {
                return Err(FieldIssue::new("tts_profiles", "invalid profile name", "配置名称无效"));
            }
            if let Some(key_ref) = profile.key_ref.as_deref() {
                reference(key_ref, true).map_err(|_| {
                    FieldIssue::credential_ref(["tts_profiles", name, "key_ref"])
                })?;
            }
            if profile.endpoint.as_deref().is_some_and(looks_secret) {
                return Err(FieldIssue::at(
                    ["tts_profiles", name, "endpoint"],
                    "remove literal credentials from tts_profiles",
                    "疑似包含密钥，请移除",
                ));
            }
        }
        crate::models::RoutePlan::resolve(self, &crate::models::Catalog::builtin())
            .map(drop)
            .map_err(|error| self.locate_route_issue(error))
    }

    pub fn validate_effective_tts_binding(
        &self,
        effective: &EffectiveDelivery,
    ) -> Result<(), ModelError> {
        self.tts_binding_issue(None, effective)
            .map_err(FieldIssue::into_error)
    }

    fn tts_binding_issue(
        &self,
        channel: Option<&str>,
        effective: &EffectiveDelivery,
    ) -> Result<(), FieldIssue> {
        use kiki_dive_contract::TtsBackendKind;
        let issue = |key: &str, detail: String, human: &str| {
            let mut segments = Vec::new();
            if let Some(name) = channel {
                segments.extend(["channels".to_owned(), name.to_owned()]);
            }
            segments.extend(["delivery", "tts", key].map(str::to_owned));
            FieldIssue {
                segments,
                detail,
                human: human.to_owned(),
            }
        };
        match effective.tts.backend {
            TtsBackendKind::Disabled
            | TtsBackendKind::Winrt
            | TtsBackendKind::VoiceHub
            | TtsBackendKind::Elevenlabs
            | TtsBackendKind::Bridge => Ok(()),
            TtsBackendKind::OpenAiCompatible => {
                let profile_name = effective
                    .tts
                    .profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| {
                        issue(
                            "profile",
                            "required when backend='openai_compatible'".into(),
                            "使用自定义朗读服务时必须选择朗读配置",
                        )
                    })?;
                let profile = self.tts_profiles.get(profile_name).ok_or_else(|| {
                    issue(
                        "profile",
                        format!("'{profile_name}' does not exist in [tts_profiles]"),
                        "指向的朗读配置不存在",
                    )
                })?;
                if profile
                    .endpoint
                    .as_deref()
                    .is_none_or(|endpoint| endpoint.trim().is_empty())
                {
                    return Err(issue(
                        "profile",
                        format!(
                            "tts_profiles.{profile_name}.endpoint is required for openai_compatible"
                        ),
                        "选中的朗读配置没有填写服务地址",
                    ));
                }
                Ok(())
            }
        }
    }

    /// Route resolution reports no key, so re-resolve each role alone to name
    /// the one that failed; the provider it points at stays loaded and editable.
    fn locate_route_issue(&self, error: ModelError) -> FieldIssue {
        let catalog = crate::models::Catalog::builtin();
        let solo = |role: &str, route: &RoleRoute| {
            let mut routing = RoleRoutes::default();
            match role {
                "speech" => routing.speech = route.clone(),
                "brain" => routing.brain = route.clone(),
                "decide" => routing.decide = route.clone(),
                "motor" => routing.motor = route.clone(),
                _ => routing.verify = route.clone(),
            }
            let probe = AppConfig {
                version: self.version,
                providers: self
                    .providers
                    .get_key_value(route.provider())
                    .map(|(name, provider)| (name.clone(), provider.clone()))
                    .into_iter()
                    .collect(),
                routing,
                control: self.control.clone(),
                ..AppConfig::default()
            };
            crate::models::RoutePlan::resolve(&probe, &catalog).err()
        };
        for (role, route) in self.routing.iter() {
            if let Some(error) = solo(role, route) {
                let name = route.provider();
                let human = if self.providers.contains_key(name) {
                    format!("服务「{name}」不能用于此处，请检查它的协议、模型和地址")
                } else {
                    "指向的服务不存在".to_owned()
                };
                return FieldIssue {
                    segments: vec!["routing".to_owned(), role.to_owned()],
                    detail: config_detail(error),
                    human,
                };
            }
        }
        FieldIssue {
            segments: vec!["routing".to_owned()],
            detail: config_detail(error),
            human: "模型分工无效".to_owned(),
        }
    }

    pub fn active_provider(
        &self,
        role: &str,
        route: &RoleRoute,
    ) -> Result<Option<ProviderConfig>, ModelError> {
        let name = route.provider();
        if matches!(
            (role, name),
            (_, "disabled")
                | ("speech", "passthrough")
                | ("speech", "voice-hub")
                | ("decide", "local")
                | ("motor", "direct")
                | ("verify", "os")
        ) {
            // Built-in routes ignore any stale model override from a previous choice.
            return Ok(None);
        }
        let mut provider = self
            .providers
            .get(name)
            .ok_or_else(|| invalid("Route refers to an unknown provider"))?
            .clone();
        if let RoleRoute::WithModel { model, .. } = route {
            provider.model = Some(model.clone());
        }
        provider.validate().map_err(crate::models::brain_error)?;
        if provider.protocol.is_none()
            && matches!(
                (role, provider.kind.as_str()),
                (_, "disabled")
                    | ("speech", "passthrough")
                    | ("decide", "local")
                    | ("motor", "direct")
                    | ("verify", "os")
            )
        {
            return Ok(Some(provider));
        }
        let role_kind = crate::models::CapabilityRole::from_name(role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let resolved =
            crate::models::Catalog::builtin().resolve_provider(name, &provider, role_kind)?;
        provider.endpoint = Some(resolved.endpoint.0);
        Ok(Some(provider))
    }

    pub fn resolve_role(
        &self,
        role: &str,
        store: &dyn CredentialsStore,
    ) -> Result<Option<ResolvedRole>, ModelError> {
        self.validate()?;
        let (_, route) = self
            .routing
            .iter()
            .find(|(key, _)| *key == role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let Some(provider) = self.active_provider(role, route)? else {
            return Ok(None);
        };
        let (credential, source) = store.resolve(&provider)?;
        let timeout = provider
            .timeout_secs
            .or(self.control.model_timeout_secs)
            .map(Duration::from_secs)
            .unwrap_or_else(|| ControlConfig::default().model_timeout);
        Ok(Some(ResolvedRole {
            provider,
            credential,
            source,
            timeout,
        }))
    }

    /// Resolve effective Form B `[delivery]` settings across all four layers with provenance.
    pub fn resolve_delivery(
        &self,
        channel: Option<&str>,
        call_patch: Option<&DeliveryPatch>,
        muted: bool,
    ) -> Result<ResolvedConfig<EffectiveDelivery>, kiki_dive_contract::DeliveryValidationError> {
        resolve_delivery_with_sources(
            Some(&self.delivery),
            &self.channels,
            channel,
            call_patch,
            muted,
        )
    }

    /// Resolve effective Form B `[audio_input]` settings across all four layers with provenance.
    pub fn resolve_audio_input(
        &self,
        channel: Option<&str>,
        call_patch: Option<&AudioInputPatch>,
        aec_hardware_verified: bool,
    ) -> Result<ResolvedConfig<EffectiveAudioInput>, kiki_dive_contract::DeliveryValidationError> {
        resolve_audio_input_with_sources(
            Some(&self.audio_input),
            &self.channels,
            channel,
            call_patch,
            aec_hardware_verified,
        )
    }
}

// Public fields can be edited after parsing. Check again at the persistence boundary.
impl Serialize for AppConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        self.validate().map_err(S::Error::custom)?;
        UncheckedAppConfig {
            config: self,
            sparse: true,
        }
        .serialize(serializer)
    }
}

/// Serializes without validating, for the field-by-field save that validates
/// each entry itself. Never write this output to disk unchecked.
pub(crate) struct UncheckedAppConfig<'a> {
    pub config: &'a AppConfig,
    /// Leave out sections that hold only defaults, as the file format does.
    pub sparse: bool,
}

impl Serialize for UncheckedAppConfig<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let Self { config, sparse } = *self;
        let mut state = serializer.serialize_struct("AppConfig", 23)?;
        state.serialize_field("version", &config.version)?;
        state.serialize_field("providers", &config.providers)?;
        state.serialize_field("routing", &config.routing)?;
        state.serialize_field("control", &config.control)?;
        state.serialize_field("local_only", &config.local_only)?;
        state.serialize_field("ui", &config.ui)?;
        state.serialize_field("memory", &config.memory)?;
        state.serialize_field("recording", &config.recording)?;
        state.serialize_field("watch", &config.watch)?;
        state.serialize_field("uplinks", &config.uplinks)?;
        if !sparse || config.media != divekit_contract::MediaPatch::default() {
            state.serialize_field("media", &config.media)?;
        }
        if !sparse || config.a11y != divekit_contract::A11yPatch::default() {
            state.serialize_field("a11y", &config.a11y)?;
        }
        if !sparse || config.delivery != DeliveryPatch::default() {
            state.serialize_field("delivery", &config.delivery)?;
        }
        if !sparse || config.audio_input != AudioInputPatch::default() {
            state.serialize_field("audio_input", &config.audio_input)?;
        }
        if !sparse || !config.tts_profiles.is_empty() {
            state.serialize_field("tts_profiles", &config.tts_profiles)?;
        }
        if !sparse || !config.channels.is_empty() {
            state.serialize_field("channels", &config.channels)?;
        }
        if !sparse || config.skydive != SkydiveSettings::default() {
            state.serialize_field("skydive", &config.skydive)?;
        }
        if !sparse || config.chat != ChatSettings::default() {
            state.serialize_field("chat", &config.chat)?;
        }
        if !sparse || config.assist != AssistSettings::default() {
            state.serialize_field("assist", &config.assist)?;
        }
        if !sparse || config.targets != TargetsSettings::default() {
            state.serialize_field("targets", &config.targets)?;
        }
        if !sparse || config.tools != ToolsSettings::default() {
            state.serialize_field("tools", &config.tools)?;
        }
        state.serialize_field("session_retention", &config.session_retention)?;
        if !sparse || config.voice != VoiceConfig::default() {
            state.serialize_field("voice", &config.voice)?;
        }
        state.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_config(endpoint: &str) -> String {
        format!(
            "version = 1\nlocal_only = true\n[routing]\nbrain = \"llama\"\n[providers.llama]\nkind = \"ollama\"\nmodel = \"llama3\"\nendpoint = \"{endpoint}\"\n"
        )
    }

    #[test]
    fn local_only_accepts_explicit_loopback_and_private_lan_providers() {
        for endpoint in [
            "http://127.0.0.1:11434",
            "http://127.0.0.2:11434",
            "http://localhost:11434",
            "http://[::1]:11434",
            "http://127.0.0.1:11434/v1",
            "http://192.168.1.20:11434",
            "http://10.0.0.5:8000/v1",
            "http://172.16.4.2:11434",
            "http://[fd12::1]:11434",
        ] {
            let config = AppConfig::from_toml_str(&loopback_config(endpoint))
                .unwrap_or_else(|e| panic!("{endpoint} must be accepted: {e}"));
            assert!(config.local_only);
            assert_eq!(config.routing.brain.provider(), "llama");
        }
    }

    #[test]
    fn local_only_from_file_accepts_loopback_provider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, loopback_config("http://127.0.0.1:11434"))
            .expect("write config");
        let config = AppConfig::from_file(&path).expect("local_only v1 config loads");
        assert!(config.local_only);
    }

    #[test]
    fn local_only_does_not_block_saving_cloud_or_lan_providers() {
        for (kind, model, extra) in [
            ("openai", "gpt-4o", ""),
            ("anthropic", "claude-sonnet-4", ""),
            ("deepseek", "deepseek-chat", ""),
            ("gemini-http", "gemini-2.5-pro", ""),
            (
                "qwen-omni-realtime",
                "qwen3.8-omni-flash-realtime",
                "endpoint = \"wss://dashscope.aliyuncs.com/api-ws/v1/realtime\"\n",
            ),
        ] {
            let source = format!(
                "version = 1\nlocal_only = true\n[routing]\nbrain = \"cloud\"\n[providers.cloud]\nkind = \"{kind}\"\nmodel = \"{model}\"\n{extra}"
            );
            let cfg = AppConfig::from_toml_str(&source)
                .unwrap_or_else(|e| panic!("local_only must not reject saving {kind}: {e}"));
            assert!(cfg.local_only);
        }
        for endpoint in [
            "https://api.openai.com/v1",
            "https://example.com/v1",
        ] {
            let cfg = AppConfig::from_toml_str(&loopback_config(endpoint))
                .unwrap_or_else(|e| panic!("local_only must not reject saving {endpoint}: {e}"));
            assert!(cfg.local_only);
        }
        // Embedded userinfo (literal credentials) is still rejected by provider validation.
        assert!(AppConfig::from_toml_str(&loopback_config(
            "http://user:pass@127.0.0.1:11434"
        ))
        .is_err());
    }

    #[test]
    fn zero_limits_disable_caps_for_timeout_cursor_and_ego() {
        let source = r#"
version = 1
[control]
model_timeout_secs = 0
[recording]
max_disk_mb = 0
[watch]
max_calls = 0
[skydive]
cursor_points_per_sec = 0
session_created_timeout_ms = 0
[skydive.video]
width = 1280
height = 720
fps = 60
bitrate_bps = 0
[tools.ego]
timeout_ms = 0
"#;
        let cfg = AppConfig::from_toml_str(source).expect("zero caps must be accepted");
        assert_eq!(cfg.control.model_timeout_secs, Some(0));
        assert_eq!(cfg.skydive.cursor_points_per_sec, 0);
        assert_eq!(cfg.skydive.session_created_timeout_ms, 0);
        assert_eq!(cfg.skydive.video.fps, 60);
        assert_eq!(cfg.skydive.video.bitrate_bps, 0);
        assert_eq!(cfg.tools.ego.timeout_ms, 0);
    }

    #[test]
    fn skydive_tool_result_budget_round_trips_with_legacy_and_unknown_settings() {
        let legacy = AppConfig::from_toml_str("version = 1\n[skydive]\nfuture_setting = true").unwrap();
        assert_eq!(legacy.skydive.max_tool_result_bytes, None);
        for budget in [0, 16_384, 65_536] {
            let raw = format!("version = 1\n[skydive]\nmax_tool_result_bytes = {budget}");
            let config = AppConfig::from_toml_str(&raw).unwrap();
            let round_trip = AppConfig::from_toml_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(round_trip.skydive.max_tool_result_bytes, Some(budget));
        }
    }

    #[test]
    fn skydive_display_distinguishes_default_all_from_explicit_empty_and_window_id() {
        let default_cfg = AppConfig::from_toml_str("version = 1\n").unwrap();
        assert_eq!(default_cfg.skydive.display.allowed_monitor_ids, None);

        let empty_cfg = AppConfig::from_toml_str(
            "version = 1\n[skydive.display]\nallowed_monitor_ids = []\nscope = \"window\"\nbound_window_id = \"win-123\"\n",
        )
        .unwrap();
        assert_eq!(empty_cfg.skydive.display.allowed_monitor_ids, Some(Vec::new()));
        assert_eq!(empty_cfg.skydive.display.scope, SkydiveDisplayScope::Window);
        assert_eq!(
            empty_cfg.skydive.display.bound_window_id.as_deref(),
            Some("win-123")
        );
        let serialized = toml::to_string_pretty(&empty_cfg).unwrap();
        let reparsed = AppConfig::from_toml_str(&serialized).unwrap();
        assert_eq!(reparsed.skydive.display.allowed_monitor_ids, Some(Vec::new()));
        assert_eq!(
            reparsed.skydive.display.bound_window_id.as_deref(),
            Some("win-123")
        );
    }

    #[test]
    fn unknown_fields_are_ignored_and_chat_tools_default_enabled() {
        let source = "version = 1\nlegacy_unused_key = 42\n[chat.tools]\nlegacy_nested = true\n";
        let config = AppConfig::from_toml_str(source).expect("unknown fields ignored gracefully");
        assert!(config.chat.tools.enable_read_builtins);
        assert!(config.chat.tools.enable_write_builtins);
        assert!(config.chat.tools.enable_run_command);
    }

    #[test]
    fn cloud_presets_still_parse_without_local_only() {
        let source = "version = 1\n[routing]\nbrain = \"cloud\"\n[providers.cloud]\nkind = \"openai\"\nmodel = \"gpt-4o\"\n";
        let config = AppConfig::from_toml_str(source).expect("cloud config remains valid");
        assert!(!config.local_only);
        assert_eq!(config.control.coexistence, CoexistencePolicy::default());
        assert_eq!(config.ui.feedback, InputFeedbackConfig::default());
        assert_eq!(config.ui.plugins, PluginSettings::default());
        assert_eq!(config.ui.media_transform, MediaTransformConfig::default());
    }

    #[test]
    fn stage3_ui_feedback_plugins_and_media_transform_roundtrip() {
        let source = r#"
version = 1
[routing]
brain = "cloud"

[providers.cloud]
kind = "openai"
model = "gpt-4o"

[control.coexistence]
operation_mode = "background_strict"
auto_yield = false
deadband_px = 8

[ui]
theme = "light"
capsule_anchor = "right"

[ui.feedback]
hold_ms = 3200
keystroke_mode = "all_keys"
keystroke_animation = "slide"
cursor_size_px = 32
muted_apps = ["1Password", "KeePassXC"]

[ui.feedback.refresh_mode]
mode = "fixed"
hz = 90

[ui.plugins]
active_ui_pack = "minimal-blue"
enabled_plugins = ["community.mech-keyhud"]
ws_broadcast_enabled = true

[ui.media_transform]
max_edge_px = 1600
jpeg_quality = 85
thumbnail_max_edge_px = 360

[ui.media_transform.channel_overrides.ego]
jpeg_quality = 92
"#;
        let cfg = AppConfig::from_toml_str(source).expect("stage 3 config parses");
        assert_eq!(cfg.control.coexistence.operation_mode, OperationMode::BackgroundStrict);
        assert!(!cfg.control.coexistence.auto_yield);
        assert_eq!(cfg.ui.feedback.hold_ms, 3200);
        assert_eq!(cfg.ui.feedback.refresh_mode, RefreshMode::Fixed { hz: 90 });
        assert_eq!(cfg.ui.plugins.active_ui_pack.as_deref(), Some("minimal-blue"));
        assert_eq!(cfg.ui.media_transform.max_edge_px, 1600);

        let serialized = toml::to_string(&cfg).expect("serialize stage 3 config");
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse serialized config");
        assert_eq!(reparsed.ui.feedback, cfg.ui.feedback);
        assert_eq!(reparsed.ui.plugins, cfg.ui.plugins);
        assert_eq!(reparsed.ui.media_transform, cfg.ui.media_transform);

        // Single source of truth: `[ui.media_transform]` drives `AppConfig::config_resolver()`.
        let ego_media = cfg
            .resolve_media(Some("ego"), None, None)
            .expect("resolve ego channel media from ui.media_transform");
        assert_eq!(ego_media.max_edge, Some(1600));
        assert_eq!(ego_media.jpeg_quality, 92);
    }

    #[test]
    fn stage3_ui_feedback_bounds_accept_ui_values_and_reject_truly_invalid() {
        let bad_hold = r#"
version = 1
[routing]
[ui.feedback]
hold_ms = 50
"#;
        let err = AppConfig::from_toml_str(bad_hold).expect_err("hold_ms 50 must be rejected");
        assert!(err.to_string().contains("ui.feedback"), "field path missing: {err}");

        let bad_hz = r#"
version = 1
[routing]
[ui.feedback.refresh_mode]
mode = "fixed"
hz = 1001
"#;
        assert!(AppConfig::from_toml_str(bad_hz).is_err());

        // UI-legal values (zero = auto/off, wide ranges) must validate cleanly.
        let ui_legal = r#"
version = 1
[routing]
[ui.feedback]
hold_ms = 0
fade_ms = 0
cursor_size_px = 8
trail_lifetime_ms = 0
max_visible_pills = 9
edge_glow_px = 49
[ui.feedback.refresh_mode]
mode = "fixed"
hz = 500
"#;
        AppConfig::from_toml_str(ui_legal).expect("UI-legal feedback values must save cleanly");
    }

    #[test]
    fn default_config_contains_zero_private_domains() {
        let cfg = AppConfig::default();
        assert!(cfg.ui.skydive_gateway.base_url.is_empty());
        let serialized = toml::to_string(&cfg).expect("serialize default config");
        let lower = serialized.to_ascii_lowercase();
        for forbidden in ["zjuam.art", "kaimu-pdm-xp", "dev-winsrv", "assistant-pve"] {
            assert!(
                !lower.contains(forbidden),
                "default AppConfig must not contain private identifier {forbidden}"
            );
        }
    }

    #[test]
    fn pack_d_63a_fields_roundtrip_and_control_config_maps_coexistence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deskdive.toml");
        let source = r#"
version = 1

[providers.primary]
kind = "openai-responses"
display_name = "Primary OpenAI"
model = "gpt-5"

[providers.backup]
kind = "anthropic"
display_name = "Backup Claude"
model = "claude-sonnet-4"

[routing]
brain = "primary"
brain_fallbacks = ["backup"]

[control]
default_engine = "skydive"

[control.coexistence]
operation_mode = "background_strict"
auto_yield = true
deadband_px = 12

[ui.skydive_gateway]
media_mode = "direct"

[delivery]
mode = "sync_with_audio"
sync_hold_timeout_ms = 0

[delivery.tts]
first_pcm_timeout_ms = 15000
stream_idle_timeout_ms = 10000
start_deadline_ms = 60000

[audio_input.duplex]
gate_timeout_ms = 0

[skydive]
access_method = "relay"
model = "sd-fast"
reasoning_effort = "high"
history_retention_days = 14
cursor_speed = "careful"
cursor_points_per_sec = 2600
stroke_settle_ms = 16

[skydive.display]
strategy = "main_with_strip"
allowed_monitor_ids = ["monitor-0", "monitor-1"]
scope = "app"
app_id = "notepad.exe"

[skydive.video]
width = 1280
height = 720
fps = 15
bitrate_bps = 3000000
intra_frame_period = 30
quality_policy = "adaptive"

[chat]
system_prompt = "Keep replies concise."

[chat.tools]
workspace_root = "C:/workspace"
enable_read_builtins = true
enable_write_builtins = false
enable_run_command = false
enable_host_delivery = true

[assist]
vision = "primary"
ocr = { provider = "backup", model = "claude-haiku" }

[targets]
default_id = "local"

[targets.devices.phone1]
kind = "android"
label = "Test Phone"
serial = "emulator-5554"

[tools.ego]
timeout_ms = 180000

[tools.permissions.chat]
send_user_message = true
run_command = false

[tools.mcp.servers.docs]
name = "Docs MCP"
transport = "http"
enabled = false
url = "https://mcp.example.test/mcp"
credential_ref = "DOCS_MCP_TOKEN"
allowed_tools = ["search_docs"]
"#;
        fs::write(&path, source).expect("write deskdive.toml");
        let cfg = AppConfig::from_file(&path).expect("parse 63A deskdive.toml");
        assert_eq!(cfg.control.default_engine, Some(DefaultEngine::Skydive));
        assert_eq!(cfg.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);
        assert_eq!(cfg.routing.brain_fallbacks.len(), 1);
        assert_eq!(cfg.routing.brain_fallbacks[0].provider(), "backup");
        assert_eq!(cfg.providers["primary"].display_name.as_deref(), Some("Primary OpenAI"));
        assert_eq!(cfg.delivery.sync_hold_timeout_ms, Some(0));
        assert_eq!(cfg.audio_input.duplex.as_ref().and_then(|d| d.gate_timeout_ms), Some(0));
        assert_eq!(cfg.skydive.video.quality_policy, SkydiveVideoQualityPolicy::Adaptive);
        assert_eq!(cfg.skydive.display.strategy, SkydiveDisplayStrategy::MainWithStrip);
        assert_eq!(
            cfg.skydive.display.allowed_monitor_ids,
            Some(vec!["monitor-0".to_owned(), "monitor-1".to_owned()])
        );
        assert!(!cfg.chat.tools.enable_write_builtins);
        assert!(!cfg.chat.tools.enable_run_command);
        assert!(cfg.chat.tools.enable_host_delivery);

        // Verify ControlConfig faithfully maps coexistence & deadband_px (63A §4.4 fix).
        let ctrl = ControlConfig::from(&cfg);
        assert_eq!(ctrl.coexistence.operation_mode, OperationMode::BackgroundStrict);
        assert!(ctrl.coexistence.auto_yield);
        assert_eq!(ctrl.coexistence.deadband_px, 12);
        assert!((ctrl.deadband_px - 12.0).abs() < f64::EPSILON);

        // Round-trip through TOML serialization without loss.
        let serialized = toml::to_string_pretty(&cfg).expect("serialize 63A config");
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse 63A config");
        assert_eq!(reparsed, cfg);
        assert!(!dir.path().join("config.toml").exists());
    }

    #[test]
    fn default_display_shares_all_monitors_with_main_with_strip_and_capsule_visible() {
        let cfg = AppConfig::default();
        assert_eq!(
            cfg.skydive.display.strategy,
            SkydiveDisplayStrategy::MainWithStrip
        );
        assert!(cfg.skydive.display.allowed_monitor_ids.is_none());
        assert!(cfg.ui.capsule_visible);
        assert!(cfg.ui.motion_trail);
        assert!(cfg.chat.tools.enable_read_builtins);
        assert!(cfg.chat.tools.enable_write_builtins);
        assert!(cfg.chat.tools.enable_run_command);
        assert!(cfg.chat.tools.enable_host_delivery);
    }

    #[test]
    fn default_config_dir_precedence_prefers_kikidive_home_then_rustcua_then_dot_kikidive() {
        let home = PathBuf::from("/users/demo");
        assert_eq!(
            default_config_dir_with(Some("  /custom/kiki  "), Some("/legacy/env"), Some(home.clone())),
            Some(PathBuf::from("/custom/kiki"))
        );
        assert_eq!(
            default_config_dir_with(Some("   "), Some("/legacy/env"), Some(home.clone())),
            Some(PathBuf::from("/legacy/env"))
        );
        assert_eq!(
            default_config_dir_with(None, None, Some(home.clone())),
            Some(home.join(".kikidive"))
        );
    }

    #[test]
    fn legacy_fallback_path_for_reads_legacy_only_when_primary_missing() {
        let root = tempfile::tempdir().expect("tempdir");
        let new_home = root.path().join(".kikidive");
        let legacy_home = root.path().join(".config").join("deskdive");
        fs::create_dir_all(&new_home).expect("mkdir new");
        fs::create_dir_all(&legacy_home).expect("mkdir legacy");
        let legacy_cfg = legacy_home.join(PRIMARY_CONFIG_FILE_NAME);
        fs::write(&legacy_cfg, "version = 1\n").expect("write legacy");

        assert_eq!(
            legacy_fallback_path_for(&new_home, &legacy_home, PRIMARY_CONFIG_FILE_NAME),
            Some(legacy_cfg.clone())
        );

        let primary_cfg = new_home.join(PRIMARY_CONFIG_FILE_NAME);
        fs::write(&primary_cfg, "version = 1\n").expect("write primary");
        assert_eq!(
            legacy_fallback_path_for(&new_home, &legacy_home, PRIMARY_CONFIG_FILE_NAME),
            None
        );
    }

    #[test]
    fn resolve_readable_config_toml_in_follows_four_level_priority_chain() {
        let root = tempfile::tempdir().expect("tempdir");
        let cfg_dir = root.path().join(".kikidive");
        let legacy_dir = root.path().join(".config").join("deskdive");
        fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
        fs::create_dir_all(&legacy_dir).expect("mkdir legacy");

        assert_eq!(resolve_readable_config_toml_in(&cfg_dir, Some(&legacy_dir)), None);

        // 4. ~/.config/deskdive/deskdive.toml
        let p4 = legacy_dir.join(LEGACY_CONFIG_FILE_NAME);
        fs::write(&p4, "version = 1\n").expect("write p4");
        assert_eq!(
            resolve_readable_config_toml_in(&cfg_dir, Some(&legacy_dir)),
            Some((p4.clone(), true))
        );

        // 3. ~/.config/deskdive/config.toml outranks ~/.config/deskdive/deskdive.toml
        let p3 = legacy_dir.join(PRIMARY_CONFIG_FILE_NAME);
        fs::write(&p3, "version = 1\n").expect("write p3");
        assert_eq!(
            resolve_readable_config_toml_in(&cfg_dir, Some(&legacy_dir)),
            Some((p3.clone(), true))
        );

        // 2. config_dir/deskdive.toml outranks ~/.config/deskdive/config.toml
        let p2 = cfg_dir.join(LEGACY_CONFIG_FILE_NAME);
        fs::write(&p2, "version = 1\n").expect("write p2");
        assert_eq!(
            resolve_readable_config_toml_in(&cfg_dir, Some(&legacy_dir)),
            Some((p2.clone(), true))
        );

        // 1. config_dir/config.toml outranks config_dir/deskdive.toml
        let p1 = cfg_dir.join(PRIMARY_CONFIG_FILE_NAME);
        fs::write(&p1, "version = 1\n").expect("write p1");
        assert_eq!(
            resolve_readable_config_toml_in(&cfg_dir, Some(&legacy_dir)),
            Some((p1, false))
        );
    }

    #[test]
    fn skydive_reasoning_effort_accepts_all_9_levels_and_legacy_minimal() {
        for level in [
            "none", "xlow", "low", "medium", "high", "xhigh", "2xhigh", "3xhigh", "max", "minimal",
        ] {
            let mut cfg = AppConfig::default();
            cfg.skydive.reasoning_effort = level.to_owned();
            cfg.validate()
                .unwrap_or_else(|err| panic!("effort {level} must pass validate(): {err}"));
            let encoded = toml::to_string_pretty(&cfg).expect("encode toml");
            let decoded: AppConfig = toml::from_str(&encoded).expect("decode toml");
            assert_eq!(decoded.skydive.reasoning_effort, level);
        }
    }

    #[test]
    fn full_duplex_aec_and_zero_echo_tail_with_relay_and_deepseek_loads_cleanly() {
        let source = r#"
version = 1
local_only = false

[providers.deepseek]
kind = "deepseek"
display_name = "DeepSeek 官方直连"
protocol = "openai-chat"
endpoint = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "DEEPSEEK_API_KEY"

[providers.deepseek_pro]
kind = "deepseek"
display_name = "DeepSeek V4 Pro 官方直连"
protocol = "openai-chat"
endpoint = "https://api.deepseek.com/v1"
model = "deepseek-v4-pro"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "DEEPSEEK_API_KEY"

[routing]
speech = "disabled"
brain = "deepseek"
brain_fallbacks = ["deepseek_pro"]
decide = "local"
motor = "direct"
verify = "os"

[control]
default_engine = "skydive"
execution_mode = "standard"
pacing = "standard"

[ui.skydive_gateway]
enabled = true
base_url = "https://relay.example.test"
media_mode = "cpr_relay"
key_env = "CPR_SKYDIVE_CLIENT_KEY"

[audio_input.duplex]
mode = "aec_duplex"
barge_in = true
echo_tail_ms = 0

[skydive]
access_method = "relay"
model = "sd-fast"
reasoning_effort = "medium"
"#;
        let cfg = AppConfig::from_toml_str(source)
            .expect("full-duplex aec_duplex + echo_tail_ms=0 + relay + deepseek must parse cleanly");
        assert_eq!(cfg.control.default_engine, Some(DefaultEngine::Skydive));
        assert_eq!(cfg.skydive.access_method, SkydiveAccessMethod::Relay);
        assert_eq!(cfg.ui.skydive_gateway.base_url, "https://relay.example.test");
        assert_eq!(cfg.providers.len(), 2);
        assert_eq!(
            cfg.audio_input.duplex.as_ref().and_then(|d| d.echo_tail_ms),
            Some(0)
        );
    }

    #[test]
    fn chat_auto_compact_tokens_defaults_to_250k_preserves_zero_and_adaptive_post_action() {
        let default_cfg = AppConfig::default();
        assert_eq!(default_cfg.chat.auto_compact_tokens, 250_000);
        assert_eq!(
            default_cfg.chat.cursor_mode,
            divekit_contract::CursorCompositionMode::Native
        );
        assert_eq!(default_cfg.chat.post_action.mode, PostActionMode::Adaptive);
        assert_eq!(default_cfg.chat.post_action.stable_ms, 70);
        assert_eq!(default_cfg.chat.post_action.nochange_ms, 200);
        assert_eq!(default_cfg.chat.post_action.max_wait_ms, 400);
        assert_eq!(default_cfg.chat.post_action.sample_ms, 32);

        // Legacy config missing new fields fills defaults cleanly.
        let legacy = AppConfig::from_toml_str(
            "version = 1\n[chat]\nsystem_prompt = \"hi\"\n[chat.post_action]\nsettle_ms = 50\nrecheck_unchanged_ms = 180\n",
        )
        .expect("legacy chat config");
        assert_eq!(legacy.chat.auto_compact_tokens, 250_000);
        assert_eq!(
            legacy.chat.cursor_mode,
            divekit_contract::CursorCompositionMode::Native
        );
        assert_eq!(legacy.chat.post_action.mode, PostActionMode::Adaptive);

        // Legacy explicit zero-wait (`settle_ms = 0, recheck_unchanged_ms = 0`, no `mode`)
        // MUST keep `Fixed` zero-wait instead of imposing ~200ms adaptive wait.
        let legacy_zero_wait = AppConfig::from_toml_str(
            "version = 1\n[chat.post_action]\nsettle_ms = 0\nrecheck_unchanged_ms = 0\n",
        )
        .expect("legacy zero-wait config");
        assert_eq!(
            legacy_zero_wait.chat.post_action.mode,
            PostActionMode::Fixed
        );
        assert_eq!(legacy_zero_wait.chat.post_action.settle_ms, 0);
        assert_eq!(legacy_zero_wait.chat.post_action.recheck_unchanged_ms, 0);

        // Explicit 0 disables auto compaction and round-trips faithfully.
        let disabled = AppConfig::from_toml_str(
            "version = 1\n[chat]\nauto_compact_tokens = 0\ncursor_mode = \"high_contrast\"\n[chat.post_action]\nmode = \"fixed\"\nmax_wait_ms = 0\n",
        )
        .expect("disabled auto_compact config");
        assert_eq!(disabled.chat.auto_compact_tokens, 0);
        assert_eq!(
            disabled.chat.cursor_mode,
            divekit_contract::CursorCompositionMode::HighContrast
        );
        assert_eq!(disabled.chat.post_action.mode, PostActionMode::Fixed);
        assert_eq!(disabled.chat.post_action.max_wait_ms, 0);
        let serialized = toml::to_string_pretty(&disabled).expect("serialize");
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse");
        assert_eq!(reparsed.chat, disabled.chat);
    }

    #[test]
    fn chat_initial_screen_mode_and_vision_a11y_defaults_and_round_trip() {
        let default_cfg = AppConfig::default();
        assert_eq!(default_cfg.chat.initial_screen_mode, InitialScreenMode::Auto);
        assert!(default_cfg.chat.vision_a11y.is_active());
        assert_eq!(default_cfg.chat.vision_a11y.max_nodes, 40);
        assert_eq!(default_cfg.chat.vision_a11y.max_depth, 4);
        assert_eq!(default_cfg.chat.vision_a11y.timeout_ms, 180);

        // Legacy TOML omitting new fields loads cleanly with defaults.
        let legacy = AppConfig::from_toml_str("version = 1\n[chat]\nsystem_prompt = \"legacy\"\n")
            .expect("legacy config");
        assert_eq!(legacy.chat.initial_screen_mode, InitialScreenMode::Auto);
        assert_eq!(legacy.chat.vision_a11y, VisionA11ySettings::default());
        assert_eq!(legacy.chat.adaptive_thinking, AdaptiveThinkingSettings::default());
        assert_eq!(legacy.chat.adaptive_thinking.mode, ThinkingPolicyMode::Adaptive);
        assert_eq!(legacy.chat.adaptive_thinking.baseline_effort, None);
        assert_eq!(legacy.chat.adaptive_thinking.cruise_effort, "low");
        assert_eq!(legacy.chat.adaptive_thinking.sticky_steps, 2);
        assert_eq!(legacy.chat.adaptive_thinking.calm_steps, 2);
        assert_eq!(
            legacy.chat.vision_history_hysteresis,
            VisionHistoryHysteresisConfig {
                enabled: true,
                high_water_frames: 5,
                low_water_frames: 2,
            }
        );
        // Partial `[chat.vision_history_hysteresis]` preserves App default `enabled = true`.
        let partial_hyst = AppConfig::from_toml_str(
            "version = 1\n[chat.vision_history_hysteresis]\nhigh_water_frames = 3\nlow_water_frames = 1\n",
        )
        .expect("partial hysteresis");
        assert_eq!(
            partial_hyst.chat.vision_history_hysteresis,
            VisionHistoryHysteresisConfig {
                enabled: true,
                high_water_frames: 3,
                low_water_frames: 1,
            }
        );
        assert!(legacy.chat.streaming_readonly_tool_prefetch);

        // Explicit modes and zero-disabled vision_a11y round-trip cleanly.
        let custom = AppConfig::from_toml_str(
            r#"
            version = 1
            [chat]
            initial_screen_mode = "never"
            streaming_readonly_tool_prefetch = false
            [chat.vision_a11y]
            enabled = true
            max_nodes = 0
            max_depth = 3
            timeout_ms = 120
            [chat.adaptive_thinking]
            mode = "fixed"
            baseline_effort = "high"
            cruise_effort = "minimal"
            sticky_steps = 0
            calm_steps = 3
            [chat.vision_history_hysteresis]
            enabled = false
            high_water_frames = 6
            low_water_frames = 1
            "#,
        )
        .expect("custom chat policy");
        assert_eq!(custom.chat.initial_screen_mode, InitialScreenMode::Never);
        assert!(!custom.chat.streaming_readonly_tool_prefetch);
        assert_eq!(custom.chat.vision_a11y.max_nodes, 0);
        assert!(!custom.chat.vision_a11y.is_active());
        assert!(custom.chat.vision_a11y.effective_budget().is_none());
        assert_eq!(custom.chat.adaptive_thinking.mode, ThinkingPolicyMode::Fixed);
        assert_eq!(
            custom.chat.adaptive_thinking.baseline_effort.as_deref(),
            Some("high")
        );
        assert_eq!(custom.chat.adaptive_thinking.cruise_effort, "minimal");
        assert_eq!(custom.chat.adaptive_thinking.sticky_steps, 0);
        assert_eq!(custom.chat.adaptive_thinking.calm_steps, 3);
        assert!(!custom.chat.vision_history_hysteresis.enabled);
        assert_eq!(custom.chat.vision_history_hysteresis.high_water_frames, 6);
        assert_eq!(custom.chat.vision_history_hysteresis.low_water_frames, 1);

        let always = AppConfig::from_toml_str(
            r#"
            version = 1
            [chat]
            initial_screen_mode = "always"
            [chat.vision_a11y]
            max_nodes = 28
            max_depth = 3
            timeout_ms = 150
            "#,
        )
        .expect("always chat policy");
        assert_eq!(always.chat.initial_screen_mode, InitialScreenMode::Always);
        let budget = always.chat.vision_a11y.effective_budget().expect("active");
        assert_eq!(budget.max_nodes, 28);
        assert_eq!(budget.max_depth, 3);
        assert_eq!(budget.timeout_ms, 150);

        let serialized = toml::to_string_pretty(&always).expect("serialize");
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse");
        assert_eq!(reparsed.chat, always.chat);
    }

    #[test]
    fn uncompiled_tts_backends_do_not_block_config_validation_or_save() {
        for backend in ["winrt", "voice_hub"] {
            let source = format!(
                "version = 1\n[delivery]\nmode = \"sync_with_audio\"\n[delivery.tts]\nbackend = \"{backend}\"\n[skydive]\nmodel = \"gpt-5\"\n"
            );
            let cfg = AppConfig::from_toml_str(&source)
                .unwrap_or_else(|e| panic!("backend={backend} must validate cleanly: {e}"));
            cfg.validate()
                .unwrap_or_else(|e| panic!("backend={backend} validate() must succeed: {e}"));
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("config.toml");
            std::fs::write(&path, &source).expect("seed");
            let report = persist::update_app_config(&path, |c| {
                c.skydive.model = "sd-updated".into();
                vec!["skydive.model".into()]
            })
            .expect("saving unrelated skydive field must succeed");
            assert!(report.rejected.is_empty(), "backend={backend}: {:?}", report.rejected);
            assert!(
                report.invalid_fields.is_empty(),
                "backend={backend}: {:?}",
                report.invalid_fields
            );
            assert_eq!(report.config.skydive.model, "sd-updated");
        }
        // `tts_binding_issue` / `validate_effective_tts_binding` must not reject any uncompiled backend.
        let cfg = AppConfig::default();
        for backend in [
            kiki_dive_contract::TtsBackendKind::Winrt,
            kiki_dive_contract::TtsBackendKind::VoiceHub,
            kiki_dive_contract::TtsBackendKind::Elevenlabs,
            kiki_dive_contract::TtsBackendKind::Bridge,
        ] {
            let mut effective = EffectiveDelivery::default();
            effective.mode = kiki_dive_contract::DeliveryMode::SyncWithAudio;
            effective.tts.backend = backend;
            cfg.validate_effective_tts_binding(&effective)
                .unwrap_or_else(|e| panic!("tts_binding_issue must accept {backend:?}: {e}"));
        }
        // Structural error on openai_compatible (missing profile) still fails cleanly.
        let missing_profile = AppConfig::from_toml_str(
            "version = 1\n[delivery]\nmode = \"sync_with_audio\"\n[delivery.tts]\nbackend = \"openai_compatible\"\n",
        );
        assert!(missing_profile.is_err());
    }

    #[test]
    fn prose_has_secret_allows_long_digit_prose_and_blocks_known_secret_literals() {
        let long_instructions = format!(
            "{} use sk-learn-classifier-2025, aizawa_2024_benchmark_model, eyjafjallajokull_2010, Bearer token docs, order_98765432101234567890",
            "长指令文本0123456789".repeat(3000)
        );
        assert!(long_instructions.len() > 32_768);
        let mut cfg = AppConfig::default();
        cfg.skydive.instructions = long_instructions;
        cfg.chat.system_prompt =
            "Prefer sk-learn-pipeline-2025 with Bearer auth explanation and id_12345678901234567890."
                .into();
        cfg.control.wake_enabled = true;
        cfg.control.speech_eot = Some(SpeechEotConfig {
            enabled: true,
            endpoint: Some("https://eot.remote.example/v1".into()),
            threshold: Some(0.5),
            ..Default::default()
        });
        cfg.validate()
            .expect("benign long prose with digits and remote speech_eot must validate");

        for secret in [
            "key is sk-1234567890abcdefghij1234 here",
            "token ghp_1234567890abcdef1234567890abcdef1234",
            "google AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGewQe",
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----",
        ] {
            let mut bad = AppConfig::default();
            bad.chat.system_prompt = secret.into();
            assert!(
                bad.validate().is_err(),
                "known secret literal must be rejected: {secret}"
            );
            let mut bad_sd = AppConfig::default();
            bad_sd.skydive.instructions = secret.into();
            assert!(
                bad_sd.validate().is_err(),
                "known secret literal in skydive.instructions must be rejected: {secret}"
            );
        }
    }
}
