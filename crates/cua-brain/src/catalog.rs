//! Model catalog, capability tiers, tariffs, and session spend meter.
//!
//! Ported from `donors/DeskDive/src/models/catalog.rs:1-1362` and
//! `donors/DeskDive/src/models/brain/mod.rs:115-141`, adapted for `cua-brain`.

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

pub use crate::tool_catalog::{
    AcceptedDelivery, DeliveryPort, DiveTool, DiveToolCatalog, FrozenToolView, InvocationScope,
    MAX_TOOL_CALL_ID_BYTES, MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_NAME_BYTES, MAX_TOOL_SCHEMA_BYTES,
    SendArtifactArgs, SendArtifactTool, SendUserMessageArgs, SendUserMessageTool,
    SkydiveToolProfile, SkydiveToolProjection, TOOL_SEND_ARTIFACT, TOOL_SEND_USER_MESSAGE,
    TOOL_SURFACE_INPUT, TOOL_SURFACE_MANAGE, ToolCapability, ToolChannel, ToolConcurrency,
    ToolEntry, ToolError, ViewFilter, builtin_send_artifact_entry,
    builtin_send_user_message_entry,
};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    key_ref::{KeyRef, KeyRefStore, SecretSource, SecretValue},
    local_guard::LocalModePolicy,
    routing::{
        AppConfig, BrainError, CuaDialect, ProviderCacheConfig, ProviderConfig, QwenRegion, RoleRoute, RoleRoutes,
    },
};

/// Default CPR Skydive gateway endpoint from `SKYDIVE_ALIGNMENT_SPEC.md`.
pub const DEFAULT_CPR_SKYDIVE_ENDPOINT: &str = "https://relay.example.invalid";
/// Credential reference name for the CPR Skydive client key.
pub const CPR_SKYDIVE_KEY_ENV: &str = "CPR_SKYDIVE_CLIENT_KEY";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnginePresetId {
    OpenAi,
    OpenAiCompat,
    Anthropic,
    DeepSeek,
    Cerebras,
    Gemini,
    Qwen,
    Ollama,
    Vllm,
    VllmOmni,
    Sglang,
    SglangOmni,
    Seppia,
    Strata,
    LlamaCpp,
    OpenCodeSystemOne,
    LegacyVlx,
    Dexter,
    Aggregate,
    SkydiveCpr,
    Custom,
}

impl EnginePresetId {
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            "openai"
            | "openai-responses"
            | "openai-decisions"
            | "openai-transcribe"
            | "openai-transcription"
            | "openai-stt"
            | "openai-grounding" => Self::OpenAi,
            "openai-compat" | "openai-compatible" => Self::OpenAiCompat,
            "anthropic" => Self::Anthropic,
            "deepseek" | "deepseek-chat" => Self::DeepSeek,
            "cerebras" => Self::Cerebras,
            "gemini" | "gemini-live" | "gemini-http" => Self::Gemini,
            "qwen" | "qwen-omni-realtime" => Self::Qwen,
            "ollama" => Self::Ollama,
            "vllm" => Self::Vllm,
            "vllm-omni" => Self::VllmOmni,
            "sglang" => Self::Sglang,
            "sglang-omni" => Self::SglangOmni,
            "seppia" => Self::Seppia,
            "strata" => Self::Strata,
            "llama.cpp" | "llama-cpp" | "llamacpp" => Self::LlamaCpp,
            "opencode" | "opencode-systemone" => Self::OpenCodeSystemOne,
            "vlx" | "os_then_vlx" | "systemone" => Self::LegacyVlx,
            "dexter" | "vla-msgpack" => Self::Dexter,
            "aggregate" => Self::Aggregate,
            "skydive-cpr" | "skydive" | "cpr-skydive" => Self::SkydiveCpr,
            _ => Self::Custom,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCompat => "openai-compat",
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek",
            Self::Cerebras => "cerebras",
            Self::Gemini => "gemini",
            Self::Qwen => "qwen",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::VllmOmni => "vllm-omni",
            Self::Sglang => "sglang",
            Self::SglangOmni => "sglang-omni",
            Self::Seppia => "seppia",
            Self::Strata => "strata",
            Self::LlamaCpp => "llama.cpp",
            Self::OpenCodeSystemOne => "opencode-systemone",
            Self::LegacyVlx => "vlx",
            Self::Dexter => "dexter",
            Self::Aggregate => "aggregate",
            Self::SkydiveCpr => "skydive-cpr",
            Self::Custom => "custom",
        }
    }

    pub fn is_known_local_engine(self) -> bool {
        matches!(
            self,
            Self::Ollama
                | Self::Vllm
                | Self::VllmOmni
                | Self::Sglang
                | Self::SglangOmni
                | Self::Seppia
                | Self::Strata
                | Self::LlamaCpp
                | Self::LegacyVlx
                | Self::Dexter
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireProtocol {
    OpenAiChat,
    OpenAiResponses,
    OpenAiRealtime,
    OpenAiDecisions,
    OpenAiTranscribe,
    AnthropicMessages,
    GeminiHttp,
    GeminiLive,
    DashScopeRealtime,
    OllamaChat,
    SystemOne,
    LegacyVlx,
    VlaMsgpack,
    Aggregate,
    SkydiveCpr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExchangeKind {
    Bounded,
    Interactive,
}

impl WireProtocol {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "openai-chat" | "openai-compat" | "openai-compatible" | "openai-grounding" | "cloud-verify" => {
                Some(Self::OpenAiChat)
            }
            "openai-responses" | "responses" => Some(Self::OpenAiResponses),
            "openai-realtime" | "realtime" => Some(Self::OpenAiRealtime),
            "openai-decisions" | "decisions" => Some(Self::OpenAiDecisions),
            "openai-transcribe" | "openai-transcription" | "openai-stt" | "whisper" => Some(Self::OpenAiTranscribe),
            "anthropic" | "anthropic-messages" => Some(Self::AnthropicMessages),
            "gemini-http" => Some(Self::GeminiHttp),
            "gemini-live" => Some(Self::GeminiLive),
            "dashscope-realtime" | "qwen-omni-realtime" => Some(Self::DashScopeRealtime),
            "ollama" | "ollama-chat" => Some(Self::OllamaChat),
            "systemone" => Some(Self::SystemOne),
            "legacy-vlx" | "vlx" | "os_then_vlx" => Some(Self::LegacyVlx),
            "vla-msgpack" | "dexter" => Some(Self::VlaMsgpack),
            "aggregate" => Some(Self::Aggregate),
            "skydive-cpr" | "skydive" | "cpr-skydive" | "cpr" => Some(Self::SkydiveCpr),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiRealtime => "openai-realtime",
            Self::OpenAiDecisions => "openai-decisions",
            Self::OpenAiTranscribe => "openai-transcribe",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GeminiHttp => "gemini-http",
            Self::GeminiLive => "gemini-live",
            Self::DashScopeRealtime => "dashscope-realtime",
            Self::OllamaChat => "ollama-chat",
            Self::SystemOne => "systemone",
            Self::LegacyVlx => "legacy-vlx",
            Self::VlaMsgpack => "vla-msgpack",
            Self::Aggregate => "aggregate",
            Self::SkydiveCpr => "skydive-cpr",
        }
    }

    pub fn profile_adapter(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-compat",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiRealtime => "openai-realtime",
            Self::OpenAiDecisions => "openai-decisions",
            Self::OpenAiTranscribe => "openai-transcribe",
            Self::AnthropicMessages => "anthropic",
            Self::GeminiHttp => "gemini-http",
            Self::GeminiLive => "gemini-live",
            Self::DashScopeRealtime => "qwen-omni-realtime",
            Self::OllamaChat => "ollama",
            Self::SystemOne => "systemone",
            Self::LegacyVlx => "vlx",
            Self::VlaMsgpack => "vla-msgpack",
            Self::Aggregate => "aggregate",
            Self::SkydiveCpr => "skydive-cpr",
        }
    }

    pub fn exchange_kind(self) -> ExchangeKind {
        match self {
            Self::OpenAiRealtime | Self::GeminiLive | Self::DashScopeRealtime | Self::VlaMsgpack | Self::SkydiveCpr => {
                ExchangeKind::Interactive
            }
            _ => ExchangeKind::Bounded,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisclosureTier {
    Local,
    Cloud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityRole {
    Speech,
    Brain,
    Decide,
    Motor,
    Verify,
}

impl CapabilityRole {
    pub fn from_name(role: &str) -> Option<Self> {
        match role {
            "speech" => Some(Self::Speech),
            "brain" => Some(Self::Brain),
            "decide" => Some(Self::Decide),
            "motor" => Some(Self::Motor),
            "verify" => Some(Self::Verify),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Speech => "speech",
            Self::Brain => "brain",
            Self::Decide => "decide",
            Self::Motor => "motor",
            Self::Verify => "verify",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint(pub String);

impl Endpoint {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse_url(&self) -> Result<Url, BrainError> {
        Url::parse(&self.0).map_err(|_| BrainError::Config("Invalid model endpoint".into()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub speech_input: bool,
    pub duplex_audio: bool,
    pub vision_input: bool,
    pub structured_tools: bool,
    pub grounding: bool,
    pub continuous_motor: bool,
    pub decision_text: bool,
    pub decision_vision: bool,
    pub prompt_caching: bool,
    pub thinking_toggle: bool,
}

impl Capabilities {
    pub const fn text_only() -> Self {
        Self {
            speech_input: false,
            duplex_audio: false,
            vision_input: false,
            structured_tools: true,
            grounding: false,
            continuous_motor: false,
            decision_text: true,
            decision_vision: false,
            prompt_caching: false,
            thinking_toggle: false,
        }
    }
}

/// How a route names its credential. Values are resolved only through a
/// [`crate::key_ref::KeyRefStore`] at adapter construction time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialRef {
    Keyless,
    EnvVar(KeyRef),
    Stored {
        credential_name: KeyRef,
        env_override: Option<KeyRef>,
    },
}

impl CredentialRef {
    /// The key a request is made with and where it comes from; `None` when it is
    /// made without one.
    ///
    /// # Errors
    /// The key it names is not there, or cannot be read.
    pub fn resolve(&self, store: &dyn KeyRefStore) -> Result<Option<(SecretValue, SecretSource)>, BrainError> {
        let name = match self {
            Self::Keyless => return Ok(None),
            Self::EnvVar(name) => name,
            Self::Stored {
                credential_name,
                env_override,
            } => {
                if let Some(env) = env_override
                    && let Ok((Some(key), source)) = store.resolve(env)
                {
                    return Ok(Some((key, source)));
                }
                credential_name
            }
        };
        let (key, source) = store.resolve(name)?;
        Ok(key.map(|key| (key, source)))
    }

    /// The names it may take the key from.
    pub fn names(&self) -> impl Iterator<Item = &KeyRef> {
        let (first, second) = match self {
            Self::Keyless => (None, None),
            Self::EnvVar(name) => (Some(name), None),
            Self::Stored {
                credential_name,
                env_override,
            } => (env_override.as_ref(), Some(credential_name)),
        };
        first.into_iter().chain(second)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tariff {
    FreeLocal,
    Flat {
        fresh_in_nano: u64,
        cached_in_nano: u64,
        out_nano: u64,
    },
    Modality {
        text_in_nano: u64,
        image_in_nano: u64,
        audio_in_nano: u64,
        text_out_nano: u64,
        audio_out_nano: u64,
    },
}

impl Tariff {
    pub fn quote_micro_usd(self, usage: &Usage) -> u64 {
        let audio_in = u128::from(usage.audio_input_tokens);
        let image = u128::from(usage.image_input_tokens);
        let audio_out = u128::from(usage.audio_output_tokens);
        let input = u128::from(usage.input_tokens).max(u128::from(usage.text_input_tokens) + image + audio_in);
        let output = u128::from(usage.output_tokens).max(u128::from(usage.text_output_tokens) + audio_out);
        let cached = u128::from(usage.cached_input_tokens)
            .max(
                u128::from(usage.cached_text_input_tokens)
                    + u128::from(usage.cached_image_input_tokens)
                    + u128::from(usage.cached_audio_input_tokens),
            )
            .min(input);
        let nanos = match self {
            Self::FreeLocal => return 0,
            Self::Flat {
                fresh_in_nano,
                cached_in_nano,
                out_nano,
            } => {
                (input - cached) * u128::from(fresh_in_nano)
                    + cached * u128::from(cached_in_nano)
                    + output * u128::from(out_nano)
            }
            Self::Modality {
                text_in_nano,
                image_in_nano,
                audio_in_nano,
                text_out_nano,
                audio_out_nano,
            } => {
                let text_in = input.saturating_sub(image + audio_in);
                let text_out = output.saturating_sub(audio_out);
                text_in * u128::from(text_in_nano)
                    + image * u128::from(image_in_nano)
                    + audio_in * u128::from(audio_in_nano)
                    + text_out * u128::from(text_out_nano)
                    + audio_out * u128::from(audio_out_nano)
            }
        };
        nanos.div_ceil(1000).min(u128::from(u64::MAX)) as u64
    }
}

/// Totals include unclassified tokens when a provider omits modality details.
/// Cached counts are subsets of input, never additional billable tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    pub input_tokens: u64,
    pub text_input_tokens: u64,
    pub image_input_tokens: u64,
    pub audio_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cached_text_input_tokens: u64,
    pub cached_image_input_tokens: u64,
    pub cached_audio_input_tokens: u64,
    pub output_tokens: u64,
    pub text_output_tokens: u64,
    pub audio_output_tokens: u64,
    pub retries: u64,
    pub images_sent: u64,
    pub frames_skipped: u64,
    pub rotations: u64,
}

impl Usage {
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }

    /// Saturating accumulation of another [`Usage`] record into `self`.
    pub fn add_assign_saturating(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.text_input_tokens = self.text_input_tokens.saturating_add(other.text_input_tokens);
        self.image_input_tokens = self.image_input_tokens.saturating_add(other.image_input_tokens);
        self.audio_input_tokens = self.audio_input_tokens.saturating_add(other.audio_input_tokens);
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(other.cached_input_tokens);
        self.cached_text_input_tokens = self
            .cached_text_input_tokens
            .saturating_add(other.cached_text_input_tokens);
        self.cached_image_input_tokens = self
            .cached_image_input_tokens
            .saturating_add(other.cached_image_input_tokens);
        self.cached_audio_input_tokens = self
            .cached_audio_input_tokens
            .saturating_add(other.cached_audio_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.text_output_tokens = self.text_output_tokens.saturating_add(other.text_output_tokens);
        self.audio_output_tokens = self.audio_output_tokens.saturating_add(other.audio_output_tokens);
        self.retries = self.retries.saturating_add(other.retries);
        self.images_sent = self.images_sent.saturating_add(other.images_sent);
        self.frames_skipped = self.frames_skipped.saturating_add(other.frames_skipped);
        self.rotations = self.rotations.saturating_add(other.rotations);
    }

    /// Accumulate provider usage JSON. Ported from `UsageMeter::record`.
    pub fn record(&mut self, usage: &serde_json::Value) {
        let count = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|path| usage.pointer(path)?.as_u64())
                .unwrap_or_default()
        };
        self.input_tokens = self
            .input_tokens
            .saturating_add(count(&["/input_tokens", "/prompt_tokens"]));
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(count(&[
            "/input_tokens_details/cached_tokens",
            "/prompt_tokens_details/cached_tokens",
            "/cached_input_tokens",
            "/prompt_cache_hit_tokens",
        ]));
        self.output_tokens = self
            .output_tokens
            .saturating_add(count(&["/output_tokens", "/completion_tokens"]));
        let input = usage
            .get("input_tokens_details")
            .or_else(|| usage.get("prompt_tokens_details"));
        let output = usage
            .get("output_tokens_details")
            .or_else(|| usage.get("completion_tokens_details"));
        let cached = input.and_then(|details| details.get("cached_tokens_details"));
        let add = |counter: &mut u64, details: Option<&serde_json::Value>, key: &str| {
            if let Some(n) = details.and_then(|d| d.get(key)?.as_u64()) {
                *counter = counter.saturating_add(n);
            }
        };
        add(&mut self.text_input_tokens, input, "text_tokens");
        add(&mut self.image_input_tokens, input, "image_tokens");
        add(&mut self.audio_input_tokens, input, "audio_tokens");
        add(&mut self.cached_text_input_tokens, cached, "text_tokens");
        add(&mut self.cached_image_input_tokens, cached, "image_tokens");
        add(&mut self.cached_audio_input_tokens, cached, "audio_tokens");
        add(&mut self.text_output_tokens, output, "text_tokens");
        add(&mut self.audio_output_tokens, output, "audio_tokens");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRoute {
    pub provider_name: String,
    pub engine: EnginePresetId,
    pub protocol: WireProtocol,
    pub dialect: CuaDialect,
    pub model: Option<String>,
    pub endpoint: Endpoint,
    pub disclosure: DisclosureTier,
    pub capabilities: Capabilities,
    pub credential: CredentialRef,
    pub tariff: Option<Tariff>,
    pub role: CapabilityRole,
    pub timeout_secs: u64,
    pub vision_max_edge: Option<u32>,
    pub vision_detail: Option<String>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub cache: ProviderCacheConfig,
    pub egress: LocalModePolicy,
}

/// What the current observation actually contains.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObservationCapability {
    pub has_frame: bool,
    pub has_accessibility_tree: bool,
}

impl ResolvedRoute {
    pub const fn supports_vision(&self) -> bool {
        self.capabilities.vision_input
    }

    /// Capability honesty: a text-only route cannot act on an observation that
    /// has no accessibility tree. Return an explicit [`BrainError::VisionRequired`]
    /// instead of guessing or silently routing to a cloud vision model.
    pub fn ensure_observation_supported(&self, observation: &ObservationCapability) -> Result<(), BrainError> {
        if observation.has_accessibility_tree || self.capabilities.vision_input {
            return Ok(());
        }
        Err(BrainError::VisionRequired {
            provider: self.provider_name.clone(),
            model: self.model.clone(),
            reason: if observation.has_frame {
                "observation has only a frame and no accessibility tree, and the route has no vision adapter".into()
            } else {
                "observation has no accessibility tree, and the route has no vision adapter".into()
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum SpeechPlan {
    Disabled,
    Passthrough,
    VoiceHub,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum BrainPlan {
    Disabled,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum DecisionPlan {
    Disabled,
    Local,
    Composite { local_first: bool, remote: ResolvedRoute },
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum MotorPlan {
    Direct,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationPlan {
    Disabled,
    OsOnly,
    OsThenRemote(ResolvedRoute),
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutePlan {
    pub speech: SpeechPlan,
    pub brain: BrainPlan,
    pub decide: DecisionPlan,
    pub motor: MotorPlan,
    pub verify: VerificationPlan,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Catalog;

impl Catalog {
    pub fn builtin() -> Self {
        Self
    }

    pub fn resolve_protocol(&self, provider: &ProviderConfig) -> Result<WireProtocol, BrainError> {
        if let Some(explicit) = provider.protocol.as_deref() {
            return WireProtocol::from_name(explicit)
                .ok_or_else(|| BrainError::Config(format!("Unsupported wire protocol '{explicit}'")));
        }
        let kind = provider.kind.trim();
        let protocol = match kind {
            "openai" | "openai-compat" | "openai-compatible" | "llama.cpp" | "llama-cpp" | "llamacpp" | "vllm"
            | "sglang" | "seppia" | "strata" | "sglang-omni" | "vllm-omni" | "cerebras" | "openai-grounding"
            | "cloud-verify" | "custom" => WireProtocol::OpenAiChat,
            "openai-responses" => WireProtocol::OpenAiResponses,
            "openai-realtime" => WireProtocol::OpenAiRealtime,
            "openai-decisions" => WireProtocol::OpenAiDecisions,
            "openai-transcribe" | "openai-transcription" | "openai-stt" | "whisper" => WireProtocol::OpenAiTranscribe,
            "anthropic" => WireProtocol::AnthropicMessages,
            "deepseek" | "deepseek-chat" => WireProtocol::OpenAiChat,
            "gemini" => {
                if provider
                    .endpoint
                    .as_deref()
                    .and_then(|url| Url::parse(url).ok())
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
                {
                    WireProtocol::GeminiHttp
                } else {
                    WireProtocol::GeminiLive
                }
            }
            "gemini-http" => WireProtocol::GeminiHttp,
            "gemini-live" => WireProtocol::GeminiLive,
            "qwen" | "qwen-omni-realtime" => WireProtocol::DashScopeRealtime,
            "ollama" => WireProtocol::OllamaChat,
            "opencode" | "opencode-systemone" => WireProtocol::SystemOne,
            // Legacy compatibility lock: kind="vlx"|"os_then_vlx"|"systemone" without
            // an explicit protocol resolves to LegacyVlx.
            "vlx" | "os_then_vlx" | "systemone" => WireProtocol::LegacyVlx,
            "dexter" | "vla-msgpack" => WireProtocol::VlaMsgpack,
            "aggregate" => WireProtocol::Aggregate,
            "skydive-cpr" | "skydive" | "cpr-skydive" | "cpr" => WireProtocol::SkydiveCpr,
            _ => {
                return Err(BrainError::Config(format!("Unsupported provider kind '{kind}'")));
            }
        };
        Ok(protocol)
    }

    pub fn effective_model<'a>(&self, provider: &'a ProviderConfig) -> Option<&'a str> {
        if let Some(model) = provider
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            return Some(model);
        }
        let Ok(protocol) = self.resolve_protocol(provider) else {
            return None;
        };
        let kind = provider.kind.trim();
        match (kind, protocol) {
            ("deepseek" | "deepseek-chat", _) => Some("deepseek-chat"),
            (_, WireProtocol::GeminiLive) => Some("gemini-4-live"),
            (_, WireProtocol::DashScopeRealtime) => Some("qwen3.8-omni-flash-realtime"),
            _ => None,
        }
    }

    pub fn supports_role(&self, provider: &ProviderConfig, role: CapabilityRole) -> bool {
        let kind = provider.kind.trim();
        if matches!(
            (role, kind),
            (_, "disabled")
                | (CapabilityRole::Speech, "passthrough")
                | (CapabilityRole::Decide, "local")
                | (CapabilityRole::Motor, "direct")
                | (CapabilityRole::Verify, "os")
        ) {
            return provider.protocol.is_none();
        }
        let Ok(protocol) = self.resolve_protocol(provider) else {
            return false;
        };
        if provider.protocol.is_some() {
            return match protocol {
                WireProtocol::OpenAiChat => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    ) || (matches!(
                        kind,
                        "openai-compat" | "openai-compatible" | "sglang-omni" | "vllm-omni" | "strata" | "seppia"
                    ) && matches!(role, CapabilityRole::Speech | CapabilityRole::Motor))
                }
                WireProtocol::OpenAiResponses => {
                    matches!(
                        role,
                        CapabilityRole::Speech
                            | CapabilityRole::Brain
                            | CapabilityRole::Decide
                            | CapabilityRole::Verify
                    )
                }
                WireProtocol::AnthropicMessages | WireProtocol::GeminiHttp => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    )
                }
                WireProtocol::OpenAiRealtime => {
                    matches!(role, CapabilityRole::Speech | CapabilityRole::Brain)
                }
                WireProtocol::OpenAiDecisions | WireProtocol::SystemOne | WireProtocol::LegacyVlx => {
                    matches!(role, CapabilityRole::Decide | CapabilityRole::Verify)
                }
                WireProtocol::OpenAiTranscribe => role == CapabilityRole::Speech,
                WireProtocol::GeminiLive => {
                    matches!(role, CapabilityRole::Speech | CapabilityRole::Brain)
                }
                WireProtocol::DashScopeRealtime => role == CapabilityRole::Brain,
                WireProtocol::OllamaChat => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    )
                }
                WireProtocol::VlaMsgpack => role == CapabilityRole::Motor,
                WireProtocol::Aggregate => matches!(
                    role,
                    CapabilityRole::Speech | CapabilityRole::Brain | CapabilityRole::Motor | CapabilityRole::Verify
                ),
                WireProtocol::SkydiveCpr => {
                    matches!(role, CapabilityRole::Speech | CapabilityRole::Brain)
                }
            };
        }
        match role {
            CapabilityRole::Speech => {
                matches!(
                    kind,
                    "gemini"
                        | "gemini-live"
                        | "openai-realtime"
                        | "openai-transcription"
                        | "openai-transcribe"
                        | "openai-stt"
                        | "whisper"
                        | "openai-compat"
                        | "openai-compatible"
                        | "openai-responses"
                        | "sglang-omni"
                        | "vllm-omni"
                        | "strata"
                        | "seppia"
                        | "aggregate"
                        | "skydive-cpr"
                        | "skydive"
                ) && protocol != WireProtocol::GeminiHttp
            }
            CapabilityRole::Brain => matches!(
                kind,
                "openai"
                    | "openai-compat"
                    | "openai-compatible"
                    | "openai-responses"
                    | "openai-realtime"
                    | "anthropic"
                    | "deepseek"
                    | "deepseek-chat"
                    | "cerebras"
                    | "gemini"
                    | "gemini-live"
                    | "gemini-http"
                    | "qwen"
                    | "qwen-omni-realtime"
                    | "ollama"
                    | "vllm"
                    | "vllm-omni"
                    | "sglang"
                    | "sglang-omni"
                    | "seppia"
                    | "strata"
                    | "llama.cpp"
                    | "llama-cpp"
                    | "llamacpp"
                    | "aggregate"
                    | "skydive-cpr"
                    | "skydive"
            ),
            CapabilityRole::Decide => {
                matches!(
                    kind,
                    "systemone"
                        | "vlx"
                        | "os_then_vlx"
                        | "opencode"
                        | "opencode-systemone"
                        | "openai-decisions"
                        | "ollama"
                        | "openai"
                        | "openai-compat"
                        | "openai-compatible"
                        | "openai-responses"
                        | "anthropic"
                        | "deepseek"
                        | "deepseek-chat"
                        | "gemini"
                        | "gemini-http"
                        | "vllm"
                        | "vllm-omni"
                        | "sglang"
                        | "sglang-omni"
                        | "seppia"
                        | "strata"
                        | "llama.cpp"
                        | "llama-cpp"
                        | "llamacpp"
                        | "cloud-verify"
                ) && protocol != WireProtocol::GeminiLive
            }
            CapabilityRole::Motor => matches!(
                kind,
                "openai-grounding"
                    | "vla-msgpack"
                    | "dexter"
                    | "openai-compat"
                    | "openai-compatible"
                    | "sglang-omni"
                    | "vllm-omni"
                    | "strata"
                    | "seppia"
                    | "aggregate"
            ),
            CapabilityRole::Verify => {
                matches!(
                    kind,
                    "systemone"
                        | "vlx"
                        | "os_then_vlx"
                        | "opencode"
                        | "opencode-systemone"
                        | "openai-decisions"
                        | "cloud-verify"
                        | "openai"
                        | "openai-compat"
                        | "openai-compatible"
                        | "openai-responses"
                        | "ollama"
                        | "anthropic"
                        | "deepseek"
                        | "deepseek-chat"
                        | "gemini"
                        | "gemini-http"
                        | "vllm"
                        | "vllm-omni"
                        | "sglang"
                        | "sglang-omni"
                        | "seppia"
                        | "strata"
                        | "llama.cpp"
                        | "llama-cpp"
                        | "llamacpp"
                        | "aggregate"
                ) && protocol != WireProtocol::GeminiLive
            }
        }
    }

    pub fn resolve_provider(
        &self,
        name: &str,
        provider: &ProviderConfig,
        role: CapabilityRole,
    ) -> Result<ResolvedRoute, BrainError> {
        if !self.supports_role(provider, role) {
            return Err(BrainError::Config("Provider does not support this role".into()));
        }
        let protocol = self.resolve_protocol(provider)?;
        let engine = EnginePresetId::from_kind(provider.kind.trim());
        let model = self.effective_model(provider).map(ToOwned::to_owned);
        let kind = provider.kind.trim();
        let requires_model = (!engine.is_known_local_engine() || engine == EnginePresetId::Ollama)
            && (matches!(
                protocol,
                WireProtocol::OpenAiResponses
                    | WireProtocol::AnthropicMessages
                    | WireProtocol::GeminiHttp
                    | WireProtocol::OllamaChat
                    | WireProtocol::OpenAiTranscribe
                    | WireProtocol::OpenAiRealtime
                    | WireProtocol::OpenAiDecisions
            ) || (protocol == WireProtocol::OpenAiChat
                && matches!(kind, "openai" | "openai-compat" | "openai-compatible" | "cerebras")));
        if requires_model && model.is_none() {
            return Err(BrainError::Config(format!(
                "Provider '{name}' ({kind}) is missing a required 'model' field"
            )));
        }
        let endpoint = resolve_endpoint(provider, engine, protocol)?;
        let disclosure = classify_disclosure(engine, &endpoint)?;
        let credential = resolve_credential(provider, engine, protocol, &endpoint)?;
        let capabilities = apply_vision_honesty(
            capabilities_for(engine, protocol),
            engine,
            protocol,
            endpoint.as_str(),
            model.as_deref(),
            provider.vision,
        );
        let reasoning_effort = provider
            .reasoning_effort
            .as_deref()
            .map(crate::routing::normalize_reasoning_effort)
            .filter(|value| !value.is_empty());
        let tariff = resolve_tariff(engine, model.as_deref(), disclosure);
        let timeout_secs = provider.timeout_secs.unwrap_or(60);
        let egress = if engine.is_known_local_engine() {
            LocalModePolicy::LocalOnly
        } else {
            LocalModePolicy::AllowCloud
        };
        Ok(ResolvedRoute {
            provider_name: name.to_owned(),
            engine,
            protocol,
            dialect: provider.dialect.unwrap_or_default(),
            model,
            endpoint,
            disclosure,
            capabilities,
            credential,
            tariff,
            role,
            timeout_secs,
            vision_max_edge: provider.vision_max_edge,
            vision_detail: provider.vision_detail.clone(),
            thinking: provider.thinking,
            reasoning_effort,
            cache: provider.cache.clone().unwrap_or_default(),
            egress,
        })
    }
}

/// Returns true when the route uses the DeepSeek preset or targets the official
/// `api.deepseek.com` host (parsed via `url::Url`, never matching arbitrary
/// third-party gateway path substrings such as `https://gw.example/deepseek/v1`).
#[must_use]
pub fn is_official_deepseek_endpoint(engine: EnginePresetId, endpoint: &str) -> bool {
    if matches!(engine, EnginePresetId::DeepSeek) {
        return true;
    }
    url::Url::parse(endpoint)
        .ok()
        .and_then(|parsed| {
            parsed
                .host_str()
                .map(|host| host.eq_ignore_ascii_case("api.deepseek.com"))
        })
        .unwrap_or(false)
}

/// Single source of truth for official DeepSeek Chat Completions routing
/// across capability honesty, zenpi backend dialect/registry binding, and
/// runtime telemetry.
#[must_use]
pub fn is_official_deepseek_chat_route(route: &ResolvedRoute) -> bool {
    route.protocol == WireProtocol::OpenAiChat
        && is_official_deepseek_endpoint(route.engine, route.endpoint.as_str())
}

fn is_deepseek_vision_model(model: &str) -> bool {
    let normalized = model.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp"
    )
}

fn is_deepseek_pro_text_only(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("deepseek-v4-pro")
}

fn apply_vision_honesty(
    mut capabilities: Capabilities,
    engine: EnginePresetId,
    protocol: WireProtocol,
    endpoint: &str,
    model: Option<&str>,
    vision_override: Option<bool>,
) -> Capabilities {
    if protocol == WireProtocol::OpenAiChat && is_official_deepseek_endpoint(engine, endpoint) {
        if model.is_some_and(is_deepseek_pro_text_only) {
            // Official DeepSeek contract: `deepseek-v4-pro` never accepts image inputs,
            // whether configured via `kind = "deepseek"` or `openai-compatible` against
            // `https://api.deepseek.com`.
            capabilities.vision_input = false;
            return capabilities;
        }
        if matches!(engine, EnginePresetId::DeepSeek) {
            capabilities.vision_input = model.is_some_and(is_deepseek_vision_model);
        }
    }
    if let Some(vision) = vision_override {
        capabilities.vision_input = vision;
    }
    capabilities
}

pub(crate) fn resolve_endpoint(
    provider: &ProviderConfig,
    engine: EnginePresetId,
    protocol: WireProtocol,
) -> Result<Endpoint, BrainError> {
    if protocol == WireProtocol::DashScopeRealtime && !engine.is_known_local_engine() {
        if let Some(endpoint) = &provider.endpoint {
            return Ok(Endpoint(endpoint.clone()));
        }
        let (region, legacy) = match provider.region.unwrap_or_default() {
            QwenRegion::Beijing => ("cn-beijing", "dashscope.aliyuncs.com"),
            QwenRegion::Singapore => ("ap-southeast-1", "dashscope-intl.aliyuncs.com"),
        };
        if let Some(id) = &provider.workspace_id {
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(BrainError::Config(
                    "Qwen Realtime requires a valid workspace_id or custom endpoint for Qwen 3.8".into(),
                ));
            }
            return Ok(Endpoint(format!("wss://{id}.{region}.maas.aliyuncs.com")));
        }
        if provider
            .model
            .as_deref()
            .is_some_and(|model| model.starts_with("qwen3.8"))
        {
            return Err(BrainError::Config(
                "Qwen Realtime requires a valid workspace_id or custom endpoint for Qwen 3.8".into(),
            ));
        }
        return Ok(Endpoint(format!("wss://{legacy}")));
    }
    if let Some(endpoint) = &provider.endpoint {
        return Ok(Endpoint(endpoint.clone()));
    }
    let default = match (engine, protocol) {
        (EnginePresetId::SkydiveCpr, _) | (_, WireProtocol::SkydiveCpr) => Some(DEFAULT_CPR_SKYDIVE_ENDPOINT),
        (EnginePresetId::DeepSeek, _) => Some("https://api.deepseek.com"),
        (EnginePresetId::Cerebras, _) => Some("https://api.cerebras.ai/v1"),
        (EnginePresetId::Sglang | EnginePresetId::SglangOmni, WireProtocol::OpenAiRealtime) => {
            Some("ws://127.0.0.1:30000/v1/realtime")
        }
        (EnginePresetId::Vllm | EnginePresetId::VllmOmni, WireProtocol::OpenAiRealtime) => {
            Some("ws://127.0.0.1:8000/v1/realtime")
        }
        (EnginePresetId::LlamaCpp, WireProtocol::OpenAiRealtime) => Some("ws://127.0.0.1:8080/v1/realtime"),
        (EnginePresetId::Sglang | EnginePresetId::SglangOmni, _) => Some("http://127.0.0.1:30000/v1"),
        (EnginePresetId::Vllm | EnginePresetId::VllmOmni, _) => Some("http://127.0.0.1:8000/v1"),
        (EnginePresetId::Seppia | EnginePresetId::Strata | EnginePresetId::LlamaCpp, _) => {
            Some("http://127.0.0.1:8080/v1")
        }
        (EnginePresetId::Ollama, _) | (_, WireProtocol::OllamaChat) => Some("http://127.0.0.1:11434"),
        (EnginePresetId::Anthropic, _) | (_, WireProtocol::AnthropicMessages) => Some("https://api.anthropic.com/v1"),
        (_, WireProtocol::GeminiLive) => Some("wss://generativelanguage.googleapis.com"),
        (_, WireProtocol::GeminiHttp) => Some("https://generativelanguage.googleapis.com"),
        (EnginePresetId::OpenCodeSystemOne, WireProtocol::SystemOne) => {
            Some("https://opencode.ai/inference/systemone/v1/systemone")
        }
        (_, WireProtocol::LegacyVlx | WireProtocol::SystemOne) => Some("http://127.0.0.1:8000/v1/systemone"),
        (_, WireProtocol::VlaMsgpack) => Some("ws://127.0.0.1:8765/ws"),
        (_, WireProtocol::OpenAiRealtime) => Some("wss://api.openai.com/v1/realtime"),
        (
            EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat,
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::OpenAiDecisions
            | WireProtocol::OpenAiTranscribe,
        )
        | (_, WireProtocol::OpenAiResponses | WireProtocol::OpenAiDecisions | WireProtocol::OpenAiTranscribe) => {
            Some("https://api.openai.com/v1")
        }
        _ => None,
    };
    default
        .map(|endpoint| Endpoint(endpoint.to_owned()))
        .ok_or_else(|| BrainError::Config("A model endpoint is required".into()))
}

pub(crate) fn is_local_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".local")
        }
        Some(url::Host::Ipv4(ip)) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
        }
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback() || ((ip.segments()[0] & 0xfe00) == 0xfc00) || ip.is_unicast_link_local()
        }
        None => false,
    }
}

fn classify_disclosure(engine: EnginePresetId, endpoint: &Endpoint) -> Result<DisclosureTier, BrainError> {
    let url = endpoint.parse_url()?;
    if is_local_host(&url)
        || (engine.is_known_local_engine()
            && url
                .host_str()
                .is_some_and(|host| host == "127.0.0.1" || host == "localhost"))
    {
        Ok(DisclosureTier::Local)
    } else {
        Ok(DisclosureTier::Cloud)
    }
}

fn resolve_credential(
    provider: &ProviderConfig,
    engine: EnginePresetId,
    protocol: WireProtocol,
    endpoint: &Endpoint,
) -> Result<CredentialRef, BrainError> {
    let default_env = if let Some(key_ref) = &provider.api_key_env {
        Some(key_ref.clone())
    } else {
        default_env_var(engine, protocol, endpoint)?
    };
    Ok(match (&provider.credential_name, default_env) {
        (Some(name), env_override) => CredentialRef::Stored {
            credential_name: name.clone(),
            env_override,
        },
        (None, Some(key_ref)) => CredentialRef::EnvVar(key_ref),
        (None, None) => CredentialRef::Keyless,
    })
}

fn default_env_var(
    engine: EnginePresetId,
    protocol: WireProtocol,
    endpoint: &Endpoint,
) -> Result<Option<KeyRef>, BrainError> {
    let url = endpoint.parse_url()?;
    if engine.is_known_local_engine() || (is_local_host(&url) && protocol != WireProtocol::Aggregate) {
        return Ok(None);
    }
    let host = url.host_str().unwrap_or_default();
    let name = match (engine, protocol) {
        (EnginePresetId::SkydiveCpr, _) | (_, WireProtocol::SkydiveCpr) => CPR_SKYDIVE_KEY_ENV,
        (EnginePresetId::DeepSeek, _) => "DEEPSEEK_API_KEY",
        (EnginePresetId::Gemini, _) | (_, WireProtocol::GeminiLive | WireProtocol::GeminiHttp) => "GEMINI_API_KEY",
        (EnginePresetId::Qwen, _) | (_, WireProtocol::DashScopeRealtime) => "DASHSCOPE_API_KEY",
        (EnginePresetId::Anthropic, _) | (_, WireProtocol::AnthropicMessages) => "ANTHROPIC_API_KEY",
        (EnginePresetId::Cerebras, _) => "CEREBRAS_API_KEY",
        (EnginePresetId::Aggregate, _) | (_, WireProtocol::Aggregate) => "DESKDIVE_ROUTER_KEY",
        (EnginePresetId::OpenCodeSystemOne, _) => "OPENCODE_API_KEY",
        (
            _,
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::OpenAiRealtime
            | WireProtocol::OpenAiDecisions
            | WireProtocol::OpenAiTranscribe,
        ) if host.eq_ignore_ascii_case("api.openai.com") => "OPENAI_API_KEY",
        _ => return Ok(None),
    };
    Ok(Some(KeyRef::new(name)?))
}

fn capabilities_for(engine: EnginePresetId, protocol: WireProtocol) -> Capabilities {
    match protocol {
        WireProtocol::OpenAiRealtime => Capabilities {
            speech_input: true,
            duplex_audio: true,
            vision_input: true,
            structured_tools: true,
            grounding: false,
            continuous_motor: false,
            decision_text: false,
            decision_vision: false,
            prompt_caching: false,
            thinking_toggle: false,
        },
        WireProtocol::GeminiLive | WireProtocol::DashScopeRealtime => Capabilities {
            speech_input: protocol == WireProtocol::GeminiLive,
            duplex_audio: true,
            vision_input: true,
            structured_tools: true,
            grounding: false,
            continuous_motor: false,
            decision_text: false,
            decision_vision: false,
            prompt_caching: true,
            thinking_toggle: false,
        },
        WireProtocol::SkydiveCpr => Capabilities {
            speech_input: true,
            duplex_audio: true,
            vision_input: true,
            structured_tools: true,
            grounding: false,
            continuous_motor: false,
            decision_text: false,
            decision_vision: true,
            prompt_caching: false,
            thinking_toggle: false,
        },
        WireProtocol::OpenAiTranscribe => Capabilities {
            speech_input: true,
            ..Capabilities::default()
        },
        WireProtocol::VlaMsgpack => Capabilities {
            grounding: true,
            continuous_motor: true,
            ..Capabilities::default()
        },
        WireProtocol::LegacyVlx => Capabilities {
            decision_text: true,
            decision_vision: true,
            ..Capabilities::default()
        },
        WireProtocol::SystemOne => Capabilities {
            decision_text: true,
            decision_vision: engine != EnginePresetId::OpenCodeSystemOne,
            ..Capabilities::default()
        },
        WireProtocol::OpenAiDecisions => Capabilities {
            decision_text: true,
            decision_vision: true,
            ..Capabilities::default()
        },
        WireProtocol::OllamaChat => Capabilities {
            vision_input: true,
            structured_tools: true,
            decision_text: true,
            decision_vision: true,
            thinking_toggle: true,
            ..Capabilities::default()
        },
        WireProtocol::OpenAiChat
        | WireProtocol::OpenAiResponses
        | WireProtocol::AnthropicMessages
        | WireProtocol::GeminiHttp => Capabilities {
            vision_input: true,
            structured_tools: true,
            grounding: matches!(
                engine,
                EnginePresetId::OpenAi
                    | EnginePresetId::OpenAiCompat
                    | EnginePresetId::SglangOmni
                    | EnginePresetId::VllmOmni
                    | EnginePresetId::Strata
                    | EnginePresetId::Seppia
            ),
            decision_text: true,
            decision_vision: true,
            prompt_caching: true,
            thinking_toggle: true,
            ..Capabilities::default()
        },
        WireProtocol::Aggregate => Capabilities {
            speech_input: true,
            duplex_audio: true,
            vision_input: true,
            structured_tools: true,
            grounding: true,
            continuous_motor: true,
            decision_text: false,
            decision_vision: true,
            prompt_caching: true,
            thinking_toggle: false,
        },
    }
}

fn resolve_tariff(engine: EnginePresetId, model: Option<&str>, disclosure: DisclosureTier) -> Option<Tariff> {
    if disclosure == DisclosureTier::Local && engine.is_known_local_engine() {
        return Some(Tariff::FreeLocal);
    }
    let model = model.unwrap_or_default();
    match (engine, model) {
        (EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat, "gpt-4o") => Some(Tariff::Flat {
            fresh_in_nano: 2500,
            cached_in_nano: 1250,
            out_nano: 10000,
        }),
        (EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat, "gpt-5") => Some(Tariff::Flat {
            fresh_in_nano: 1250,
            cached_in_nano: 125,
            out_nano: 10000,
        }),
        (EnginePresetId::DeepSeek, "deepseek-chat" | "deepseek-reasoner") => Some(Tariff::Flat {
            fresh_in_nano: 300,
            cached_in_nano: 6,
            out_nano: 1200,
        }),
        (EnginePresetId::Gemini, "gemini-4-live" | "gemini-live") => Some(Tariff::Modality {
            text_in_nano: 750,
            image_in_nano: 1000,
            audio_in_nano: 3000,
            text_out_nano: 4500,
            audio_out_nano: 12000,
        }),
        (EnginePresetId::Qwen, "qwen3.8-omni-flash-realtime") => Some(Tariff::Modality {
            text_in_nano: 230,
            image_in_nano: 230,
            audio_in_nano: 930,
            text_out_nano: 700,
            audio_out_nano: 1870,
        }),
        _ => None,
    }
}

/// Borrowed routing view accepted by [`RoutePlan::resolve_borrowed`] so host
/// configs (such as `kiki_dive_runtime::config::AppConfig`) resolve routes directly
/// without duplicating or projecting provider structs.
#[derive(Clone, Copy, Debug)]
pub struct BorrowedRoutingConfig<'a> {
    pub version: Option<u32>,
    pub providers: &'a std::collections::BTreeMap<String, ProviderConfig>,
    pub routing: &'a RoleRoutes,
    pub model_timeout_secs: Option<u64>,
    pub has_verify_roi: bool,
    pub local_only: bool,
}

impl RoutePlan {
    /// Deterministic offline resolution from `AppConfig` and `Catalog` without
    /// invoking `AppConfig::validate()` (avoids any validation cycle).
    pub fn resolve(app: &AppConfig, catalog: &Catalog) -> Result<Self, BrainError> {
        Self::resolve_borrowed(
            &BorrowedRoutingConfig {
                version: app.version,
                providers: &app.providers,
                routing: &app.routing,
                model_timeout_secs: app.control.model_timeout_secs,
                has_verify_roi: app.control.verify_roi.is_some(),
                local_only: app.local_only,
            },
            catalog,
        )
    }

    /// Resolve routes directly from borrowed canonical config fields.
    pub fn resolve_borrowed(app: &BorrowedRoutingConfig<'_>, catalog: &Catalog) -> Result<Self, BrainError> {
        if app.version.is_some_and(|v| v != 1) {
            return Err(BrainError::Config("Unsupported configuration version".into()));
        }
        for (name, provider) in app.providers {
            if name.trim().is_empty() {
                return Err(BrainError::Config("Invalid provider name".into()));
            }
            if let Some(proto) = provider.protocol.as_deref()
                && WireProtocol::from_name(proto).is_none()
            {
                return Err(BrainError::Config(format!("Unsupported wire protocol '{proto}'")));
            }
        }
        let resolve_named = |role: CapabilityRole, route: &RoleRoute| -> Result<ResolvedRoute, BrainError> {
            let name = route.provider();
            let mut provider = app
                .providers
                .get(name)
                .ok_or_else(|| BrainError::Config("Route refers to an unknown provider".into()))?
                .clone();
            if let RoleRoute::WithModel { model, .. } = route {
                if model.trim().is_empty() {
                    return Err(BrainError::Config("Model override cannot be empty".into()));
                }
                provider.model = Some(model.clone());
            }
            if provider.timeout_secs.is_none() {
                provider.timeout_secs = app.model_timeout_secs;
            }
            catalog.resolve_provider(name, &provider, role)
        };
        let is_builtin_kind = |name: &str, expected: &str| {
            app.providers
                .get(name)
                .is_some_and(|provider| provider.kind == expected && provider.protocol.is_none())
        };
        let speech = match app.routing.speech.provider() {
            "disabled" => SpeechPlan::Disabled,
            "passthrough" => SpeechPlan::Passthrough,
            "voice-hub" => SpeechPlan::VoiceHub,
            name if is_builtin_kind(name, "disabled") => SpeechPlan::Disabled,
            name if is_builtin_kind(name, "passthrough") => SpeechPlan::Passthrough,
            name if is_builtin_kind(name, "voice-hub") => SpeechPlan::VoiceHub,
            _ => SpeechPlan::Remote(resolve_named(CapabilityRole::Speech, &app.routing.speech)?),
        };
        let brain = match app.routing.brain.provider() {
            "disabled" => BrainPlan::Disabled,
            name if is_builtin_kind(name, "disabled") => BrainPlan::Disabled,
            _ => BrainPlan::Remote(resolve_named(CapabilityRole::Brain, &app.routing.brain)?),
        };
        let decide = match app.routing.decide.provider() {
            "disabled" => DecisionPlan::Disabled,
            "local" => DecisionPlan::Local,
            name if is_builtin_kind(name, "disabled") => DecisionPlan::Disabled,
            name if is_builtin_kind(name, "local") => DecisionPlan::Local,
            _ => DecisionPlan::Composite {
                local_first: true,
                remote: resolve_named(CapabilityRole::Decide, &app.routing.decide)?,
            },
        };
        let motor = match app.routing.motor.provider() {
            "direct" => MotorPlan::Direct,
            name if is_builtin_kind(name, "direct") => MotorPlan::Direct,
            _ => MotorPlan::Remote(resolve_named(CapabilityRole::Motor, &app.routing.motor)?),
        };
        let verify = match app.routing.verify.provider() {
            "disabled" => VerificationPlan::Disabled,
            "os" => VerificationPlan::OsOnly,
            name if is_builtin_kind(name, "disabled") => VerificationPlan::Disabled,
            name if is_builtin_kind(name, "os") => VerificationPlan::OsOnly,
            _ => {
                let raw = app
                    .providers
                    .get(app.routing.verify.provider())
                    .ok_or_else(|| BrainError::Config("Route refers to an unknown provider".into()))?;
                let os_first = raw.kind == "os_then_vlx"
                    || (app.routing.verify == app.routing.decide
                        && !matches!(raw.kind.as_str(), "aggregate" | "systemone" | "vlx" | "cloud-verify"));
                let resolved = resolve_named(CapabilityRole::Verify, &app.routing.verify)?;
                if os_first {
                    VerificationPlan::OsThenRemote(resolved)
                } else {
                    VerificationPlan::Remote(resolved)
                }
            }
        };
        let _ = app.has_verify_roi;
        let mut plan = Self {
            speech,
            brain,
            decide,
            motor,
            verify,
        };
        if app.local_only {
            plan.force_local_only();
        }
        Ok(plan)
    }

    /// Force every remote route in this plan into loopback-only egress.
    pub fn force_local_only(&mut self) {
        fn local(route: &mut ResolvedRoute) {
            route.egress = LocalModePolicy::LocalOnly;
        }
        if let SpeechPlan::Remote(route) = &mut self.speech {
            local(route);
        }
        if let BrainPlan::Remote(route) = &mut self.brain {
            local(route);
        }
        if let DecisionPlan::Composite { remote, .. } = &mut self.decide {
            local(remote);
        }
        if let MotorPlan::Remote(route) = &mut self.motor {
            local(route);
        }
        match &mut self.verify {
            VerificationPlan::Remote(route) | VerificationPlan::OsThenRemote(route) => local(route),
            VerificationPlan::Disabled | VerificationPlan::OsOnly => {}
        }
    }

    pub fn brain_route(&self) -> Option<&ResolvedRoute> {
        match &self.brain {
            BrainPlan::Remote(route) => Some(route),
            BrainPlan::Disabled => None,
        }
    }

    /// Capability honesty check for the configured brain route.
    pub fn ensure_observation_supported(&self, observation: &ObservationCapability) -> Result<(), BrainError> {
        match &self.brain {
            BrainPlan::Remote(route) => route.ensure_observation_supported(observation),
            BrainPlan::Disabled => Ok(()),
        }
    }
}

/// Settled per-operation usage event emitted from `SessionMeter::settle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageEvent {
    pub role: CapabilityRole,
    pub provider: String,
    pub model: Option<String>,
    pub usage: Usage,
    /// `Some(0)` for verified free local engines, `None` for unpriced remote routes.
    pub cost_micro_usd: Option<u64>,
}

pub type UsageSink = Arc<dyn Fn(UsageEvent) + Send + Sync>;

#[derive(Clone)]
pub struct BudgetGuard(Arc<dyn Fn() -> bool + Send + Sync>);

impl BudgetGuard {
    pub fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    pub fn exceeded(&self) -> bool {
        (self.0)()
    }
}

impl fmt::Debug for BudgetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BudgetGuard")
    }
}

#[derive(Default)]
struct MeterState {
    known_micro_usd: u64,
    has_unknown: bool,
    sink: Option<UsageSink>,
}

impl fmt::Debug for MeterState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeterState")
            .field("known_micro_usd", &self.known_micro_usd)
            .field("has_unknown", &self.has_unknown)
            .field("has_sink", &self.sink.is_some())
            .finish()
    }
}

/// Session spending meter with a hard `max_session_micro_usd` budget guard.
#[derive(Clone, Debug)]
pub struct SessionMeter {
    limit_micro_usd: Option<u64>,
    state: Arc<Mutex<MeterState>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpendReservation {
    pub known_before: u64,
}

impl SessionMeter {
    pub fn new(limit_micro_usd: Option<u64>) -> Self {
        Self {
            limit_micro_usd,
            state: Arc::new(Mutex::new(MeterState::default())),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, MeterState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn with_usage_sink(self, sink: UsageSink) -> Self {
        self.set_usage_sink(sink);
        self
    }

    pub fn set_usage_sink(&self, sink: UsageSink) {
        self.lock_state().sink = Some(sink);
    }

    pub fn limit(&self) -> Option<u64> {
        self.limit_micro_usd
    }

    pub fn reserve(&self, route: &ResolvedRoute) -> Result<SpendReservation, BrainError> {
        let mut state = self.lock_state();
        if let Some(limit) = self.limit_micro_usd {
            if route.tariff != Some(Tariff::FreeLocal) && state.known_micro_usd >= limit {
                return Err(BrainError::BudgetExceeded("Session spending limit reached".into()));
            }
            if route.tariff.is_none() && route.disclosure == DisclosureTier::Cloud {
                return Err(BrainError::BudgetExceeded(
                    "Unpriced remote route blocked by session spending limit".into(),
                ));
            }
        } else if route.tariff.is_none() {
            state.has_unknown = true;
        }
        Ok(SpendReservation {
            known_before: state.known_micro_usd,
        })
    }

    pub fn settle(&self, route: &ResolvedRoute, usage: &Usage) -> Option<u64> {
        let (cost, sink) = {
            let mut state = self.lock_state();
            let cost = match route.tariff {
                Some(tariff) => {
                    let cost = tariff.quote_micro_usd(usage);
                    state.known_micro_usd = state.known_micro_usd.saturating_add(cost);
                    Some(cost)
                }
                None => {
                    state.has_unknown = true;
                    None
                }
            };
            (cost, state.sink.clone())
        };
        if let Some(sink) = sink {
            sink(UsageEvent {
                role: route.role,
                provider: route.provider_name.clone(),
                model: route.model.clone(),
                usage: *usage,
                cost_micro_usd: cost,
            });
        }
        cost
    }

    pub fn record_micro_usd(&self, micro_usd: u64) {
        let mut state = self.lock_state();
        state.known_micro_usd = state.known_micro_usd.saturating_add(micro_usd);
    }

    pub fn mark_unpriced(&self) {
        self.lock_state().has_unknown = true;
    }

    pub fn known_micro_usd(&self) -> u64 {
        self.lock_state().known_micro_usd
    }

    pub fn has_unknown(&self) -> bool {
        self.lock_state().has_unknown
    }

    pub fn exceeded(&self) -> bool {
        let state = self.lock_state();
        self.limit_micro_usd.is_some_and(|limit| state.known_micro_usd >= limit)
    }

    pub fn budget_guard(&self) -> BudgetGuard {
        let meter = self.clone();
        BudgetGuard::new(move || meter.exceeded())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_route(model: &str) -> ResolvedRoute {
        Catalog::builtin()
            .resolve_provider(
                "deepseek",
                &ProviderConfig {
                    kind: "deepseek-chat".into(),
                    model: Some(model.into()),
                    ..Default::default()
                },
                CapabilityRole::Brain,
            )
            .expect("valid deepseek route")
    }

    #[test]
    fn deepseek_route_is_text_only_and_requires_vision_without_tree() {
        let route = sample_route("deepseek-chat");
        assert!(!route.supports_vision());
        let error = route
            .ensure_observation_supported(&ObservationCapability {
                has_frame: true,
                has_accessibility_tree: false,
            })
            .expect_err("text-only route cannot act without an accessibility tree");
        assert!(matches!(error, BrainError::VisionRequired { .. }));
        assert!(
            route
                .ensure_observation_supported(&ObservationCapability {
                    has_frame: true,
                    has_accessibility_tree: true,
                })
                .is_ok()
        );
    }

    #[test]
    fn tariff_quotes_micro_usd_deterministically() {
        let tariff = Tariff::Flat {
            fresh_in_nano: 2500,
            cached_in_nano: 1250,
            out_nano: 10000,
        };
        let usage = Usage {
            input_tokens: 1000,
            cached_input_tokens: 200,
            output_tokens: 100,
            ..Usage::default()
        };
        assert_eq!(tariff.quote_micro_usd(&usage), 3_250);
        assert_eq!(Tariff::FreeLocal.quote_micro_usd(&usage), 0);
    }

    #[test]
    fn session_meter_enforces_max_session_micro_usd() {
        let route = sample_route("deepseek-chat");
        let meter = SessionMeter::new(Some(10));
        assert!(meter.reserve(&route).is_ok());
        meter.settle(
            &route,
            &Usage {
                input_tokens: 1_000,
                output_tokens: 1_000,
                ..Usage::default()
            },
        );
        assert!(meter.exceeded());
        assert!(meter.budget_guard().exceeded());
        let error = meter.reserve(&route).expect_err("budget guard must stop next attempt");
        assert!(matches!(error, BrainError::BudgetExceeded(_)));
    }
}
