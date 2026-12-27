//! Unified Operator v2 discovery and 3-axis binding resolver (blueprint §二).
//!
//! Single source of truth shared by `control({ op: "discover" })` and
//! `FormBOperatorRunner::prepare`. Never mutates `deskdive.toml`, never leaks
//! raw URLs, paths, credential refs, environment variable names, or upstream
//! error bodies.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use cua_brain::catalog::{CapabilityRole, Catalog, CredentialRef, ResolvedRoute, WireProtocol};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::local_guard::{LocalModePolicy, check_endpoint_str};
use cua_brain::provider_probe::probe_endpoint_models;
use cua_brain::routing::{RoleRoute, normalize_reasoning_effort};
use cua_brain::zenpi_bridge::resolve_zenpi_reasoning_effort;
use cua_brain::zenpi_bridge::zenpi::backend::OpenAiWireApi;
use cua_brain::zenpi_bridge::zenpi::skills::{SkillInvocation, SkillSet};
use deskdive::config::AppConfig;
use deskdive::daemon::{
    BindingReport, ContextFidelity, DiscoverEngineSummary, DiscoverModelEntry, DiscoverRequest,
    DiscoverResponse, DiscoverScope, DiscoverTargetEntry, DiscoverToolEntry,
    ModelAvailabilityStatus, OPERATOR_PROTOCOL_VERSION, OPERATOR_SUPPORTED_VERSIONS,
    OperatorEngine, OperatorEnginePreference, OperatorStartError, OperatorTaskContract,
    RequestedBinding, ResolvedBinding, WireBinding, canonical_resource_key_for_ref,
};
use serde_json::json;

use crate::brain_run::BrainConfig;
use crate::cli_entry::apply_byok_route_overrides;
use crate::operator::skydive_available;
use crate::redact::{redact_text, register_redacted_secret};
use crate::tool_wiring::engine_permission;

const DEFAULT_DISCOVER_LIMIT: usize = 32;

/// Concrete resolved execution binding produced by [`resolve_operator_binding`].
pub(crate) struct ResolvedOperatorBinding {
    pub engine: OperatorEngine,
    pub byok_config: Option<BrainConfig>,
    pub skydive_model: Option<String>,
    pub skydive_reasoning_effort: Option<String>,
    pub binding_report: BindingReport,
}

/// Sanitize any free-form string returned through `discover` so raw URLs,
/// filesystem paths, credential names, or secrets never cross the boundary.
pub(crate) fn sanitize_discover_text(raw: &str) -> String {
    let redacted = redact_text(raw);
    let mut cleaned_tokens = Vec::new();
    for token in redacted.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if lower.contains("http://")
            || lower.contains("https://")
            || lower.contains("ws://")
            || lower.contains("wss://")
            || token.contains(":\\")
            || token.starts_with('/')
            || token.contains(".toml")
            || token.contains(".sqlite")
            || token.contains("_API_KEY")
            || token.contains("_TOKEN")
        {
            cleaned_tokens.push("[redacted]");
        } else {
            cleaned_tokens.push(token);
        }
    }
    cleaned_tokens.join(" ")
}

fn credential_store_for_config(config_path: &Path) -> EnvAndFileKeyStore {
    let root = config_path
        .parent()
        .map(PathBuf::from)
        .or_else(deskdive::config::default_config_dir)
        .unwrap_or_else(std::env::temp_dir);
    EnvAndFileKeyStore::new(root.join("env"))
        .with_read_fallback(deskdive::config::legacy_env_fallback_path(&root))
}

fn skill_roots_for_config(config: &AppConfig, config_path: &Path) -> (PathBuf, PathBuf) {
    let config_dir = config_path
        .parent()
        .map(PathBuf::from)
        .or_else(deskdive::config::default_config_dir)
        .unwrap_or_else(std::env::temp_dir);
    let user_root = config_dir.join("skills");
    let workspace_root = config
        .chat
        .tools
        .workspace_root
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or(config_dir);
    let project_root = workspace_root.join(".skills");
    (user_root, project_root)
}

/// Discover available skills from configured user/project roots (never copying private dirs).
pub(crate) fn discover_skill_set(config: &AppConfig, config_path: &Path) -> SkillSet {
    let (user_root, project_root) = skill_roots_for_config(config, config_path);
    SkillSet::load_with_paths(&user_root, &project_root, &[], || false).unwrap_or_default()
}

/// Load ONLY the explicitly requested skills into a scoped `SkillSet` plus their rendered bodies.
/// Fails with `skill_not_found` if any requested skill name does not exist in configured roots.
pub(crate) fn load_selected_skills(
    config: &AppConfig,
    config_path: &Path,
    requested: &[String],
) -> Result<(Option<SkillSet>, Vec<(String, String)>), OperatorStartError> {
    if requested.is_empty() {
        return Ok((None, Vec::new()));
    }
    let all_skills = discover_skill_set(config, config_path);
    let mut selected_paths = Vec::new();
    let mut bodies = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_name in requested {
        let name = raw_name.trim();
        if name.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        let Some(meta) = all_skills.metadata().find(|m| m.name == name) else {
            return Err(OperatorStartError::new(
                "skill_not_found",
                format!("requested skill '{name}' was not found in configured skill roots"),
            ));
        };
        selected_paths.push(meta.source.clone());
        match all_skills.load_body(name, SkillInvocation::Model, "", || false) {
            Ok(body) => bodies.push((name.to_owned(), body.body)),
            Err(err) => {
                return Err(OperatorStartError::new(
                    "skill_unavailable",
                    sanitize_discover_text(&format!("could not load skill '{name}': {err}")),
                ));
            }
        }
    }
    // Use non-existent dummy roots so only the explicitly matched SKILL.md paths are loaded.
    let empty_root = PathBuf::from("__operator_no_implicit_skills__");
    let scoped = SkillSet::load_with_paths(&empty_root, &empty_root, &selected_paths, || false)
        .map_err(|err| {
            OperatorStartError::new(
                "skill_unavailable",
                sanitize_discover_text(&format!("failed to assemble selected skills: {err}")),
            )
        })?;
    Ok((Some(scoped), bodies))
}

#[derive(Clone)]
struct ByokCandidate {
    provider: String,
    model: String,
    route: ResolvedRoute,
    credential_present: bool,
    status: ModelAvailabilityStatus,
    sources: Vec<String>,
}

fn wire_api_for_protocol(protocol: WireProtocol) -> Option<OpenAiWireApi> {
    match protocol {
        WireProtocol::OpenAiChat | WireProtocol::OllamaChat => Some(OpenAiWireApi::ChatCompletions),
        WireProtocol::OpenAiResponses => Some(OpenAiWireApi::Responses),
        WireProtocol::AnthropicMessages => Some(OpenAiWireApi::AnthropicMessages),
        WireProtocol::GeminiHttp => Some(OpenAiWireApi::GoogleGenerativeAi),
        _ => None,
    }
}

fn protocol_wire_label(protocol: WireProtocol) -> &'static str {
    match protocol {
        WireProtocol::OpenAiChat => "openai_chat",
        WireProtocol::OllamaChat => "ollama_chat",
        WireProtocol::OpenAiResponses => "openai_responses",
        WireProtocol::AnthropicMessages => "anthropic_messages",
        WireProtocol::GeminiHttp => "gemini_http",
        WireProtocol::GeminiLive => "gemini_live",
        WireProtocol::OpenAiRealtime => "openai_realtime",
        _ => "other",
    }
}

fn check_route_credential(route: &ResolvedRoute, store: &EnvAndFileKeyStore) -> bool {
    match &route.credential {
        CredentialRef::Keyless => true,
        _ => match route.credential.resolve(store) {
            Ok(Some((secret, _))) => {
                register_redacted_secret(secret.expose());
                true
            }
            Ok(None) => true,
            Err(_) => false,
        },
    }
}

/// Collect BYOK candidates per-entry so one broken unrelated provider never drops healthy ones.
fn collect_byok_candidates(
    config: &AppConfig,
    store: &EnvAndFileKeyStore,
) -> (Vec<ByokCandidate>, Vec<String>) {
    let catalog = Catalog::builtin();
    let mut entries: Vec<ByokCandidate> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut index_by_key: BTreeMap<(String, String), usize> = BTreeMap::new();

    let mut add_slot = |provider_id: &str, model_override: Option<&str>, source: &str| {
        let pid = provider_id.trim();
        if pid.is_empty() {
            return;
        }
        let Some(raw_provider) = config.providers.get(pid) else {
            reasons.push(format!("provider_missing:{pid}"));
            return;
        };
        if raw_provider.validate().is_err() {
            reasons.push(format!("provider_invalid:{pid}"));
            return;
        }
        let mut provider = raw_provider.clone();
        if let Some(m) = model_override.map(str::trim).filter(|m| !m.is_empty()) {
            provider.model = Some(m.to_owned());
        }
        if provider.timeout_secs.is_none() {
            provider.timeout_secs = config.control.model_timeout_secs;
        }
        let Ok(route) = catalog.resolve_provider(pid, &provider, CapabilityRole::Brain) else {
            return;
        };
        // Only protocols executable by embedded zenpi count as BYOK Brain routes.
        if wire_api_for_protocol(route.protocol).is_none() {
            return;
        }
        let Some(model) = route
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        if config.local_only
            && check_endpoint_str(LocalModePolicy::LocalOnly, route.endpoint.as_str()).is_err()
        {
            reasons.push(format!("provider_blocked_local_only:{pid}"));
            return;
        }
        let key = (pid.to_owned(), model.clone());
        if let Some(&idx) = index_by_key.get(&key) {
            if !entries[idx].sources.iter().any(|s| s == source) {
                entries[idx].sources.push(source.to_owned());
            }
            return;
        }
        let credential_present = check_route_credential(&route, store);
        let status = if credential_present {
            ModelAvailabilityStatus::CredentialPresent
        } else {
            ModelAvailabilityStatus::Configured
        };
        let idx = entries.len();
        entries.push(ByokCandidate {
            provider: pid.to_owned(),
            model,
            route,
            credential_present,
            status,
            sources: vec![source.to_owned()],
        });
        index_by_key.insert(key, idx);
    };

    // 1. Primary routing.brain (default order first).
    match &config.routing.brain {
        RoleRoute::Named(pid) => add_slot(pid, None, "routing.brain"),
        RoleRoute::WithModel { provider, model } => {
            add_slot(provider, Some(model), "routing.brain")
        }
    }
    // 2. Explicit brain_fallbacks.
    for fb in &config.routing.brain_fallbacks {
        match fb {
            RoleRoute::Named(pid) => add_slot(pid, None, "routing.brain_fallbacks"),
            RoleRoute::WithModel { provider, model } => {
                add_slot(provider, Some(model), "routing.brain_fallbacks")
            }
        }
    }
    // 3. Remaining configured providers capable of Brain role.
    for pid in config.providers.keys() {
        add_slot(pid, None, "provider_default");
    }

    reasons.sort();
    reasons.dedup();
    (entries, reasons)
}

fn skydive_default_model(config: &AppConfig) -> Option<String> {
    let m = config.skydive.model.trim();
    (!m.is_empty()).then(|| m.to_owned())
}

fn skydive_wire_effort(raw: Option<&str>) -> (Option<String>, Vec<String>) {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, Vec::new());
    };
    let lower = raw.to_ascii_lowercase();
    let mut adjustments = Vec::new();
    let wire = match lower.as_str() {
        "off" => {
            adjustments.push("reasoning_effort:off->none".to_owned());
            "none".to_owned()
        }
        "minimal" => {
            adjustments.push("reasoning_effort:minimal->xlow".to_owned());
            "xlow".to_owned()
        }
        other => other.to_owned(),
    };
    (Some(wire), adjustments)
}

fn paginate<T>(items: Vec<T>, cursor: Option<&str>, limit: Option<usize>) -> (Vec<T>, Option<String>, bool) {
    let start = cursor
        .and_then(|c| c.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let page_size = limit.unwrap_or(DEFAULT_DISCOVER_LIMIT).max(1);
    if start >= items.len() {
        return (Vec::new(), None, false);
    }
    let end = (start + page_size).min(items.len());
    let has_more = end < items.len();
    let next_cursor = has_more.then(|| end.to_string());
    let page = items.into_iter().skip(start).take(page_size).collect();
    (page, next_cursor, has_more)
}

fn schema_for_topic(topic: Option<&str>) -> serde_json::Value {
    match topic
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("contract") => json!({
            "topic": "contract",
            "schema": deskdive::daemon::operator_task_contract_schema(),
            "example": {
                "schema_version": 2,
                "engine": "byok",
                "provider": "vision-lab",
                "model": "reader",
                "reasoning_effort": "high",
                "target": "phone:SERIAL",
                "goal": "Read latest receipt",
                "mode": "read_only",
                "acceptance_criteria": [{"id": "c1", "description": "Receipt id and timestamp"}]
            }
        }),
        Some("control") => json!({
            "topic": "control",
            "schema": deskdive::daemon::operator_control_tool_schema(),
            "example": {"op": "discover", "scope": "models", "engine": "byok"}
        }),
        Some("discover") => json!({
            "topic": "discover",
            "scopes": ["summary", "models", "targets", "tools", "schema"],
            "examples": [
                {"op": "discover", "scope": "summary"},
                {"op": "discover", "scope": "models", "engine": "byok"},
                {"op": "discover", "scope": "models", "provider": "my-provider", "refresh": true},
                {"op": "discover", "scope": "targets"},
                {"op": "discover", "scope": "tools"}
            ]
        }),
        Some("criteria") | Some("wait_for") => json!({
            "topic": "criteria",
            "checks": [
                {"kind": "window_title_eq", "title": "Invoice"},
                {"kind": "window_present", "title": "Dialog", "exists": false},
                {"kind": "ax_value_eq", "window_title": "Invoice", "role": "TextBox", "label": "Total", "value": "42"},
                {"kind": "ax_present", "window_title": "Invoice", "role": "Button", "label": "Submit", "exists": true},
                {"kind": "text_contains", "text": "Confirmed", "window_title": "Invoice"}
            ],
            "wait_for": {
                "check": {"kind": "window_present", "title": "Spinner", "exists": false},
                "timeout_ms": 5000,
                "poll_interval_ms": 250,
                "stable_samples": 2
            }
        }),
        Some("surfaces") => json!({
            "topic": "surfaces",
            "example": {
                "layout": "split",
                "main": "R1",
                "tiles": [
                    {"id": "R1", "ref": "remote:uu:123", "mode": "direct"},
                    {"id": "P1", "ref": "phone:SERIAL", "mode": "observe"}
                ]
            }
        }),
        _ => json!({
            "topic": "index",
            "available_topics": ["contract", "control", "discover", "criteria", "wait_for", "surfaces"],
            "next_example": {"op": "discover", "scope": "schema", "topic": "contract"}
        }),
    }
}

/// Unified read-only discovery for `control({ op: "discover" })` (blueprint §二).
pub(crate) async fn discover(
    config: AppConfig,
    config_path: PathBuf,
    _ipc_endpoint: PathBuf,
    req: DiscoverRequest,
    has_skydive_factory: bool,
) -> Result<DiscoverResponse, OperatorStartError> {
    let store = credential_store_for_config(&config_path);
    let (mut byok_candidates, mut unavailable_reasons) = collect_byok_candidates(&config, &store);
    let sky_ok = skydive_available(&config, has_skydive_factory);
    let sky_model = skydive_default_model(&config);

    // Live model-list refresh (configured BYOK providers only; never ad-hoc URL/key).
    // Supports either a single explicit `provider` or omitted `provider` (concurrent refresh
    // across all valid configured BYOK providers), coalescing only simultaneous in-flight probes
    // with zero artificial cooldown window.
    if req.refresh {
        let target_providers: Vec<String> = if let Some(pid_raw) = req
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some(provider_cfg) = config.providers.get(pid_raw) else {
                return Err(OperatorStartError::new(
                    "provider_not_found",
                    format!("provider '{pid_raw}' is not configured"),
                ));
            };
            if provider_cfg.validate().is_err() {
                return Err(OperatorStartError::new(
                    "provider_invalid",
                    format!("provider '{pid_raw}' configuration is invalid"),
                ));
            }
            vec![pid_raw.to_owned()]
        } else {
            let catalog = Catalog::builtin();
            config
                .providers
                .iter()
                .filter_map(|(pid, cfg)| {
                    if cfg.validate().is_err() {
                        return None;
                    }
                    let route = catalog
                        .resolve_provider(pid, cfg, CapabilityRole::Brain)
                        .ok()?;
                    wire_api_for_protocol(route.protocol)?;
                    Some(pid.clone())
                })
                .collect()
        };

        let catalog = Catalog::builtin();
        let probe_futs = target_providers.into_iter().map(|pid| {
            let provider_cfg = config.providers.get(&pid).cloned();
            let resolved_opt = provider_cfg
                .as_ref()
                .and_then(|cfg| catalog.resolve_provider(&pid, cfg, CapabilityRole::Brain).ok());
            let key = resolved_opt.as_ref().and_then(|r| {
                r.credential.resolve(&store).ok().flatten().map(|(s, _)| {
                    register_redacted_secret(s.expose());
                    s.expose().to_owned()
                })
            });
            let cred_present = resolved_opt
                .as_ref()
                .is_some_and(|r| check_route_credential(r, &store));
            let probe_endpoint = resolved_opt
                .as_ref()
                .map(|r| r.endpoint.as_str().to_owned())
                .or_else(|| provider_cfg.as_ref().and_then(|c| c.endpoint.clone()))
                .unwrap_or_default();
            let kind = provider_cfg
                .as_ref()
                .map(|c| c.kind.clone())
                .unwrap_or_default();
            let local_only = config.local_only;
            async move {
                let res = probe_endpoint_models_coalesced(
                    probe_endpoint,
                    kind,
                    key,
                    local_only,
                )
                .await;
                (pid, resolved_opt, cred_present, res)
            }
        });

        for (pid, resolved_opt, cred_present, probe_res) in
            futures::future::join_all(probe_futs).await
        {
            match probe_res {
                Ok(listed_models) => {
                    for listed in listed_models {
                        let trimmed = listed.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Some(existing) = byok_candidates
                            .iter_mut()
                            .find(|c| c.provider == pid && c.model == trimmed)
                        {
                            existing.status = ModelAvailabilityStatus::Listed;
                            if !existing.sources.iter().any(|s| s == "probed") {
                                existing.sources.push("probed".to_owned());
                            }
                        } else if let Some(ref base_route) = resolved_opt {
                            let mut route = base_route.clone();
                            route.model = Some(trimmed.to_owned());
                            byok_candidates.push(ByokCandidate {
                                provider: pid.clone(),
                                model: trimmed.to_owned(),
                                route,
                                credential_present: cred_present,
                                status: ModelAvailabilityStatus::Listed,
                                sources: vec!["probed".to_owned()],
                            });
                        }
                    }
                }
                Err(err) => {
                    // Keep local options; append sanitized reason without URLs/secrets/upstream bodies.
                    unavailable_reasons.push(sanitize_discover_text(&format!(
                        "refresh_failed:{pid}: {err}"
                    )));
                }
            }
        }
    }

    let default_byok = byok_candidates
        .iter()
        .find(|c| c.sources.iter().any(|s| s == "routing.brain"))
        .or_else(|| byok_candidates.first());
    let byok_available = byok_candidates.iter().any(|c| c.credential_present);
    let engines = vec![
        DiscoverEngineSummary {
            engine: OperatorEngine::Byok,
            available: byok_available,
            default_provider: default_byok.map(|c| c.provider.clone()),
            default_model: default_byok.map(|c| c.model.clone()),
            default_reasoning_effort: default_byok.and_then(|c| c.route.reasoning_effort.clone()),
            model_list_complete: true,
            unavailable_reason: (!byok_available).then(|| {
                if byok_candidates.is_empty() {
                    "no_byok_provider_configured".to_owned()
                } else {
                    "byok_credential_missing".to_owned()
                }
            }),
        },
        DiscoverEngineSummary {
            engine: OperatorEngine::Skydive,
            available: sky_ok,
            default_provider: None,
            default_model: sky_model.clone(),
            default_reasoning_effort: (!config.skydive.reasoning_effort.trim().is_empty())
                .then(|| config.skydive.reasoning_effort.clone()),
            model_list_complete: false,
            unavailable_reason: (!sky_ok).then(|| "skydive_not_configured".to_owned()),
        },
    ];

    // Build target inventory (fast local metadata only; never actuates devices or probes network).
    let mut all_targets = Vec::new();
    let local_byok = engine_permission(&config.tools, "chat", "desktop_input");
    let local_sky = engine_permission(&config.tools, "skydive", "desktop_input");
    let mut local_engines = Vec::new();
    if byok_available && local_byok {
        local_engines.push(OperatorEngine::Byok);
    }
    if sky_ok && local_sky {
        local_engines.push(OperatorEngine::Skydive);
    }
    all_targets.push(DiscoverTargetEntry {
        id: "local:desktop".to_owned(),
        kind: "local_desktop".to_owned(),
        display_name: "Local Desktop".to_owned(),
        supported: true,
        available: true,
        enabled: local_byok || local_sky,
        engines: local_engines,
        verifiable_predicates: vec![
            "window_title_eq".to_owned(),
            "ax_value_eq".to_owned(),
            "window_present".to_owned(),
            "ax_present".to_owned(),
            "text_contains".to_owned(),
        ],
        can_parallel: false,
        can_screenshot: true,
        resource_key: "local".to_owned(),
        observed_at_ms: None,
        blocked_reason: (!(local_byok || local_sky)).then(|| "desktop_input_disabled".to_owned()),
    });

    // Saved wireless phones + configured phone/remote devices (zero actuation).
    let phone_byok = engine_permission(&config.tools, "chat", "android_device");
    let phone_sky = engine_permission(&config.tools, "skydive", "android_device");
    let adb_present = cua_targets::AndroidPhoneAdapter::discover().is_some();
    for (dev_id, dev) in &config.targets.devices {
        match dev.kind {
            deskdive::config::TargetDeviceKind::Android => {
                let mut engs = Vec::new();
                if byok_available && phone_byok {
                    engs.push(OperatorEngine::Byok);
                }
                if sky_ok && phone_sky {
                    engs.push(OperatorEngine::Skydive);
                }
                let serial = dev
                    .serial
                    .as_deref()
                    .or(dev.resource_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(dev_id.as_str());
                let target_id = format!("phone:{serial}");
                all_targets.push(DiscoverTargetEntry {
                    id: target_id.clone(),
                    kind: "phone".to_owned(),
                    display_name: if dev.label.trim().is_empty() {
                        dev_id.clone()
                    } else {
                        sanitize_discover_text(&dev.label)
                    },
                    supported: true,
                    available: adb_present,
                    enabled: phone_byok || phone_sky,
                    engines: engs,
                    verifiable_predicates: vec!["text_contains".to_owned()],
                    can_parallel: true,
                    can_screenshot: true,
                    resource_key: canonical_resource_key_for_ref(&target_id).display_label(),
                    observed_at_ms: None,
                    blocked_reason: if !adb_present {
                        Some("adb_unavailable".to_owned())
                    } else if !(phone_byok || phone_sky) {
                        Some("android_device_disabled".to_owned())
                    } else {
                        None
                    },
                });
            }
            deskdive::config::TargetDeviceKind::Remote
            | deskdive::config::TargetDeviceKind::Isolated => {
                let rem_byok = engine_permission(&config.tools, "chat", "remote_desktop");
                let rem_sky = engine_permission(&config.tools, "skydive", "remote_desktop");
                let mut engs = Vec::new();
                if byok_available && rem_byok {
                    engs.push(OperatorEngine::Byok);
                }
                if sky_ok && rem_sky {
                    engs.push(OperatorEngine::Skydive);
                }
                let raw_id = dev
                    .resource_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(dev_id.as_str());
                let target_id = if raw_id.starts_with("remote:")
                    || raw_id.starts_with("uu:")
                    || raw_id.starts_with("pve:")
                    || raw_id.starts_with("v42:")
                    || raw_id.starts_with("vnc:")
                {
                    raw_id.to_owned()
                } else {
                    format!("remote:{raw_id}")
                };
                all_targets.push(DiscoverTargetEntry {
                    id: target_id.clone(),
                    kind: "remote".to_owned(),
                    display_name: if dev.label.trim().is_empty() {
                        dev_id.clone()
                    } else {
                        sanitize_discover_text(&dev.label)
                    },
                    supported: true,
                    available: true,
                    enabled: rem_byok || rem_sky,
                    engines: engs,
                    verifiable_predicates: vec!["text_contains".to_owned()],
                    can_parallel: true,
                    can_screenshot: true,
                    resource_key: canonical_resource_key_for_ref(&target_id).display_label(),
                    observed_at_ms: None,
                    blocked_reason: (!(rem_byok || rem_sky))
                        .then(|| "remote_desktop_disabled".to_owned()),
                });
            }
        }
    }

    // Software capabilities & tools (strictly separate from device targets!).
    let mut all_tools = Vec::new();
    let ego_byok = engine_permission(&config.tools, "chat", "ego_browser");
    let ego_sky = engine_permission(&config.tools, "skydive", "ego_browser");
    let ego_installed = cua_targets::EgoTargetAdapter::discover().is_some();
    let mut ego_engines = Vec::new();
    if ego_byok {
        ego_engines.push(OperatorEngine::Byok);
    }
    if ego_sky {
        ego_engines.push(OperatorEngine::Skydive);
    }
    all_tools.push(DiscoverToolEntry {
        id: "ego".to_owned(),
        group: "browser".to_owned(),
        display_name: "Ego Browser".to_owned(),
        supported: true,
        available: ego_installed,
        enabled: ego_byok || ego_sky,
        engines: ego_engines,
        blocked_reason: if !ego_installed {
            Some("ego_not_installed".to_owned())
        } else if !(ego_byok || ego_sky) {
            Some("ego_browser_disabled".to_owned())
        } else {
            None
        },
    });

    let mcp_byok = engine_permission(&config.tools, "chat", "mcp_external_tools");
    let mcp_sky = engine_permission(&config.tools, "skydive", "mcp_external_tools");
    for (server_id, entry) in &config.tools.mcp.servers {
        let mut engs = Vec::new();
        if mcp_byok {
            engs.push(OperatorEngine::Byok);
        }
        if mcp_sky {
            engs.push(OperatorEngine::Skydive);
        }
        all_tools.push(DiscoverToolEntry {
            id: format!("mcp:{server_id}"),
            group: "mcp".to_owned(),
            display_name: if entry.name.trim().is_empty() {
                server_id.clone()
            } else {
                sanitize_discover_text(&entry.name)
            },
            supported: true,
            available: entry.enabled,
            enabled: entry.enabled && (mcp_byok || mcp_sky),
            engines: engs,
            blocked_reason: if !entry.enabled {
                Some("mcp_server_disabled".to_owned())
            } else if !(mcp_byok || mcp_sky) {
                Some("mcp_external_tools_disabled".to_owned())
            } else {
                None
            },
        });
    }

    // Configured skills (discovered from local roots; never exposes paths!).
    let skill_set = discover_skill_set(&config, &config_path);
    for meta in skill_set.metadata() {
        all_tools.push(DiscoverToolEntry {
            id: format!("skill:{}", meta.name),
            group: "skills".to_owned(),
            display_name: sanitize_discover_text(&meta.name),
            supported: true,
            available: !meta.disable_model_invocation,
            enabled: !meta.disable_model_invocation,
            engines: vec![OperatorEngine::Byok],
            blocked_reason: meta
                .disable_model_invocation
                .then(|| "skill_model_invocation_disabled".to_owned()),
        });
    }

    // Workspace file/command builtins (BYOK only).
    for (id, name, enabled) in [
        ("files_read", "Workspace Read", config.chat.tools.enable_read_builtins),
        ("files_write", "Workspace Write", config.chat.tools.enable_write_builtins),
        ("shell", "Workspace Shell", config.chat.tools.enable_run_command),
    ] {
        all_tools.push(DiscoverToolEntry {
            id: id.to_owned(),
            group: "workspace".to_owned(),
            display_name: name.to_owned(),
            supported: true,
            available: true,
            enabled,
            engines: vec![OperatorEngine::Byok],
            blocked_reason: (!enabled).then(|| format!("{id}_disabled")),
        });
    }

    let mut base = DiscoverResponse {
        protocol_version: OPERATOR_PROTOCOL_VERSION,
        supported_versions: OPERATOR_SUPPORTED_VERSIONS.to_vec(),
        scope: req.scope,
        engines: Vec::new(),
        target_counts: None,
        tool_groups: Vec::new(),
        models: Vec::new(),
        targets: Vec::new(),
        tools: Vec::new(),
        schema: None,
        model_list_complete: None,
        unavailable_reasons: unavailable_reasons
            .into_iter()
            .map(|r| sanitize_discover_text(&r))
            .collect(),
        next_examples: Vec::new(),
        next_cursor: None,
        has_more: false,
    };

    match req.scope {
        DiscoverScope::Summary => {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for t in &all_targets {
                *counts.entry(t.kind.clone()).or_insert(0) += 1;
            }
            let groups: Vec<String> = all_tools
                .iter()
                .map(|t| t.group.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            base.engines = engines;
            base.target_counts = Some(counts);
            base.tool_groups = groups;
            base.next_examples = vec![
                json!({"op": "discover", "scope": "models", "engine": "byok"}),
                json!({"op": "discover", "scope": "targets"}),
                json!({"op": "discover", "scope": "tools"}),
                json!({"op": "discover", "scope": "schema", "topic": "contract"}),
            ];
        }
        DiscoverScope::Models => {
            let mut model_entries: Vec<DiscoverModelEntry> = Vec::new();
            let want_byok = !matches!(req.engine, Some(OperatorEnginePreference::Skydive));
            let want_sky = !matches!(req.engine, Some(OperatorEnginePreference::Byok))
                && req.provider.is_none();

            if want_byok {
                for c in &byok_candidates {
                    if let Some(ref p) = req.provider
                        && c.provider != p.trim()
                    {
                        continue;
                    }
                    model_entries.push(DiscoverModelEntry {
                        engine: OperatorEngine::Byok,
                        provider: Some(c.provider.clone()),
                        model: sanitize_discover_text(&c.model),
                        status: c.status,
                        credential_present: c.credential_present,
                        supports_vision: c.route.supports_vision(),
                        has_tariff: c.route.tariff.is_some(),
                        default_reasoning_effort: c.route.reasoning_effort.clone(),
                        sources: c.sources.clone(),
                    });
                }
            }
            if want_sky && let Some(ref m) = sky_model {
                model_entries.push(DiscoverModelEntry {
                    engine: OperatorEngine::Skydive,
                    provider: None,
                    model: sanitize_discover_text(m),
                    status: if sky_ok {
                        ModelAvailabilityStatus::CredentialPresent
                    } else {
                        ModelAvailabilityStatus::Configured
                    },
                    credential_present: sky_ok,
                    supports_vision: true,
                    has_tariff: false,
                    default_reasoning_effort: (!config.skydive.reasoning_effort.trim().is_empty())
                        .then(|| config.skydive.reasoning_effort.clone()),
                    sources: vec!["skydive.model".to_owned()],
                });
            }
            let (page, next_cursor, has_more) =
                paginate(model_entries, req.cursor.as_deref(), req.limit);
            base.models = page;
            base.model_list_complete = Some(!want_sky);
            base.next_cursor = next_cursor;
            base.has_more = has_more;
        }
        DiscoverScope::Targets => {
            let filtered: Vec<DiscoverTargetEntry> = all_targets
                .into_iter()
                .filter(|t| {
                    if let Some(ref tf) = req.target
                        && !t.id.eq_ignore_ascii_case(tf.trim())
                    {
                        return false;
                    }
                    match req.engine {
                        Some(OperatorEnginePreference::Byok) => {
                            t.engines.contains(&OperatorEngine::Byok)
                        }
                        Some(OperatorEnginePreference::Skydive) => {
                            t.engines.contains(&OperatorEngine::Skydive)
                        }
                        _ => true,
                    }
                })
                .collect();
            let (page, next_cursor, has_more) =
                paginate(filtered, req.cursor.as_deref(), req.limit);
            base.targets = page;
            base.next_cursor = next_cursor;
            base.has_more = has_more;
        }
        DiscoverScope::Tools => {
            let filtered: Vec<DiscoverToolEntry> = all_tools
                .into_iter()
                .filter(|t| match req.engine {
                    Some(OperatorEnginePreference::Byok) => {
                        t.engines.contains(&OperatorEngine::Byok)
                    }
                    Some(OperatorEnginePreference::Skydive) => {
                        t.engines.contains(&OperatorEngine::Skydive)
                    }
                    _ => true,
                })
                .collect();
            let (page, next_cursor, has_more) =
                paginate(filtered, req.cursor.as_deref(), req.limit);
            base.tools = page;
            base.next_cursor = next_cursor;
            base.has_more = has_more;
        }
        DiscoverScope::Schema => {
            base.schema = Some(schema_for_topic(req.topic.as_deref()));
        }
    }

    Ok(base)
}

/// Resolve the 3-axis Operator selection (engine × provider/model/effort × target/tools)
/// using the exact same rules and per-entry projection as [`discover`] (blueprint §二).
pub(crate) fn resolve_operator_binding(
    config: &AppConfig,
    config_path: &Path,
    contract: &OperatorTaskContract,
    has_skydive_factory: bool,
) -> Result<ResolvedOperatorBinding, OperatorStartError> {
    let store = credential_store_for_config(config_path);
    let (byok_candidates, _) = collect_byok_candidates(config, &store);
    let sky_ok = skydive_available(config, has_skydive_factory);
    let sky_default_model = skydive_default_model(config);

    let req_provider = contract
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_model = contract
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_effort = contract
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let requested = RequestedBinding {
        engine: contract.engine,
        provider: req_provider.map(str::to_owned),
        model: req_model.map(str::to_owned),
        reasoning_effort: req_effort.map(str::to_owned),
        context_mode: contract.context_mode,
    };

    // 1. Hard constraint checks first (never silently drop incompatible axes; note: `skills`
    // on explicit SkyDive/mosaic degrades cleanly with a binding adjustment instead of blocking).
    let must_skydive = contract.engine == OperatorEnginePreference::Skydive
        || contract.surfaces.is_some();
    let hard_must_byok = contract.engine == OperatorEnginePreference::Byok
        || req_provider.is_some()
        || contract.is_pure_tools();
    if must_skydive && hard_must_byok {
        return Err(OperatorStartError::new(
            "incompatible_selection",
            "requested engine/provider/pure-tools constraint conflicts with multi-surface or skydive selection",
        ));
    }
    let must_byok = hard_must_byok || (!must_skydive && !contract.skills.is_empty());

    let cost_cap = contract
        .budget
        .as_ref()
        .and_then(|b| b.max_cost_micro_usd);

    // 2. Resolve (engine, provider, model, source).
    let (chosen_engine, chosen_provider, chosen_model, source) = if must_skydive {
        if !sky_ok {
            return Err(OperatorStartError::new(
                "engine_unavailable",
                "SkyDive engine credentials or gateway are not configured on this daemon",
            ));
        }
        let (model, src) = if let Some(m) = req_model {
            (m.to_owned(), "explicit".to_owned())
        } else if let Some(m) = sky_default_model.clone() {
            (m, "config_default".to_owned())
        } else {
            return Err(OperatorStartError::new(
                "model_route_unconfigured",
                "SkyDive model is not configured on this daemon",
            ));
        };
        (OperatorEngine::Skydive, None, model, src)
    } else if must_byok {
        resolve_byok_choice(config, &byok_candidates, req_provider, req_model, true)?
    } else if let Some(m) = req_model {
        // engine=auto + explicit model without provider: match across BYOK candidates & SkyDive.
        let mut matches: Vec<(OperatorEngine, Option<String>, String)> = Vec::new();
        for c in &byok_candidates {
            if c.model == m {
                matches.push((OperatorEngine::Byok, Some(c.provider.clone()), c.model.clone()));
            }
        }
        if sky_ok && sky_default_model.as_deref() == Some(m) {
            matches.push((OperatorEngine::Skydive, None, m.to_owned()));
        }
        if matches.is_empty() {
            return Err(OperatorStartError::new(
                "model_not_found",
                format!(
                    "model '{m}' did not match any configured BYOK or SkyDive route; specify engine or provider explicitly to try a custom model id"
                ),
            ));
        }
        if matches.len() > 1 {
            let options: Vec<String> = matches
                .iter()
                .map(|(eng, prov, model)| match prov {
                    Some(p) => format!("byok:{p}/{model}"),
                    None => format!("{eng:?}:{model}").to_ascii_lowercase(),
                })
                .collect();
            return Err(OperatorStartError::new(
                "ambiguous_model",
                format!(
                    "model '{m}' matches multiple configured routes ({}); specify provider or engine explicitly",
                    options.join(", ")
                ),
            ));
        }
        let (eng, prov, model) = matches.remove(0);
        (eng, prov, model, "explicit".to_owned())
    } else {
        // engine=auto with no explicit provider/model: filter by budget & capability, then v1 preference.
        let is_non_local_single = !contract.uses_local_desktop() && !contract.is_pure_tools();
        let default_byok = byok_candidates
            .iter()
            .find(|c| c.sources.iter().any(|s| s == "routing.brain"))
            .or_else(|| byok_candidates.first());
        let byok_ready = default_byok.is_some();

        if cost_cap.is_some() {
            // SkyDive has no per-session cost metering; prefer BYOK if available.
            if let Some(c) = default_byok {
                (
                    OperatorEngine::Byok,
                    Some(c.provider.clone()),
                    c.model.clone(),
                    "auto_preference".to_owned(),
                )
            } else {
                return Err(OperatorStartError::new(
                    "budget_unsupported",
                    "No BYOK route with tariff is available to enforce budget.max_cost_micro_usd",
                ));
            }
        } else if is_non_local_single {
            if sky_ok && let Some(m) = sky_default_model.clone() {
                (OperatorEngine::Skydive, None, m, "auto_preference".to_owned())
            } else if let Some(c) = default_byok {
                (
                    OperatorEngine::Byok,
                    Some(c.provider.clone()),
                    c.model.clone(),
                    "auto_preference".to_owned(),
                )
            } else {
                return Err(OperatorStartError::new(
                    "model_route_unconfigured",
                    "No BYOK or SkyDive model route is configured for this target",
                ));
            }
        } else if byok_ready {
            let c = default_byok.expect("checked");
            (
                OperatorEngine::Byok,
                Some(c.provider.clone()),
                c.model.clone(),
                "config_default".to_owned(),
            )
        } else if sky_ok && let Some(m) = sky_default_model.clone() {
            (OperatorEngine::Skydive, None, m, "auto_preference".to_owned())
        } else {
            return Err(OperatorStartError::new(
                "model_route_unconfigured",
                "No BYOK or SkyDive model route is configured on this daemon",
            ));
        }
    };

    // 3. Enforce target/tool capability enablement before launching.
    enforce_target_and_tool_permissions(config, contract, chosen_engine)?;

    // 4. Build concrete engine runtime config + wire-level binding report.
    match chosen_engine {
        OperatorEngine::Byok => {
            let explicit_selection = req_provider.is_some() || req_model.is_some();
            let overridden_app = apply_byok_route_overrides(
                config,
                chosen_provider.as_deref(),
                Some(chosen_model.as_str()),
                req_effort,
                explicit_selection,
            )
            .map_err(|err| {
                let code = err
                    .downcast_ref::<crate::error::CodedError>()
                    .map(|c| c.code)
                    .unwrap_or("config_invalid");
                OperatorStartError::new(code, sanitize_discover_text(&err.to_string()))
            })?;

            let brain_config = BrainConfig::from_app_selected(&overridden_app).map_err(|err| {
                OperatorStartError::new(
                    "model_route_unconfigured",
                    sanitize_discover_text(&err.to_string()),
                )
            })?;
            let Some(route) = brain_config.route() else {
                return Err(OperatorStartError::new(
                    "model_route_unconfigured",
                    "BYOK model route is not configured on this daemon",
                ));
            };

            // Enforce local_only egress policy on the selected route.
            let policy = if config.local_only {
                LocalModePolicy::LocalOnly
            } else {
                route.egress
            };
            check_endpoint_str(policy, route.endpoint.as_str()).map_err(|_| {
                OperatorStartError::new(
                    "local_only_blocked",
                    format!(
                        "selected BYOK provider '{}' endpoint is blocked under local_only mode",
                        route.provider_name
                    ),
                )
            })?;

            // Enforce credential presence for the selected route (redacted, zero secrets).
            if !check_route_credential(route, &store) {
                return Err(OperatorStartError::new(
                    "missing_credential",
                    format!(
                        "missing credential for selected BYOK provider '{}'",
                        route.provider_name
                    ),
                ));
            }

            if cost_cap.is_some() && route.tariff.is_none() {
                return Err(OperatorStartError::new(
                    "budget_unsupported",
                    "Active BYOK route has no tariff configured; cannot enforce budget.max_cost_micro_usd",
                ));
            }

            let wire_api = wire_api_for_protocol(route.protocol).ok_or_else(|| {
                OperatorStartError::new(
                    "incompatible_selection",
                    format!(
                        "provider '{}' protocol is not supported by BYOK engine",
                        route.provider_name
                    ),
                )
            })?;
            let resolved_model = route
                .model
                .clone()
                .unwrap_or_else(|| chosen_model.clone());
            let wire_effort = resolve_zenpi_reasoning_effort(route, wire_api, &resolved_model);
            let mut adjustments = Vec::new();
            if let Some(raw_eff) = req_effort {
                let norm = normalize_reasoning_effort(raw_eff);
                if raw_eff != norm {
                    adjustments.push(format!("reasoning_effort:{raw_eff}->{norm}"));
                }
                if let Some(ref w) = wire_effort
                    && w != &norm
                {
                    adjustments.push(format!("wire_reasoning_effort:{norm}->{w}"));
                }
            }
            if explicit_selection && !config.routing.brain_fallbacks.is_empty() {
                adjustments.push("brain_fallbacks:disabled_for_explicit_selection".to_owned());
            }

            let binding_report = BindingReport {
                requested,
                resolved: ResolvedBinding {
                    engine: OperatorEngine::Byok,
                    provider: Some(route.provider_name.clone()),
                    model: resolved_model.clone(),
                    reasoning_effort: route.reasoning_effort.clone(),
                    source,
                },
                wire: WireBinding {
                    protocol: Some(protocol_wire_label(route.protocol).to_owned()),
                    model: Some(resolved_model),
                    reasoning_effort: wire_effort,
                },
                confirmed: None,
                adjustments,
                context_fidelity: if contract.resume_from.is_some() {
                    ContextFidelity::Summary
                } else {
                    ContextFidelity::None
                },
            };

            Ok(ResolvedOperatorBinding {
                engine: OperatorEngine::Byok,
                byok_config: Some(brain_config),
                skydive_model: None,
                skydive_reasoning_effort: None,
                binding_report,
            })
        }
        OperatorEngine::Skydive => {
            if cost_cap.is_some() {
                return Err(OperatorStartError::new(
                    "budget_unsupported",
                    "SkyDive engine does not provide per-session cost metering for budget.max_cost_micro_usd",
                ));
            }
            let effective_effort_input = req_effort.or_else(|| {
                (!config.skydive.reasoning_effort.trim().is_empty())
                    .then_some(config.skydive.reasoning_effort.as_str())
            });
            let (wire_effort, mut adjustments) = skydive_wire_effort(effective_effort_input);
            if !contract.skills.is_empty() {
                adjustments.push(format!(
                    "skills_ignored_for_skydive:{}",
                    contract.skills.join(",")
                ));
            }
            let binding_report = BindingReport {
                requested,
                resolved: ResolvedBinding {
                    engine: OperatorEngine::Skydive,
                    provider: None,
                    model: chosen_model.clone(),
                    reasoning_effort: wire_effort.clone(),
                    source,
                },
                wire: WireBinding {
                    protocol: Some("skydive_realtime".to_owned()),
                    model: Some(chosen_model.clone()),
                    reasoning_effort: wire_effort.clone(),
                },
                confirmed: None,
                adjustments,
                context_fidelity: if contract.resume_from.is_some() {
                    ContextFidelity::Summary
                } else {
                    ContextFidelity::None
                },
            };
            Ok(ResolvedOperatorBinding {
                engine: OperatorEngine::Skydive,
                byok_config: None,
                skydive_model: Some(chosen_model),
                skydive_reasoning_effort: wire_effort,
                binding_report,
            })
        }
    }
}

fn resolve_byok_choice(
    config: &AppConfig,
    candidates: &[ByokCandidate],
    req_provider: Option<&str>,
    req_model: Option<&str>,
    explicit_engine_or_provider: bool,
) -> Result<(OperatorEngine, Option<String>, String, String), OperatorStartError> {
    if let Some(pid) = req_provider {
        let Some(provider_cfg) = config.providers.get(pid) else {
            return Err(OperatorStartError::new(
                "provider_not_found",
                format!("provider '{pid}' is not configured"),
            ));
        };
        if provider_cfg.validate().is_err() {
            return Err(OperatorStartError::new(
                "provider_invalid",
                format!("provider '{pid}' configuration is invalid"),
            ));
        }
        let model = if let Some(m) = req_model {
            m.to_owned()
        } else if let Some(c) = candidates.iter().find(|c| c.provider == pid) {
            c.model.clone()
        } else if let Some(m) = provider_cfg
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            m.to_owned()
        } else {
            return Err(OperatorStartError::new(
                "model_route_unconfigured",
                format!("provider '{pid}' has no default model configured; specify model explicitly"),
            ));
        };
        return Ok((
            OperatorEngine::Byok,
            Some(pid.to_owned()),
            model,
            "explicit".to_owned(),
        ));
    }

    if let Some(m) = req_model {
        let matched: Vec<&ByokCandidate> = candidates.iter().filter(|c| c.model == m).collect();
        if matched.len() > 1 {
            let names: Vec<String> = matched
                .iter()
                .map(|c| format!("{}/{}", c.provider, c.model))
                .collect();
            return Err(OperatorStartError::new(
                "ambiguous_model",
                format!(
                    "model '{m}' is configured on multiple BYOK providers ({}); specify provider explicitly",
                    names.join(", ")
                ),
            ));
        }
        if let Some(c) = matched.first() {
            return Ok((
                OperatorEngine::Byok,
                Some(c.provider.clone()),
                c.model.clone(),
                "explicit".to_owned(),
            ));
        }
        // Explicit engine=byok with a clear default brain provider allows trying a custom model id.
        if explicit_engine_or_provider {
            let default_pid = config.routing.brain.provider().trim();
            if !default_pid.is_empty() && config.providers.contains_key(default_pid) {
                return Ok((
                    OperatorEngine::Byok,
                    Some(default_pid.to_owned()),
                    m.to_owned(),
                    "explicit_custom_on_default".to_owned(),
                ));
            }
        }
        return Err(OperatorStartError::new(
            "model_not_found",
            format!("model '{m}' was not found on any configured BYOK provider"),
        ));
    }

    let default_byok = candidates
        .iter()
        .find(|c| c.sources.iter().any(|s| s == "routing.brain"))
        .or_else(|| candidates.first());
    let Some(c) = default_byok else {
        return Err(OperatorStartError::new(
            "model_route_unconfigured",
            "BYOK model route is not configured on this daemon",
        ));
    };
    Ok((
        OperatorEngine::Byok,
        Some(c.provider.clone()),
        c.model.clone(),
        "config_default".to_owned(),
    ))
}

fn enforce_target_and_tool_permissions(
    config: &AppConfig,
    contract: &OperatorTaskContract,
    engine: OperatorEngine,
) -> Result<(), OperatorStartError> {
    let engine_key = match engine {
        OperatorEngine::Byok => "chat",
        OperatorEngine::Skydive => "skydive",
    };

    // Check explicit target device permissions.
    if let Some(target) = contract.effective_target_or_default() {
        let lower = target.trim().to_ascii_lowercase();
        if lower.starts_with("phone:") && !engine_permission(&config.tools, engine_key, "android_device") {
            return Err(OperatorStartError::new(
                "capability_disabled",
                format!("android_device is disabled for engine '{engine_key}'"),
            ));
        }
        if (lower.starts_with("remote:")
            || lower.starts_with("uu:")
            || lower.starts_with("pve:")
            || lower.starts_with("v42:")
            || lower.starts_with("vnc:"))
            && !engine_permission(&config.tools, engine_key, "remote_desktop")
        {
            return Err(OperatorStartError::new(
                "capability_disabled",
                format!("remote_desktop is disabled for engine '{engine_key}'"),
            ));
        }
    }

    // Check requested software tools permissions.
    if let Some(tools) = &contract.tools {
        for raw_tool in tools {
            let lower = raw_tool.trim().to_ascii_lowercase();
            if lower == "ego" || lower == "ego_browser" || lower.starts_with("ego:") {
                if !engine_permission(&config.tools, engine_key, "ego_browser") {
                    return Err(OperatorStartError::new(
                        "capability_disabled",
                        format!("ego_browser is disabled for engine '{engine_key}'"),
                    ));
                }
            } else if let Some(server_id) = lower.strip_prefix("mcp:") {
                if !engine_permission(&config.tools, engine_key, "mcp_external_tools") {
                    return Err(OperatorStartError::new(
                        "capability_disabled",
                        format!("mcp_external_tools is disabled for engine '{engine_key}'"),
                    ));
                }
                let server_enabled = config
                    .tools
                    .mcp
                    .servers
                    .get(server_id)
                    .is_some_and(|s| s.enabled);
                if !server_enabled {
                    return Err(OperatorStartError::new(
                        "capability_disabled",
                        format!("requested MCP server '{server_id}' is not configured or disabled"),
                    ));
                }
            } else if (lower == "files_read" || lower == "workspace")
                && !config.chat.tools.enable_read_builtins
            {
                return Err(OperatorStartError::new(
                    "capability_disabled",
                    "files_read workspace capability is disabled",
                ));
            } else if lower == "files_write" && !config.chat.tools.enable_write_builtins {
                return Err(OperatorStartError::new(
                    "capability_disabled",
                    "files_write workspace capability is disabled",
                ));
            } else if lower == "shell" && !config.chat.tools.enable_run_command {
                return Err(OperatorStartError::new(
                    "capability_disabled",
                    "shell workspace capability is disabled",
                ));
            }
        }
    }

    Ok(())
}

/// Coalesce ONLY simultaneous in-flight probes for the exact same endpoint/kind/local_only key,
/// removing the entry as soon as the probe finishes (zero artificial cooldown after completion).
async fn probe_endpoint_models_coalesced(
    endpoint: String,
    kind: String,
    key: Option<String>,
    local_only: bool,
) -> Result<Vec<String>, String> {
    type InFlightMap = std::collections::HashMap<
        String,
        tokio::sync::broadcast::Sender<Result<Vec<String>, String>>,
    >;
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<InFlightMap>> =
        std::sync::OnceLock::new();

    let cache_key = format!("{}|{}|{}", endpoint.trim(), kind.trim(), local_only);
    let map = IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    let existing_rx = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.get(&cache_key) {
            Some(tx.subscribe())
        } else {
            let (tx, _rx) = tokio::sync::broadcast::channel(1);
            guard.insert(cache_key.clone(), tx);
            None
        }
    };

    if let Some(mut rx) = existing_rx {
        return match rx.recv().await {
            Ok(result) => result,
            Err(_) => probe_endpoint_models(&endpoint, &kind, key, local_only)
                .await
                .map_err(|e| e.to_string()),
        };
    }

    let result = probe_endpoint_models(&endpoint, &kind, key, local_only)
        .await
        .map_err(|e| e.to_string());
    let tx = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&cache_key)
    };
    if let Some(tx) = tx {
        let _ = tx.send(result.clone());
    }
    result
}
