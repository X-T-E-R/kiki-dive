//! Repo-2 owned thin PKCE OAuth 2.0 callback & secret boundary.
//!
//! Kept deliberately outside `TurnEngine` so future engine swaps only replace
//! this single thin auth adapter without touching desktop OAuth flows.

use std::time::Duration;

#[cfg(not(feature = "zenpi"))]
use std::sync::{Arc, Mutex};

/// Outcome of waiting for the browser loopback callback or manual URL paste.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PkceCallbackWait {
    Code(String),
    AccessDenied,
    LoginRequired,
    Cancelled,
    TimedOut,
    Failed(String),
}

#[cfg(feature = "zenpi")]
impl From<zenpi::auth::pkce_oauth::PkceCallbackWait> for PkceCallbackWait {
    fn from(value: zenpi::auth::pkce_oauth::PkceCallbackWait) -> Self {
        match value {
            zenpi::auth::pkce_oauth::PkceCallbackWait::Code(code) => Self::Code(code),
            zenpi::auth::pkce_oauth::PkceCallbackWait::AccessDenied => Self::AccessDenied,
            zenpi::auth::pkce_oauth::PkceCallbackWait::LoginRequired => Self::LoginRequired,
            zenpi::auth::pkce_oauth::PkceCallbackWait::Cancelled => Self::Cancelled,
            zenpi::auth::pkce_oauth::PkceCallbackWait::TimedOut => Self::TimedOut,
            zenpi::auth::pkce_oauth::PkceCallbackWait::Failed(msg) => Self::Failed(msg),
        }
    }
}

/// Generate a 256-bit cryptographically random URL-safe base64 secret.
pub fn random_oauth_secret() -> Result<String, String> {
    #[cfg(feature = "zenpi")]
    {
        zenpi::auth::pkce_oauth::random_oauth_secret()
    }
    #[cfg(not(feature = "zenpi"))]
    {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let mut bytes = [0_u8; 32];
        bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Ok(URL_SAFE_NO_PAD.encode(bytes))
    }
}

/// Single-winner OAuth callback arbitration handle so browser loopback reception
/// and manual callback URL paste compete atomically under one `flow_id` and `state`.
#[derive(Clone, Debug)]
pub struct LoopbackSubmissionHandle {
    #[cfg(feature = "zenpi")]
    inner: zenpi::auth::pkce_oauth::LoopbackSubmissionHandle,
    #[cfg(not(feature = "zenpi"))]
    inner: Arc<Mutex<FallbackSubmissionState>>,
}

#[cfg(not(feature = "zenpi"))]
#[derive(Debug)]
struct FallbackSubmissionState {
    expected_state: String,
    expected_redirect: String,
    closed: bool,
    outcome: Option<PkceCallbackWait>,
}

impl LoopbackSubmissionHandle {
    #[must_use]
    pub fn new(flow_id: impl Into<String>, state: String, expected_redirect: String) -> Self {
        #[cfg(feature = "zenpi")]
        {
            Self {
                inner: zenpi::auth::pkce_oauth::LoopbackSubmissionHandle::new(
                    flow_id,
                    state,
                    expected_redirect,
                ),
            }
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let _ = flow_id.into();
            Self {
                inner: Arc::new(Mutex::new(FallbackSubmissionState {
                    expected_state: state,
                    expected_redirect,
                    closed: false,
                    outcome: None,
                })),
            }
        }
    }

    /// Submit a user-pasted callback URL through the shared single-winner state validator.
    pub fn submit_manual_url(&self, callback_url: &str) -> Result<PkceCallbackWait, String> {
        #[cfg(feature = "zenpi")]
        {
            self.inner
                .submit_manual_url(callback_url)
                .map(PkceCallbackWait::from)
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err("login flow is closed".to_owned());
            }
            if guard.outcome.is_some() {
                return Err("callback result already submitted".to_owned());
            }
            let parsed = url::Url::parse(callback_url.trim())
                .map_err(|_| "invalid callback URL".to_owned())?;
            let expected = url::Url::parse(guard.expected_redirect.trim())
                .map_err(|_| "invalid expected redirect URI".to_owned())?;
            if parsed.scheme() != expected.scheme()
                || parsed.host_str() != expected.host_str()
                || parsed.port_or_known_default() != expected.port_or_known_default()
                || parsed.path() != expected.path()
            {
                return Err("callback URL does not match expected redirect URI".to_owned());
            }
            let mut code: Option<String> = None;
            let mut state: Option<String> = None;
            let mut error: Option<String> = None;
            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "code" => code = Some(v.into_owned()),
                    "state" => state = Some(v.into_owned()),
                    "error" => error = Some(v.into_owned()),
                    _ => {}
                }
            }
            let provided_state = state.ok_or_else(|| "missing OAuth state parameter".to_owned())?;
            if !constant_time_eq(provided_state.as_bytes(), guard.expected_state.as_bytes()) {
                return Err("OAuth state mismatch".to_owned());
            }
            let wait = if let Some(err_code) = error {
                match err_code.as_str() {
                    "access_denied" => PkceCallbackWait::AccessDenied,
                    "login_required" => PkceCallbackWait::LoginRequired,
                    other => PkceCallbackWait::Failed(format!("oauth error: {other}")),
                }
            } else if let Some(code_val) = code.filter(|c| !c.trim().is_empty()) {
                PkceCallbackWait::Code(code_val)
            } else {
                return Err("missing authorization code in callback URL".to_owned());
            };
            guard.closed = true;
            Ok(wait)
        }
    }

    /// Atomically consume the winning callback result if one has arrived.
    pub fn take_result(&self) -> Result<PkceCallbackWait, String> {
        #[cfg(feature = "zenpi")]
        {
            self.inner.take_result().map(PkceCallbackWait::from)
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let result = guard
                .outcome
                .take()
                .ok_or_else(|| "callback result already consumed".to_owned())?;
            guard.closed = true;
            Ok(result)
        }
    }

    /// Close the handle, preventing any late loopback or manual callback from winning.
    pub fn close(&self) {
        #[cfg(feature = "zenpi")]
        {
            self.inner.close();
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.outcome = None;
        }
    }
}

/// Bounded HTTP loopback callback listener for PKCE OAuth flows.
pub struct LoopbackCallbackListener {
    #[cfg(feature = "zenpi")]
    inner: zenpi::auth::pkce_oauth::LoopbackCallbackListener,
}

impl LoopbackCallbackListener {
    /// Attempt to bind the loopback callback port. Returns `Ok(None)` when the
    /// loopback listener is unavailable or port is occupied so callers fall back
    /// seamlessly to manual URL paste.
    pub fn try_bind(
        port: u16,
        expected_host: &str,
        expected_path: &str,
        include_ipv6: bool,
    ) -> Result<Option<Self>, String> {
        #[cfg(feature = "zenpi")]
        {
            zenpi::auth::pkce_oauth::LoopbackCallbackListener::try_bind(
                port,
                expected_host,
                expected_path,
                include_ipv6,
            )
            .map(|opt| opt.map(|inner| Self { inner }))
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let _ = (port, expected_host, expected_path, include_ipv6);
            Ok(None)
        }
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        #[cfg(feature = "zenpi")]
        {
            self.inner.port()
        }
        #[cfg(not(feature = "zenpi"))]
        {
            0
        }
    }

    /// Pump the loopback listener until a validated callback arrives, `timeout`
    /// elapses, or `is_cancelled()` returns `true`.
    pub fn wait_for_callback(
        self,
        handle: &LoopbackSubmissionHandle,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> PkceCallbackWait {
        #[cfg(feature = "zenpi")]
        {
            self.inner
                .wait_for_callback(&handle.inner, timeout, is_cancelled)
                .into()
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let _ = (handle, timeout, is_cancelled);
            PkceCallbackWait::Failed(
                "loopback OAuth callback server is unavailable without feature `zenpi`".to_owned(),
            )
        }
    }
}

#[cfg(not(feature = "zenpi"))]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_boundary_generates_unique_secrets_and_validates_manual_submission() {
        let s1 = random_oauth_secret().expect("secret 1");
        let s2 = random_oauth_secret().expect("secret 2");
        assert!(s1.len() >= 32);
        assert_ne!(s1, s2);

        let handle = LoopbackSubmissionHandle::new(
            "flow-oauth-1",
            "state-xyz".to_owned(),
            "http://127.0.0.1:1455/auth/callback".to_owned(),
        );
        // Wrong state must be rejected.
        assert!(
            handle
                .submit_manual_url(
                    "http://127.0.0.1:1455/auth/callback?code=abc&state=wrong-state"
                )
                .is_err()
        );
        // Matching state succeeds once.
        let outcome = handle
            .submit_manual_url("http://127.0.0.1:1455/auth/callback?code=auth-code-9&state=state-xyz")
            .expect("valid callback");
        assert_eq!(outcome, PkceCallbackWait::Code("auth-code-9".to_owned()));
        // Replay fails cleanly.
        assert!(
            handle
                .submit_manual_url(
                    "http://127.0.0.1:1455/auth/callback?code=auth-code-9&state=state-xyz"
                )
                .is_err()
        );
        handle.close();
    }
}
