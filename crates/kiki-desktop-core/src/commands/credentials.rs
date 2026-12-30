//! Saving, revealing and removing keys. They never enter `deskdive.toml`.

use std::path::Path;

use cua_brain::{
    catalog::CredentialRef,
    key_ref::{EnvAndFileKeyStore, KeyRefStore, SecretSource, contains_secret_literal},
    routing::BrainError,
};
use kiki_dive_contract::mask_secret_last4;
use kiki_dive_runtime::config::{AppConfig, CredentialsStore, EnvFileStore, KeyRef, SecretValue, legacy_env_fallback_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    ConfigChangeReceipt, DEFAULT_GATEWAY_KEY_ENV, DesktopAppState, change_config, credential_of, find_provider_key,
    provider_key_changed,
};
use crate::{
    host::{DesktopApp, DesktopEvent},
    skydive_oauth,
};

pub(super) fn desktop_key_store(config_dir: &Path) -> EnvAndFileKeyStore {
    EnvAndFileKeyStore::new(config_dir.join("env"))
        .with_read_fallback(legacy_env_fallback_path(config_dir))
}

/// The key called `name` that a task would be given: an environment variable goes
/// before one kept on this computer.
pub(super) fn key_in_use(config_dir: &Path, name: &str) -> Result<Option<(String, SecretSource)>, String> {
    let name = KeyRef::new(name).map_err(|_| "凭据名称无效，请使用字母、数字和下划线组成的标识。".to_owned())?;
    match desktop_key_store(config_dir).resolve(&name) {
        Ok((key, source)) => Ok(key
            .map(|key| (key.expose().trim().to_owned(), source))
            .filter(|(key, _)| !key.is_empty())),
        Err(BrainError::MissingCredential { .. }) => Ok(None),
        Err(_) => Err("读取本机凭据失败，请检查本机凭据文件权限。".to_owned()),
    }
}

/// `source` as the UI is told.
pub(super) fn source_name(source: SecretSource) -> &'static str {
    match source {
        SecretSource::EnvVar => "system_env",
        _ => "stored",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSecretReceipt {
    pub masked_last4: String,
    pub source: String,
    /// The change of the settings that has them name the key.
    #[serde(skip)]
    pub change: Option<ConfigChangeReceipt>,
}

/// Look up a locally saved value directly from the private env file (or legacy fallback)
/// without process environment shadowing, so shadowed secrets remain readable and copyable.
pub(super) fn stored_key_in_file(config_dir: &Path, name: &str) -> Result<Option<String>, String> {
    let key_name = validate_credential_key_name(name)?;
    let primary = EnvFileStore::for_config_dir(config_dir);
    match primary.lookup(&key_name) {
        Ok(Some(secret)) if !secret.expose().trim().is_empty() => {
            return Ok(Some(secret.expose().trim().to_owned()));
        }
        Ok(_) => {}
        Err(_) => return Err("读取本机凭据失败，请检查本机凭据文件权限。".to_owned()),
    }
    if let Some(legacy_path) = legacy_env_fallback_path(config_dir) {
        let fallback = EnvFileStore::new(legacy_path);
        match fallback.lookup(&key_name) {
            Ok(Some(secret)) if !secret.expose().trim().is_empty() => {
                return Ok(Some(secret.expose().trim().to_owned()));
            }
            Ok(_) | Err(_) => {}
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevealSecretReceipt {
    pub ok: bool,
    pub value: Option<String>,
    pub source: String,
    /// Locally stored secret from the private env file, preserved even when a process
    /// environment variable (`source == "system_env"`) takes precedence at runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_value: Option<String>,
}

/// Keeps a key on this computer. A saved model or speech service or MCP server uses
/// it from then on.
///
/// # Errors
/// The key was not saved; or it was, and what it is for could not be told.
pub async fn save_secret(app: &DesktopApp, target_ref: String, secret: String) -> Result<SaveSecretReceipt, String> {
    let config_dir = app.config_dir.clone();
    let target = target_ref.clone();
    let mut receipt = tokio::task::spawn_blocking(move || {
        let local = DesktopAppState::with_config_dir(config_dir);
        save_secret_impl(&local, &target, &secret)
    })
    .await
    .map_err(|err| format!("保存密钥任务异常：{err}"))??;
    let owner = KeyOwner::of(&target_ref);
    if let Some(owner) = owner {
        let place = place_of(app, &target_ref)?;
        receipt.change = name_key(app, owner, Some(place.name))
            .await
            .map_err(|err| format!("密钥已保存，但没能让{}用上它：{err}", owner.noun()))?;
    }
    key_changed(app, owner);
    Ok(receipt)
}

/// Tells whoever shows what the key is for. `None`: a key by its own name.
fn key_changed(app: &DesktopApp, owner: Option<KeyOwner<'_>>) {
    match owner {
        Some(KeyOwner::Provider(id)) => provider_key_changed(app, id),
        // An MCP server may get any key in a variable.
        Some(KeyOwner::Mcp(_)) | None => app.emit(DesktopEvent::McpConnectionsChanged),
        Some(KeyOwner::Speech(_)) => {}
    }
}

/// What a key can be kept for by its id.
#[derive(Clone, Copy)]
enum KeyOwner<'a> {
    Provider(&'a str),
    Speech(&'a str),
    Mcp(&'a str),
}

impl<'a> KeyOwner<'a> {
    fn of(target_ref: &'a str) -> Option<Self> {
        let (kind, id) = target_ref.trim().split_once(':')?;
        let id = id.trim();
        match kind {
            "provider" => Some(Self::Provider(id)),
            "tts" => Some(Self::Speech(id)),
            "mcp" => Some(Self::Mcp(id)),
            _ => None,
        }
    }

    const fn id(self) -> &'a str {
        match self {
            Self::Provider(id) | Self::Speech(id) | Self::Mcp(id) => id,
        }
    }

    const fn prefix(self) -> &'static str {
        match self {
            Self::Provider(_) => "PROVIDER",
            Self::Speech(_) => "TTS",
            Self::Mcp(_) => "MCP",
        }
    }

    const fn noun(self) -> &'static str {
        match self {
            Self::Provider(_) => "这个服务",
            Self::Speech(_) => "这个语音服务",
            Self::Mcp(_) => "这台 MCP 服务",
        }
    }

    /// The key name the settings give it.
    fn named(self, config: &'a AppConfig) -> Option<&'a str> {
        let (_, name) = self.names(config).into_iter().find(|(id, _)| *id == self.id())?;
        name
    }

    /// The key names the settings give each of this kind.
    fn names<'c>(self, config: &'c AppConfig) -> Vec<(&'c str, Option<&'c str>)> {
        match self {
            Self::Provider(_) => config
                .providers
                .iter()
                .map(|(id, provider)| {
                    let name = provider.credential_name.as_ref().or(provider.api_key_env.as_ref());
                    (id.as_str(), name.map(KeyRef::as_str))
                })
                .collect(),
            Self::Speech(_) => config
                .tts_profiles
                .iter()
                .map(|(id, profile)| (id.as_str(), profile.key_ref.as_deref()))
                .collect(),
            Self::Mcp(_) => config
                .tools
                .mcp
                .servers
                .iter()
                .map(|(id, server)| (id.as_str(), server.credential_ref.as_deref()))
                .collect(),
        }
    }
}

/// Has the settings of `owner` name the key it uses, or none. One that is not
/// saved yet is left to whoever saves it.
async fn name_key(
    app: &DesktopApp,
    owner: KeyOwner<'_>,
    name: Option<String>,
) -> Result<Option<ConfigChangeReceipt>, String> {
    let config = app.readable_config()?;
    let named = owner.names(&config).into_iter().find(|(id, _)| *id == owner.id());
    if named.is_none_or(|(_, named)| named == name.as_deref()) {
        return Ok(None);
    }
    change_config(app, |cfg| {
        match owner {
            KeyOwner::Provider(id) => {
                if let Some(provider) = cfg.providers.get_mut(id) {
                    let name = name.map(KeyRef::new).transpose().map_err(|err| err.to_string())?;
                    // An environment variable the user chose stays.
                    let ours = [Some(default_key_name(owner.prefix(), id)), shared_key_name(owner.prefix(), id)];
                    if provider.credential_name.is_none() {
                        provider
                            .api_key_env
                            .take_if(|env| ours.iter().flatten().any(|name| name == env.as_str()));
                    }
                    provider.credential_name = name;
                }
            }
            KeyOwner::Speech(id) => {
                if let Some(profile) = cfg.tts_profiles.get_mut(id) {
                    profile.key_ref = name;
                }
            }
            KeyOwner::Mcp(id) => {
                if let Some(server) = cfg.tools.mcp.servers.get_mut(id) {
                    server.credential_ref = name;
                }
            }
        }
        Ok(())
    })
    .await
    .map(Some)
}

pub fn save_secret_impl(
    state: &DesktopAppState,
    target_ref: &str,
    secret: &str,
) -> Result<SaveSecretReceipt, String> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err("请输入密钥。".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("密钥只能包含单行可见字符。".to_owned());
    }
    let key_name = place_of(state, target_ref)?.name;
    let store = EnvFileStore::for_config_dir(&state.config_dir);
    store
        .store(&key_name, &SecretValue::new(trimmed))
        .map_err(|_| "保存密钥失败，请检查本机凭据目录权限。".to_owned())?;
    kiki_dive_cli::redact::register_redacted_secret(trimmed);
    Ok(SaveSecretReceipt {
        masked_last4: mask_secret_last4(trimmed),
        source: "stored".to_owned(),
        change: None,
    })
}

/// Read back the plaintext value of a locally saved secret (or process environment variable)
/// so the desktop settings page can display and copy the user's own keys directly.
///
/// Secrets are still never written into `deskdive.toml`, redacted diagnostic bundles, or git.
pub async fn reveal_secret(
    state: &DesktopAppState,
    target_ref: String,
) -> Result<RevealSecretReceipt, String> {
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let local = DesktopAppState::with_config_dir(config_dir);
        reveal_secret_impl(&local, &target_ref)
    })
    .await
    .map_err(|err| format!("读取密钥任务异常：{err}"))?
}

pub fn reveal_secret_impl(
    state: &DesktopAppState,
    target_ref: &str,
) -> Result<RevealSecretReceipt, String> {
    if let Some(KeyOwner::Provider(id)) = KeyOwner::of(target_ref)
        && let Some(provider) = state.load_config().providers.get(id)
    {
        let (value, source) = match find_provider_key(state, id, provider)? {
            Some((key, source)) => (Some(key), source_name(source)),
            None => (None, "none"),
        };
        let mut stored_value = None;
        for name in credential_of(id, provider).names() {
            if let Some(local) = stored_key_in_file(&state.config_dir, name.as_str())? {
                stored_value = Some(local);
                break;
            }
        }
        if stored_value.is_none()
            && let Ok(place) = place_of(state, target_ref)
        {
            for name in place.read() {
                if let Some(local) = stored_key_in_file(&state.config_dir, name)? {
                    stored_value = Some(local);
                    break;
                }
            }
        }
        return Ok(RevealSecretReceipt {
            ok: true,
            value,
            source: source.to_owned(),
            stored_value,
        });
    }
    let place = place_of(state, target_ref)?;
    let mut effective: Option<(String, SecretSource)> = None;
    let mut stored_value: Option<String> = None;
    for key_name in place.read() {
        if effective.is_none()
            && let Some(found) = key_in_use(&state.config_dir, key_name)?
        {
            effective = Some(found);
        }
        if stored_value.is_none()
            && let Some(local) = stored_key_in_file(&state.config_dir, key_name)?
        {
            stored_value = Some(local);
        }
    }
    if let Some((key, source)) = effective {
        return Ok(RevealSecretReceipt {
            ok: true,
            value: Some(key),
            source: source_name(source).to_owned(),
            stored_value,
        });
    }
    Ok(RevealSecretReceipt {
        ok: true,
        value: None,
        source: "none".to_owned(),
        stored_value,
    })
}

/// Deletes a key. What it is for stops asking for it first: a service fails without
/// a key it asks for, and an MCP server is left out of every conversation.
/// A key that another model service, or anything else in the settings, asks for
/// too only stops being the one of this model service.
///
/// # Errors
/// The key is still there and in use.
pub async fn remove_secret(app: &DesktopApp, target_ref: String) -> Result<(), String> {
    let config_dir = app.config_dir.clone();
    // Asked first: the settings are what names the key.
    let place = place_of(app, &target_ref)?;
    if let Some(KeyOwner::Provider(id)) = KeyOwner::of(&target_ref) {
        return remove_key_of_service(app, id).await;
    }
    let owner = KeyOwner::of(&target_ref);
    let named = owner.and_then(|owner| owner.named(&app.load_config()).map(str::to_owned));
    let mut given = Vec::new();
    match owner {
        Some(owner) => {
            name_key(app, owner, None).await?;
        }
        None => given = take_from_servers(app, &place.name).await?,
    }
    let removed = tokio::task::spawn_blocking(move || remove_from(&config_dir, &place))
        .await
        .map_err(|err| format!("移除密钥任务异常：{err}"))?;
    if removed.is_err() {
        match owner {
            Some(owner) => {
                name_key(app, owner, named).await?;
            }
            None => give_to_servers(app, given).await?,
        }
    }
    key_changed(app, owner);
    removed
}

/// An MCP server, a variable of its environment and the key that goes in there.
type GivenKey = (String, String, String);

/// Has no MCP server get the key `name` in a variable, unless this computer's
/// environment has it anyway. What was taken from which.
async fn take_from_servers(app: &DesktopApp, name: &str) -> Result<Vec<GivenKey>, String> {
    let mut given: Vec<GivenKey> = Vec::new();
    for (id, server) in app.load_config().tools.mcp.servers {
        for (variable, key) in server.env_refs {
            if key == name {
                given.push((id.clone(), variable, key));
            }
        }
    }
    let in_environment = std::env::var(name).is_ok_and(|key| !key.trim().is_empty());
    if given.is_empty() || in_environment {
        return Ok(Vec::new());
    }
    change_config(app, |cfg| {
        for (id, variable, key) in &given {
            if let Some(server) = cfg.tools.mcp.servers.get_mut(id)
                && server.env_refs.get(variable) == Some(key)
            {
                server.env_refs.remove(variable);
            }
        }
        Ok(())
    })
    .await?;
    Ok(given)
}

/// Undoes [`take_from_servers`].
async fn give_to_servers(app: &DesktopApp, given: Vec<GivenKey>) -> Result<(), String> {
    if given.is_empty() {
        return Ok(());
    }
    change_config(app, |cfg| {
        for (id, variable, key) in given {
            if let Some(server) = cfg.tools.mcp.servers.get_mut(&id) {
                server.env_refs.entry(variable).or_insert(key);
            }
        }
        Ok(())
    })
    .await?;
    Ok(())
}

async fn remove_key_of_service(app: &DesktopApp, id: &str) -> Result<(), String> {
    let owner = KeyOwner::Provider(id);
    let config = app.readable_config()?;
    let named = owner.named(&config).map(str::to_owned);
    let asked = config
        .providers
        .get(id)
        .map_or(CredentialRef::Keyless, |provider| credential_of(id, provider));
    name_key(app, owner, None).await?;
    let gone = remove_service_key(app, config, id, asked).await;
    if let KeyRemoval::Failed { message } = gone {
        name_key(app, owner, named).await?;
        return Err(message);
    }
    provider_key_changed(app, id);
    // Services of one kind may ask for it by the name of the kind.
    if gone == KeyRemoval::InUse
        && let Some(provider) = app.load_config().providers.get(id)
        && let Some((_, SecretSource::CredentialsFile)) = find_provider_key(app, id, provider)?
    {
        return Err("别处也在用这把密钥，没有删除。".to_owned());
    }
    Ok(())
}

/// What became of the key of a service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum KeyRemoval {
    /// None was kept on this computer.
    Absent,
    Removed,
    /// Left as it is, as asked.
    Kept,
    /// Left as it is: something else in the settings asks for it too.
    InUse,
    /// It is still there.
    Failed { message: String },
}

/// Deletes the key of the service `id`, which asked for it by `asked`, and what is
/// kept under the names that stand for its id. What anything else in `config` asks
/// for stays.
pub(super) async fn remove_service_key(
    state: &DesktopAppState,
    mut config: AppConfig,
    id: &str,
    asked: CredentialRef,
) -> KeyRemoval {
    // What it asks for itself counts for nothing.
    if let Some(provider) = config.providers.get_mut(id) {
        (provider.credential_name, provider.api_key_env) = (None, None);
    }
    let store = EnvFileStore::for_config_dir(&state.config_dir);
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let asked = asked.names().map(|name| (name.as_str().to_owned(), true));
        let own = [Some(default_key_name("PROVIDER", &id)), shared_key_name("PROVIDER", &id)];
        let mut gone = KeyRemoval::Absent;
        for (name, asked) in asked.chain(own.into_iter().flatten().map(|name| (name, false))) {
            match store.lookup(&name) {
                Ok(Some(key)) if !key.expose().trim().is_empty() => {}
                Ok(_) => continue,
                Err(_) => {
                    let message = "读取本机凭据失败，请检查本机凭据文件权限。".to_owned();
                    return KeyRemoval::Failed { message };
                }
            }
            if others_ask_for(&config, &id, &name) {
                if asked {
                    gone = KeyRemoval::InUse;
                }
                continue;
            }
            if store.remove(&name).is_err() {
                let message = "移除密钥失败，请检查本机凭据目录权限。".to_owned();
                return KeyRemoval::Failed { message };
            }
            if gone == KeyRemoval::Absent {
                gone = KeyRemoval::Removed;
            }
        }
        gone
    })
    .await
    .unwrap_or_else(|err| KeyRemoval::Failed {
        message: format!("移除密钥任务异常：{err}"),
    })
}

/// Whether anything in `config` but the service `id` asks for the key `name`.
fn others_ask_for(config: &AppConfig, id: &str, name: &str) -> bool {
    fn holds(value: &serde_json::Value, name: &str) -> bool {
        match value {
            serde_json::Value::String(text) => text == name,
            serde_json::Value::Array(items) => items.iter().any(|item| holds(item, name)),
            serde_json::Value::Object(fields) => fields.values().any(|field| holds(field, name)),
            _ => false,
        }
    }
    // A service may ask by the name its kind stands for, which the settings do not say.
    let by_a_service = config
        .providers
        .iter()
        .filter(|(other, _)| *other != id)
        .any(|(other, provider)| credential_of(other, provider).names().any(|asked| asked.as_str() == name));
    by_a_service || serde_json::to_value(config).map_or(true, |all| holds(&all, name))
}

pub fn remove_secret_impl(state: &DesktopAppState, target_ref: &str) -> Result<(), String> {
    remove_from(&state.config_dir, &place_of(state, target_ref)?)
}

fn remove_from(config_dir: &Path, place: &KeyPlace) -> Result<(), String> {
    let store = EnvFileStore::for_config_dir(config_dir);
    let old = place.old.as_ref().filter(|_| !place.old_is_shared);
    for name in std::iter::once(&place.name).chain(old) {
        store
            .remove(name)
            .map_err(|_| "移除密钥失败，请检查本机凭据目录权限。".to_owned())?;
    }
    Ok(())
}

/// Where a key is kept.
struct KeyPlace {
    /// What it is saved under.
    name: String,
    /// What it may still be under from before: see [`shared_key_name`].
    old: Option<String>,
    /// The settings name the old one, and are to name the new one.
    rename: bool,
    /// Another id has its key under the old name too.
    old_is_shared: bool,
}

impl KeyPlace {
    fn named(name: &str) -> Result<Self, String> {
        Ok(Self {
            name: validate_credential_key_name(name)?,
            old: None,
            rename: false,
            old_is_shared: false,
        })
    }

    fn of(owner: KeyOwner<'_>, config: &AppConfig) -> Result<Self, String> {
        let old = shared_key_name(owner.prefix(), owner.id());
        let names = owner.names(config);
        let named = owner.named(config);
        let rename = named.is_some() && named == old.as_deref();
        if let Some(name) = named.filter(|_| !rename) {
            return Self::named(name);
        }
        let old_is_shared = old.is_some()
            && names
                .iter()
                .any(|(id, name)| *id != owner.id() && *name == old.as_deref());
        Ok(Self {
            old: old.filter(|_| rename || !old_is_shared),
            rename,
            old_is_shared,
            ..Self::named(&default_key_name(owner.prefix(), owner.id()))?
        })
    }

    /// Where to look for it, the likelier first. While the settings name the old
    /// one, that is the one in use.
    fn read(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str())
            .filter(|_| !self.rename)
            .chain(self.old.as_deref())
    }
}

fn place_of(state: &DesktopAppState, target_ref: &str) -> Result<KeyPlace, String> {
    let target = target_ref.trim();
    if target.is_empty() {
        return Err("凭据目标不能为空。".to_owned());
    }
    if target == "skydive_oauth" {
        return KeyPlace::named(skydive_oauth::OAUTH_TOKEN_REF);
    }
    let config = state.load_config();
    if target == "skydive_relay" {
        let configured = config
            .ui
            .skydive_gateway
            .key_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_GATEWAY_KEY_ENV);
        return KeyPlace::named(configured);
    }
    let Some(owner) = KeyOwner::of(target) else {
        return KeyPlace::named(target);
    };
    if owner.id().is_empty() {
        return Err(format!("{}的标识不能为空。", owner.noun()));
    }
    KeyPlace::of(owner, &config)
}

/// The name the key of `id` is stored under while its settings name no other.
/// `prefix` is `PROVIDER`, `TTS` or `MCP`.
#[must_use]
pub fn default_key_name(prefix: &str, id: &str) -> String {
    let ascii: String = id.chars().filter(char::is_ascii).collect();
    let segment = key_segment(&ascii);
    if id.is_ascii() {
        return format!("{prefix}_{segment}_API_KEY");
    }
    let [a, b, c, d, ..] = <[u8; 32]>::from(Sha256::digest(id.as_bytes()));
    format!("{prefix}_{segment}_{a:02X}{b:02X}{c:02X}{d:02X}_API_KEY")
}

/// What [`default_key_name`] was once for an id that is not ASCII. Others of the
/// same length had it too, so a key is only still read from there.
#[must_use]
pub fn shared_key_name(prefix: &str, id: &str) -> Option<String> {
    (!id.is_ascii()).then(|| format!("{prefix}_{}_API_KEY", key_segment(id)))
}

fn key_segment(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_uppercase() } else { '_' })
        .collect();
    if out.is_empty() || out.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        out.insert(0, '_');
    }
    out
}

fn validate_credential_key_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    let mut chars = trimmed.chars();
    let valid_first = chars.next().is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
    let valid_rest = trimmed.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if !valid_first || !valid_rest || trimmed.len() > 100 || contains_secret_literal(trimmed) {
        return Err("凭据名称无效，请使用字母、数字和下划线组成的标识。".to_owned());
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use kiki_dive_contract::TtsProfileConfig;
    use kiki_dive_runtime::config::{McpServerEntryConfig, ProviderConfig};

    use super::*;
    use crate::{
        commands::{export_redacted_diagnostics_inner, masked_gateway_status_from_dir, unix_millis},
        test_support::{next_event, test_app},
    };

    #[tokio::test]
    async fn a_key_that_cannot_be_saved_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        fs::create_dir(dir.path().join("env")).expect("a folder where the key file belongs");
        save_secret(&app, "mcp:files".to_owned(), "sk-abcdef123456".to_owned())
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn an_mcp_server_names_its_key_exactly_while_there_is_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let secret = || "sk-abcdef123456".to_owned();
        let named = |app: &DesktopApp| app.load_config().tools.mcp.servers["files"].credential_ref.clone();
        // Not saved yet: the key waits for it.
        save_secret(&app, "mcp:files".to_owned(), secret()).await.expect("save");
        assert!(app.load_config().tools.mcp.servers.is_empty());

        change_config(&app, |cfg| {
            let server = McpServerEntryConfig {
                name: "文件".to_owned(),
                command: Some("npx".to_owned()),
                ..Default::default()
            };
            cfg.tools.mcp.servers.insert("files".to_owned(), server);
            Ok(())
        })
        .await
        .expect("add the server");
        save_secret(&app, "mcp:files".to_owned(), secret()).await.expect("save");
        assert_eq!(named(&app).as_deref(), Some("MCP_FILES_API_KEY"));

        remove_secret(&app, "mcp:files".to_owned()).await.expect("remove");
        assert_eq!(named(&app), None);
        let left = reveal_secret(&app, "MCP_FILES_API_KEY".to_owned()).await.expect("look");
        assert_eq!(left.value, None);
    }

    #[tokio::test]
    async fn a_key_with_a_name_of_its_own_is_the_one_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        change_config(&app, |cfg| {
            let server = McpServerEntryConfig {
                name: "文件".to_owned(),
                command: Some("npx".to_owned()),
                credential_ref: Some("MY_OWN_FILES_TOKEN".to_owned()),
                ..Default::default()
            };
            cfg.tools.mcp.servers.insert("files".to_owned(), server);
            Ok(())
        })
        .await
        .expect("add the server");
        save_secret(&app, "mcp:files".to_owned(), "sk-abcdef123456".to_owned())
            .await
            .expect("save");

        remove_secret(&app, "mcp:files".to_owned()).await.expect("remove");

        let left = reveal_secret(&app, "MY_OWN_FILES_TOKEN".to_owned()).await.expect("look");
        assert_eq!(left.value, None);
    }

    #[test]
    fn a_key_name_tells_ids_outside_ascii_apart() {
        assert_eq!(default_key_name("TTS", "voice-a"), "TTS_VOICE_A_API_KEY");
        assert_eq!(default_key_name("PROVIDER", "1x"), "PROVIDER__1X_API_KEY");
        assert_eq!(shared_key_name("TTS", "voice-a"), None);
        let ids = ["甲音", "乙音", "甲音a", "甲音b"];
        let names: std::collections::BTreeSet<_> = ids.iter().map(|id| default_key_name("TTS", id)).collect();
        assert_eq!(names.len(), ids.len());
        for name in names {
            validate_credential_key_name(&name).expect("usable");
        }
        assert_eq!(shared_key_name("TTS", "甲音"), shared_key_name("TTS", "乙音"));
    }

    /// Two services from when every id of two Chinese characters had its key
    /// under one name.
    async fn two_services_with_one_key(app: &DesktopApp) -> String {
        let old = shared_key_name("TTS", "甲音").expect("not ASCII");
        save_secret(app, old.clone(), "sk-shared-123456".to_owned()).await.expect("save");
        let named = old.clone();
        change_config(app, |cfg| {
            for id in ["甲音", "乙音"] {
                let profile = TtsProfileConfig {
                    key_ref: Some(named.clone()),
                    ..Default::default()
                };
                cfg.tts_profiles.insert(id.to_owned(), profile);
            }
            Ok(())
        })
        .await
        .expect("add the services");
        old
    }

    async fn key_of(app: &DesktopApp, target: &str) -> Option<String> {
        reveal_secret(app, target.to_owned()).await.expect("look").value
    }

    #[tokio::test]
    async fn a_new_key_no_longer_replaces_the_one_of_another_service() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let old = two_services_with_one_key(&app).await;
        assert_eq!(key_of(&app, "tts:甲音").await.as_deref(), Some("sk-shared-123456"));

        save_secret(&app, "tts:甲音".to_owned(), "sk-first-abcdef".to_owned())
            .await
            .expect("save");

        assert_eq!(key_of(&app, "tts:甲音").await.as_deref(), Some("sk-first-abcdef"));
        assert_eq!(key_of(&app, "tts:乙音").await.as_deref(), Some("sk-shared-123456"));
        let profiles = app.load_config().tts_profiles;
        assert_eq!(profiles["甲音"].key_ref, Some(default_key_name("TTS", "甲音")));
        assert_eq!(profiles["乙音"].key_ref, Some(old));
    }

    #[tokio::test]
    async fn removing_a_key_leaves_the_one_another_service_uses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let old = two_services_with_one_key(&app).await;

        remove_secret(&app, "tts:甲音".to_owned()).await.expect("remove");
        assert_eq!(key_of(&app, "tts:甲音").await, None);
        assert_eq!(app.load_config().tts_profiles["甲音"].key_ref, None);
        assert_eq!(key_of(&app, "tts:乙音").await.as_deref(), Some("sk-shared-123456"));

        remove_secret(&app, "tts:乙音".to_owned()).await.expect("remove");
        assert_eq!(key_of(&app, "tts:乙音").await, None);
        assert_eq!(key_of(&app, &old).await, None);
    }

    /// A speech service whose settings name no key sends none.
    #[tokio::test]
    async fn a_speech_service_names_its_key_exactly_while_there_is_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        change_config(&app, |cfg| {
            for (id, key_ref) in [("alloy", None), ("女声", None), ("echo", Some("MY_VOICE_KEY".to_owned()))] {
                let profile = TtsProfileConfig {
                    key_ref,
                    ..Default::default()
                };
                cfg.tts_profiles.insert(id.to_owned(), profile);
            }
            Ok(())
        })
        .await
        .expect("add the services");
        let named = |id: &str| app.load_config().tts_profiles[id].key_ref.clone();
        for (id, name) in [
            ("alloy", default_key_name("TTS", "alloy")),
            ("女声", default_key_name("TTS", "女声")),
            ("echo", "MY_VOICE_KEY".to_owned()),
        ] {
            let target = format!("tts:{id}");
            save_secret(&app, target.clone(), "sk-voice-123456".to_owned()).await.expect("save");
            assert_eq!(named(id), Some(name));
            assert_eq!(key_of(&app, &target).await.as_deref(), Some("sk-voice-123456"));

            remove_secret(&app, target.clone()).await.expect("remove");
            assert_eq!(named(id), None);
            assert_eq!(key_of(&app, &target).await, None);
        }
    }

    /// A server that asks for a key which is not there never starts.
    #[tokio::test]
    async fn a_variable_of_a_server_goes_with_its_key() {
        const KEY: &str = "MCP_GITHUB_GITHUB_TOKEN";
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        change_config(&app, |cfg| {
            let mut server = McpServerEntryConfig {
                name: "GitHub".to_owned(),
                command: Some("npx".to_owned()),
                ..Default::default()
            };
            for (variable, key) in [("GITHUB_TOKEN", KEY), ("TEAM_ID", "MCP_GITHUB_TEAM_ID"), ("SEARCH", "PATH")] {
                server.env_refs.insert(variable.to_owned(), key.to_owned());
            }
            cfg.tools.mcp.servers.insert("github".to_owned(), server);
            Ok(())
        })
        .await
        .expect("add the server");
        let variables = || {
            let servers = app.load_config().tools.mcp.servers;
            servers["github"].env_refs.keys().cloned().collect::<Vec<_>>()
        };
        let mut events = app.subscribe();
        save_secret(&app, KEY.to_owned(), "ghp-abcdef123456".to_owned()).await.expect("save");
        next_event(&mut events, "the servers to be read again", |event| {
            matches!(event, DesktopEvent::McpConnectionsChanged).then_some(())
        })
        .await;

        remove_secret(&app, KEY.to_owned()).await.expect("remove");
        assert_eq!(variables(), ["SEARCH", "TEAM_ID"]);
        // The environment still has this one.
        remove_secret(&app, "PATH".to_owned()).await.expect("remove");
        assert_eq!(variables(), ["SEARCH", "TEAM_ID"]);
    }

    #[tokio::test]
    async fn a_key_that_could_not_be_removed_is_still_asked_for() {
        const KEY: &str = "MCP_GITHUB_TEAM_ID";
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        change_config(&app, |cfg| {
            let mut server = McpServerEntryConfig {
                name: "GitHub".to_owned(),
                command: Some("npx".to_owned()),
                ..Default::default()
            };
            server.env_refs.insert("TEAM_ID".to_owned(), KEY.to_owned());
            cfg.tools.mcp.servers.insert("github".to_owned(), server);
            let profile = TtsProfileConfig {
                key_ref: Some(default_key_name("TTS", "alloy")),
                ..Default::default()
            };
            cfg.tts_profiles.insert("alloy".to_owned(), profile);
            Ok(())
        })
        .await
        .expect("add what has keys");
        let before = app.load_config();
        fs::create_dir(dir.path().join("env")).expect("a folder where the key file belongs");

        remove_secret(&app, KEY.to_owned()).await.unwrap_err();
        remove_secret(&app, "tts:alloy".to_owned()).await.unwrap_err();

        let after = app.load_config();
        assert_eq!(after.tools.mcp.servers["github"].env_refs, before.tools.mcp.servers["github"].env_refs);
        assert_eq!(after.tts_profiles["alloy"].key_ref, before.tts_profiles["alloy"].key_ref);
    }

    /// A page that asks for the key of a service need not know its name.
    #[tokio::test]
    async fn a_service_whose_id_is_not_ascii_names_its_key_while_there_is_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        change_config(&app, |cfg| {
            let provider = ProviderConfig {
                kind: "openai-compat".to_owned(),
                ..Default::default()
            };
            cfg.providers.insert("本地".to_owned(), provider);
            Ok(())
        })
        .await
        .expect("add the service");
        let named = || {
            let config = app.load_config();
            config.providers["本地"].credential_name.as_ref().map(|name| name.as_str().to_owned())
        };

        save_secret(&app, "provider:本地".to_owned(), "sk-local-123456".to_owned()).await.expect("save");
        assert_eq!(named(), Some(default_key_name("PROVIDER", "本地")));

        remove_secret(&app, "provider:本地".to_owned()).await.expect("remove");
        assert_eq!(named(), None);
        assert_eq!(key_of(&app, "provider:本地").await, None);
    }

    #[test]
    fn save_and_remove_secret_uses_env_store_never_deskdive_toml() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let key_name = format!(
            "DESKDIVE_TEST_RELAY_KEY_{}_{}",
            std::process::id(),
            unix_millis()
        );
        let mut cfg = AppConfig::default();
        cfg.ui.skydive_gateway.enabled = true;
        cfg.ui.skydive_gateway.key_env = Some(key_name.clone());
        state.save_config(&cfg).expect("seed deskdive.toml");

        let secret = "sk-live-verysecret-7b2q";
        let receipt = save_secret_impl(&state, "skydive_relay", secret).expect("save secret");
        assert_eq!(receipt.masked_last4, "...7b2q");
        assert_eq!(receipt.source, "stored");

        let config_text = fs::read_to_string(state.config_path()).expect("read deskdive.toml");
        assert!(
            !config_text.contains(secret),
            "deskdive.toml must never contain the secret"
        );
        assert!(
            !config_text.contains("7b2q"),
            "deskdive.toml must not contain the masked tail either"
        );

        let env_store = EnvFileStore::new(state.config_dir.join("env"));
        let stored = env_store
            .lookup(&key_name)
            .expect("lookup")
            .expect("stored secret");
        assert_eq!(stored.expose(), secret);

        let status = masked_gateway_status_from_dir(&state.config_dir, &state.load_config_checked().0);
        assert_eq!(status.key_source, "stored");
        assert!(status.configured);
        assert_eq!(status.key_masked_last4.as_deref(), Some("...7b2q"));

        remove_secret_impl(&state, "skydive_relay").expect("remove secret");
        assert!(!env_store
            .lookup(&key_name)
            .expect("lookup after remove")
            .is_some_and(|value| value.expose() == secret));
        let config_after = fs::read_to_string(state.config_path()).expect("read deskdive.toml after");
        assert!(!config_after.contains(secret));
    }

    #[test]
    fn a_key_in_the_environment_is_the_one_shown_as_it_is_the_one_used() {
        // A variable every process has.
        const SET: &str = "PATH";
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let mut config = AppConfig::default();
        config.ui.skydive_gateway.key_env = Some(SET.to_owned());
        state.save_config(&config).expect("config");
        save_secret_impl(&state, "skydive_relay", "sk-kept-here-0001").expect("save");

        let shown = reveal_secret_impl(&state, "skydive_relay").expect("reveal");
        assert_eq!((shown.value, shown.source.as_str()), (std::env::var(SET).ok(), "system_env"));
        let status = masked_gateway_status_from_dir(&state.config_dir, &config);
        assert_eq!((status.key_source.as_str(), status.configured), ("system_env", true));
    }

    #[test]
    fn save_secret_and_reveal_secret_round_trip_plaintext_without_writing_toml() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let relay_secret = "sk-cpr-relay-plaintext-reveal-0123456789";
        let provider_secret = "sk-deepseek-plaintext-reveal-abcdef9876";

        let saved = save_secret_impl(&state, "skydive_relay", relay_secret).expect("save relay secret");
        assert_eq!(saved.source, "stored");
        let revealed = reveal_secret_impl(&state, "skydive_relay").expect("reveal relay secret");
        assert!(revealed.ok);
        assert_eq!(revealed.value.as_deref(), Some(relay_secret));
        assert_eq!(revealed.source, "stored");

        // Direct env key name also resolves the exact saved secret.
        let revealed_by_env = reveal_secret_impl(&state, DEFAULT_GATEWAY_KEY_ENV).expect("reveal by env");
        assert_eq!(revealed_by_env.value.as_deref(), Some(relay_secret));
        assert_eq!(revealed_by_env.source, "stored");

        save_secret_impl(&state, "DEEPSEEK_API_KEY", provider_secret).expect("save deepseek key");
        let revealed_ds = reveal_secret_impl(&state, "DEEPSEEK_API_KEY").expect("reveal deepseek key");
        assert_eq!(revealed_ds.value.as_deref(), Some(provider_secret));
        assert_eq!(revealed_ds.source, "stored");

        // Missing key returns ok: true, value: None, source: "none".
        let missing = reveal_secret_impl(&state, "NONEXISTENT_CUSTOM_KEY_999").expect("reveal missing");
        assert!(missing.ok);
        assert!(missing.value.is_none());
        assert_eq!(missing.source, "none");

        // Secrets must never appear in deskdive.toml or redacted diagnostics.
        state.save_config(&AppConfig::default()).expect("save config");
        let toml_raw = fs::read_to_string(state.config_path()).expect("read toml");
        assert!(!toml_raw.contains(relay_secret));
        assert!(!toml_raw.contains(provider_secret));
        let diag = export_redacted_diagnostics_inner(&state).expect("redacted diagnostics");
        assert!(!diag.contains(relay_secret));
        assert!(!diag.contains(provider_secret));
    }

    #[test]
    fn r5_04_reveal_secret_returns_both_env_effective_and_shadowed_stored_value() {
        const SET: &str = "PATH";
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let mut config = AppConfig::default();
        config.ui.skydive_gateway.key_env = Some(SET.to_owned());
        state.save_config(&config).expect("save config");
        save_secret_impl(&state, "skydive_relay", "sk-shadowed-local-0001").expect("save local");

        let shown = reveal_secret_impl(&state, "skydive_relay").expect("reveal");
        assert!(shown.ok);
        assert_eq!(shown.source, "system_env");
        assert_eq!(shown.value, std::env::var(SET).ok());
        assert_eq!(
            shown.stored_value.as_deref(),
            Some("sk-shadowed-local-0001"),
            "R5-04: reveal_secret must expose shadowed local stored_value alongside system_env value"
        );
    }
}
