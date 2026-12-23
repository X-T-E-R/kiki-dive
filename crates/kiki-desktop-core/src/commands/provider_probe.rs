//! Asking a provider for its models.

use std::{fmt, time::Duration};

use cua_brain::key_ref::KeyRef;

use super::{DesktopAppState, find_provider_key, key_in_use, route_of};

const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

fn resolve_credential_ref_name(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let key_ref = KeyRef::new(trimmed).map_err(|_| "凭据名称无效，请使用字母、数字和下划线组成的标识。".to_owned())?;
    Ok(Some(key_ref.as_str().to_owned()))
}

pub(crate) fn is_loopback_http_url(raw: &str) -> bool {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1" || h == "[::1]")
}

/// A service to ask for its models: a saved one, or one still being entered.
/// What is given here wins over what is saved.
#[derive(Clone, Default)]
pub struct ModelProbe {
    pub provider_id: Option<String>,
    pub kind: Option<String>,
    pub endpoint: Option<String>,
    /// The key itself, before it is saved.
    pub key: Option<String>,
    /// The name of a saved key or of an environment variable.
    pub key_env: Option<String>,
}

/// Why a service did not list its models.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// It answered, but not to this key, or not without one.
    KeyRejected {
        status: u16,
    },
    Failed(String),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyRejected { status } => write!(f, "密钥被拒绝（状态码 {status}）。"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<String> for ProbeError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Asks a service which models it offers.
///
/// Only the keys of `provider_id` are ever sent: another service may live at the
/// same address with a key of its own.
pub async fn probe_provider_models(state: &DesktopAppState, probe: ModelProbe) -> Result<Vec<String>, ProbeError> {
    let given = |value: Option<String>| value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let (config, _, load_error) = state.load_config_checked();
    if let Some(err) = load_error {
        return Err(err.into());
    }
    let saved = match given(probe.provider_id) {
        Some(id) => config.providers.get(&id).map(|provider| (id, provider)),
        None => None,
    };
    let route = saved.as_ref().and_then(|(id, provider)| route_of(id, provider).ok());
    let endpoint = given(probe.endpoint)
        .or_else(|| route.as_ref().map(|route| route.endpoint.as_str().to_owned()))
        .ok_or_else(|| "请先填写接口地址。".to_owned())?;
    let url = url::Url::parse(&endpoint).map_err(|_| "接口地址格式无效。".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("仅支持 http 或 https 接口地址".to_owned().into());
    }
    if config.local_only && !is_loopback_http_url(&endpoint) {
        return Err("当前处于仅本地模式，已阻止探测非本机模型接口。".to_owned().into());
    }
    let mut key = given(probe.key);
    if key.is_none()
        && let Some(name) = resolve_credential_ref_name(probe.key_env.as_deref())?
    {
        key = key_in_use(&state.config_dir, &name)?.map(|(key, _)| key);
    }
    if key.is_none()
        && let Some((id, provider)) = &saved
    {
        key = find_provider_key(state, id, provider)?.map(|(key, _)| key);
    }
    let kind = given(probe.kind)
        .or_else(|| saved.as_ref().map(|(_, provider)| provider.kind.clone()))
        .unwrap_or_default();
    ask_for_models(&url, &endpoint, &kind, key).await
}

async fn ask_for_models(
    url: &url::Url,
    endpoint: &str,
    kind: &str,
    key: Option<String>,
) -> Result<Vec<String>, ProbeError> {
    let kind = kind.to_ascii_lowercase();
    let host_is = |host: &str| url.host_str().is_some_and(|h| h.eq_ignore_ascii_case(host));
    let is_anthropic = kind.contains("anthropic") || host_is("api.anthropic.com");
    let is_gemini = kind.contains("gemini") || kind.contains("google") || host_is("generativelanguage.googleapis.com");
    let base = endpoint.trim_end_matches('/');
    let is_ollama = url.port() == Some(11434) && (host_is("127.0.0.1") || host_is("localhost"));
    let target = if is_gemini && !base.contains("/openai") {
        if base.ends_with("/v1beta") || base.ends_with("/v1") {
            format!("{base}/models")
        } else {
            format!("{base}/v1beta/models")
        }
    } else if base.ends_with("/v1") || base.contains("/v1/") {
        format!("{base}/models")
    } else if is_ollama {
        format!("{base}/api/tags")
    } else {
        format!("{base}/v1/models")
    };

    let client = reqwest::Client::builder()
        .timeout(PROBE_HTTP_TIMEOUT)
        .build()
        .map_err(|_| "初始化探测客户端失败。".to_owned())?;
    let mut req = client.get(&target);
    if let Some(key) = key {
        if is_anthropic {
            req = req.header("x-api-key", key).header("anthropic-version", "2023-06-01");
        } else if is_gemini && !base.contains("/openai") {
            req = req.header("x-goog-api-key", key);
        } else {
            req = req.bearer_auth(key);
        }
    }
    let resp = req
        .send()
        .await
        .map_err(|err| format!("无法连接模型服务：{}", network_error_summary(&err)))?;
    match resp.status().as_u16() {
        200..=299 => {}
        status @ (401 | 403) => return Err(ProbeError::KeyRejected { status }),
        status => return Err(format!("模型列表接口返回状态码 {status}").into()),
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| "解析模型列表响应失败，响应不是有效的 JSON。".to_owned())?;
    let list = |key: &str, id: &str| {
        let models = body.get(key)?.as_array()?;
        let ids = models
            .iter()
            .filter_map(|model| Some(model.get(id)?.as_str()?.to_owned()));
        Some(ids.collect::<Vec<_>>())
    };
    let ids: Vec<String> = list("data", "id")
        .or_else(|| list("models", "name"))
        .unwrap_or_default()
        .into_iter()
        .map(|id| id.strip_prefix("models/").map(ToOwned::to_owned).unwrap_or(id))
        .collect();
    if ids.is_empty() {
        return Err("接口已响应但未返回可用模型列表".to_owned().into());
    }
    Ok(ids)
}

fn network_error_summary(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "连接超时，请检查网络或服务地址。"
    } else if err.is_connect() {
        "无法建立连接，请检查服务地址与网络。"
    } else {
        "请求未完成，请稍后重试。"
    }
}

#[cfg(test)]
mod tests {
    use deskdive::config::{AppConfig, CredentialsStore, EnvFileStore, ProviderConfig, SecretValue};

    use super::*;
    use crate::{commands::default_key_name, test_support::TestHttpServer};

    #[tokio::test]
    async fn probe_uses_saved_private_key_without_local_only_police_and_redacts_errors() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = AppConfig::default();
        cfg.local_only = true;
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.save_config(&cfg).expect("save local_only config");

        let server = TestHttpServer::start(200, r#"{"data":[{"id":"local-model"}]}"#);
        let key_name = format!(
            "DESKDIVE_TEST_PROBE_KEY_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let secret = "sk-private-file-probe-5678";
        EnvFileStore::new(state.config_dir.join("env"))
            .store(&key_name, &SecretValue::new(secret))
            .expect("store private key");
        let models = probe_provider_models(
            &state,
            ModelProbe {
                endpoint: Some(format!("{}/v1", server.url)),
                key_env: Some(key_name),
                ..ModelProbe::default()
            },
        )
        .await
        .expect("probe must not be blocked by local_only on a user-clicked button");
        assert_eq!(models, vec!["local-model".to_string()]);
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "expected exactly one probe request");
        assert!(
            requests[0].starts_with("GET /v1/models "),
            "request line: {}",
            requests[0]
        );
        assert!(
            requests[0].to_ascii_lowercase().contains(&format!("bearer {secret}")),
            "request must carry saved private credential: {}",
            requests[0]
        );

        let failing = TestHttpServer::start(401, r#"{"error":"sk-leak-body-should-not-appear"}"#);
        let err = probe_provider_models(
            &state,
            ModelProbe {
                endpoint: Some(format!("{}/v1", failing.url)),
                ..ModelProbe::default()
            },
        )
        .await
        .expect_err("401 must surface honest failure");
        assert_eq!(err, ProbeError::KeyRejected { status: 401 });
        let err = err.to_string();
        assert!(!err.contains(&failing.url));
        assert!(!err.contains("sk-leak-body-should-not-appear"));
    }

    #[tokio::test]
    async fn two_services_at_one_address_are_asked_with_their_own_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let server = TestHttpServer::start(200, r#"{"data":[{"id":"m"}]}"#);
        let mut config = AppConfig::default();
        for id in ["first", "second"] {
            config.providers.insert(
                id.to_owned(),
                ProviderConfig {
                    kind: "openai-compat".to_owned(),
                    endpoint: Some(format!("{}/v1", server.url)),
                    model: Some("m".to_owned()),
                    credential_name: Some(KeyRef::new(default_key_name("PROVIDER", id)).expect("name")),
                    ..ProviderConfig::default()
                },
            );
        }
        state.save_config(&config).expect("save");
        crate::commands::save_secret_impl(&state, "provider:first", "sk-of-the-first-one").expect("key");
        crate::commands::save_secret_impl(&state, "provider:second", "sk-of-the-second-one").expect("key");

        let ask = |provider_id: Option<&str>| ModelProbe {
            provider_id: provider_id.map(ToOwned::to_owned),
            endpoint: Some(format!("{}/v1", server.url)),
            ..ModelProbe::default()
        };
        probe_provider_models(&state, ask(Some("second")))
            .await
            .expect("models");
        probe_provider_models(&state, ask(None)).await.expect("models");

        let requests = server.requests();
        assert!(requests[0].contains("sk-of-the-second-one"), "{}", requests[0]);
        assert!(
            !requests[1].to_ascii_lowercase().contains("authorization"),
            "{}",
            requests[1]
        );
    }
}
