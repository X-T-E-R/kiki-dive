//! The SkyDive relay, and the Codex sign-in and usage.

use std::path::Path;

use cua_brain::{
    key_ref::{KeyRef, KeyRefStore, SecretValue as KeyRefSecretValue},
    skydive::cpr_http::{CprClientConfig, CprError, CprHttpClient, SkydiveMediaMode as CprMediaMode},
};
use kiki_dive_contract::mask_secret_last4;
use kiki_dive_runtime::config::{AppConfig, EnvFileStore, SkydiveAccessMethod, SkydiveMediaMode};
use serde::{Deserialize, Serialize};

use super::{
    DesktopAppState, change_config_impl, desktop_key_store, is_loopback_http_url, iso8601_from_unix_secs, key_in_use,
    source_name,
};
use crate::{
    host::DesktopApp,
    skydive_oauth::{self, ServiceAccess, SkydiveLoginCompleteReceipt, SkydiveLoginStartReceipt},
};

pub(super) const DEFAULT_GATEWAY_KEY_ENV: &str = "CPR_SKYDIVE_CLIENT_KEY";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaskedGatewayStatus {
    pub enabled: bool,
    pub base_url: String,
    pub media_mode: String,
    pub key_env: Option<String>,
    pub key_masked_last4: Option<String>,
    pub configured: bool,
    pub key_source: String,
    pub oauth_account_ref: Option<String>,
    pub oauth_account_display: Option<String>,
    pub oauth_plan_type: Option<String>,
    pub oauth_signed_in: bool,
    /// Whether the service takes the account; `None` when none is signed in.
    pub oauth_service: Option<ServiceAccess>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydiveVerifyReceipt {
    pub ok: bool,
    pub http_status: Option<u16>,
    pub echoed_media_mode: Option<String>,
    pub message: Option<String>,
    pub suggest_service_default: bool,
    /// What of the settings that were saved the running service did not take.
    pub not_applied: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydiveUsageReceipt {
    pub rate_limit_reached: bool,
    pub rate_limit_reached_type: Option<String>,
    pub blocked_model_slug: Option<String>,
    pub limit_window_seconds: Option<u64>,
    pub reset_at: Option<String>,
    pub secondary_used_percent: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydivePrimaryDotReceipt {
    pub available: bool,
    pub account_binding_id: Option<String>,
}

pub(super) fn masked_gateway_status_from_dir(config_dir: &Path, config: &AppConfig) -> MaskedGatewayStatus {
    let key_env = config.ui.skydive_gateway.key_env.clone();
    let effective_key_name = key_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_GATEWAY_KEY_ENV);
    let env_snapshot = EnvFileStore::for_config_dir(config_dir)
        .load_snapshot()
        .ok();
    let (raw_key, key_source) = match key_in_use(config_dir, effective_key_name) {
        Ok(Some((key, source))) => (Some(key), source_name(source)),
        Ok(None) | Err(_) => (None, "none"),
    };
    let oauth_account_ref = config
        .skydive
        .account_ref
        .clone()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let (oauth_account_display, oauth_plan_type) =
        skydive_oauth::oauth_display_metadata_from_snapshot(env_snapshot.as_ref());
    let oauth_signed_in =
        skydive_oauth::oauth_signed_in_from_snapshot(env_snapshot.as_ref());
    MaskedGatewayStatus {
        enabled: config.ui.skydive_gateway.enabled,
        base_url: config.ui.skydive_gateway.base_url.clone(),
        media_mode: serde_json::to_value(config.ui.skydive_gateway.media_mode)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "service_default".to_owned()),
        key_env,
        key_masked_last4: raw_key.as_deref().map(mask_secret_last4),
        configured: raw_key.is_some(),
        key_source: key_source.to_owned(),
        oauth_account_ref,
        oauth_account_display,
        oauth_plan_type,
        oauth_signed_in,
        oauth_service: skydive_oauth::stored_service_access(env_snapshot.as_ref()),
    }
}

fn gateway_media_mode_text(mode: SkydiveMediaMode) -> &'static str {
    match mode {
        SkydiveMediaMode::CprRelay => "cpr_relay",
        SkydiveMediaMode::Direct => "direct",
        SkydiveMediaMode::ServiceDefault => "service_default",
    }
}

fn parse_media_mode_selection(raw: &str) -> Result<Option<CprMediaMode>, String> {
    match raw.trim() {
        "direct" => Ok(Some(CprMediaMode::Direct)),
        "cpr_relay" => Ok(Some(CprMediaMode::CprRelay)),
        "service_default" => Ok(None),
        _ => Err("不支持的传输方式，请选择有效的传输选项。".to_owned()),
    }
}

fn resolve_gateway_key_name(key_env: Option<&str>) -> String {
    key_env
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_GATEWAY_KEY_ENV)
        .to_owned()
}

fn resolve_gateway_secret(
    state: &DesktopAppState,
    config: &AppConfig,
) -> Result<String, String> {
    let key_name = resolve_gateway_key_name(config.ui.skydive_gateway.key_env.as_deref());
    key_in_use(&state.config_dir, &key_name)?
        .map(|(key, _)| key)
        .ok_or_else(|| "尚未保存中转服务密钥，请先在设置中填写并保存密钥。".to_owned())
}

fn build_cpr_client(
    _state: &DesktopAppState,
    _config: &AppConfig,
    base_url: &str,
    media_mode_text: &str,
    secret: String,
) -> Result<CprHttpClient, String> {
    let mut client_config = CprClientConfig::new(secret).with_base_url(base_url);
    client_config = match parse_media_mode_selection(media_mode_text)? {
        Some(mode) => client_config.with_media_mode(mode),
        None => client_config.with_gateway_default_media_mode(),
    };
    CprHttpClient::new(client_config).map_err(|err| map_cpr_error(&err))
}

fn configured_cpr_client(state: &DesktopAppState) -> Result<CprHttpClient, String> {
    let (config, _legacy, _) = state.load_config_checked();
    let gateway = &config.ui.skydive_gateway;
    let base_url = gateway.base_url.trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        return Err("尚未配置中转服务地址，请先在设置中填写服务地址。".to_owned());
    }
    if config.local_only && !is_loopback_http_url(&base_url) {
        return Err("当前处于仅本地模式，已阻止访问外部中转服务。".to_owned());
    }
    let secret = resolve_gateway_secret(state, &config)?;
    let mode_text = gateway_media_mode_text(gateway.media_mode);
    build_cpr_client(state, &config, &base_url, mode_text, secret)
}

fn map_cpr_error(err: &CprError) -> String {
    if let Some(status) = err.status() {
        return match status {
            401 | 403 => "中转服务拒绝了当前凭据，请检查密钥是否正确。".to_owned(),
            404 => "未找到中转服务接口，请检查服务地址是否正确。".to_owned(),
            429 => "中转服务当前请求过于频繁，请稍后重试。".to_owned(),
            500..=599 => "中转服务暂时不可用，请稍后重试。".to_owned(),
            other => format!("中转服务返回状态码 {other}。"),
        };
    }
    let code = err.code().unwrap_or("").to_ascii_lowercase();
    if code.contains("timeout") {
        "连接中转服务超时，请检查网络后重试。".to_owned()
    } else if code.contains("network") || code.contains("transport") || code.contains("connect") {
        "无法连接中转服务，请检查网络或服务地址。".to_owned()
    } else if code.contains("credential") || code.contains("secret") || code.contains("key") {
        "中转服务凭据无效，请重新保存密钥。".to_owned()
    } else if code.contains("media_mode") {
        "当前传输方式不被中转服务支持，请改用其他传输方式或跟随服务。".to_owned()
    } else {
        "中转服务配置无效，请检查服务地址与传输方式。".to_owned()
    }
}

fn relay_failure(message: impl Into<String>) -> SkydiveVerifyReceipt {
    SkydiveVerifyReceipt {
        ok: false,
        http_status: None,
        echoed_media_mode: None,
        message: Some(message.into()),
        suggest_service_default: false,
        not_applied: Vec::new(),
    }
}

/// Asks the relay whether it takes the key. With `commit_on_success` the address,
/// the media mode and the key are saved then, as any change of the settings.
pub async fn verify_skydive_relay(
    app: &DesktopApp,
    base_url: Option<String>,
    media_mode: Option<String>,
    candidate_secret: Option<String>,
    commit_on_success: Option<bool>,
) -> Result<SkydiveVerifyReceipt, String> {
    Ok(
        verify_skydive_relay_impl(
            app,
            Some(app),
            base_url,
            media_mode,
            candidate_secret,
            commit_on_success,
        )
        .await,
    )
}

pub async fn verify_skydive_relay_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    base_url: Option<String>,
    media_mode: Option<String>,
    candidate_secret: Option<String>,
    commit_on_success: Option<bool>,
) -> SkydiveVerifyReceipt {
    let (config, _legacy, _) = state.load_config_checked();
    let gateway = &config.ui.skydive_gateway;
    let configured_base = gateway.base_url.trim().trim_end_matches('/').to_owned();
    let requested_base = base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| configured_base.clone());
    if requested_base.is_empty() {
        return relay_failure("尚未配置中转服务地址，请先在设置中填写服务地址。");
    }
    let mode_text = media_mode
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| gateway_media_mode_text(gateway.media_mode).to_owned());
    let mode_option = match parse_media_mode_selection(&mode_text) {
        Ok(mode) => mode,
        Err(message) => return relay_failure(message),
    };
    let candidate = candidate_secret
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    if let Some(value) = &candidate {
        if value.chars().any(char::is_control) {
            return relay_failure("密钥只能包含单行可见字符。");
        }
    }
    let base_changed = requested_base != configured_base;
    let secret = if let Some(value) = candidate.clone() {
        value
    } else if base_changed {
        return relay_failure(
            "更换服务地址时必须同时提供新的服务密钥进行验证，不会向未验证的新地址发送已保存的密钥。",
        );
    } else {
        match resolve_gateway_secret(state, &config) {
            Ok(secret) => secret,
            Err(message) => return relay_failure(message),
        }
    };
    let mode_is_default = mode_option.is_none();
    let client = match build_cpr_client(state, &config, &requested_base, &mode_text, secret) {
        Ok(client) => client,
        Err(message) => return relay_failure(message),
    };
    match client.fetch_wham_usage().await {
        Ok(_) => {
            let mut message = if mode_is_default {
                "中转服务认证通过，密钥有效；连接后将采用服务默认的传输方式。".to_owned()
            } else {
                "中转服务认证通过，密钥有效；实际传输方式将在建立会话时确认。".to_owned()
            };
            let mut not_applied = Vec::new();
            if commit_on_success == Some(true) {
                let candidate = candidate.as_deref();
                match commit_verified_relay(state, app, &config, &requested_base, &mode_text, candidate).await {
                    Ok(left) => not_applied = left,
                    Err(message) => return relay_failure(message),
                }
            }
            if !not_applied.is_empty() {
                message.push_str(&format!("设置已保存，但运行中的服务还没用上：{}", not_applied.join("；")));
            }
            SkydiveVerifyReceipt {
                ok: true,
                http_status: None,
                echoed_media_mode: None,
                message: Some(message),
                suggest_service_default: false,
                not_applied,
            }
        }
        Err(err) => {
            let code = err.code().unwrap_or("");
            let suggest_service_default = !mode_is_default
                && matches!(code, "invalid_media_mode" | "media_mode_override_disabled");
            SkydiveVerifyReceipt {
                ok: false,
                http_status: err.status(),
                echoed_media_mode: None,
                message: Some(map_cpr_error(&err)),
                suggest_service_default,
                not_applied: Vec::new(),
            }
        }
    }
}

/// Returns what the running service did not take.
async fn commit_verified_relay(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    current: &AppConfig,
    requested_base: &str,
    mode_text: &str,
    candidate: Option<&str>,
) -> Result<Vec<String>, String> {
    let key_name = resolve_gateway_key_name(current.ui.skydive_gateway.key_env.as_deref());
    let key_ref = KeyRef::new(&key_name)
        .map_err(|_| "凭据名称无效，请使用字母、数字和下划线组成的标识。".to_owned())?;
    let store = desktop_key_store(&state.config_dir);
    let previous = store
        .lookup(&key_ref)
        .map_err(|_| "读取本机凭据失败，请检查本机凭据文件权限。".to_owned())?;
    if let Some(secret) = candidate {
        store
            .store(&key_ref, &KeyRefSecretValue::new(secret.to_owned()))
            .map_err(|_| "保存密钥失败，请检查本机凭据目录权限。".to_owned())?;
    }
    let saved = change_config_impl(state, app, |config| {
        config.ui.skydive_gateway.base_url = requested_base.to_owned();
        config.ui.skydive_gateway.media_mode = match mode_text {
            "direct" => SkydiveMediaMode::Direct,
            "cpr_relay" => SkydiveMediaMode::CprRelay,
            _ => SkydiveMediaMode::ServiceDefault,
        };
        Ok(())
    })
    .await
    .and_then(|receipt| {
        let relevant: Vec<_> = receipt
            .rejected
            .iter()
            .filter(|f| f.path.starts_with("ui.skydive_gateway"))
            .cloned()
            .collect();
        if relevant.is_empty() {
            Ok(receipt)
        } else {
            Err(super::rejection(&relevant))
        }
    });
    match saved {
        Ok(receipt) => Ok(receipt.not_applied),
        Err(err) => {
            if candidate.is_some() {
                let rollback = match previous {
                    Some(secret) => store.store(&key_ref, &secret),
                    None => store.remove(&key_ref),
                };
                let _ = rollback;
            }
            Err(err)
        }
    }
}

/// Asks the service of `access_method` whether it takes what is saved. For the
/// account that is signed in the answer is also remembered and sent as
/// [`DesktopEvent::SkydiveAuth`](crate::DesktopEvent).
pub async fn check_skydive_connection(
    app: &DesktopApp,
    access_method: String,
    base_url: Option<String>,
    media_mode: Option<String>,
) -> Result<SkydiveVerifyReceipt, String> {
    let method = access_method.trim().to_ascii_lowercase();
    match method.as_str() {
        "relay" => Ok(verify_skydive_relay_impl(app, None, base_url, media_mode, None, None).await),
        "local_oauth" => {
            let result = skydive_oauth::check_service_access(app).await;
            Ok(SkydiveVerifyReceipt {
                ok: result.ok,
                http_status: result.http_status,
                echoed_media_mode: None,
                message: Some(result.message),
                suggest_service_default: false,
                not_applied: Vec::new(),
            })
        }
        _ => Ok(relay_failure("不支持的连接方式，请选择本机账号登录或中转服务。")),
    }
}

/// Starts a sign-in in the browser. Progress arrives as
/// [`DesktopEvent::SkydiveAuth`](crate::DesktopEvent).
pub async fn skydive_login_start(
    app: &DesktopApp,
    open_browser: Option<bool>,
) -> Result<SkydiveLoginStartReceipt, String> {
    skydive_oauth::start_login(
        Some(app.clone()),
        app.config_dir.clone(),
        app.oauth_login.clone(),
        open_browser.unwrap_or(true),
    )
    .await
}

/// Finishes a sign-in with the address the browser was sent back to.
pub async fn skydive_login_complete(
    app: &DesktopApp,
    flow_id: Option<String>,
    callback_url: String,
) -> SkydiveLoginCompleteReceipt {
    skydive_oauth::complete_login(
        Some(app.clone()),
        &app.config_dir,
        &app.oauth_login,
        flow_id.as_deref(),
        &callback_url,
    )
    .await
}

/// Gives up a sign-in that waits for the browser. The account that was signed
/// in stays so.
pub fn skydive_login_cancel(app: &DesktopApp) {
    skydive_oauth::cancel_login_and_tell(app);
}

pub async fn skydive_logout(app: &DesktopApp) -> Result<(), String> {
    skydive_oauth::logout(Some(app), &app.config_dir, &app.oauth_login).await
}

const DEFAULT_SKYDIVE_OAUTH_BASE_URL: &str = "https://chatgpt.com";

const SKYDIVE_OAUTH_BASE_URL_ENV: &str = "RUSTCUA_SKYDIVE_OAUTH_BASE_URL";

/// Builds the SkyDive control-plane client according to `skydive.access_method`
/// while strictly enforcing `local_only` against non-loopback targets (P0-22).
async fn configured_skydive_control_client(
    state: &DesktopAppState,
    oauth_base_override: Option<&str>,
) -> Result<CprHttpClient, String> {
    let (config, _legacy, load_err) = state.load_config_checked();
    if load_err.is_some() {
        return Err("配置文件无法读取或格式无效，请先修复配置。".to_owned());
    }
    match config.skydive.access_method {
        SkydiveAccessMethod::LocalOauth => {
            let base_url = oauth_base_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    std::env::var(SKYDIVE_OAUTH_BASE_URL_ENV)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| DEFAULT_SKYDIVE_OAUTH_BASE_URL.to_owned());
            let base_url = base_url.trim_end_matches('/').to_owned();
            if config.local_only && !is_loopback_http_url(&base_url) {
                return Err("当前处于仅本地模式，已阻止访问外部 SkyDive 服务。".to_owned());
            }
            skydive_oauth::renew_sign_in(&state.config_dir).await?;
            if !skydive_oauth::oauth_signed_in(&state.config_dir) {
                return Err("尚未登录有效的本机 OpenAI 账号，请先完成账号登录。".to_owned());
            }
            let token = skydive_oauth::oauth_token(&state.config_dir)
                .ok_or_else(|| "尚未登录本机 OpenAI 账号，请先完成账号登录。".to_owned())?;
            let mode_text = gateway_media_mode_text(config.ui.skydive_gateway.media_mode);
            build_cpr_client(state, &config, &base_url, mode_text, token)
        }
        SkydiveAccessMethod::Relay => configured_cpr_client(state),
    }
}

pub async fn fetch_skydive_usage_impl(
    state: &DesktopAppState,
    oauth_base_override: Option<&str>,
) -> Result<SkydiveUsageReceipt, String> {
    let client = configured_skydive_control_client(state, oauth_base_override).await?;
    let usage = client.fetch_wham_usage().await.map_err(|err| map_cpr_error(&err))?;
    Ok(SkydiveUsageReceipt {
        rate_limit_reached: usage.rate_limit_reached.unwrap_or(false),
        rate_limit_reached_type: usage.rate_limit_reached_type,
        blocked_model_slug: usage.blocked_model_slug,
        limit_window_seconds: usage.limit_window_seconds,
        reset_at: usage.reset_at.map(iso8601_from_unix_secs),
        secondary_used_percent: usage.secondary_window.and_then(|window| window.used_percent),
    })
}

pub async fn fetch_skydive_primary_dot_impl(
    state: &DesktopAppState,
    oauth_base_override: Option<&str>,
) -> Result<SkydivePrimaryDotReceipt, String> {
    let client = configured_skydive_control_client(state, oauth_base_override).await?;
    let dot = client.fetch_primary_dot().await.map_err(|err| map_cpr_error(&err))?;
    Ok(SkydivePrimaryDotReceipt {
        available: dot.available,
        account_binding_id: dot.aeon_id,
    })
}

pub async fn fetch_skydive_usage(state: &DesktopAppState) -> Result<SkydiveUsageReceipt, String> {
    fetch_skydive_usage_impl(&state, None).await
}

pub async fn fetch_skydive_primary_dot(
    state: &DesktopAppState,
) -> Result<SkydivePrimaryDotReceipt, String> {
    fetch_skydive_primary_dot_impl(&state, None).await
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::commands::save_secret_impl;
    use crate::host::DesktopEvent;
    use crate::test_support::{TestHttpServer, next_event, test_app};

    #[tokio::test]
    async fn relay_verify_tests_candidate_in_memory_and_commits_only_after_success() {
        let server_a = TestHttpServer::start(401, r#"{"error":"bad key"}"#);
        let server_b = TestHttpServer::start(200, r#"{}"#);
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let key_name = format!(
            "DESKDIVE_TEST_RELAY_COMMIT_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let source = format!(
            "local_only = true\nversion = 1\n\n[routing]\n\n[ui.skydive_gateway]\nenabled = true\nbase_url = \"{}\"\nmedia_mode = \"cpr_relay\"\nkey_env = \"{}\"\n",
            server_a.url, key_name
        );
        fs::write(state.config_path(), source).expect("seed gateway config");
        let old_secret = "sk-old-secret-1111";
        save_secret_impl(&state, "skydive_relay", old_secret).expect("save old secret");
        let env_store = EnvFileStore::new(state.config_dir.join("env"));

        // 1) New base_url without a candidate secret is refused before any egress.
        let refused = verify_skydive_relay_impl(
            &state,
            None,
            Some(server_b.url.clone()),
            Some("direct".into()),
            None,
            Some(true),
        )
        .await;
        assert!(!refused.ok);
        let message = refused.message.unwrap_or_default();
        assert!(
            message.contains("更换服务地址") && message.contains("服务密钥"),
            "message: {message}"
        );
        assert!(
            server_b.requests().is_empty(),
            "must not send saved secret to an unverified new base_url"
        );
        assert_eq!(
            env_store
                .lookup(&key_name)
                .expect("lookup old secret")
                .expect("stored old secret")
                .expose(),
            old_secret
        );
        assert_eq!(state.load_config().ui.skydive_gateway.base_url, server_a.url);

        // 2) Bad candidate is tested in memory against A (401) and never persisted.
        let failed = verify_skydive_relay_impl(
            &state,
            None,
            Some(server_a.url.clone()),
            Some("direct".into()),
            Some("sk-bad-new-2222".into()),
            Some(true),
        )
        .await;
        assert!(!failed.ok);
        assert_eq!(failed.http_status, Some(401));
        let a_requests = server_a.requests();
        assert_eq!(a_requests.len(), 1);
        assert!(
            a_requests[0]
                .to_ascii_lowercase()
                .contains("bearer sk-bad-new-2222"),
            "candidate secret must be sent: {}",
            a_requests[0]
        );
        assert_eq!(
            env_store
                .lookup(&key_name)
                .expect("lookup after failed verify")
                .expect("stored old secret")
                .expose(),
            old_secret
        );
        let after_fail = state.load_config();
        assert_eq!(after_fail.ui.skydive_gateway.base_url, server_a.url);
        assert_eq!(after_fail.ui.skydive_gateway.media_mode, SkydiveMediaMode::CprRelay);

        // 3) Good candidate + commit persists secret + base_url/media_mode cleanly.
        let ok = verify_skydive_relay_impl(
            &state,
            None,
            Some(server_b.url.clone()),
            Some("direct".into()),
            Some("sk-good-new-3333".into()),
            Some(true),
        )
        .await;
        assert!(ok.ok, "verify should succeed: {:?}", ok.message);
        assert!(ok.message.unwrap_or_default().contains("认证通过"));
        let b_requests = server_b.requests();
        assert_eq!(b_requests.len(), 1);
        assert!(
            b_requests[0].starts_with("GET /backend-api/wham/usage"),
            "request line: {}",
            b_requests[0]
        );
        assert!(b_requests[0]
            .to_ascii_lowercase()
            .contains("bearer sk-good-new-3333"));
        assert_eq!(
            env_store
                .lookup(&key_name)
                .expect("lookup committed secret")
                .expect("committed secret")
                .expose(),
            "sk-good-new-3333"
        );
        let updated = state.load_config();
        assert_eq!(updated.ui.skydive_gateway.base_url, server_b.url);
        assert_eq!(updated.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);
        let raw = fs::read_to_string(state.config_path()).expect("read config");
        assert!(!raw.contains("sk-good-new-3333"), "secret must never enter TOML");

        // The usage client shares the same configured relay and is not blocked by local_only.
        let client = configured_cpr_client(&state).expect("configured relay client must not be blocked by local_only");
        let usage = client.fetch_wham_usage().await.expect("wham usage over committed relay");
        assert!(usage.rate_limit_reached.is_none());
        assert_eq!(server_b.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_relay_found_good_is_saved_like_any_other_setting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let relay = TestHttpServer::start(200, "{}");
        let mut events = app.subscribe();

        let found = verify_skydive_relay(
            &app,
            Some(relay.url.clone()),
            Some("direct".to_owned()),
            Some("sk-good-relay-0002".to_owned()),
            Some(true),
        )
        .await
        .expect("asked");

        assert!(found.ok, "{:?}", found.message);
        let told = next_event(&mut events, "the new settings", |event| match event {
            DesktopEvent::ConfigChanged(snapshot) => Some(snapshot),
            _ => None,
        })
        .await;
        assert_eq!(told.config.ui.skydive_gateway.base_url, relay.url);
        assert!(told.skydive_status.configured, "with its key");
    }
}
