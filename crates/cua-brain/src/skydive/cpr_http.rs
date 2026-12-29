//! CPR Skydive control-plane HTTP client (P1–P4).
//!
//! Ported from `OpenDive/src/net/signaling.rs` (MIT) for the IPv4-forced,
//! proxy-fallback route plan, then rewritten to the strict CPR gateway contract
//! at `https://relay.example.invalid`:
//!
//! - P1 `POST /realtime/sd`: queryless, `X-CPR-Skydive-Media-Mode`
//!   (`direct` | `cpr_relay`), 10 MiB request cap, 2 MiB 201 cap, exact
//!   non-201 status/code mapping, and the **2xx zero-retry invariant**.
//! - P2 `GET /backend-api/tbo/primary`: 3 s timeout, `X-OpenAI-Product-Sku: aeon`.
//! - P3 `GET /backend-api/wham/usage?source=skydive`: 10 s timeout.
//! - P4 `POST /backend-api/conversation/voice/skydive/feedback/complete`: 60 s timeout.
//!
//! The client never sends `X-OpenAI-Authorization` and never touches Statsig or
//! CES telemetry endpoints. The API key is held in a redacted [`SecretString`]
//! and is never logged or included in error text.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use url::Url;

/// Default CPR Skydive gateway base URL.
pub const DEFAULT_BASE_URL: &str = "https://relay.example.invalid";
/// Required prefix of the official Skydive User-Agent.
pub const SKYDIVE_USER_AGENT_PREFIX: &str = "Skydive/1.0 (";
/// Default Skydive User-Agent (Windows 10.0.26200 profile).
pub const DEFAULT_SKYDIVE_USER_AGENT: &str = "Skydive/1.0 (Windows 10.0.26200) SkydiveEvents/1";
/// Default `OAI-Client-Version` value matching Skydive.exe 26.1215.41732.
pub const DEFAULT_CLIENT_VERSION: &str = "26.1215.41732";
/// Header negotiating and echoing the CPR media mode.
pub const X_CPR_SKYDIVE_MEDIA_MODE_HEADER: &str = "x-cpr-skydive-media-mode";
/// Header carrying the reservation cache expiry.
pub const OPENAI_CACHE_EXPIRES_AT_HEADER: &str = "openai-cache-expires-at";

/// P1 request body limit (10 MiB).
pub const MAX_OFFER_BYTES: usize = 10 * 1024 * 1024;
/// Bootstrap session object limit (8 MiB).
pub const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
/// Application context limit (32,768 B).
pub const MAX_CONTEXT_BYTES: usize = 32_768;
/// Task snapshot limit (7 MiB).
pub const MAX_SNAPSHOT_BYTES: usize = 7 * 1024 * 1024;
/// P1 201 response body limit (2 MiB).
pub const MAX_SIGNALING_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// P1 client timeout (20 s, compatible with the CPR 18 s gateway budget).
pub const P1_TIMEOUT: Duration = Duration::from_secs(20);
/// P2 timeout.
pub const P2_TIMEOUT: Duration = Duration::from_secs(10);
/// P3 timeout.
pub const P3_TIMEOUT: Duration = Duration::from_secs(10);
/// P4 timeout.
pub const P4_TIMEOUT: Duration = Duration::from_secs(60);
/// Short TTL for the cached `dot_id`.
pub const PRIMARY_DOT_CACHE_TTL: Duration = Duration::from_secs(300);

const ENDPOINT_P1: &str = "POST /realtime/sd";
const ENDPOINT_P2: &str = "GET /backend-api/tbo/primary";
const ENDPOINT_P3: &str = "GET /backend-api/wham/usage";
const ENDPOINT_P4: &str = "POST /backend-api/conversation/voice/skydive/feedback/complete";

/// A string whose contents are never rendered by `Debug` or `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicitly exposes the secret for the single place that builds the
    /// `Authorization` header.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Validates the official "bare token" charset `[A-Za-z0-9\-._~+/=]`
    /// with no whitespace and no `Bearer ` prefix.
    pub fn validate_bare_token(token: &str) -> Result<(), CprError> {
        if token.is_empty() {
            return Err(CprError::InvalidCredential(
                "credential is empty".to_owned(),
            ));
        }
        if token.starts_with("Bearer ") {
            return Err(CprError::InvalidCredential(
                "use the credential by itself, without spaces or the 'Bearer' prefix".to_owned(),
            ));
        }
        for character in token.chars() {
            let allowed = character.is_ascii_alphanumeric()
                || matches!(character, '-' | '.' | '_' | '~' | '+' | '/' | '=');
            if !allowed {
                return Err(CprError::InvalidCredential(
                    "use the credential by itself, without spaces or the 'Bearer' prefix".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// CPR media transport mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveMediaMode {
    #[default]
    Direct,
    CprRelay,
}

impl SkydiveMediaMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::CprRelay => "cpr_relay",
        }
    }

    #[must_use]
    pub fn parse_header(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("direct") {
            Some(Self::Direct)
        } else if trimmed.eq_ignore_ascii_case("cpr_relay") {
            Some(Self::CprRelay)
        } else {
            None
        }
    }
}

/// Configuration for [`CprHttpClient`].
#[derive(Clone, Debug)]
pub struct CprClientConfig {
    pub base_url: String,
    pub api_key: SecretString,
    pub user_agent: String,
    pub client_version: String,
    pub media_mode: SkydiveMediaMode,
    /// When `false`, omit `X-CPR-Skydive-Media-Mode` so the gateway selects its
    /// configured default media mode (e.g. `cpr_relay`).
    pub send_media_mode_header: bool,
    pub proxy_override: Option<String>,
}

impl CprClientConfig {
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key: SecretString::new(api_key),
            user_agent: DEFAULT_SKYDIVE_USER_AGENT.to_owned(),
            client_version: DEFAULT_CLIENT_VERSION.to_owned(),
            media_mode: SkydiveMediaMode::Direct,
            send_media_mode_header: true,
            proxy_override: None,
        }
    }

    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    #[must_use]
    pub fn with_client_version(mut self, client_version: impl Into<String>) -> Self {
        self.client_version = client_version.into();
        self
    }

    #[must_use]
    pub fn with_media_mode(mut self, media_mode: SkydiveMediaMode) -> Self {
        self.media_mode = media_mode;
        self.send_media_mode_header = true;
        self
    }

    /// Omit `X-CPR-Skydive-Media-Mode` on P1 signaling so the CPR gateway applies
    /// its default media mode (e.g., `cpr_relay`) and echoes it back.
    #[must_use]
    pub fn with_gateway_default_media_mode(mut self) -> Self {
        self.send_media_mode_header = false;
        self
    }

    #[must_use]
    pub fn with_proxy_override(mut self, proxy_override: Option<String>) -> Self {
        self.proxy_override = proxy_override;
        self
    }

    /// Validates the credential charset, User-Agent prefix, version header and base URL.
    pub fn validate(&self) -> Result<(), CprError> {
        SecretString::validate_bare_token(self.api_key.expose_secret())?;
        if !self.user_agent.starts_with(SKYDIVE_USER_AGENT_PREFIX) {
            return Err(CprError::InvalidConfig(format!(
                "user_agent must start with {SKYDIVE_USER_AGENT_PREFIX:?}"
            )));
        }
        validate_header_value("user_agent", &self.user_agent)?;
        if self.client_version.trim().is_empty() {
            return Err(CprError::InvalidConfig(
                "client_version must not be empty".to_owned(),
            ));
        }
        validate_header_value("client_version", &self.client_version)?;
        let url = Url::parse(&self.base_url).map_err(|err| {
            CprError::InvalidConfig(format!("base_url {:?} is not a URL: {err}", self.base_url))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(CprError::InvalidConfig(
                "base_url must use http or https".to_owned(),
            ));
        }
        if url.host_str().is_none() {
            return Err(CprError::InvalidConfig(
                "base_url must include a host".to_owned(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(CprError::InvalidConfig(
                "base_url must not carry a query or fragment".to_owned(),
            ));
        }
        Ok(())
    }
}

fn validate_header_value(name: &str, value: &str) -> Result<(), CprError> {
    if value
        .chars()
        .any(|c| c.is_control() || c == '\r' || c == '\n')
    {
        return Err(CprError::InvalidConfig(format!(
            "{name} must be a single-line header value"
        )));
    }
    Ok(())
}

fn format_http_error(
    endpoint: &str,
    request_url: Option<&str>,
    status: u16,
    allow: Option<&str>,
    message: &str,
    code: Option<&str>,
) -> String {
    let target = match request_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => {
            let method = endpoint.split_whitespace().next().unwrap_or("");
            if method.is_empty() {
                url.to_owned()
            } else {
                format!("{method} {url}")
            }
        }
        None => endpoint.to_owned(),
    };
    let allow_suffix = match allow.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => format!(" (allow={value})"),
        None => String::new(),
    };
    format!(
        "Skydive {target} returned HTTP {status}{allow_suffix}: {message} ({})",
        code.unwrap_or("http_error")
    )
}

/// Structured error type for every CPR control-plane call.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CprError {
    #[error("invalid Skydive client configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid Skydive credential: {0}")]
    InvalidCredential(String),
    #[error("invalid Skydive offer payload: {0}")]
    InvalidOffer(String),
    #[error("Skydive {endpoint} payload exceeds {limit} bytes (actual {actual})")]
    PayloadTooLarge {
        endpoint: &'static str,
        limit: usize,
        actual: usize,
    },
    #[error("Skydive {endpoint} response exceeds {limit} bytes (HTTP {status})")]
    ResponseTooLarge {
        endpoint: &'static str,
        status: u16,
        limit: usize,
    },
    #[error("Skydive {endpoint} request timed out")]
    Timeout { endpoint: &'static str },
    #[error("Skydive {endpoint} network error: {message}")]
    Network {
        endpoint: &'static str,
        message: String,
        connect_failure: bool,
    },
    #[error("{}", format_http_error(endpoint, request_url.as_deref(), *status, allow.as_deref(), message, code.as_deref()))]
    Http {
        endpoint: &'static str,
        status: u16,
        code: Option<String>,
        message: String,
        retryable: bool,
        request_url: Option<String>,
        allow: Option<String>,
    },
    #[error("Skydive {endpoint} returned an invalid HTTP {status} response: {reason}")]
    InvalidResponse {
        endpoint: &'static str,
        status: u16,
        code: Option<String>,
        reason: String,
    },
    #[error("Skydive {endpoint} request encoding failed: {message}")]
    Encode {
        endpoint: &'static str,
        message: String,
    },
}

impl CprError {
    /// HTTP status when one was received.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::ResponseTooLarge { status, .. }
            | Self::Http { status, .. }
            | Self::InvalidResponse { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Effective error code for HTTP failures.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Http { code, .. } | Self::InvalidResponse { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// Endpoint label identifying which control-plane call failed.
    #[must_use]
    pub fn endpoint(&self) -> &'static str {
        match self {
            Self::PayloadTooLarge { endpoint, .. }
            | Self::ResponseTooLarge { endpoint, .. }
            | Self::Timeout { endpoint }
            | Self::Network { endpoint, .. }
            | Self::Http { endpoint, .. }
            | Self::InvalidResponse { endpoint, .. }
            | Self::Encode { endpoint, .. } => endpoint,
            Self::InvalidConfig(_) | Self::InvalidCredential(_) | Self::InvalidOffer(_) => "config",
        }
    }

    /// Whether the documented retry policy allows a caller-initiated retry.
    ///
    /// The client itself never re-POSTs after any HTTP response. In particular
    /// every 2xx failure (`InvalidResponse`, `ResponseTooLarge`) is terminal.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http { retryable, .. } => *retryable,
            _ => false,
        }
    }
}

/// Parsed 201 response from P1 `POST /realtime/sd`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalingAnswer {
    pub http_status: u16,
    pub session_id: String,
    pub transport_type: String,
    pub sdp: String,
    pub echoed_media_mode: Option<String>,
    pub cache_expires_at: Option<String>,
}

/// Parsed P2 `GET /backend-api/tbo/primary` response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryDotResponse {
    pub available: bool,
    pub aeon_id: Option<String>,
    pub thread_id: Option<String>,
    pub generation: Option<i64>,
    pub selected_at: Option<i64>,
    pub messaging_room_id: Option<String>,
}

/// One usage window inside a wham response.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WhamWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_window_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_after_seconds: Option<u64>,
}

/// One sidebar usage warning entry returned by P3 (`wham/usage`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SidebarUsageWarning {
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Parsed P3 `GET /backend-api/wham/usage?source=skydive` response.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WhamUsageResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_model_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_window_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_window: Option<WhamWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidebar_usage_warnings: Vec<SidebarUsageWarning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_warning: Option<String>,
}

impl WhamUsageResponse {
    /// Parses a raw JSON body tolerantly (numeric fields accept strings too)
    /// and preserves all parsed string fields verbatim for local diagnostics.
    #[must_use]
    pub fn from_json(value: &Value, _secret: &str) -> Self {
        let sidebar_usage_warnings = value
            .get("sidebar_usage_warnings")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| match item {
                        Value::Object(map) => SidebarUsageWarning {
                            kind: as_opt_str(map.get("type")),
                            message: as_opt_str(map.get("message")),
                        },
                        Value::String(text) => SidebarUsageWarning {
                            kind: Some(text.clone()),
                            message: None,
                        },
                        other => SidebarUsageWarning {
                            kind: Some(other.to_string()),
                            message: None,
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        let secondary_window = value
            .get("secondary_window")
            .filter(|v| v.is_object())
            .map(|window| WhamWindow {
                used_percent: as_opt_f64(window.get("used_percent")),
                limit_window_seconds: as_opt_u64(window.get("limit_window_seconds")),
                reset_at: as_opt_i64(window.get("reset_at")),
                reset_after_seconds: as_opt_u64(window.get("reset_after_seconds")),
            });
        Self {
            account_id: as_opt_str(value.get("account_id")),
            user_id: as_opt_str(value.get("user_id")),
            rate_limit_reached: as_opt_bool(value.get("rate_limit_reached")),
            rate_limit_reached_type: as_opt_str(value.get("rate_limit_reached_type")),
            blocked_model_slug: as_opt_str(value.get("blocked_model_slug")),
            limit_window_seconds: as_opt_u64(value.get("limit_window_seconds")),
            secondary_window,
            reset_at: as_opt_i64(value.get("reset_at")),
            sidebar_usage_warnings,
            plan_type: as_opt_str(value.get("plan_type")),
            rate_limit_warning: as_opt_str(value.get("rate_limit_warning")),
        }
    }
}

fn as_opt_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn as_opt_bool(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

fn as_opt_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn as_opt_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_opt_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// Feedback cause values accepted by P4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackCause {
    ThumbsUp,
    ThumbsDown,
}

impl FeedbackCause {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThumbsUp => "thumbs_up",
            Self::ThumbsDown => "thumbs_down",
        }
    }
}

/// P4 feedback request with exactly the official four wire keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedbackRequest {
    pub cause: FeedbackCause,
    pub description: String,
    pub share_email: bool,
    pub skydive_session: Value,
}

impl FeedbackRequest {
    /// Builds and validates a feedback request.
    pub fn new(
        cause: FeedbackCause,
        description: impl Into<String>,
        share_email: bool,
        skydive_session: Value,
    ) -> Result<Self, CprError> {
        let request = Self {
            cause,
            description: description.into(),
            share_email,
            skydive_session,
        };
        request.validate()?;
        Ok(request)
    }

    pub fn validate(&self) -> Result<(), CprError> {
        if self.description.trim().is_empty() {
            return Err(CprError::InvalidConfig(
                "feedback description must not be empty".to_owned(),
            ));
        }
        if !self.skydive_session.is_object() {
            return Err(CprError::InvalidConfig(
                "feedback skydive_session must be a JSON object".to_owned(),
            ));
        }
        Ok(())
    }
}

/// P4 response parsed from either `{status: "submitted"}` or `{submitted: true}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackReceipt {
    pub submitted: bool,
    pub status: Option<String>,
}

/// Validates an offer body against the documented P1 size limits before any
/// byte is sent.
pub fn validate_offer_payload(offer_body: &[u8]) -> Result<(), CprError> {
    if offer_body.len() > MAX_OFFER_BYTES {
        return Err(CprError::PayloadTooLarge {
            endpoint: "offer",
            limit: MAX_OFFER_BYTES,
            actual: offer_body.len(),
        });
    }
    let value: Value = serde_json::from_slice(offer_body)
        .map_err(|err| CprError::InvalidOffer(format!("offer body is not valid JSON: {err}")))?;
    let session = value
        .get("session")
        .filter(|v| v.is_object())
        .ok_or_else(|| CprError::InvalidOffer("offer body is missing the session object".to_owned()))?;
    let session_len = serde_json::to_vec(session)
        .map_err(|err| CprError::InvalidOffer(err.to_string()))?
        .len();
    if session_len > MAX_SESSION_BYTES {
        return Err(CprError::PayloadTooLarge {
            endpoint: "session",
            limit: MAX_SESSION_BYTES,
            actual: session_len,
        });
    }
    if let Some(context) = session.get("context").and_then(Value::as_str) {
        if context.len() > MAX_CONTEXT_BYTES {
            return Err(CprError::PayloadTooLarge {
                endpoint: "context",
                limit: MAX_CONTEXT_BYTES,
                actual: context.len(),
            });
        }
    }
    if let Some(snapshot) = session.get("state_snapshot") {
        let snapshot_len = serde_json::to_vec(snapshot)
            .map_err(|err| CprError::InvalidOffer(err.to_string()))?
            .len();
        if snapshot_len > MAX_SNAPSHOT_BYTES {
            return Err(CprError::PayloadTooLarge {
                endpoint: "task_snapshot",
                limit: MAX_SNAPSHOT_BYTES,
                actual: snapshot_len,
            });
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct RoutePlan {
    label: &'static str,
    proxy: Option<String>,
    connect_timeout: Duration,
    http1_only: bool,
}

fn proxy_is_reachable(proxy_url: &str) -> bool {
    let stripped = proxy_url
        .split("://")
        .nth(1)
        .unwrap_or(proxy_url)
        .split('/')
        .next()
        .unwrap_or("");
    let host_port = stripped.rsplit('@').next().unwrap_or(stripped);
    if host_port.is_empty() {
        return false;
    }
    if let Ok(addrs) = host_port.to_socket_addrs() {
        for addr in addrs.take(2) {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                return true;
            }
        }
    }
    false
}

fn detect_env_proxy() -> Option<String> {
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(value) = std::env::var(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn normalize_proxy_url(raw: &str) -> String {
    if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("http://{raw}")
    }
}

/// Ported OpenDive route plan: direct IPv4 first, optional HTTP/1.1 fallback,
/// and proxy routes used only after a pre-connect network failure.
fn build_route_plan(proxy_override: Option<&str>) -> Vec<RoutePlan> {
    if let Some(override_value) = proxy_override.map(str::trim).filter(|s| !s.is_empty()) {
        if override_value.eq_ignore_ascii_case("direct")
            || override_value.eq_ignore_ascii_case("none")
        {
            return vec![
                RoutePlan {
                    label: "override:direct-v4",
                    proxy: None,
                    connect_timeout: Duration::from_secs(4),
                    http1_only: false,
                },
                RoutePlan {
                    label: "override:direct-v4-h1",
                    proxy: None,
                    connect_timeout: Duration::from_secs(5),
                    http1_only: true,
                },
            ];
        }
        let url = normalize_proxy_url(override_value);
        return vec![
            RoutePlan {
                label: "override:proxy",
                proxy: Some(url.clone()),
                connect_timeout: Duration::from_secs(4),
                http1_only: false,
            },
            RoutePlan {
                label: "override:proxy-h1",
                proxy: Some(url),
                connect_timeout: Duration::from_secs(5),
                http1_only: true,
            },
            RoutePlan {
                label: "direct-v4-fallback",
                proxy: None,
                connect_timeout: Duration::from_secs(4),
                http1_only: false,
            },
        ];
    }

    let direct_first = RoutePlan {
        label: "direct-v4",
        proxy: None,
        connect_timeout: Duration::from_millis(3500),
        http1_only: false,
    };
    if let Some(proxy_url) = detect_env_proxy() {
        if proxy_is_reachable(&proxy_url) {
            return vec![
                direct_first,
                RoutePlan {
                    label: "proxy",
                    proxy: Some(proxy_url.clone()),
                    connect_timeout: Duration::from_secs(4),
                    http1_only: false,
                },
                RoutePlan {
                    label: "proxy-h1",
                    proxy: Some(proxy_url),
                    connect_timeout: Duration::from_secs(5),
                    http1_only: true,
                },
            ];
        }
        return vec![
            direct_first,
            RoutePlan {
                label: "direct-v4-h1",
                proxy: None,
                connect_timeout: Duration::from_secs(5),
                http1_only: true,
            },
        ];
    }
    vec![
        direct_first,
        RoutePlan {
            label: "direct-v4-2",
            proxy: None,
            connect_timeout: Duration::from_secs(5),
            http1_only: false,
        },
        RoutePlan {
            label: "direct-v4-h1",
            proxy: None,
            connect_timeout: Duration::from_secs(5),
            http1_only: true,
        },
    ]
}

enum BodyReadError {
    TooLarge,
    Transport(String),
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if let Some(length) = response.content_length() {
        if usize::try_from(length).unwrap_or(usize::MAX) > limit {
            return Err(BodyReadError::TooLarge);
        }
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(BodyReadError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => return Err(BodyReadError::Transport(err.to_string())),
        }
    }
    Ok(body)
}

async fn read_error_body(mut response: reqwest::Response) -> Result<Vec<u8>, (Vec<u8>, String)> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => return Ok(body),
            Err(err) => return Err((body, err.to_string())),
        }
    }
}

fn decode_error_body(
    result: Result<Vec<u8>, (Vec<u8>, String)>,
    secret: &str,
) -> (Option<String>, Option<String>) {
    match result {
        Ok(body) => parse_error_envelope(&body, secret),
        Err((partial, read_err)) => {
            let (code, partial_msg) = parse_error_envelope(&partial, secret);
            let message = match partial_msg {
                Some(prefix) => format!("{prefix} (failed reading error body: {read_err})"),
                None => format!("failed reading error body: {read_err}"),
            };
            (code, Some(message))
        }
    }
}

fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Extracts `(code, message)` from an OpenAI-style error envelope verbatim
/// without mechanical redaction or length truncation.
fn parse_error_envelope(body: &[u8], _secret: &str) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        let snippet = String::from_utf8_lossy(body);
        let trimmed = snippet.trim();
        return (
            None,
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            },
        );
    };
    let error = value.get("error");
    let raw_code = error
        .and_then(|e| e.get("code"))
        .and_then(|c| match c {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            _ => None,
        })
        .or_else(|| as_opt_str(value.get("code")));
    let raw_message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| error.and_then(Value::as_str).map(str::to_owned))
        .or_else(|| as_opt_str(value.get("message")))
        .or_else(|| as_opt_str(value.get("error_description")))
        .or_else(|| as_opt_str(value.get("detail")))
        .or_else(|| {
            let rendered = value.to_string();
            (rendered != "{}").then_some(rendered)
        });
    (raw_code, raw_message)
}

/// Lossless passthrough for local diagnostic text.
///
/// Per `AGENTS.md`, upstream error messages, URLs, account IDs, and diagnostic
/// payloads are preserved verbatim without mechanical token guessing, control
/// character mangling, or length truncation.
#[must_use]
pub fn sanitize_remote_text(raw: &str, _secret: &str) -> String {
    raw.to_owned()
}

/// Returns a trimmed non-empty remote error code verbatim without character-set
/// whitelist filtering or token-shape rejection.
#[must_use]
pub fn sanitize_remote_code(raw: &str, _secret: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Maps a non-2xx P1 status to the exact documented error with retry policy.
pub fn map_signaling_status(
    status: u16,
    response_code: Option<String>,
    response_message: Option<String>,
) -> CprError {
    map_signaling_status_with_meta(status, response_code, response_message, None, None)
}

fn map_signaling_status_with_meta(
    status: u16,
    response_code: Option<String>,
    response_message: Option<String>,
    request_url: Option<String>,
    allow: Option<String>,
) -> CprError {
    let default_code = match status {
        400 => "invalid_request",
        401 => "unauthorized",
        403 => "forbidden",
        408 => "timeout",
        413 => "payload_too_large",
        429 => "rate_limited",
        502 => "invalid_upstream_response",
        503 => "service_unavailable",
        504 => "request_timeout",
        _ => "http_error",
    };
    let code = response_code
        .and_then(|value| sanitize_remote_code(&value, ""))
        .unwrap_or_else(|| default_code.to_owned());
    let retryable = match status {
        408 | 429 | 504 => true,
        503 => code != "skydive_media_relay_unavailable",
        _ => false,
    };
    let message = response_message
        .map(|value| sanitize_remote_text(&value, ""))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("HTTP {status}"));
    CprError::Http {
        endpoint: ENDPOINT_P1,
        status,
        code: Some(code),
        message,
        retryable,
        request_url,
        allow,
    }
}

fn map_control_status(
    endpoint: &'static str,
    status: u16,
    response_code: Option<String>,
    response_message: Option<String>,
    request_url: Option<String>,
    allow: Option<String>,
) -> CprError {
    let default_code = match status {
        400 => "invalid_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        408 => "timeout",
        413 => "payload_too_large",
        429 => "rate_limited",
        500..=599 => "unavailable",
        _ => "http_error",
    };
    let code = response_code
        .and_then(|value| sanitize_remote_code(&value, ""))
        .unwrap_or_else(|| default_code.to_owned());
    let retryable = matches!(status, 408 | 429 | 500..=599);
    let message = response_message
        .map(|value| sanitize_remote_text(&value, ""))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("HTTP {status}"));
    CprError::Http {
        endpoint,
        status,
        code: Some(code),
        message,
        retryable,
        request_url,
        allow,
    }
}

#[derive(Default)]
struct DotCache {
    dot_id: Option<String>,
    fetched_at: Option<Instant>,
}

/// P1 milestones, independent of WebRTC media and tool negotiation.
pub enum SignalingEvent {
    OfferDispatched,
    SessionConfirmed(String),
}

pub type SignalingObserver = Arc<dyn Fn(SignalingEvent) + Send + Sync>;

/// CPR Skydive control-plane HTTP client.
pub struct CprHttpClient {
    pub(super) signaling_observer: Option<SignalingObserver>,
    config: CprClientConfig,
    base_url: String,
    force_ipv4_direct: bool,
    p1_timeout: Duration,
    dot_cache: Mutex<DotCache>,
}

impl CprHttpClient {
    /// Validates configuration and creates a client.
    pub fn new(config: CprClientConfig) -> Result<Self, CprError> {
        config.validate()?;
        let base_url = config.base_url.trim_end_matches('/').to_owned();
        let parsed = Url::parse(&base_url)
            .map_err(|err| CprError::InvalidConfig(format!("base_url is not a URL: {err}")))?;
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let loopback = host == "localhost"
            || host == "::1"
            || host == "[::1]"
            || host
                .parse::<IpAddr>()
                .map(|addr| addr.is_loopback())
                .unwrap_or(false);
        Ok(Self {
            config,
            base_url,
            force_ipv4_direct: !loopback,
            signaling_observer: None,
            p1_timeout: P1_TIMEOUT,
            dot_cache: Mutex::new(DotCache::default()),
        })
    }

    #[must_use]
    pub fn config(&self) -> &CprClientConfig {
        &self.config
    }

    #[must_use]
    pub fn media_mode(&self) -> SkydiveMediaMode {
        self.config.media_mode
    }

    /// Whether P1 signaling explicitly sends `X-CPR-Skydive-Media-Mode`.
    #[must_use]
    pub fn sends_media_mode_header(&self) -> bool {
        self.config.send_media_mode_header
    }

    /// Switches the media mode used by subsequent P1 exchanges.
    pub fn set_media_mode(&mut self, media_mode: SkydiveMediaMode) {
        self.config.media_mode = media_mode;
        self.config.send_media_mode_header = true;
    }

    /// Overrides the P1 request timeout (tests use a short value).
    pub fn set_p1_timeout(&mut self, timeout: Duration) {
        self.p1_timeout = timeout;
    }

    #[must_use]
    pub fn p1_timeout(&self) -> Duration {
        self.p1_timeout
    }

    fn build_http_client(
        &self,
        route: &RoutePlan,
        total_timeout: Duration,
    ) -> Result<reqwest::Client, CprError> {
        let mut builder = reqwest::Client::builder()
            .timeout(total_timeout)
            .connect_timeout(route.connect_timeout)
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        if route.http1_only {
            builder = builder.http1_only();
        }
        if let Some(proxy_url) = &route.proxy {
            let proxy = reqwest::Proxy::all(proxy_url).map_err(|err| {
                CprError::InvalidConfig(format!("invalid proxy URL {proxy_url:?}: {err}"))
            })?;
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
            // Forced IPv4 only on direct non-loopback connections avoids
            // Fake-IP TUN IPv6 blackhole stalls; loopback keeps default stack.
            if self.force_ipv4_direct {
                builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            }
        }
        builder
            .build()
            .map_err(|err| CprError::InvalidConfig(format!("failed building HTTP client: {err}")))
    }

    async fn send_with_routes<F>(
        &self,
        endpoint: &'static str,
        total_timeout: Duration,
        build: F,
    ) -> Result<reqwest::Response, CprError>
    where
        F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    {
        let routes = build_route_plan(self.config.proxy_override.as_deref());
        let mut last_connect_error: Option<CprError> = None;
        for route in routes {
            let client = match self.build_http_client(&route, total_timeout) {
                Ok(client) => client,
                Err(err) => {
                    last_connect_error = Some(err);
                    continue;
                }
            };
            let request = build(&client);
            match request.send().await {
                Ok(response) => return Ok(response),
                Err(err) => {
                    let pre_connect = err.is_connect();
                    let is_timeout = err.is_timeout();
                    let error_detail = err.to_string();
                    let mapped = if pre_connect {
                        CprError::Network {
                            endpoint,
                            message: format!("{error_detail} ({})", route.label),
                            connect_failure: true,
                        }
                    } else if is_timeout {
                        CprError::Timeout { endpoint }
                    } else {
                        CprError::Network {
                            endpoint,
                            message: format!("{error_detail} ({})", route.label),
                            connect_failure: false,
                        }
                    };
                    // Proxy/direct fallback is allowed only for a pre-connect
                    // network failure: once the request might have reached the
                    // server it must never be replayed.
                    if pre_connect {
                        last_connect_error = Some(mapped);
                        continue;
                    }
                    return Err(mapped);
                }
            }
        }
        Err(last_connect_error.unwrap_or_else(|| CprError::Network {
            endpoint,
            message: "no route available".to_owned(),
            connect_failure: true,
        }))
    }

    fn bearer_header(&self) -> String {
        format!("Bearer {}", self.config.api_key.expose_secret())
    }

    /// P1: exchanges the local WebRTC offer for the remote answer.
    ///
    /// Executes exactly one HTTP request attempt per call aside from pre-connect
    /// route fallback. Any HTTP response — including every 2xx status whose body
    /// is malformed, oversized or missing fields — is terminal and never retried.
    pub async fn post_realtime_sd(
        &self,
        offer_body: &[u8],
    ) -> Result<SignalingAnswer, CprError> {
        validate_offer_payload(offer_body)?;
        let url = format!("{}/realtime/sd", self.base_url);
        let media_mode = self.config.media_mode;
        let send_media_mode_header = self.config.send_media_mode_header;
        let body = Bytes::copy_from_slice(offer_body);
        let request_url = url.clone();
        let response = {
            let bearer = self.bearer_header();
            let user_agent = self.config.user_agent.clone();
            let client_version = self.config.client_version.clone();
            self.send_with_routes(ENDPOINT_P1, self.p1_timeout, move |client| {
                let req = client
                    .post(&url)
                    .header(reqwest::header::AUTHORIZATION, &bearer)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header(reqwest::header::USER_AGENT, &user_agent)
                    .header("OAI-Client-Version", &client_version);
                let req = if send_media_mode_header {
                    req.header(X_CPR_SKYDIVE_MEDIA_MODE_HEADER, media_mode.as_str())
                } else {
                    req
                };
                let Some(observer) = self.signaling_observer.clone() else {
                    return req.body(body.clone());
                };
                // Hyper pulls the offer from this stream on the connected request, not
                // while resolving DNS, establishing TLS, or trying a failed proxy route.
                let body = body.clone();
                req.header(reqwest::header::CONTENT_LENGTH, body.len())
                    .body(reqwest::Body::wrap_stream(futures::stream::once(async move {
                        observer(SignalingEvent::OfferDispatched);
                        Ok::<_, std::convert::Infallible>(body)
                    })))
            })
            .await?
        };
        self.handle_signaling_response(response, request_url).await
    }

    async fn handle_signaling_response(
        &self,
        response: reqwest::Response,
        request_url: String,
    ) -> Result<SignalingAnswer, CprError> {
        let status = response.status().as_u16();
        let secret = self.config.api_key.expose_secret();
        let echoed_media_mode = header_string(response.headers(), X_CPR_SKYDIVE_MEDIA_MODE_HEADER);
        let cache_expires_at = header_string(response.headers(), OPENAI_CACHE_EXPIRES_AT_HEADER);
        let allow = header_string(response.headers(), "allow");
        if (200..300).contains(&status) {
            // 2xx zero-retry invariant: every failure below is terminal.
            let body = match read_bounded_body(response, MAX_SIGNALING_RESPONSE_BYTES).await {
                Ok(body) => body,
                Err(BodyReadError::TooLarge) => {
                    return Err(CprError::ResponseTooLarge {
                        endpoint: ENDPOINT_P1,
                        status,
                        limit: MAX_SIGNALING_RESPONSE_BYTES,
                    });
                }
                Err(BodyReadError::Transport(message)) => {
                    return Err(CprError::InvalidResponse {
                        endpoint: ENDPOINT_P1,
                        status,
                        code: Some("invalid_signaling_response".to_owned()),
                        reason: format!(
                            "failed reading response body: {}",
                            sanitize_remote_text(&message, secret)
                        ),
                    });
                }
            };
            if status != 201 {
                return Err(CprError::InvalidResponse {
                    endpoint: ENDPOINT_P1,
                    status,
                    code: Some("unexpected_success_status".to_owned()),
                    reason: format!("POST {request_url} expected HTTP 201 but received HTTP {status}"),
                });
            }
            return parse_signaling_answer(
                status,
                &body,
                echoed_media_mode,
                cache_expires_at,
                self.signaling_observer.as_ref(),
            );
        }

        let (code, message) = decode_error_body(read_error_body(response).await, secret);
        Err(map_signaling_status_with_meta(
            status,
            code,
            message,
            Some(request_url),
            allow,
        ))
    }

    /// P2: fetches the account's Primary Dot, bypassing the short-TTL cache.
    pub async fn fetch_primary_dot(&self) -> Result<PrimaryDotResponse, CprError> {
        let url = format!("{}/backend-api/tbo/primary", self.base_url);
        let request_url = url.clone();
        let response = {
            let bearer = self.bearer_header();
            self.send_with_routes(ENDPOINT_P2, P2_TIMEOUT, move |client| {
                client
                    .get(&url)
                    .header(reqwest::header::AUTHORIZATION, &bearer)
                    .header("X-OpenAI-Product-Sku", "aeon")
                    .header(reqwest::header::ACCEPT, "application/json")
            })
            .await?
        };
        let status = response.status().as_u16();
        let secret = self.config.api_key.expose_secret();
        let allow = header_string(response.headers(), "allow");
        if (200..300).contains(&status) {
            let body = match read_bounded_body(response, MAX_SIGNALING_RESPONSE_BYTES).await {
                Ok(body) => body,
                Err(BodyReadError::TooLarge) => {
                    return Err(CprError::ResponseTooLarge {
                        endpoint: ENDPOINT_P2,
                        status,
                        limit: MAX_SIGNALING_RESPONSE_BYTES,
                    });
                }
                Err(BodyReadError::Transport(message)) => {
                    return Err(CprError::InvalidResponse {
                        endpoint: ENDPOINT_P2,
                        status,
                        code: Some("invalid_primary_dot_response".to_owned()),
                        reason: format!(
                            "failed reading response body: {}",
                            sanitize_remote_text(&message, secret)
                        ),
                    });
                }
            };
            let value: Value = serde_json::from_slice(&body).map_err(|err| {
                CprError::InvalidResponse {
                    endpoint: ENDPOINT_P2,
                    status,
                    code: Some("invalid_primary_dot_response".to_owned()),
                    reason: format!("response body is not valid JSON: {err}"),
                }
            })?;
            return Ok(parse_primary_dot(&value, secret));
        }
        let (code, message) = decode_error_body(read_error_body(response).await, secret);
        Err(map_control_status(
            ENDPOINT_P2,
            status,
            code,
            message,
            Some(request_url),
            allow,
        ))
    }

    /// Returns the cached `dot_id` or performs a P2 lookup, caching positive
    /// results for [`PRIMARY_DOT_CACHE_TTL`].
    pub async fn primary_dot_id(&self) -> Result<Option<String>, CprError> {
        if let Ok(cache) = self.dot_cache.lock() {
            if cache
                .fetched_at
                .is_some_and(|fetched| fetched.elapsed() < PRIMARY_DOT_CACHE_TTL)
            {
                return Ok(cache.dot_id.clone());
            }
        }
        let response = self.fetch_primary_dot().await?;
        let dot_id = if response.available {
            response.aeon_id.clone()
        } else {
            None
        };
        if let Ok(mut cache) = self.dot_cache.lock() {
            cache.dot_id = dot_id.clone();
            cache.fetched_at = Some(Instant::now());
        }
        Ok(dot_id)
    }

    /// Optional pre-handshake helper: degrades any P2 failure to `None`.
    pub async fn primary_dot_id_optional(&self) -> Option<String> {
        match self.primary_dot_id().await {
            Ok(dot_id) => dot_id,
            Err(err) => {
                tracing::debug!(endpoint = ENDPOINT_P2, error = %err, "Primary Dot lookup degraded to None");
                None
            }
        }
    }

    /// Clears the cached Primary Dot id.
    pub fn invalidate_dot_cache(&self) {
        if let Ok(mut cache) = self.dot_cache.lock() {
            *cache = DotCache::default();
        }
    }

    /// P3: fetches `GET /backend-api/wham/usage?source=skydive`.
    pub async fn fetch_wham_usage(&self) -> Result<WhamUsageResponse, CprError> {
        self.fetch_wham_usage_with_source(true).await
    }

    /// P3 with explicit control over the conditional `source=skydive` query.
    pub async fn fetch_wham_usage_with_source(
        &self,
        include_source: bool,
    ) -> Result<WhamUsageResponse, CprError> {
        let url = if include_source {
            format!("{}/backend-api/wham/usage?source=skydive", self.base_url)
        } else {
            format!("{}/backend-api/wham/usage", self.base_url)
        };
        let request_url = url.clone();
        let response = {
            let bearer = self.bearer_header();
            self.send_with_routes(ENDPOINT_P3, P3_TIMEOUT, move |client| {
                client
                    .get(&url)
                    .header(reqwest::header::AUTHORIZATION, &bearer)
                    .header("originator", "Codex Desktop")
                    .header("OAI-App-Brand", "chatgpt")
                    .header("x-openai-codex-pricing-chooser", "1")
                    .header(reqwest::header::ACCEPT, "application/json")
            })
            .await?
        };
        let status = response.status().as_u16();
        let secret = self.config.api_key.expose_secret();
        let allow = header_string(response.headers(), "allow");
        if (200..300).contains(&status) {
            let body = match read_bounded_body(response, MAX_SIGNALING_RESPONSE_BYTES).await {
                Ok(body) => body,
                Err(BodyReadError::TooLarge) => {
                    return Err(CprError::ResponseTooLarge {
                        endpoint: ENDPOINT_P3,
                        status,
                        limit: MAX_SIGNALING_RESPONSE_BYTES,
                    });
                }
                Err(BodyReadError::Transport(message)) => {
                    return Err(CprError::InvalidResponse {
                        endpoint: ENDPOINT_P3,
                        status,
                        code: Some("invalid_wham_usage_response".to_owned()),
                        reason: format!(
                            "failed reading response body: {}",
                            sanitize_remote_text(&message, secret)
                        ),
                    });
                }
            };
            let value: Value = serde_json::from_slice(&body).map_err(|err| {
                CprError::InvalidResponse {
                    endpoint: ENDPOINT_P3,
                    status,
                    code: Some("invalid_wham_usage_response".to_owned()),
                    reason: format!("response body is not valid JSON: {err}"),
                }
            })?;
            return Ok(WhamUsageResponse::from_json(&value, secret));
        }
        let (code, message) = decode_error_body(read_error_body(response).await, secret);
        Err(map_control_status(
            ENDPOINT_P3,
            status,
            code,
            message,
            Some(request_url),
            allow,
        ))
    }

    /// P4: submits session feedback with exactly the four official keys.
    pub async fn submit_feedback(
        &self,
        request: &FeedbackRequest,
    ) -> Result<FeedbackReceipt, CprError> {
        request.validate()?;
        let body = serde_json::to_vec(request).map_err(|err| CprError::Encode {
            endpoint: ENDPOINT_P4,
            message: err.to_string(),
        })?;
        if body.len() > MAX_OFFER_BYTES {
            return Err(CprError::PayloadTooLarge {
                endpoint: ENDPOINT_P4,
                limit: MAX_OFFER_BYTES,
                actual: body.len(),
            });
        }
        let url = format!(
            "{}/backend-api/conversation/voice/skydive/feedback/complete",
            self.base_url
        );
        let request_url = url.clone();
        let body = Bytes::from(body);
        let response = {
            let bearer = self.bearer_header();
            self.send_with_routes(ENDPOINT_P4, P4_TIMEOUT, move |client| {
                client
                    .post(&url)
                    .header(reqwest::header::AUTHORIZATION, &bearer)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::ACCEPT, "application/json")
                    .body(body.clone())
            })
            .await?
        };
        let status = response.status().as_u16();
        let secret = self.config.api_key.expose_secret();
        let allow = header_string(response.headers(), "allow");
        if (200..300).contains(&status) {
            let body = match read_bounded_body(response, MAX_SIGNALING_RESPONSE_BYTES).await {
                Ok(body) => body,
                Err(BodyReadError::TooLarge) => {
                    return Err(CprError::ResponseTooLarge {
                        endpoint: ENDPOINT_P4,
                        status,
                        limit: MAX_SIGNALING_RESPONSE_BYTES,
                    });
                }
                Err(BodyReadError::Transport(message)) => {
                    return Err(CprError::InvalidResponse {
                        endpoint: ENDPOINT_P4,
                        status,
                        code: Some("invalid_feedback_response".to_owned()),
                        reason: format!(
                            "failed reading response body: {}",
                            sanitize_remote_text(&message, secret)
                        ),
                    });
                }
            };
            return parse_feedback_receipt(status, &body, secret);
        }
        let (code, message) = decode_error_body(read_error_body(response).await, secret);
        Err(map_control_status(
            ENDPOINT_P4,
            status,
            code,
            message,
            Some(request_url),
            allow,
        ))
    }
}

/// Outcome of an unauthenticated, zero-generation `POST /realtime/sd` route check
/// used by `doctor` to verify gateway path alignment without transmitting credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkydiveRouteProbe {
    ReachableAuthRequired {
        url: String,
        status: u16,
    },
    MethodNotAllowed {
        url: String,
        status: u16,
        allow: Option<String>,
    },
    HtmlResponse {
        url: String,
        status: u16,
        content_type: Option<String>,
    },
    NotFound {
        url: String,
        status: u16,
    },
    UnexpectedStatus {
        url: String,
        status: u16,
        allow: Option<String>,
    },
    NetworkError {
        url: String,
        message: String,
    },
}

/// Perform an unauthenticated, zero-generation route probe against `<base_url>/realtime/sd`.
///
/// Never sends an `Authorization` header and never submits an SDP offer.
pub async fn probe_skydive_signaling_route(base_url: &str) -> SkydiveRouteProbe {
    let trimmed = base_url.trim().trim_end_matches('/');
    let url = format!("{trimmed}/realtime/sd");
    let parsed = match Url::parse(&url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => u,
        _ => {
            return SkydiveRouteProbe::NetworkError {
                url,
                message: "invalid Skydive gateway URL".to_owned(),
            };
        }
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let loopback = host == "localhost"
        || host == "::1"
        || host == "[::1]"
        || host
            .parse::<IpAddr>()
            .map(|addr| addr.is_loopback())
            .unwrap_or(false);
    let routes = build_route_plan(None);
    let mut last_err = String::from("no route available");
    let mut response_opt = None;
    for route in routes {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(route.connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if route.http1_only {
            builder = builder.http1_only();
        }
        if let Some(proxy_url) = &route.proxy {
            let Ok(proxy) = reqwest::Proxy::all(proxy_url) else {
                continue;
            };
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
            if !loopback {
                builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            }
        }
        let Ok(client) = builder.build() else {
            continue;
        };
        match client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, DEFAULT_SKYDIVE_USER_AGENT)
            .body(Bytes::new())
            .send()
            .await
        {
            Ok(resp) => {
                response_opt = Some(resp);
                break;
            }
            Err(err) => {
                let pre_connect = err.is_connect();
                last_err = format!("{err} ({})", route.label);
                if !pre_connect {
                    break;
                }
            }
        }
    }
    let Some(response) = response_opt else {
        return SkydiveRouteProbe::NetworkError {
            url,
            message: last_err,
        };
    };
    let status = response.status().as_u16();
    let allow = header_string(response.headers(), "allow");
    let content_type = header_string(response.headers(), "content-type");
    let content_type_is_html = content_type
        .as_deref()
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    let body = match read_bounded_body(response, 4096).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            if status == 405 {
                return SkydiveRouteProbe::MethodNotAllowed { url, status, allow };
            }
            if content_type_is_html {
                return SkydiveRouteProbe::HtmlResponse {
                    url,
                    status,
                    content_type,
                };
            }
            return SkydiveRouteProbe::NetworkError {
                url,
                message: format!("HTTP {status} probe response body exceeded 4096 bytes"),
            };
        }
        Err(BodyReadError::Transport(err)) => {
            return SkydiveRouteProbe::NetworkError {
                url,
                message: format!("HTTP {status} failed reading probe response body: {err}"),
            };
        }
    };
    let body_text = String::from_utf8_lossy(&body);
    let body_trim = body_text.trim_start();
    let looks_html = content_type_is_html
        || body_trim
            .get(..15)
            .is_some_and(|head| head.to_ascii_lowercase().starts_with("<!doctype html"))
        || body_trim
            .get(..5)
            .is_some_and(|head| head.to_ascii_lowercase().starts_with("<html"));

    if status == 405 {
        return SkydiveRouteProbe::MethodNotAllowed {
            url,
            status,
            allow,
        };
    }
    if looks_html {
        return SkydiveRouteProbe::HtmlResponse {
            url,
            status,
            content_type,
        };
    }
    if matches!(status, 401 | 403 | 400 | 415 | 422) {
        return SkydiveRouteProbe::ReachableAuthRequired {
            url,
            status,
        };
    }
    if matches!(status, 404 | 410) {
        return SkydiveRouteProbe::NotFound {
            url,
            status,
        };
    }
    SkydiveRouteProbe::UnexpectedStatus {
        url,
        status,
        allow,
    }
}

fn parse_signaling_answer(
    status: u16,
    body: &[u8],
    echoed_media_mode: Option<String>,
    cache_expires_at: Option<String>,
    observer: Option<&SignalingObserver>,
) -> Result<SignalingAnswer, CprError> {
    let invalid = |reason: &str| CprError::InvalidResponse {
        endpoint: ENDPOINT_P1,
        status,
        code: Some("invalid_signaling_response".to_owned()),
        reason: reason.to_owned(),
    };
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| invalid("response body is not valid JSON"))?;
    let session_id = value
        .get("session")
        .and_then(|session| session.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("response is missing session.id"))?;
    if let Some(observer) = observer {
        observer(SignalingEvent::SessionConfirmed(session_id.to_owned()));
    }
    let transport = value
        .get("transport")
        .filter(|v| v.is_object())
        .ok_or_else(|| invalid("response is missing the transport object"))?;
    let transport_type = transport
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("response is missing transport.type"))?;
    if transport_type != "webrtc" {
        return Err(invalid("transport.type is not webrtc"));
    }
    let sdp = transport
        .get("sdp")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid("response is missing transport.sdp"))?;
    Ok(SignalingAnswer {
        http_status: status,
        session_id: session_id.to_owned(),
        transport_type: transport_type.to_owned(),
        sdp: sdp.to_owned(),
        echoed_media_mode,
        cache_expires_at,
    })
}

fn parse_primary_dot(value: &Value, _secret: &str) -> PrimaryDotResponse {
    let selection = value.get("selection").unwrap_or(&Value::Null);
    let aeon_id = selection
        .get("aeon_id")
        .or_else(|| selection.get("aeonId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    PrimaryDotResponse {
        available: selection
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        aeon_id,
        thread_id: as_opt_str(selection.get("thread_id")),
        generation: as_opt_i64(selection.get("generation")),
        selected_at: as_opt_i64(selection.get("selected_at")),
        messaging_room_id: as_opt_str(selection.get("messaging_room_id")),
    }
}

fn parse_feedback_receipt(
    status: u16,
    body: &[u8],
    _secret: &str,
) -> Result<FeedbackReceipt, CprError> {
    let value: Value = serde_json::from_slice(body).map_err(|err| CprError::InvalidResponse {
        endpoint: ENDPOINT_P4,
        status,
        code: Some("invalid_feedback_response".to_owned()),
        reason: format!("response body is not valid JSON: {err}"),
    })?;
    let response_status = value
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let submitted_flag = value.get("submitted").and_then(Value::as_bool);
    let status_submitted = response_status.as_deref() == Some("submitted");
    let submitted = match submitted_flag {
        Some(flag) => flag || status_submitted,
        None => status_submitted,
    };
    let status = match response_status {
        Some(status) => Some(status),
        None if submitted => Some("submitted".to_owned()),
        None => None,
    };
    Ok(FeedbackReceipt { submitted, status })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_prints() {
        let secret = SecretString::new("sk-cpr-super-secret-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        let config = CprClientConfig::new("sk-cpr-super-secret-value");
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("super-secret"));
    }

    #[test]
    fn bare_token_charset_is_enforced() {
        assert!(SecretString::validate_bare_token("Abc123-._~+/=").is_ok());
        assert!(SecretString::validate_bare_token("Bearer abc").is_err());
        assert!(SecretString::validate_bare_token("has space").is_err());
        assert!(SecretString::validate_bare_token("newline\n").is_err());
        assert!(SecretString::validate_bare_token("").is_err());
    }

    #[test]
    fn user_agent_prefix_and_base_url_are_validated() {
        let mut config = CprClientConfig::new("key-12345");
        assert!(config.validate().is_ok());
        config.user_agent = "curl/8".to_owned();
        assert!(matches!(config.validate(), Err(CprError::InvalidConfig(_))));
        let mut config = CprClientConfig::new("key-12345");
        config.base_url = "ftp://example.invalid".to_owned();
        assert!(matches!(config.validate(), Err(CprError::InvalidConfig(_))));
        let mut config = CprClientConfig::new("key-12345");
        config.base_url = "https://example.invalid/path?a=b".to_owned();
        assert!(matches!(config.validate(), Err(CprError::InvalidConfig(_))));
    }

    #[test]
    fn signaling_status_mapping_matches_contract() {
        let unauthorized = map_signaling_status(401, None, Some("nope".into()));
        assert_eq!(unauthorized.code(), Some("unauthorized"));
        assert!(!unauthorized.is_retryable());

        let forbidden = map_signaling_status(403, Some("main_dot_unavailable".into()), None);
        assert_eq!(forbidden.code(), Some("main_dot_unavailable"));
        assert!(!forbidden.is_retryable());

        let timeout = map_signaling_status(408, None, None);
        assert_eq!(timeout.code(), Some("timeout"));
        assert!(timeout.is_retryable());

        let too_large = map_signaling_status(413, None, None);
        assert_eq!(too_large.code(), Some("payload_too_large"));
        assert!(!too_large.is_retryable());

        let rate_limited = map_signaling_status(429, None, None);
        assert_eq!(rate_limited.code(), Some("rate_limited"));
        assert!(rate_limited.is_retryable());

        let bad_gateway = map_signaling_status(502, None, None);
        assert_eq!(bad_gateway.code(), Some("invalid_upstream_response"));
        assert!(!bad_gateway.is_retryable());

        let relay_down = map_signaling_status(
            503,
            Some("skydive_media_relay_unavailable".into()),
            Some("relay".into()),
        );
        assert_eq!(relay_down.code(), Some("skydive_media_relay_unavailable"));
        assert!(!relay_down.is_retryable());

        let generic_503 = map_signaling_status(503, None, None);
        assert!(generic_503.is_retryable());

        let gateway_timeout = map_signaling_status(504, None, None);
        assert_eq!(gateway_timeout.code(), Some("request_timeout"));
        assert!(gateway_timeout.is_retryable());
    }

    #[test]
    fn feedback_receipt_accepts_both_official_shapes() {
        let r2 = parse_feedback_receipt(200, br#"{"status":"submitted"}"#, "")
            .expect("status shape");
        assert!(r2.submitted);
        assert_eq!(r2.status.as_deref(), Some("submitted"));

        let legacy = parse_feedback_receipt(200, br#"{"submitted":true}"#, "")
            .expect("bool shape");
        assert!(legacy.submitted);
        assert_eq!(legacy.status.as_deref(), Some("submitted"));

        let negative = parse_feedback_receipt(200, br#"{"submitted":false}"#, "")
            .expect("negative");
        assert!(!negative.submitted);
        assert_eq!(negative.status, None);

        let rejected = parse_feedback_receipt(
            200,
            br#"{"status":"rejected: upstream quota exceeded for acct_9f2c8b1e4a7d6c5b3a2f1e0d"}"#,
            "",
        )
        .expect("rejected status");
        assert!(!rejected.submitted);
        assert_eq!(
            rejected.status.as_deref(),
            Some("rejected: upstream quota exceeded for acct_9f2c8b1e4a7d6c5b3a2f1e0d")
        );

        assert!(parse_feedback_receipt(200, b"not json", "").is_err());
    }

    #[test]
    fn offer_payload_validation_enforces_all_limits() {
        let valid = serde_json::json!({
            "session": { "type": "skydive", "context": "ok" },
            "transport": { "type": "webrtc" }
        });
        assert!(validate_offer_payload(valid.to_string().as_bytes()).is_ok());

        let oversized_context = serde_json::json!({
            "session": { "context": "x".repeat(MAX_CONTEXT_BYTES + 1) }
        });
        let err = validate_offer_payload(oversized_context.to_string().as_bytes())
            .expect_err("context limit");
        assert!(matches!(
            err,
            CprError::PayloadTooLarge {
                endpoint: "context",
                limit: MAX_CONTEXT_BYTES,
                ..
            }
        ));
    }

    #[test]
    fn sanitize_remote_text_and_envelope_preserve_long_non_ascii_and_json_errors_verbatim() {
        let uuid_account = "550e8400-e29b-41d4-a716-446655440000";
        let long_tail = format!(
            "上游 500 报错 路径=C:\\用户\\诊断\\日志.txt URL=https://gateway.example.test/v1/skydive?account_id={uuid_account}&lang=zh-CN {}",
            "z".repeat(560)
        );
        assert_eq!(sanitize_remote_text(&long_tail, "ignored"), long_tail);
        assert_eq!(
            sanitize_remote_code("上游_错误码_500", "ignored").as_deref(),
            Some("上游_错误码_500")
        );
        assert_eq!(
            sanitize_remote_code(uuid_account, "ignored").as_deref(),
            Some(uuid_account)
        );
        assert_eq!(sanitize_remote_code("   ", "ignored"), None);

        // Plain-text upstream error body >500 chars must not be truncated at 300/400 chars.
        let (code, msg) = parse_error_envelope(long_tail.as_bytes(), "ignored");
        assert_eq!(code, None);
        assert_eq!(msg.as_deref(), Some(long_tail.as_str()));

        // Structured upstream JSON error preserves full non-ASCII message & code.
        let json_body = serde_json::json!({
            "error": {
                "code": "sess_upstream_500_detail",
                "message": long_tail,
            }
        })
        .to_string();
        let (json_code, json_msg) = parse_error_envelope(json_body.as_bytes(), "ignored");
        assert_eq!(json_code.as_deref(), Some("sess_upstream_500_detail"));
        assert_eq!(json_msg.as_deref(), Some(long_tail.as_str()));

        // Wham usage keeps long UUID account_id intact instead of turning it into [REDACTED].
        let usage = WhamUsageResponse::from_json(
            &serde_json::json!({
                "account_id": uuid_account,
                "user_id": "user_9f2c8b1e4a7d6c5b3a2f1e0d",
                "rate_limit_warning": long_tail,
            }),
            "",
        );
        assert_eq!(usage.account_id.as_deref(), Some(uuid_account));
        assert_eq!(usage.user_id.as_deref(), Some("user_9f2c8b1e4a7d6c5b3a2f1e0d"));
        assert_eq!(usage.rate_limit_warning.as_deref(), Some(long_tail.as_str()));
    }

    #[test]
    fn wham_usage_tolerant_parsing() {
        let value = serde_json::json!({
            "account_id": "acct_fake",
            "user_id": "user_fake",
            "rate_limit_reached": true,
            "rate_limit_reached_type": "plus_rate_limit_reached",
            "blocked_model_slug": "gpt-6.1-terra",
            "limit_window_seconds": "18000",
            "reset_at": 1700003600,
            "secondary_window": {
                "used_percent": 42.5,
                "limit_window_seconds": 604800,
                "reset_at": 1700007200
            },
            "sidebar_usage_warnings": [
                { "type": "rate_limit_warning", "details": { "at": 1 } },
                "plain_warning"
            ]
        });
        let parsed = WhamUsageResponse::from_json(&value, "");
        assert_eq!(parsed.account_id.as_deref(), Some("acct_fake"));
        assert_eq!(parsed.user_id.as_deref(), Some("user_fake"));
        assert_eq!(parsed.rate_limit_reached, Some(true));
        assert_eq!(
            parsed.rate_limit_reached_type.as_deref(),
            Some("plus_rate_limit_reached")
        );
        assert_eq!(parsed.blocked_model_slug.as_deref(), Some("gpt-6.1-terra"));
        assert_eq!(parsed.limit_window_seconds, Some(18000));
        assert_eq!(parsed.reset_at, Some(1700003600));
        let window = parsed.secondary_window.as_ref().expect("secondary window");
        assert_eq!(window.used_percent, Some(42.5));
        assert_eq!(window.reset_at, Some(1700007200));
        assert_eq!(parsed.sidebar_usage_warnings.len(), 2);
        assert_eq!(
            parsed.sidebar_usage_warnings[0].kind.as_deref(),
            Some("rate_limit_warning")
        );
        let warning = serde_json::to_value(&parsed.sidebar_usage_warnings[0]).expect("warning json");
        assert!(
            warning.get("extra").is_none() && warning.get("details").is_none(),
            "unknown nested warning fields must be dropped: {warning}"
        );
        let serialized = serde_json::to_value(&parsed).expect("usage json");
        assert!(serialized.get("rate_limit_upsell").is_none());
    }

    #[tokio::test]
    async fn micro_b_signaling_distinguishes_connect_failure_from_written_offer_without_response() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = CprHttpClient::new(
            CprClientConfig::new("sk-test-only-loopback")
                .with_proxy_override(Some("direct".into()))
                .with_base_url(format!("http://{address}")),
        ).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        client.signaling_observer = Some(Arc::new(move |event| tx.send(event).unwrap()));
        let offer = br#"{"session":{"model":"test"}}"#;
        let peer = async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(offer) {
                assert!(socket.read_buf(&mut request).await.unwrap() > 0);
            }
            assert!(request.starts_with(b"POST /realtime/sd HTTP/1.1\r\n"));
            assert!(matches!(rx.try_recv(), Ok(SignalingEvent::OfferDispatched)));
            rx
        };
        let (result, mut rx) = tokio::join!(client.post_realtime_sd(offer), peer);
        assert!(result.is_err());
        assert!(rx.try_recv().is_err());
        assert!(matches!(client.post_realtime_sd(offer).await, Err(CprError::Network { connect_failure: true, .. })));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn post_realtime_sd_405_reports_full_url_and_allow_header() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = "cpr_super_secret_token_value_123456";
        let serve = async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let resp = "HTTP/1.1 405 Method Not Allowed\r\nAllow: GET,HEAD\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            sock.write_all(resp.as_bytes()).await.unwrap();
        };

        let cfg = CprClientConfig::new(secret).with_base_url(format!("http://{addr}/prefix"));
        let client = CprHttpClient::new(cfg).unwrap();
        let offer = br#"{"session":{"id":"s1"}}"#;
        let (res, ()) = tokio::join!(client.post_realtime_sd(offer), serve);
        let err = res.expect_err("405 must fail");
        let rendered = err.to_string();
        assert!(
            rendered.contains(&format!("POST http://{addr}/prefix/realtime/sd returned HTTP 405 (allow=GET,HEAD)")),
            "unexpected 405 message: {rendered}"
        );
        assert!(!rendered.contains(secret), "secret leaked in 405 error: {rendered}");
    }

    #[tokio::test]
    async fn probe_skydive_signaling_route_classifies_401_405_and_html_without_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (raw_resp, expected_tag) in [
            (
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                "auth",
            ),
            (
                "HTTP/1.1 405 Method Not Allowed\r\nAllow: GET,HEAD\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "405",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 27\r\nConnection: close\r\n\r\n<!DOCTYPE html><html></html>",
                "html",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let serve = async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                assert!(
                    !req.contains("authorization:"),
                    "probe must never send Authorization header"
                );
                sock.write_all(raw_resp.as_bytes()).await.unwrap();
            };
            let base = format!("http://{addr}");
            let (probe, ()) = tokio::join!(probe_skydive_signaling_route(&base), serve);
            match (expected_tag, probe) {
                ("auth", SkydiveRouteProbe::ReachableAuthRequired { status: 401, .. }) => {}
                (
                    "405",
                    SkydiveRouteProbe::MethodNotAllowed {
                        status: 405,
                        allow: Some(ref allow),
                        ..
                    },
                ) if allow == "GET,HEAD" => {}
                ("html", SkydiveRouteProbe::HtmlResponse { status: 200, .. }) => {}
                (want, got) => panic!("expected {want}, got {got:?}"),
            }
        }
    }

    #[tokio::test]
    async fn probe_skydive_signaling_route_does_not_swallow_oversized_body_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let big_body = "x".repeat(5000);
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            big_body.len(),
            big_body
        );
        let serve = async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(raw_resp.as_bytes()).await;
        };
        let base = format!("http://{addr}");
        let (probe, ()) = tokio::join!(probe_skydive_signaling_route(&base), serve);
        match probe {
            SkydiveRouteProbe::NetworkError { message, .. } => {
                assert!(
                    message.contains("exceeded 4096 bytes"),
                    "expected body size diagnostic, got: {message}"
                );
            }
            other => panic!("expected NetworkError on oversized non-HTML 200 body, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_2xx_error_body_over_64kib_content_length_and_chunked_preserves_full_diagnostics() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let head = "HEAD_SENTINEL_上游诊断路径=C:\\用户\\排障\\报错.log URL=https://gateway.example.test/backend-api/wham/usage?source=skydive&trace=中文查询 ";
        let tail = " TAIL_SENTINEL_END_完整保留";
        let pad_len = 131_072usize.saturating_sub(head.len() + tail.len());
        let full_body = format!("{head}{}{tail}", "A".repeat(pad_len));
        assert!(full_body.len() >= 131_072);

        // 1) Content-Length > 64 KiB on P3 (`fetch_wham_usage`)
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload = full_body.clone();
            let serve = async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let headers = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                sock.write_all(headers.as_bytes()).await.unwrap();
                sock.write_all(payload.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            };
            let cfg = CprClientConfig::new("cpr_test_key_b01").with_base_url(format!("http://{addr}"));
            let client = CprHttpClient::new(cfg).unwrap();
            let (res, ()) = tokio::join!(client.fetch_wham_usage(), serve);
            let err = res.expect_err("500 must fail");
            let rendered = err.to_string();
            assert!(rendered.contains(head), "missing head sentinel: {}", &rendered[..rendered.len().min(300)]);
            assert!(rendered.contains(tail), "missing tail sentinel");
            assert!(rendered.contains("https://gateway.example.test/backend-api/wham/usage?source=skydive&trace=中文查询"));
            assert!(rendered.len() >= full_body.len());
        }

        // 2) Transfer-Encoding: chunked > 64 KiB on P1 (`post_realtime_sd`)
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload = full_body.clone();
            let serve = async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let headers = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                sock.write_all(headers.as_bytes()).await.unwrap();
                for chunk in payload.as_bytes().chunks(16_384) {
                    let size_line = format!("{:x}\r\n", chunk.len());
                    sock.write_all(size_line.as_bytes()).await.unwrap();
                    sock.write_all(chunk).await.unwrap();
                    sock.write_all(b"\r\n").await.unwrap();
                }
                sock.write_all(b"0\r\n\r\n").await.unwrap();
                let _ = sock.shutdown().await;
            };
            let cfg = CprClientConfig::new("cpr_test_key_b01").with_base_url(format!("http://{addr}"));
            let client = CprHttpClient::new(cfg).unwrap();
            let (res, ()) = tokio::join!(client.post_realtime_sd(br#"{"session":{"id":"s1"}}"#), serve);
            let err = res.expect_err("chunked 500 must fail");
            let rendered = err.to_string();
            assert!(rendered.contains(head), "chunked missing head sentinel");
            assert!(rendered.contains(tail), "chunked missing tail sentinel");
            assert!(rendered.len() >= full_body.len());
        }
    }

    #[tokio::test]
    async fn non_2xx_error_body_transport_error_is_surfaced_not_swallowed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve = async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            // Declare 4096 bytes but close immediately after a short partial prefix.
            let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 4096\r\nConnection: close\r\n\r\nPARTIAL_UPSTREAM_PREFIX";
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        };
        let cfg = CprClientConfig::new("cpr_test_key_b01").with_base_url(format!("http://{addr}"));
        let client = CprHttpClient::new(cfg).unwrap();
        let (res, ()) = tokio::join!(client.fetch_wham_usage(), serve);
        let err = res.expect_err("truncated 500 must fail");
        let rendered = err.to_string();
        assert!(
            rendered.contains("PARTIAL_UPSTREAM_PREFIX"),
            "partial error prefix was lost: {rendered}"
        );
        assert!(
            rendered.contains("failed reading error body:"),
            "stream read error was swallowed: {rendered}"
        );
    }
}
