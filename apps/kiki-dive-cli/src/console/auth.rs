//! Authentication, loopback Host/Origin validation and security response
//! headers for the opt-in console server.
//!
//! Ported and hardened from `OpenDive/src/web/mod.rs:159-204` (local
//! host/origin checks and `no-store` / `nosniff` / `DENY` response headers)
//! with exact port-bound checks, constant-time Bearer verification via
//! `subtle::ConstantTimeEq`, and mandatory Origin validation on state-mutating
//! requests.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Bearer token accepted by the console. `Debug`/`Display` are always redacted
/// so logs, config dumps and error messages can never leak the secret.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ConsoleToken(String);

impl ConsoleToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Tokens must be non-empty and contain no whitespace or control bytes so
    /// they can be compared as a single HTTP Bearer credential.
    pub fn is_valid_secret(&self) -> bool {
        !self.0.is_empty()
            && !self
                .0
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    }

    /// Constant-time equality check against a presented token.
    pub fn verify(&self, candidate: &str) -> bool {
        let expected = self.0.as_bytes();
        let actual = candidate.as_bytes();
        if expected.len() != actual.len() {
            return false;
        }
        bool::from(expected.ct_eq(actual))
    }

    /// Verify an `Authorization` header value (`Bearer <token>`).
    pub fn verify_authorization(&self, header: Option<&str>) -> bool {
        let Some(header) = header else {
            return false;
        };
        let Some((scheme, token)) = header.split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && self.verify(token)
    }
}

impl fmt::Debug for ConsoleToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConsoleToken([REDACTED])")
    }
}

impl fmt::Display for ConsoleToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn has_forbidden_header_bytes(value: &str) -> bool {
    value.is_empty()
        || value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// Exact loopback `Host` check bound to the actual listening port.
///
/// Only `127.0.0.1:<port>` and `localhost:<port>` are accepted (or the bare
/// host without a port when listening on port 80). Any other host, DNS
/// rebinding name or mismatched port is rejected.
pub fn valid_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    if has_forbidden_header_bytes(host) {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "127.0.0.1" || lower == "localhost" {
        return port == 80;
    }
    let port = port.to_string();
    lower == format!("127.0.0.1:{port}") || lower == format!("localhost:{port}")
}

/// Exact loopback `Origin` check bound to the actual listening port.
///
/// A missing Origin is allowed by this helper; the middleware still requires
/// an Origin on state-mutating requests. When present, only
/// `http://127.0.0.1:<port>` or `http://localhost:<port>` (or the bare origin
/// on port 80) is accepted.
pub fn valid_origin(origin: Option<&str>, port: u16) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    if has_forbidden_header_bytes(origin) {
        return false;
    }
    let lower = origin.to_ascii_lowercase();
    if port == 80 {
        matches!(
            lower.as_str(),
            "http://127.0.0.1" | "http://127.0.0.1:80" | "http://localhost" | "http://localhost:80"
        )
    } else {
        let port = port.to_string();
        lower == format!("http://127.0.0.1:{port}") || lower == format!("http://localhost:{port}")
    }
}

/// True when a configured `allowed_origins` entry is a syntactically exact
/// loopback HTTP origin. Non-loopback entries are rejected at startup so the
/// console can never be configured to accept cross-origin requests.
pub fn is_loopback_origin_syntax(origin: &str) -> bool {
    if has_forbidden_header_bytes(origin) {
        return false;
    }
    let lower = origin.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    if host != "127.0.0.1" && host != "localhost" {
        return false;
    }
    match port {
        None => true,
        Some(port) => {
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|value| value > 0)
        }
    }
}

fn origin_in_allowlist(origin: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let lower = origin.to_ascii_lowercase();
    allowed.iter().any(|entry| {
        let entry = entry.to_ascii_lowercase();
        if entry == lower {
            return true;
        }
        // A configured bare loopback origin matches the same host on the
        // actual bound port; `valid_origin` has already bound the request to
        // that exact port and rejected every other origin.
        (entry == "http://127.0.0.1" && lower.starts_with("http://127.0.0.1:"))
            || (entry == "http://localhost" && lower.starts_with("http://localhost:"))
    })
}

/// Apply the three mandatory security headers to every console response.
pub fn apply_security_headers(headers: &mut HeaderMap) {
    let _ = headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _ = headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    let _ = headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
}

/// JSON error response with the security headers already attached.
pub(crate) fn json_error_response(status: StatusCode, error: &'static str) -> Response {
    let body = serde_json::json!({ "error": error }).to_string();
    let mut response = (
        status,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        body,
    )
        .into_response();
    apply_security_headers(response.headers_mut());
    response
}

fn forbidden_response(error: &'static str) -> Response {
    json_error_response(StatusCode::FORBIDDEN, error)
}

fn unauthorized_response() -> Response {
    let mut response = json_error_response(StatusCode::UNAUTHORIZED, "unauthorized");
    let _ = response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn single_header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value.to_str().map(Some).map_err(|_| ()),
        (Some(_), Some(_)) => Err(()),
    }
}

/// Short-lived host-issued read-only session authorization grant for private
/// runtime WS topics such as `user.message`.
///
/// Separate from the mutating console control token so control credentials
/// never appear in a browser source's address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedReadOnlySession {
    pub session_id: String,
    pub grant_id: String,
}

#[derive(Clone)]
struct ReadOnlySessionGrant {
    token: ConsoleToken,
    session_id: String,
    grant_id: String,
    expires_at: Instant,
}

/// Registry of short-lived read-only session grants with immediate revocation broadcast.
#[derive(Clone)]
pub struct ReadOnlySessionAuth {
    grants: Arc<Mutex<BTreeMap<String, ReadOnlySessionGrant>>>,
    revoked_tx: broadcast::Sender<String>,
}

impl Default for ReadOnlySessionAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadOnlySessionAuth {
    pub fn new() -> Self {
        let (revoked_tx, _) = broadcast::channel(64);
        Self {
            grants: Arc::new(Mutex::new(BTreeMap::new())),
            revoked_tx,
        }
    }

    /// Mint a short-lived read-only token scoped strictly to `session_id`.
    pub fn issue(&self, session_id: impl Into<String>, ttl: Duration) -> String {
        let session_id = session_id.into();
        let grant_id = Uuid::new_v4().simple().to_string();
        let raw_token = format!("ro-{}-{}", grant_id, Uuid::new_v4().simple());
        let grant = ReadOnlySessionGrant {
            token: ConsoleToken::new(raw_token.clone()),
            session_id,
            grant_id: grant_id.clone(),
            expires_at: Instant::now() + ttl.max(Duration::from_secs(1)),
        };
        let mut guard = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        guard.retain(|_, g| g.expires_at > now);
        guard.insert(grant_id, grant);
        raw_token
    }

    /// Constant-time verify a presented short-lived read-only session token.
    pub fn verify(&self, candidate: &str) -> Option<VerifiedReadOnlySession> {
        if has_forbidden_header_bytes(candidate) {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, g| g.expires_at > now);
        for grant in guard.values() {
            if grant.token.verify(candidate) {
                return Some(VerifiedReadOnlySession {
                    session_id: grant.session_id.clone(),
                    grant_id: grant.grant_id.clone(),
                });
            }
        }
        None
    }

    /// Immediately revoke every read-only grant bound to `session_id` and notify
    /// live WebSocket connections so they clear their window and disconnect.
    pub fn revoke_session(&self, session_id: &str) {
        let mut guard = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, g| g.session_id != session_id);
        let _ = self.revoked_tx.send(session_id.to_owned());
    }

    /// Immediately revoke every active read-only session grant (e.g. on host E-stop).
    pub fn revoke_all(&self) {
        let sessions: Vec<String> = {
            let mut guard = self.grants.lock().unwrap_or_else(|e| e.into_inner());
            let unique: std::collections::BTreeSet<String> =
                guard.values().map(|g| g.session_id.clone()).collect();
            guard.clear();
            unique.into_iter().collect()
        };
        for sid in sessions {
            let _ = self.revoked_tx.send(sid);
        }
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }
}

/// State supplied to the middleware layer.
#[derive(Clone)]
pub(crate) struct GuardState {
    pub(crate) token: ConsoleToken,
    pub(crate) port: u16,
    pub(crate) allowed_origins: Vec<String>,
    pub(crate) readonly_sessions: ReadOnlySessionAuth,
}

/// True when an `Origin` header is safe for the strictly read-only, pre-sanitized
/// loopback WebSocket event bus (`/v1/events/runtime`).
///
/// Permits:
/// - absent `Origin` (OBS browser source / native clients),
/// - `"null"` (an OBS browser source of a local file),
/// - exact loopback HTTP origins (`http://127.0.0.1[:port]`, `http://localhost[:port]`).
///
/// Rejects all remote web origins to prevent Cross-Site WebSocket Hijacking.
pub fn valid_readonly_ws_origin(origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    if has_forbidden_header_bytes(origin) {
        return false;
    }
    let lower = origin.to_ascii_lowercase();
    lower == "null" || is_loopback_origin_syntax(&lower)
}

/// Read-only loopback WebSocket request guard for `GET /v1/events/runtime`.
///
/// A browser's `new WebSocket(url)` cannot send custom `Authorization` headers,
/// so `/v1/events/runtime` enforces:
/// 1. `GET` only.
/// 2. Exact loopback `Host` bound to the actual listening port (403 on mismatch).
/// 3. Local-only `Origin` check (`valid_readonly_ws_origin`, 403 on remote origins).
/// 4. Optional `?token=` query validation when presented (401 on wrong token).
pub(crate) async fn guard_readonly_runtime_ws(
    State(guard): State<GuardState>,
    request: Request,
    next: Next,
) -> Response {
    if *request.method() != Method::GET {
        return json_error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }

    let headers = request.headers();
    let host = match single_header(headers, &HOST) {
        Ok(Some(host)) => host,
        _ => return forbidden_response("forbidden_host"),
    };
    if !valid_host(Some(host), guard.port) {
        return forbidden_response("forbidden_host");
    }

    let origin = match single_header(headers, &ORIGIN) {
        Ok(origin) => origin,
        Err(()) => return forbidden_response("forbidden_origin"),
    };
    if !valid_readonly_ws_origin(origin) {
        return forbidden_response("forbidden_origin");
    }

    let mut requested_user_message = false;
    let mut query_session_token: Option<&str> = None;
    if let Some(query) = request.uri().query() {
        for pair in query.split('&') {
            if let Some(token_val) = pair.strip_prefix("token=") {
                if !guard.token.verify(token_val) {
                    return unauthorized_response();
                }
            } else if let Some(ro_val) = pair.strip_prefix("session_token=") {
                query_session_token = Some(ro_val);
            } else if let Some(topics_val) = pair.strip_prefix("topics=") {
                if topics_val
                    .split(',')
                    .any(|t| t.trim() == kiki_dive_contract::RuntimeEventTopic::UserMessage.as_str())
                {
                    requested_user_message = true;
                }
            }
        }
    }

    // Extract short-lived read-only session token from `X-Dive-Session-Token`,
    // `Authorization: Bearer <ro-...>`, or `?session_token=`.
    let header_ro = single_header(headers, &HeaderName::from_static("x-dive-session-token"))
        .ok()
        .flatten()
        .or_else(|| {
            single_header(headers, &AUTHORIZATION)
                .ok()
                .flatten()
                .and_then(|v| {
                    let (scheme, tok) = v.split_once(' ')?;
                    scheme.eq_ignore_ascii_case("bearer").then_some(tok)
                })
        });
    let presented_ro = header_ro.or(query_session_token);
    let verified_ro = presented_ro.and_then(|tok| guard.readonly_sessions.verify(tok));

    // Explicitly requesting private `user.message` without a valid short-lived
    // read-only session grant MUST be rejected with 401 Unauthorized.
    if requested_user_message && verified_ro.is_none() {
        return unauthorized_response();
    }

    let mut request = request;
    if let Some(grant) = verified_ro {
        request.extensions_mut().insert(grant);
    }

    let mut response = next.run(request).await;
    apply_security_headers(response.headers_mut());
    response
}

/// Console request guard:
///
/// 1. Exact `Host` bound to the actual loopback port (403 on mismatch).
/// 2. Exact `Origin` when present; mandatory for POST/PUT/PATCH/DELETE (403).
/// 3. Constant-time Bearer token verification (401 on missing/wrong token).
/// 4. Security headers on the downstream response.
pub(crate) async fn guard_request(
    State(guard): State<GuardState>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();

    let host = match single_header(headers, &HOST) {
        Ok(Some(host)) => host,
        _ => return forbidden_response("forbidden_host"),
    };
    if !valid_host(Some(host), guard.port) {
        return forbidden_response("forbidden_host");
    }

    let origin = match single_header(headers, &ORIGIN) {
        Ok(origin) => origin,
        Err(()) => return forbidden_response("forbidden_origin"),
    };
    if let Some(origin) = origin
        && (!valid_origin(Some(origin), guard.port)
            || !origin_in_allowlist(origin, &guard.allowed_origins))
    {
        return forbidden_response("forbidden_origin");
    }

    let authorization = match single_header(headers, &AUTHORIZATION) {
        Ok(Some(value)) => value,
        _ => return unauthorized_response(),
    };
    if !guard.token.verify_authorization(Some(authorization)) {
        return unauthorized_response();
    }

    let mutating = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if mutating && origin.is_none() {
        return forbidden_response("forbidden_origin");
    }

    let mut response = next.run(request).await;
    apply_security_headers(response.headers_mut());
    response
}
