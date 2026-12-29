//! Thin NetEase UU Remote / `kiki.cua.provider.v1` bus & native `uuyc-cli` adapter.
//!
//! Design invariants:
//! - Strictly a thin bridge over the existing local `kiki.cua.provider.v1` HTTP bus
//!   (loopback `127.0.0.1` + `Authorization: Bearer <authToken>`) and the official
//!   `uuyc-cli` binary. Never re-implements RFB/VNC/QMP/UU remote desktop protocols.
//! - Lease secrets (`authToken` and `humanPanelToken`) are kept only in memory as
//!   [`SecretValue`], excluded from serialization (`#[serde(skip_serializing)]`),
//!   redacted in `Debug`, and scrubbed from every error message.
//! - Every `uuyc-cli` invocation validates `device_id` (non-empty, never starts with
//!   `-`, no control characters) and passes arguments via `Command::arg` arrays.
//! - Remote actions route through [`GuardedRemoteTarget`] and map HTTP `409`
//!   `human_takeover_active` directly to [`TargetError::HumanTakeover`] with zero
//!   silent fallback to the local primary desktop.

use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cua_brain::key_ref::SecretValue;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::{
    GuardedRemoteTarget, REMOTE_ACTION_TOOL, REMOTE_INSPECT_TOOL, REMOTE_OBSERVE_TOOL,
    RemoteTargetAction, RemoteTargetAdapter, TargetBounds, TargetCapabilities, TargetDeviceInfo,
    TargetDeviceState, TargetError, TargetKind, TargetToolDescriptor, TargetToolRunner,
};

/// Wire protocol identifier for the local Kiki CUA provider bus.
pub const CUA_PROVIDER_PROTOCOL: &str = "kiki.cua.provider.v1";
/// Canonical provider ID published by `kiki-uu-remote`.
pub const UU_PROVIDER_ID: &str = "kiki-uu-remote";
/// Default lease TTL (ms) when a lease omits or zeroes `ttlMs`.
pub const DEFAULT_LEASE_TTL_MS: u64 = 35_000;
/// Default timeout for bus health probes.
pub const DEFAULT_BUS_HEALTH_TIMEOUT_MS: u64 = 1_500;
/// Default timeout for bus target/observe/act requests.
pub const DEFAULT_BUS_REQUEST_TIMEOUT_MS: u64 = 15_000;
/// Default timeout for `uuyc-cli` list/status queries (sourced from `cua-devices-remote`).
pub const DEFAULT_UUYC_QUERY_TIMEOUT_MS: u64 =
    cua_devices_remote::uu::cli::DEFAULT_QUERY_TIMEOUT.as_millis() as u64;
/// Default timeout for `uuyc-cli` connect operations (sourced from `cua-devices-remote`).
pub const DEFAULT_UUYC_ACTION_TIMEOUT_MS: u64 =
    cua_devices_remote::uu::cli::DEFAULT_CONNECT_TIMEOUT.as_millis() as u64;
/// Default timeout for `uuyc-cli` disconnect operations (sourced from `cua-devices-remote`).
pub const DEFAULT_UUYC_DISCONNECT_TIMEOUT_MS: u64 =
    cua_devices_remote::uu::cli::DEFAULT_DISCONNECT_TIMEOUT.as_millis() as u64;

/// Additional canonical tool names exported by [`UuRemoteFleetRunner`].
pub const REMOTE_TARGETS_TOOL: &str = "remote_targets";
pub const REMOTE_TAKEOVER_TOOL: &str = "remote_takeover";

const MIN_AUTH_TOKEN_LEN: usize = 16;

/// Returns the current UNIX epoch timestamp in milliseconds via [`cua_contract::now_unix_ms`].
#[must_use]
pub fn now_unix_ms() -> u64 {
    cua_contract::now_unix_ms()
}

/// Resolves the `kiki.cua.provider.v1` lease directory using the exact priority
/// order of `cua-provider-bridge.mjs`:
/// 1. `KIKI_CUA_BUS_DIR`
/// 2. `KIKI_HOME/plugins/data/kiki-cua/providers` (or `KIMI_CODE_HOME/...`)
/// 3. `<home>/.kiki/plugins/data/kiki-cua/providers`
#[must_use]
pub fn resolve_cua_provider_bus_dir() -> Option<PathBuf> {
    resolve_cua_provider_bus_dir_with_env(
        std::env::var("KIKI_CUA_BUS_DIR").ok().as_deref(),
        std::env::var("KIKI_HOME")
            .ok()
            .or_else(|| std::env::var("KIMI_CODE_HOME").ok())
            .as_deref(),
        std::env::home_dir().as_deref(),
    )
}

/// Pure testable resolver for the provider lease directory.
#[must_use]
pub fn resolve_cua_provider_bus_dir_with_env(
    bus_dir_env: Option<&str>,
    kiki_home_env: Option<&str>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = bus_dir_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(kiki_home) = kiki_home_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(kiki_home)
                .join("plugins")
                .join("data")
                .join("kiki-cua")
                .join("providers"),
        );
    }
    home_dir.map(|home| {
        home.join(".kiki")
            .join("plugins")
            .join("data")
            .join("kiki-cua")
            .join("providers")
    })
}

/// Validates that a provider endpoint is strictly loopback `http://127.0.0.1:<port>`
/// with no credentials, path, query, or fragment.
pub fn validate_loopback_endpoint(endpoint: &str) -> Result<String, TargetError> {
    let trimmed = endpoint.trim();
    let parsed = Url::parse(trimmed).map_err(|err| {
        TargetError::InvalidArguments(format!("invalid provider endpoint URL: {err}"))
    })?;
    if parsed.scheme() != "http" {
        return Err(TargetError::InvalidArguments(format!(
            "provider endpoint must use http://127.0.0.1:<port>, got scheme '{}'",
            parsed.scheme()
        )));
    }
    if parsed.host() != Some(Host::Ipv4(Ipv4Addr::LOCALHOST)) {
        return Err(TargetError::InvalidArguments(
            "provider endpoint host must be strictly 127.0.0.1".to_owned(),
        ));
    }
    let port = parsed.port().filter(|&p| p > 0).ok_or_else(|| {
        TargetError::InvalidArguments(
            "provider endpoint must specify an explicit loopback port".to_owned(),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(TargetError::InvalidArguments(
            "provider endpoint must not embed credentials".to_owned(),
        ));
    }
    if !(parsed.path().is_empty() || parsed.path() == "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(TargetError::InvalidArguments(
            "provider endpoint must be origin-only http://127.0.0.1:<port>".to_owned(),
        ));
    }
    Ok(format!("http://127.0.0.1:{port}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLeaseFile {
    protocol: String,
    provider_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
    endpoint: String,
    auth_token: String,
    #[serde(default)]
    human_panel_token: Option<String>,
    #[serde(default)]
    started_at_ms: u64,
    #[serde(default)]
    updated_at_ms: u64,
    #[serde(default)]
    ttl_ms: u64,
    #[serde(default)]
    capabilities: Vec<String>,
}

/// Validated in-memory `kiki.cua.provider.v1` lease.
///
/// `auth_token` and `human_panel_token` are skipped during serialization and
/// redacted in `Debug` so secrets never leak to logs, diagnostics, or frontend IPC.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaProviderLease {
    pub protocol: String,
    pub provider_id: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub endpoint: String,
    #[serde(skip_serializing)]
    auth_token: SecretValue,
    #[serde(skip_serializing)]
    human_panel_token: Option<SecretValue>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub ttl_ms: u64,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_path: Option<PathBuf>,
}

impl fmt::Debug for CuaProviderLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CuaProviderLease")
            .field("protocol", &self.protocol)
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("pid", &self.pid)
            .field("endpoint", &self.endpoint)
            .field("auth_token", &"[REDACTED]")
            .field(
                "human_panel_token",
                &self.human_panel_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("started_at_ms", &self.started_at_ms)
            .field("updated_at_ms", &self.updated_at_ms)
            .field("ttl_ms", &self.ttl_ms)
            .field("capabilities", &self.capabilities)
            .field("lease_path", &self.lease_path)
            .finish()
    }
}

impl CuaProviderLease {
    /// Parses and validates a raw JSON lease file payload.
    pub fn parse_json(raw: &str, lease_path: Option<PathBuf>) -> Result<Self, TargetError> {
        let parsed: RawLeaseFile = serde_json::from_str(strip_utf8_bom(raw)).map_err(|err| {
            TargetError::Protocol(format!("invalid kiki.cua.provider.v1 lease JSON: {err}"))
        })?;
        if parsed.protocol != CUA_PROVIDER_PROTOCOL {
            return Err(TargetError::Protocol(format!(
                "unsupported provider lease protocol '{}'",
                parsed.protocol
            )));
        }
        let provider_id = parsed.provider_id.trim().to_owned();
        if provider_id.is_empty() {
            return Err(TargetError::InvalidArguments(
                "provider lease missing non-empty providerId".to_owned(),
            ));
        }
        let endpoint = validate_loopback_endpoint(&parsed.endpoint)?;
        let token_trimmed = parsed.auth_token.trim();
        if token_trimmed.len() < MIN_AUTH_TOKEN_LEN {
            return Err(TargetError::InvalidArguments(
                "provider lease authToken is missing or too short".to_owned(),
            ));
        }
        let human_panel_token = parsed
            .human_panel_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SecretValue::new(s.to_owned()));
        let display_name = parsed
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&provider_id)
            .to_owned();
        let ttl_ms = if parsed.ttl_ms == 0 {
            DEFAULT_LEASE_TTL_MS
        } else {
            parsed.ttl_ms
        };
        Ok(Self {
            protocol: parsed.protocol,
            provider_id,
            display_name,
            pid: parsed.pid,
            endpoint,
            auth_token: SecretValue::new(token_trimmed.to_owned()),
            human_panel_token,
            started_at_ms: parsed.started_at_ms,
            updated_at_ms: parsed.updated_at_ms,
            ttl_ms,
            capabilities: parsed.capabilities,
            lease_path,
        })
    }

    /// Reads and validates a lease JSON file from disk.
    pub fn from_file(path: &Path) -> Result<Self, TargetError> {
        let content = std::fs::read_to_string(path).map_err(|err| {
            TargetError::Transport(format!("failed to read provider lease '{}': {err}", path.display()))
        })?;
        Self::parse_json(&content, Some(path.to_path_buf()))
    }

    /// Returns `true` if the lease TTL has not expired at `now_ms`.
    #[must_use]
    pub fn is_fresh_at(&self, now_ms: u64) -> bool {
        if self.updated_at_ms == 0 {
            return false;
        }
        let ttl = if self.ttl_ms == 0 {
            DEFAULT_LEASE_TTL_MS
        } else {
            self.ttl_ms
        };
        now_ms.saturating_sub(self.updated_at_ms) < ttl
    }

    /// Projects non-secret metadata safe for IPC/UI serialization.
    #[must_use]
    pub fn summary(&self, healthy: bool) -> CuaProviderLeaseSummary {
        CuaProviderLeaseSummary {
            protocol: self.protocol.clone(),
            provider_id: self.provider_id.clone(),
            display_name: self.display_name.clone(),
            pid: self.pid,
            endpoint: self.endpoint.clone(),
            started_at_ms: self.started_at_ms,
            updated_at_ms: self.updated_at_ms,
            ttl_ms: self.ttl_ms,
            capabilities: self.capabilities.clone(),
            healthy,
        }
    }

    /// Scrubs all secret tokens held by this lease from `text`.
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        if !self.auth_token.is_empty() {
            out = out.replace(self.auth_token.expose(), "[REDACTED]");
        }
        if let Some(panel) = &self.human_panel_token
            && !panel.is_empty()
        {
            out = out.replace(panel.expose(), "[REDACTED]");
        }
        out
    }

    fn bearer_token(&self) -> &str {
        self.auth_token.expose()
    }
}

/// Token-free lease summary safe to show in the app and in diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaProviderLeaseSummary {
    pub protocol: String,
    pub provider_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub endpoint: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub ttl_ms: u64,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub healthy: bool,
}

/// Scans `bus_dir` for all valid, non-expired `kiki.cua.provider.v1` `*.json` leases.
#[must_use]
pub fn scan_provider_leases(bus_dir: &Path, now_ms: u64) -> Vec<CuaProviderLease> {
    let entries = match std::fs::read_dir(bus_dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();

    let mut leases = Vec::new();
    for path in paths {
        match CuaProviderLease::from_file(&path) {
            Ok(lease) if lease.is_fresh_at(now_ms) => leases.push(lease),
            Ok(lease) => {
                tracing::debug!(
                    provider_id = %lease.provider_id,
                    path = %path.display(),
                    "skipping expired kiki.cua.provider.v1 lease"
                );
            }
            Err(err) => {
                tracing::debug!(
                    path = %path.display(),
                    %err,
                    "skipping invalid kiki.cua.provider.v1 lease"
                );
            }
        }
    }
    leases
}

/// Response from `GET /v1/health`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CuaProviderHealth {
    pub ok: bool,
    pub provider_id: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Target surface dimensions reported by `GET /v1/targets`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuBusTargetDimensions {
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_scale_factor")]
    pub scale_factor: f64,
}

fn default_scale_factor() -> f64 {
    1.0
}

/// One remote target record returned by `GET /v1/targets` (covering `uu:<hwnd>`,
/// `pve:<ssh_host>:<vmid>`, `vnc:<host>:<port>`, etc.).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuBusTargetRecord {
    pub id: String,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    pub label: String,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub takeover_active: bool,
    #[serde(default)]
    pub controlled_by: Option<String>,
    #[serde(default)]
    pub dimensions: Option<UuBusTargetDimensions>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl UuBusTargetRecord {
    /// Returns `true` when human takeover is active on this remote session.
    #[must_use]
    pub fn is_human_takeover(&self) -> bool {
        self.takeover_active
            || self
                .controlled_by
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("human"))
    }

    /// Projects this bus target record into the shared [`TargetDeviceInfo`].
    #[must_use]
    pub fn to_target_device_info(&self) -> TargetDeviceInfo {
        let state = if self.is_human_takeover() {
            TargetDeviceState::HumanTakeover
        } else if self.online
            && self
                .state
                .as_deref()
                .map_or(true, |s| s.eq_ignore_ascii_case("active"))
        {
            TargetDeviceState::OnlineControllable
        } else if self
            .state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("minimized"))
        {
            TargetDeviceState::OnlineObserved
        } else {
            TargetDeviceState::Offline
        };

        let has_cap = |name: &str| self.capabilities.iter().any(|c| c == name);
        let observable = state.is_observable();
        let controllable = state.is_controllable();

        TargetDeviceInfo {
            id: self.id.clone(),
            kind: TargetKind::RemoteDesktop,
            label: self.label.clone(),
            state,
            provider: self
                .transport
                .clone()
                .or_else(|| self.provider.clone())
                .or_else(|| self.provider_id.clone()),
            resource_id: Some(self.id.clone()),
            bounds: self.dimensions.as_ref().map(|d| TargetBounds {
                x: 0,
                y: 0,
                width: d.width.max(1),
                height: d.height.max(1),
            }),
            latency_ms: None,
            capabilities: TargetCapabilities {
                observe: observable && (self.capabilities.is_empty() || has_cap("screenshot")),
                input: controllable
                    && (self.capabilities.is_empty() || has_cap("click") || has_cap("key")),
                screenshot: observable && (self.capabilities.is_empty() || has_cap("screenshot")),
                text_input: controllable && (self.capabilities.is_empty() || has_cap("type")),
                clipboard: has_cap("clipboard"),
                custom_tools: false,
            },
            detail: self.transport.clone().or_else(|| self.state.clone()),
        }
    }
}

/// Request payload for `POST /v1/observe`.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UuObserveRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinate_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<Value>,
}

impl UuObserveRequest {
    #[must_use]
    pub fn for_target(target_id: impl Into<String>) -> Self {
        Self {
            target_id: Some(target_id.into()),
            coordinate_mode: Some("normalized_1000".to_owned()),
            ..Self::default()
        }
    }
}

/// Request payload for `POST /v1/act`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UuActRequest {
    pub target_id: String,
    pub actions: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinate_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom_relative: Option<bool>,
}

impl UuActRequest {
    #[must_use]
    pub fn new(target_id: impl Into<String>, actions: Vec<Value>) -> Self {
        Self {
            target_id: target_id.into(),
            actions,
            coordinate_mode: Some("normalized_1000".to_owned()),
            screenshot_id: None,
            zoom_relative: None,
        }
    }

    #[must_use]
    pub fn target_pixels(target_id: impl Into<String>, actions: Vec<Value>) -> Self {
        Self {
            target_id: target_id.into(),
            actions,
            coordinate_mode: Some("target_pixels".to_owned()),
            screenshot_id: None,
            zoom_relative: None,
        }
    }
}

/// Request payload for `POST /v1/takeover`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UuTakeoverRequest {
    pub target_id: String,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response payload from `POST /v1/takeover`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuTakeoverResponse {
    pub ok: bool,
    pub target_id: String,
    pub takeover_active: bool,
    pub controlled_by: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetsEnvelope {
    ok: bool,
    #[serde(default)]
    targets: Vec<UuBusTargetRecord>,
    #[serde(default)]
    message: Option<String>,
}

/// Thin loopback HTTP client for one `kiki.cua.provider.v1` provider lease.
pub struct UuRemoteBusClient {
    lease: CuaProviderLease,
    http: reqwest::Client,
    request_timeout: Option<Duration>,
}

impl fmt::Debug for UuRemoteBusClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UuRemoteBusClient")
            .field("lease", &self.lease)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl UuRemoteBusClient {
    /// Constructs a loopback-only HTTP client bound to `lease` with `.no_proxy()`
    /// so system proxy settings never intercept `127.0.0.1`.
    pub fn from_lease(lease: CuaProviderLease) -> Result<Self, TargetError> {
        let _ = validate_loopback_endpoint(&lease.endpoint)?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|err| TargetError::Transport(format!("failed to build loopback HTTP client: {err}")))?;
        Ok(Self {
            lease,
            http,
            request_timeout: Some(Duration::from_millis(DEFAULT_BUS_REQUEST_TIMEOUT_MS)),
        })
    }

    /// Overrides the per-request timeout (`None` disables the timeout).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    #[must_use]
    pub fn lease(&self) -> &CuaProviderLease {
        &self.lease
    }

    #[must_use]
    pub fn summary(&self, healthy: bool) -> CuaProviderLeaseSummary {
        self.lease.summary(healthy)
    }

    /// Calls `GET /v1/health` with Bearer authentication.
    pub async fn health(
        &self,
        cancel: CancellationToken,
    ) -> Result<CuaProviderHealth, TargetError> {
        let value = self
            .send_json(
                reqwest::Method::GET,
                "/v1/health",
                None,
                None,
                Some(Duration::from_millis(DEFAULT_BUS_HEALTH_TIMEOUT_MS)),
                cancel,
            )
            .await?;
        let health: CuaProviderHealth = serde_json::from_value(value).map_err(|err| {
            TargetError::Protocol(self.lease.scrub(&format!(
                "invalid /v1/health payload: {err}"
            )))
        })?;
        if !health.ok {
            return Err(TargetError::Offline {
                target_id: self.lease.provider_id.clone(),
                reason: "provider /v1/health returned ok=false".to_owned(),
            });
        }
        Ok(health)
    }

    /// Calls `GET /v1/targets` to enumerate all live remote sessions (`uu:*`, `pve:*`, `vnc:*`).
    pub async fn list_targets(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<UuBusTargetRecord>, TargetError> {
        let value = self
            .send_json(
                reqwest::Method::GET,
                "/v1/targets",
                None,
                None,
                self.request_timeout,
                cancel,
            )
            .await?;
        let envelope: TargetsEnvelope = serde_json::from_value(value).map_err(|err| {
            TargetError::Protocol(self.lease.scrub(&format!(
                "invalid /v1/targets payload: {err}"
            )))
        })?;
        if !envelope.ok {
            return Err(TargetError::ExecutionFailed(self.lease.scrub(
                envelope
                    .message
                    .as_deref()
                    .unwrap_or("provider /v1/targets returned ok=false"),
            )));
        }
        Ok(envelope.targets)
    }

    /// Calls `POST /v1/observe`.
    pub async fn observe(
        &self,
        request: &UuObserveRequest,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        let body = serde_json::to_value(request).map_err(|err| {
            TargetError::Protocol(format!("failed to serialize /v1/observe request: {err}"))
        })?;
        self.send_json(
            reqwest::Method::POST,
            "/v1/observe",
            Some(body),
            request.target_id.as_deref(),
            self.request_timeout,
            cancel,
        )
        .await
    }

    /// Calls `POST /v1/act`.
    pub async fn act(
        &self,
        request: &UuActRequest,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        if request.actions.is_empty() {
            return Err(TargetError::InvalidArguments(
                "POST /v1/act requires a non-empty actions array".to_owned(),
            ));
        }
        let body = serde_json::to_value(request).map_err(|err| {
            TargetError::Protocol(format!("failed to serialize /v1/act request: {err}"))
        })?;
        self.send_json(
            reqwest::Method::POST,
            "/v1/act",
            Some(body),
            Some(&request.target_id),
            self.request_timeout,
            cancel,
        )
        .await
    }

    /// Calls `POST /v1/takeover`.
    pub async fn set_takeover(
        &self,
        request: &UuTakeoverRequest,
        cancel: CancellationToken,
    ) -> Result<UuTakeoverResponse, TargetError> {
        let body = serde_json::to_value(request).map_err(|err| {
            TargetError::Protocol(format!("failed to serialize /v1/takeover request: {err}"))
        })?;
        let value = self
            .send_json(
                reqwest::Method::POST,
                "/v1/takeover",
                Some(body),
                Some(&request.target_id),
                self.request_timeout,
                cancel,
            )
            .await?;
        serde_json::from_value(value).map_err(|err| {
            TargetError::Protocol(self.lease.scrub(&format!(
                "invalid /v1/takeover response: {err}"
            )))
        })
    }

    async fn send_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        target_id: Option<&str>,
        timeout: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        if cancel.is_cancelled() {
            return Err(TargetError::Cancelled {
                operation: format!("{method} {path}"),
            });
        }
        let url = format!("{}{path}", self.lease.endpoint);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .bearer_auth(self.lease.bearer_token());
        if let Some(json_body) = body {
            req = req.json(&json_body);
        }

        let send_fut = async {
            let resp = req.send().await.map_err(|err| {
                TargetError::Transport(self.lease.scrub(&format!(
                    "bus request {method} {path} failed: {err}"
                )))
            })?;
            let status = resp.status();
            let text = resp.text().await.map_err(|err| {
                TargetError::Transport(self.lease.scrub(&format!(
                    "bus response {method} {path} read failed: {err}"
                )))
            })?;
            Ok::<_, TargetError>((status, text))
        };

        let outcome = if let Some(limit) = timeout {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TargetError::Cancelled {
                        operation: format!("{method} {path}"),
                    });
                }
                res = tokio::time::timeout(limit, send_fut) => {
                    match res {
                        Ok(inner) => inner?,
                        Err(_) => {
                            return Err(TargetError::Timeout {
                                operation: format!("{method} {path}"),
                                timeout_ms: limit.as_millis() as u64,
                            });
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TargetError::Cancelled {
                        operation: format!("{method} {path}"),
                    });
                }
                res = send_fut => res?,
            }
        };

        let (status, raw_text) = outcome;
        let parsed: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| {
            json!({
                "ok": status.is_success(),
                "message": raw_text,
            })
        });

        let resolved_target = parsed
            .get("targetId")
            .and_then(Value::as_str)
            .or(target_id)
            .unwrap_or(&self.lease.provider_id)
            .to_owned();
        let code = parsed.get("code").and_then(Value::as_str).unwrap_or("");
        let message = self.lease.scrub(
            parsed
                .get("message")
                .or_else(|| parsed.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("remote provider request failed"),
        );

        if code == "human_takeover_active"
            || (status == reqwest::StatusCode::CONFLICT && parsed.get("takeoverActive") == Some(&Value::Bool(true)))
        {
            return Err(TargetError::HumanTakeover {
                target_id: resolved_target,
            });
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(TargetError::Unauthorized {
                target_id: resolved_target,
                reason: message,
            });
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(TargetError::NotFound {
                target_id: resolved_target,
            });
        }
        if !status.is_success() || parsed.get("ok") == Some(&Value::Bool(false)) {
            if code == "bad_request" || status == reqwest::StatusCode::BAD_REQUEST {
                return Err(TargetError::InvalidArguments(message));
            }
            return Err(TargetError::ExecutionFailed(format!(
                "bus {method} {path} failed ({}): {message}",
                status.as_u16()
            )));
        }

        Ok(parsed)
    }
}

/// Scans `bus_dir`, validates fresh `kiki.cua.provider.v1` leases, probes `/v1/health`,
/// and returns all live healthy provider clients.
pub async fn discover_healthy_providers(
    bus_dir: &Path,
    health_timeout: Duration,
    cancel: CancellationToken,
) -> Vec<Arc<UuRemoteBusClient>> {
    let leases = scan_provider_leases(bus_dir, now_unix_ms());
    let mut healthy = Vec::new();
    for lease in leases {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(client) = UuRemoteBusClient::from_lease(lease) else {
            continue;
        };
        let probe = tokio::time::timeout(health_timeout, client.health(cancel.clone())).await;
        match probe {
            Ok(Ok(status)) if status.ok && status.provider_id == client.lease().provider_id => {
                healthy.push(Arc::new(client));
            }
            Ok(Ok(status)) => {
                tracing::debug!(
                    expected = %client.lease().provider_id,
                    actual = %status.provider_id,
                    "ignoring provider lease with mismatched health providerId"
                );
            }
            Ok(Err(err)) => {
                tracing::debug!(
                    provider = %client.lease().provider_id,
                    %err,
                    "provider /v1/health probe failed"
                );
            }
            Err(_) => {
                tracing::debug!(
                    provider = %client.lease().provider_id,
                    "provider /v1/health probe timed out"
                );
            }
        }
    }
    healthy
}

/// Convenience wrapper discovering live providers from the default environment/home bus dir.
pub async fn discover_default_healthy_providers(
    health_timeout: Duration,
    cancel: CancellationToken,
) -> Vec<Arc<UuRemoteBusClient>> {
    let Some(bus_dir) = resolve_cua_provider_bus_dir() else {
        return Vec::new();
    };
    discover_healthy_providers(&bus_dir, health_timeout, cancel).await
}

/// Single-target [`RemoteTargetAdapter`] bridging one remote session (`uu:*`, `pve:*`,
/// `vnc:*`) on a [`UuRemoteBusClient`] into [`GuardedRemoteTarget`].
pub struct UuRemoteBusTarget {
    client: Arc<UuRemoteBusClient>,
    target_id: String,
    provider_name: String,
}

impl UuRemoteBusTarget {
    #[must_use]
    pub fn new(
        client: Arc<UuRemoteBusClient>,
        target_id: impl Into<String>,
        provider_name: impl Into<String>,
    ) -> Self {
        Self {
            client,
            target_id: target_id.into(),
            provider_name: provider_name.into(),
        }
    }

    #[must_use]
    pub fn client(&self) -> &Arc<UuRemoteBusClient> {
        &self.client
    }
}

pub fn map_remote_action_to_bus(action: RemoteTargetAction) -> (Option<&'static str>, Value) {
    match action {
        RemoteTargetAction::Observe => (None, Value::Null),
        RemoteTargetAction::Click {
            x,
            y,
            button,
            count,
        } => (
            Some("target_pixels"),
            json!({
                "kind": "click",
                "x": x,
                "y": y,
                "button": button,
                "count": count,
            }),
        ),
        RemoteTargetAction::Drag {
            x,
            y,
            to_x,
            to_y,
            button,
        } => (
            Some("target_pixels"),
            json!({
                "kind": "drag",
                "startX": x,
                "startY": y,
                "endX": to_x,
                "endY": to_y,
                "button": button,
            }),
        ),
        RemoteTargetAction::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => (
            Some("target_pixels"),
            json!({
                "kind": "scroll",
                "x": x,
                "y": y,
                "deltaX": delta_x,
                "deltaY": delta_y,
            }),
        ),
        RemoteTargetAction::TypeText { text } => (
            None,
            json!({
                "kind": "type",
                "text": text,
            }),
        ),
        RemoteTargetAction::KeyPress { key } => (
            None,
            json!({
                "kind": "key",
                "key": key,
            }),
        ),
        RemoteTargetAction::Custom { name, arguments } => {
            let mut obj = match arguments {
                Value::Object(map) => map,
                Value::Null => Map::new(),
                other => {
                    let mut map = Map::new();
                    map.insert("arguments".to_owned(), other);
                    map
                }
            };
            let coord_mode = obj
                .remove("coordinateMode")
                .and_then(|v| v.as_str().map(ToOwned::to_owned));
            obj.insert("kind".to_owned(), Value::String(name));
            let mode = match coord_mode.as_deref() {
                Some("target_pixels") => Some("target_pixels"),
                Some("image_pixels") => Some("image_pixels"),
                Some("normalized_01") => Some("normalized_01"),
                Some("normalized_1000") => Some("normalized_1000"),
                _ => None,
            };
            (mode, Value::Object(obj))
        }
    }
}

impl UuRemoteBusTarget {
    /// Execute a mapped [`RemoteTargetAction`] on this bus target while optionally
    /// binding it to an authoritative `screenshot_id` observation token.
    pub async fn execute_action_with_screenshot_id(
        &self,
        action: RemoteTargetAction,
        screenshot_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        match action {
            RemoteTargetAction::Observe => {
                self.client
                    .observe(&UuObserveRequest::for_target(&self.target_id), cancel)
                    .await
            }
            other => {
                let (coord_mode, payload) = map_remote_action_to_bus(other);
                let mut req = UuActRequest::new(&self.target_id, vec![payload]);
                if let Some(mode) = coord_mode {
                    req.coordinate_mode = Some(mode.to_owned());
                }
                req.screenshot_id = screenshot_id.map(ToOwned::to_owned);
                req.zoom_relative = Some(false);
                self.client.act(&req, cancel).await
            }
        }
    }
}

impl RemoteTargetAdapter for UuRemoteBusTarget {
    fn target_id(&self) -> &str {
        &self.target_id
    }

    fn provider(&self) -> &str {
        &self.provider_name
    }

    fn inspect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        Box::pin(async move {
            let targets = self.client.list_targets(cancel).await?;
            if let Some(found) = targets.into_iter().find(|t| t.id == self.target_id) {
                return Ok(found.to_target_device_info());
            }
            Ok(TargetDeviceInfo {
                id: self.target_id.clone(),
                kind: TargetKind::RemoteDesktop,
                label: self.target_id.clone(),
                state: TargetDeviceState::Offline,
                provider: Some(self.provider_name.clone()),
                resource_id: Some(self.target_id.clone()),
                bounds: None,
                latency_ms: None,
                capabilities: TargetCapabilities::default(),
                detail: Some("target_not_present_on_bus".to_owned()),
            })
        })
    }

    fn connect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        Box::pin(async move {
            let info = self.inspect(cancel).await?;
            if info.state == TargetDeviceState::Offline {
                return Err(TargetError::Offline {
                    target_id: self.target_id.clone(),
                    reason: "remote target session is not online on kiki.cua.provider.v1 bus"
                        .to_owned(),
                });
            }
            Ok(info)
        })
    }

    fn disconnect<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), TargetError>> {
        Box::pin(async move { Ok(()) })
    }

    fn execute_action<'a>(
        &'a self,
        action: RemoteTargetAction,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            self.execute_action_with_screenshot_id(action, None, cancel)
                .await
        })
    }
}

/// Multi-target [`TargetToolRunner`] that mounts all active `kiki.cua.provider.v1`
/// remote sessions (`uu:*`, `pve:*`, `vnc:*`) into `DiveToolCatalog` without tool
/// name collisions, routing every inspect/observe/action through [`GuardedRemoteTarget`].
pub struct UuRemoteFleetRunner {
    providers: Vec<Arc<UuRemoteBusClient>>,
    pinned_target_id: Option<String>,
    expose_takeover: bool,
    observe_only: bool,
}

impl UuRemoteFleetRunner {
    #[must_use]
    pub fn new(providers: Vec<Arc<UuRemoteBusClient>>) -> Self {
        Self {
            providers,
            pinned_target_id: None,
            expose_takeover: true,
            observe_only: false,
        }
    }

    /// Pin this runner strictly to a single canonical remote target ID.
    #[must_use]
    pub fn with_pinned_target(mut self, target_id: impl Into<String>) -> Self {
        self.pinned_target_id = Some(target_id.into());
        self
    }

    /// Control whether `remote_takeover` is projected (Operator sets this to `false`).
    #[must_use]
    pub fn with_expose_takeover(mut self, expose: bool) -> Self {
        self.expose_takeover = expose;
        self
    }

    /// Restrict this runner to passive inspect/observe only (`observe` mode).
    #[must_use]
    pub fn with_observe_only(mut self, observe_only: bool) -> Self {
        self.observe_only = observe_only;
        self
    }

    async fn list_all_targets(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<(Arc<UuRemoteBusClient>, UuBusTargetRecord)>, TargetError> {
        let mut out = Vec::new();
        for client in &self.providers {
            if let Ok(targets) = client.list_targets(cancel.clone()).await {
                for target in targets {
                    if let Some(pinned) = &self.pinned_target_id
                        && target.id != *pinned
                    {
                        continue;
                    }
                    out.push((Arc::clone(client), target));
                }
            }
        }
        Ok(out)
    }

    async fn resolve_target(
        &self,
        requested_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<(Arc<UuRemoteBusClient>, UuBusTargetRecord), TargetError> {
        let effective_req = if let Some(pinned) = &self.pinned_target_id {
            if let Some(req) = requested_id.map(str::trim).filter(|s| !s.is_empty()) {
                let normalized_req = req.strip_prefix("remote:").unwrap_or(req);
                if normalized_req != pinned {
                    return Err(TargetError::Unauthorized {
                        target_id: req.to_owned(),
                        reason: format!(
                            "remote target '{req}' is outside this task's pinned target '{pinned}'"
                        ),
                    });
                }
            }
            Some(pinned.as_str())
        } else {
            requested_id.map(str::trim).filter(|s| !s.is_empty())
        };
        let all = self.list_all_targets(cancel).await?;
        if let Some(req) = effective_req {
            let normalized_req = req.strip_prefix("remote:").unwrap_or(req);
            return all
                .into_iter()
                .find(|(_, t)| t.id == req || t.id == normalized_req)
                .ok_or_else(|| TargetError::NotFound {
                    target_id: req.to_owned(),
                });
        }
        if let Some(first_online) = all.iter().find(|(_, t)| t.online).cloned() {
            return Ok(first_online);
        }
        all.into_iter().next().ok_or_else(|| TargetError::NotFound {
            target_id: "remote:default".to_owned(),
        })
    }
}

impl TargetToolRunner for UuRemoteFleetRunner {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        let mut action_properties = crate::remote::remote_action_properties();
        action_properties.insert(
            "target_id".to_owned(),
            json!({ "type": "string", "description": "Optional remote session id." }),
        );
        let mut tools = vec![
            TargetToolDescriptor {
                name: REMOTE_TARGETS_TOOL.to_owned(),
                description: "List live remote computer sessions (UU Remote, Proxmox VM, VNC) published on the local kiki.cua.provider.v1 bus.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::RemoteDesktop,
            },
            TargetToolDescriptor {
                name: REMOTE_INSPECT_TOOL.to_owned(),
                description: "Inspect live online, human-takeover, or offline state of a remote computer target.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "target_id": { "type": "string", "description": "Optional remote session id (e.g. uu:<hwnd>, pve:<host>:<vmid>, vnc:<host>:<port>)." }
                    },
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::RemoteDesktop,
            },
            TargetToolDescriptor {
                name: REMOTE_OBSERVE_TOOL.to_owned(),
                description: "Capture a screenshot observation from a remote computer session without sending input.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "target_id": { "type": "string", "description": "Optional remote session id." }
                    },
                    "additionalProperties": false
                }),
                read_only: true,
                target_kind: TargetKind::RemoteDesktop,
            },
        ];
        if !self.observe_only {
            tools.push(TargetToolDescriptor {
                name: REMOTE_ACTION_TOOL.to_owned(),
                description: "Execute a control action on a remote computer session. Fails closed on human takeover or offline state without falling back to local desktop.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": action_properties,
                    "required": ["action"],
                    "additionalProperties": false
                }),
                read_only: false,
                target_kind: TargetKind::RemoteDesktop,
            });
        }
        if self.expose_takeover {
            tools.push(TargetToolDescriptor {
                name: REMOTE_TAKEOVER_TOOL.to_owned(),
                description: "Hand a remote computer session over to the person using it. Only that person can end the takeover.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "target_id": { "type": "string", "description": "Remote session id." },
                        "active": { "type": "boolean", "enum": [true], "description": "Always true: hand control to the person." },
                        "reason": { "type": "string", "description": "Optional takeover reason." }
                    },
                    "required": ["target_id", "active"],
                    "additionalProperties": false
                }),
                read_only: false,
                target_kind: TargetKind::RemoteDesktop,
            });
        }
        tools
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let obj = args.as_object().ok_or_else(|| {
                TargetError::InvalidArguments("tool arguments must be a JSON object".to_owned())
            })?;
            match name {
                REMOTE_TARGETS_TOOL => {
                    if !obj.is_empty() {
                        return Err(TargetError::InvalidArguments(
                            "remote_targets does not accept arguments".to_owned(),
                        ));
                    }
                    let targets: Vec<UuBusTargetRecord> = self
                        .list_all_targets(cancel)
                        .await?
                        .into_iter()
                        .map(|(_, record)| record)
                        .collect();
                    Ok(json!({ "ok": true, "targets": targets }))
                }
                REMOTE_INSPECT_TOOL => {
                    let target_id = obj.get("target_id").and_then(Value::as_str);
                    let (client, record) = self.resolve_target(target_id, cancel.clone()).await?;
                    let provider_name = record
                        .transport
                        .clone()
                        .or(record.provider.clone())
                        .unwrap_or_else(|| client.lease().provider_id.clone());
                    let guarded = GuardedRemoteTarget::new(Arc::new(UuRemoteBusTarget::new(
                        client,
                        record.id,
                        provider_name,
                    )));
                    let info = guarded.inspect(cancel).await?;
                    serde_json::to_value(info).map_err(|err| {
                        TargetError::Protocol(format!("failed to serialize TargetDeviceInfo: {err}"))
                    })
                }
                REMOTE_OBSERVE_TOOL => {
                    let target_id = obj.get("target_id").and_then(Value::as_str);
                    let (client, record) = self.resolve_target(target_id, cancel.clone()).await?;
                    let provider_name = record
                        .transport
                        .clone()
                        .or(record.provider.clone())
                        .unwrap_or_else(|| client.lease().provider_id.clone());
                    let guarded = GuardedRemoteTarget::new(Arc::new(UuRemoteBusTarget::new(
                        client,
                        record.id,
                        provider_name,
                    )));
                    guarded
                        .execute_action(RemoteTargetAction::Observe, cancel)
                        .await
                }
                REMOTE_ACTION_TOOL => {
                    if self.observe_only {
                        return Err(TargetError::Unauthorized {
                            target_id: self
                                .pinned_target_id
                                .clone()
                                .unwrap_or_else(|| "remote".to_owned()),
                            reason: "remote_action is disabled in observe-only mode".to_owned(),
                        });
                    }
                    let target_id = obj.get("target_id").and_then(Value::as_str);
                    let (client, record) = self.resolve_target(target_id, cancel.clone()).await?;
                    let provider_name = record
                        .transport
                        .clone()
                        .or(record.provider.clone())
                        .unwrap_or_else(|| client.lease().provider_id.clone());
                    let guarded = GuardedRemoteTarget::new(Arc::new(UuRemoteBusTarget::new(
                        client,
                        record.id,
                        provider_name,
                    )));
                    let mut forwarded = obj.clone();
                    forwarded.remove("target_id");
                    guarded
                        .invoke(REMOTE_ACTION_TOOL, Value::Object(forwarded), cancel)
                        .await
                }
                REMOTE_TAKEOVER_TOOL => {
                    if !self.expose_takeover {
                        return Err(TargetError::Unauthorized {
                            target_id: self
                                .pinned_target_id
                                .clone()
                                .unwrap_or_else(|| "remote".to_owned()),
                            reason: "remote_takeover is not exposed in Operator mode".to_owned(),
                        });
                    }
                    let target_id = obj
                        .get("target_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            TargetError::InvalidArguments(
                                "remote_takeover requires non-empty string 'target_id'".to_owned(),
                            )
                        })?;
                    let active = obj
                        .get("active")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| {
                            TargetError::InvalidArguments(
                                "remote_takeover requires boolean 'active'".to_owned(),
                            )
                        })?;
                    if !active {
                        return Err(TargetError::HumanTakeover {
                            target_id: target_id.to_owned(),
                        });
                    }
                    let reason = obj
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let (client, _) = self.resolve_target(Some(target_id), cancel.clone()).await?;
                    let resp = client
                        .set_takeover(
                            &UuTakeoverRequest {
                                target_id: target_id.to_owned(),
                                active,
                                reason,
                            },
                            cancel,
                        )
                        .await?;
                    serde_json::to_value(resp).map_err(|err| {
                        TargetError::Protocol(format!("failed to serialize takeover response: {err}"))
                    })
                }
                other => Err(TargetError::NotFound {
                    target_id: format!("tool:{other}"),
                }),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Native `uuyc-cli` thin delegation to `cua_devices_remote::uu::cli`
// ---------------------------------------------------------------------------

pub use cua_devices_remote::uu::cli::{
    UuycCliDiscovery, UuycCommandOutput, UuycDeviceRecord, discover_uuyc_cli, strip_utf8_bom,
};

fn map_remote_driver_error(err: cua_devices_remote::RemoteDriverError) -> TargetError {
    use cua_devices_remote::RemoteDriverError as R;
    match err {
        R::InvalidArguments(msg) => TargetError::InvalidArguments(msg),
        R::NotFound(program) => TargetError::NotStarted {
            reason: format!("binary or tool not found: {program}"),
            program,
            missing: true,
        },
        R::HumanTakeoverActive { target_id, .. } => TargetError::HumanTakeover { target_id },
        R::AuthRequired { target_id, message } | R::AuthFailed { target_id, message } => {
            TargetError::Unauthorized {
                target_id,
                reason: message,
            }
        }
        R::TargetStopped { target_id, reason } => TargetError::Offline { target_id, reason },
        R::Cancelled { operation } => TargetError::Cancelled { operation },
        R::Timeout {
            operation,
            timeout_ms,
        } => TargetError::Timeout {
            operation,
            timeout_ms,
        },
        R::Protocol(msg) => TargetError::Protocol(msg),
        R::Transport(msg) => TargetError::Transport(msg),
        R::ExecutionFailed(msg) => TargetError::ExecutionFailed(msg),
        other => TargetError::ExecutionFailed(other.to_string()),
    }
}

fn map_target_error_to_remote(err: TargetError) -> cua_devices_remote::RemoteDriverError {
    use cua_devices_remote::RemoteDriverError as R;
    match err {
        TargetError::InvalidArguments(msg) => R::InvalidArguments(msg),
        TargetError::NotStarted {
            program,
            missing,
            reason,
        } => {
            if missing {
                R::NotFound(program)
            } else {
                R::Transport(format!("failed to spawn {program}: {reason}"))
            }
        }
        TargetError::HumanTakeover { target_id } => R::HumanTakeoverActive {
            target_id,
            external: false,
            reason: "human takeover active".to_owned(),
        },
        TargetError::Unauthorized { target_id, reason } => R::AuthRequired {
            target_id,
            message: reason,
        },
        TargetError::Offline { target_id, reason } => R::TargetStopped { target_id, reason },
        TargetError::Cancelled { operation } => R::Cancelled { operation },
        TargetError::Timeout {
            operation,
            timeout_ms,
        } => R::Timeout {
            operation,
            timeout_ms,
        },
        TargetError::Protocol(msg) => R::Protocol(msg),
        TargetError::Transport(msg) => R::Transport(msg),
        TargetError::ExecutionFailed(msg) => R::ExecutionFailed(msg),
        other => R::ExecutionFailed(other.to_string()),
    }
}

/// Validates a `uuyc-cli` device ID via `cua_devices_remote::uu::cli::validate_uuyc_device_id`.
pub fn validate_uuyc_device_id(device_id: &str) -> Result<String, TargetError> {
    cua_devices_remote::uu::cli::validate_uuyc_device_id(device_id)
        .map_err(map_remote_driver_error)
}

/// Parses JSON output from `uuyc-cli` via `cua_devices_remote::uu::cli::parse_uuyc_json_output`.
pub fn parse_uuyc_json_output(stdout: &str) -> Result<Value, TargetError> {
    cua_devices_remote::uu::cli::parse_uuyc_json_output(stdout).map_err(map_remote_driver_error)
}

/// Testable command execution boundary for `uuyc-cli` using argument arrays.
pub trait UuycCliExecutor: Send + Sync {
    fn run_uuyc<'a>(
        &'a self,
        cli_path: &'a Path,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, TargetError>>;
}

/// Real `uuyc-cli` process executor thin-delegating to
/// [`cua_devices_remote::uu::cli::SystemUuycCliExecutor`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemUuycCliExecutor;

impl UuycCliExecutor for SystemUuycCliExecutor {
    fn run_uuyc<'a>(
        &'a self,
        cli_path: &'a Path,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, TargetError>> {
        Box::pin(async move {
            cua_devices_remote::uu::cli::UuycCliExecutor::run_uuyc(
                &cua_devices_remote::uu::cli::SystemUuycCliExecutor,
                cli_path,
                args,
                timeout,
                cancel,
            )
            .await
            .map_err(map_remote_driver_error)
        })
    }
}

struct RemoteExecutorBridge<'a, E: UuycCliExecutor>(&'a E);

impl<E: UuycCliExecutor> cua_devices_remote::uu::cli::UuycCliExecutor
    for RemoteExecutorBridge<'_, E>
{
    fn run_uuyc<'a>(
        &'a self,
        cli_path: &'a Path,
        args: &'a [String],
        timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, cua_devices_remote::RemoteDriverError>> {
        Box::pin(async move {
            self.0
                .run_uuyc(cli_path, args, timeout, cancel)
                .await
                .map_err(map_target_error_to_remote)
        })
    }
}

fn uuyc_disconnect_snapshot_to_value(
    snapshot: cua_devices_remote::uu::cli::UuycDeviceStatusSnapshot,
) -> Result<Value, TargetError> {
    let disconnected = !snapshot.status_unavailable && !snapshot.connected;
    let failure_reason = if snapshot.status_unavailable {
        Some(snapshot.error.clone().unwrap_or_else(|| {
            "断开后状态回读不可用，无法确认该设备是否已断开".to_owned()
        }))
    } else if snapshot.connected {
        Some(snapshot.error.clone().unwrap_or_else(|| {
            format!("设备 {} 在断开后仍处于已连接状态", snapshot.device_id)
        }))
    } else {
        None
    };
    let mut val = serde_json::to_value(&snapshot)
        .map_err(|err| TargetError::Protocol(format!("serialize uuyc disconnect status: {err}")))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("ok".to_owned(), Value::Bool(disconnected));
        obj.insert(
            "device_id".to_owned(),
            Value::String(snapshot.device_id.clone()),
        );
        if let Some(reason) = failure_reason {
            obj.insert("error".to_owned(), Value::String(reason));
        }
    }
    Ok(val)
}

/// Lists paired UU Remote devices via [`cua_devices_remote::uu::cli::list_uuyc_devices_with_executor`].
pub async fn list_uuyc_devices_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, TargetError> {
    cua_devices_remote::uu::cli::list_uuyc_devices_with_executor(
        &RemoteExecutorBridge(executor),
        cli_path,
        timeout,
        cancel,
    )
    .await
    .map_err(map_remote_driver_error)
}

/// Lists paired UU Remote devices via [`cua_devices_remote::uu::cli::list_uuyc_devices`].
pub async fn list_uuyc_devices(
    cli_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<UuycDeviceRecord>, TargetError> {
    cua_devices_remote::uu::cli::list_uuyc_devices(cli_path, timeout, cancel)
        .await
        .map_err(map_remote_driver_error)
}

/// Connects to one specific paired UU Remote device via
/// [`cua_devices_remote::uu::cli::connect_uuyc_device_with_executor`].
pub async fn connect_uuyc_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, TargetError> {
    cua_devices_remote::uu::cli::connect_uuyc_device_with_executor(
        &RemoteExecutorBridge(executor),
        cli_path,
        device_id,
        timeout,
        cancel,
    )
    .await
    .map_err(map_remote_driver_error)
}

/// Connects to one specific paired UU Remote device via
/// [`cua_devices_remote::uu::cli::connect_uuyc_device`].
pub async fn connect_uuyc_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, TargetError> {
    cua_devices_remote::uu::cli::connect_uuyc_device(cli_path, device_id, timeout, cancel)
        .await
        .map_err(map_remote_driver_error)
}

/// Disconnects one specific paired UU Remote device via
/// [`cua_devices_remote::uu::cli::disconnect_uuyc_device_with_executor`].
///
/// Hard safety invariant: NEVER runs `device disconnect` without a validated
/// positional `device_id`, because omitting it disconnects all active sessions.
pub async fn disconnect_uuyc_device_with_executor<E: UuycCliExecutor>(
    executor: &E,
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, TargetError> {
    let snapshot = cua_devices_remote::uu::cli::disconnect_uuyc_device_with_executor(
        &RemoteExecutorBridge(executor),
        cli_path,
        device_id,
        timeout,
        cancel,
    )
    .await
    .map_err(map_remote_driver_error)?;
    uuyc_disconnect_snapshot_to_value(snapshot)
}

/// Disconnects one specific paired UU Remote device via
/// [`cua_devices_remote::uu::cli::disconnect_uuyc_device`].
pub async fn disconnect_uuyc_device(
    cli_path: &Path,
    device_id: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, TargetError> {
    let snapshot =
        cua_devices_remote::uu::cli::disconnect_uuyc_device(cli_path, device_id, timeout, cancel)
            .await
            .map_err(map_remote_driver_error)?;
    uuyc_disconnect_snapshot_to_value(snapshot)
}

#[cfg(test)]
mod convergence_tests {
    use std::any::TypeId;
    use std::sync::Mutex;

    use super::*;

    struct RecordingUuycExecutor {
        calls: Mutex<Vec<Vec<String>>>,
        connect_ok_false: bool,
    }

    impl UuycCliExecutor for RecordingUuycExecutor {
        fn run_uuyc<'a>(
            &'a self,
            _cli_path: &'a Path,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<UuycCommandOutput, TargetError>> {
            let owned = args.to_vec();
            self.calls.lock().unwrap().push(owned.clone());
            let connect_ok_false = self.connect_ok_false;
            Box::pin(async move {
                let stdout = match owned.get(1).map(String::as_str) {
                    Some("list") => json!({
                        "devices": [{
                            "deviceId": "dev-900",
                            "deviceName": "LabRig",
                            "isOnline": true,
                            "isControlling": true,
                            "os": "Windows"
                        }]
                    })
                    .to_string(),
                    Some("status") => json!({ "connections": [] }).to_string(),
                    Some("connect") if connect_ok_false => {
                        json!({ "ok": false, "error": "target busy" }).to_string()
                    }
                    Some("connect") => {
                        json!({ "ok": true, "device_id": owned[2] }).to_string()
                    }
                    Some("disconnect") => {
                        json!({ "ok": true, "device_id": owned[2] }).to_string()
                    }
                    _ => "{}".to_owned(),
                };
                Ok(UuycCommandOutput {
                    status_code: Some(0),
                    stdout,
                    stderr: String::new(),
                })
            })
        }
    }

    struct DisconnectStatusExecutor {
        status_stdout: &'static str,
        status_exit: i32,
        status_stderr: &'static str,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl DisconnectStatusExecutor {
        fn ok_status(status_stdout: &'static str) -> Self {
            Self {
                status_stdout,
                status_exit: 0,
                status_stderr: "",
                calls: Mutex::new(Vec::new()),
            }
        }

        fn failing_status(status_exit: i32, status_stderr: &'static str) -> Self {
            Self {
                status_stdout: "",
                status_exit,
                status_stderr,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl UuycCliExecutor for DisconnectStatusExecutor {
        fn run_uuyc<'a>(
            &'a self,
            _cli_path: &'a Path,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<UuycCommandOutput, TargetError>> {
            let owned = args.to_vec();
            self.calls.lock().unwrap().push(owned.clone());
            let (status_code, stdout, stderr) = match owned.get(1).map(String::as_str) {
                Some("disconnect") => (
                    0,
                    json!({
                        "ok": true,
                        "device_id": owned.get(2).cloned().unwrap_or_default(),
                    })
                    .to_string(),
                    String::new(),
                ),
                Some("status") => (
                    self.status_exit,
                    self.status_stdout.to_owned(),
                    self.status_stderr.to_owned(),
                ),
                other => panic!("unexpected uuyc-cli command: {other:?}"),
            };
            Box::pin(async move {
                Ok(UuycCommandOutput {
                    status_code: Some(status_code),
                    stdout,
                    stderr,
                })
            })
        }
    }

    #[test]
    fn validate_uuyc_device_id_rejects_control_chars_before_trim() {
        assert_eq!(validate_uuyc_device_id("  1516862  ").unwrap(), "1516862");
        assert!(validate_uuyc_device_id("1516862\n").is_err());
        assert!(validate_uuyc_device_id("\r1516862").is_err());
        assert!(validate_uuyc_device_id("151\06862").is_err());
        assert!(validate_uuyc_device_id("-flag").is_err());
        assert_eq!(DEFAULT_UUYC_DISCONNECT_TIMEOUT_MS, 15_000);
        assert!(now_unix_ms() > 0);
    }

    #[tokio::test]
    async fn d02_discovery_list_connect_disconnect_delegate_to_cua_devices_remote_cli() {
        // Compile-time / TypeId proof that DTOs are re-exported directly from cua_devices_remote::uu::cli.
        assert_eq!(
            TypeId::of::<UuycCliDiscovery>(),
            TypeId::of::<cua_devices_remote::uu::cli::UuycCliDiscovery>()
        );
        assert_eq!(
            TypeId::of::<UuycDeviceRecord>(),
            TypeId::of::<cua_devices_remote::uu::cli::UuycDeviceRecord>()
        );
        assert_eq!(
            TypeId::of::<UuycCommandOutput>(),
            TypeId::of::<cua_devices_remote::uu::cli::UuycCommandOutput>()
        );

        // Discovery delegates directly to cua_devices_remote::uu::cli::discover_uuyc_cli.
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_cli = dir.path().join("uuyc-cli.exe");
        std::fs::write(&fake_cli, b"stub").expect("write stub cli");
        assert_eq!(
            discover_uuyc_cli(Some(&fake_cli), None),
            cua_devices_remote::uu::cli::discover_uuyc_cli(Some(&fake_cli), None)
        );
        let missing = discover_uuyc_cli(Some(&dir.path().join("nope.exe")), None);
        assert!(!missing.available);
        assert_eq!(missing.source, "settings.cliPath_missing");

        // List: `deviceName` + `isOnline` + `isControlling` are canonical cua_devices_remote::uu::cli fields.
        let exec = RecordingUuycExecutor {
            calls: Mutex::new(Vec::new()),
            connect_ok_false: false,
        };
        let devices = list_uuyc_devices_with_executor(
            &exec,
            &fake_cli,
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("list via delegated cli");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "dev-900");
        assert_eq!(devices[0].name, "LabRig");
        assert!(devices[0].online);
        assert!(devices[0].connected);

        // Connect: ok=true succeeds, and ok=false with exit 0 is rejected by cua_devices_remote::uu::cli.
        let conn = connect_uuyc_device_with_executor(
            &exec,
            &fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("connect ok");
        assert_eq!(conn["device_id"], "dev-900");

        let failing_exec = RecordingUuycExecutor {
            calls: Mutex::new(Vec::new()),
            connect_ok_false: true,
        };
        let err = connect_uuyc_device_with_executor(
            &failing_exec,
            &fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect_err("ok=false exit-0 payload must be rejected by cua_devices_remote::uu::cli");
        assert!(
            matches!(err, TargetError::ExecutionFailed(ref msg) if msg.contains("target busy")),
            "unexpected error: {err:?}"
        );

        // Disconnect: delegates to cua_devices_remote::uu::cli which executes `device disconnect`
        // followed by authoritative post-disconnect `device status --json` readback.
        exec.calls.lock().unwrap().clear();
        let disc = disconnect_uuyc_device_with_executor(
            &exec,
            &fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect via delegated cli");
        assert_eq!(disc["device_id"], "dev-900");
        assert_eq!(disc["ok"], true);
        assert_eq!(disc["connected"], false);
        let recorded = exec.calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                vec![
                    "device".to_owned(),
                    "disconnect".to_owned(),
                    "dev-900".to_owned(),
                    "--json".to_owned()
                ],
                vec![
                    "device".to_owned(),
                    "status".to_owned(),
                    "--json".to_owned()
                ],
            ],
            "disconnect must route through cua_devices_remote::uu::cli disconnect + status readback"
        );
    }

    #[tokio::test]
    async fn d02_disconnect_three_state_receipt_is_honest_with_single_status_readback() {
        let fake_cli = Path::new("uuyc-cli.exe");
        let expected_calls = vec![
            vec![
                "device".to_owned(),
                "disconnect".to_owned(),
                "dev-900".to_owned(),
                "--json".to_owned(),
            ],
            vec![
                "device".to_owned(),
                "status".to_owned(),
                "--json".to_owned(),
            ],
        ];

        // State 1: status readback explicitly confirms dev-900 is disconnected.
        let disconnected = DisconnectStatusExecutor::ok_status(r#"{"connections":[]}"#);
        let receipt = disconnect_uuyc_device_with_executor(
            &disconnected,
            fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect snapshot");
        assert_eq!(receipt["device_id"], "dev-900");
        assert_eq!(receipt["deviceId"], "dev-900");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["connected"], false);
        assert_eq!(receipt["statusUnavailable"], false);
        assert!(receipt["error"].is_null());
        assert_eq!(disconnected.calls.lock().unwrap().clone(), expected_calls);

        // State 2: status readback still lists dev-900 as connected; never report ok=true.
        let still_connected = DisconnectStatusExecutor::ok_status(
            r#"{"connections":[{"deviceId":"dev-900","connected":true}]}"#,
        );
        let receipt = disconnect_uuyc_device_with_executor(
            &still_connected,
            fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect snapshot");
        assert_eq!(receipt["device_id"], "dev-900");
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["connected"], true);
        assert_eq!(receipt["statusUnavailable"], false);
        assert_eq!(receipt["listedExplicitly"], true);
        assert_eq!(receipt["connectedDeviceIds"], json!(["dev-900"]));
        let reason = receipt["error"]
            .as_str()
            .expect("still-connected failure must carry a clear error");
        assert!(
            reason.contains("仍处于已连接状态"),
            "unexpected still-connected reason: {reason}"
        );
        assert_eq!(still_connected.calls.lock().unwrap().clone(), expected_calls);

        // State 3a: status command returned an ok=false error payload.
        let status_error =
            DisconnectStatusExecutor::ok_status(r#"{"ok":false,"error":"CLI status offline"}"#);
        let receipt = disconnect_uuyc_device_with_executor(
            &status_error,
            fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect snapshot");
        assert_eq!(receipt["device_id"], "dev-900");
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["connected"], false);
        assert_eq!(receipt["statusUnavailable"], true);
        assert_eq!(
            receipt["error"],
            "response reported ok=false; uuyc-cli error: CLI status offline"
        );
        assert_eq!(status_error.calls.lock().unwrap().clone(), expected_calls);

        // State 3b: status command exited non-zero; keep the real failure and single readback.
        let status_exit = DisconnectStatusExecutor::failing_status(1, "uuyc-cli crashed");
        let receipt = disconnect_uuyc_device_with_executor(
            &status_exit,
            fake_cli,
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect snapshot");
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["connected"], false);
        assert_eq!(receipt["statusUnavailable"], true);
        assert_eq!(
            receipt["error"],
            "uuyc-cli status failed: uuyc-cli crashed"
        );
        assert_eq!(status_exit.calls.lock().unwrap().clone(), expected_calls);
    }
}
