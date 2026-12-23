//! Codex Desktop OAuth 2.0 (PKCE) sign-in flow for the SkyDive desktop connection panel.
//!
//! Directly transplants the proven Codex Desktop OAuth flow from
//! `codex-proxy-rs/backend/crates/providers/openai/src/credential/{oauth,token_client,types}.rs`:
//! - Official Codex Desktop OAuth client ID, authorize/desktop-auth/token/redirect endpoints,
//!   scope, `surface_stable_id` derivation, and `CodexWireProfile` request headers
//!   (works out of the box with zero required environment variables; env overrides remain
//!   available for offline loopback testing).
//! - Dual callback capture: best-effort local `127.0.0.1:1455` listener AND manual
//!   callback URL paste (`complete_login` / `skydive_login_complete`), matching CPR's
//!   `callback_parts` + constant-time `state` verification.
//! - JWT claims projection (`parse_chatgpt_jwt_claims`) extracting `email`,
//!   `chatgpt_plan_type`, `chatgpt_user_id`, and `chatgpt_account_id`.
//! - Persists secrets exclusively through `EnvFileStore` (never writes tokens into
//!   `deskdive.toml` or redacted diagnostics).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use cua_brain::pkce_oauth::{
    LoopbackCallbackListener, LoopbackSubmissionHandle, PkceCallbackWait, random_oauth_secret,
};
use deskdive::{
    config::{AppConfig, CredentialsStore, EnvFileStore, SecretValue, SkydiveAccessMethod},
    models::ModelError,
};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::{
    commands::{DesktopAppState, change_config, is_loopback_http_url},
    host::{DesktopApp, DesktopEvent},
};

// --- Official Codex Desktop OAuth constants (transplanted from codex-proxy-rs) ---

pub const OFFICIAL_CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const AUTHORIZATION_ENDPOINT: &str = "https://auth.openai.com/oauth/authorize";
pub const DESKTOP_AUTH_ENDPOINT: &str = "https://chatgpt.com/codex/desktop-auth";
pub const OFFICIAL_CODEX_TOKEN_ENDPOINT: &str = "https://auth.openai.com/oauth/token";
pub const OFFICIAL_CODEX_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
pub const AUTHORIZATION_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
const STREAMLINED_LOGIN_QUERY: &str = "codex_streamlined_login";
const NO_UNIVERSAL_LINKS_QUERY: &str = "no_universal_links";
const SURFACE_STABLE_ID_DOMAIN: &[u8] = b"openai/codex-desktop/surface-stable-id/v1\0";
pub const OFFICIAL_OAUTH_CHECK_ENDPOINT: &str = "https://chatgpt.com/backend-api/wham/usage";
const PENDING_TTL_SECS: i64 = 600;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TOKEN_RESPONSE_BYTES: usize = 256 * 1024;
/// A token with less time left than this is renewed before it is used.
const RENEW_BEFORE_SECS: i64 = 600;

// --- Credential store keys (stored exclusively in EnvFileStore, never deskdive.toml) ---

pub const OAUTH_TOKEN_REF: &str = "SKYDIVE_OAUTH_TOKEN";
pub const OAUTH_REFRESH_TOKEN_REF: &str = "SKYDIVE_OAUTH_REFRESH_TOKEN";
pub const OAUTH_ID_TOKEN_REF: &str = "SKYDIVE_OAUTH_ID_TOKEN";
pub const OAUTH_SCOPE_REF: &str = "SKYDIVE_OAUTH_SCOPE";
pub const OAUTH_SERVICE_STATUS_REF: &str = "SKYDIVE_OAUTH_SERVICE_STATUS";
pub const OAUTH_ACCOUNT_EMAIL_REF: &str = "SKYDIVE_OAUTH_EMAIL";
pub const OAUTH_PLAN_TYPE_REF: &str = "SKYDIVE_OAUTH_PLAN_TYPE";
pub const OAUTH_ACCOUNT_ID_REF: &str = "SKYDIVE_OAUTH_ACCOUNT_ID";
/// Stored once the service took the account. Earlier versions stored another value
/// at every sign-in, which proves nothing.
pub const OAUTH_SERVICE_VERIFIED: &str = "verified";
pub const OAUTH_ACCOUNT_REF: &str = "local-oauth";

// --- Optional test / custom endpoint overrides ---

pub const AUTHORIZE_URL_ENV: &str = "RUSTCUA_SKYDIVE_AUTH_URL";
pub const DESKTOP_AUTH_URL_ENV: &str = "RUSTCUA_SKYDIVE_DESKTOP_AUTH_URL";
pub const TOKEN_URL_ENV: &str = "RUSTCUA_SKYDIVE_TOKEN_URL";
pub const CLIENT_ID_ENV: &str = "RUSTCUA_SKYDIVE_CLIENT_ID";
pub const SCOPE_ENV: &str = "RUSTCUA_SKYDIVE_SCOPE";
pub const REDIRECT_URI_ENV: &str = "RUSTCUA_SKYDIVE_REDIRECT_URI";
pub const OAUTH_CHECK_URL_ENV: &str = "RUSTCUA_SKYDIVE_OAUTH_CHECK_URL";
pub const NO_BROWSER_ENV: &str = "RUSTCUA_NO_BROWSER";

// --- Structured auth event statuses shared with the settings UI ---

pub const STATUS_WAITING: &str = "waiting";
pub const STATUS_SIGNED_IN: &str = "signed_in";
pub const STATUS_EXCHANGE_FAILED: &str = "exchange_failed";
pub const STATUS_DENIED: &str = "denied";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUS_TIMED_OUT: &str = "timed_out";
/// Signed in, but the service does not take the account.
pub const STATUS_SERVICE_UNAUTHORIZED: &str = "service_unauthorized";
/// The sign-in there was has run out for good.
pub const STATUS_SIGN_IN_ENDED: &str = "sign_in_ended";

/// Codex Desktop wire identity profile (transplanted from `codex-proxy-rs`).
#[derive(Clone, Debug)]
pub struct CodexWireProfile {
    pub originator: String,
    pub codex_version: String,
    pub desktop_version: String,
    pub os_type: String,
    pub os_version: String,
    pub arch: String,
    pub terminal: String,
}

impl Default for CodexWireProfile {
    fn default() -> Self {
        Self {
            originator: "Codex Desktop".to_owned(),
            codex_version: "0.153.4".to_owned(),
            desktop_version: "26.901.51231".to_owned(),
            os_type: "Mac OS".to_owned(),
            os_version: "27.2.1".to_owned(),
            arch: "arm64".to_owned(),
            terminal: "unknown".to_owned(),
        }
    }
}

impl CodexWireProfile {
    /// Composite Codex Desktop User-Agent aligned verbatim with
    /// `codex-proxy-rs/backend/crates/providers/openai/src/transport/profile/mod.rs:122-132`.
    pub fn user_agent(&self) -> String {
        format!(
            "{}/{} ({} {}; {}) {} ({}; {})",
            self.originator,
            self.codex_version,
            self.os_type,
            self.os_version,
            self.arch,
            self.terminal,
            self.originator,
            self.desktop_version,
        )
    }

    fn build_headers(&self) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("originator"),
            HeaderValue::from_str(&self.originator)
                .map_err(|_| "构造 OAuth 请求头失败。".to_owned())?,
        );
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&self.user_agent())
                .map_err(|_| "构造 OAuth User-Agent 失败。".to_owned())?,
        );
        Ok(headers)
    }
}

/// Resolved OAuth endpoints (defaulting to official Codex Desktop endpoints).
#[derive(Clone, Debug)]
pub struct CodexOAuthEndpoints {
    pub authorize_endpoint: String,
    pub desktop_auth_endpoint: String,
    pub token_endpoint: String,
    /// Answers only an account the service takes.
    pub check_endpoint: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scope: String,
}

impl Default for CodexOAuthEndpoints {
    fn default() -> Self {
        Self {
            authorize_endpoint: AUTHORIZATION_ENDPOINT.to_owned(),
            desktop_auth_endpoint: DESKTOP_AUTH_ENDPOINT.to_owned(),
            token_endpoint: OFFICIAL_CODEX_TOKEN_ENDPOINT.to_owned(),
            check_endpoint: OFFICIAL_OAUTH_CHECK_ENDPOINT.to_owned(),
            client_id: OFFICIAL_CODEX_OAUTH_CLIENT_ID.to_owned(),
            redirect_uri: OFFICIAL_CODEX_REDIRECT_URI.to_owned(),
            scope: AUTHORIZATION_SCOPE.to_owned(),
        }
    }
}

impl CodexOAuthEndpoints {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Some(v) = env_nonempty(AUTHORIZE_URL_ENV) {
            cfg.authorize_endpoint = v;
        }
        if let Some(v) = env_nonempty(DESKTOP_AUTH_URL_ENV) {
            cfg.desktop_auth_endpoint = v;
        }
        if let Some(v) = env_nonempty(TOKEN_URL_ENV) {
            cfg.token_endpoint = v;
        }
        if let Some(v) = env_nonempty(OAUTH_CHECK_URL_ENV) {
            cfg.check_endpoint = v;
        }
        if let Some(v) = env_nonempty(CLIENT_ID_ENV) {
            cfg.client_id = v;
        }
        if let Some(v) = env_nonempty(REDIRECT_URI_ENV) {
            cfg.redirect_uri = v;
        }
        if let Some(v) = env_nonempty(SCOPE_ENV) {
            cfg.scope = v;
        }
        cfg
    }
}

/// Active in-flight Codex Desktop OAuth session awaiting callback completion.
#[derive(Clone, Debug)]
pub struct OAuthLoginHandle {
    pub flow_id: String,
    pub installation_id: String,
    pub code_verifier: String,
    pub state: String,
    pub expires_at_unix: i64,
    pub endpoints: CodexOAuthEndpoints,
    pub profile: CodexWireProfile,
    pub submission: LoopbackSubmissionHandle,
    pub cancel: CancellationToken,
}

/// Receipt returned when a Codex Desktop OAuth login flow starts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydiveLoginStartReceipt {
    pub flow_id: String,
    pub auth_url: String,
    pub expires_at: String,
    pub status: String,
    pub account_display: Option<String>,
    pub account_ref: Option<String>,
    /// Why no browser opened. The sign-in still waits: the user can open
    /// `auth_url` themselves.
    pub browser_error: Option<String>,
}

/// Receipt returned when completing a Codex Desktop OAuth flow via pasted or captured callback URL.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydiveLoginCompleteReceipt {
    pub ok: bool,
    pub status: String,
    pub account_display: Option<String>,
    pub account_ref: Option<String>,
    pub plan_type: Option<String>,
    pub error: Option<String>,
}

/// Unverified metadata projected from a ChatGPT/OpenAI JWT payload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexOAuthMetadata {
    pub email: Option<String>,
    pub chatgpt_plan_type: Option<String>,
    pub chatgpt_user_id: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub exp: Option<i64>,
}

#[derive(Deserialize)]
struct IdClaims {
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    exp: Option<i64>,
    #[serde(rename = "https://api.openai.com/profile", default)]
    profile: Option<ProfileClaims>,
    #[serde(rename = "https://api.openai.com/auth", default)]
    auth: Option<AuthClaims>,
}

#[derive(Deserialize)]
struct ProfileClaims {
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
struct AuthClaims {
    #[serde(default)]
    chatgpt_plan_type: Option<ChatgptPlanType>,
    #[serde(default)]
    chatgpt_user_id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    chatgpt_account_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChatgptPlanType {
    Known(String),
    Other(serde_json::Value),
}

impl ChatgptPlanType {
    fn into_raw_value(self) -> Option<String> {
        match self {
            Self::Known(s) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }
            Self::Other(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned),
        }
    }
}

#[derive(Deserialize)]
struct AuthorizationCodeResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn unix_secs_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Deterministic surface stable ID derived from `installation_id` (transplanted verbatim from CPR).
pub fn derive_surface_stable_id(installation_id: &str) -> Result<String, String> {
    let installation_id =
        Uuid::parse_str(installation_id).map_err(|_| "无效的安装标识。".to_owned())?;
    let mut digest = Sha256::new();
    digest.update(SURFACE_STABLE_ID_DOMAIN);
    digest.update(installation_id.as_bytes());
    let digest = digest.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes).hyphenated().to_string())
}

/// Build the official Codex Desktop wrapped authorization URL (`desktop-auth?authorize_url=...`).
pub fn build_authorization_url(
    endpoints: &CodexOAuthEndpoints,
    profile: &CodexWireProfile,
    installation_id: &str,
    code_verifier: &str,
    state: &str,
) -> Result<String, String> {
    let mut inner =
        Url::parse(&endpoints.authorize_endpoint).map_err(|_| "OAuth 授权地址格式无效。".to_owned())?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
    let stable_id = derive_surface_stable_id(installation_id)?;
    {
        let mut query = inner.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &endpoints.client_id)
            .append_pair("redirect_uri", &endpoints.redirect_uri)
            .append_pair("code_challenge", challenge.as_str())
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("scope", &endpoints.scope)
            .append_pair("id_token_add_organizations", "true")
            .append_pair("codex_cli_simplified_flow", "true")
            .append_pair("originator", &profile.originator);
        if !profile.desktop_version.is_empty() {
            query.append_pair("codex_app_version", &profile.desktop_version);
        }
        query
            .append_pair("source_surface_stable_id", &stable_id)
            .append_pair("codex_origin_stable_id", &stable_id)
            .append_pair(STREAMLINED_LOGIN_QUERY, "true");
    }

    let mut outer = Url::parse(&endpoints.desktop_auth_endpoint)
        .map_err(|_| "OAuth 桌面授权入口地址格式无效。".to_owned())?;
    outer
        .query_pairs_mut()
        .append_pair("authorize_url", inner.as_str())
        .append_pair(STREAMLINED_LOGIN_QUERY, "true")
        .append_pair(NO_UNIVERSAL_LINKS_QUERY, "1");
    Ok(outer.into())
}

/// Parse `(code, state)` from a pasted full callback URL or query string (`?code=...&state=...`).
/// Rejects duplicate `code` or `state` parameters and surfaces OAuth `error` if present.
pub fn parse_callback_parts(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请粘贴浏览器跳转后的完整回调地址。".to_owned());
    }
    let parsed = if trimmed.contains("://") {
        Url::parse(trimmed).map_err(|_| "回调地址格式无效，请粘贴浏览器地址栏里的完整链接。".to_owned())?
    } else {
        let query = trimmed.trim_start_matches('?');
        Url::parse(&format!("{OFFICIAL_CODEX_REDIRECT_URI}?{query}"))
            .map_err(|_| "回调参数格式无效，请粘贴浏览器地址栏里的完整链接。".to_owned())?
    };

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut oauth_error: Option<String> = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "code" => {
                if code.replace(value.into_owned()).is_some() {
                    return Err("回调地址包含重复的 code 参数。".to_owned());
                }
            }
            "state" => {
                if state.replace(value.into_owned()).is_some() {
                    return Err("回调地址包含重复的 state 参数。".to_owned());
                }
            }
            "error" => {
                oauth_error = Some(value.into_owned());
            }
            _ => {}
        }
    }
    if let Some(err) = oauth_error.filter(|e| !e.is_empty()) {
        return Err(format!("授权被拒绝或取消（{err}）。"));
    }
    let code = code.filter(|v| !v.trim().is_empty());
    let state = state.filter(|v| !v.trim().is_empty());
    match (code, state) {
        (Some(c), Some(s)) => Ok((c, s)),
        _ => Err("回调地址缺少 code 或 state 参数，请复制完整的 http://127.0.0.1:1455/auth/callback?... 链接。".to_owned()),
    }
}

/// Parse unverified ChatGPT/OpenAI JWT payload claims (transplanted from `codex-proxy-rs`).
pub fn parse_chatgpt_jwt_claims(jwt: &str) -> Result<CodexOAuthMetadata, ()> {
    let mut parts = jwt.split('.');
    let _header = parts.next().ok_or(())?;
    let payload = parts.next().ok_or(())?;
    let _sig = parts.next().ok_or(())?;
    if parts.next().is_some() || payload.is_empty() {
        return Err(());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(payload.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload.as_bytes()))
        .map_err(|_| ())?;
    let claims: IdClaims = serde_json::from_slice(&decoded).map_err(|_| ())?;
    let email = claims
        .email
        .or_else(|| claims.profile.and_then(|profile| profile.email))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(auth) = claims.auth else {
        return Ok(CodexOAuthMetadata {
            email,
            exp: claims.exp,
            ..CodexOAuthMetadata::default()
        });
    };
    Ok(CodexOAuthMetadata {
        email,
        chatgpt_plan_type: auth.chatgpt_plan_type.and_then(ChatgptPlanType::into_raw_value),
        chatgpt_user_id: auth
            .chatgpt_user_id
            .or(auth.user_id)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        chatgpt_account_id: auth
            .chatgpt_account_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        exp: claims.exp,
    })
}

/// Returns `true` when a non-empty local OAuth token is present in the
/// process environment or in the local credential store (with legacy fallback).
pub fn oauth_token_present(config_dir: &Path) -> bool {
    oauth_token(config_dir).is_some()
}

pub fn oauth_token_from_snapshot(
    snapshot: Option<&deskdive::config::credentials::EnvFileSnapshot>,
) -> Option<String> {
    if let Ok(value) = std::env::var(OAUTH_TOKEN_REF) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    match snapshot.and_then(|snap| snap.lookup(OAUTH_TOKEN_REF).ok().flatten()) {
        Some(secret) if !secret.expose().trim().is_empty() => {
            Some(secret.expose().trim().to_owned())
        }
        _ => None,
    }
}

pub fn oauth_token(config_dir: &Path) -> Option<String> {
    if let Ok(value) = std::env::var(OAUTH_TOKEN_REF) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let store = EnvFileStore::for_config_dir(config_dir);
    let snapshot = store.load_snapshot().ok();
    oauth_token_from_snapshot(snapshot.as_ref())
}

/// Returns `true` only when a structurally valid OAuth JWT is stored that has not
/// expired or can be renewed (distinguishing an arbitrary saved placeholder string from an actual signed-in account).
pub fn oauth_signed_in_from_snapshot(
    snapshot: Option<&deskdive::config::credentials::EnvFileSnapshot>,
) -> bool {
    let Some(token) = oauth_token_from_snapshot(snapshot) else {
        return false;
    };
    let Ok(claims) = parse_chatgpt_jwt_claims(&token) else {
        return false;
    };
    if claims.exp.is_some_and(|exp| exp <= unix_secs_now()) {
        return snapshot.is_some_and(|snap| renewal_token(snap).is_some());
    }
    claims.email.is_some()
        || claims.chatgpt_account_id.is_some()
        || claims.chatgpt_user_id.is_some()
        || claims.exp.is_some()
}

pub fn oauth_signed_in(config_dir: &Path) -> bool {
    let store = EnvFileStore::for_config_dir(config_dir);
    let snapshot = store.load_snapshot().ok();
    oauth_signed_in_from_snapshot(snapshot.as_ref())
}

/// Returns stored non-secret display metadata `(account_display, plan_type)` if available.
pub fn oauth_display_metadata_from_snapshot(
    snapshot: Option<&deskdive::config::credentials::EnvFileSnapshot>,
) -> (Option<String>, Option<String>) {
    let email = snapshot
        .and_then(|snap| snap.lookup(OAUTH_ACCOUNT_EMAIL_REF).ok().flatten())
        .map(|s| s.expose().trim().to_owned())
        .filter(|s| !s.is_empty());
    let plan = snapshot
        .and_then(|snap| snap.lookup(OAUTH_PLAN_TYPE_REF).ok().flatten())
        .map(|s| s.expose().trim().to_owned())
        .filter(|s| !s.is_empty());
    if email.is_some() || plan.is_some() {
        return (email, plan);
    }
    if let Some(token) = oauth_token_from_snapshot(snapshot) {
        if let Ok(meta) = parse_chatgpt_jwt_claims(&token) {
            return (meta.email.or(meta.chatgpt_account_id), meta.chatgpt_plan_type);
        }
    }
    (None, None)
}

pub fn oauth_display_metadata(config_dir: &Path) -> (Option<String>, Option<String>) {
    let store = EnvFileStore::for_config_dir(config_dir);
    let snapshot = store.load_snapshot().ok();
    oauth_display_metadata_from_snapshot(snapshot.as_ref())
}

/// Returns `true` when browser launching is disabled by environment switch.
pub fn browser_launch_disabled() -> bool {
    matches!(
        std::env::var(NO_BROWSER_ENV).ok().as_deref().map(str::trim),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Opens `url` in the browser, without waiting to see whether one appears.
///
/// # Errors
/// Nothing could be started.
pub fn open_url_in_browser(url: &str) -> Result<(), String> {
    browser_command(url).spawn().map(|_| ()).map_err(|_| NO_BROWSER.to_owned())
}

const NO_BROWSER: &str = "没能自动打开浏览器，请复制授权链接，在浏览器中打开。";

/// Has the system open `url` with whatever it opens such addresses with.
pub(crate) fn browser_command(url: &str) -> Command {
    #[cfg(target_os = "windows")]
    let (program, args): (&str, Vec<&str>) = ("rundll32.exe", vec!["url.dll,FileProtocolHandler", url]);
    #[cfg(target_os = "macos")]
    let (program, args): (&str, Vec<&str>) = ("open", vec![url]);
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let (program, args): (&str, Vec<&str>) = ("xdg-open", vec![url]);

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Opens the page of a sign-in. Blocks.
fn open_sign_in_page(url: &str) -> Result<(), String> {
    if browser_launch_disabled() {
        return Err("已设置为不自动打开浏览器，请复制授权链接，在浏览器中打开。".to_owned());
    }
    started(browser_command(url))
}

/// Waits a moment for `opener` to say that it could not. Blocks.
pub(crate) fn started(mut opener: Command) -> Result<(), String> {
    const ANSWERS_WITHIN: Duration = Duration::from_secs(2);
    let mut opener = opener.spawn().map_err(|_| NO_BROWSER.to_owned())?;
    // What rundll32 exits with says nothing.
    if cfg!(windows) {
        return Ok(());
    }
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tell.send(opener.wait());
    });
    match told.recv_timeout(ANSWERS_WITHIN) {
        Ok(Ok(status)) if !status.success() => Err(NO_BROWSER.to_owned()),
        // Some openers stay for as long as the browser does.
        _ => Ok(()),
    }
}

/// Cancels any in-flight login attempt. `false` when there was none.
pub fn cancel_login(registry: &Arc<Mutex<Option<OAuthLoginHandle>>>) -> bool {
    let handle = registry.lock().ok().and_then(|mut guard| guard.take());
    let Some(handle) = handle else {
        return false;
    };
    handle.submission.close();
    handle.cancel.cancel();
    true
}

/// [`cancel_login`], and says which account is signed in as before.
pub fn cancel_login_and_tell(app: &DesktopApp) {
    if cancel_login(&app.oauth_login) {
        emit_auth_status(app, STATUS_CANCELLED, "已取消登录。");
    }
}

/// How far a sign-in started in the browser has come. The account is the one
/// signed in now: a sign-in that failed or was cancelled leaves the earlier one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkydiveAuthEvent {
    pub status: String,
    pub message: String,
    pub signed_in: bool,
    /// Whether the service takes the account; `None` when none is signed in.
    pub service: Option<ServiceAccess>,
    pub account_ref: Option<String>,
    pub account_display: Option<String>,
    pub plan_type: Option<String>,
}

/// Whether the SkyDive service takes the account that is signed in. A sign-in
/// alone says nothing about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ServiceAccess {
    /// Not asked yet.
    Unverified,
    Checking,
    Verified,
    /// The service answered that it does not take the account.
    Refused { message: String },
    /// It could not be found out.
    Failed { message: String },
}

/// What this run found about the account signed in now.
#[derive(Default)]
pub(crate) struct AccessRecord {
    /// Counts checks and changes of the account, so that an answer about an
    /// earlier account is not taken for this one.
    round: u64,
    found: Option<ServiceAccess>,
}

impl AccessRecord {
    fn next(&mut self, found: Option<ServiceAccess>) -> u64 {
        self.round += 1;
        self.found = found;
        self.round
    }
}

fn access_record(state: &DesktopAppState) -> MutexGuard<'_, AccessRecord> {
    state.skydive_access.lock().unwrap_or_else(|e| e.into_inner())
}

/// What an earlier run found about the account of `snapshot`.
pub(crate) fn stored_service_access(
    snapshot: Option<&deskdive::config::credentials::EnvFileSnapshot>,
) -> Option<ServiceAccess> {
    if !oauth_signed_in_from_snapshot(snapshot) {
        return None;
    }
    let stored = snapshot.and_then(|snap| snap.lookup(OAUTH_SERVICE_STATUS_REF).ok().flatten());
    Some(match stored {
        Some(status) if status.expose() == OAUTH_SERVICE_VERIFIED => ServiceAccess::Verified,
        _ => ServiceAccess::Unverified,
    })
}

/// `stored`, unless this run knows better.
pub(crate) fn known_service_access(state: &DesktopAppState, stored: Option<ServiceAccess>) -> Option<ServiceAccess> {
    let stored = stored?;
    Some(access_record(state).found.clone().unwrap_or(stored))
}

fn emit_auth_status(app: &DesktopApp, status: &str, message: &str) {
    let snapshot = EnvFileStore::for_config_dir(&app.config_dir).load_snapshot().ok();
    let signed_in = oauth_signed_in_from_snapshot(snapshot.as_ref());
    let (account_display, plan_type) = if signed_in {
        oauth_display_metadata_from_snapshot(snapshot.as_ref())
    } else {
        (None, None)
    };
    app.emit(DesktopEvent::SkydiveAuth(SkydiveAuthEvent {
        status: status.to_owned(),
        message: message.to_owned(),
        signed_in,
        service: known_service_access(app, stored_service_access(snapshot.as_ref())),
        account_ref: account_display
            .clone()
            .or_else(|| signed_in.then(|| OAUTH_ACCOUNT_REF.to_owned())),
        account_display,
        plan_type,
    }));
}

/// Start a Codex Desktop OAuth login flow.
///
/// Generates PKCE `code_verifier`, `state`, and `installation_id`, builds the official
/// Codex Desktop `desktop-auth` URL, optionally opens the system browser, and starts a
/// best-effort local listener on `127.0.0.1:1455` while always allowing manual callback
/// URL paste via [`complete_login`].
pub async fn start_login(
    app: Option<DesktopApp>,
    config_dir: PathBuf,
    registry: Arc<Mutex<Option<OAuthLoginHandle>>>,
    open_browser: bool,
) -> Result<SkydiveLoginStartReceipt, String> {
    start_login_with_endpoints(
        app,
        config_dir,
        registry,
        CodexOAuthEndpoints::from_env(),
        open_browser,
        true,
    )
    .await
}

pub async fn start_login_with_endpoints(
    app: Option<DesktopApp>,
    config_dir: PathBuf,
    registry: Arc<Mutex<Option<OAuthLoginHandle>>>,
    endpoints: CodexOAuthEndpoints,
    open_browser: bool,
    spawn_loopback_listener: bool,
) -> Result<SkydiveLoginStartReceipt, String> {
    let open = open_browser.then_some(open_sign_in_page as OpenPage);
    begin_login(app, config_dir, registry, endpoints, open, spawn_loopback_listener).await
}

type OpenPage = fn(&str) -> Result<(), String>;

async fn begin_login(
    app: Option<DesktopApp>,
    config_dir: PathBuf,
    registry: Arc<Mutex<Option<OAuthLoginHandle>>>,
    endpoints: CodexOAuthEndpoints,
    open: Option<OpenPage>,
    spawn_loopback_listener: bool,
) -> Result<SkydiveLoginStartReceipt, String> {
    cancel_login(&registry);

    let flow_id = Uuid::new_v4().to_string();
    let installation_id = Uuid::new_v4().to_string();
    let code_verifier = random_oauth_secret().map_err(|e| format!("生成 PKCE 随机数失败：{e}"))?;
    let state = random_oauth_secret().map_err(|e| format!("生成 OAuth state 失败：{e}"))?;
    let profile = CodexWireProfile::default();
    let auth_url = build_authorization_url(
        &endpoints,
        &profile,
        &installation_id,
        &code_verifier,
        &state,
    )?;
    let expires_at_unix = unix_secs_now() + PENDING_TTL_SECS;
    let expires_at = crate::commands::iso8601_from_unix_secs(expires_at_unix);
    let cancel = CancellationToken::new();
    let submission =
        LoopbackSubmissionHandle::new(flow_id.clone(), state.clone(), endpoints.redirect_uri.clone());

    let parsed_redirect = Url::parse(&endpoints.redirect_uri).ok();
    let bind_host = parsed_redirect
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let bind_port = parsed_redirect
        .as_ref()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(1455);
    let bind_path = parsed_redirect
        .as_ref()
        .map(|u| u.path().to_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/auth/callback".to_owned());

    let handle = OAuthLoginHandle {
        flow_id: flow_id.clone(),
        installation_id,
        code_verifier,
        state,
        expires_at_unix,
        endpoints,
        profile,
        submission: submission.clone(),
        cancel: cancel.clone(),
    };
    if let Ok(mut guard) = registry.lock() {
        *guard = Some(handle);
    }

    // Best-effort loopback capture reusing `zenpi`'s bounded `CallbackServer` +
    // single-winner `ManualSubmission`. If the loopback port is occupied, returns
    // `Ok(None)` and the user can paste the redirected callback URL directly.
    if spawn_loopback_listener {
        let include_ipv6 = bind_host.eq_ignore_ascii_case("localhost") && bind_port != 0;
        if let Ok(Some(listener)) =
            LoopbackCallbackListener::try_bind(bind_port, &bind_host, &bind_path, include_ipv6)
        {
            let flow_id_bg = flow_id.clone();
            let config_dir_bg = config_dir.clone();
            let registry_bg = Arc::clone(&registry);
            let app_bg = app.clone();
            let cancel_bg = cancel.clone();
            let submission_bg = submission;
            tokio::spawn(async move {
                let wait = tokio::task::spawn_blocking(move || {
                    listener.wait_for_callback(
                        &submission_bg,
                        Duration::from_secs(PENDING_TTL_SECS as u64),
                        &|| cancel_bg.is_cancelled(),
                    )
                })
                .await;
                match wait {
                    Ok(PkceCallbackWait::Code(code)) => {
                        let _ = exchange_pending_code(
                            app_bg,
                            &config_dir_bg,
                            &registry_bg,
                            Some(&flow_id_bg),
                            &code,
                        )
                        .await;
                    }
                    Ok(PkceCallbackWait::AccessDenied) => {
                        if take_matching_handle(&registry_bg, Some(&flow_id_bg)).is_some() {
                            if let Some(app_h) = app_bg.as_ref() {
                                emit_auth_status(
                                    app_h,
                                    STATUS_DENIED,
                                    "授权已取消或被拒绝。",
                                );
                            }
                        }
                    }
                    Ok(PkceCallbackWait::TimedOut) => {
                        if take_matching_handle(&registry_bg, Some(&flow_id_bg)).is_some() {
                            if let Some(app_h) = app_bg.as_ref() {
                                emit_auth_status(
                                    app_h,
                                    STATUS_TIMED_OUT,
                                    "登录已超时，请重新点击登录。",
                                );
                            }
                        }
                    }
                    Ok(PkceCallbackWait::Cancelled) | Err(_) => {}
                    Ok(PkceCallbackWait::LoginRequired | PkceCallbackWait::Failed(_)) => {
                        if take_matching_handle(&registry_bg, Some(&flow_id_bg)).is_some() {
                            if let Some(app_h) = app_bg.as_ref() {
                                emit_auth_status(
                                    app_h,
                                    STATUS_EXCHANGE_FAILED,
                                    "回调验证失败，请重试或复制回调链接粘贴完成登录。",
                                );
                            }
                        }
                    }
                }
            });
        }
    }

    // After the listener: the browser may answer at once.
    let browser_error = match open {
        Some(open) => {
            let page = auth_url.clone();
            tokio::task::spawn_blocking(move || open(&page))
                .await
                .unwrap_or_else(|_| Err(NO_BROWSER.to_owned()))
                .err()
        }
        None => None,
    };
    if let Some(error) = &browser_error {
        tracing::warn!("the sign-in page did not open: {error}");
    }
    // Unless it already has.
    let waits = registry
        .lock()
        .is_ok_and(|pending| pending.as_ref().is_some_and(|pending| pending.flow_id == flow_id));
    if let Some(app) = app.as_ref().filter(|_| waits) {
        let message = browser_error.as_deref().unwrap_or(
            "已生成登录链接，请在浏览器中完成授权；若未自动回跳，可复制回调地址粘贴完成登录。",
        );
        emit_auth_status(app, STATUS_WAITING, message);
    }

    Ok(SkydiveLoginStartReceipt {
        flow_id,
        auth_url,
        expires_at,
        status: STATUS_WAITING.to_owned(),
        account_display: None,
        account_ref: None,
        browser_error,
    })
}

fn take_matching_handle(
    registry: &Arc<Mutex<Option<OAuthLoginHandle>>>,
    flow_id: Option<&str>,
) -> Option<OAuthLoginHandle> {
    let mut guard = registry.lock().ok()?;
    let matches = match (guard.as_ref(), flow_id.map(str::trim).filter(|s| !s.is_empty())) {
        (Some(cur), Some(wanted)) => cur.flow_id == wanted,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if matches {
        guard.take()
    } else {
        None
    }
}

/// Complete an active Codex Desktop OAuth flow by submitting a pasted callback URL
/// into the shared `ManualSubmission` single-winner validator and exchanging the code.
pub async fn complete_login(
    app: Option<DesktopApp>,
    config_dir: &Path,
    registry: &Arc<Mutex<Option<OAuthLoginHandle>>>,
    flow_id: Option<&str>,
    callback_url: &str,
) -> SkydiveLoginCompleteReceipt {
    let fail = |status: &str, msg: String| {
        if let Some(app_h) = app.as_ref() {
            emit_auth_status(app_h, status, &msg);
        }
        SkydiveLoginCompleteReceipt {
            ok: false,
            status: status.to_owned(),
            account_display: None,
            account_ref: None,
            plan_type: None,
            error: Some(msg),
        }
    };

    let (submission, expired) = {
        let Ok(mut guard) = registry.lock() else {
            return fail(STATUS_EXCHANGE_FAILED, "登录状态不可用，请重试。".to_owned());
        };
        let Some(current) = guard.as_ref() else {
            return fail(
                STATUS_EXCHANGE_FAILED,
                "当前没有等待中的登录会话，请先点击开始登录。".to_owned(),
            );
        };
        if let Some(wanted) = flow_id.map(str::trim).filter(|s| !s.is_empty()) {
            if current.flow_id != wanted {
                return fail(
                    STATUS_EXCHANGE_FAILED,
                    "登录会话已更新或已失效，请使用最新的授权链接。".to_owned(),
                );
            }
        }
        if unix_secs_now() > current.expires_at_unix {
            if let Some(h) = guard.take() {
                h.submission.close();
                h.cancel.cancel();
            }
            (None, true)
        } else {
            (Some(current.submission.clone()), false)
        }
    };
    if expired {
        return fail(STATUS_TIMED_OUT, "登录链接已过期，请重新开始登录。".to_owned());
    }
    let Some(submission) = submission else {
        return fail(STATUS_EXCHANGE_FAILED, "当前没有等待中的登录会话。".to_owned());
    };

    let (_parsed_code, _parsed_state) = match parse_callback_parts(callback_url) {
        Ok(parts) => parts,
        Err(msg) => {
            let status = if msg.contains("拒绝") || msg.contains("取消") {
                STATUS_DENIED
            } else {
                STATUS_EXCHANGE_FAILED
            };
            return fail(status, msg);
        }
    };
    let trimmed_url = callback_url.trim();
    let code = match submission.submit_manual_url(trimmed_url) {
        Ok(PkceCallbackWait::Code(code)) => code,
        Ok(PkceCallbackWait::AccessDenied) => {
            return fail(STATUS_DENIED, "授权已取消或被拒绝。".to_owned());
        }
        Ok(PkceCallbackWait::LoginRequired | PkceCallbackWait::Failed(_)) => {
            return fail(
                STATUS_EXCHANGE_FAILED,
                "回调链接无效或已失效，请重新发起登录。".to_owned(),
            );
        }
        Ok(PkceCallbackWait::Cancelled | PkceCallbackWait::TimedOut) => {
            return fail(STATUS_TIMED_OUT, "登录会话已结束，请重新开始登录。".to_owned());
        }
        Err(err) => {
            if err.contains("state") {
                return fail(
                    STATUS_EXCHANGE_FAILED,
                    "回调 state 校验不匹配，请确认粘贴的是本次登录的回调链接。".to_owned(),
                );
            }
            return fail(
                STATUS_EXCHANGE_FAILED,
                "回调链接无效、不匹配或已被处理，请确认粘贴的是本次登录的完整回调链接。".to_owned(),
            );
        }
    };

    exchange_pending_code(app, config_dir, registry, flow_id, &code).await
}

async fn exchange_pending_code(
    app: Option<DesktopApp>,
    config_dir: &Path,
    registry: &Arc<Mutex<Option<OAuthLoginHandle>>>,
    flow_id: Option<&str>,
    code: &str,
) -> SkydiveLoginCompleteReceipt {
    let fail = |status: &str, msg: String| {
        if let Some(app_h) = app.as_ref() {
            emit_auth_status(app_h, status, &msg);
        }
        SkydiveLoginCompleteReceipt {
            ok: false,
            status: status.to_owned(),
            account_display: None,
            account_ref: None,
            plan_type: None,
            error: Some(msg),
        }
    };

    let Some(pending) = take_matching_handle(registry, flow_id) else {
        return fail(STATUS_EXCHANGE_FAILED, "当前没有等待中的登录会话。".to_owned());
    };
    pending.submission.close();
    pending.cancel.cancel();

    let tokens = match request_tokens(
        &pending.endpoints,
        &pending.profile,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", pending.endpoints.client_id.as_str()),
            ("code", code),
            ("redirect_uri", pending.endpoints.redirect_uri.as_str()),
            ("code_verifier", pending.code_verifier.as_str()),
        ],
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(TokenError::Refused { status, .. }) => {
            return fail(
                STATUS_EXCHANGE_FAILED,
                format!("授权码兑换被拒绝（HTTP {status}），请重新发起登录。"),
            );
        }
        Err(TokenError::Failed(msg)) => return fail(STATUS_EXCHANGE_FAILED, msg),
    };

    let meta = tokens.account();

    let account_display = meta
        .email
        .clone()
        .or_else(|| meta.chatgpt_account_id.clone())
        .or_else(|| meta.chatgpt_user_id.clone());
    let account_ref = account_display
        .clone()
        .unwrap_or_else(|| OAUTH_ACCOUNT_REF.to_owned());

    let store = EnvFileStore::for_config_dir(config_dir);
    // What the new account does not say must not be read from the earlier one.
    let forgotten = [
        OAUTH_SERVICE_STATUS_REF,
        OAUTH_REFRESH_TOKEN_REF,
        OAUTH_ACCOUNT_EMAIL_REF,
        OAUTH_PLAN_TYPE_REF,
        OAUTH_ACCOUNT_ID_REF,
    ]
    .into_iter()
    .try_for_each(|key| store.remove(key));
    if let Some(app) = app.as_ref() {
        access_record(app).next(None);
    }
    if forgotten.is_err() || store_tokens(&store, &tokens, &meta).is_err() {
        return fail(
            STATUS_EXCHANGE_FAILED,
            "保存本机 OAuth 令牌失败，请检查配置目录权限。".to_owned(),
        );
    }
    let chosen = account_ref.clone();
    let not_applied = match change_config_in(app.as_ref(), config_dir, move |cfg| {
        cfg.skydive.access_method = SkydiveAccessMethod::LocalOauth;
        cfg.skydive.account_ref = Some(chosen);
    })
    .await
    {
        Ok(not_applied) => not_applied,
        Err(err) => return fail(STATUS_EXCHANGE_FAILED, format!("账号已登录，但设置没能保存：{err}")),
    };

    if let Some(app) = app {
        let message = if not_applied.is_empty() {
            "账号登录已完成。".to_owned()
        } else {
            format!("账号登录已完成，但运行中的服务还没用上：{}", not_applied.join("；"))
        };
        emit_auth_status(&app, STATUS_SIGNED_IN, &message);
        let endpoints = pending.endpoints;
        app.clone()
            .spawn(async move { check_service_access_at(&app, &endpoints).await });
    }

    SkydiveLoginCompleteReceipt {
        ok: true,
        status: STATUS_SIGNED_IN.to_owned(),
        account_display,
        account_ref: Some(account_ref),
        plan_type: meta.chatgpt_plan_type,
        error: None,
    }
}

/// Changes `deskdive.toml`, as any other change of the settings when there is an
/// app. Returns what the running service did not take.
async fn change_config_in(
    app: Option<&DesktopApp>,
    config_dir: &Path,
    edit: impl FnOnce(&mut AppConfig),
) -> Result<Vec<String>, String> {
    let edit = |cfg: &mut AppConfig| {
        edit(cfg);
        Ok(())
    };
    match app {
        Some(app) => Ok(change_config(app, edit).await?.not_applied),
        None => {
            DesktopAppState::with_config_dir(config_dir.to_path_buf()).update_config(edit)?;
            Ok(Vec::new())
        }
    }
}

impl AuthorizationCodeResponse {
    fn account(&self) -> CodexOAuthMetadata {
        self.id_token
            .as_deref()
            .and_then(|jwt| parse_chatgpt_jwt_claims(jwt).ok())
            .or_else(|| parse_chatgpt_jwt_claims(&self.access_token).ok())
            .unwrap_or_default()
    }
}

enum TokenError {
    /// The server answered that it will not give tokens.
    Refused { status: u16, body: String },
    Failed(String),
}

async fn request_tokens(
    endpoints: &CodexOAuthEndpoints,
    profile: &CodexWireProfile,
    form: &[(&str, &str)],
) -> Result<AuthorizationCodeResponse, TokenError> {
    let failed = |message: &str| TokenError::Failed(message.to_owned());
    let headers = profile.build_headers().map_err(TokenError::Failed)?;
    let client = reqwest::Client::builder()
        .timeout(EXCHANGE_TIMEOUT)
        .build()
        .map_err(|_| failed("初始化 OAuth 兑换客户端失败。"))?;
    let mut response = client
        .post(&endpoints.token_endpoint)
        .headers(headers)
        .form(form)
        .send()
        .await
        .map_err(|_| failed("无法连接到 OpenAI OAuth 令牌服务，请检查网络或代理设置。"))?;
    let status = response.status();
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len().saturating_add(chunk.len()) > MAX_TOKEN_RESPONSE_BYTES {
            return Err(failed("令牌响应过大，已中止解析。"));
        }
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(TokenError::Refused {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    serde_json::from_slice::<AuthorizationCodeResponse>(&body)
        .ok()
        .filter(|tokens| !tokens.access_token.trim().is_empty())
        .ok_or_else(|| failed("令牌接口返回的数据格式无效或缺少 access_token。"))
}

/// Stores what `tokens` and `meta` carry and leaves the rest.
fn store_tokens(
    store: &EnvFileStore,
    tokens: &AuthorizationCodeResponse,
    meta: &CodexOAuthMetadata,
) -> Result<(), ModelError> {
    let secrets = [
        (OAUTH_TOKEN_REF, Some(tokens.access_token.as_str())),
        (OAUTH_REFRESH_TOKEN_REF, tokens.refresh_token.as_deref()),
        (OAUTH_ID_TOKEN_REF, tokens.id_token.as_deref()),
    ];
    let account = [
        (OAUTH_SCOPE_REF, tokens.scope.as_deref()),
        (OAUTH_ACCOUNT_EMAIL_REF, meta.email.as_deref()),
        (OAUTH_PLAN_TYPE_REF, meta.chatgpt_plan_type.as_deref()),
        (OAUTH_ACCOUNT_ID_REF, meta.chatgpt_account_id.as_deref()),
    ];
    for (_, secret) in &secrets {
        if let Some(secret) = secret.map(str::trim).filter(|s| !s.is_empty()) {
            rust_cua::redact::register_redacted_secret(secret);
        }
    }
    for (key, value) in secrets.into_iter().chain(account) {
        if let Some(value) = value.map(str::trim).filter(|s| !s.is_empty()) {
            store.store(key, &SecretValue::new(value))?;
        }
    }
    Ok(())
}

/// The stored token that renews the stored sign-in. A sign-in given in the
/// environment is not ours to renew.
fn renewal_token(snapshot: &deskdive::config::credentials::EnvFileSnapshot) -> Option<String> {
    if env_nonempty(OAUTH_TOKEN_REF).is_some() {
        return None;
    }
    let token = snapshot.lookup(OAUTH_REFRESH_TOKEN_REF).ok().flatten()?;
    let token = token.expose().trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// Renews the stored sign-in when it is about to expire or has. Call it before
/// the token is used.
///
/// # Errors
/// The sign-in has expired and could not be renewed.
pub async fn renew_sign_in(config_dir: &Path) -> Result<(), String> {
    renew_sign_in_at(config_dir, &CodexOAuthEndpoints::from_env()).await
}

async fn renew_sign_in_at(config_dir: &Path, endpoints: &CodexOAuthEndpoints) -> Result<(), String> {
    // A renewal token works once: a second request with it would end the sign-in.
    static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _renewing = RENEWING.lock().await;

    let store = EnvFileStore::for_config_dir(config_dir);
    let stored = |store: &EnvFileStore| store.load_snapshot().ok().and_then(|snap| renewal_token(&snap));
    let Some(renewal) = stored(&store) else {
        return Ok(());
    };
    let expires = oauth_token(config_dir)
        .and_then(|token| parse_chatgpt_jwt_claims(&token).ok())
        .and_then(|claims| claims.exp);
    let Some(left) = expires.map(|exp| exp - unix_secs_now()).filter(|left| *left <= RENEW_BEFORE_SECS) else {
        return Ok(());
    };
    let answer = request_tokens(
        endpoints,
        &CodexWireProfile::default(),
        &[
            ("grant_type", "refresh_token"),
            ("client_id", endpoints.client_id.as_str()),
            ("refresh_token", renewal.as_str()),
        ],
    )
    .await;
    // Signed out, or in with another account, while the answer was on its way.
    if stored(&store).as_ref() != Some(&renewal) {
        return Ok(());
    }
    let problem = match answer {
        Ok(tokens) => match store_tokens(&store, &tokens, &tokens.account()) {
            Ok(()) => return Ok(()),
            Err(_) => "登录已续期，但没能保存，请检查配置目录权限。".to_owned(),
        },
        Err(TokenError::Refused { status, body })
            if status == 401 || (status == 400 && body.contains("invalid_grant")) =>
        {
            let _ = store.remove(OAUTH_REFRESH_TOKEN_REF);
            "本机 OpenAI 账号的登录已失效，请重新登录。".to_owned()
        }
        Err(TokenError::Refused { status, .. }) => {
            format!("本机 OpenAI 账号的登录需要续期，但服务返回状态码 {status}，请稍后重试。")
        }
        Err(TokenError::Failed(message)) => format!("本机 OpenAI 账号的登录需要续期：{message}"),
    };
    if left > 0 {
        tracing::warn!("sign-in not renewed yet: {problem}");
        return Ok(());
    }
    Err(problem)
}

/// Outcome of checking local OAuth readiness and real upstream service reachability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalOAuthCheckResult {
    pub ok: bool,
    pub http_status: Option<u16>,
    pub message: String,
}

/// Checks local OAuth sign-in readiness AND real service reachability.
///
/// Explicitly distinguishes:
/// 1. Missing token -> not signed in (`ok = false`).
/// 2. Arbitrary saved text / invalid JWT or expired JWT -> never reported as connected (`ok = false`).
/// 3. Valid unexpired JWT -> probes the selected official service endpoint with `CodexWireProfile`
///    headers and `Authorization: Bearer <token>`, reporting real HTTP status & reachability.
pub async fn check_local_oauth_connection(
    config_dir: &Path,
    config: &AppConfig,
    endpoints: &CodexOAuthEndpoints,
) -> LocalOAuthCheckResult {
    let failed = |message: String| LocalOAuthCheckResult {
        ok: false,
        http_status: None,
        message,
    };
    if config.local_only {
        if !is_loopback_http_url(&endpoints.check_endpoint) {
            return failed("当前处于仅本地模式，没有连接服务核验账号。".to_owned());
        }
    } else if let Err(message) = renew_sign_in_at(config_dir, endpoints).await {
        return failed(message);
    }
    check_local_oauth_connection_at(config_dir, config, &endpoints.check_endpoint).await
}

/// Asks the service whether it takes the account signed in, remembers the answer
/// and tells the UI. Never ends a sign-in that is still good.
pub async fn check_service_access(app: &DesktopApp) -> LocalOAuthCheckResult {
    check_service_access_at(app, &CodexOAuthEndpoints::from_env()).await
}

async fn check_service_access_at(app: &DesktopApp, endpoints: &CodexOAuthEndpoints) -> LocalOAuthCheckResult {
    let (config, _, unreadable) = app.load_config_checked();
    if unreadable.is_some() {
        return LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "配置文件无法读取或格式无效，请先修复配置。".to_owned(),
        };
    }
    if !oauth_signed_in(&app.config_dir) {
        return check_local_oauth_connection(&app.config_dir, &config, endpoints).await;
    }
    let round = access_record(app).next(Some(ServiceAccess::Checking));
    emit_auth_status(app, STATUS_SIGNED_IN, "正在核验服务权限。");
    let result = check_local_oauth_connection(&app.config_dir, &config, endpoints).await;

    let refused = matches!(result.http_status, Some(401 | 403));
    let store = EnvFileStore::for_config_dir(&app.config_dir);
    {
        let mut record = access_record(app);
        if record.round != round {
            return result;
        }
        let message = result.message.clone();
        let (found, kept) = if result.ok {
            let verified = SecretValue::new(OAUTH_SERVICE_VERIFIED);
            (ServiceAccess::Verified, store.store(OAUTH_SERVICE_STATUS_REF, &verified))
        } else if refused {
            (ServiceAccess::Refused { message }, store.remove(OAUTH_SERVICE_STATUS_REF))
        } else {
            (ServiceAccess::Failed { message }, Ok(()))
        };
        if kept.is_err() {
            tracing::warn!("what the service said about the account is not remembered after a restart");
        }
        record.found = Some(found);
    }
    let status = if !oauth_signed_in(&app.config_dir) {
        STATUS_SIGN_IN_ENDED
    } else if refused {
        STATUS_SERVICE_UNAUTHORIZED
    } else {
        STATUS_SIGNED_IN
    };
    emit_auth_status(app, status, &result.message);
    result
}

pub async fn check_local_oauth_connection_at(
    config_dir: &Path,
    config: &AppConfig,
    check_url: &str,
) -> LocalOAuthCheckResult {
    let Some(token) = oauth_token(config_dir) else {
        return LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "尚未登录本机 OpenAI 账号，请先完成账号登录后再检测连接。".to_owned(),
        };
    };
    let Ok(claims) = parse_chatgpt_jwt_claims(&token) else {
        return LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "已保存本地凭据文本，但不是有效的 OpenAI OAuth 令牌，请重新完成账号登录。".to_owned(),
        };
    };
    if let Some(exp) = claims.exp {
        if exp <= unix_secs_now() {
            return LocalOAuthCheckResult {
                ok: false,
                http_status: None,
                message: "本机 OpenAI 账号令牌已过期，请重新登录。".to_owned(),
            };
        }
    } else if claims.email.is_none()
        && claims.chatgpt_account_id.is_none()
        && claims.chatgpt_user_id.is_none()
    {
        return LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "本地令牌缺少账号身份或有效期声明，请重新完成账号登录。".to_owned(),
        };
    }

    let (display, plan) = oauth_display_metadata(config_dir);
    let label = display
        .or(claims.email)
        .or_else(|| config.skydive.account_ref.clone())
        .unwrap_or_else(|| OAUTH_ACCOUNT_REF.to_owned());

    let profile = CodexWireProfile::default();
    let mut headers = match profile.build_headers() {
        Ok(h) => h,
        Err(message) => {
            return LocalOAuthCheckResult {
                ok: false,
                http_status: None,
                message,
            };
        }
    };
    let Ok(auth_value) = HeaderValue::from_str(&format!("Bearer {token}")) else {
        return LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "本地 OAuth 令牌格式无效，请重新登录。".to_owned(),
        };
    };
    headers.insert(AUTHORIZATION, auth_value);
    if let Some(account_id) = claims.chatgpt_account_id.as_deref() {
        if let Ok(val) = HeaderValue::from_str(account_id) {
            headers.insert(HeaderName::from_static("chatgpt-account-id"), val);
        }
    }

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return LocalOAuthCheckResult {
                ok: false,
                http_status: None,
                message: "初始化服务检测客户端失败。".to_owned(),
            };
        }
    };

    match client.get(check_url).headers(headers).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                let plan_suffix = plan
                    .or(claims.chatgpt_plan_type)
                    .map(|p| format!("（套餐：{p}）"))
                    .unwrap_or_default();
                LocalOAuthCheckResult {
                    ok: true,
                    http_status: Some(status),
                    message: format!("本机账号已登录且服务可达：{label}{plan_suffix}"),
                }
            } else if status == 401 || status == 403 {
                LocalOAuthCheckResult {
                    ok: false,
                    http_status: Some(status),
                    message: format!(
                        "本机账号令牌被服务拒绝（HTTP {status}），请重新登录。"
                    ),
                }
            } else {
                LocalOAuthCheckResult {
                    ok: false,
                    http_status: Some(status),
                    message: format!(
                        "本机账号已登录，但服务返回异常状态（HTTP {status}）。"
                    ),
                }
            }
        }
        Err(_) => LocalOAuthCheckResult {
            ok: false,
            http_status: None,
            message: "本机账号已登录，但无法连接到 OpenAI 服务，请检查网络或代理设置。".to_owned(),
        },
    }
}

/// Signs out by clearing stored OAuth tokens (writing primary tombstones when legacy
/// keys exist so old credentials never resurrect) and clearing `skydive.account_ref`.
/// Never silently swallows credential removal errors.
pub async fn logout(
    app: Option<&DesktopApp>,
    config_dir: &Path,
    registry: &Arc<Mutex<Option<OAuthLoginHandle>>>,
) -> Result<(), String> {
    cancel_login(registry);
    let store = EnvFileStore::for_config_dir(config_dir);
    for key in [
        OAUTH_TOKEN_REF,
        OAUTH_REFRESH_TOKEN_REF,
        OAUTH_ID_TOKEN_REF,
        OAUTH_SCOPE_REF,
        OAUTH_SERVICE_STATUS_REF,
        OAUTH_ACCOUNT_EMAIL_REF,
        OAUTH_PLAN_TYPE_REF,
        OAUTH_ACCOUNT_ID_REF,
    ] {
        store
            .remove(key)
            .map_err(|err| format!("清除本机 OAuth 凭据失败（{key}）：{err}"))?;
    }
    if let Some(app) = app {
        access_record(app).next(None);
    }
    change_config_in(app, config_dir, |cfg| cfg.skydive.account_ref = None)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestHttpServer, accept, next_event, test_app};
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;

    fn fake_jwt(payload: serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn default_codex_oauth_builds_official_desktop_auth_url_without_env_vars() {
        let endpoints = CodexOAuthEndpoints::default();
        let profile = CodexWireProfile::default();
        let installation_id = "11111111-2222-4333-8444-555555555555";
        let url = build_authorization_url(
            &endpoints,
            &profile,
            installation_id,
            "verifier_sample_0123456789abcdef",
            "state_sample_0123456789abcdef",
        )
        .expect("build official desktop-auth url");

        let outer = Url::parse(&url).expect("parse outer url");
        assert_eq!(outer.origin().ascii_serialization(), "https://chatgpt.com");
        assert_eq!(outer.path(), "/codex/desktop-auth");
        let outer_pairs: std::collections::BTreeMap<_, _> = outer.query_pairs().into_owned().collect();
        assert_eq!(outer_pairs.get("codex_streamlined_login").map(String::as_str), Some("true"));
        assert_eq!(outer_pairs.get("no_universal_links").map(String::as_str), Some("1"));

        let inner_raw = outer_pairs.get("authorize_url").expect("authorize_url param");
        let inner = Url::parse(inner_raw).expect("parse inner authorize url");
        assert_eq!(inner.origin().ascii_serialization(), "https://auth.openai.com");
        assert_eq!(inner.path(), "/oauth/authorize");
        let inner_pairs: std::collections::BTreeMap<_, _> = inner.query_pairs().into_owned().collect();
        assert_eq!(inner_pairs.get("client_id").map(String::as_str), Some(OFFICIAL_CODEX_OAUTH_CLIENT_ID));
        assert_eq!(inner_pairs.get("redirect_uri").map(String::as_str), Some(OFFICIAL_CODEX_REDIRECT_URI));
        assert_eq!(inner_pairs.get("scope").map(String::as_str), Some(AUTHORIZATION_SCOPE));
        assert_eq!(inner_pairs.get("code_challenge_method").map(String::as_str), Some("S256"));
        assert_eq!(inner_pairs.get("originator").map(String::as_str), Some("Codex Desktop"));
        assert_eq!(
            inner_pairs.get("source_surface_stable_id"),
            inner_pairs.get("codex_origin_stable_id")
        );
    }

    #[test]
    fn parse_callback_parts_accepts_full_url_and_query_and_rejects_duplicates() {
        let (code, state) = parse_callback_parts(
            "http://127.0.0.1:1455/auth/callback?code=abc123&state=xyz789",
        )
        .expect("full url");
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz789");

        let (code2, state2) = parse_callback_parts("?code=c2&state=s2").expect("query only");
        assert_eq!(code2, "c2");
        assert_eq!(state2, "s2");

        assert!(parse_callback_parts("http://127.0.0.1:1455/auth/callback?code=a&code=b&state=s").is_err());
        assert!(parse_callback_parts("http://127.0.0.1:1455/auth/callback?error=access_denied").is_err());
    }

    #[test]
    fn parse_chatgpt_jwt_claims_extracts_email_plan_and_account_id() {
        let jwt = fake_jwt(serde_json::json!({
            "email": "pilot@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_user_id": "user-123",
                "chatgpt_account_id": "acct-456"
            }
        }));
        let meta = parse_chatgpt_jwt_claims(&jwt).expect("parse jwt claims");
        assert_eq!(meta.email.as_deref(), Some("pilot@example.com"));
        assert_eq!(meta.chatgpt_plan_type.as_deref(), Some("plus"));
        assert_eq!(meta.chatgpt_user_id.as_deref(), Some("user-123"));
        assert_eq!(meta.chatgpt_account_id.as_deref(), Some("acct-456"));
    }

    #[tokio::test]
    async fn pasted_callback_exchanges_code_persists_env_only_and_parses_jwt() {
        let id_jwt = fake_jwt(serde_json::json!({
            "email": "codex-user@example.test",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "pro",
                "chatgpt_account_id": "acct-pro-99"
            }
        }));
        let access_token = "oat-live-secret-value-999999";
        let refresh_token = "ort-live-refresh-value-888888";
        let response_body = serde_json::json!({
            "access_token": access_token,
            "refresh_token": refresh_token,
            "id_token": id_jwt,
            "scope": AUTHORIZATION_SCOPE,
        })
        .to_string();

        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind mock token server");
        let addr = listener.local_addr().expect("mock token addr");
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_bg = Arc::clone(&captured);
        let server_thread = std::thread::spawn(move || {
            let mut stream = accept(&listener);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            *captured_bg.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(reply.as_bytes());
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let registry: Arc<Mutex<Option<OAuthLoginHandle>>> = Arc::new(Mutex::new(None));
        let mut endpoints = CodexOAuthEndpoints::default();
        endpoints.token_endpoint = format!("http://{addr}/oauth/token");

        let started = start_login_with_endpoints(
            None,
            tmp.path().to_path_buf(),
            Arc::clone(&registry),
            endpoints,
            false,
            false,
        )
        .await
        .expect("start login");
        assert_eq!(started.status, STATUS_WAITING);
        assert!(started.auth_url.contains("chatgpt.com/codex/desktop-auth"));

        let state_value = registry
            .lock()
            .unwrap()
            .as_ref()
            .expect("pending flow")
            .state
            .clone();

        // Wrong state must be rejected without consuming the pending flow.
        let bad = complete_login(
            None,
            tmp.path(),
            &registry,
            Some(&started.flow_id),
            "http://127.0.0.1:1455/auth/callback?code=my-code&state=wrong-state",
        )
        .await;
        assert!(!bad.ok);
        assert_eq!(bad.status, STATUS_EXCHANGE_FAILED);

        let completed = complete_login(
            None,
            tmp.path(),
            &registry,
            Some(&started.flow_id),
            &format!("http://127.0.0.1:1455/auth/callback?code=my-auth-code&state={state_value}"),
        )
        .await;
        server_thread.join().expect("join mock token server");

        assert!(completed.ok, "expected ok: {:?}", completed.error);
        assert_eq!(completed.status, STATUS_SIGNED_IN);
        assert_eq!(completed.account_display.as_deref(), Some("codex-user@example.test"));
        assert_eq!(completed.plan_type.as_deref(), Some("pro"));

        let raw_req = captured.lock().unwrap().clone();
        assert!(raw_req.to_ascii_lowercase().contains("originator: codex desktop"), "{raw_req}");
        assert!(raw_req.contains("grant_type=authorization_code"), "{raw_req}");
        assert!(raw_req.contains("code=my-auth-code"), "{raw_req}");
        assert!(raw_req.contains("code_verifier="), "{raw_req}");

        // Secret tokens live only in EnvFileStore, never in deskdive.toml.
        assert_eq!(oauth_token(tmp.path()).as_deref(), Some(access_token));
        let toml_text = std::fs::read_to_string(tmp.path().join("deskdive.toml")).expect("read toml");
        assert!(!toml_text.contains(access_token), "access token leaked into toml!");
        assert!(!toml_text.contains(refresh_token), "refresh token leaked into toml!");
        assert!(toml_text.contains("codex-user@example.test"));

        // Logout clears secrets and account_ref cleanly.
        logout(None, tmp.path(), &registry).await.expect("logout");
        assert!(oauth_token(tmp.path()).is_none());
    }

    #[test]
    fn codex_desktop_composite_user_agent_matches_cpr_donor() {
        let profile = CodexWireProfile::default();
        assert_eq!(
            profile.user_agent(),
            "Codex Desktop/0.153.4 (Mac OS 27.2.1; arm64) unknown (Codex Desktop; 26.901.51231)"
        );
    }

    #[tokio::test]
    async fn invalid_placeholder_and_expired_oauth_token_fail_connection_check_while_live_http_check_reports_real_status()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AppConfig::default();
        let store = EnvFileStore::for_config_dir(tmp.path());

        // 1. Arbitrary placeholder string MUST NOT pass connection check or entitlement.
        store
            .store(OAUTH_TOKEN_REF, &SecretValue::new("dummy-not-a-jwt-placeholder"))
            .expect("store placeholder");
        assert!(
            !oauth_signed_in(tmp.path()),
            "placeholder text must not be treated as entitled OAuth login"
        );
        let placeholder_check =
            check_local_oauth_connection_at(tmp.path(), &cfg, "http://127.0.0.1:9/unused").await;
        assert!(
            !placeholder_check.ok,
            "placeholder token must fail connection check: {placeholder_check:?}"
        );

        // 2. Expired JWT MUST fail before hitting upstream.
        let expired_jwt = fake_jwt(serde_json::json!({
            "email": "expired@example.test",
            "exp": 1000
        }));
        store
            .store(OAUTH_TOKEN_REF, &SecretValue::new(expired_jwt))
            .expect("store expired jwt");
        assert!(!oauth_signed_in(tmp.path()));
        let expired_check =
            check_local_oauth_connection_at(tmp.path(), &cfg, "http://127.0.0.1:9/unused").await;
        assert!(!expired_check.ok);

        // 3. Valid unexpired JWT probes upstream: 401 -> ok=false; 200 -> ok=true + verifies Desktop UA.
        let valid_jwt = fake_jwt(serde_json::json!({
            "email": "live@example.test",
            "exp": unix_secs_now() + 3600,
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "plus",
                "chatgpt_account_id": "acct_live_1"
            }
        }));
        store
            .store(OAUTH_TOKEN_REF, &SecretValue::new(valid_jwt))
            .expect("store valid jwt");
        assert!(oauth_signed_in(tmp.path()));

        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind check mock");
        let addr = listener.local_addr().expect("addr");
        let captured_headers = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_bg = Arc::clone(&captured_headers);
        let server = std::thread::spawn(move || {
            for (idx, status_line) in ["HTTP/1.1 401 Unauthorized", "HTTP/1.1 200 OK"].into_iter().enumerate() {
                let mut stream = accept(&listener);
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                captured_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = if idx == 0 { r#"{"error":"unauthorized"}"# } else { r#"{"ok":true}"# };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let url = format!("http://{addr}/wham/usage");
        let rejected = check_local_oauth_connection_at(tmp.path(), &cfg, &url).await;
        assert!(!rejected.ok);
        assert_eq!(rejected.http_status, Some(401));

        let ok_res = check_local_oauth_connection_at(tmp.path(), &cfg, &url).await;
        assert!(ok_res.ok, "200 response must succeed: {ok_res:?}");
        assert_eq!(ok_res.http_status, Some(200));
        server.join().expect("server thread");

        let reqs = captured_headers.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1].contains("Codex Desktop/0.153.4 (Mac OS 27.2.1; arm64) unknown (Codex Desktop; 26.901.51231)"),
            "expected CPR Desktop composite UA, got: {}",
            reqs[1]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_listener_reuses_zenpi_callback_server_handles_favicon_and_split_chunks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Reserve an ephemeral port for the loopback callback.
        let probe = StdTcpListener::bind("127.0.0.1:0").expect("ephemeral port");
        let cb_port = probe.local_addr().unwrap().port();
        drop(probe);

        let token_listener = StdTcpListener::bind("127.0.0.1:0").expect("bind token server");
        let token_addr = token_listener.local_addr().unwrap();
        let access_jwt = fake_jwt(serde_json::json!({
            "email": "loopback@example.test",
            "exp": unix_secs_now() + 3600
        }));
        let token_body = serde_json::json!({
            "access_token": access_jwt,
            "refresh_token": "rt_loopback_1"
        })
        .to_string();
        let token_server = std::thread::spawn(move || {
            let mut stream = accept(&token_listener);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token_body}",
                token_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let endpoints = CodexOAuthEndpoints {
            token_endpoint: format!("http://{token_addr}/oauth/token"),
            redirect_uri: format!("http://127.0.0.1:{cb_port}/auth/callback"),
            ..CodexOAuthEndpoints::default()
        };
        let registry: Arc<Mutex<Option<OAuthLoginHandle>>> = Arc::new(Mutex::new(None));
        let started = start_login_with_endpoints(
            None,
            tmp.path().to_path_buf(),
            Arc::clone(&registry),
            endpoints,
            false,
            true,
        )
        .await
        .expect("start_login");
        let state = registry
            .lock()
            .unwrap()
            .as_ref()
            .expect("pending handle")
            .state
            .clone();

        // 1. Send unrelated /favicon.ico request first; CallbackServer must return 404 and stay alive.
        {
            let mut fav = std::net::TcpStream::connect(("127.0.0.1", cb_port)).expect("connect fav");
            let _ = fav.set_read_timeout(Some(Duration::from_secs(5)));
            fav.write_all(
                format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{cb_port}\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
            let mut reply = String::new();
            let _ = fav.read_to_string(&mut reply);
            assert!(reply.contains("404"), "unexpected favicon reply: {reply}");
        }

        // 2. Send real callback split across two TCP writes (proving multi-read framing).
        {
            let mut cb = std::net::TcpStream::connect(("127.0.0.1", cb_port)).expect("connect cb");
            let _ = cb.set_read_timeout(Some(Duration::from_secs(5)));
            let part1 = format!("GET /auth/callback?code=code_split_1&state={state} HTTP/1.1\r\n");
            let part2 = format!("Host: 127.0.0.1:{cb_port}\r\n\r\n");
            cb.write_all(part1.as_bytes()).unwrap();
            cb.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            cb.write_all(part2.as_bytes()).unwrap();
            cb.flush().unwrap();
            let mut reply = String::new();
            let _ = cb.read_to_string(&mut reply);
            assert!(reply.contains("200"), "expected 200 callback reply: {reply}");
        }

        token_server.join().expect("token server");
        // Wait briefly for background exchange to persist token.
        let mut stored = None;
        for _ in 0..50 {
            if let Some(tok) = oauth_token(tmp.path()) {
                stored = Some(tok);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            stored.is_some(),
            "loopback callback for flow {} must exchange and persist token",
            started.flow_id
        );
    }

    fn signed_in_until(config_dir: &Path, exp: i64, renewal: Option<&str>) -> EnvFileStore {
        let store = EnvFileStore::for_config_dir(config_dir);
        let token = fake_jwt(serde_json::json!({ "exp": exp, "email": "someone@example.test" }));
        store.store(OAUTH_TOKEN_REF, &SecretValue::new(token)).expect("token");
        if let Some(renewal) = renewal {
            store.store(OAUTH_REFRESH_TOKEN_REF, &SecretValue::new(renewal)).expect("renewal");
        }
        store
    }

    fn tokens_from(server: &TestHttpServer) -> CodexOAuthEndpoints {
        CodexOAuthEndpoints {
            token_endpoint: format!("{}/oauth/token", server.url),
            ..CodexOAuthEndpoints::default()
        }
    }

    #[tokio::test]
    async fn a_sign_in_about_to_expire_is_renewed_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = signed_in_until(dir.path(), unix_secs_now() - 5, Some("renewal-1"));
        assert!(oauth_signed_in(dir.path()));
        let renewed = fake_jwt(serde_json::json!({ "exp": unix_secs_now() + 86_400, "email": "someone@example.test" }));
        let body = serde_json::json!({ "access_token": renewed, "refresh_token": "renewal-2" }).to_string();
        let server = TestHttpServer::start(200, body.leak());
        let endpoints = tokens_from(&server);

        let (first, second) =
            tokio::join!(renew_sign_in_at(dir.path(), &endpoints), renew_sign_in_at(dir.path(), &endpoints));
        first.expect("renewed");
        second.expect("already renewed");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("grant_type=refresh_token") && requests[0].contains("refresh_token=renewal-1"));
        assert_eq!(oauth_token(dir.path()), Some(renewed));
        let next = store.lookup(OAUTH_REFRESH_TOKEN_REF).expect("read").expect("kept");
        assert_eq!(next.expose(), "renewal-2");
    }

    #[tokio::test]
    async fn a_sign_in_the_server_ended_is_not_shown_as_signed_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        signed_in_until(dir.path(), unix_secs_now() - 5, Some("revoked"));
        let ended = TestHttpServer::start(400, r#"{"error":"invalid_grant"}"#);
        renew_sign_in_at(dir.path(), &tokens_from(&ended)).await.unwrap_err();
        assert!(!oauth_signed_in(dir.path()));

        // An outage is not the end of a sign-in.
        signed_in_until(dir.path(), unix_secs_now() - 5, Some("still-good"));
        let down = TestHttpServer::start(503, "{}");
        renew_sign_in_at(dir.path(), &tokens_from(&down)).await.unwrap_err();
        assert!(oauth_signed_in(dir.path()));
        signed_in_until(dir.path(), unix_secs_now() + 60, None);
        renew_sign_in_at(dir.path(), &tokens_from(&down)).await.expect("usable for another minute");
    }

    #[tokio::test]
    async fn a_cancelled_switch_leaves_the_account_signed_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        signed_in_until(dir.path(), unix_secs_now() + 86_400, None);
        let mut events = app.subscribe();
        start_login_with_endpoints(
            Some(app.clone()),
            dir.path().to_path_buf(),
            app.oauth_login.clone(),
            CodexOAuthEndpoints::default(),
            false,
            false,
        )
        .await
        .expect("start");

        cancel_login_and_tell(&app);

        let event = next_event(&mut events, "the cancelled sign-in", |event| match event {
            DesktopEvent::SkydiveAuth(event) if event.status == STATUS_CANCELLED => Some(event.clone()),
            _ => None,
        })
        .await;
        assert!(event.signed_in);
        assert_eq!(event.account_display.as_deref(), Some("someone@example.test"));
    }

    #[tokio::test]
    async fn signing_out_leaves_settings_that_cannot_be_read_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("deskdive.toml");
        std::fs::write(&config, "[ui\ntheme =").expect("write");
        logout(None, dir.path(), &Arc::default()).await.unwrap_err();
        assert_eq!(std::fs::read_to_string(&config).expect("read"), "[ui\ntheme =");
    }

    /// The next sign-in event that says `status` and what is known of the service.
    async fn told(
        events: &mut crate::host::DesktopEvents,
        status: &'static str,
        service: impl Fn(Option<&ServiceAccess>) -> bool,
    ) -> SkydiveAuthEvent {
        next_event(events, status, |event| match event {
            DesktopEvent::SkydiveAuth(event) if event.status == status && service(event.service.as_ref()) => {
                Some(event)
            }
            _ => None,
        })
        .await
    }

    #[tokio::test]
    async fn a_sign_in_counts_as_authorized_only_after_the_service_took_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let account = fake_jwt(serde_json::json!({
            "email": "someone@example.test",
            "exp": unix_secs_now() + 86_400
        }));
        let tokens = TestHttpServer::start(200, serde_json::json!({ "access_token": account }).to_string().leak());
        let service = TestHttpServer::start(200, "{}");
        let endpoints = CodexOAuthEndpoints {
            check_endpoint: format!("{}/usage", service.url),
            ..tokens_from(&tokens)
        };
        let mut events = app.subscribe();
        let started = begin_login(
            Some(app.clone()),
            dir.path().to_path_buf(),
            app.oauth_login.clone(),
            endpoints,
            None,
            false,
        )
        .await
        .expect("start");
        let state = app.oauth_login.lock().unwrap().as_ref().expect("waits").state.clone();

        let done = complete_login(
            Some(app.clone()),
            dir.path(),
            &app.oauth_login,
            Some(&started.flow_id),
            &format!("http://127.0.0.1:1455/auth/callback?code=c&state={state}"),
        )
        .await;

        assert!(done.ok, "{:?}", done.error);
        told(&mut events, STATUS_SIGNED_IN, |s| s == Some(&ServiceAccess::Unverified)).await;
        told(&mut events, STATUS_SIGNED_IN, |s| s == Some(&ServiceAccess::Checking)).await;
        told(&mut events, STATUS_SIGNED_IN, |s| s == Some(&ServiceAccess::Verified)).await;
        assert_eq!(service.requests().len(), 1);
        let after_a_restart = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let snapshot = crate::commands::build_config_snapshot(&after_a_restart).expect("snapshot");
        assert_eq!(snapshot.skydive_status.oauth_service, Some(ServiceAccess::Verified));
    }

    #[tokio::test]
    async fn an_account_the_service_does_not_take_stays_signed_in_with_the_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let store = signed_in_until(dir.path(), unix_secs_now() + 86_400, None);
        // What every sign-in used to store, asked or not.
        store.store(OAUTH_SERVICE_STATUS_REF, &SecretValue::new("signed_in")).expect("store");
        let service = |app: &DesktopApp| {
            let snapshot = crate::commands::build_config_snapshot(app).expect("snapshot");
            assert!(snapshot.skydive_status.oauth_signed_in);
            snapshot.skydive_status.oauth_service.expect("signed in")
        };
        assert_eq!(service(&app), ServiceAccess::Unverified);
        let mut events = app.subscribe();
        let asks = |server: &TestHttpServer| CodexOAuthEndpoints {
            check_endpoint: server.url.clone(),
            ..CodexOAuthEndpoints::default()
        };

        let refusing = TestHttpServer::start(403, "{}");
        check_service_access_at(&app, &asks(&refusing)).await;
        let refused = told(&mut events, STATUS_SERVICE_UNAUTHORIZED, |_| true).await;
        assert!(refused.signed_in && refused.message.contains("403"), "{refused:?}");
        assert!(matches!(service(&app), ServiceAccess::Refused { .. }));

        let down = TestHttpServer::start(503, "{}");
        check_service_access_at(&app, &asks(&down)).await;
        assert!(matches!(service(&app), ServiceAccess::Failed { message } if message.contains("503")));

        change_config(&app, |cfg| {
            cfg.local_only = true;
            Ok(())
        })
        .await
        .expect("local only");
        check_service_access_at(&app, &CodexOAuthEndpoints::default()).await;
        assert!(matches!(service(&app), ServiceAccess::Failed { message } if message.contains("仅本地模式")));
    }

    #[tokio::test]
    async fn an_answer_about_an_account_that_left_is_not_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let store = signed_in_until(dir.path(), unix_secs_now() + 86_400, None);
        let service = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        let endpoints = CodexOAuthEndpoints {
            check_endpoint: format!("http://{}", service.local_addr().expect("address")),
            ..CodexOAuthEndpoints::default()
        };
        let (asked, was_asked) = tokio::sync::oneshot::channel();
        let (answer, may_answer) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut stream = accept(&service);
            crate::test_support::read_http_request(&mut stream);
            asked.send(()).expect("the test waits");
            may_answer
                .recv_timeout(Duration::from_secs(10))
                .expect("the test says when");
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        });
        let check = app.spawn({
            let app = app.clone();
            async move { check_service_access_at(&app, &endpoints).await }
        });
        was_asked.await.expect("asked");

        logout(Some(&app), dir.path(), &app.oauth_login).await.expect("sign out");
        answer.send(()).expect("the server waits");
        check.await.expect("check");
        server.join().expect("server");

        assert!(store.lookup(OAUTH_SERVICE_STATUS_REF).expect("read").is_none());
        signed_in_until(dir.path(), unix_secs_now() + 86_400, None);
        let snapshot = crate::commands::build_config_snapshot(&app).expect("snapshot");
        assert_eq!(snapshot.skydive_status.oauth_service, Some(ServiceAccess::Unverified));
    }

    #[tokio::test]
    async fn a_browser_that_does_not_open_is_told_and_the_sign_in_still_waits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let mut events = app.subscribe();

        let started = begin_login(
            Some(app.clone()),
            dir.path().to_path_buf(),
            app.oauth_login.clone(),
            CodexOAuthEndpoints::default(),
            Some(|_| Err("no browser here".to_owned())),
            false,
        )
        .await
        .expect("start");

        assert_eq!(started.browser_error.as_deref(), Some("no browser here"));
        assert_eq!(told(&mut events, STATUS_WAITING, |_| true).await.message, "no browser here");
        assert!(app.oauth_login.lock().unwrap().is_some());
        #[cfg(unix)]
        {
            started_with("true").expect("opened");
            started_with("false").unwrap_err();
        }
        started_with("no-such-program-anywhere").unwrap_err();
    }

    fn started_with(program: &str) -> Result<(), String> {
        super::started(Command::new(program))
    }
}
