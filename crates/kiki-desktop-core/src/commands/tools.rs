//! What the engines really use: settings that do not apply, the tools the
//! assistant has, and its MCP servers.

use std::{path::Path, time::Duration};

use divekit_contract::{CoreIpcRequest, CoreIpcResponse, DesktopDirectCapabilities};
use cua_targets::McpConnectionReport;
use kiki_dive_runtime::daemon::ipc::CoreLocalIpcClient;
use kiki_dive_cli::{
    capability_report::{ToolCapabilityFacts, ToolCapabilityReport, tool_capability_reports},
    mcp_runtime,
    settings_applicability::{self, SettingApplicability},
};

use tokio::task::JoinHandle;

use super::{DAEMON_PROBE_TIMEOUT, DesktopAppState, desktop_key_store, probe_targets};
use crate::host::{DesktopApp, DesktopEvent, Received};

/// As long as a server may take to start, so that the answer is final.
const MCP_TEST_WAIT: Duration = Duration::from_secs(120);

/// Which saved settings each engine changes or never reads, and why. A setting
/// that is not listed applies as saved.
pub fn get_settings_applicability(state: &DesktopAppState) -> Result<Vec<SettingApplicability>, String> {
    Ok(settings_applicability::settings_applicability(
        &state.readable_config()?,
    ))
}

/// Every configured MCP server and its connection. Connects to none.
pub fn list_mcp_connections(state: &DesktopAppState) -> Result<Vec<McpConnectionReport>, String> {
    let config = state.readable_config()?;
    let keys = desktop_key_store(&state.config_dir);
    Ok(mcp_runtime::mcp_connection_reports(&config.tools, &keys))
}

/// Keeps [`watch_mcp_connections`] going. Dropping it stops the watch.
#[derive(Debug)]
#[must_use = "the watch stops when this is dropped"]
pub struct McpWatch(JoinHandle<()>);

impl Drop for McpWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Emits [`DesktopEvent::McpConnectionsChanged`] when what [`list_mcp_connections`]
/// answers changed: a conversation or a test connected a server, one went away by
/// itself, or the settings did. Hold it while the servers are shown. A list read
/// afterwards misses nothing.
pub fn watch_mcp_connections(app: &DesktopApp) -> McpWatch {
    let mut connections = mcp_runtime::mcp_connection_changes();
    let mut events = app.subscribe();
    let watcher = app.clone();
    McpWatch(app.spawn(async move {
        // The first change is always told: the list may be older than it.
        let mut told = None;
        loop {
            tokio::select! {
                changed = connections.changed() => if changed.is_err() { return },
                received = events.recv() => match received {
                    Some(Received::Event(event)) if !matches!(*event, DesktopEvent::ConfigChanged(_)) => continue,
                    Some(_) => {}
                    None => return,
                },
            }
            let now = list_mcp_connections(&watcher);
            if told.as_ref() != Some(&now) {
                told = Some(now);
                watcher.emit(DesktopEvent::McpConnectionsChanged);
            }
        }
    }))
}

/// Connects to the saved MCP server `id` now. One that is turned on stays
/// connected for the next conversation.
///
/// # Errors
/// There is no such server. One that does not connect is a report that says why.
pub async fn test_mcp_connection(state: &DesktopAppState, id: &str) -> Result<McpConnectionReport, String> {
    let config = state.readable_config()?;
    let server = config
        .tools
        .mcp
        .servers
        .get(id)
        .ok_or("这台 MCP 服务已经不在了，请先保存。")?;
    let keys = desktop_key_store(&state.config_dir);
    Ok(mcp_runtime::test_mcp_connection(id, server, &keys, MCP_TEST_WAIT).await)
}

/// Every tool the settings can allow: whether this version has it, whether it
/// works right now, and which engine may use it. Takes seconds.
pub async fn probe_tool_capabilities(state: &DesktopAppState) -> Result<Vec<ToolCapabilityReport>, String> {
    let config = state.readable_config()?;
    let keys = desktop_key_store(&state.config_dir);
    let (desktop, targets) = tokio::join!(
        desktop_capabilities(&state.ipc_endpoint),
        probe_targets(&config.targets)
    );
    let facts = ToolCapabilityFacts {
        desktop,
        browser_available: targets.ego_available,
        devices: &targets.devices,
        mcp: &mcp_runtime::mcp_connection_reports(&config.tools, &keys),
    };
    Ok(tool_capability_reports(&config.tools, &facts))
}

/// What the service can do on this desktop; `None` when it is not connected.
async fn desktop_capabilities(ipc_endpoint: &Path) -> Option<DesktopDirectCapabilities> {
    let client = CoreLocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(DAEMON_PROBE_TIMEOUT);
    match client.request(CoreIpcRequest::DesktopDirectCapabilities).await {
        Ok(CoreIpcResponse::DesktopDirectCapabilities(capabilities)) => Some(capabilities),
        // It answers, but has none of these.
        Ok(_) => Some(DesktopDirectCapabilities::default()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use cua_targets::McpConnectionState;
    use kiki_dive_runtime::config::AppConfig;
    use kiki_dive_cli::settings_applicability::Applicability;

    use super::*;
    use crate::{
        commands::{change_config, save_config_to_dir},
        host::DesktopEvents,
        test_support::{TestDaemon, next_event, offline_pipe, test_app},
    };

    fn state_with(dir: &Path, config: &AppConfig) -> DesktopAppState {
        save_config_to_dir(dir, config).expect("save");
        let mut state = DesktopAppState::with_config_dir(dir.to_path_buf());
        state.ipc_endpoint = offline_pipe("tools");
        state
    }

    fn with_server(enabled: bool) -> AppConfig {
        let mut config = AppConfig::default();
        let server = serde_json::from_value(serde_json::json!({
            "name": "文件", "transport": "stdio", "command": "kiki-no-such-mcp-server", "enabled": enabled
        }))
        .expect("server");
        config.tools.mcp.servers.insert("files".to_owned(), server);
        config
    }

    #[tokio::test]
    async fn a_saved_mcp_server_is_not_connected_until_something_connects_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = state_with(dir.path(), &with_server(true));

        let listed = list_mcp_connections(&state).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].id.as_str(), listed[0].state),
            ("files", McpConnectionState::Idle)
        );

        let tested = test_mcp_connection(&state, "files").await.expect("report");
        assert_eq!(tested.state, McpConnectionState::Failed);
        assert!(tested.error.is_some());
        // The list knows what came of it.
        let listed = list_mcp_connections(&state).expect("list");
        assert_eq!(listed[0].state, McpConnectionState::Failed);

        assert!(test_mcp_connection(&state, "gone").await.is_err());
    }

    #[tokio::test]
    async fn a_server_that_changes_is_told_to_whoever_watches() {
        let dir = tempfile::tempdir().expect("tempdir");
        save_config_to_dir(dir.path(), &with_server(true)).expect("save");
        let (app, _) = test_app(dir.path());
        let mut events = app.subscribe();
        let state_is = async |events: &mut DesktopEvents, wanted: Option<McpConnectionState>| {
            let changed = |event: DesktopEvent| {
                matches!(event, DesktopEvent::McpConnectionsChanged)
                    .then(|| list_mcp_connections(&app).expect("list"))
                    .filter(|all| all.first().map(|server| server.state) == wanted)
            };
            next_event(events, &format!("{wanted:?}"), changed).await;
        };
        let watch = watch_mcp_connections(&app);

        // As a conversation does it.
        test_mcp_connection(&app, "files").await.expect("report");
        state_is(&mut events, Some(McpConnectionState::Failed)).await;

        change_config(&app, |config| {
            config.tools.mcp.servers.clear();
            Ok(())
        })
        .await
        .expect("saved");
        state_is(&mut events, None).await;
        drop(watch);
    }

    #[tokio::test]
    async fn a_service_that_is_not_there_is_not_one_without_tools() {
        let daemon = TestDaemon::start(false).await;
        assert!(desktop_capabilities(&daemon.endpoint).await.is_some());
        daemon.shutdown().await;
        assert_eq!(desktop_capabilities(&offline_pipe("no-tools")).await, None);
    }

    #[test]
    fn settings_nobody_reads_are_named_with_the_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = state_with(dir.path(), &AppConfig::default());
        let settings = get_settings_applicability(&state).expect("settings");
        let unused = settings
            .iter()
            .find(|setting| {
                setting.field == "control.action_block_enabled" && setting.status == Applicability::NotApplicable
            })
            .expect("listed");
        assert!(unused.reason.is_some());

        std::fs::write(
            dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME),
            "not toml [",
        )
        .expect("break it");
        assert!(get_settings_applicability(&state).is_err());
    }
}
