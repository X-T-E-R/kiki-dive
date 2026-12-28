//! Bounded non-zero adaptive thinking controller for BYOK routes.
//!
//! Hard invariants:
//! 1. Never disables thinking globally or auto-drops to `"none"` / `"off"`.
//! 2. Explicit user `thinking == Some(false)`, explicit `"none"`/`"off"` effort,
//!    or [`ThinkingPolicyMode::Fixed`] is respected 100% without modification.
//! 3. Models catalogued as non-reasoning (`capabilities.reasoning == false` and
//!    empty `reasoning_levels`) leave the protocol default untouched (`None`)
//!    unless the route explicitly configured an effort or `thinking == Some(true)`.
//! 4. In [`ThinkingPolicyMode::Adaptive`], routine verified progress steps may
//!    step down only to the lowest supported non-zero effort (`low`/`minimal`)
//!    after `calm_steps` consecutive verified steps (`0` disables automatic
//!    step-down), while initial planning or any friction signal (`SuspectedNoop`,
//!    `ToolError`, `UnchangedScreen`, `AmbiguousTarget`, `RetryOscillation`)
//!    immediately escalates back to `baseline_effort` and stays sticky for
//!    `sticky_steps` turns.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::catalog::{ResolvedRoute, WireProtocol};
use crate::routing::normalize_reasoning_effort;

/// Single-source policy mode re-exported from [`cua_contract`].
pub use cua_contract::ThinkingPolicyMode;

/// Configurable parameters for [`AdaptiveThinkingController`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveThinkingConfig {
    #[serde(default)]
    pub mode: ThinkingPolicyMode,
    /// Baseline effort used for initial planning and after any obstacle/retry.
    #[serde(default = "default_baseline_effort")]
    pub baseline_effort: String,
    /// Non-zero lightweight effort used during consecutive verified progress steps.
    #[serde(default = "default_cruise_effort")]
    pub cruise_effort: String,
    /// Minimum number of verified-progress steps to stay at `baseline_effort`
    /// after an escalation before counting toward `calm_steps`. `0` disables stickiness.
    #[serde(default = "default_sticky_steps")]
    pub sticky_steps: u32,
    /// Consecutive verified-progress steps (after sticky expiry) required before
    /// stepping down to `cruise_effort`. `0` disables automatic step-down
    /// (stays at `baseline_effort`).
    #[serde(default = "default_calm_steps")]
    pub calm_steps: u32,
}

fn default_baseline_effort() -> String {
    "medium".to_owned()
}

fn default_cruise_effort() -> String {
    "low".to_owned()
}

const fn default_sticky_steps() -> u32 {
    2
}

const fn default_calm_steps() -> u32 {
    2
}

impl Default for AdaptiveThinkingConfig {
    fn default() -> Self {
        Self {
            mode: ThinkingPolicyMode::Fixed,
            baseline_effort: default_baseline_effort(),
            cruise_effort: default_cruise_effort(),
            sticky_steps: default_sticky_steps(),
            calm_steps: default_calm_steps(),
        }
    }
}

impl AdaptiveThinkingConfig {
    /// Convenience preset enabling adaptive non-zero thinking (`medium` baseline,
    /// `low` cruise, `sticky_steps = 2`, `calm_steps = 2`).
    #[must_use]
    pub fn adaptive_default() -> Self {
        Self {
            mode: ThinkingPolicyMode::Adaptive,
            ..Self::default()
        }
    }

    /// Build an adaptive config inheriting any non-zero user-configured effort on
    /// `route` as the baseline (falling back to `"medium"`).
    #[must_use]
    pub fn adaptive_for_route(route: &ResolvedRoute) -> Self {
        let baseline = route
            .reasoning_effort
            .as_deref()
            .map(normalize_reasoning_effort)
            .filter(|v| !is_disabled_effort(v))
            .unwrap_or_else(default_baseline_effort);
        Self {
            mode: ThinkingPolicyMode::Adaptive,
            baseline_effort: baseline,
            ..Self::default()
        }
    }
}

/// Step-level feedback reported by the execution loop to [`AdaptiveThinkingController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStepFeedback {
    /// Independent readback confirmed genuine forward progress.
    VerifiedProgress,
    /// New task or complex initial planning step requiring baseline reasoning.
    InitialPlanning,
    /// Action completed on wire but appears to have caused no meaningful effect.
    SuspectedNoop,
    /// Tool execution returned an error or refusal.
    ToolError,
    /// Post-action observation showed an unchanged screen.
    UnchangedScreen,
    /// Multiple candidate controls or ambiguous target encountered.
    AmbiguousTarget,
    /// Repeated identical or alternating actions (oscillation / retry loop).
    RetryOscillation,
}

impl ThinkingStepFeedback {
    /// True when this feedback demands immediate escalation to `baseline_effort`.
    #[must_use]
    pub const fn requires_baseline(self) -> bool {
        !matches!(self, Self::VerifiedProgress)
    }
}

/// Snapshot of the controller's current thinking decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingDecision {
    /// Logical effort before wire mapping (`None` when provider default is untouched).
    pub requested_effort: Option<String>,
    /// Wire-safe effort string ready for the target backend protocol.
    pub wire_effort: Option<String>,
    /// Whether the controller is currently holding the baseline tier.
    pub escalated: bool,
    /// Remaining sticky steps at baseline before calm steps can accumulate.
    pub sticky_remaining: u32,
    /// Consecutive verified-progress steps accumulated since sticky expiry.
    pub calm_streak: u32,
    /// True when explicit user `thinking=false`, `"none"`/`"off"`, or `Fixed` locks the value.
    pub locked_by_user: bool,
    /// True when the route's model is catalogued as non-reasoning and the route
    /// configured neither `thinking = true` nor an explicit reasoning effort, so
    /// the protocol default is left untouched (`wire_effort == None`).
    #[serde(default)]
    pub unsupported_reasoning: bool,
}

#[derive(Debug)]
struct AdaptiveThinkingState {
    route: ResolvedRoute,
    config: AdaptiveThinkingConfig,
    locked_by_user: bool,
    unsupported_reasoning: bool,
    locked_requested: Option<String>,
    baseline_requested: String,
    cruise_requested: String,
    escalated: bool,
    sticky_remaining: u32,
    calm_streak: u32,
    /// Wire effort returned by the most recent [`AdaptiveThinkingController::next_wire_effort`].
    last_resolved_wire_effort: Option<String>,
}

/// Thread-safe per-session adaptive thinking controller.
///
/// Cloning produces a handle sharing the same state so the backend's dynamic
/// effort resolver and the host loop's step feedback stay synchronized.
#[derive(Clone, Debug)]
pub struct AdaptiveThinkingController {
    state: Arc<Mutex<AdaptiveThinkingState>>,
}

impl AdaptiveThinkingController {
    #[must_use]
    pub fn new(route: &ResolvedRoute, config: AdaptiveThinkingConfig) -> Self {
        let route_effort = route
            .reasoning_effort
            .as_deref()
            .map(normalize_reasoning_effort)
            .filter(|v| !v.is_empty());
        let user_explicitly_disabled = route.thinking == Some(false)
            || route_effort
                .as_deref()
                .is_some_and(is_disabled_effort);
        let locked_by_user =
            user_explicitly_disabled || config.mode == ThinkingPolicyMode::Fixed;

        let locked_requested = if route.thinking == Some(false) {
            Some("none".to_owned())
        } else {
            route_effort.clone()
        };

        // A catalogued non-reasoning model (e.g. `gpt-4.1`) must leave the
        // protocol default untouched unless the route explicitly asked for
        // thinking or an effort.
        let unsupported_reasoning = !locked_by_user
            && !route_supports_reasoning(route)
            && route_effort.is_none()
            && route.thinking != Some(true);

        // An explicit route/CLI effort is honored as the baseline even when
        // `config.baseline_effort` is the default or a different override.
        let baseline_requested = route_effort
            .as_deref()
            .filter(|value| !is_disabled_effort(value))
            .map(str::to_owned)
            .unwrap_or_else(|| sanitize_nonzero_effort(&config.baseline_effort, "medium"));
        let cruise_requested = sanitize_nonzero_effort(&config.cruise_effort, "low");

        Self {
            state: Arc::new(Mutex::new(AdaptiveThinkingState {
                route: route.clone(),
                config,
                locked_by_user,
                unsupported_reasoning,
                locked_requested,
                baseline_requested,
                cruise_requested,
                escalated: true,
                sticky_remaining: 0,
                calm_streak: 0,
                last_resolved_wire_effort: None,
            })),
        }
    }

    #[must_use]
    pub fn is_locked_by_user(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .locked_by_user
    }

    #[must_use]
    pub fn current_decision(&self) -> ThinkingDecision {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.decision()
    }

    /// Effort currently resolved for the next request without marking it as sent.
    #[must_use]
    pub fn current_wire_effort(&self) -> Option<String> {
        self.current_decision().wire_effort
    }

    /// Resolve the effort for the next wire request, remember it as the last
    /// effort actually adopted by the request encoder, and return it.
    #[must_use]
    pub fn next_wire_effort(&self) -> Option<String> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let wire = guard.decision().wire_effort;
        guard.last_resolved_wire_effort = wire.clone();
        wire
    }

    /// Effort returned by the most recent [`Self::next_wire_effort`] call (the
    /// actual wire effort adopted by the backend for telemetry).
    #[must_use]
    pub fn last_wire_effort(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_resolved_wire_effort
            .clone()
    }

    /// Record the verified outcome of one agent step and return the updated
    /// thinking decision that will govern the next model request.
    pub fn record_step_outcome(&self, feedback: ThinkingStepFeedback) -> ThinkingDecision {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.locked_by_user && !guard.unsupported_reasoning {
            if feedback.requires_baseline() {
                guard.escalated = true;
                guard.calm_streak = 0;
                guard.sticky_remaining = guard.config.sticky_steps;
            } else if guard.sticky_remaining > 0 {
                guard.sticky_remaining -= 1;
                guard.escalated = true;
                guard.calm_streak = 0;
            } else if guard.config.calm_steps == 0 {
                // `0` disables automatic step-down: stay at baseline.
                guard.escalated = true;
                guard.calm_streak = 0;
            } else {
                guard.calm_streak = guard.calm_streak.saturating_add(1);
                if guard.calm_streak >= guard.config.calm_steps {
                    guard.escalated = false;
                }
            }
        }
        guard.decision()
    }

    /// Reset transient escalation/calm streaks at the boundary of a brand-new user task.
    pub fn reset_for_new_task(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.escalated = true;
        guard.sticky_remaining = 0;
        guard.calm_streak = 0;
    }

    /// Closure adapter suitable for `OpenAiCompatibleBackend::with_dynamic_reasoning_effort`.
    #[must_use]
    pub fn effort_resolver(&self) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
        let controller = self.clone();
        Arc::new(move || controller.next_wire_effort())
    }
}

impl AdaptiveThinkingState {
    fn decision(&self) -> ThinkingDecision {
        if self.locked_by_user {
            let wire = resolve_locked_wire_effort(&self.route);
            return ThinkingDecision {
                requested_effort: self.locked_requested.clone(),
                wire_effort: wire,
                escalated: false,
                sticky_remaining: 0,
                calm_streak: 0,
                locked_by_user: true,
                unsupported_reasoning: false,
            };
        }
        if self.unsupported_reasoning {
            return ThinkingDecision {
                requested_effort: None,
                wire_effort: None,
                escalated: false,
                sticky_remaining: 0,
                calm_streak: 0,
                locked_by_user: false,
                unsupported_reasoning: true,
            };
        }
        let requested = if self.escalated {
            self.baseline_requested.clone()
        } else {
            self.cruise_requested.clone()
        };
        let wire = resolve_adaptive_nonzero_wire_effort(&self.route, &requested);
        ThinkingDecision {
            requested_effort: Some(requested),
            wire_effort: Some(wire),
            escalated: self.escalated,
            sticky_remaining: self.sticky_remaining,
            calm_streak: self.calm_streak,
            locked_by_user: false,
            unsupported_reasoning: false,
        }
    }
}

/// Returns `false` only when the route's model is explicitly catalogued in the
/// embedded `zenpi` model registry as non-reasoning (`capabilities.reasoning ==
/// false` and empty `reasoning_levels`). Unknown/custom models remain eligible.
#[must_use]
pub fn route_supports_reasoning(route: &ResolvedRoute) -> bool {
    #[cfg(feature = "zenpi")]
    {
        let Some(model) = route
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        else {
            return true;
        };
        let registry = zenpi::providers::registry::ModelRegistry::default();
        let preferred_provider = match route.protocol {
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::OllamaChat => Some("openai"),
            WireProtocol::AnthropicMessages => Some("anthropic"),
            WireProtocol::GeminiHttp => Some("google"),
            _ => None,
        };
        let mut descriptor = preferred_provider.and_then(|provider| {
            registry
                .list(provider)
                .into_iter()
                .find(|descriptor| descriptor.id == model)
        });
        if descriptor.is_none() {
            // Custom endpoint/provider names: match the exact model id across
            // all catalogued providers before treating the model as unknown.
            for provider in ["openai", "anthropic", "google", "deepseek", "openai-codex"] {
                if let Some(found) = registry
                    .list(provider)
                    .into_iter()
                    .find(|descriptor| descriptor.id == model)
                {
                    descriptor = Some(found);
                    break;
                }
            }
        }
        match descriptor {
            Some(descriptor) => {
                descriptor.capabilities.reasoning || !descriptor.reasoning_levels.is_empty()
            }
            None => true,
        }
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = route;
        true
    }
}

/// True for disabled/empty effort strings (`""`, `"none"`, `"off"`, `"disabled"`).
#[must_use]
pub fn is_disabled_effort(raw: &str) -> bool {
    let normalized = normalize_reasoning_effort(raw);
    normalized.is_empty() || matches!(normalized.as_str(), "none" | "off" | "disabled")
}

fn sanitize_nonzero_effort(raw: &str, fallback: &str) -> String {
    let normalized = normalize_reasoning_effort(raw);
    if is_disabled_effort(&normalized) {
        fallback.to_owned()
    } else {
        normalized
    }
}

fn resolve_locked_wire_effort(route: &ResolvedRoute) -> Option<String> {
    #[cfg(feature = "zenpi")]
    {
        if let Some(wire_api) = wire_api_for_protocol(route.protocol) {
            let model = route.model.as_deref().unwrap_or_default();
            return crate::zenpi_bridge::resolve_zenpi_reasoning_effort(route, wire_api, model);
        }
    }
    if route.thinking == Some(false) {
        return Some("none".to_owned());
    }
    route
        .reasoning_effort
        .as_deref()
        .map(normalize_reasoning_effort)
        .filter(|value| !value.is_empty())
        .map(|value| if value == "off" { "none".to_owned() } else { value })
}

/// Resolve a wire-safe, guaranteed non-zero reasoning effort for `route`.
///
/// Even if a caller passes `"none"`/`"off"` or a protocol lacks a catalogued
/// `"minimal"` level, this function never returns `"none"` or `"off"`.
#[must_use]
pub fn resolve_adaptive_nonzero_wire_effort(route: &ResolvedRoute, requested: &str) -> String {
    let safe_requested = sanitize_nonzero_effort(requested, "low");
    #[cfg(feature = "zenpi")]
    {
        if let Some(wire_api) = wire_api_for_protocol(route.protocol) {
            let model = route.model.as_deref().unwrap_or_default();
            let mut probe = route.clone();
            probe.thinking = Some(true);
            probe.reasoning_effort = Some(safe_requested.clone());
            if let Some(resolved) =
                crate::zenpi_bridge::resolve_zenpi_reasoning_effort(&probe, wire_api, model)
                && !is_disabled_effort(&resolved)
            {
                return resolved;
            }
            // Fallback to the lowest non-zero tier supported by the catalog/wire.
            for fallback in ["low", "minimal", "medium", "high"] {
                probe.reasoning_effort = Some(fallback.to_owned());
                if let Some(resolved) =
                    crate::zenpi_bridge::resolve_zenpi_reasoning_effort(&probe, wire_api, model)
                    && !is_disabled_effort(&resolved)
                {
                    return resolved;
                }
            }
        }
    }
    if crate::catalog::is_official_deepseek_chat_route(route) {
        return match safe_requested.as_str() {
            "minimal" | "xlow" | "low" => "low".to_owned(),
            "medium" | "high" | "xhigh" => "high".to_owned(),
            "2xhigh" | "3xhigh" | "max" => "max".to_owned(),
            _ => "low".to_owned(),
        };
    }
    if route.protocol == WireProtocol::GeminiHttp {
        return match safe_requested.as_str() {
            "minimal" | "xlow" => "minimal".to_owned(),
            "low" => "low".to_owned(),
            "medium" => "medium".to_owned(),
            _ => "high".to_owned(),
        };
    }
    if safe_requested == "minimal" {
        return "low".to_owned();
    }
    safe_requested
}

#[cfg(feature = "zenpi")]
const fn wire_api_for_protocol(
    protocol: WireProtocol,
) -> Option<zenpi::backend::OpenAiWireApi> {
    match protocol {
        WireProtocol::OpenAiChat | WireProtocol::OllamaChat => {
            Some(zenpi::backend::OpenAiWireApi::ChatCompletions)
        }
        WireProtocol::OpenAiResponses => Some(zenpi::backend::OpenAiWireApi::Responses),
        WireProtocol::AnthropicMessages => Some(zenpi::backend::OpenAiWireApi::AnthropicMessages),
        WireProtocol::GeminiHttp => Some(zenpi::backend::OpenAiWireApi::GoogleGenerativeAi),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        Capabilities, CapabilityRole, CredentialRef, DisclosureTier, EnginePresetId, Endpoint,
    };
    use crate::local_guard::LocalModePolicy;
    use crate::routing::{CuaDialect, ProviderCacheConfig};

    fn test_route(
        model: &str,
        protocol: WireProtocol,
        thinking: Option<bool>,
        reasoning_effort: Option<&str>,
    ) -> ResolvedRoute {
        ResolvedRoute {
            provider_name: "unit-test".into(),
            engine: EnginePresetId::OpenAiCompat,
            protocol,
            dialect: CuaDialect::Tools,
            model: Some(model.into()),
            endpoint: Endpoint("http://127.0.0.1:9/v1".into()),
            disclosure: DisclosureTier::Local,
            capabilities: Capabilities::default(),
            credential: CredentialRef::Keyless,
            tariff: None,
            role: CapabilityRole::Brain,
            timeout_secs: 30,
            vision_max_edge: None,
            vision_detail: None,
            thinking,
            reasoning_effort: reasoning_effort.map(str::to_owned),
            cache: ProviderCacheConfig::default(),
            egress: LocalModePolicy::AllowCloud,
        }
    }

    #[test]
    fn calm_steps_zero_stays_at_baseline_after_verified_progress() {
        let route = test_route("gpt-5.2", WireProtocol::OpenAiChat, None, None);
        let ctrl = AdaptiveThinkingController::new(
            &route,
            AdaptiveThinkingConfig {
                mode: ThinkingPolicyMode::Adaptive,
                baseline_effort: "medium".into(),
                cruise_effort: "low".into(),
                sticky_steps: 0,
                calm_steps: 0,
            },
        );
        for _ in 0..6 {
            let decision = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
            assert!(decision.escalated, "calm_steps=0 must never step down");
            assert_eq!(decision.calm_streak, 0);
            assert_eq!(decision.wire_effort.as_deref(), Some("medium"));
        }
        assert_eq!(ctrl.next_wire_effort().as_deref(), Some("medium"));
        assert_eq!(ctrl.last_wire_effort().as_deref(), Some("medium"));
    }

    #[test]
    fn calm_steps_positive_steps_down_only_after_consecutive_verified_progress() {
        let route = test_route("gpt-5.2", WireProtocol::OpenAiChat, None, None);
        let ctrl = AdaptiveThinkingController::new(
            &route,
            AdaptiveThinkingConfig {
                mode: ThinkingPolicyMode::Adaptive,
                baseline_effort: "medium".into(),
                cruise_effort: "low".into(),
                sticky_steps: 0,
                calm_steps: 2,
            },
        );
        let first = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert!(first.escalated);
        assert_eq!(first.wire_effort.as_deref(), Some("medium"));
        // Obstacle resets the streak and escalates to baseline.
        let reset = ctrl.record_step_outcome(ThinkingStepFeedback::SuspectedNoop);
        assert!(reset.escalated);
        assert_eq!(reset.calm_streak, 0);
        // sticky_steps = 0, so 2 consecutive verified steps step down.
        let s1 = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert!(s1.escalated);
        let s2 = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert!(!s2.escalated);
        assert_eq!(s2.wire_effort.as_deref(), Some("low"));
    }

    #[test]
    fn explicit_route_effort_overrides_config_baseline_in_adaptive_mode() {
        let route = test_route("gpt-5.2", WireProtocol::OpenAiChat, Some(true), Some("max"));
        let ctrl = AdaptiveThinkingController::new(
            &route,
            AdaptiveThinkingConfig {
                mode: ThinkingPolicyMode::Adaptive,
                baseline_effort: "high".into(),
                cruise_effort: "low".into(),
                sticky_steps: 0,
                calm_steps: 1,
            },
        );
        let decision = ctrl.current_decision();
        assert_eq!(decision.requested_effort.as_deref(), Some("max"));
        assert_eq!(decision.wire_effort.as_deref(), Some("max"));
        assert_eq!(ctrl.next_wire_effort().as_deref(), Some("max"));
        assert_eq!(ctrl.last_wire_effort().as_deref(), Some("max"));
        let cruise = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert_eq!(cruise.wire_effort.as_deref(), Some("low"));
        assert_eq!(ctrl.next_wire_effort().as_deref(), Some("low"));
        assert_eq!(ctrl.last_wire_effort().as_deref(), Some("low"));
    }

    #[cfg(feature = "zenpi")]
    #[test]
    fn non_reasoning_catalogue_model_leaves_wire_effort_unset() {
        let route_gpt41 = test_route("gpt-4.1", WireProtocol::OpenAiChat, None, None);
        assert!(
            !route_supports_reasoning(&route_gpt41),
            "gpt-4.1 is catalogued non-reasoning"
        );
        let ctrl_41 = AdaptiveThinkingController::new(
            &route_gpt41,
            AdaptiveThinkingConfig::adaptive_for_route(&route_gpt41),
        );
        let d0 = ctrl_41.current_decision();
        assert_eq!(d0.wire_effort, None);
        assert_eq!(d0.requested_effort, None);
        assert!(d0.unsupported_reasoning);
        assert_eq!(ctrl_41.next_wire_effort(), None);
        assert_eq!(ctrl_41.last_wire_effort(), None);
        let d1 = ctrl_41.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert_eq!(d1.wire_effort, None);
        assert_eq!(ctrl_41.next_wire_effort(), None);

        let route_gpt52 = test_route("gpt-5.2", WireProtocol::OpenAiChat, None, None);
        assert!(route_supports_reasoning(&route_gpt52));
        let ctrl_52 = AdaptiveThinkingController::new(
            &route_gpt52,
            AdaptiveThinkingConfig::adaptive_for_route(&route_gpt52),
        );
        assert_eq!(ctrl_52.next_wire_effort().as_deref(), Some("medium"));
        assert_eq!(ctrl_52.last_wire_effort().as_deref(), Some("medium"));
    }
}
