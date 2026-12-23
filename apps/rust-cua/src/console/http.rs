//! Opt-in loopback-only HTTP console server (Form B).
//!
//! `start_console_if_enabled` returns `Ok(None)` without binding any socket
//! when `config.enabled` is false. When enabled it binds strictly to
//! `127.0.0.1:<port>` and serves:
//!
//! - `GET /api/health` (authenticated)
//! - `GET /api/status` (authenticated, whitelisted status only — zero secrets)
//! - `POST /api/stop` (authenticated, triggers the stop callback)

use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::Arc,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{
    auth::{self, ConsoleToken, GuardState, ReadOnlySessionAuth, VerifiedReadOnlySession},
    runtime_ws::{RuntimeEventHub, RuntimeWsQuery, runtime_events_ws},
};

/// Configuration for the opt-in local console.
///
/// `enabled` defaults to `false`; no listener is opened until a caller
/// explicitly opts in. `ConsoleToken`'s `Debug`/`Display` are redacted.
#[derive(Clone, Debug, Default)]
pub struct ConsoleConfig {
    pub enabled: bool,
    pub port: u16,
    pub bearer_token: ConsoleToken,
    pub allowed_origins: Vec<String>,
}


impl ConsoleConfig {
    /// Disabled default configuration.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Enabled configuration bound to loopback on `port` with `token`.
    pub fn enabled_on_loopback(port: u16, token: impl Into<String>) -> Self {
        Self {
            enabled: true,
            port,
            bearer_token: ConsoleToken::new(token),
            allowed_origins: Vec::new(),
        }
    }
}

/// Sanitized status payload for `GET /api/status`. Only whitelisted fields
/// exist here, so credentials can never be projected into responses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleStatus {
    pub state: String,
    pub active_jobs: usize,
    pub permission_pending: bool,
    pub recording: bool,
    pub skydive_connected: bool,
}

impl ConsoleStatus {
    pub fn new(state: impl Into<String>) -> Self {
        Self {
            state: state.into(),
            ..Self::default()
        }
    }
}

/// Future returned by the console stop callback; resolves once the E1 stop
/// receipt has been received and confirmed.
pub type ConsoleStopFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>;

/// Callbacks backing the console routes.
#[derive(Clone)]
pub struct ConsoleState {
    status: Arc<dyn Fn() -> ConsoleStatus + Send + Sync>,
    stop: Arc<dyn Fn() -> ConsoleStopFuture + Send + Sync>,
    runtime_events: RuntimeEventHub,
    readonly_sessions: ReadOnlySessionAuth,
}

impl ConsoleState {
    pub fn new<S, T>(status: S, stop: T) -> Self
    where
        S: Fn() -> ConsoleStatus + Send + Sync + 'static,
        T: Fn() -> ConsoleStopFuture + Send + Sync + 'static,
    {
        Self::with_runtime_events(status, stop, RuntimeEventHub::default())
    }

    pub fn with_runtime_events<S, T>(status: S, stop: T, runtime_events: RuntimeEventHub) -> Self
    where
        S: Fn() -> ConsoleStatus + Send + Sync + 'static,
        T: Fn() -> ConsoleStopFuture + Send + Sync + 'static,
    {
        Self::with_runtime_events_and_auth(
            status,
            stop,
            runtime_events,
            ReadOnlySessionAuth::new(),
        )
    }

    pub fn with_runtime_events_and_auth<S, T>(
        status: S,
        stop: T,
        runtime_events: RuntimeEventHub,
        readonly_sessions: ReadOnlySessionAuth,
    ) -> Self
    where
        S: Fn() -> ConsoleStatus + Send + Sync + 'static,
        T: Fn() -> ConsoleStopFuture + Send + Sync + 'static,
    {
        Self {
            status: Arc::new(status),
            stop: Arc::new(stop),
            runtime_events,
            readonly_sessions,
        }
    }

    pub fn runtime_events(&self) -> &RuntimeEventHub {
        &self.runtime_events
    }

    pub fn readonly_sessions(&self) -> &ReadOnlySessionAuth {
        &self.readonly_sessions
    }

    pub fn status(&self) -> ConsoleStatus {
        (self.status)()
    }

    /// Requests an authoritative stop and awaits its confirmation receipt.
    pub fn request_stop(&self) -> ConsoleStopFuture {
        (self.stop)()
    }
}

impl Default for ConsoleState {
    fn default() -> Self {
        Self::new(ConsoleStatus::default, || Box::pin(async { Ok(()) }))
    }
}

impl fmt::Debug for ConsoleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleState").finish_non_exhaustive()
    }
}

/// Startup or binding failures for the console server.
#[derive(Debug, thiserror::Error)]
pub enum ConsoleError {
    #[error("invalid console configuration: {0}")]
    InvalidConfig(String),
    #[error("console listener bind failed: {0}")]
    Bind(std::io::Error),
}

/// Running console server. Dropping the handle aborts the server; call
/// [`ConsoleHandle::shutdown`] for an orderly stop.
pub struct ConsoleHandle {
    local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl ConsoleHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Loopback WebSocket URL for read-only runtime events (`/v1/events/runtime`).
    pub fn runtime_ws_url(&self) -> String {
        format!("ws://{}/v1/events/runtime", self.local_addr)
    }

    /// Stop accepting connections and wait for the server task to finish.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl fmt::Debug for ConsoleHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleHandle")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl Drop for ConsoleHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({ "status": "ok" })))
}

async fn status(State(state): State<ConsoleState>) -> impl IntoResponse {
    (StatusCode::OK, Json(state.status()))
}

async fn stop(State(state): State<ConsoleState>) -> impl IntoResponse {
    match state.request_stop().await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "stopping": true }))),
        Err(detail) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "ok": false,
                "error": "e1_stop_failed",
                "detail": crate::redact::redact_text(&detail),
            })),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct IssueSessionTokenRequest {
    session_id: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

async fn issue_readonly_session(
    State(state): State<ConsoleState>,
    Json(req): Json<IssueSessionTokenRequest>,
) -> impl IntoResponse {
    let sid = req.session_id.trim();
    if sid.is_empty() || sid.len() > 256 || sid.chars().any(|c| c.is_control()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "invalid_session_id",
            })),
        );
    }
    let ttl_secs = req.ttl_secs.unwrap_or(300).clamp(1, 3_600);
    let token = state
        .readonly_sessions
        .issue(sid, std::time::Duration::from_secs(ttl_secs));
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "session_id": sid,
            "session_token": token,
            "ttl_secs": ttl_secs,
        })),
    )
}

async fn revoke_readonly_session(
    Path(session_id): Path<String>,
    State(state): State<ConsoleState>,
) -> impl IntoResponse {
    state.readonly_sessions.revoke_session(&session_id);
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "revoked": true,
            "session_id": session_id,
        })),
    )
}

async fn runtime_ws_route(
    ws: axum::extract::ws::WebSocketUpgrade,
    query: axum::extract::Query<RuntimeWsQuery>,
    verified: Option<axum::Extension<VerifiedReadOnlySession>>,
    State(state): State<ConsoleState>,
) -> impl IntoResponse {
    runtime_events_ws(
        ws,
        query,
        verified,
        State((state.runtime_events.clone(), state.readonly_sessions.clone())),
    )
    .await
}

/// Start the console only when explicitly enabled.
///
/// Disabled configurations return `Ok(None)` before any socket operation.
/// Enabled configurations bind strictly to `127.0.0.1:<port>` (`port == 0`
/// selects an ephemeral port), then respond on `127.0.0.1:<actual_port>` with
/// exact Host/Origin checks and constant-time Bearer authentication bound to
/// that actual port.
pub async fn start_console_if_enabled(
    config: ConsoleConfig,
    state: ConsoleState,
) -> Result<Option<ConsoleHandle>, ConsoleError> {
    if !config.enabled {
        // Opt-in guarantee: never touch the network stack while disabled.
        return Ok(None);
    }
    if !config.bearer_token.is_valid_secret() {
        return Err(ConsoleError::InvalidConfig(
            "bearer token must be non-empty without whitespace or control characters".into(),
        ));
    }
    for origin in &config.allowed_origins {
        if !auth::is_loopback_origin_syntax(origin) {
            return Err(ConsoleError::InvalidConfig(format!(
                "allowed_origins entry is not an exact loopback http origin: {origin}"
            )));
        }
    }

    let requested = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, config.port));
    let listener = tokio::net::TcpListener::bind(requested)
        .await
        .map_err(ConsoleError::Bind)?;
    let local_addr = listener.local_addr().map_err(ConsoleError::Bind)?;
    if !local_addr.ip().is_loopback() {
        return Err(ConsoleError::InvalidConfig(format!(
            "console listener must be bound to loopback, got {local_addr}"
        )));
    }
    let port = local_addr.port();

    let guard = GuardState {
        token: config.bearer_token,
        port,
        allowed_origins: config.allowed_origins,
        readonly_sessions: state.readonly_sessions.clone(),
    };
    let api_routes = Router::new()
        .route("/api/health", get(health))
        .route("/api/status", get(status))
        .route("/api/stop", post(stop))
        .route("/v1/events/runtime/sessions", post(issue_readonly_session))
        .route(
            "/v1/events/runtime/sessions/{session_id}",
            delete(revoke_readonly_session),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn_with_state(
            guard.clone(),
            auth::guard_request,
        ));
    let ws_routes = Router::new()
        .route("/v1/events/runtime", get(runtime_ws_route))
        .layer(middleware::from_fn_with_state(
            guard,
            auth::guard_readonly_runtime_ws,
        ));
    let app = ws_routes.merge(api_routes).with_state(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    Ok(Some(ConsoleHandle {
        local_addr,
        shutdown: Some(shutdown_tx),
        task: Some(task),
    }))
}
