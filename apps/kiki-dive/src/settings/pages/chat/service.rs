//! A model service as the configuration holds it: its kinds, its names, and what
//! a new one means for the rest.

use std::net::IpAddr;

use kiki_dive_runtime::config::{AppConfig, ProviderCacheConfig, ProviderConfig, RoleRoute};
use kiki_desktop_core::commands::ProviderRole;
use nsh_core::prelude::SharedString;

/// Whether a service of a kind takes a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Needed,
    Optional,
    None,
}

/// A kind of service the page can add.
#[derive(Debug, PartialEq, Eq)]
pub struct Kind {
    pub id: &'static str,
    pub name: &'static str,
    /// On the card that adds one.
    pub card: &'static str,
    pub note: &'static str,
    /// Empty: the user gives it.
    pub endpoint: &'static str,
    /// Filled in to start with.
    pub model: &'static str,
    pub model_hint: &'static str,
    pub key: Key,
}

pub static KINDS: [Kind; 5] = [
    Kind {
        id: "openai-responses",
        name: "OpenAI",
        card: "OpenAI",
        note: "使用自己的密钥",
        endpoint: "https://api.openai.com/v1",
        model: "",
        model_hint: "例如 gpt-5.2",
        key: Key::Needed,
    },
    Kind {
        id: "anthropic",
        name: "Anthropic",
        card: "Anthropic",
        note: "使用自己的密钥",
        endpoint: "https://api.anthropic.com",
        model: "",
        model_hint: "例如 claude-sonnet-4-5",
        key: Key::Needed,
    },
    Kind {
        id: "gemini-http",
        name: "Gemini",
        card: "Gemini",
        note: "使用自己的密钥",
        endpoint: "https://generativelanguage.googleapis.com",
        model: "",
        model_hint: "例如 gemini-2.5-pro",
        key: Key::Needed,
    },
    Kind {
        id: "ollama",
        name: "Ollama 本机",
        card: "Ollama",
        note: "本机服务，无需密钥",
        endpoint: "http://127.0.0.1:11434",
        model: "qwen2.5-vl:32b",
        model_hint: "例如 qwen2.5-vl:32b",
        key: Key::None,
    },
    Kind {
        id: "openai-compat",
        name: "兼容服务",
        card: "自定义兼容服务",
        note: "填写接口地址与密钥",
        endpoint: "",
        model: "",
        model_hint: "输入模型 ID",
        key: Key::Optional,
    },
];

/// The kind saved as `id`; `None` for one written by hand or another program.
pub fn kind(id: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.id == id)
}

pub fn kind_name(id: &str) -> SharedString {
    kind(id).map_or_else(|| id.to_owned().into(), |k| k.name.into())
}

/// A service to choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Service {
    pub id: String,
    pub name: SharedString,
    pub model: SharedString,
}

impl Service {
    fn new(id: &str, provider: &ProviderConfig) -> Self {
        let model = provider.model.clone().unwrap_or_default();
        Self {
            id: id.to_owned(),
            name: shown_name(&provider.kind, provider.display_name.as_deref().unwrap_or(""), &model),
            model: model.into(),
        }
    }
}

/// What a service is called: the name it was given, else its kind and model.
pub fn shown_name(kind: &str, name: &str, model: &str) -> SharedString {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_owned().into();
    }
    match model.trim() {
        "" => kind_name(kind),
        model => format!("{} · {model}", kind_name(kind)).into(),
    }
}

pub fn services(config: &AppConfig) -> Vec<Service> {
    config.providers.iter().map(|(id, p)| Service::new(id, p)).collect()
}

pub fn service(config: &AppConfig, id: &str) -> Option<Service> {
    config.providers.get(id).map(|p| Service::new(id, p))
}

/// Where the service is, saved or by its kind.
pub fn endpoint(provider: &ProviderConfig) -> String {
    provider
        .endpoint
        .clone()
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| kind(&provider.kind).map_or("", |k| k.endpoint).to_owned())
}

/// The thinking effort by its name on the slider; empty for the model's own.
pub fn effort(provider: &ProviderConfig) -> SharedString {
    match (&provider.reasoning_effort, provider.thinking) {
        (Some(effort), _) if !effort.trim().is_empty() => effort.trim().to_owned().into(),
        (_, Some(false)) => "none".into(),
        _ => SharedString::default(),
    }
}

pub fn set_effort(provider: &mut ProviderConfig, effort: &str) {
    provider.thinking = (!effort.is_empty()).then_some(effort != "none");
    provider.reasoning_effort = (!effort.is_empty()).then(|| effort.to_owned());
}

/// A new service of `kind`, not yet named or placed.
pub fn preset(kind: &Kind) -> ProviderConfig {
    let mut provider = ProviderConfig {
        kind: kind.id.to_owned(),
        ..ProviderConfig::default()
    };
    let mut cache = ProviderCacheConfig::default();
    match kind.id {
        "anthropic" => cache.anthropic_breakpoint = Some(true),
        "gemini-http" => cache.gemini_prefix = Some(true),
        "ollama" => cache.keep_alive = Some("5m".to_owned()),
        _ => return provider,
    }
    provider.cache = Some(cache);
    provider
}

/// The model a route has its service run.
pub fn route_model(config: &AppConfig, route: &RoleRoute) -> SharedString {
    match route {
        RoleRoute::WithModel { model, .. } => model.clone().into(),
        RoleRoute::Named(id) => config
            .providers
            .get(id)
            .and_then(|p| p.model.clone())
            .unwrap_or_default()
            .into(),
    }
}

/// Makes `id` the one asked first; the one before it is asked next.
pub fn make_primary(config: &mut AppConfig, id: &str) -> Result<(), String> {
    if !config.providers.contains_key(id) {
        return Err(super::GONE.to_owned());
    }
    let routing = &mut config.routing;
    if routing.brain.provider() == id {
        return Ok(());
    }
    let before = std::mem::replace(&mut routing.brain, RoleRoute::Named(id.to_owned()));
    routing.brain_fallbacks.retain(|r| r.provider() != id);
    if config.providers.contains_key(before.provider())
        && !routing.brain_fallbacks.iter().any(|r| r.provider() == before.provider())
    {
        routing.brain_fallbacks.insert(0, before);
    }
    Ok(())
}

/// The roles of the local service itself, that point at a model service only when
/// something other than this page made them.
pub const LOCAL_ROLES: [ProviderRole; 3] =
    [ProviderRole::Decide, ProviderRole::Motor, ProviderRole::Verify];

pub fn local_role(config: &AppConfig, role: ProviderRole) -> Option<&RoleRoute> {
    match role {
        ProviderRole::Decide => Some(&config.routing.decide),
        ProviderRole::Motor => Some(&config.routing.motor),
        ProviderRole::Verify => Some(&config.routing.verify),
        _ => None,
    }
}

/// Gives a role of the local service back to it.
pub fn reset_local_role(config: &mut AppConfig, role: ProviderRole) {
    let own = AppConfig::default().routing;
    match role {
        ProviderRole::Decide => config.routing.decide = own.decide,
        ProviderRole::Motor => config.routing.motor = own.motor,
        ProviderRole::Verify => config.routing.verify = own.verify,
        _ => {}
    }
}

/// The address as it is saved, or what is wrong with it.
pub fn check_address(typed: &str) -> Result<String, &'static str> {
    const INVALID: &str = "地址格式无效，请以 http:// 或 https:// 开头。";
    let typed = typed.trim();
    if typed.is_empty() {
        return Err("请输入服务地址。");
    }
    let (scheme, rest) = typed.split_once("://").ok_or(INVALID)?;
    let secure = scheme.eq_ignore_ascii_case("https");
    if !secure && !scheme.eq_ignore_ascii_case("http")
        || rest.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(INVALID);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err("请勿在地址中嵌入账号或密码。");
    }
    if rest.contains(['?', '#']) {
        return Err("请去掉地址末尾的查询参数或片段标记。");
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').ok_or(INVALID)?,
        None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
    };
    let port_ok = port.is_empty() || port.strip_prefix(':').is_some_and(|p| p.parse::<u16>().is_ok());
    if host.is_empty() || !port_ok {
        return Err(INVALID);
    }
    if !secure && !near(host) {
        return Err("公网地址请使用 HTTPS；本机及局域网地址允许使用 HTTP。");
    }
    Ok(typed.trim_end_matches('/').to_owned())
}

/// Whether a checked address is on this computer or its network.
pub fn is_near(address: &str) -> bool {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or_default();
    match authority.strip_prefix('[') {
        Some(v6) => near(v6.split(']').next().unwrap_or_default()),
        None => near(authority.split(':').next().unwrap_or_default()),
    }
}

fn near(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host == "localhost" || host.ends_with(".local") || host.ends_with(".lan")
        }
    }
}

/// The key as it is saved, or what is wrong with it.
pub fn check_key(typed: &str) -> Result<String, &'static str> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err("请输入密钥。");
    }
    if typed.chars().any(char::is_whitespace) {
        return Err("只粘贴密钥本身，去掉前缀和空格。");
    }
    if typed.chars().count() < 4 {
        return Err("密钥长度过短，请检查是否粘贴完整。");
    }
    Ok(typed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(ids: &[&str]) -> AppConfig {
        let mut config = AppConfig::default();
        for id in ids {
            config.providers.insert((*id).to_owned(), preset(&KINDS[4]));
        }
        make_primary(&mut config, ids[0]).unwrap();
        config
    }

    fn fallbacks(config: &AppConfig) -> Vec<&str> {
        config.routing.brain_fallbacks.iter().map(RoleRoute::provider).collect()
    }

    #[test]
    fn a_new_primary_is_followed_by_the_one_before() {
        let mut config = with(&["a", "b", "c"]);
        assert_eq!(config.routing.brain.provider(), "a");
        assert!(fallbacks(&config).is_empty());
        make_primary(&mut config, "b").unwrap();
        make_primary(&mut config, "c").unwrap();
        assert_eq!(fallbacks(&config), ["b", "a"]);
        make_primary(&mut config, "a").unwrap();
        assert_eq!(config.routing.brain.provider(), "a");
        assert_eq!(fallbacks(&config), ["c", "b"]);
        assert!(make_primary(&mut config, "gone").is_err());
    }

    #[test]
    fn a_local_role_goes_back_to_the_service_on_this_computer() {
        for role in LOCAL_ROLES {
            let mut config = with(&["a"]);
            let own = local_role(&config, role).unwrap().clone();
            let route = RoleRoute::Named("a".to_owned());
            match role {
                ProviderRole::Decide => config.routing.decide = route,
                ProviderRole::Motor => config.routing.motor = route,
                _ => config.routing.verify = route,
            }
            reset_local_role(&mut config, role);
            assert_eq!(local_role(&config, role), Some(&own));
        }
    }

    #[test]
    fn effort_goes_to_the_configuration_and_back() {
        let mut provider = ProviderConfig::default();
        for effort_name in ["", "none", "low", "max"] {
            set_effort(&mut provider, effort_name);
            assert_eq!(effort(&provider).as_str(), effort_name);
        }
        set_effort(&mut provider, "none");
        assert_eq!(provider.thinking, Some(false));
    }

    #[test]
    fn plain_http_stays_near() {
        for ok in [
            "https://api.example.com/v1",
            "http://localhost:8080",
            "http://192.168.1.4/v1",
            "http://[::1]:8080/v1",
            "http://box.lan",
            "http://100.64.0.3",
        ] {
            assert_eq!(check_address(ok), Ok(ok.to_owned()));
        }
        assert_eq!(check_address(" http://127.0.0.1:1/v1/ ").unwrap(), "http://127.0.0.1:1/v1");
        for bad in [
            "",
            "api.example.com",
            "ftp://box.lan",
            "http://",
            "http://api.example.com",
            "http://127.0.0.1.example.com",
            "https://me:pw@example.com",
            "http://example.com\\@127.0.0.1",
            "https://example.com/v1?key=1",
            "https://example.com:port",
            "https://exa mple.com",
        ] {
            assert!(check_address(bad).is_err(), "{bad}");
        }
        assert!(is_near("http://[fe80::1]:80/v1") && !is_near("https://api.example.com"));
    }

    #[test]
    fn a_key_with_its_header_is_refused() {
        assert_eq!(check_key(" abcd ").unwrap(), "abcd");
        for bad in ["", "abc", "Bearer abcdef"] {
            assert!(check_key(bad).is_err());
        }
    }
}
