//! Public host PKCE OAuth 2.0 loopback callback & authorization-code exchange
//! primitive reusing `zenpi`'s `CallbackServer`, `ManualSubmission`, and HTTP
//! transport without hardcoding Codex client credentials or assuming service
//! entitlements.

use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

use super::callback::{CallbackServer, ManualSubmission};
use super::{AuthError, LoginFlowId};

const MAX_TOKEN_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const PROMPT_ID: u64 = 1;

/// Configuration for one host-registered PKCE OAuth 2.0 client.
#[derive(Clone, Debug)]
pub struct PkceOAuthConfig {
    pub authorize_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    pub scope: Option<String>,
    /// Bind port (`0` selects an ephemeral IPv4 loopback port).
    pub callback_port: u16,
    /// Hostname used in `redirect_uri` (e.g. `"127.0.0.1"` or `"localhost"`).
    pub callback_host: String,
    /// Path component of `redirect_uri` (e.g. `"/auth/callback"`).
    pub callback_path: String,
}

/// Active loopback listener + PKCE verifier held in memory until code exchange.
pub struct PkceLoopbackSession {
    server: CallbackServer,
    submission: ManualSubmission,
    verifier: String,
    redirect_uri: String,
    authorization_url: String,
    token_endpoint: String,
    client_id: String,
}

/// Outcome of waiting for the browser callback and exchanging `code` -> token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PkceCallbackWait {
    Code(String),
    AccessDenied,
    LoginRequired,
    Cancelled,
    TimedOut,
    Failed(String),
}

/// Verified token payload parsed from the OAuth token endpoint response.
#[derive(Clone, Debug)]
pub struct ExchangedOAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in_secs: Option<u64>,
    pub scope: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PkceExchangeError {
    #[error("token endpoint rejected authorization code (HTTP {status})")]
    Rejected { status: u16, code: Option<String> },
    #[error("token exchange transport failed")]
    Transport,
    #[error("token endpoint returned an invalid payload")]
    InvalidResponse,
    #[error("token exchange cancelled")]
    Cancelled,
}

fn random_b64url() -> Result<String, String> {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| "randomness unavailable".to_owned())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Generate a 256-bit cryptographically random URL-safe base64 secret via OS CSPRNG (`getrandom`).
pub fn random_oauth_secret() -> Result<String, String> {
    random_b64url()
}

/// Single-winner OAuth callback arbitration handle wrapping `zenpi`'s `ManualSubmission`
/// so browser loopback reception and manual callback URL paste compete atomically under
/// one `flow_id` and `state`.
#[derive(Clone)]
pub struct LoopbackSubmissionHandle {
    flow_id: LoginFlowId,
    submission: ManualSubmission,
}

impl std::fmt::Debug for LoopbackSubmissionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackSubmissionHandle")
            .field("flow_id", &self.flow_id.0)
            .finish()
    }
}

impl LoopbackSubmissionHandle {
    pub fn new(flow_id: impl Into<String>, state: String, expected_redirect: String) -> Self {
        let flow_id = LoginFlowId(flow_id.into());
        let submission =
            ManualSubmission::with_redirect(flow_id.clone(), PROMPT_ID, state, expected_redirect);
        Self {
            flow_id,
            submission,
        }
    }

    /// Submit a user-pasted callback URL through the shared single-winner state validator.
    pub fn submit_manual_url(&self, callback_url: &str) -> Result<PkceCallbackWait, String> {
        self.submission
            .submit(&self.flow_id, PROMPT_ID, callback_url)
            .map_err(|err| err.to_string())?;
        self.take_result()
    }

    /// Atomically consume the winning callback result if one has arrived.
    pub fn take_result(&self) -> Result<PkceCallbackWait, String> {
        match self.submission.take().map_err(|err| err.to_string())? {
            Some(Ok(code)) => Ok(PkceCallbackWait::Code(code)),
            Some(Err(AuthError::AccessDenied)) => Ok(PkceCallbackWait::AccessDenied),
            Some(Err(AuthError::LoginRequired)) => Ok(PkceCallbackWait::LoginRequired),
            Some(Err(err)) => Ok(PkceCallbackWait::Failed(err.to_string())),
            None => Err("callback result already consumed".to_owned()),
        }
    }

    /// Close the handle, preventing any late loopback or manual callback from winning.
    pub fn close(&self) {
        self.submission.close();
    }
}

/// Bounded HTTP loopback callback listener reusing `zenpi`'s `CallbackServer`
/// (multi-connection non-blocking HTTP request framing, Host/path/method validation,
/// and strict loopback peer filtering).
pub struct LoopbackCallbackListener {
    server: CallbackServer,
}

impl LoopbackCallbackListener {
    /// Attempt to bind the loopback callback port. Returns `Ok(None)` when the port is
    /// already occupied so callers can fall back seamlessly to manual URL paste.
    pub fn try_bind(
        port: u16,
        expected_host: &str,
        expected_path: &str,
        include_ipv6: bool,
    ) -> Result<Option<Self>, String> {
        match CallbackServer::bind_loopback(port, expected_host, expected_path, include_ipv6) {
            Ok(server) => Ok(Some(Self { server })),
            Err(AuthError::CallbackPortInUse) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// Pump the bounded `CallbackServer` until a validated loopback callback arrives,
    /// `timeout` elapses, or `is_cancelled()` returns `true`.
    pub fn wait_for_callback(
        mut self,
        handle: &LoopbackSubmissionHandle,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> PkceCallbackWait {
        let deadline = Instant::now() + timeout;
        loop {
            if is_cancelled() {
                return PkceCallbackWait::Cancelled;
            }
            if Instant::now() >= deadline {
                return PkceCallbackWait::TimedOut;
            }
            if let Err(err) = self.server.pump(&handle.submission) {
                return PkceCallbackWait::Failed(err.to_string());
            }
            match handle.submission.take() {
                Ok(Some(Ok(code))) => return PkceCallbackWait::Code(code),
                Ok(Some(Err(AuthError::AccessDenied))) => return PkceCallbackWait::AccessDenied,
                Ok(Some(Err(AuthError::LoginRequired))) => return PkceCallbackWait::LoginRequired,
                Ok(Some(Err(err))) => return PkceCallbackWait::Failed(err.to_string()),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(err) => return PkceCallbackWait::Failed(err.to_string()),
            }
        }
    }
}

/// Compute RFC 7636 S256 PKCE challenge.
#[must_use]
pub fn pkce_s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

impl PkceLoopbackSession {
    /// Bind the loopback callback server and generate PKCE verifier, S256
    /// challenge, state, and full authorization URL.
    pub fn start(config: &PkceOAuthConfig) -> Result<Self, String> {
        let auth_base = Url::parse(config.authorize_endpoint.trim())
            .map_err(|_| "invalid authorize_endpoint".to_owned())?;
        if !matches!(auth_base.scheme(), "http" | "https") {
            return Err("authorize_endpoint must use http or https".to_owned());
        }
        let token_base = Url::parse(config.token_endpoint.trim())
            .map_err(|_| "invalid token_endpoint".to_owned())?;
        if !matches!(token_base.scheme(), "http" | "https") {
            return Err("token_endpoint must use http or https".to_owned());
        }
        if config.client_id.trim().is_empty() {
            return Err("client_id must be non-empty".to_owned());
        }
        let host = if config.callback_host.trim().is_empty() {
            "127.0.0.1"
        } else {
            config.callback_host.trim()
        };
        let path = if config.callback_path.starts_with('/') {
            config.callback_path.as_str()
        } else {
            "/auth/callback"
        };
        let include_ipv6 = host.eq_ignore_ascii_case("localhost") && config.callback_port != 0;
        let server = CallbackServer::bind_loopback(config.callback_port, host, path, include_ipv6)
            .map_err(|err| err.to_string())?;
        let port = server.port();
        let redirect_uri = format!("http://{host}:{port}{path}");
        let verifier = random_b64url()?;
        let state = random_b64url()?;
        let flow_id = LoginFlowId(random_b64url()?);
        let challenge = pkce_s256_challenge(&verifier);

        let mut url = auth_base;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("response_type", "code");
            pairs.append_pair("client_id", config.client_id.trim());
            if let Some(scope) = config
                .scope
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                pairs.append_pair("scope", scope);
            }
            pairs.append_pair("redirect_uri", &redirect_uri);
            pairs.append_pair("code_challenge", &challenge);
            pairs.append_pair("code_challenge_method", "S256");
            pairs.append_pair("state", &state);
        }

        let submission =
            ManualSubmission::with_redirect(flow_id, PROMPT_ID, state, redirect_uri.clone());
        Ok(Self {
            server,
            submission,
            verifier,
            redirect_uri,
            authorization_url: url.into(),
            token_endpoint: config.token_endpoint.trim().to_owned(),
            client_id: config.client_id.trim().to_owned(),
        })
    }

    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// Poll the bounded `CallbackServer` until a state-validated callback arrives,
    /// `timeout` expires, or `is_cancelled()` returns `true`.
    pub fn wait_for_code(
        mut self,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> (PkceCallbackWait, PkceCodeExchanger) {
        let deadline = Instant::now() + timeout;
        let wait = loop {
            if is_cancelled() {
                break PkceCallbackWait::Cancelled;
            }
            if Instant::now() >= deadline {
                break PkceCallbackWait::TimedOut;
            }
            if let Err(err) = self.server.pump(&self.submission) {
                break PkceCallbackWait::Failed(err.to_string());
            }
            match self.submission.take() {
                Ok(Some(Ok(code))) => break PkceCallbackWait::Code(code),
                Ok(Some(Err(AuthError::AccessDenied))) => break PkceCallbackWait::AccessDenied,
                Ok(Some(Err(AuthError::LoginRequired))) => break PkceCallbackWait::LoginRequired,
                Ok(Some(Err(err))) => break PkceCallbackWait::Failed(err.to_string()),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(err) => break PkceCallbackWait::Failed(err.to_string()),
            }
        };
        self.submission.close();
        drop(self.server);
        let exchanger = PkceCodeExchanger {
            verifier: self.verifier,
            redirect_uri: self.redirect_uri,
            token_endpoint: self.token_endpoint,
            client_id: self.client_id,
        };
        (wait, exchanger)
    }
}

/// Holds the in-memory PKCE `code_verifier` after the callback socket closes
/// and builds/executes the real `authorization_code` token exchange request.
pub struct PkceCodeExchanger {
    verifier: String,
    redirect_uri: String,
    token_endpoint: String,
    client_id: String,
}

#[derive(Deserialize)]
struct TokenWireResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    error: Option<String>,
}

impl PkceCodeExchanger {
    /// Build the `application/x-www-form-urlencoded` body carrying `code`,
    /// `code_verifier`, `client_id`, and `redirect_uri`.
    pub fn build_form_body(&self, code: &str) -> Result<Vec<u8>, PkceExchangeError> {
        let trimmed = code.trim();
        if trimmed.is_empty()
            || trimmed.len() > 8 * 1024
            || trimmed.chars().any(char::is_control)
            || self.verifier.trim().is_empty()
            || self.verifier.len() > MAX_TOKEN_BYTES
        {
            return Err(PkceExchangeError::InvalidResponse);
        }
        Ok(url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "authorization_code"),
                ("client_id", self.client_id.as_str()),
                ("code", trimmed),
                ("code_verifier", self.verifier.as_str()),
                ("redirect_uri", self.redirect_uri.as_str()),
            ])
            .finish()
            .into_bytes())
    }

    #[must_use]
    pub fn token_endpoint(&self) -> &str {
        &self.token_endpoint
    }

    /// Execute the HTTP `POST` token exchange using `zenpi`'s bounded transport.
    pub fn exchange_code(
        &self,
        code: &str,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ExchangedOAuthTokens, PkceExchangeError> {
        if is_cancelled() {
            return Err(PkceExchangeError::Cancelled);
        }
        let body = self.build_form_body(code)?;
        let deadline = Instant::now() + timeout;
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .build();
        let client = crate::backend::transport::client(config);
        let builder = client
            .post(&self.token_endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json");
        let cancelled = || is_cancelled() || Instant::now() >= deadline;
        let mut response = crate::backend::transport::send_bytes(builder, &body, &cancelled)
            .map_err(|_| {
                if is_cancelled() {
                    PkceExchangeError::Cancelled
                } else {
                    PkceExchangeError::Transport
                }
            })?;
        let status = response.status().as_u16();
        let bytes = crate::backend::transport::read_bytes(
            response.body_mut(),
            MAX_TOKEN_RESPONSE_BYTES,
            &cancelled,
        )
        .map_err(|_| {
            if is_cancelled() {
                PkceExchangeError::Cancelled
            } else {
                PkceExchangeError::Transport
            }
        })?;
        if !(200..=299).contains(&status) {
            let error_code = serde_json::from_slice::<TokenWireResponse>(&bytes)
                .ok()
                .and_then(|parsed| parsed.error);
            return Err(PkceExchangeError::Rejected {
                status,
                code: error_code,
            });
        }
        let parsed: TokenWireResponse =
            serde_json::from_slice(&bytes).map_err(|_| PkceExchangeError::InvalidResponse)?;
        let access_token = parsed
            .access_token
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= MAX_TOKEN_BYTES
                    && !value.chars().any(char::is_control)
            })
            .ok_or(PkceExchangeError::InvalidResponse)?;
        let refresh_token = parsed
            .refresh_token
            .map(|value| value.trim().to_owned())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= MAX_TOKEN_BYTES
                    && !value.chars().any(char::is_control)
            });
        Ok(ExchangedOAuthTokens {
            access_token,
            refresh_token,
            expires_in_secs: parsed.expires_in,
            scope: parsed.scope,
        })
    }
}
