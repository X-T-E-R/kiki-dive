use super::*;
use crate::config::{
    CredentialsStore, EnvFileStore, KeyRef, LoadedConfig, ModelEdit, ProviderConfig,
    ProviderConfigExt, RoleRoute, SecretValue, load_app_config_announced,
    migrate::{apply_migration, preview_legacy_toml},
    persist::save_model_edit,
};
use crate::models::ModelError;
use serde_json::{Value, json, to_value};

impl crate::daemon::SteerDelivery {
    pub(crate) fn message(self) -> MsgKey {
        match self {
            Self::Queued => MsgKey::UplinkSteerQueued,
            Self::Forwarded => MsgKey::UplinkSteerForwarded,
        }
    }
}

pub(super) fn print_uplink(
    out: &mut impl Write,
    response: IpcResponse,
    catalog: I18nCatalog,
) -> io::Result<()> {
    use MsgKey::*;
    let t = |key| catalog.text(key);
    match response {
        IpcResponse::Steered(receipt) => {
            writeln!(out, "{}  {}", t(CliLabelJob), receipt.job_ref.0)?;
            writeln!(out, "{}", t(receipt.delivery.message()))
        }
        IpcResponse::UplinkProgress(page) => {
            writeln!(out, "{}  {}", t(CliLabelJob), page.job_ref.0)?;
            let state = if page.finished {
                StatusStopped
            } else {
                StatusRunning
            };
            writeln!(
                out,
                "{}  {}  #{}",
                t(UplinkProgress),
                t(state),
                page.next_cursor
            )?;
            for entry in page.entries {
                writeln!(
                    out,
                    "  #{}  {}",
                    entry.seq,
                    entry.message.replace(char::is_control, " ")
                )?;
            }
            Ok(())
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementError {
    pub code: ExitStatusCode,
    pub json: Option<Value>,
    pub detail: Option<String>,
}

impl From<ExitStatusCode> for ManagementError {
    fn from(code: ExitStatusCode) -> Self {
        Self {
            code,
            json: None,
            detail: None,
        }
    }
}

impl From<serde_json::Error> for ManagementError {
    fn from(_: serde_json::Error) -> Self {
        Self::from(ExitStatusCode::Runtime)
    }
}

/// Process ownership and logging belong to the executable, outside the IPC protocol.
pub trait DaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>>;
    fn start(&self) -> io::Result<u32>;
    fn logs(&self) -> io::Result<Vec<String>>;
}

/// Why a service that was just started is gone again: the last line it wrote to
/// `log` after byte `from`. The kind is `ResourceBusy` if another process has
/// the desktop.
pub fn early_exit(status: std::process::ExitStatus, log: &std::path::Path, from: u64) -> io::Error {
    use std::io::{Read, Seek};
    let mut text = Vec::new();
    let _ = std::fs::File::open(log).and_then(|mut file| {
        file.seek(io::SeekFrom::Start(from))?;
        file.read_to_end(&mut text)
    });
    let text = String::from_utf8_lossy(&text);
    let last = text.lines().map(str::trim).rfind(|line| !line.is_empty());
    let message = match last {
        Some(line) => {
            // Leave out the program name in front of it.
            let line = line
                .split_once(": ")
                .filter(|(name, _)| !name.contains(char::is_whitespace))
                .map_or(line, |(_, rest)| rest);
            cua_contract::sanitize_preserving_whitespace(line, true)
        }
        None => format!("The service stopped right after it was started ({status})"),
    };
    let kind = if status.code() == Some(ExitStatusCode::Blocked as i32) {
        io::ErrorKind::ResourceBusy
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, message)
}
pub fn ipc_output(result: io::Result<IpcResponse>) -> Result<Value, ExitStatusCode> {
    match result.map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => ExitStatusCode::Config,
        io::ErrorKind::AlreadyExists => ExitStatusCode::Blocked,
        _ => ExitStatusCode::Unavailable,
    })? {
        IpcResponse::Busy { .. } => Err(ExitStatusCode::Blocked),
        IpcResponse::Reset(
            crate::control::SessionResetOutcome::ReviewActive
            | crate::control::SessionResetOutcome::AgentPermissionActive,
        ) => Err(ExitStatusCode::Blocked),
        IpcResponse::Error { code, message } => {
            if code == "steer_timeout" {
                eprintln!("{}", message.replace(char::is_control, " "));
            }
            Err(ipc_error_exit(&code))
        }
        response => to_value(response).map_err(|_| ExitStatusCode::Runtime),
    }
}

pub fn ipc_error_exit(code: &str) -> ExitStatusCode {
    match code {
        // State conflicts, capacity and permissions block the requested transition.
        "blocked" | "busy" | "session_busy" | "revision_conflict" | "already_active"
        | "not_active" | "disk_full" | "permission_denied" => ExitStatusCode::Blocked,
        "config" | "invalid_data" | "invalid_request" => ExitStatusCode::Config,
        "unavailable" | "control_unavailable" | "no_ffmpeg" | "clean_unsupported" => {
            ExitStatusCode::Unavailable
        }
        "usage" => ExitStatusCode::Usage,
        // Encoder and filesystem failures are runtime errors.
        _ => ExitStatusCode::Runtime,
    }
}

pub async fn dispatch_daemon(
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    action: DaemonCommand,
) -> Result<Value, ExitStatusCode> {
    match action {
        DaemonCommand::Status => ipc_output(ipc.status().await),
        DaemonCommand::Stop => ipc_output(ipc.request(IpcRequest::Shutdown).await),
        DaemonCommand::Start => process
            .start()
            .map(|pid| json!({"pid":pid}))
            .map_err(|e| match e.kind() {
                io::ErrorKind::ResourceBusy => ExitStatusCode::Blocked,
                _ => ExitStatusCode::Runtime,
            }),
        DaemonCommand::Run => process
            .run()
            .await
            .map(|()| json!({"state":"stopped"}))
            .map_err(|_| ExitStatusCode::Runtime),
        DaemonCommand::Logs => process
            .logs()
            .map(|logs| json!({"logs":logs}))
            .map_err(|_| ExitStatusCode::Runtime),
    }
}

/// Handle management before any model initialization. Leave UI, legacy commands
/// and platform-specific startup to the executable.
pub async fn dispatch_management(
    cli: &mut Cli,
    config: &AppConfig,
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    ledger: &JsonlLedger,
    store: &MemoryStore,
) -> Result<Option<Value>, ManagementError> {
    let cmd = match cli.command.take() {
        Some(cmd) => cmd,
        None => bare_command()?,
    };
    let output = match cmd {
        Command::Daemon(action) => dispatch_daemon(ipc, process, action).await?,
        Command::Memory { action } => {
            ipc_output(dispatch_memory(ipc, store, action.unwrap_or_default()).await)?
        }
        Command::Uplink { action } => {
            ipc_output(dispatch_uplink(ipc, action.unwrap_or_default()).await)?
        }
        Command::Session(action) => ipc_output(dispatch_session(ipc, action).await)?,
        Command::Record { action } => ipc_output(dispatch_record(ipc, action).await)?,
        Command::Usage { days } => {
            to_value(dispatch_usage(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::History { days } => {
            to_value(dispatch_history(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::SelfCheck => {
            match diagnostics::run_local_self_check(config, cli.hud_options(config)).await {
                Ok(check) => to_value(check)?,
                Err(error) => {
                    let detail = error.to_string();
                    return Err(ManagementError {
                        code: ExitStatusCode::Unavailable,
                        json: cli.json.then(|| {
                            serde_json::json!({
                                "ok": false,
                                "error": "unavailable",
                                "detail": detail,
                            })
                        }),
                        detail: Some(detail),
                    });
                }
            }
        }
        Command::Connect { host, host_config } => to_value(
            dispatch_connect(
                host,
                Some(&std::env::current_exe().map_err(|_| ExitStatusCode::Runtime)?),
                host_config.as_deref(),
            )
            .map_err(|_| ExitStatusCode::Config)?,
        )?,
        Command::Disconnect { host, host_config } => to_value(
            dispatch_connect(host, None, host_config.as_deref())
                .map_err(|_| ExitStatusCode::Config)?,
        )?,
        other => {
            cli.command = Some(other);
            return Ok(None);
        }
    };
    Ok(Some(output))
}

pub fn dispatch_config(path: &Path, action: ConfigCommand) -> Result<Value, ModelError> {
    match action {
        ConfigCommand::Show => Ok(json!(load_app_config_announced(path)?.config)),
        ConfigCommand::Migrate { apply, .. } => {
            let source =
                std::fs::read_to_string(path).map_err(|e| ModelError::Config(e.to_string()))?;
            let preview = preview_legacy_toml(&source)?;
            if apply {
                let backup = apply_migration(path, &preview)?;
                Ok(json!({ "changed": backup.is_some(), "backup": backup }))
            } else {
                Ok(json!({ "changed": !preview.diff.is_empty(), "diff": preview.diff }))
            }
        }
    }
}

impl ProviderFields {
    fn apply(self, mut provider: ProviderConfig) -> Result<ProviderConfig, ModelError> {
        if let Some(kind) = self.kind {
            provider.kind = kind;
        }
        provider.endpoint = self.endpoint.or(provider.endpoint);
        provider.model = self.model.or(provider.model);
        provider.protocol = self.protocol.or(provider.protocol);
        if let Some(reference) = self.api_key_env {
            provider.api_key_env = Some(KeyRef::new(reference).map_err(crate::models::brain_error)?);
        }
        if let Some(reference) = self.credential_name {
            provider.credential_name =
                Some(KeyRef::new(reference).map_err(crate::models::brain_error)?);
        }
        provider.thinking = self.thinking.or(provider.thinking);
        Ok(provider)
    }
}

/// The provider called `name`, or what is wrong with its entry.
fn provider<'a>(loaded: &'a LoadedConfig, name: &str) -> Result<&'a ProviderConfig, ModelError> {
    loaded.config.providers.get(name).ok_or_else(|| {
        let entry = format!("providers.{}", toml_edit::Key::new(name));
        ModelError::Config(
            loaded
                .invalid_fields
                .iter()
                .find(|field| field.isolated_path == entry)
                .map_or_else(|| "Provider does not exist".into(), |field| field.describe()),
        )
    })
}

pub async fn dispatch_provider(path: &Path, action: ProviderCommand) -> Result<Value, ModelError> {
    use ProviderCommand::*;
    let edit = match action {
        List => {
            let app = if path.exists() {
                load_app_config_announced(path)?.config
            } else {
                AppConfig::default()
            };
            return Ok(json!({"providers":app.providers, "routing":app.routing}));
        }
        Add { name, fields } => ModelEdit::Add {
            name,
            provider: fields.apply(ProviderConfig::default())?,
        },
        Edit {
            name,
            rename,
            fields,
        } => {
            let provider = provider(&load_app_config_announced(path)?, &name)?.clone();
            ModelEdit::Edit {
                name: rename.unwrap_or_else(|| name.clone()),
                original: name,
                provider: fields.apply(provider)?,
            }
        }
        Remove { name } => ModelEdit::Remove { name },
        Route {
            role,
            provider,
            model,
        } => ModelEdit::Bind {
            role,
            route: match model {
                Some(model) => RoleRoute::WithModel { provider, model },
                None => RoleRoute::Named(provider),
            },
        },
        Test { name, role } => {
            use crate::config::{ProbeStage, ProbeStatus, ProviderProbeResult};
            use crate::diagnostics::ProbeFailure;

            let loaded = load_app_config_announced(path)?;
            provider(&loaded, &name)?;
            let app = loaded.config;
            let provider = if let Some(role) = role.as_deref() {
                let named = RoleRoute::Named(name.clone());
                let route = app
                    .routing
                    .iter()
                    .find(|(key, route)| *key == role && route.provider() == name)
                    .map_or(&named, |(_, route)| route);
                app.active_provider(role, route)?
            } else {
                app.providers.get(&name).cloned()
            }
            .ok_or_else(|| ModelError::Config("Provider does not exist".into()))?;
            let mut url = provider.legacy_profile().probe_url()?;
            url.set_query(None);
            let ws = matches!(url.scheme(), "ws" | "wss");
            let start = std::time::Instant::now();
            let outcome = diagnostics::probe(&url).await;
            let ms = start.elapsed().as_millis() as u64;
            let probe = match outcome {
                Ok(()) => ProviderProbeResult {
                    status: ProbeStatus::Ok,
                    latency_ms: Some(ms),
                    stage: if ws {
                        ProbeStage::Websocket
                    } else {
                        ProbeStage::Http
                    },
                    http_status: None,
                },
                Err(ProbeFailure::Endpoint) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: None,
                    stage: ProbeStage::Endpoint,
                    http_status: None,
                },
                Err(ProbeFailure::Dns) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Dns,
                    http_status: None,
                },
                Err(ProbeFailure::Tcp) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tcp,
                    http_status: None,
                },
                Err(ProbeFailure::Tls) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tls,
                    http_status: None,
                },
                Err(ProbeFailure::Http) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: None,
                },
                Err(ProbeFailure::WebSocket) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: None,
                },
                Err(ProbeFailure::Status(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: Some(code),
                },
                Err(ProbeFailure::WebSocketStatus(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: Some(code),
                },
            };
            return to_value(probe).map_err(|e| ModelError::Config(e.to_string()));
        }
    };
    let saved = save_model_edit(path, edit).map_err(|e| ModelError::Config(e.to_string()))?;
    Ok(json!({"providers": saved.providers, "routing": saved.routing}))
}

pub fn dispatch_credentials(
    store: &EnvFileStore,
    action: CredentialCommand,
) -> Result<Value, ModelError> {
    match action {
        CredentialCommand::List => Ok(json!({"credentials":store.names()?})),
        CredentialCommand::Set { name, stdin } => {
            use std::io::IsTerminal;
            if !stdin && io::stdin().is_terminal() {
                return Err(ModelError::Config(
                    "Pipe a credential to DeskDive or use --stdin".into(),
                ));
            }
            let mut input = String::new();
            io::stdin()
                .read_line(&mut input)
                .map_err(|e| ModelError::Unavailable(e.to_string()))?;
            store.store(
                &name,
                &SecretValue::new(input.trim_end_matches(['\r', '\n'])),
            )?;
            Ok(json!({"name":name, "stored":true}))
        }
        CredentialCommand::Remove { name } => {
            store.remove(&name)?;
            Ok(json!({"name":name, "removed":true}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARTLY_BROKEN: &str = "# mine\nversion = 1\n[control]\npacing = \"warp\"\n[routing]\nbrain = \"good\"\n[providers.good]\nkind = \"ollama\"\nmodel = \"qwen\" # small\n[providers.bad]\nkind = \"openai-compat\"\nmodel = \"m\"\nendpoint = 5\n";

    fn file() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        std::fs::write(&path, PARTLY_BROKEN).unwrap();
        (dir, path)
    }

    fn edit(name: &str, model: &str) -> ProviderCommand {
        ProviderCommand::Edit {
            name: name.into(),
            rename: None,
            fields: ProviderFields {
                kind: None,
                endpoint: None,
                model: Some(model.into()),
                protocol: None,
                api_key_env: None,
                credential_name: None,
                thinking: None,
            },
        }
    }

    #[tokio::test]
    async fn a_broken_setting_does_not_stop_the_others_from_being_managed() {
        let (_dir, path) = file();
        assert_eq!(dispatch_config(&path, ConfigCommand::Show).unwrap()["routing"]["brain"], "good");
        let listed = dispatch_provider(&path, ProviderCommand::List).await.unwrap();
        assert!(listed["providers"].get("good").is_some());

        dispatch_provider(&path, edit("good", "llama")).await.unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("model = \"llama\" # small"), "{saved}");
        for kept in ["# mine", "pacing = \"warp\"", "endpoint = 5"] {
            assert!(saved.contains(kept), "{kept}: {saved}");
        }
    }

    #[tokio::test]
    async fn a_broken_provider_says_what_is_wrong_and_can_be_removed() {
        let (_dir, path) = file();
        let why = dispatch_provider(&path, edit("bad", "n")).await.unwrap_err().to_string();
        assert!(why.contains("providers.bad.endpoint"), "{why}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PARTLY_BROKEN);

        let remove = |name: &str| ProviderCommand::Remove { name: name.into() };
        dispatch_provider(&path, remove("bad")).await.unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("providers.bad") && saved.contains("providers.good"), "{saved}");
        assert!(dispatch_provider(&path, remove("good")).await.is_err(), "a role uses it");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }
}
