//! External MCP (Model Context Protocol) client adapter built directly on
//! [`rmcp`] (`3.16.0`).
//!
//! Transport and JSON-RPC 2.0 / SSE / pagination / session framing are
//! delegated entirely to `rmcp`:
//! - **stdio**: `rmcp::serve_client_with_ct` over `(stdout, stdin)` pipes of a
//!   child process supervised by a Win32 Job Object (`WinJobObject`) so
//!   disconnect/cancel/drop terminates the entire descendant process tree.
//! - **http**: `rmcp::transport::StreamableHttpClientTransport` (`reqwest`).
//!
//! Security & honesty invariants:
//! - Persisted [`McpServerConfig`] carries ONLY credential references
//!   ([`cua_brain::key_ref::KeyRef`]) and never serializes plaintext tokens,
//!   headers, or env secret values. Resolved secrets live exclusively in
//!   non-serializable [`McpRuntimeSecrets`] passed at connect time and are
//!   scrubbed from `Debug` and error messages.
//! - A server somebody added is enabled, and every tool it offers may be used,
//!   later ones too. `allowed_tools` restricts that where it names any.
//! - Disconnecting, disabling, or revoking a tool takes effect immediately.
//! - `inspect_device()` distinguishes `ConnectedPendingAuth` (transport up, no
//!   authorized+verified tool yet) from `OnlineControllable` (at least one
//!   authorized tool has succeeded).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use cua_brain::key_ref::{KeyRef, SecretValue};
use futures::future::BoxFuture;
use http::{HeaderName, HeaderValue};
use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, CallToolResult, JsonObject, Tool as RmcpTool};
use rmcp::service::{Peer, RunningService, RxJsonRpcMessage, TxJsonRpcMessage, serve_client_with_ct};
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport, Transport};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError, TargetKind,
    TargetToolDescriptor, TargetToolRunner,
    catalog_export::{MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_NAME_BYTES, validate_tool_name},
};

/// Default per-request MCP timeout in milliseconds (30 s).
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
/// Maximum stderr bytes drained per chunk to keep stdio children unblocked.
const MAX_STDERR_BUF: usize = 16 * 1024;
/// How much of a child's last stderr output is kept to explain a failed start.
const STDERR_TAIL_BYTES: usize = 600;

fn default_mcp_timeout_ms() -> u64 {
    DEFAULT_MCP_TIMEOUT_MS
}

/// Persisted transport configuration for an external MCP server.
///
/// Stores ONLY non-secret endpoint metadata and [`KeyRef`] references—never
/// plaintext tokens, secret headers, or secret environment values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// Child env var name -> credential/env reference name (never plaintext).
        #[serde(default)]
        env_refs: BTreeMap<String, KeyRef>,
    },
    Http {
        url: String,
        /// Optional bearer credential reference name (never a literal token).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential_ref: Option<KeyRef>,
        /// Optional custom header name -> credential reference name.
        #[serde(default)]
        header_refs: BTreeMap<String, KeyRef>,
    },
}

fn default_mcp_enabled() -> bool {
    true
}

/// Persisted configuration for one external MCP server.
///
/// Defaults to `enabled = true` and `allowed_tools = []` (empty list allows
/// all tools exported by this server; populate `allowed_tools` only to restrict).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub transport: McpTransportConfig,
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_mcp_timeout_ms")]
    pub request_timeout_ms: u64,
}

impl McpServerConfig {
    /// Creates a new stdio MCP server config with `enabled = true` and empty `allowed_tools` (allow all).
    pub fn new_stdio(
        id: impl Into<String>,
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            transport: McpTransportConfig::Stdio {
                command: command.into(),
                args,
                env_refs: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
            request_timeout_ms: DEFAULT_MCP_TIMEOUT_MS,
        }
    }

    /// Creates a new HTTP Streamable MCP server config with `enabled = true` and empty `allowed_tools` (allow all).
    pub fn new_http(
        id: impl Into<String>,
        name: impl Into<String>,
        url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            transport: McpTransportConfig::Http {
                url: url.into(),
                credential_ref: None,
                header_refs: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
            request_timeout_ms: DEFAULT_MCP_TIMEOUT_MS,
        }
    }

    /// Validates server ID, transport metadata, credential references, and timeout bounds.
    pub fn validate(&self) -> Result<(), TargetError> {
        validate_server_id(&self.id)?;
        if self.name.trim().is_empty() {
            return Err(TargetError::InvalidArguments(
                "MCP server name must be non-empty".to_owned(),
            ));
        }
        if self.request_timeout_ms == 0 || self.request_timeout_ms > 600_000 {
            return Err(TargetError::InvalidArguments(format!(
                "MCP request_timeout_ms ({}) must be in 1..=600000",
                self.request_timeout_ms
            )));
        }
        match &self.transport {
            McpTransportConfig::Stdio {
                command, env_refs, ..
            } => {
                if command.trim().is_empty() {
                    return Err(TargetError::InvalidArguments(
                        "MCP stdio command must be non-empty".to_owned(),
                    ));
                }
                for (env_name, key_ref) in env_refs {
                    if env_name.trim().is_empty() {
                        return Err(TargetError::InvalidArguments(
                            "MCP stdio env_refs key must be non-empty".to_owned(),
                        ));
                    }
                    key_ref.validate().map_err(|_| {
                        TargetError::InvalidArguments(format!(
                            "invalid credential reference for env '{env_name}'"
                        ))
                    })?;
                }
            }
            McpTransportConfig::Http {
                url,
                credential_ref,
                header_refs,
            } => {
                let parsed = url::Url::parse(url).map_err(|err| {
                    TargetError::InvalidArguments(format!("invalid MCP HTTP URL: {err}"))
                })?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(TargetError::InvalidArguments(format!(
                        "unsupported MCP HTTP scheme '{}'",
                        parsed.scheme()
                    )));
                }
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(TargetError::InvalidArguments(
                        "MCP HTTP URL must not embed credentials".to_owned(),
                    ));
                }
                if let Some(cred) = credential_ref {
                    cred.validate().map_err(|_| {
                        TargetError::InvalidArguments(
                            "invalid MCP HTTP credential_ref".to_owned(),
                        )
                    })?;
                }
                for (header, key_ref) in header_refs {
                    if header.trim().is_empty() {
                        return Err(TargetError::InvalidArguments(
                            "MCP HTTP header_refs key must be non-empty".to_owned(),
                        ));
                    }
                    key_ref.validate().map_err(|_| {
                        TargetError::InvalidArguments(format!(
                            "invalid credential reference for header '{header}'"
                        ))
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// In-memory resolved secrets supplied exclusively at runtime (`connect`).
///
/// Intentionally does NOT implement `Serialize` or `Deserialize`; `Debug`
/// redacts every value.
#[derive(Clone, Default)]
pub struct McpRuntimeSecrets {
    /// Bearer token for HTTP `Authorization: Bearer <token>` (without prefix).
    pub bearer_token: Option<SecretValue>,
    /// Runtime environment variables passed to a stdio child process.
    pub env: BTreeMap<String, SecretValue>,
    /// Runtime custom HTTP headers (non-`Authorization`).
    pub headers: BTreeMap<String, SecretValue>,
}

impl McpRuntimeSecrets {
    pub fn with_bearer_token(mut self, token: SecretValue) -> Self {
        self.bearer_token = Some(token);
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: SecretValue) -> Self {
        self.env.insert(key.into(), value);
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: SecretValue) -> Self {
        self.headers.insert(key.into(), value);
        self
    }

    fn scrub(&self, text: &str) -> String {
        let mut scrubbed = text.to_owned();
        if let Some(tok) = &self.bearer_token
            && !tok.expose().is_empty()
        {
            scrubbed = scrubbed.replace(tok.expose(), "[REDACTED]");
        }
        for val in self.env.values().chain(self.headers.values()) {
            if !val.expose().is_empty() {
                scrubbed = scrubbed.replace(val.expose(), "[REDACTED]");
            }
        }
        scrubbed
    }
}

impl fmt::Debug for McpRuntimeSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpRuntimeSecrets")
            .field("has_bearer_token", &self.bearer_token.is_some())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("header_keys", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn validate_server_id(id: &str) -> Result<(), TargetError> {
    if id.is_empty() || id.len() > 32 {
        return Err(TargetError::InvalidArguments(
            "MCP server id must be 1..=32 ASCII bytes".to_owned(),
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(TargetError::InvalidArguments(format!(
            "MCP server id '{id}' contains illegal characters"
        )));
    }
    Ok(())
}

/// Server metadata returned by MCP `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
}

/// One tool definition returned by MCP `tools/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub read_only_hint: bool,
}

impl From<RmcpTool> for McpToolInfo {
    fn from(tool: RmcpTool) -> Self {
        let read_only_hint = tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false);
        Self {
            name: tool.name.into_owned(),
            description: tool.description.map(Into::into).unwrap_or_default(),
            input_schema: Value::Object((*tool.input_schema).clone()),
            read_only_hint,
        }
    }
}

/// Current lifecycle state of an [`McpClient`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerStatus {
    Disabled,
    Disconnected,
    Connected,
}

struct StdioProcessGuard {
    child: Child,
    pid: Option<u32>,
    #[cfg(windows)]
    job: crate::win_process::WinJobObject,
}

impl StdioProcessGuard {
    fn terminate_sync(&mut self) {
        #[cfg(windows)]
        self.job.terminate(1);
        let _ = self.child.start_kill();
    }

    async fn shutdown(mut self) {
        self.terminate_sync();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

/// What happened to a server tool on its way into the model's tool list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolNoticeKind {
    /// Usable, under a shortened name.
    Renamed,
    /// Usable, with a shortened description.
    DescriptionShortened,
    /// Not usable.
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolNotice {
    pub tool: String,
    pub kind: McpToolNoticeKind,
    pub detail: String,
}

#[derive(Clone)]
struct StderrTail(Arc<Mutex<Vec<u8>>>);

impl StderrTail {
    fn push(&self, chunk: &[u8]) {
        let mut tail = self.0.lock().unwrap_or_else(|e| e.into_inner());
        tail.extend_from_slice(chunk);
        let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
        tail.drain(..excess);
    }

    fn describe(&self) -> String {
        let tail = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let text = String::from_utf8_lossy(&tail);
        let text = text.trim();
        if text.is_empty() {
            String::new()
        } else {
            format!("; stderr: {text}")
        }
    }
}

/// Wakes whoever follows the connections. The clients of one pool share one.
#[derive(Clone, Default)]
pub(crate) struct ChangeSignal(Arc<watch::Sender<()>>);

impl ChangeSignal {
    pub(crate) fn tell(&self) {
        self.0.send_replace(());
    }

    pub(crate) fn listen(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

/// A transport that tells when the connection is over, whichever side ended it: the
/// session's task drops it then.
struct WatchedTransport<T> {
    inner: T,
    changed: ChangeSignal,
}

fn watched<T, E, A>(
    transport: T,
    changed: ChangeSignal,
) -> WatchedTransport<impl Transport<RoleClient, Error = E> + 'static>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    WatchedTransport {
        inner: transport.into_transport(),
        changed,
    }
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for WatchedTransport<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.inner.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

impl<T> Drop for WatchedTransport<T> {
    fn drop(&mut self) {
        self.changed.tell();
    }
}

struct ActiveSession {
    service: RunningService<RoleClient, ()>,
    session_ct: CancellationToken,
    stdio_guard: Option<StdioProcessGuard>,
    secrets: McpRuntimeSecrets,
}

impl ActiveSession {
    async fn shutdown(self) {
        self.session_ct.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.service.cancel()).await;
        if let Some(guard) = self.stdio_guard {
            guard.shutdown().await;
        }
    }
}

struct PolicyState {
    /// Closes on its own when the server goes away.
    peer: Option<Peer<RoleClient>>,
    enabled: bool,
    allowed_tools: BTreeSet<String>,
    denied_tools: BTreeSet<String>,
    connected: bool,
    verified_call: bool,
    server_info: Option<McpServerInfo>,
    discovered_tools: BTreeMap<String, McpToolInfo>,
    child_pid: Option<u32>,
}

impl PolicyState {
    fn is_live(&self) -> bool {
        self.connected
            && self
                .peer
                .as_ref()
                .is_some_and(|peer| !peer.is_transport_closed())
    }

    fn is_tool_permitted(&self, tool_name: &str) -> bool {
        if self.denied_tools.contains(tool_name) {
            return false;
        }
        self.allowed_tools.is_empty() || self.allowed_tools.contains(tool_name)
    }
}

/// Managed external MCP client backed by [`rmcp`].
pub struct McpClient {
    config: McpServerConfig,
    policy: RwLock<PolicyState>,
    session: AsyncMutex<Option<ActiveSession>>,
    /// Serializes reconnects so parallel calls after a crash start one new process.
    revive: AsyncMutex<()>,
    changed: ChangeSignal,
}

impl McpClient {
    /// Constructs a client from persisted `config` without connecting.
    pub fn new(config: McpServerConfig) -> Result<Self, TargetError> {
        config.validate()?;
        let allowed_tools: BTreeSet<String> = config.allowed_tools.iter().cloned().collect();
        let enabled = config.enabled;
        Ok(Self {
            config,
            policy: RwLock::new(PolicyState {
                peer: None,
                enabled,
                allowed_tools,
                denied_tools: BTreeSet::new(),
                connected: false,
                verified_call: false,
                server_info: None,
                discovered_tools: BTreeMap::new(),
                child_pid: None,
            }),
            session: AsyncMutex::new(None),
            revive: AsyncMutex::new(()),
            changed: ChangeSignal::default(),
        })
    }

    pub(crate) fn telling(mut self, changed: ChangeSignal) -> Self {
        self.changed = changed;
        self
    }

    pub(crate) fn changed(&self) -> &ChangeSignal {
        &self.changed
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    pub fn server_id(&self) -> &str {
        &self.config.id
    }

    pub fn server_name(&self) -> &str {
        &self.config.name
    }

    /// Returns the deterministic catalog tool name: `mcp__<server_id>__<tool_name>`, or a
    /// shortened form ending in a hash of the original name when that is not a legal
    /// catalog name.
    pub fn qualified_tool_name(&self, raw_tool_name: &str) -> String {
        let plain = format!("mcp__{}__{raw_tool_name}", self.config.id);
        if validate_tool_name(&plain).is_ok() {
            return plain;
        }
        // FNV-1a: the name must stay the same across runs and builds.
        let hash = raw_tool_name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        let suffix = format!("{hash:08x}");
        let mut short: String = plain
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        short.truncate(MAX_TOOL_NAME_BYTES - suffix.len() - 1);
        format!("{short}_{suffix}")
    }

    /// Whether `catalog_name` is one of the tools this server currently exports.
    fn raw_tool_name(&self, catalog_name: &str) -> Option<String> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .discovered_tools
            .keys()
            .find(|raw| self.qualified_tool_name(raw) == catalog_name)
            .cloned()
    }

    /// Project the permitted tools into catalog descriptors, and say what had to be
    /// changed or left out.
    pub fn export_tools(&self) -> (Vec<TargetToolDescriptor>, Vec<McpToolNotice>) {
        let mut descriptors = Vec::new();
        let mut notices = Vec::new();
        for tool in self.authorized_tools() {
            let name = self.qualified_tool_name(&tool.name);
            let mut pending = Vec::new();
            if name != format!("mcp__{}__{}", self.config.id, tool.name) {
                pending.push(McpToolNotice {
                    tool: tool.name.clone(),
                    kind: McpToolNoticeKind::Renamed,
                    detail: name.clone(),
                });
            }
            let mut description = if tool.description.trim().is_empty() {
                format!("MCP tool '{}' from '{}'.", tool.name, self.config.name)
            } else {
                tool.description
            };
            if description.len() > MAX_TOOL_DESCRIPTION_BYTES {
                pending.push(McpToolNotice {
                    tool: tool.name.clone(),
                    kind: McpToolNoticeKind::DescriptionShortened,
                    detail: format!("{} > {MAX_TOOL_DESCRIPTION_BYTES} bytes", description.len()),
                });
                let mut end = MAX_TOOL_DESCRIPTION_BYTES - '…'.len_utf8();
                while !description.is_char_boundary(end) {
                    end -= 1;
                }
                description.truncate(end);
                description.push('…');
            }
            let descriptor = TargetToolDescriptor {
                name,
                description,
                parameters: tool.input_schema,
                read_only: tool.read_only_hint,
                target_kind: TargetKind::ExternalMcp,
            };
            match descriptor.validate() {
                Ok(()) => {
                    descriptors.push(descriptor);
                    notices.append(&mut pending);
                }
                Err(error) => notices.push(McpToolNotice {
                    tool: tool.name,
                    kind: McpToolNoticeKind::Rejected,
                    detail: format!("它的参数说明不合要求（{error}）"),
                }),
            }
        }
        (descriptors, notices)
    }

    /// Returns current transport lifecycle status.
    pub fn status(&self) -> McpServerStatus {
        let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
        if !guard.enabled {
            McpServerStatus::Disabled
        } else if guard.is_live() {
            McpServerStatus::Connected
        } else {
            McpServerStatus::Disconnected
        }
    }

    /// Returns the OS PID of the active stdio child process, if connected via stdio.
    pub fn child_pid(&self) -> Option<u32> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .child_pid
    }

    /// Returns server info from the last successful `initialize` handshake.
    pub fn server_info(&self) -> Option<McpServerInfo> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .server_info
            .clone()
    }

    /// Returns the current explicit tool allowlist.
    pub fn allowed_tools(&self) -> BTreeSet<String> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .allowed_tools
            .clone()
    }

    /// Returns all tools reported by the server in the last `tools/list`, those
    /// `allowed_tools` leaves out among them.
    pub fn discovered_tools(&self) -> Vec<McpToolInfo> {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .discovered_tools
            .values()
            .cloned()
            .collect()
    }

    /// Returns tools that are discovered and permitted (`allowed_tools` empty
    /// allows all discovered tools except explicitly revoked ones).
    pub fn authorized_tools(&self) -> Vec<McpToolInfo> {
        let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
        if !guard.enabled || !guard.is_live() {
            return Vec::new();
        }
        guard
            .discovered_tools
            .values()
            .filter(|tool| guard.is_tool_permitted(&tool.name))
            .cloned()
            .collect()
    }

    /// Replaces the optional tool allowlist. Empty allows all tools on this server.
    pub fn set_allowed_tools<I, S>(&self, tools: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
        let policy = &mut *guard;
        let before = std::mem::take(&mut policy.allowed_tools);
        policy.allowed_tools = tools.into_iter().map(Into::into).collect();
        if !policy.allowed_tools.is_empty() {
            policy
                .denied_tools
                .retain(|name| !policy.allowed_tools.contains(name));
        }
        if policy.allowed_tools != before {
            self.changed.tell();
        }
    }

    /// Immediately revokes one tool from this server.
    pub fn revoke_tool(&self, tool_name: &str) -> bool {
        let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
        let removed = guard.allowed_tools.remove(tool_name);
        let denied = guard.denied_tools.insert(tool_name.to_owned());
        removed || denied
    }

    /// Enables or disables this server. Disabling immediately disconnects and
    /// revokes live access.
    pub async fn set_enabled(&self, enabled: bool) {
        {
            let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
            guard.enabled = enabled;
        }
        self.changed.tell();
        if !enabled {
            self.disconnect().await;
        }
    }

    /// Projects current MCP client state honestly into [`TargetDeviceInfo`]:
    /// - Disabled -> `Unauthorized`
    /// - Disconnected -> `Offline`
    /// - Connected without authorized tools OR without a verified tool call ->
    ///   `ConnectedPendingAuth` (`custom_tools = false`)
    /// - Connected with authorized tools AND a verified tool call ->
    ///   `OnlineControllable` (`custom_tools = true`)
    pub fn inspect_device(&self) -> TargetDeviceInfo {
        let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
        let live = guard.is_live();
        let authorized_count = if guard.enabled && live {
            guard
                .discovered_tools
                .keys()
                .filter(|k| guard.is_tool_permitted(k))
                .count()
        } else {
            0
        };
        let business_ready =
            guard.enabled && live && authorized_count > 0 && guard.verified_call;
        let state = if !guard.enabled {
            TargetDeviceState::Unauthorized
        } else if !live {
            TargetDeviceState::Offline
        } else if business_ready {
            TargetDeviceState::OnlineControllable
        } else {
            TargetDeviceState::ConnectedPendingAuth
        };
        let detail = if !guard.enabled {
            Some("disabled".to_owned())
        } else if !live {
            Some("disconnected".to_owned())
        } else if authorized_count == 0 {
            Some(format!(
                "connected_no_authorized_tools (discovered={})",
                guard.discovered_tools.len()
            ))
        } else if !guard.verified_call {
            Some(format!(
                "connected_unverified (authorized_tools={authorized_count}/{})",
                guard.discovered_tools.len()
            ))
        } else {
            let server_label = guard
                .server_info
                .as_ref()
                .map(|info| {
                    format!(
                        "{} {}",
                        info.name,
                        info.version.as_deref().unwrap_or("")
                    )
                    .trim()
                    .to_owned()
                })
                .unwrap_or_else(|| self.config.name.clone());
            Some(format!(
                "{server_label} (verified, authorized_tools={authorized_count}/{})",
                guard.discovered_tools.len()
            ))
        };
        TargetDeviceInfo {
            id: format!("mcp:{}", self.config.id),
            kind: TargetKind::ExternalMcp,
            label: self.config.name.clone(),
            state,
            provider: Some(match &self.config.transport {
                McpTransportConfig::Stdio { .. } => "rmcp-stdio".to_owned(),
                McpTransportConfig::Http { .. } => "rmcp-streamable-http".to_owned(),
            }),
            resource_id: Some(self.config.id.clone()),
            bounds: None,
            latency_ms: None,
            capabilities: TargetCapabilities {
                observe: false,
                input: false,
                screenshot: false,
                text_input: false,
                clipboard: false,
                custom_tools: business_ready,
            },
            detail,
        }
    }

    /// Connects with empty runtime secrets (convenience for keyless local servers).
    pub async fn connect_keyless(
        &self,
        cancel: CancellationToken,
    ) -> Result<McpServerInfo, TargetError> {
        self.connect(&McpRuntimeSecrets::default(), cancel).await
    }

    /// Connects to the MCP server using `rmcp` and performs the standard
    /// `initialize` + `notifications/initialized` handshake.
    pub async fn connect(
        &self,
        secrets: &McpRuntimeSecrets,
        cancel: CancellationToken,
    ) -> Result<McpServerInfo, TargetError> {
        let timeout = Duration::from_millis(self.config.request_timeout_ms);
        self.connect_within(secrets, timeout, cancel).await
    }

    /// Same as [`Self::connect`] with its own deadline for the handshake. Package runners
    /// such as `npx` download the server first, which takes far longer than one request.
    pub async fn connect_within(
        &self,
        secrets: &McpRuntimeSecrets,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<McpServerInfo, TargetError> {
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        {
            let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
            if !guard.enabled {
                return Err(TargetError::ServerDisabled {
                    server_id: self.config.id.clone(),
                });
            }
        }
        if cancel.is_cancelled() {
            return Err(TargetError::Cancelled {
                operation: "mcp_connect".to_owned(),
            });
        }

        // Tear down any existing session cleanly before starting a new one.
        self.disconnect().await;

        let session_ct = CancellationToken::new();
        let init_ct = session_ct.child_token();

        let (service, stdio_guard) = match &self.config.transport {
            McpTransportConfig::Stdio { command, args, .. } => {
                let SpawnedStdio {
                    guard: proc_guard,
                    stdin,
                    stdout,
                    stderr,
                } = spawn_supervised_stdio_child(command, args, secrets)?;
                let transport = watched((stdout, stdin), self.changed.clone());
                let serve_fut = serve_client_with_ct((), transport, init_ct);
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        session_ct.cancel();
                        proc_guard.shutdown().await;
                        return Err(TargetError::Cancelled { operation: "initialize".to_owned() });
                    }
                    res = tokio::time::timeout(timeout, serve_fut) => res,
                };
                match result {
                    Ok(Ok(running)) => (running, Some(proc_guard)),
                    Ok(Err(err)) => {
                        session_ct.cancel();
                        proc_guard.shutdown().await;
                        return Err(TargetError::Protocol(secrets.scrub(&format!(
                            "MCP stdio initialize failed: {err}{}",
                            stderr.describe()
                        ))));
                    }
                    Err(_) => {
                        session_ct.cancel();
                        proc_guard.shutdown().await;
                        return Err(TargetError::Timeout {
                            operation: "initialize".to_owned(),
                            timeout_ms,
                        });
                    }
                }
            }
            McpTransportConfig::Http { url, .. } => {
                let custom_headers = build_custom_headers(&secrets.headers)?;
                let mut transport_cfg = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if let Some(token) = &secrets.bearer_token
                    && !token.is_empty()
                {
                    transport_cfg = transport_cfg.auth_header(token.expose());
                }
                transport_cfg.custom_headers = custom_headers;
                let transport = watched(
                    StreamableHttpClientTransport::from_config(transport_cfg),
                    self.changed.clone(),
                );
                let serve_fut = serve_client_with_ct((), transport, init_ct);
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        session_ct.cancel();
                        return Err(TargetError::Cancelled { operation: "initialize".to_owned() });
                    }
                    res = tokio::time::timeout(timeout, serve_fut) => res,
                };
                match result {
                    Ok(Ok(running)) => (running, None),
                    Ok(Err(err)) => {
                        session_ct.cancel();
                        return Err(TargetError::Transport(secrets.scrub(&format!(
                            "MCP HTTP initialize failed: {err}"
                        ))));
                    }
                    Err(_) => {
                        session_ct.cancel();
                        return Err(TargetError::Timeout {
                            operation: "initialize".to_owned(),
                            timeout_ms,
                        });
                    }
                }
            }
        };

        let info = service
            .peer_info()
            .map(|init| {
                let server = init.server_info.as_ref();
                McpServerInfo {
                    name: server
                        .map(|s| s.name.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| self.config.name.clone()),
                    version: server
                        .map(|s| s.version.clone())
                        .filter(|s| !s.is_empty()),
                    protocol_version: Some(init.protocol_version.to_string()),
                }
            })
            .unwrap_or_else(|| McpServerInfo {
                name: self.config.name.clone(),
                version: None,
                protocol_version: None,
            });
        let pid = stdio_guard.as_ref().and_then(|g| g.pid);
        let peer = service.peer().clone();

        {
            let mut session_guard = self.session.lock().await;
            *session_guard = Some(ActiveSession {
                service,
                session_ct,
                stdio_guard,
                secrets: secrets.clone(),
            });
        }
        {
            let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
            guard.connected = true;
            guard.peer = Some(peer);
            guard.verified_call = false;
            guard.server_info = Some(info.clone());
            guard.child_pid = pid;
        }
        self.changed.tell();
        Ok(info)
    }

    /// Immediately disconnects from the MCP server, revokes live access, clears
    /// cached tool definitions, cancels the `rmcp` session, and terminates any
    /// stdio child process tree via `WinJobObject`.
    pub async fn disconnect(&self) {
        {
            let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
            guard.connected = false;
            guard.peer = None;
            guard.verified_call = false;
            guard.server_info = None;
            guard.discovered_tools.clear();
            guard.child_pid = None;
        }
        let prev = {
            let mut session_guard = self.session.lock().await;
            session_guard.take()
        };
        if let Some(active) = prev {
            active.shutdown().await;
        }
    }

    /// Queries paginated `tools/list` via `rmcp::Peer::list_all_tools` and updates
    /// discovered tool metadata.
    pub async fn list_tools(&self, cancel: CancellationToken) -> Result<Vec<McpToolInfo>, TargetError> {
        self.ensure_connected_and_enabled()?;
        if cancel.is_cancelled() {
            return Err(TargetError::Cancelled {
                operation: "tools/list".to_owned(),
            });
        }

        let timeout = Duration::from_millis(self.config.request_timeout_ms);
        let raw_tools = {
            let (peer, secrets) = self.live_session().await?;
            let list_fut = peer.list_all_tools();
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TargetError::Cancelled { operation: "tools/list".to_owned() });
                }
                res = tokio::time::timeout(timeout, list_fut) => res,
            };
            match res {
                Ok(Ok(tools)) => tools,
                Ok(Err(err)) => {
                    return Err(TargetError::Protocol(secrets.scrub(&format!(
                        "MCP tools/list failed: {err}"
                    ))));
                }
                Err(_) => {
                    return Err(TargetError::Timeout {
                        operation: "tools/list".to_owned(),
                        timeout_ms: self.config.request_timeout_ms,
                    });
                }
            }
        };

        let mut all_tools = BTreeMap::new();
        for tool in raw_tools {
            let info = McpToolInfo::from(tool);
            all_tools.insert(info.name.clone(), info);
        }
        let list: Vec<McpToolInfo> = all_tools.values().cloned().collect();
        {
            let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
            if guard.connected {
                guard.discovered_tools = all_tools;
            }
        }
        self.changed.tell();
        Ok(list)
    }

    /// Invokes one tool via `rmcp::RunningService::call_tool`, strictly enforcing:
    /// 1. `enabled == true`
    /// 2. active connection
    /// 3. membership in `allowed_tools`, if it names any
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        {
            let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
            if !guard.enabled {
                return Err(TargetError::ServerDisabled {
                    server_id: self.config.id.clone(),
                });
            }
            if !guard.is_live() {
                return Err(TargetError::Disconnected {
                    server_id: self.config.id.clone(),
                });
            }
            if !guard.is_tool_permitted(tool_name) {
                return Err(TargetError::ToolNotAllowed {
                    server_id: self.config.id.clone(),
                    tool_name: tool_name.to_owned(),
                });
            }
        }
        if cancel.is_cancelled() {
            return Err(TargetError::Cancelled {
                operation: "tools/call".to_owned(),
            });
        }

        let args_map: JsonObject = arguments
            .as_object()
            .cloned()
            .ok_or_else(|| {
                TargetError::InvalidArguments(format!(
                    "arguments for MCP tool '{tool_name}' must be a JSON object"
                ))
            })?;

        let timeout = Duration::from_millis(self.config.request_timeout_ms);
        let params = CallToolRequestParams::new(tool_name.to_owned()).with_arguments(args_map);

        let (result, secrets): (CallToolResult, McpRuntimeSecrets) = {
            let (peer, secrets) = self.live_session().await?;
            let call_fut = peer.call_tool(params);
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TargetError::Cancelled { operation: "tools/call".to_owned() });
                }
                res = tokio::time::timeout(timeout, call_fut) => res,
            };
            match res {
                Ok(Ok(out)) => (out, secrets),
                Ok(Err(err)) => {
                    return Err(TargetError::Protocol(secrets.scrub(&format!(
                        "MCP tools/call '{tool_name}' failed: {err}"
                    ))));
                }
                Err(_) => {
                    return Err(TargetError::Timeout {
                        operation: format!("tools/call:{tool_name}"),
                        timeout_ms: self.config.request_timeout_ms,
                    });
                }
            }
        };

        let result_json = serde_json::to_value(&result).map_err(|err| {
            TargetError::Protocol(secrets.scrub(&format!(
                "failed to serialize CallToolResult: {err}"
            )))
        })?;
        if result.is_error == Some(true) {
            let summary = secrets.scrub(&extract_mcp_error_text(&result_json));
            return Err(TargetError::ExecutionFailed(secrets.scrub(&format!(
                "MCP tool '{tool_name}' on '{}' returned error: {summary}",
                self.config.id
            ))));
        }

        {
            let mut guard = self.policy.write().unwrap_or_else(|e| e.into_inner());
            if guard.connected && guard.is_tool_permitted(tool_name) {
                guard.verified_call = true;
            }
        }
        Ok(result_json)
    }

    fn ensure_connected_and_enabled(&self) -> Result<(), TargetError> {
        let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
        if !guard.enabled {
            return Err(TargetError::ServerDisabled {
                server_id: self.config.id.clone(),
            });
        }
        if !guard.is_live() {
            return Err(TargetError::Disconnected {
                server_id: self.config.id.clone(),
            });
        }
        Ok(())
    }

    /// The live connection, without holding the session lock across a request: a slow
    /// call must not block other calls or a disconnect.
    async fn live_session(&self) -> Result<(Peer<RoleClient>, McpRuntimeSecrets), TargetError> {
        self.session
            .lock()
            .await
            .as_ref()
            .map(|active| (active.service.peer().clone(), active.secrets.clone()))
            .ok_or_else(|| TargetError::Disconnected {
                server_id: self.config.id.clone(),
            })
    }

    /// Reconnect a server that went away by itself. A deliberate [`Self::disconnect`]
    /// clears `connected` and is never undone here.
    async fn revive_if_dropped(&self, cancel: &CancellationToken) -> Result<(), TargetError> {
        let dropped = || {
            let guard = self.policy.read().unwrap_or_else(|e| e.into_inner());
            guard.enabled && guard.connected && !guard.is_live()
        };
        if !dropped() {
            return Ok(());
        }
        let _revive = self.revive.lock().await;
        if !dropped() {
            return Ok(());
        }
        let (_, secrets) = self.live_session().await?;
        tracing::info!(server = %self.config.id, "MCP server went away; reconnecting");
        self.connect(&secrets, cancel.clone()).await?;
        self.list_tools(cancel.clone()).await?;
        Ok(())
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.session.try_lock()
            && let Some(mut active) = guard.take()
        {
            active.session_ct.cancel();
            if let Some(ref mut proc_guard) = active.stdio_guard {
                proc_guard.terminate_sync();
            }
        }
    }
}

impl TargetToolRunner for McpClient {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        self.export_tools().0
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let raw_name = match self.raw_tool_name(name) {
                Some(raw_name) => raw_name,
                None => name
                    .strip_prefix(&format!("mcp__{}__", self.config.id))
                    .ok_or_else(|| TargetError::NotFound {
                        target_id: format!("tool:{name}"),
                    })?
                    .to_owned(),
            };
            self.revive_if_dropped(&cancel).await?;
            self.call_tool(&raw_name, args, cancel).await
        })
    }
}

/// Multi-server MCP client registry enforcing immediate revocation on removal.
#[derive(Default)]
pub struct McpClientRegistry {
    servers: RwLock<BTreeMap<String, Arc<McpClient>>>,
}

impl McpClientRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, client: Arc<McpClient>) -> Result<(), TargetError> {
        let id = client.server_id().to_owned();
        let mut guard = self.servers.write().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&id) {
            return Err(TargetError::InvalidArguments(format!(
                "MCP server '{id}' is already registered"
            )));
        }
        guard.insert(id, client);
        Ok(())
    }

    pub fn get(&self, server_id: &str) -> Option<Arc<McpClient>> {
        self.servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(server_id)
            .cloned()
    }

    /// Removes a server and immediately disconnects & revokes all its tools.
    pub async fn remove(&self, server_id: &str) -> bool {
        let removed = {
            let mut guard = self.servers.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(server_id)
        };
        if let Some(client) = removed {
            client.disconnect().await;
            true
        } else {
            false
        }
    }

    pub fn inspect_all(&self) -> Vec<TargetDeviceInfo> {
        let guard = self.servers.read().unwrap_or_else(|e| e.into_inner());
        guard.values().map(|c| c.inspect_device()).collect()
    }
}

impl TargetToolRunner for McpClientRegistry {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        let clients: Vec<Arc<McpClient>> = self
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        clients.iter().flat_map(|c| c.descriptors()).collect()
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let Some(rest) = name.strip_prefix("mcp__") else {
                return Err(TargetError::NotFound {
                    target_id: format!("tool:{name}"),
                });
            };
            // Ids may contain `__` themselves, so the name alone does not say where the id
            // ends. Ask who exports it, then fall back to the longest matching id.
            let owner = {
                let servers = self.servers.read().unwrap_or_else(|e| e.into_inner());
                servers
                    .values()
                    .find(|client| client.raw_tool_name(name).is_some())
                    .or_else(|| {
                        servers
                            .iter()
                            .filter(|(id, _)| {
                                rest.strip_prefix(id.as_str())
                                    .is_some_and(|tail| tail.starts_with("__"))
                            })
                            .max_by_key(|(id, _)| id.len())
                            .map(|(_, client)| client)
                    })
                    .cloned()
            };
            let Some(client) = owner else {
                let server_id = rest.split_once("__").map_or(rest, |(id, _)| id);
                return Err(TargetError::Disconnected {
                    server_id: server_id.to_owned(),
                });
            };
            client.invoke(name, args, cancel).await
        })
    }
}

struct SpawnedStdio {
    guard: StdioProcessGuard,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stderr: StderrTail,
}

fn spawn_supervised_stdio_child(
    command: &str,
    args: &[String],
    secrets: &McpRuntimeSecrets,
) -> Result<SpawnedStdio, TargetError> {
    let path_override = secrets
        .env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.expose());
    let mut cmd = Command::new(crate::program_lookup::resolve_program(command, path_override));
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &secrets.env {
        cmd.env(k, v.expose());
    }
    #[cfg(windows)]
    cmd.creation_flags(crate::win_process::CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|err| TargetError::not_started(secrets.scrub(command), &err))?;
    let pid = child.id();

    #[cfg(windows)]
    let job = {
        let job = crate::win_process::WinJobObject::new().map_err(|err| {
            let _ = child.start_kill();
            TargetError::Transport(format!(
                "failed to create Win32 Job Object for MCP server: {err}"
            ))
        })?;
        let Some(raw_handle) = child.raw_handle() else {
            let _ = child.start_kill();
            return Err(TargetError::Transport(
                "MCP stdio child exited before Win32 Job Object assignment".to_owned(),
            ));
        };
        if let Err(err) = job.assign_raw_handle(raw_handle) {
            let _ = child.start_kill();
            return Err(TargetError::Transport(format!(
                "failed to assign MCP stdio child to Win32 Job Object: {err}"
            )));
        }
        job
    };

    let stdin = child.stdin.take().ok_or_else(|| {
        #[cfg(windows)]
        job.terminate(1);
        let _ = child.start_kill();
        TargetError::Transport("MCP stdio child missing piped stdin".to_owned())
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        #[cfg(windows)]
        job.terminate(1);
        let _ = child.start_kill();
        TargetError::Transport("MCP stdio child missing piped stdout".to_owned())
    })?;
    let stderr_tail = StderrTail(Arc::default());
    if let Some(mut stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; MAX_STDERR_BUF];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => tail.push(&buf[..read]),
                }
            }
        });
    }

    Ok(SpawnedStdio {
        guard: StdioProcessGuard {
            child,
            pid,
            #[cfg(windows)]
            job,
        },
        stdin,
        stdout,
        stderr: stderr_tail,
    })
}

fn build_custom_headers(
    headers: &BTreeMap<String, SecretValue>,
) -> Result<HashMap<HeaderName, HeaderValue>, TargetError> {
    let mut header_map = HashMap::new();
    for (name, val) in headers {
        if name.eq_ignore_ascii_case("authorization") {
            return Err(TargetError::InvalidArguments(
                "pass bearer credentials via McpRuntimeSecrets::bearer_token instead of custom headers"
                    .to_owned(),
            ));
        }
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            TargetError::InvalidArguments(format!("invalid MCP HTTP header name '{name}'"))
        })?;
        let header_val = HeaderValue::from_str(val.expose()).map_err(|_| {
            TargetError::InvalidArguments(format!("invalid value for MCP HTTP header '{name}'"))
        })?;
        header_map.insert(header_name, header_val);
    }
    Ok(header_map)
}

fn extract_mcp_error_text(result: &Value) -> String {
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let texts: Vec<&str> = content
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return texts.join("; ");
        }
    }
    "tool reported isError=true".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn persisted_config_serializes_only_key_refs_and_rejects_raw_secret_literals() {
        let mut cfg = McpServerConfig::new_http("srv_sec", "Secure MCP", "https://mcp.example.test");
        if let McpTransportConfig::Http {
            ref mut credential_ref,
            ref mut header_refs,
            ..
        } = cfg.transport
        {
            *credential_ref = Some(KeyRef::new("mcp.srv_sec.token").expect("valid key ref"));
            header_refs.insert(
                "X-Tenant".to_owned(),
                KeyRef::new("mcp.srv_sec.tenant").expect("valid key ref"),
            );
        }

        let serialized = serde_json::to_string(&cfg).expect("serialize config");
        assert!(serialized.contains("mcp.srv_sec.token"));
        assert!(!serialized.contains("bearer_token"));

        // Attempting to deserialize a raw secret literal into credential_ref MUST fail.
        let bad_json = json!({
            "id": "srv_bad",
            "name": "Bad MCP",
            "transport": {
                "type": "http",
                "url": "https://mcp.example.test",
                "credential_ref": "sk-proj-secret-literal-1234567890"
            }
        });
        assert!(
            serde_json::from_value::<McpServerConfig>(bad_json).is_err(),
            "KeyRef deserialization must reject raw secret literals"
        );

        // Runtime secrets never expose plaintext in Debug or scrub output.
        let secrets = McpRuntimeSecrets::default()
            .with_bearer_token(SecretValue::new("super-secret-placeholder-999"))
            .with_header("X-Api", SecretValue::new("hdr-secret-888"));
        let dbg = format!("{secrets:?}");
        assert!(!dbg.contains("super-secret-placeholder-999"));
        assert!(!dbg.contains("hdr-secret-888"));
        let scrubbed = secrets.scrub("failed with super-secret-placeholder-999 and hdr-secret-888");
        assert!(!scrubbed.contains("super-secret-placeholder-999"));
        assert!(!scrubbed.contains("hdr-secret-888"));
        assert!(scrubbed.contains("[REDACTED]"));
    }
}
