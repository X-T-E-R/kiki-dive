//! The model services: what each needs, whether it answers and who uses it.

use std::sync::PoisonError;

use cua_brain::{
    catalog::CredentialRef,
    key_ref::{KeyRef, SecretSource},
};
use kiki_dive_contract::mask_secret_last4;
use kiki_dive_runtime::{
    config::{
        AppConfig, CredentialsStore, DefaultEngine, EnvFileStore, ProviderConfig, RoleRoute, SkydiveAccessMethod,
        effective_model_id, lenient::human_rule,
    },
    models::{CapabilityRole, Catalog, ModelError, ResolvedRoute},
};
use serde::{Deserialize, Serialize};

use super::{
    ConfigChangeReceipt, DesktopAppState, KeyRemoval, ModelProbe, ProbeError, change_config_impl, default_key_name,
    desktop_key_store, masked_gateway_status_from_dir, now_ms, probe_provider_models, remove_service_key,
    save_secret_impl, shared_key_name,
};
use crate::host::{DesktopApp, DesktopEvent};

/// A service as the settings list it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// Where requests go, also when the settings leave it to the default.
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub key: ProviderKey,
    pub connection: ProviderConnection,
    /// What it offered when last asked.
    pub models: Vec<String>,
    pub used_by: Vec<ProviderUse>,
    /// Why it cannot be used as it is.
    pub problem: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ProviderKey {
    Saved {
        masked: String,
    },
    Environment {
        masked: String,
    },
    /// Runs without one, like most services on this machine or network.
    NotNeeded,
    Missing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ProviderConnection {
    #[default]
    Untested,
    Checking,
    Connected {
        checked_at_ms: u64,
    },
    KeyRejected {
        checked_at_ms: u64,
    },
    Failed {
        message: String,
        checked_at_ms: u64,
    },
}

/// One thing a service is used for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUse {
    pub role: ProviderRole,
    /// The model this use asks for instead of the service's own.
    pub model: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRole {
    Brain,
    BrainFallback,
    Speech,
    Decide,
    Motor,
    Verify,
    Vision,
    Ocr,
}

impl ProviderRole {
    /// Where the settings assign it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Brain => "通用对话首选",
            Self::BrainFallback => "通用对话备用顺序",
            Self::Speech => "听写",
            Self::Decide => "判断",
            Self::Motor => "定位",
            Self::Verify => "核对",
            Self::Vision => "辅助看图",
            Self::Ocr => "识别文字",
        }
    }
}

/// What a check of a service found. Kept until the app ends or the service changes.
#[derive(Clone, Debug, Default)]
pub struct ProviderCheck {
    /// As the service was when it was asked.
    asked: ProviderConfig,
    connection: ProviderConnection,
    models: Vec<String>,
}

/// What became of removing a service.
#[derive(Clone, Debug)]
pub enum ProviderRemoval {
    /// Nothing changed: these uses must go elsewhere first.
    InUse(Vec<ProviderUse>),
    Removed {
        receipt: ConfigChangeReceipt,
        /// What became of its key.
        key: KeyRemoval,
    },
}

/// Every use of a service in `config`, by the name each refers to.
fn uses(config: &AppConfig) -> impl Iterator<Item = (ProviderRole, &RoleRoute)> {
    let routing = &config.routing;
    [
        (ProviderRole::Brain, Some(&routing.brain)),
        (ProviderRole::Speech, Some(&routing.speech)),
        (ProviderRole::Decide, Some(&routing.decide)),
        (ProviderRole::Motor, Some(&routing.motor)),
        (ProviderRole::Verify, Some(&routing.verify)),
        (ProviderRole::Vision, config.assist.vision.as_ref()),
        (ProviderRole::Ocr, config.assist.ocr.as_ref()),
    ]
    .into_iter()
    .filter_map(|(role, route)| Some((role, route?)))
    .chain(
        routing
            .brain_fallbacks
            .iter()
            .map(|route| (ProviderRole::BrainFallback, route)),
    )
}

fn uses_of(config: &AppConfig, id: &str) -> Vec<ProviderUse> {
    uses(config)
        .filter(|(_, route)| route.provider() == id)
        .map(|(role, route)| ProviderUse {
            role,
            model: match route {
                RoleRoute::WithModel { model, .. } => Some(model.clone()),
                RoleRoute::Named(_) => None,
            },
        })
        .collect()
}

/// Gives every use of `id` back to its default; the first fallback takes over
/// the conversation.
fn release(config: &mut AppConfig, id: &str) {
    let is_it = |route: &RoleRoute| route.provider() == id;
    let routing = &mut config.routing;
    routing.brain_fallbacks.retain(|route| !is_it(route));
    if is_it(&routing.brain) {
        routing.brain = if routing.brain_fallbacks.is_empty() {
            "disabled".into()
        } else {
            routing.brain_fallbacks.remove(0)
        };
    }
    for (route, default) in [
        (&mut routing.speech, "disabled"),
        (&mut routing.decide, "local"),
        (&mut routing.motor, "direct"),
        (&mut routing.verify, "os"),
    ] {
        if is_it(route) {
            *route = default.into();
        }
    }
    for slot in [&mut config.assist.vision, &mut config.assist.ocr] {
        if slot.as_ref().is_some_and(is_it) {
            *slot = None;
        }
    }
}

/// How the engine would reach the service, in the first role it can take.
pub(super) fn route_of(id: &str, provider: &ProviderConfig) -> Result<ResolvedRoute, ModelError> {
    let catalog = Catalog::builtin();
    let role = [
        CapabilityRole::Brain,
        CapabilityRole::Speech,
        CapabilityRole::Decide,
        CapabilityRole::Motor,
        CapabilityRole::Verify,
    ]
    .into_iter()
    .find(|role| catalog.supports_role(provider, *role))
    .unwrap_or(CapabilityRole::Brain);
    catalog.resolve_provider(id, provider, role)
}

/// What the engine asks for as the key of the service.
pub(super) fn credential_of(id: &str, provider: &ProviderConfig) -> CredentialRef {
    use cua_brain::catalog::{CapabilityRole, Catalog};

    let catalog = Catalog::builtin();
    let route = [
        CapabilityRole::Brain,
        CapabilityRole::Speech,
        CapabilityRole::Decide,
        CapabilityRole::Motor,
        CapabilityRole::Verify,
    ]
    .into_iter()
    .find_map(|role| catalog.resolve_provider(id, provider, role).ok());
    if let Some(route) = route {
        return route.credential;
    }
    // Something else about it is wrong, which does not change its key.
    match (provider.credential_name.clone(), provider.api_key_env.clone()) {
        (Some(credential_name), env_override) => CredentialRef::Stored {
            credential_name,
            env_override,
        },
        (None, Some(name)) => CredentialRef::EnvVar(name),
        (None, None) => CredentialRef::Keyless,
    }
}

/// The key the engine asks the service with, and where it comes from. One that is
/// kept here under a name the service does not ask for is none.
pub(super) fn find_provider_key(
    state: &DesktopAppState,
    id: &str,
    provider: &ProviderConfig,
) -> Result<Option<(String, SecretSource)>, String> {
    match credential_of(id, provider).resolve(&desktop_key_store(&state.config_dir)) {
        Ok(key) => Ok(key
            .map(|(key, source)| (key.expose().trim().to_owned(), source))
            .filter(|(key, _)| !key.is_empty())),
        Err(cua_brain::routing::BrainError::MissingCredential { .. }) => Ok(None),
        Err(_) => Err("读取本机凭据失败，请检查本机凭据文件权限。".to_owned()),
    }
}

fn summarize(state: &DesktopAppState, config: &AppConfig, id: &str, provider: &ProviderConfig) -> ProviderSummary {
    let route = route_of(id, provider);
    let mut problem = route.as_ref().err().map(|err| human_rule(&err.to_string()));
    let needs_key = route.is_ok() && credential_of(id, provider) != CredentialRef::Keyless;
    let key = match find_provider_key(state, id, provider) {
        Ok(Some((key, SecretSource::EnvVar))) => ProviderKey::Environment {
            masked: mask_secret_last4(&key),
        },
        Ok(Some((key, _))) => ProviderKey::Saved {
            masked: mask_secret_last4(&key),
        },
        Ok(None) if needs_key => ProviderKey::Missing,
        Ok(None) => ProviderKey::NotNeeded,
        Err(err) => {
            problem.get_or_insert(err);
            ProviderKey::Missing
        }
    };
    if key == ProviderKey::Missing {
        problem.get_or_insert_with(|| "还没有填密钥。".to_owned());
    }
    let check = checks(state)
        .get(id)
        .filter(|check| check.asked == *provider)
        .cloned()
        .unwrap_or_default();
    match &check.connection {
        ProviderConnection::KeyRejected { .. } => {
            problem.get_or_insert_with(|| "密钥被拒绝，请核对后重新填写。".to_owned());
        }
        ProviderConnection::Failed { message, .. } => {
            problem.get_or_insert_with(|| message.clone());
        }
        _ => {}
    }
    let model = effective_model_id(provider).map(ToOwned::to_owned);
    let name = provider
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    ProviderSummary {
        id: id.to_owned(),
        name: name.unwrap_or(id).to_owned(),
        kind: provider.kind.clone(),
        endpoint: route
            .ok()
            .map(|route| route.endpoint.0)
            .or_else(|| provider.endpoint.clone()),
        model,
        key,
        connection: check.connection,
        models: check.models,
        used_by: uses_of(config, id),
        problem,
    }
}

type Checks = std::collections::BTreeMap<String, ProviderCheck>;

fn checks(state: &DesktopAppState) -> std::sync::MutexGuard<'_, Checks> {
    state.provider_checks.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The configured services, in the order of their ids. Reads files: not for the
/// UI's own thread.
///
/// # Errors
/// The configuration cannot be read.
pub fn list_providers(state: &DesktopAppState) -> Result<Vec<ProviderSummary>, String> {
    let (config, _, load_error) = state.load_config_checked();
    match load_error {
        Some(err) => Err(err),
        None => Ok(config
            .providers
            .iter()
            .map(|(id, provider)| summarize(state, &config, id, provider))
            .collect()),
    }
}

fn announce(app: &DesktopApp) {
    if let Ok(providers) = list_providers(app) {
        app.emit(DesktopEvent::Providers(providers));
    }
}

/// Asks the service `id` for its models and remembers whether it answered.
///
/// # Errors
/// There is no such service.
pub async fn check_provider(app: &DesktopApp, id: String) -> Result<ProviderSummary, String> {
    let find = || {
        let (config, _, load_error) = app.load_config_checked();
        match (load_error, config.providers.get(&id).cloned()) {
            (Some(err), _) => Err(err),
            (None, None) => Err("这项服务已经不在了。".to_owned()),
            (None, Some(provider)) => Ok((config, provider)),
        }
    };
    let (_, asked) = find()?;
    let known = |models| ProviderCheck {
        asked: asked.clone(),
        connection: ProviderConnection::Checking,
        models,
    };
    let models = checks(app)
        .get(&id)
        .map(|check| check.models.clone())
        .unwrap_or_default();
    checks(app).insert(id.clone(), known(models));
    announce(app);

    let answer = probe_provider_models(
        app,
        ModelProbe {
            provider_id: Some(id.clone()),
            ..ModelProbe::default()
        },
    )
    .await;
    let checked_at_ms = now_ms();
    if let Some(check) = checks(app).get_mut(&id).filter(|check| check.asked == asked) {
        check.connection = match answer {
            Ok(models) => {
                check.models = models;
                ProviderConnection::Connected { checked_at_ms }
            }
            Err(ProbeError::KeyRejected { .. }) => ProviderConnection::KeyRejected { checked_at_ms },
            Err(ProbeError::Failed(message)) => ProviderConnection::Failed { message, checked_at_ms },
        };
    }
    announce(app);
    let (config, provider) = find()?;
    Ok(summarize(app, &config, &id, &provider))
}

/// A saved service.
#[derive(Clone, Debug)]
pub struct SavedProvider {
    pub receipt: ConfigChangeReceipt,
    /// New tasks go to it from now on, which they did not before.
    pub takes_new_tasks: bool,
}

/// Has the service `id` answer while no other does, and take new tasks when it is
/// the only one and SkyDive cannot. Returns whether it takes them now.
fn put_to_use(config: &mut AppConfig, id: &str, skydive_ready: bool) -> bool {
    if !config.providers.contains_key(config.routing.brain.provider()) {
        config.routing.brain_fallbacks.retain(|route| route.provider() != id);
        config.routing.brain = id.into();
    }
    let takes_new_tasks = config.providers.len() == 1 && !skydive_ready && config.control.default_engine.is_none();
    if takes_new_tasks {
        config.control.default_engine = Some(DefaultEngine::Chat);
    }
    takes_new_tasks
}

fn skydive_is_ready(state: &DesktopAppState, config: &AppConfig) -> bool {
    let status = masked_gateway_status_from_dir(&state.config_dir, config);
    match config.skydive.access_method {
        SkydiveAccessMethod::LocalOauth => status.oauth_signed_in,
        SkydiveAccessMethod::Relay => !status.base_url.is_empty() && status.key_source != "none",
    }
}

/// Adds or changes the service `id`. A new `key` is saved first, so the settings
/// never name a key that is not there. With `in_use` it answers in the
/// conversation while no other service does, and takes new tasks when nothing
/// else can.
///
/// # Errors
/// Nothing changed. What was to be saved is not kept for later either: whoever
/// gave it here still has it.
pub async fn save_provider(
    app: &DesktopApp,
    id: String,
    mut provider: ProviderConfig,
    key: Option<String>,
    in_use: bool,
) -> Result<SavedProvider, String> {
    let id = id.trim().to_owned();
    if id.is_empty() {
        return Err("服务标识不能为空。".to_owned());
    }
    if let Err(err) = provider.validate() {
        return Err(format!("服务配置无效：{}", human_rule(&err.to_string())));
    }
    let mut replaced = None;
    if let Some(key) = key.filter(|key| !key.trim().is_empty()) {
        let name = match (&provider.credential_name, &provider.api_key_env) {
            (Some(name), _) if Some(name.as_str()) != shared_key_name("PROVIDER", &id).as_deref() => {
                name.as_str().to_owned()
            }
            _ => default_key_name("PROVIDER", &id),
        };
        let credential_name = KeyRef::new(name.as_str()).map_err(|err| human_rule(&err.to_string()))?;
        let store = EnvFileStore::for_config_dir(&app.config_dir);
        let before = store
            .lookup(&name)
            .map_err(|_| "保存密钥失败，请检查本机凭据目录权限。".to_owned())?;
        save_secret_impl(app, &name, &key)?;
        provider.credential_name = Some(credential_name);
        replaced = Some((store, name, before));
    }
    let mut takes_new_tasks = false;
    let provider_key = format!("providers.{id}");
    let saved = change_config_impl(app, Some(app), |config| {
        config.providers.insert(id.clone(), provider);
        if in_use {
            let skydive_ready = skydive_is_ready(app, config);
            takes_new_tasks = put_to_use(config, &id, skydive_ready);
        }
        Ok(())
    })
    .await
    .and_then(|receipt| {
        let relevant: Vec<_> = receipt
            .rejected
            .iter()
            .filter(|f| {
                f.path == provider_key
                    || f.path.starts_with(&format!("{provider_key}."))
                    || f.path.starts_with("routing.")
            })
            .cloned()
            .collect();
        if relevant.is_empty() {
            Ok(receipt)
        } else {
            Err(super::rejection(&relevant))
        }
    });
    let receipt = match (saved, replaced) {
        (Ok(receipt), _) => receipt,
        (Err(why), None) => return Err(why),
        (Err(why), Some((store, name, before))) => {
            let undone = match before {
                Some(key) => store.store(&name, &key),
                None => store.remove(&name),
            };
            return Err(match undone {
                Ok(()) => why,
                Err(_) => format!("{why}；新填的密钥也没能撤回，还留在本机。"),
            });
        }
    };
    provider_key_changed(app, &id);
    Ok(SavedProvider {
        receipt,
        takes_new_tasks,
    })
}

/// Forgets whether the service `id` answered to the key it had, and tells the UI
/// how the services are now.
pub(super) fn provider_key_changed(app: &DesktopApp, id: &str) {
    checks(app).remove(id);
    announce(app);
}

/// Removes the service `id`. While something still uses it, nothing happens
/// unless `release_uses` lets those fall back to their defaults. With `remove_key`
/// its key goes too, unless something else asks for the same one.
///
/// # Errors
/// Nothing was removed. A key that could not be is no error: see
/// [`ProviderRemoval::Removed`].
pub async fn remove_provider(
    app: &DesktopApp,
    id: String,
    release_uses: bool,
    remove_key: bool,
) -> Result<ProviderRemoval, String> {
    let mut in_use = Vec::new();
    let mut asked = CredentialRef::Keyless;
    let provider_key = format!("providers.{id}");
    let removed = change_config_impl(app, Some(app), |config| {
        in_use = uses_of(config, &id);
        if !in_use.is_empty() && !release_uses {
            return Err(String::new());
        }
        release(config, &id);
        if let Some(provider) = config.providers.remove(&id) {
            asked = credential_of(&id, &provider);
        }
        Ok(())
    })
    .await
    .and_then(|receipt| {
        let relevant: Vec<_> = receipt
            .rejected
            .iter()
            .filter(|f| {
                f.path == provider_key
                    || f.path.starts_with(&format!("{provider_key}."))
                    || f.path.starts_with("routing.")
            })
            .cloned()
            .collect();
        if relevant.is_empty() {
            Ok(receipt)
        } else {
            Err(super::rejection(&relevant))
        }
    });
    if !release_uses && !in_use.is_empty() {
        return Ok(ProviderRemoval::InUse(in_use));
    }
    let receipt = removed?;
    let key = if remove_key {
        remove_service_key(app, receipt.snapshot.config.clone(), &id, asked).await
    } else {
        KeyRemoval::Kept
    };
    provider_key_changed(app, &id);
    Ok(ProviderRemoval::Removed { receipt, key })
}

#[cfg(test)]
mod tests {
    use kiki_dive_contract::TtsProfileConfig;
    use kiki_dive_runtime::config::SecretValue;
    use futures::FutureExt;

    use super::*;
    use crate::{
        commands::{change_config, remove_secret, reveal_secret_impl, save_secret},
        host::Received,
        test_support::{TestHttpServer, test_app},
    };

    fn service(endpoint: &str) -> ProviderConfig {
        ProviderConfig {
            kind: "openai-compat".to_owned(),
            endpoint: Some(endpoint.to_owned()),
            model: Some("m".to_owned()),
            ..ProviderConfig::default()
        }
    }

    fn summary(app: &DesktopApp, id: &str) -> ProviderSummary {
        let all = list_providers(app).expect("list");
        all.into_iter().find(|provider| provider.id == id).expect("listed")
    }

    #[tokio::test]
    async fn a_service_in_use_is_only_removed_with_its_uses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        for id in ["a", "b"] {
            save_provider(&app, id.to_owned(), service("http://127.0.0.1:9/v1"), None, true)
                .await
                .expect("save");
        }
        change_config(&app, |config| {
            config.routing.decide = RoleRoute::WithModel {
                provider: "a".to_owned(),
                model: "small".to_owned(),
            };
            config.routing.brain_fallbacks = vec!["b".into()];
            config.assist.ocr = Some("a".into());
            Ok(())
        })
        .await
        .expect("assign");

        let ProviderRemoval::InUse(uses) = remove_provider(&app, "a".to_owned(), false, true).await.expect("ask") else {
            panic!("removed while in use");
        };
        let roles: Vec<_> = uses.iter().map(|used| used.role).collect();
        assert_eq!(roles, [ProviderRole::Brain, ProviderRole::Decide, ProviderRole::Ocr]);
        assert_eq!(uses[1].model.as_deref(), Some("small"));
        assert!(app.load_config().providers.contains_key("a"));

        let removal = remove_provider(&app, "a".to_owned(), true, true).await.expect("remove");
        assert!(matches!(removal, ProviderRemoval::Removed { .. }));
        let left = app.load_config();
        assert_eq!(left.routing.brain, "b".into());
        assert_eq!(left.routing.decide, "local".into());
        assert_eq!((left.routing.brain_fallbacks.len(), left.assist.ocr.clone()), (0, None));
        left.validate().expect("every page still saves");
    }

    #[tokio::test]
    async fn only_a_service_that_needs_a_key_misses_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        save_provider(&app, "lan".to_owned(), service("http://192.168.1.9:8000/v1"), None, true)
            .await
            .expect("save");
        assert_eq!(summary(&app, "lan").key, ProviderKey::NotNeeded);
        assert_eq!(summary(&app, "lan").problem, None);

        let own_key = KeyRef::new("KIKI_TEST_NOBODY_HAS_THIS_KEY").expect("name");
        let cloud = ProviderConfig {
            credential_name: Some(own_key),
            ..service("https://api.example.com/v1")
        };
        save_provider(&app, "cloud".to_owned(), cloud.clone(), None, true)
            .await
            .expect("save");
        assert_eq!(summary(&app, "cloud").key, ProviderKey::Missing);
        assert!(summary(&app, "cloud").problem.is_some());

        save_provider(&app, "cloud".to_owned(), cloud, Some("sk-abcdefgh1234".to_owned()), true)
            .await
            .expect("save");
        let ProviderKey::Saved { masked } = summary(&app, "cloud").key else {
            panic!("the key was saved");
        };
        assert!(masked.ends_with("1234") && !masked.contains("abcdefgh"));
    }

    #[tokio::test]
    async fn a_check_is_remembered_until_the_service_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let answering = TestHttpServer::start(200, r#"{"data":[{"id":"big"},{"id":"small"}]}"#);
        let refusing = TestHttpServer::start(401, "{}");
        save_provider(&app, "s".to_owned(), service(&format!("{}/v1", answering.url)), None, true)
            .await
            .expect("save");

        let checked = check_provider(&app, "s".to_owned()).await.expect("check");
        assert!(matches!(checked.connection, ProviderConnection::Connected { .. }));
        assert_eq!(checked.models, ["big", "small"]);
        assert_eq!(summary(&app, "s"), checked);

        save_provider(&app, "s".to_owned(), service(&format!("{}/v1", refusing.url)), None, true)
            .await
            .expect("save");
        assert_eq!(summary(&app, "s").connection, ProviderConnection::Untested);
        let refused = check_provider(&app, "s".to_owned()).await.expect("check");
        assert!(matches!(refused.connection, ProviderConnection::KeyRejected { .. }));
        assert!(refused.problem.is_some());
    }

    #[tokio::test]
    async fn a_new_model_replaces_the_one_the_conversation_was_pinned_to() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        save_provider(&app, "a".to_owned(), service("http://127.0.0.1:9/v1"), None, true)
            .await
            .expect("save");
        change_config(&app, |config| {
            config.routing.brain = RoleRoute::WithModel {
                provider: "a".to_owned(),
                model: "pinned".to_owned(),
            };
            Ok(())
        })
        .await
        .expect("pin");
        assert_eq!(summary(&app, "a").used_by[0].model.as_deref(), Some("pinned"));

        let changed = ProviderConfig {
            model: Some("chosen".to_owned()),
            ..service("http://127.0.0.1:9/v1")
        };
        save_provider(&app, "a".to_owned(), changed, None, true).await.expect("save");
        assert_eq!(app.load_config().routing.brain, "a".into());
    }

    fn key_of(app: &DesktopApp, id: &str) -> Option<String> {
        reveal_secret_impl(app, &format!("provider:{id}")).expect("look").value
    }

    fn stored(app: &DesktopApp, name: &str) -> Option<String> {
        let store = EnvFileStore::for_config_dir(&app.config_dir);
        store.lookup(name).expect("look").map(|key| key.expose().to_owned())
    }

    /// What the engine would send, by its own rules.
    fn sent(app: &DesktopApp, id: &str) -> Option<String> {
        let config = app.load_config();
        let catalog = cua_brain::catalog::Catalog::builtin();
        let route = catalog
            .resolve_provider(id, &config.providers[id], cua_brain::catalog::CapabilityRole::Brain)
            .expect("route");
        let key = route.credential.resolve(&desktop_key_store(&app.config_dir)).ok().flatten();
        key.map(|(key, _)| key.expose().to_owned())
    }

    /// Left by a service of that id from before, for one.
    #[tokio::test]
    async fn a_key_the_service_does_not_name_is_not_shown_as_its_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        save_provider(&app, "s".to_owned(), service("http://127.0.0.1:9/v1"), None, true)
            .await
            .expect("save");
        EnvFileStore::for_config_dir(&app.config_dir)
            .store(&default_key_name("PROVIDER", "s"), &SecretValue::new("sk-left-behind-1"))
            .expect("store");
        assert_eq!(sent(&app, "s"), None);
        assert_eq!((summary(&app, "s").key, key_of(&app, "s")), (ProviderKey::NotNeeded, None));

        save_secret(&app, "provider:s".to_owned(), "sk-its-own-1234".to_owned()).await.expect("save");
        assert_eq!(sent(&app, "s").as_deref(), Some("sk-its-own-1234"));
        assert_eq!(key_of(&app, "s").as_deref(), Some("sk-its-own-1234"));
        assert!(matches!(summary(&app, "s").key, ProviderKey::Saved { .. }));

        remove_secret(&app, "provider:s".to_owned()).await.expect("remove");
        assert_eq!(app.load_config().providers["s"].credential_name, None);
        assert_eq!((sent(&app, "s"), key_of(&app, "s")), (None, None));
        assert_eq!(stored(&app, &default_key_name("PROVIDER", "s")), None);
    }

    #[tokio::test]
    async fn an_environment_variable_the_user_chose_outlives_the_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let chosen = ProviderConfig {
            api_key_env: Some(KeyRef::new("KIKI_TEST_MY_VARIABLE").expect("name")),
            ..service("https://api.example.com/v1")
        };
        save_provider(&app, "s".to_owned(), chosen.clone(), None, true).await.expect("save");
        save_secret(&app, "provider:s".to_owned(), "sk-its-own-1234".to_owned()).await.expect("save");
        assert_eq!(sent(&app, "s").as_deref(), Some("sk-its-own-1234"));

        remove_secret(&app, "provider:s".to_owned()).await.expect("remove");
        assert_eq!(app.load_config().providers["s"], chosen);
        assert_eq!(summary(&app, "s").key, ProviderKey::Missing);
    }

    /// Nothing it could be asked with is left of a service that was not saved.
    #[tokio::test]
    async fn a_service_that_is_not_saved_leaves_the_key_as_it_was() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let named = |app: &DesktopApp| stored(app, &default_key_name("PROVIDER", "s"));
        let save = |service: ProviderConfig, key: &str| {
            save_provider(&app, "s".to_owned(), service, Some(key.to_owned()), true)
        };
        let wrong = ProviderConfig {
            kind: String::new(),
            ..service("http://127.0.0.1:9/v1")
        };

        save(wrong.clone(), "sk-first-12345").await.unwrap_err();
        assert_eq!(named(&app), None);

        save(service("http://127.0.0.1:9/v1"), "sk-second-1234").await.expect("save");
        save(wrong, "sk-third-12345").await.unwrap_err();
        assert_eq!(named(&app).as_deref(), Some("sk-second-1234"));

        // The file cannot be read, much less written.
        std::fs::remove_file(app.config_path()).expect("remove");
        std::fs::create_dir(app.config_path()).expect("a folder in its place");
        save(service("http://127.0.0.1:9/v1"), "sk-fourth-1234").await.unwrap_err();
        assert_eq!(named(&app).as_deref(), Some("sk-second-1234"));
    }

    /// Its key would be gone by the time it is tried again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_service_that_could_not_be_written_is_not_kept_for_later() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let save = |id: &str| save_provider(&app, id.to_owned(), service("http://127.0.0.1:9/v1"), None, true);
        save("a").await.expect("save");
        let writable = |yes: bool| {
            let mode = if yes { 0o700 } else { 0o500 };
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).expect("chmod");
        };

        writable(false);
        let refused = save("b").await;
        let snapshot = crate::commands::build_config_snapshot(&app).expect("snapshot");
        writable(true);

        refused.unwrap_err();
        assert!(snapshot.unsaved.is_empty(), "{:?}", snapshot.unsaved);
    }

    #[tokio::test]
    async fn a_new_service_is_put_to_use_in_the_same_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let mut events = app.subscribe();
        let save = |id: &str, in_use| {
            save_provider(&app, id.to_owned(), service("http://127.0.0.1:9/v1"), None, in_use)
        };

        let first = save("a", false).await.expect("save");
        assert!(!first.takes_new_tasks);
        assert_eq!(app.load_config().routing.brain, "disabled".into());
        assert_eq!(app.load_config().control.default_engine, None);

        let again = save("a", true).await.expect("save");
        assert!(again.takes_new_tasks);
        assert_eq!(again.receipt.snapshot.config.routing.brain, "a".into());
        assert_eq!(app.load_config().control.default_engine, Some(DefaultEngine::Chat));

        let second = save("b", true).await.expect("save");
        assert!(!second.takes_new_tasks);
        assert_eq!(app.load_config().routing.brain, "a".into());

        let mut writes = 0;
        while let Some(Some(received)) = events.recv().now_or_never() {
            let Received::Event(event) = received else { panic!("events were lost") };
            writes += usize::from(matches!(*event, DesktopEvent::ConfigChanged(_)));
        }
        assert_eq!(writes, 3, "one for each service");
    }

    #[test]
    fn new_tasks_go_to_the_only_service_while_nothing_else_is_ready() {
        for (others, skydive_ready, chosen, takes) in [
            (&[][..], false, None, true),
            (&[], true, None, false),
            (&["a"], false, None, false),
            (&[], false, Some(DefaultEngine::Skydive), false),
        ] {
            let mut config = AppConfig::default();
            for id in others.iter().chain(&["new"]) {
                config.providers.insert((*id).to_owned(), service("http://127.0.0.1:9/v1"));
            }
            config.control.default_engine = chosen;
            assert_eq!(put_to_use(&mut config, "new", skydive_ready), takes);
            let expected = if takes { Some(DefaultEngine::Chat) } else { chosen };
            assert_eq!(config.control.default_engine, expected);
        }
    }

    #[tokio::test]
    async fn a_removed_service_takes_its_key_along_unless_something_else_asks_for_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let shared = KeyRef::new("KIKI_TEST_SHARED_KEY").expect("name");
        let sharing = ProviderConfig {
            credential_name: Some(shared.clone()),
            ..service("http://127.0.0.1:9/v1")
        };
        let save = async |id: &str, service: ProviderConfig, key: Option<&str>| {
            save_provider(&app, id.to_owned(), service, key.map(str::to_owned), false).await.expect("save")
        };
        let remove = async |id: &str, remove_key: bool| {
            match remove_provider(&app, id.to_owned(), true, remove_key).await.expect("remove") {
                ProviderRemoval::Removed { key, .. } => key,
                ProviderRemoval::InUse(uses) => panic!("{uses:?}"),
            }
        };
        save("keyless", service("http://127.0.0.1:9/v1"), None).await;
        for id in ["own", "kept"] {
            save(id, service("http://127.0.0.1:9/v1"), Some("sk-its-own-1234")).await;
        }
        for id in ["one", "two"] {
            save(id, sharing.clone(), Some("sk-shared-1234")).await;
        }
        change_config(&app, |config| {
            let voice = TtsProfileConfig {
                key_ref: Some(shared.as_str().to_owned()),
                ..TtsProfileConfig::default()
            };
            config.tts_profiles.insert("voice".to_owned(), voice);
            Ok(())
        })
        .await
        .expect("a voice");

        assert_eq!(remove("keyless", true).await, KeyRemoval::Absent);
        assert_eq!(remove("own", true).await, KeyRemoval::Removed);
        assert_eq!(stored(&app, &default_key_name("PROVIDER", "own")), None);
        assert_eq!(remove("kept", false).await, KeyRemoval::Kept);
        assert!(stored(&app, &default_key_name("PROVIDER", "kept")).is_some());

        assert_eq!(remove("one", true).await, KeyRemoval::InUse);
        assert_eq!(remove("two", true).await, KeyRemoval::InUse, "the voice still asks for it");
        assert!(stored(&app, shared.as_str()).is_some());
        change_config(&app, |config| {
            config.tts_profiles.clear();
            Ok(())
        })
        .await
        .expect("no voice");
        save("three", sharing.clone(), None).await;
        assert_eq!(remove("three", true).await, KeyRemoval::Removed);
        assert_eq!(stored(&app, shared.as_str()), None);
    }

    #[tokio::test]
    async fn a_key_that_could_not_be_removed_is_told() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let id = || "s".to_owned();
        save_provider(&app, id(), service("http://127.0.0.1:9/v1"), Some("sk-its-own-1234".to_owned()), false)
            .await
            .expect("save");
        std::fs::remove_file(app.config_dir.join("env")).expect("remove");
        std::fs::create_dir(app.config_dir.join("env")).expect("a folder in its place");

        let removal = remove_provider(&app, id(), true, true).await.expect("remove");

        let ProviderRemoval::Removed { key: KeyRemoval::Failed { message }, .. } = removal else {
            panic!("{removal:?}");
        };
        assert!(!message.is_empty());
        assert!(!app.load_config().providers.contains_key("s"));
    }
}
