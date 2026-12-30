//! Asking a provider for its models.

use cua_brain::key_ref::KeyRef;
pub use cua_brain::provider_probe::{ProbeError, is_loopback_http_url};

use super::{DesktopAppState, find_provider_key, key_in_use, route_of};

fn resolve_credential_ref_name(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let key_ref = KeyRef::new(trimmed).map_err(|_| "凭据名称无效，请使用字母、数字和下划线组成的标识。".to_owned())?;
    Ok(Some(key_ref.as_str().to_owned()))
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
    cua_brain::provider_probe::probe_endpoint_models(&endpoint, &kind, key, config.local_only).await
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::config::{AppConfig, CredentialsStore, EnvFileStore, ProviderConfig, SecretValue};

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
