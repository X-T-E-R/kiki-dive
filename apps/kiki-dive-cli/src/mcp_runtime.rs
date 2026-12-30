//! The host's MCP servers: configuration → process-wide connections → status.
//!
//! Conversations borrow connections from one [`McpConnectionPool`]; the settings page
//! reads the same pool through [`mcp_connection_reports`] and [`test_mcp_connection`].

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use cua_brain::key_ref::{EnvAndFileKeyStore, KeyRefStore as _, SecretValue};
use cua_brain::routing::BrainError;
use cua_targets::{
    McpClient, McpConnectionPool, McpConnectionReport, McpConnectionState, McpPoolRequest,
    McpRuntimeSecrets, McpTransportConfig,
};
use kiki_dive_runtime::config::{McpServerEntryConfig, McpTransportKind, ToolsSettings};
use tokio::sync::watch;

use crate::redact::{redact_text, register_redacted_secret};
use crate::tool_wiring::{mcp_key_ref, mcp_server_config_from_entry};

/// How long a new turn waits for servers that are not connected yet.
pub(crate) const TURN_CONNECT_WAIT: Duration = Duration::from_secs(10);

static POOL: LazyLock<McpConnectionPool> = LazyLock::new(McpConnectionPool::new);

struct PreparedServer {
    request: McpPoolRequest,
    /// The server can start, but part of its configuration is not in effect.
    warning: Option<String>,
}

fn resolve_secret(
    key_store: &EnvAndFileKeyStore,
    key_name: &str,
) -> Result<Option<SecretValue>, String> {
    let secret = match key_store.resolve(&mcp_key_ref(key_name)?) {
        Ok((secret, _source)) => secret,
        Err(BrainError::MissingCredential { .. }) => None,
        Err(BrainError::CredentialIo { kind }) => return Err(unreadable_keys(kind)),
        Err(error) => return Err(format!("读取密钥失败（{error}）。")),
    };
    if let Some(secret) = &secret {
        register_redacted_secret(secret.expose());
    }
    Ok(secret)
}

fn unreadable_keys(kind: ErrorKind) -> String {
    match kind {
        ErrorKind::PermissionDenied => {
            format!("没有权限读取保存密钥的文件，请检查它的权限（{kind:?}）。")
        }
        _ => format!("保存密钥的文件读不出来（{kind:?}）。"),
    }
}

fn missing_secret(key_name: &str) -> String {
    format!("没有找到凭据 {key_name}，请在这台 MCP 服务里重新填写密钥。")
}

/// The environment variable that carries a stdio server's own secret. Servers that expect
/// another name map it through `env_refs`.
fn own_secret_env(entry: &McpServerEntryConfig) -> Option<&str> {
    let key_name = entry.credential_ref.as_deref()?;
    let mapped = entry.env_refs.contains_key(key_name)
        || entry.env_refs.values().any(|mapped| mapped == key_name);
    (!mapped).then_some(key_name)
}

fn prepare(
    id: &str,
    entry: &McpServerEntryConfig,
    key_store: &EnvAndFileKeyStore,
) -> Result<PreparedServer, String> {
    let mut config = mcp_server_config_from_entry(id, entry)?;
    let mut secrets = McpRuntimeSecrets::default();
    let mut warning = None;
    let require = |key_name: &str| {
        resolve_secret(key_store, key_name)?.ok_or_else(|| missing_secret(key_name))
    };
    match &mut config.transport {
        McpTransportConfig::Stdio { env_refs, .. } => {
            for (env_name, key_name) in &entry.env_refs {
                secrets = secrets.with_env(env_name.clone(), require(key_name)?);
            }
            if let Some(key_name) = own_secret_env(entry) {
                match resolve_secret(key_store, key_name)? {
                    Some(secret) => {
                        env_refs.insert(
                            key_name.to_owned(),
                            mcp_key_ref(key_name)?,
                        );
                        secrets = secrets.with_env(key_name.to_owned(), secret);
                    }
                    None => warning = Some(missing_secret(key_name)),
                }
            }
        }
        McpTransportConfig::Http { credential_ref, .. } => {
            if let Some(key_name) = credential_ref {
                secrets = secrets.with_bearer_token(require(key_name.as_str())?);
            }
        }
    }
    config.validate().map_err(|error| error.for_people())?;
    Ok(PreparedServer {
        request: McpPoolRequest { config, secrets },
        warning,
    })
}

/// Clients of every enabled server that is ready within `wait`; the rest keep connecting
/// in the background. Servers no longer enabled are disconnected.
pub(crate) async fn connect_enabled_servers(
    tools: &ToolsSettings,
    key_store: &EnvAndFileKeyStore,
    wait: Duration,
) -> Vec<Arc<McpClient>> {
    let mut requests = Vec::new();
    let mut enabled = BTreeSet::new();
    for (id, entry) in tools.mcp.servers.iter().filter(|(_, entry)| entry.enabled) {
        match prepare(id, entry, key_store) {
            Ok(server) => {
                if let Some(warning) = &server.warning {
                    tracing::warn!(server = %id, %warning, "MCP server starts without its secret");
                }
                enabled.insert(id.clone());
                requests.push(server.request);
            }
            Err(error) => {
                tracing::warn!(server = %id, error = %redact_text(&error), "Skipping MCP server");
            }
        }
    }
    POOL.retain(&enabled).await;
    POOL.ensure(requests, wait, false).await
}

/// Borrow only the requested subset of enabled MCP servers from the process-wide pool
/// without calling `POOL.retain`, so concurrent tasks using other servers never lose
/// their live connections (Operator v2 blueprint §二).
pub(crate) async fn borrow_selected_servers(
    tools: &ToolsSettings,
    key_store: &EnvAndFileKeyStore,
    selected_ids: &BTreeSet<String>,
    wait: Duration,
) -> Vec<Arc<McpClient>> {
    if selected_ids.is_empty() {
        return Vec::new();
    }
    let mut requests = Vec::new();
    for (id, entry) in tools
        .mcp
        .servers
        .iter()
        .filter(|(id, entry)| entry.enabled && selected_ids.contains(id.as_str()))
    {
        match prepare(id, entry, key_store) {
            Ok(server) => {
                if let Some(warning) = &server.warning {
                    tracing::warn!(server = %id, %warning, "MCP server starts without its secret");
                }
                requests.push(server.request);
            }
            Err(error) => {
                tracing::warn!(server = %id, error = %redact_text(&error), "Skipping selected MCP server");
            }
        }
    }
    if requests.is_empty() {
        return Vec::new();
    }
    POOL.ensure(requests, wait, false).await
}

fn unusable(id: &str, entry: &McpServerEntryConfig, error: &str) -> McpConnectionReport {
    let name = if entry.name.trim().is_empty() { id } else { &entry.name };
    let transport = match entry.transport {
        McpTransportKind::Stdio => cua_targets::McpTransportKind::Stdio,
        McpTransportKind::Http => cua_targets::McpTransportKind::Http,
    };
    McpConnectionReport::new(id, name, transport, McpConnectionState::Failed)
        .failed(redact_text(error))
}

fn finish_report(mut report: McpConnectionReport, warning: Option<String>) -> McpConnectionReport {
    report.error = report.error.map(|error| redact_text(&error));
    report.warning = warning;
    report
}

/// Wakes when a connection may be in another state, whoever caused it: a conversation, a
/// test, or the server itself. [`mcp_connection_reports`] tells the state.
#[must_use]
pub fn mcp_connection_changes() -> watch::Receiver<()> {
    POOL.changes()
}

/// Current connection state of every configured MCP server, in id order. Never connects.
#[must_use]
pub fn mcp_connection_reports(
    tools: &ToolsSettings,
    key_store: &EnvAndFileKeyStore,
) -> Vec<McpConnectionReport> {
    tools
        .mcp
        .servers
        .iter()
        .map(|(id, entry)| match prepare(id, entry, key_store) {
            Ok(server) => finish_report(POOL.report(&server.request.config), server.warning),
            Err(error) if entry.enabled => unusable(id, entry, &error),
            Err(_) => McpConnectionReport {
                state: McpConnectionState::Disabled,
                error: None,
                ..unusable(id, entry, "")
            },
        })
        .collect()
}

/// Connect one server now and report the outcome. An enabled server keeps the connection
/// for the next conversation; a disabled one is tried on the side and closed again.
pub async fn test_mcp_connection(
    id: &str,
    entry: &McpServerEntryConfig,
    key_store: &EnvAndFileKeyStore,
    wait: Duration,
) -> McpConnectionReport {
    let mut server = match prepare(id, entry, key_store) {
        Ok(server) => server,
        Err(error) => return unusable(id, entry, &error),
    };
    let side_pool = (!entry.enabled).then(McpConnectionPool::new);
    server.request.config.enabled = true;
    let pool = side_pool.as_ref().unwrap_or(&POOL);
    let config = server.request.config.clone();
    pool.ensure(vec![server.request], wait, true).await;
    let mut report = pool.report(&config);
    if let Some(pool) = &side_pool {
        if report.state == McpConnectionState::Connecting {
            report = report.failed(format!("{} 秒内没有连上。", wait.as_secs()));
        }
        pool.retain(&BTreeSet::new()).await;
    }
    finish_report(report, server.warning)
}

#[cfg(test)]
mod tests {
    use cua_brain::key_ref::KeyRef;

    use super::*;

    const SECRET: &str = "mcp-own-secret-5f1c";

    fn store_with(names: &[&str]) -> (tempfile::TempDir, EnvAndFileKeyStore) {
        let home = tempfile::tempdir().expect("temp home");
        let store = EnvAndFileKeyStore::new(home.path().join("credentials.toml"));
        for name in names {
            store
                .store(&KeyRef::new(name).expect("key name"), &SecretValue::new(SECRET))
                .expect("store secret");
        }
        (home, store)
    }

    fn stdio(command: &str) -> McpServerEntryConfig {
        McpServerEntryConfig {
            name: "Demo".to_owned(),
            command: Some(command.to_owned()),
            credential_ref: Some("MCP_DEMO_RUNTIME_API_KEY".to_owned()),
            ..McpServerEntryConfig::default()
        }
    }

    #[test]
    fn stdio_server_gets_its_own_secret_as_an_environment_variable() {
        let (_home, store) = store_with(&["MCP_DEMO_RUNTIME_API_KEY"]);
        let server = prepare("demo", &stdio("demo-server"), &store).expect("prepared");
        let secrets = server.request.secrets;
        assert_eq!(
            secrets.env.get("MCP_DEMO_RUNTIME_API_KEY").map(SecretValue::expose),
            Some(SECRET)
        );
        assert!(server.warning.is_none());
        assert!(!format!("{secrets:?}").contains(SECRET));
        assert!(!redact_text(&format!("server said {SECRET}")).contains(SECRET));
    }

    #[test]
    fn a_mapped_secret_is_passed_only_under_the_chosen_name() {
        let (_home, store) = store_with(&["MCP_DEMO_RUNTIME_API_KEY"]);
        let mut entry = stdio("demo-server");
        entry.env_refs =
            [("GITHUB_TOKEN".to_owned(), "MCP_DEMO_RUNTIME_API_KEY".to_owned())].into();
        let server = prepare("demo", &entry, &store).expect("prepared");
        let names: Vec<_> = server.request.secrets.env.keys().cloned().collect();
        assert_eq!(names, ["GITHUB_TOKEN"]);
    }

    #[test]
    fn a_missing_secret_warns_for_local_servers_and_stops_remote_ones() {
        let (_home, store) = store_with(&[]);
        let server = prepare("demo", &stdio("demo-server"), &store).expect("still starts");
        assert!(server.warning.expect("warning").contains("MCP_DEMO_RUNTIME_API_KEY"));

        let http = McpServerEntryConfig {
            transport: McpTransportKind::Http,
            url: Some("http://127.0.0.1:9/mcp".to_owned()),
            ..stdio("")
        };
        assert!(prepare("demo", &http, &store).is_err());
    }

    #[test]
    fn every_configured_server_has_a_report_without_connecting() {
        let (_home, store) = store_with(&[]);
        let mut tools = ToolsSettings::default();
        let plain = McpServerEntryConfig {
            credential_ref: None,
            ..stdio("demo-server")
        };
        let servers = &mut tools.mcp.servers;
        servers.insert("a-idle".to_owned(), plain.clone());
        servers.insert(
            "b-off".to_owned(),
            McpServerEntryConfig { enabled: false, command: None, ..plain.clone() },
        );
        servers.insert(
            "c-broken".to_owned(),
            McpServerEntryConfig { command: None, ..plain.clone() },
        );
        servers.insert("名字".to_owned(), plain);
        let reports = mcp_connection_reports(&tools, &store);
        let states: Vec<_> = reports.iter().map(|report| report.state).collect();
        assert_eq!(
            states,
            [
                McpConnectionState::Idle,
                McpConnectionState::Disabled,
                McpConnectionState::Failed,
                McpConnectionState::Failed,
            ]
        );
        assert!(reports[1].error.is_none());
        let told = (reports[2].id.as_str(), reports[2].error.as_deref());
        assert_eq!(told, ("c-broken", Some("还没有填启动命令。")));
        assert!(reports[3].error.is_some());
    }

    #[tokio::test]
    async fn testing_a_server_that_cannot_start_reports_why() {
        let (_home, store) = store_with(&[]);
        let entry = McpServerEntryConfig {
            credential_ref: None,
            enabled: false,
            ..stdio("kiki-no-such-mcp-server-binary")
        };
        let report =
            test_mcp_connection("side", &entry, &store, Duration::from_secs(20)).await;
        assert_eq!(report.state, McpConnectionState::Failed);
        assert!(
            report.error.as_deref().is_some_and(|error| {
                error.contains("kiki-no-such-mcp-server-binary")
            }),
            "{report:?}"
        );
    }
}
