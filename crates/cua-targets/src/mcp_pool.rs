//! MCP connections that outlive one conversation turn.
//!
//! A connection is reused while its transport and secrets stay the same, replaced when
//! they change, and reopened when the server went away. Connecting runs in the
//! background: callers wait a bounded time and carry on without a slow server, which
//! joins the next turn. Every server's outcome stays queryable as an
//! [`McpConnectionReport`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::mcp_client::ChangeSignal;
use crate::uu_remote::now_unix_ms;
use crate::{
    McpClient, McpRuntimeSecrets, McpServerConfig, McpServerInfo, McpServerStatus, McpToolNotice,
    McpTransportConfig,
};

/// A server that just failed is left alone this long unless the user asks for a retry.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// First start of a package-runner server includes its download.
const STDIO_START_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    /// Switched off by the user.
    Disabled,
    /// Saved, but nothing has tried to connect yet.
    Idle,
    Connecting,
    Connected,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKind {
    Stdio,
    Http,
}

/// Queryable connection result of one configured MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConnectionReport {
    pub id: String,
    pub name: String,
    pub transport: McpTransportKind,
    pub state: McpConnectionState,
    /// Tools the model can actually call.
    pub tool_count: usize,
    /// Tools the server offers, before the allowlist and catalog limits.
    pub discovered_tool_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<McpServerInfo>,
    /// Why the server is not connected. Free of secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Part of the configuration is not in effect although the server may run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Tools that were renamed, shortened or left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<McpToolNotice>,
    /// When the last attempt finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
}

impl McpConnectionReport {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        transport: McpTransportKind,
        state: McpConnectionState,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            transport,
            state,
            tool_count: 0,
            discovered_tool_count: 0,
            server: None,
            error: None,
            warning: None,
            notices: Vec::new(),
            checked_at_ms: None,
        }
    }

    pub fn failed(mut self, error: impl Into<String>) -> Self {
        self.state = McpConnectionState::Failed;
        self.error = Some(error.into());
        self
    }
}

/// One server to keep connected, with its secrets already resolved.
#[derive(Clone, Debug)]
pub struct McpPoolRequest {
    pub config: McpServerConfig,
    pub secrets: McpRuntimeSecrets,
}

#[derive(Clone, Debug)]
enum Attempt {
    Running,
    Ready { at_ms: u64 },
    Failed { error: String, at: Instant, at_ms: u64 },
}

struct PoolEntry {
    client: Arc<McpClient>,
    secrets: McpRuntimeSecrets,
    attempt: watch::Receiver<Attempt>,
}

impl PoolEntry {
    fn matches(&self, request: &McpPoolRequest) -> bool {
        let config = self.client.config();
        config.transport == request.config.transport
            && config.name == request.config.name
            && config.request_timeout_ms == request.config.request_timeout_ms
            && same_secrets(&self.secrets, &request.secrets)
    }

    /// `Running` with nobody left to finish it means the runtime that started the attempt
    /// is gone.
    fn attempt(&self) -> Option<Attempt> {
        let attempt = self.attempt.borrow().clone();
        let abandoned = matches!(attempt, Attempt::Running) && self.attempt.has_changed().is_err();
        (!abandoned).then_some(attempt)
    }

    fn needs_attempt(&self, force: bool) -> bool {
        match self.attempt() {
            None => true,
            Some(Attempt::Running) => false,
            Some(Attempt::Ready { .. }) => self.client.status() != McpServerStatus::Connected,
            Some(Attempt::Failed { at, .. }) => force || at.elapsed() >= RETRY_AFTER,
        }
    }

    fn start(&mut self) {
        self.attempt = spawn_attempt(Arc::clone(&self.client), self.secrets.clone());
    }
}

fn same_secrets(a: &McpRuntimeSecrets, b: &McpRuntimeSecrets) -> bool {
    let plain = |map: &BTreeMap<String, crate::SecretValue>| -> Vec<(String, String)> {
        map.iter()
            .map(|(name, value)| (name.clone(), value.expose().to_owned()))
            .collect()
    };
    a.bearer_token.as_ref().map(|token| token.expose())
        == b.bearer_token.as_ref().map(|token| token.expose())
        && plain(&a.env) == plain(&b.env)
        && plain(&a.headers) == plain(&b.headers)
}

fn spawn_attempt(client: Arc<McpClient>, secrets: McpRuntimeSecrets) -> watch::Receiver<Attempt> {
    let (tx, rx) = watch::channel(Attempt::Running);
    client.changed().tell();
    tokio::spawn(async move {
        let request_timeout = Duration::from_millis(client.config().request_timeout_ms);
        let timeout = match client.config().transport {
            McpTransportConfig::Stdio { .. } => request_timeout.max(STDIO_START_TIMEOUT),
            McpTransportConfig::Http { .. } => request_timeout,
        };
        let outcome = async {
            client
                .connect_within(&secrets, timeout, CancellationToken::new())
                .await?;
            client.list_tools(CancellationToken::new()).await
        }
        .await;
        let at_ms = now_unix_ms();
        let _ = tx.send(match outcome {
            Ok(tools) => {
                tracing::info!(
                    server = %client.server_id(),
                    discovered_tools = tools.len(),
                    "MCP server connected"
                );
                Attempt::Ready { at_ms }
            }
            Err(error) => {
                tracing::warn!(server = %client.server_id(), %error, "MCP server unavailable");
                client.disconnect().await;
                Attempt::Failed {
                    error: error.for_people(),
                    at: Instant::now(),
                    at_ms,
                }
            }
        });
        client.changed().tell();
    });
    rx
}

/// See the module documentation.
#[derive(Default)]
pub struct McpConnectionPool {
    entries: Mutex<BTreeMap<String, PoolEntry>>,
    changed: ChangeSignal,
}

impl McpConnectionPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wakes when [`Self::report`] may say something else than before, also when a server
    /// went away by itself.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.listen()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, PoolEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Connect what is not connected yet and return the clients that are ready within
    /// `wait`. Servers still connecting keep going in the background. `force` retries a
    /// server even if it failed moments ago.
    pub async fn ensure(
        &self,
        requests: Vec<McpPoolRequest>,
        wait: Duration,
        force: bool,
    ) -> Vec<Arc<McpClient>> {
        let mut attempts = Vec::new();
        let mut ids = Vec::new();
        {
            let mut entries = self.lock();
            for request in requests {
                let id = request.config.id.clone();
                let reusable = entries
                    .get(&id)
                    .is_some_and(|entry| entry.matches(&request));
                if !reusable {
                    let client = match McpClient::new(request.config.clone()) {
                        Ok(client) => Arc::new(client.telling(self.changed.clone())),
                        Err(error) => {
                            tracing::warn!(server = %id, %error, "Invalid MCP server configuration");
                            entries.remove(&id);
                            self.changed.tell();
                            continue;
                        }
                    };
                    // A running conversation may still hold the previous client; it closes
                    // when the last holder lets go.
                    entries.insert(
                        id.clone(),
                        PoolEntry {
                            attempt: spawn_attempt(Arc::clone(&client), request.secrets.clone()),
                            client,
                            secrets: request.secrets,
                        },
                    );
                } else if let Some(entry) = entries.get_mut(&id) {
                    entry
                        .client
                        .set_allowed_tools(request.config.allowed_tools.iter().cloned());
                    if entry.needs_attempt(force) {
                        entry.start();
                    }
                }
                if let Some(entry) = entries.get(&id) {
                    attempts.push(entry.attempt.clone());
                    ids.push(id);
                }
            }
        }
        let _ = tokio::time::timeout(
            wait,
            futures::future::join_all(attempts.iter_mut().map(|attempt| async move {
                let _ = attempt
                    .wait_for(|state| !matches!(state, Attempt::Running))
                    .await;
            })),
        )
        .await;
        let entries = self.lock();
        ids.iter()
            .filter_map(|id| entries.get(id))
            .filter(|entry| {
                matches!(entry.attempt(), Some(Attempt::Ready { .. }))
                    && entry.client.status() == McpServerStatus::Connected
            })
            .map(|entry| Arc::clone(&entry.client))
            .collect()
    }

    /// Disconnect every server that is no longer enabled in the configuration, including
    /// for conversations that are still using it.
    pub async fn retain(&self, enabled_ids: &BTreeSet<String>) {
        let removed: Vec<PoolEntry> = {
            let mut entries = self.lock();
            let gone: Vec<String> = entries
                .keys()
                .filter(|id| !enabled_ids.contains(*id))
                .cloned()
                .collect();
            gone.iter().filter_map(|id| entries.remove(id)).collect()
        };
        for entry in removed {
            entry.client.set_enabled(false).await;
        }
    }

    /// Describe one configured server without touching the network. A configuration that
    /// differs from the connected one reads as [`McpConnectionState::Idle`].
    pub fn report(&self, config: &McpServerConfig) -> McpConnectionReport {
        let transport = match config.transport {
            McpTransportConfig::Stdio { .. } => McpTransportKind::Stdio,
            McpTransportConfig::Http { .. } => McpTransportKind::Http,
        };
        let mut report = McpConnectionReport::new(
            &config.id,
            &config.name,
            transport,
            if config.enabled {
                McpConnectionState::Idle
            } else {
                McpConnectionState::Disabled
            },
        );
        if !config.enabled {
            return report;
        }
        let entries = self.lock();
        let Some(entry) = entries
            .get(&config.id)
            .filter(|entry| entry.client.config().transport == config.transport)
        else {
            return report;
        };
        match entry.attempt() {
            None => {}
            Some(Attempt::Running) => report.state = McpConnectionState::Connecting,
            Some(Attempt::Failed { error, at_ms, .. }) => {
                report.checked_at_ms = Some(at_ms);
                report = report.failed(error);
            }
            Some(Attempt::Ready { at_ms }) => {
                report.checked_at_ms = Some(at_ms);
                if entry.client.status() == McpServerStatus::Connected {
                    let (descriptors, notices) = entry.client.export_tools();
                    report.state = McpConnectionState::Connected;
                    report.tool_count = descriptors.len();
                    report.discovered_tool_count = entry.client.discovered_tools().len();
                    report.server = entry.client.server_info();
                    report.notices = notices;
                } else {
                    report = report.failed("服务断开了连接。");
                }
            }
        }
        report
    }
}
