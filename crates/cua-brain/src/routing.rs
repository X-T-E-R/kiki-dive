//! Model route resolution across non-realtime, realtime, and local backends.
//!
//! Ported from `upstream lymvista/DeskDive (src/models/routing.rs:1-761)` and
//! `upstream lymvista/DeskDive (src/config/mod.rs:81-883)`, adapted for the standalone
//! `cua-brain` crate. Configuration stores only [`crate::key_ref::KeyRef`]
//! names, never raw credentials.

use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use cua_contract::Rect;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::{
    catalog::{CapabilityRole, Catalog, EnginePresetId, RoutePlan, WireProtocol},
    key_ref::{self, KeyRef, KeyRefStore, SecretSource, SecretValue},
    local_guard::{self, LocalModePolicy},
};

/// The shared error type for routing, credentials, egress guards and adapters.
#[derive(Debug, Error)]
pub enum BrainError {
    #[error("invalid model configuration: {0}")]
    Config(String),
    #[error("invalid key reference: {reason}")]
    InvalidKeyRef { reason: String },
    #[error("credential '{key_ref}' is not available in the environment or private credential file")]
    MissingCredential { key_ref: String },
    #[error("credential file operation failed ({kind:?})")]
    CredentialIo { kind: std::io::ErrorKind },
    #[error("cloud egress blocked for host '{host}': {reason}")]
    CloudEgressBlocked { host: String, reason: String },
    #[error("vision input required for {provider}: {reason}")]
    VisionRequired {
        provider: String,
        model: Option<String>,
        reason: String,
    },
    #[error("model unavailable: {0}")]
    Unavailable(String),
    #[error("model transport failed: {0}")]
    Transport(String),
    #[error("invalid model response: {0}")]
    Protocol(String),
    #[error("model endpoint returned HTTP {status}")]
    HttpStatus { status: u16, label: Option<String> },
    #[error("model deadline exceeded")]
    DeadlineExceeded,
    #[error("model request cancelled")]
    Cancelled,
    #[error("session budget exceeded: {0}")]
    BudgetExceeded(String),
}

pub type BrainResult<T> = Result<T, BrainError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QwenRegion {
    #[default]
    Beijing,
    Singapore,
}

/// Explicit computer-use wire dialect selected per provider route.
///
/// Transport (`WireProtocol`) and model CUA dialect are orthogonal: never guess
/// dialect from model-name substrings. Defaults to standard native function tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CuaDialect {
    #[default]
    Tools,
    OpenaiComputer,
    AnthropicComputer,
    GeminiComputer,
    QwenVl,
    UiTars,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCacheConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_breakpoint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_prefix: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_prompt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_slot: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<String>,
}

/// A versioned provider entry. Credential fields are `KeyRef` names only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<CuaDialect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<QwenRegion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<KeyRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_name: Option<KeyRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Explicit capability honesty override. `false` marks a text-only model;
    /// `true` marks a vision-capable model even when the protocol is generic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_max_edge: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<ProviderCacheConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// A shared provider can serve different models for different roles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RoleRoute {
    Named(String),
    WithModel { provider: String, model: String },
}

impl From<&str> for RoleRoute {
    fn from(name: &str) -> Self {
        Self::Named(name.into())
    }
}

impl RoleRoute {
    pub fn provider(&self) -> &str {
        match self {
            Self::Named(name) | Self::WithModel { provider: name, .. } => name,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleRoutes {
    pub speech: RoleRoute,
    pub brain: RoleRoute,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub brain_fallbacks: Vec<RoleRoute>,
    pub decide: RoleRoute,
    pub motor: RoleRoute,
    pub verify: RoleRoute,
}

impl Default for RoleRoutes {
    fn default() -> Self {
        Self {
            speech: "disabled".into(),
            brain: "disabled".into(),
            brain_fallbacks: Vec::new(),
            decide: "local".into(),
            motor: "direct".into(),
            verify: "os".into(),
        }
    }
}

impl RoleRoutes {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &RoleRoute)> {
        [
            ("speech", &self.speech),
            ("brain", &self.brain),
            ("decide", &self.decide),
            ("motor", &self.motor),
            ("verify", &self.verify),
        ]
        .into_iter()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlSettings {
    pub max_session_micro_usd: Option<u64>,
    pub model_timeout_secs: Option<u64>,
    pub monitor_id: Option<String>,
    pub verify_roi: Option<Rect>,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
}

/// Versioned configuration consumed by [`RoutePlan::resolve`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    pub routing: RoleRoutes,
    #[serde(default)]
    pub control: ControlSettings,
    /// Force every resolved route, including cloud presets, into loopback-only egress.
    #[serde(default)]
    pub local_only: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Some(1),
            providers: BTreeMap::new(),
            routing: RoleRoutes::default(),
            control: ControlSettings::default(),
            local_only: false,
        }
    }
}

pub fn normalize_reasoning_effort(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed == "off" {
        "none".to_owned()
    } else {
        trimmed
    }
}

fn invalid(message: &str) -> BrainError {
    BrainError::Config(message.to_owned())
}

fn toml_line(source: &str, span: Option<std::ops::Range<usize>>) -> usize {
    span.map_or(1, |span| {
        source
            .get(..span.start)
            .map_or(1, |prefix| prefix.matches('\n').count() + 1)
    })
}

impl ProviderConfig {
    fn validate_references(&self) -> Result<(), BrainError> {
        if let Some(key_ref) = &self.api_key_env {
            key_ref.validate()?;
        }
        if let Some(key_ref) = &self.credential_name {
            key_ref.validate()?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), BrainError> {
        let cache = self.cache.as_ref();
        if [
            Some(self.kind.as_str()),
            self.display_name.as_deref(),
            self.protocol.as_deref(),
            self.workspace_id.as_deref(),
            self.model.as_deref(),
            self.endpoint.as_deref(),
            self.reasoning_effort.as_deref(),
            self.vision_detail.as_deref(),
            cache.and_then(|c| c.prompt_cache_key.as_deref()),
            cache.and_then(|c| c.keep_alive.as_deref()),
        ]
        .into_iter()
        .flatten()
        .any(key_ref::contains_secret_literal)
        {
            return Err(invalid("Remove literal credentials from provider settings"));
        }
        self.validate_references()?;
        if self.kind.trim().is_empty()
            || self.model.as_ref().is_some_and(|s| s.trim().is_empty())
        {
            return Err(invalid("Invalid provider kind or model"));
        }
        if let Some(detail) = self.vision_detail.as_deref()
            && !matches!(detail, "auto" | "high" | "low" | "original")
        {
            return Err(invalid("Invalid vision detail setting"));
        }
        if let Some(protocol) = self.protocol.as_deref()
            && (protocol.trim().is_empty() || WireProtocol::from_name(protocol).is_none())
        {
            return Err(invalid("Unsupported wire protocol"));
        }
        if let Some(endpoint) = &self.endpoint {
            local_guard::parse_endpoint(endpoint)?;
        }
        Ok(())
    }

    /// Convert to the legacy profile shape used by realtime and probe helpers.
    pub fn profile(&self) -> ProfileConfig {
        let adapter = if let Some(protocol) = self.protocol.as_deref() {
            WireProtocol::from_name(protocol)
                .map_or_else(|| self.kind.clone(), |wire| wire.profile_adapter().to_owned())
        } else {
            match self.kind.as_str() {
                "openai" | "openai-compatible" | "llama.cpp" | "llama-cpp" | "llamacpp" | "vllm" | "vllm-omni"
                | "sglang" | "seppia" | "strata" => "openai-compat".into(),
                "sglang-omni" => "sglang-omni".into(),
                "deepseek" => "deepseek-chat".into(),
                "gemini" => {
                    if self
                        .endpoint
                        .as_deref()
                        .and_then(|url| Url::parse(url).ok())
                        .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
                    {
                        "gemini-http".into()
                    } else {
                        "gemini-live".into()
                    }
                }
                "whisper" => "openai-transcribe".into(),
                "dexter" => "vla-msgpack".into(),
                "vlx" | "opencode" | "opencode-systemone" => "systemone".into(),
                other => other.to_owned(),
            }
        };
        let engine = EnginePresetId::from_kind(self.kind.trim());
        let endpoint = if self.endpoint.is_none() && engine.is_known_local_engine() {
            Catalog::builtin()
                .resolve_protocol(self)
                .ok()
                .and_then(|protocol| crate::catalog::resolve_endpoint(self, engine, protocol).ok())
                .map(|endpoint| endpoint.0)
        } else if adapter == "qwen-omni-realtime" {
            crate::realtime::qwen_omni::endpoint_from_provider(self)
        } else {
            self.endpoint.clone()
        };
        ProfileConfig {
            adapter,
            model: self.model.clone(),
            cache: self.cache.clone(),
            endpoint,
            api_key_env: self.api_key_env.clone(),
            thinking: self.thinking,
            reasoning_effort: self.reasoning_effort.clone(),
            timeout_secs: self.timeout_secs,
            vision_max_edge: self.vision_max_edge,
        }
    }
}

impl AppConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, BrainError> {
        let source =
            fs::read_to_string(path).map_err(|e| invalid(&format!("Cannot read configuration ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    pub fn from_toml_str(source: &str) -> Result<Self, BrainError> {
        reject_plaintext_secret_keys(source)?;
        let mut config: Self = toml::from_str(source).map_err(|error: toml::de::Error| {
            let line = toml_line(source, error.span());
            BrainError::Config(format!("Configuration TOML error near line {line}"))
        })?;
        config.version.get_or_insert(1);
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), BrainError> {
        if self.version.is_some_and(|v| v != 1) {
            return Err(invalid("Unsupported configuration version"));
        }
        if self.control.verify_roi.is_some_and(|r| r.width == 0 || r.height == 0) {
            return Err(invalid("Verification dimensions must be positive"));
        }
        if self
            .control
            .monitor_id
            .as_deref()
            .is_some_and(key_ref::contains_secret_literal)
            || self
                .control
                .wake_words
                .iter()
                .any(|word| key_ref::contains_secret_literal(word))
        {
            return Err(invalid("Remove literal credentials from settings"));
        }
        if (self.control.wake_enabled && self.control.wake_words.is_empty())
            || self.control.wake_words.iter().any(|word| word.trim().is_empty())
        {
            return Err(invalid("Invalid wake words"));
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() || key_ref::contains_secret_literal(name) {
                return Err(invalid("Invalid provider name"));
            }
            provider.validate()?;
        }
        RoutePlan::resolve(self, &Catalog::builtin())?;
        Ok(())
    }
}

/// One legacy profile. `api_key_env` is a [`KeyRef`], never a literal secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub cache: Option<ProviderCacheConfig>,
    pub adapter: String,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key_env: Option<KeyRef>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_max_edge: Option<u32>,
}

impl ProfileConfig {
    pub fn new(adapter: &str) -> Self {
        Self {
            adapter: adapter.into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
            timeout_secs: None,
            vision_max_edge: None,
        }
    }

    /// Direct builders do not have a `RoutePlan`. Use the same defaults as an
    /// equivalent named preset.
    pub fn model_id(&self) -> Option<String> {
        self.model.clone().or_else(|| {
            Catalog::builtin()
                .effective_model(&ProviderConfig {
                    kind: self.adapter.clone(),
                    ..Default::default()
                })
                .map(str::to_owned)
        })
    }

    /// The default credential reference for this profile, if any.
    pub fn credential_key_ref(&self) -> Option<KeyRef> {
        if let Some(variable) = &self.api_key_env {
            return Some(variable.clone());
        }
        if self.adapter != "aggregate"
            && self
                .endpoint
                .as_deref()
                .is_some_and(|endpoint| Url::parse(endpoint).is_ok_and(|url| crate::catalog::is_local_host(&url)))
        {
            return None;
        }
        let name = match self.adapter.as_str() {
            "deepseek-chat" => "DEEPSEEK_API_KEY",
            "gemini-live" | "gemini-http" => "GEMINI_API_KEY",
            "qwen-omni-realtime" => "DASHSCOPE_API_KEY",
            "anthropic" => "ANTHROPIC_API_KEY",
            "cerebras" => "CEREBRAS_API_KEY",
            "aggregate" => "DESKDIVE_ROUTER_KEY",
            "skydive-cpr" => crate::catalog::CPR_SKYDIVE_KEY_ENV,
            // Compatible local servers commonly run without authentication.
            // Never send the default OpenAI key to a custom compatible host.
            "openai-compat"
            | "openai-responses"
            | "openai-realtime"
            | "openai-decisions"
            | "openai-transcription"
            | "openai-transcribe"
            | "openai-stt"
                if self
                    .endpoint
                    .as_deref()
                    .is_none_or(|url| Url::parse(url).is_ok_and(|u| u.host_str() == Some("api.openai.com"))) =>
            {
                "OPENAI_API_KEY"
            }
            _ => return None,
        };
        KeyRef::new(name).ok()
    }

    pub fn endpoint_url(&self) -> Result<&str, BrainError> {
        self.endpoint
            .as_deref()
            .or(match self.adapter.as_str() {
                "deepseek-chat" => Some("https://api.deepseek.com"),
                "qwen-omni-realtime" if !self.model.as_deref().is_some_and(|m| m.starts_with("qwen3.8")) => {
                    Some("wss://dashscope.aliyuncs.com")
                }
                "gemini-live" => Some("wss://generativelanguage.googleapis.com"),
                "gemini-http" => Some("https://generativelanguage.googleapis.com"),
                "openai-compat"
                | "openai-responses"
                | "openai-decisions"
                | "openai-transcription"
                | "openai-transcribe"
                | "openai-stt" => Some("https://api.openai.com/v1"),
                "anthropic" => Some("https://api.anthropic.com/v1"),
                "cerebras" => Some("https://api.cerebras.ai/v1"),
                "sglang-omni" => Some("http://127.0.0.1:30000/v1"),
                "ollama" => Some("http://127.0.0.1:11434"),
                "skydive-cpr" => Some(crate::catalog::DEFAULT_CPR_SKYDIVE_ENDPOINT),
                "vla-msgpack" => Some("ws://127.0.0.1:8765/ws"),
                "vlx" | "systemone" | "os_then_vlx" => Some("http://127.0.0.1:8000/v1/systemone"),
                _ => None,
            })
            .ok_or_else(|| invalid("A model endpoint is required"))
    }

    /// URL used by diagnostics and realtime probes.
    pub fn probe_url(&self) -> Result<Url, BrainError> {
        let raw = self.endpoint_url()?;
        if self.adapter == "gemini-live" {
            Ok(crate::realtime::GeminiLiveConfig::from_endpoint(raw, self.model_id().as_deref())?.endpoint)
        } else if self.adapter == "qwen-omni-realtime" {
            Ok(crate::realtime::QwenOmniRealtimeConfig::from_endpoint(raw, self.model.as_deref())?.endpoint)
        } else {
            local_guard::parse_endpoint(raw)
        }
    }

    pub fn validate(&self) -> Result<(), BrainError> {
        if self.api_key_env.as_ref().is_some_and(|r| r.validate().is_err()) {
            return Err(BrainError::InvalidKeyRef {
                reason: "expected a credential reference name, never a literal secret".into(),
            });
        }
        if let Some(model) = self.model.as_deref()
            && model.trim().is_empty()
        {
            return Err(invalid("Model override cannot be empty"));
        }
        if let Some(endpoint) = &self.endpoint {
            local_guard::parse_endpoint(endpoint)?;
        }
        Ok(())
    }

    /// Resolve this legacy profile through the builtin catalog.
    pub fn resolve_route(
        &self,
        name: &str,
        role: CapabilityRole,
        egress_override: Option<LocalModePolicy>,
    ) -> Result<crate::catalog::ResolvedRoute, BrainError> {
        self.validate()?;
        let provider = ProviderConfig {
            kind: self.adapter.clone(),
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            api_key_env: self.api_key_env.clone(),
            thinking: self.thinking,
            reasoning_effort: self.reasoning_effort.clone(),
            cache: self.cache.clone(),
            timeout_secs: self.timeout_secs,
            vision_max_edge: self.vision_max_edge,
            ..Default::default()
        };
        let mut route = Catalog::builtin().resolve_provider(name, &provider, role)?;
        if let Some(policy) = egress_override {
            route.egress = policy;
        }
        Ok(route)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routes {
    pub speech: String,
    pub brain: String,
    pub motor: String,
    pub verify: String,
}

/// Legacy v0.3 profile-based routing configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingConfig {
    pub routing: Routes,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// Optional local pixel-change check in virtual desktop coordinates.
    pub verify_roi: Option<Rect>,
}

/// Local observations, direct coordinates and OS checks work without credentials.
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            routing: Routes {
                speech: "disabled".into(),
                brain: "disabled".into(),
                motor: "direct".into(),
                verify: "os".into(),
            },
            profiles: BTreeMap::new(),
            verify_roi: None,
        }
    }
}

impl RoutingConfig {
    /// Prefer duplex speech for voice sessions and fast chat for typed commands.
    pub fn interactive(text_only: bool) -> Self {
        let mut config = Self::default();
        for (name, adapter) in [("fast", "deepseek-chat"), ("live", "gemini-live")] {
            let profile = ProfileConfig::new(adapter);
            if profile
                .credential_key_ref()
                .as_ref()
                .is_some_and(credential_present_any_store)
            {
                config.profiles.insert(name.into(), profile);
            }
        }
        if config.profiles.contains_key("live") && !text_only {
            config.routing.brain = "live".into();
            config.routing.speech = "passthrough".into();
        } else if config.profiles.contains_key("fast") {
            config.routing.brain = "fast".into();
        } else if config.profiles.contains_key("live") {
            config.routing.brain = "live".into();
        }
        config
    }

    pub fn from_toml_str(source: &str) -> Result<Self, BrainError> {
        reject_plaintext_secret_keys(source)?;
        // toml::de::Error includes the offending line, which may contain a literal key.
        let config: Self = toml::from_str(source).map_err(|error: toml::de::Error| {
            let line = toml_line(source, error.span());
            BrainError::Config(format!("Routing TOML error near line {line}"))
        })?;
        for profile in config.profiles.values() {
            profile.validate()?;
        }
        if config.verify_roi.is_some_and(|r| r.width == 0 || r.height == 0) {
            return Err(invalid("Verification region must have positive dimensions"));
        }
        Ok(config)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, BrainError> {
        let source =
            fs::read_to_string(path).map_err(|e| invalid(&format!("Cannot read routing file ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    /// Resolve one built-in or named profile.
    pub fn profile(&self, name: &str) -> Result<ProfileConfig, BrainError> {
        match name {
            "disabled" | "passthrough" | "direct" | "os" => Ok(ProfileConfig::new(name)),
            _ => self
                .profiles
                .get(name)
                .cloned()
                .ok_or_else(|| invalid(&format!("Unknown model profile '{name}'"))),
        }
    }
}

fn reject_plaintext_secret_keys(source: &str) -> Result<(), BrainError> {
    let Ok(root) = toml::from_str::<toml::Value>(source) else {
        return Ok(());
    };
    let Some(table) = root.as_table() else {
        return Ok(());
    };
    for section in ["providers", "profiles"] {
        let Some(entries) = table.get(section).and_then(toml::Value::as_table) else {
            continue;
        };
        for entry in entries.values().filter_map(toml::Value::as_table) {
            if ["api_key", "secret", "token", "access_token"]
                .iter()
                .any(|key| entry.contains_key(*key))
            {
                return Err(BrainError::InvalidKeyRef {
                    reason: "plaintext credentials are forbidden in config; use api_key_env or credential_name".into(),
                });
            }
        }
    }
    Ok(())
}

fn credential_present_any_store(key_ref: &KeyRef) -> bool {
    if std::env::var(key_ref.as_str()).is_ok_and(|value| !value.trim().is_empty()) {
        return true;
    }
    key_ref_store_path()
        .map(|path| {
            key_ref::EnvAndFileKeyStore::new(path)
                .lookup(key_ref)
                .ok()
                .flatten()
                .is_some()
        })
        .unwrap_or(false)
}

/// Default private credential file location (`~/.config/rust-cua/keys.env`).
pub fn key_ref_store_path() -> Option<std::path::PathBuf> {
    std::env::home_dir().map(|home| home.join(".config").join("rust-cua").join("keys.env"))
}

/// Resolve a credential reference against the default environment and file store.
pub fn resolve_default_store(key_ref: &KeyRef) -> Result<(Option<SecretValue>, SecretSource), BrainError> {
    if let Ok(value) = std::env::var(key_ref.as_str())
        && !value.trim().is_empty()
    {
        return Ok((Some(SecretValue::new(value)), SecretSource::EnvVar));
    }
    let Some(path) = key_ref_store_path() else {
        return Err(BrainError::MissingCredential {
            key_ref: key_ref.as_str().to_owned(),
        });
    };
    key_ref::EnvAndFileKeyStore::new(path).resolve(key_ref)
}

/// Diagnostics helper matching the original transport timeout default.
pub const DEFAULT_MODEL_TIMEOUT_SECS: u64 = 60;

pub fn model_timeout(route: &crate::catalog::ResolvedRoute) -> Duration {
    Duration::from_secs(route.timeout_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_secret_error_display_is_redacted() {
        let secret = SecretValue::new("hidden-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
    }

    #[test]
    fn profile_rejects_literal_key_in_toml() {
        for profile in [
            "adapter = 'openai-compat'\napi_key = 'sk-literal-secret'",
            "adapter = 'openai-compat'\napi_key_env = 'sk-literal-secret'",
            "adapter = 'openai-compat'\napi_key_env = 'Bearer abcdef'",
        ] {
            let source = format!(
                "[routing]\nspeech = 'disabled'\nbrain = 'fast'\nmotor = 'direct'\nverify = 'os'\n[profiles.fast]\n{profile}\n"
            );
            let error = RoutingConfig::from_toml_str(&source)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default();
            assert!(!error.is_empty(), "literal credential must be rejected: {profile}");
            assert!(!error.contains("sk-literal-secret"), "{error}");
            assert!(!error.contains("Bearer abcdef"), "{error}");
        }
    }

    #[test]
    fn zero_timeout_and_vision_max_edge_are_accepted_as_unlimited() {
        let source = r#"
version = 1
[control]
model_timeout_secs = 0
[routing]
brain = "ds"
[providers.ds]
kind = "deepseek"
model = "deepseek-flash"
timeout_secs = 0
vision_max_edge = 0
"#;
        let app = AppConfig::from_toml_str(source).expect("0 timeout and vision_max_edge must be valid");
        assert_eq!(app.control.model_timeout_secs, Some(0));
        assert_eq!(app.providers["ds"].timeout_secs, Some(0));
        assert_eq!(app.providers["ds"].vision_max_edge, Some(0));
        let plan = RoutePlan::resolve(&app, &Catalog::builtin()).expect("route plan");
        let route = plan.brain_route().expect("brain route");
        assert_eq!(route.timeout_secs, 0);
        assert_eq!(model_timeout(route), Duration::ZERO);
    }
}
