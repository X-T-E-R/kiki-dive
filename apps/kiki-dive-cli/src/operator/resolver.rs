//! Unified Operator v2 discovery and 3-axis binding resolver (blueprint §二).
//!
//! Single source of truth shared by `control({ op: "discover" })` and
//! `FormBOperatorRunner::prepare`. Never mutates `deskdive.toml`, never leaks
//! raw URLs, paths, credential refs, environment variable names, or upstream
//! error bodies.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cua_brain::catalog::{CapabilityRole, Catalog, CredentialRef, ResolvedRoute, WireProtocol};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::local_guard::{LocalModePolicy, check_endpoint_str};
use cua_brain::provider_probe::probe_endpoint_models;
use cua_brain::routing::{RoleRoute, normalize_reasoning_effort};
use cua_brain::turn_engine::{
    LoadedSkillSet, SkillLoadError, discover_skills as brain_discover_skills,
    is_protocol_supported, load_selected_skills as brain_load_selected_skills,
    resolve_route_reasoning_effort,
};
use kiki_dive_runtime::config::AppConfig;
use kiki_dive_runtime::daemon::{
    BindingReport, ContextFidelity, DiscoverEngineSummary, DiscoverModelEntry, DiscoverRequest,
    DiscoverResponse, DiscoverScope, DiscoverTargetEntry, DiscoverToolEntry,
    ModelAvailabilityStatus, OPERATOR_PROTOCOL_VERSION, OPERATOR_SUPPORTED_VERSIONS,
    OperatorEngine, OperatorEnginePreference, OperatorResourceKey, OperatorStartError,
    OperatorTaskContract, RequestedBinding, ResolvedBinding, WireBinding, canonical_resource_key_for_ref,
};
use serde_json::json;

use crate::brain_run::BrainConfig;
use crate::cli_entry::apply_byok_route_overrides;
use crate::operator::skydive_available;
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

/// Normalize free-form diagnostic or display strings returned through `discover`
/// without mechanical regex or URL/path token mangling.
pub(crate) fn sanitize_discover_text(raw: &str) -> String {
    raw.trim().to_owned()
}

use divekit_devices::is_default_phone_display_name;

fn credential_store_for_config(config_path: &Path) -> EnvAndFileKeyStore {
    let root = config_path
        .parent()
        .map(PathBuf::from)
        .or_else(kiki_dive_runtime::config::default_config_dir)
        .unwrap_or_else(std::env::temp_dir);
    EnvAndFileKeyStore::new(root.join("env"))
        .with_read_fallback(kiki_dive_runtime::config::legacy_env_fallback_path(&root))
}

fn skill_roots_for_config(config: &AppConfig, config_path: &Path) -> (PathBuf, PathBuf) {
    let config_dir = config_path
        .parent()
        .map(PathBuf::from)
        .or_else(kiki_dive_runtime::config::default_config_dir)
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
pub(crate) fn discover_skill_set(config: &AppConfig, config_path: &Path) -> LoadedSkillSet {
    let (user_root, project_root) = skill_roots_for_config(config, config_path);
    brain_discover_skills(&user_root, &project_root)
}

/// Load ONLY the explicitly requested skills into a scoped `LoadedSkillSet` plus their rendered bodies.
/// Fails with `skill_not_found` if any requested skill name does not exist in configured roots.
pub(crate) fn load_selected_skills(
    config: &AppConfig,
    config_path: &Path,
    requested: &[String],
) -> Result<(Option<LoadedSkillSet>, Vec<(String, String)>), OperatorStartError> {
    let (user_root, project_root) = skill_roots_for_config(config, config_path);
    brain_load_selected_skills(&user_root, &project_root, requested).map_err(|err| match err {
        SkillLoadError::NotFound(_) => OperatorStartError::new("skill_not_found", err.to_string()),
        SkillLoadError::Unavailable(msg) => {
            OperatorStartError::new("skill_unavailable", sanitize_discover_text(&msg))
        }
    })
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

pub(crate) fn protocol_wire_label(protocol: WireProtocol) -> &'static str {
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
            Ok(Some(_)) | Ok(None) => true,
            Err(_) => false,
        },
    }
}

/// Collect BYOK candidates per-entry so one broken unrelated provider never drops healthy ones.
fn collect_byok_candidates(
    config: &AppConfig,
    store: &EnvAndFileKeyStore,
) -> (Vec<ByokCandidate>, Vec<String>) {
    if !cua_brain::turn_engine::turn_engine_available() {
        return (Vec::new(), vec!["EngineUnavailable".into()]);
    }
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
        // Only protocols executable by the BYOK turn engine count as BYOK Brain routes.
        if !is_protocol_supported(route.protocol) {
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
            "schema": kiki_dive_runtime::daemon::operator_task_contract_schema(),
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
            "schema": kiki_dive_runtime::daemon::operator_control_tool_schema(),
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
#[allow(dead_code)]
pub(crate) async fn discover(
    config: AppConfig,
    config_path: PathBuf,
    ipc_endpoint: PathBuf,
    req: DiscoverRequest,
    has_skydive_factory: bool,
) -> Result<DiscoverResponse, OperatorStartError> {
    discover_with_runtime(
        config,
        config_path,
        ipc_endpoint,
        req,
        has_skydive_factory,
        None,
        None,
    )
    .await
}

/// Unified read-only discovery with optional live [`divekit_devices::DeviceRuntime`] and
/// remote provider bus override so `phone:<serial>` and remote targets are exposed in
/// both `scope = "targets"` and `scope = "summary"` (`target_counts`).
pub(crate) async fn discover_with_runtime(
    config: AppConfig,
    config_path: PathBuf,
    _ipc_endpoint: PathBuf,
    req: DiscoverRequest,
    has_skydive_factory: bool,
    device_runtime: Option<Arc<divekit_devices::DeviceRuntime>>,
    remote_bus_dir_override: Option<PathBuf>,
) -> Result<DiscoverResponse, OperatorStartError> {
    let store = credential_store_for_config(&config_path);
    let (mut byok_candidates, mut unavailable_reasons) = collect_byok_candidates(&config, &store);
    let sky_ok = skydive_available(&config, has_skydive_factory);
    let sky_model = skydive_default_model(&config);

    // Live model-list refresh (configured BYOK providers only; never ad-hoc URL/key).
    // Supports either a single explicit `provider` or omitted `provider` (concurrent refresh
    // across all valid configured BYOK providers), coalescing only simultaneous in-flight probes
    // with zero artificial cooldown window.
    if req.refresh && cua_brain::turn_engine::turn_engine_available() {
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
                    if !is_protocol_supported(route.protocol) {
                        return None;
                    }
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
                r.credential
                    .resolve(&store)
                    .ok()
                    .flatten()
                    .map(|(s, _)| s.expose().to_owned())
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
            let config_scope = config_path.to_string_lossy().into_owned();
            async move {
                let res = probe_endpoint_models_coalesced(
                    config_scope,
                    pid.clone(),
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
                if !cua_brain::turn_engine::turn_engine_available() {
                    "EngineUnavailable".to_owned()
                } else if byok_candidates.is_empty() {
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
    let rem_byok = engine_permission(&config.tools, "chat", "remote_desktop");
    let rem_sky = engine_permission(&config.tools, "skydive", "remote_desktop");
    let adb_present = divekit_devices_android::adb::AndroidAdbClient::discover(
        &divekit_devices_android::adb::AdbDiscoveryOptions::default(),
    )
    .is_some();

    let mut target_index: BTreeMap<String, usize> = BTreeMap::new();
    target_index.insert("local:desktop".to_owned(), 0);

    let phone_engines = || {
        let mut engs = Vec::new();
        if byok_available && phone_byok {
            engs.push(OperatorEngine::Byok);
        }
        if sky_ok && phone_sky {
            engs.push(OperatorEngine::Skydive);
        }
        engs
    };
    let remote_engines = || {
        let mut engs = Vec::new();
        if byok_available && rem_byok {
            engs.push(OperatorEngine::Byok);
        }
        if sky_ok && rem_sky {
            engs.push(OperatorEngine::Skydive);
        }
        engs
    };

    for (dev_id, dev) in &config.targets.devices {
        match dev.kind {
            kiki_dive_runtime::config::TargetDeviceKind::Android => {
                let serial = dev
                    .serial
                    .as_deref()
                    .or(dev.resource_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(dev_id.as_str());
                let target_id = format!("phone:{serial}");
                let norm_key = target_id.to_ascii_lowercase();
                if target_index.contains_key(&norm_key) {
                    continue;
                }
                let idx = all_targets.len();
                all_targets.push(DiscoverTargetEntry {
                    id: target_id.clone(),
                    kind: "phone".to_owned(),
                    display_name: if dev.label.trim().is_empty() {
                        dev_id.clone()
                    } else {
                        sanitize_discover_text(&dev.label)
                    },
                    supported: true,
                    available: false,
                    enabled: phone_byok || phone_sky,
                    engines: phone_engines(),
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
                        Some("phone_offline".to_owned())
                    },
                });
                target_index.insert(norm_key, idx);
            }
            kiki_dive_runtime::config::TargetDeviceKind::Remote
            | kiki_dive_runtime::config::TargetDeviceKind::Isolated => {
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
                let norm_key = target_id
                    .strip_prefix("remote:")
                    .unwrap_or(&target_id)
                    .to_ascii_lowercase();
                if target_index.contains_key(&norm_key) {
                    continue;
                }
                let idx = all_targets.len();
                all_targets.push(DiscoverTargetEntry {
                    id: target_id.clone(),
                    kind: "remote".to_owned(),
                    display_name: if dev.label.trim().is_empty() {
                        dev_id.clone()
                    } else {
                        sanitize_discover_text(&dev.label)
                    },
                    supported: true,
                    available: false,
                    enabled: rem_byok || rem_sky,
                    engines: remote_engines(),
                    verifiable_predicates: vec!["text_contains".to_owned()],
                    can_parallel: true,
                    can_screenshot: true,
                    resource_key: canonical_resource_key_for_ref(&target_id).display_label(),
                    observed_at_ms: None,
                    blocked_reason: if !(rem_byok || rem_sky) {
                        Some("remote_desktop_disabled".to_owned())
                    } else {
                        Some("remote_target_offline".to_owned())
                    },
                });
                target_index.insert(norm_key, idx);
            }
        }
    }

    // Merge live online targets from the resident DeviceRuntime (preferred) or bounded
    // direct Android ADB + kiki.cua.provider.v1 enumeration so `phone:<serial>` and
    // remote targets stay consistent between discovery and execution layers.
    let need_live_targets = matches!(req.scope, DiscoverScope::Summary | DiscoverScope::Targets);
    if need_live_targets {
        let now_ms = divekit_devices::now_unix_ms();
        let mut merge_live_target = |is_phone: bool, target_id: String, label: String| {
            let norm_key = if is_phone {
                target_id.to_ascii_lowercase()
            } else {
                target_id
                    .strip_prefix("remote:")
                    .unwrap_or(&target_id)
                    .to_ascii_lowercase()
            };
            if let Some(&idx) = target_index.get(&norm_key) {
                let entry = &mut all_targets[idx];
                entry.available = true;
                entry.observed_at_ms = Some(now_ms);
                if is_phone {
                    let sanitized_label = sanitize_discover_text(&label);
                    if !sanitized_label.trim().is_empty()
                        && is_default_phone_display_name(&entry.display_name, &target_id)
                        && !is_default_phone_display_name(&sanitized_label, &target_id)
                    {
                        entry.display_name = sanitized_label;
                    }
                }
                if is_phone
                    && matches!(
                        entry.blocked_reason.as_deref(),
                        Some("adb_unavailable" | "phone_offline")
                    )
                {
                    entry.blocked_reason =
                        (!(phone_byok || phone_sky)).then(|| "android_device_disabled".to_owned());
                } else if !is_phone
                    && entry.blocked_reason.as_deref() == Some("remote_target_offline")
                {
                    entry.blocked_reason =
                        (!(rem_byok || rem_sky)).then(|| "remote_desktop_disabled".to_owned());
                }
                return;
            }
            let idx = all_targets.len();
            let (kind, enabled, engines, blocked_reason) = if is_phone {
                (
                    "phone",
                    phone_byok || phone_sky,
                    phone_engines(),
                    (!(phone_byok || phone_sky)).then(|| "android_device_disabled".to_owned()),
                )
            } else {
                (
                    "remote",
                    rem_byok || rem_sky,
                    remote_engines(),
                    (!(rem_byok || rem_sky)).then(|| "remote_desktop_disabled".to_owned()),
                )
            };
            all_targets.push(DiscoverTargetEntry {
                id: target_id.clone(),
                kind: kind.to_owned(),
                display_name: sanitize_discover_text(&label),
                supported: true,
                available: true,
                enabled,
                engines,
                verifiable_predicates: vec!["text_contains".to_owned()],
                can_parallel: true,
                can_screenshot: true,
                resource_key: canonical_resource_key_for_ref(&target_id).display_label(),
                observed_at_ms: Some(now_ms),
                blocked_reason,
            });
            target_index.insert(norm_key, idx);
        };

        if let Some(rt) = device_runtime.as_ref() {
            // Hot summary/targets reads directly from the live DeviceRuntime snapshot
            // without blocking on serial ADB + bus probes; only explicit `refresh: true`
            // triggers an active adapter refresh.
            if req.refresh {
                let refresh_cancel = tokio_util::sync::CancellationToken::new();
                match tokio::time::timeout(
                    crate::cua_cli::ANDROID_DISCOVERY_TIMEOUT,
                    rt.refresh_adapter("android-phone", refresh_cancel.clone()),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "explicit android-phone refresh failed during discover");
                    }
                    Err(_) => {
                        rt.note_adapter_refresh_error(
                            "android-phone",
                            format!(
                                "android-phone discovery timed out after {}ms",
                                crate::cua_cli::ANDROID_DISCOVERY_TIMEOUT.as_millis()
                            ),
                        );
                    }
                }
                refresh_cancel.cancel();
            }

            let snap = rt.snapshot(&divekit_devices::CatalogScope::default());
            for (adapter_id, err_msg) in &snap.adapter_errors {
                let reason = format!("{adapter_id}: {err_msg}");
                if !unavailable_reasons.contains(&reason) {
                    unavailable_reasons.push(reason);
                }
            }
            for rec in snap.records {
                let is_online = rec.presence == divekit_devices::TargetPresence::Online
                    || rec.connection.phase == divekit_devices::ConnectionPhase::Ready;
                if !is_online {
                    continue;
                }
                match rec.kind {
                    divekit_devices::DeviceKind::AndroidPhone => {
                        let label = if rec.label.trim().is_empty() {
                            rec.key.clone()
                        } else {
                            rec.label
                        };
                        merge_live_target(true, rec.key, label);
                    }
                    divekit_devices::DeviceKind::UuRemote
                    | divekit_devices::DeviceKind::PveVm
                    | divekit_devices::DeviceKind::VncDesktop
                    | divekit_devices::DeviceKind::V42Desktop => {
                        let label = if rec.label.trim().is_empty() {
                            rec.key.clone()
                        } else {
                            rec.label
                        };
                        merge_live_target(false, rec.key, label);
                    }
                    divekit_devices::DeviceKind::LocalDisplay
                    | divekit_devices::DeviceKind::LocalWindow => {}
                }
            }
        } else {
            match crate::cua_cli::discover_online_android_phones_checked(
                crate::cua_cli::ANDROID_DISCOVERY_TIMEOUT,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            {
                Ok(phones) => {
                    for phone in phones {
                        let label = crate::cua_cli::format_android_phone_label(&phone);
                        merge_live_target(true, phone.target_key, label);
                    }
                }
                Err(reason) => {
                    unavailable_reasons.push(reason);
                }
            }
        }

        // Only scan the legacy kiki.cua.provider.v1 HTTP bus when explicitly refreshing,
        // when no live DeviceRuntime snapshot is mounted, or when an explicit bus dir override
        // is supplied. Probe providers concurrently rather than serially.
        if req.refresh || device_runtime.is_none() || remote_bus_dir_override.is_some() {
            let bus_cancel = tokio_util::sync::CancellationToken::new();
            let bus_clients = if let Some(bus_dir) = remote_bus_dir_override.as_deref() {
                cua_targets::discover_healthy_providers(
                    bus_dir,
                    Duration::from_millis(cua_targets::DEFAULT_BUS_HEALTH_TIMEOUT_MS),
                    bus_cancel.clone(),
                )
                .await
            } else {
                cua_targets::discover_default_healthy_providers(
                    Duration::from_millis(cua_targets::DEFAULT_BUS_HEALTH_TIMEOUT_MS),
                    bus_cancel.clone(),
                )
                .await
            };
            let list_futs = bus_clients.into_iter().map(|client| {
                let c = bus_cancel.clone();
                async move { client.list_targets(c).await }
            });
            for res in futures::future::join_all(list_futs).await {
                if let Ok(records) = res {
                    for rec in records {
                        if rec.online {
                            let label = if rec.label.trim().is_empty() {
                                rec.id.clone()
                            } else {
                                rec.label
                            };
                            merge_live_target(false, rec.id, label);
                        }
                    }
                }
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

    if !cua_brain::turn_engine::turn_engine_available() {
        for tool in &mut all_tools {
            tool.engines.retain(|e| *e != OperatorEngine::Byok);
            if tool.engines.is_empty() {
                tool.available = false;
                tool.blocked_reason.get_or_insert_with(|| "EngineUnavailable".into());
            }
        }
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
    contract.check_browser_owner(false)
        .map_err(|err| OperatorStartError::new(err.code, err.detail))?;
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
    if must_byok && !cua_brain::turn_engine::turn_engine_available() {
        return Err(OperatorStartError::new("engine_unavailable", "EngineUnavailable: no BYOK turn engine is compiled into this daemon"));
    }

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

            if !is_protocol_supported(route.protocol) {
                return Err(OperatorStartError::new(
                    "incompatible_selection",
                    format!(
                        "provider '{}' protocol is not supported by BYOK engine",
                        route.provider_name
                    ),
                ));
            }
            let resolved_model = route
                .model
                .clone()
                .unwrap_or_else(|| chosen_model.clone());
            let wire_effort = resolve_route_reasoning_effort(route, &resolved_model);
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

            // R4-09: `wire` reflects parameters actually emitted on the wire, so leave it
            // empty during `prepare` and populate only when the engine dispatches a real request.
            let binding_report = BindingReport {
                requested,
                resolved: ResolvedBinding {
                    engine: OperatorEngine::Byok,
                    provider: Some(route.provider_name.clone()),
                    model: resolved_model,
                    reasoning_effort: route.reasoning_effort.clone(),
                    source,
                },
                wire: WireBinding::default(),
                confirmed: None,
                adjustments,
                context_fidelity: ContextFidelity::None,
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
            // R4-09: `wire` reflects parameters actually emitted on the wire, so leave it
            // empty during `prepare` and populate only when SkyDive connects/sends signaling.
            let binding_report = BindingReport {
                requested,
                resolved: ResolvedBinding {
                    engine: OperatorEngine::Skydive,
                    provider: None,
                    model: chosen_model.clone(),
                    reasoning_effort: wire_effort.clone(),
                    source,
                },
                wire: WireBinding::default(),
                confirmed: None,
                adjustments,
                context_fidelity: ContextFidelity::None,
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
            if OperatorResourceKey::for_browser_tool(raw_tool).is_some() {
                if !engine_permission(&config.tools, engine_key, "ego_browser") {
                    return Err(OperatorStartError::new(
                        "capability_disabled",
                        format!("ego_browser is disabled for engine '{engine_key}'"),
                    ));
                }
                continue;
            }
            let lower = raw_tool.trim().to_ascii_lowercase();
            if let Some(server_id) = lower.strip_prefix("mcp:") {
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

/// Coalesce ONLY simultaneous in-flight probes for the exact same
/// `(config_scope, provider_id, endpoint, kind, local_only, credential_hash)` key (R4-19),
/// removing the entry as soon as the probe finishes (zero artificial cooldown after completion).
/// Credentials are hashed in-memory with `xxh3_64` and never written into logs or errors.
async fn probe_endpoint_models_coalesced(
    config_scope: String,
    provider_id: String,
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

    let key_hash = key
        .as_deref()
        .map(|k| format!("{:016x}", xxhash_rust::xxh3::xxh3_64(k.as_bytes())))
        .unwrap_or_else(|| "nokey".to_owned());
    let cache_key = format!(
        "{}|{}|{}|{}|{}|{}",
        config_scope.trim(),
        provider_id.trim(),
        endpoint.trim(),
        kind.trim(),
        local_only,
        key_hash
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use divekit_devices::{
        ActionStep, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
        CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
        DeviceAdapter, DeviceError, DeviceKind, FrameTransform, ObserveOptions, TargetGeometry,
        TargetOrigin, TargetPresence, TargetRecord, WriteFence,
        canonical_domains_for_target, now_unix_ms,
    };
    use tokio_util::sync::CancellationToken;

    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockOnlineAndroidAdapter {
        discover_calls: Arc<AtomicUsize>,
        fail_reason: Arc<std::sync::Mutex<Option<String>>>,
    }

    impl MockOnlineAndroidAdapter {
        fn new() -> Self {
            Self {
                discover_calls: Arc::new(AtomicUsize::new(0)),
                fail_reason: Arc::new(std::sync::Mutex::new(None)),
            }
        }
    }

    impl DeviceAdapter for MockOnlineAndroidAdapter {
        fn adapter_id(&self) -> &'static str {
            "android-phone"
        }

        fn owns_target(&self, target_key: &str) -> bool {
            target_key.starts_with("phone:")
        }

        fn discover_targets(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            let calls = Arc::clone(&self.discover_calls);
            let fail = self.fail_reason.lock().unwrap().clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if let Some(msg) = fail {
                    return Err(DeviceError::AdapterFailure { message: msg });
                }
                Ok(vec![TargetRecord {
                    key: "phone:demo_phone_01".to_owned(),
                    aliases: vec!["demo_phone_01".to_owned()],
                    kind: DeviceKind::AndroidPhone,
                    label: "Pixel_9 (demo_phone_01)".to_owned(),
                    origin: TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: TargetPresence::Online,
                    connection: ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("demo_phone_01".to_owned()),
                        transport: Some("usb".to_owned()),
                        reason: None,
                    },
                    caps: CapabilityState {
                        supported: vec!["observe".to_owned(), "act".to_owned()],
                        usable: vec!["observe".to_owned(), "act".to_owned()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: None,
                    input_domains: canonical_domains_for_target("phone:demo_phone_01"),
                    control: ControlState::default(),
                    revision: 1,
                }])
            })
        }

        fn connect(
            &self,
            target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            let key = target_key.to_owned();
            Box::pin(async move {
                Err(DeviceError::UnsupportedCapability {
                    capability: format!("connect:{key}"),
                })
            })
        }

        fn disconnect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }

        fn observe(
            &self,
            target_key: &str,
            _options: &ObserveOptions,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            let key = target_key.to_owned();
            Box::pin(async move {
                Err(DeviceError::UnsupportedCapability {
                    capability: format!("observe:{key}"),
                })
            })
        }

        fn execute_steps(
            &self,
            _target_key: &str,
            _geometry: &TargetGeometry,
            _observation_id: u64,
            _frame_transform: Option<&FrameTransform>,
            _write_fence: Option<&WriteFence>,
            _coordinate_mode: CoordinateMode,
            _steps: &[ActionStep],
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async {
                AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "unsupported".to_owned(),
                    error_message: "execute_steps unsupported in mock".to_owned(),
                }
            })
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn operator_discovery_distinguishes_byok_turn_engine_from_protocol_v2() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_toml_str(r#"
            version = 1
            local_only = true
            [providers.local]
            kind = "openai-compat"
            model = "gpt-4o"
            endpoint = "http://127.0.0.1:9999/v1"
            [routing]
            brain = "local"
        "#).unwrap();
        let summary = discover_with_runtime(
            cfg, dir.path().join("config.toml"), dir.path().join("test.ipc"),
            DiscoverRequest {
                scope: DiscoverScope::Summary,
                topic: None, engine: None, provider: None, target: None,
                refresh: false, cursor: None, limit: None,
            },
            false, Some(divekit_devices::DeviceRuntime::new_in_memory()),
            Some(dir.path().to_path_buf()),
        ).await.unwrap();
        assert!(summary.supported_versions.contains(&2));
        let byok = summary.engines.iter().find(|e| e.engine == OperatorEngine::Byok).unwrap();
        if cfg!(feature = "engine-zenpi") {
            assert_eq!(byok.default_model.as_deref(), Some("gpt-4o"));
        } else {
            assert!(!byok.available);
            assert_eq!(byok.unavailable_reason.as_deref(), Some("EngineUnavailable"));
            assert!(byok.default_model.is_none());
        }
    }

    #[tokio::test]
    async fn discover_with_device_runtime_surfaces_online_android_phone_and_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = divekit_devices::DeviceRuntime::new_in_memory();
        let adapter = Arc::new(MockOnlineAndroidAdapter::new());
        let discover_calls = Arc::clone(&adapter.discover_calls);
        let fail_reason = Arc::clone(&adapter.fail_reason);
        rt.register_adapter(adapter);

        // Seed the live snapshot through real adapter discovery (mirrors startup refresh),
        // then verify hot `refresh: false` reads return the online phone and counts WITHOUT
        // re-running adapter enumeration.
        rt.refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("seed android snapshot");
        assert_eq!(discover_calls.load(Ordering::SeqCst), 1);

        let mut cfg = AppConfig::default();
        cfg.tools
            .permissions
            .entry("skydive".to_owned())
            .or_default()
            .insert("android_device".to_owned(), true);

        let cfg_path = dir.path().join("deskdive.toml");
        let ipc_path = dir.path().join("test.ipc");
        let targets_resp = discover_with_runtime(
            cfg.clone(),
            cfg_path.clone(),
            ipc_path.clone(),
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: false,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover targets");

        let phone_entry = targets_resp
            .targets
            .iter()
            .find(|t| t.id == "phone:demo_phone_01")
            .expect("operator discover --scope targets must surface online phone:demo_phone_01");
        assert_eq!(phone_entry.kind, "phone");
        assert!(phone_entry.available);
        assert!(phone_entry.enabled);
        assert_eq!(phone_entry.display_name, "Pixel_9 (demo_phone_01)");
        assert_eq!(
            discover_calls.load(Ordering::SeqCst),
            1,
            "hot refresh=false targets discover must read snapshot without re-enumerating ADB"
        );

        let summary_resp = discover_with_runtime(
            cfg.clone(),
            cfg_path.clone(),
            ipc_path.clone(),
            DiscoverRequest {
                scope: DiscoverScope::Summary,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: false,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover summary");
        assert_eq!(
            summary_resp
                .target_counts
                .as_ref()
                .and_then(|m| m.get("phone"))
                .copied(),
            Some(1),
            "operator discover --scope summary must include online phone in target_counts"
        );
        assert_eq!(
            discover_calls.load(Ordering::SeqCst),
            1,
            "hot refresh=false summary discover must read snapshot without re-enumerating ADB"
        );

        // UX-06: When an explicit refresh fails, keep the last valid phone snapshot while
        // surfacing the real adapter diagnostic in unavailable_reasons (and clear on recovery).
        *fail_reason.lock().unwrap() = Some("adb daemon offline: exit status 1".to_owned());
        let failed_refresh = discover_with_runtime(
            cfg.clone(),
            cfg_path.clone(),
            ipc_path.clone(),
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: true,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover targets after failed refresh");
        assert_eq!(discover_calls.load(Ordering::SeqCst), 2);
        assert!(
            failed_refresh.targets.iter().any(|t| t.id == "phone:demo_phone_01"),
            "failed refresh must preserve last valid phone record"
        );
        assert!(
            failed_refresh
                .unavailable_reasons
                .iter()
                .any(|r| r.contains("android-phone") && r.contains("adb daemon offline")),
            "failed refresh must surface real adapter error in unavailable_reasons, got: {:?}",
            failed_refresh.unavailable_reasons
        );

        // Subsequent hot read still carries the recorded refresh failure without re-polling.
        let stale_hot = discover_with_runtime(
            cfg.clone(),
            cfg_path.clone(),
            ipc_path.clone(),
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: false,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("hot read while stale");
        assert_eq!(discover_calls.load(Ordering::SeqCst), 2);
        assert!(
            stale_hot
                .unavailable_reasons
                .iter()
                .any(|r| r.contains("adb daemon offline"))
        );

        // Recovery clears the adapter error cleanly.
        *fail_reason.lock().unwrap() = None;
        let recovered = discover_with_runtime(
            cfg,
            cfg_path,
            ipc_path,
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: true,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover after recovery");
        assert_eq!(discover_calls.load(Ordering::SeqCst), 3);
        assert!(
            !recovered
                .unavailable_reasons
                .iter()
                .any(|r| r.contains("adb daemon offline")),
            "recovered refresh must clear stale adapter error, got: {:?}",
            recovered.unavailable_reasons
        );
    }

    #[tokio::test]
    async fn discover_does_not_fake_available_for_offline_saved_remote_and_marks_live_remote_available() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = divekit_devices::DeviceRuntime::new_in_memory();

        struct MockOnlineRemoteAdapter;
        impl DeviceAdapter for MockOnlineRemoteAdapter {
            fn adapter_id(&self) -> &'static str {
                "mock-remote"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key.starts_with("pve:") || target_key.starts_with("vnc:")
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                Box::pin(async {
                    Ok(vec![TargetRecord {
                        key: "pve:lab:101".to_owned(),
                        aliases: Vec::new(),
                        kind: DeviceKind::PveVm,
                        label: "PVE Lab 101".to_owned(),
                        origin: TargetOrigin::Discovered,
                        saved: true,
                        endpoints: Vec::new(),
                        presence: TargetPresence::Online,
                        connection: ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some("pve:lab:101".to_owned()),
                            transport: Some("rfb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".to_owned(), "act".to_owned()],
                            usable: vec!["observe".to_owned(), "act".to_owned()],
                            blocked_by: BTreeMap::new(),
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: canonical_domains_for_target("pve:lab:101"),
                        control: ControlState::default(),
                        revision: 1,
                    }])
                })
            }

            fn connect(
                &self,
                target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("connect:{key}"),
                    })
                })
            }

            fn disconnect(
                &self,
                _target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                target_key: &str,
                _options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("observe:{key}"),
                    })
                })
            }

            fn execute_steps(
                &self,
                _target_key: &str,
                _geometry: &TargetGeometry,
                _observation_id: u64,
                _frame_transform: Option<&FrameTransform>,
                _write_fence: Option<&WriteFence>,
                _coordinate_mode: CoordinateMode,
                _steps: &[ActionStep],
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                Box::pin(async {
                    AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: "unsupported".to_owned(),
                        error_message: "mock".to_owned(),
                    }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        rt.register_adapter(Arc::new(MockOnlineRemoteAdapter));
        let _ = rt
            .refresh_adapter("mock-remote", CancellationToken::new())
            .await;

        let mut cfg = AppConfig::default();
        cfg.tools
            .permissions
            .entry("skydive".to_owned())
            .or_default()
            .insert("remote_desktop".to_owned(), true);
        cfg.targets.devices.insert(
            "missing_vnc".to_owned(),
            kiki_dive_runtime::config::TargetDeviceConfig {
                kind: kiki_dive_runtime::config::TargetDeviceKind::Remote,
                label: "Missing VNC".to_owned(),
                serial: None,
                provider: None,
                resource_id: Some("vnc:missing.invalid:49001".to_owned()),
                credential_ref: None,
            },
        );
        cfg.targets.devices.insert(
            "live_pve".to_owned(),
            kiki_dive_runtime::config::TargetDeviceConfig {
                kind: kiki_dive_runtime::config::TargetDeviceKind::Remote,
                label: "PVE Lab 101".to_owned(),
                serial: None,
                provider: None,
                resource_id: Some("pve:lab:101".to_owned()),
                credential_ref: None,
            },
        );

        let cfg_path = dir.path().join("deskdive.toml");
        let ipc_path = dir.path().join("test.ipc");
        let resp = discover_with_runtime(
            cfg,
            cfg_path,
            ipc_path,
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: false,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover targets");

        let missing = resp
            .targets
            .iter()
            .find(|t| t.id == "vnc:missing.invalid:49001")
            .expect("saved fictional VNC target should be listed");
        assert!(
            !missing.available,
            "A2: offline/fictional saved VNC target must NOT be fabricated as available=true"
        );
        assert_eq!(
            missing.blocked_reason.as_deref(),
            Some("remote_target_offline")
        );

        let live = resp
            .targets
            .iter()
            .find(|t| t.id == "pve:lab:101")
            .expect("live PVE target should be listed");
        assert!(
            live.available,
            "live online PVE target from DeviceRuntime must be marked available=true"
        );
        assert_eq!(live.blocked_reason, None);
    }

    #[test]
    fn sanitize_discover_text_preserves_full_urls_and_paths_without_redaction() {
        let raw = "  https://api.example.test/v1/realtime/sd?token=abc123 failed at C:\\Users\\dev\\kiki-dive.exe  ";
        assert_eq!(
            sanitize_discover_text(raw),
            "https://api.example.test/v1/realtime/sd?token=abc123 failed at C:\\Users\\dev\\kiki-dive.exe"
        );
    }

    #[tokio::test]
    async fn discover_upgrades_default_phone_display_name_and_preserves_custom_nickname() {
        use divekit_devices::DeviceStore as _;
        let dir = tempfile::tempdir().expect("tempdir");

        struct MockMultiPhoneAdapter;
        impl DeviceAdapter for MockMultiPhoneAdapter {
            fn adapter_id(&self) -> &'static str {
                "android-phone"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key.starts_with("phone:")
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                Box::pin(async {
                    let make = |serial: &str, label: &str| TargetRecord {
                        key: format!("phone:{serial}"),
                        aliases: vec![serial.to_owned()],
                        kind: DeviceKind::AndroidPhone,
                        label: label.to_owned(),
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: TargetPresence::Online,
                        connection: ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some(serial.to_owned()),
                            transport: Some("usb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".to_owned(), "act".to_owned()],
                            usable: vec!["observe".to_owned(), "act".to_owned()],
                            blocked_by: BTreeMap::new(),
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: canonical_domains_for_target(&format!("phone:{serial}")),
                        control: ControlState::default(),
                        revision: 1,
                    };
                    Ok(vec![
                        make("demo_phone_01", "ModelX_Pro"),
                        make("demo_phone_02", "ModelY_Ultra"),
                        make("demo_phone_03", "ModelZ_Lite"),
                        make("demo_phone_04", "phone:demo_phone_04"),
                    ])
                })
            }

            fn connect(
                &self,
                target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("connect:{key}"),
                    })
                })
            }

            fn disconnect(
                &self,
                _target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                target_key: &str,
                _options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("observe:{key}"),
                    })
                })
            }

            fn execute_steps(
                &self,
                _target_key: &str,
                _geometry: &TargetGeometry,
                _observation_id: u64,
                _frame_transform: Option<&FrameTransform>,
                _write_fence: Option<&WriteFence>,
                _coordinate_mode: CoordinateMode,
                _steps: &[ActionStep],
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                Box::pin(async {
                    AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: "unsupported".to_owned(),
                        error_message: "mock".to_owned(),
                    }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let store = Arc::new(divekit_devices::MemoryDeviceStore::new());
        let seed_store_phone = |serial: &str, label: &str| {
            store
                .upsert_device(divekit_devices::SavedDeviceRecord {
                    table_key: Some(format!("saved_{serial}")),
                    key: format!("phone:{serial}"),
                    kind: DeviceKind::AndroidPhone,
                    label: label.to_owned(),
                    serial: Some(serial.to_owned()),
                    provider: Some("android".to_owned()),
                    resource_id: None,
                    endpoints: Vec::new(),
                    metadata: BTreeMap::new(),
                })
                .expect("seed saved phone in runtime store");
        };
        // Seed the runtime store itself (mirrors resident daemon `DeviceRuntime::with_store`),
        // then run full `refresh_all` (which invokes `reload_saved_devices_from_store`).
        seed_store_phone("demo_phone_01", "Android (demo_phone_01)");
        seed_store_phone("demo_phone_02", "My Lab Test Phone");
        seed_store_phone("demo_phone_03", "  android (DEMO_PHONE_03)  ");
        seed_store_phone("demo_phone_04", "Android (demo_phone_04)");

        let rt = divekit_devices::DeviceRuntime::with_store(
            uuid::Uuid::new_v4(),
            Arc::new(divekit_devices::UnifiedDomainArbiter::new()),
            store,
        );
        rt.register_adapter(Arc::new(MockMultiPhoneAdapter));
        rt.refresh_all(CancellationToken::new()).await;
        rt.reload_saved_devices_from_store()
            .expect("hot reload saved devices");

        let mut cfg = AppConfig::default();
        cfg.tools
            .permissions
            .entry("skydive".to_owned())
            .or_default()
            .insert("android_device".to_owned(), true);

        let save_phone = |cfg: &mut AppConfig, key: &str, serial: &str, label: &str| {
            cfg.targets.devices.insert(
                key.to_owned(),
                kiki_dive_runtime::config::TargetDeviceConfig {
                    kind: kiki_dive_runtime::config::TargetDeviceKind::Android,
                    label: label.to_owned(),
                    serial: Some(serial.to_owned()),
                    provider: None,
                    resource_id: None,
                    credential_ref: None,
                },
            );
        };
        // Saved with auto-generated placeholder -> must upgrade to live model name.
        save_phone(&mut cfg, "p1", "demo_phone_01", "Android (demo_phone_01)");
        // Saved with custom user nickname -> must preserve nickname intact.
        save_phone(&mut cfg, "p2", "demo_phone_02", "My Lab Test Phone");
        // Saved with case-insensitive / padded placeholder -> must upgrade to live model name.
        save_phone(&mut cfg, "p3", "demo_phone_03", "  android (DEMO_PHONE_03)  ");
        // Saved with placeholder while live probe also only has placeholder -> do not overwrite.
        save_phone(&mut cfg, "p4", "demo_phone_04", "Android (demo_phone_04)");

        let resp = discover_with_runtime(
            cfg,
            dir.path().join("deskdive.toml"),
            dir.path().join("test.ipc"),
            DiscoverRequest {
                scope: DiscoverScope::Targets,
                topic: None,
                engine: None,
                provider: None,
                target: None,
                refresh: false,
                cursor: None,
                limit: None,
            },
            false,
            Some(Arc::clone(&rt)),
            Some(dir.path().to_path_buf()),
        )
        .await
        .expect("discover targets");

        let name_of = |id: &str| {
            resp.targets
                .iter()
                .find(|t| t.id == id)
                .unwrap_or_else(|| panic!("missing target {id}"))
                .display_name
                .clone()
        };
        assert_eq!(name_of("phone:demo_phone_01"), "ModelX_Pro");
        assert_eq!(name_of("phone:demo_phone_02"), "My Lab Test Phone");
        assert_eq!(name_of("phone:demo_phone_03"), "ModelZ_Lite");
        assert_eq!(name_of("phone:demo_phone_04"), "Android (demo_phone_04)");

        // Unit boundary checks on helper predicate.
        assert!(is_default_phone_display_name("", "phone:demo_phone_01"));
        assert!(is_default_phone_display_name("demo_phone_01", "phone:demo_phone_01"));
        assert!(is_default_phone_display_name("phone:demo_phone_01", "phone:demo_phone_01"));
        assert!(is_default_phone_display_name("  ANDROID (demo_phone_01) ", "phone:demo_phone_01"));
        assert!(is_default_phone_display_name("Android Phone (demo_phone_01)", "phone:demo_phone_01"));
        assert!(!is_default_phone_display_name("ModelX_Pro", "phone:demo_phone_01"));
        assert!(!is_default_phone_display_name("My Lab Test Phone", "phone:demo_phone_01"));
    }
}
