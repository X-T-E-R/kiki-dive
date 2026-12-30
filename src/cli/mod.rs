//! Shared CLI exit codes, IPC output helpers, and localized result rendering
//! used by `apps/kiki-dive-cli`.

use crate::{
    daemon::{IpcResponse, SteerDelivery},
    i18n::{I18nCatalog, Locale, MsgKey},
};
use serde::Serialize;
use serde_json::{Value, to_value};
use std::io::{self, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitStatusCode {
    Ok = 0,
    Runtime = 1,
    Usage = 2,
    Config = 3,
    Unavailable = 4,
    Blocked = 5,
    SigInt = 130,
    SigTerm = 143,
}

impl From<ExitStatusCode> for std::process::ExitCode {
    fn from(code: ExitStatusCode) -> Self {
        Self::from(code as u8)
    }
}

impl ExitStatusCode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Runtime => "runtime",
            Self::Usage => "usage",
            Self::Config => "config",
            Self::Unavailable => "unavailable",
            Self::Blocked => "blocked",
            Self::SigInt => "interrupted",
            Self::SigTerm => "terminated",
        }
    }
}

pub fn machine_error(code: ExitStatusCode) -> String {
    format!("error: {}", code.name())
}

pub fn write_json(mut writer: impl Write, data: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut writer, data)?;
    writeln!(writer)
}

fn field_label(parent: &str, key: &str) -> Option<MsgKey> {
    use MsgKey::*;
    // Map entries here are operator-chosen names, even when one is "model".
    if matches!(parent, "providers" | "uplinks") {
        return None;
    }
    Some(match key {
        "state" => CliLabelState,
        "pid" => CliLabelPid,
        "logs" => CliLabelLogs,
        "host" => CliLabelHost,
        "path" | "registered" => CliLabelPath,
        "changed" => CliLabelChanged,
        "backup" => CliLabelBackup,
        "profile" => CliLabelProfile,
        "entries" => CliLabelEntries,
        "job" | "job_ref" | "active_job" => CliLabelJob,
        "route" | "active_route" => CliLabelRoute,
        "recording" => CliLabelRecording,
        "elapsed_secs" => CliLabelElapsed,
        "last_file" => CliLabelFile,
        "output_dir" => CliLabelDirectory,
        "include_hud" => RecIncludeHud,
        "max_disk_mb" => RecDiskLimit,
        "error" | "error_code" => CliLabelError,
        "detail" | "error_detail" => CliLabelDetail,
        "status" => CliStatus,
        "provider" => CliProvider,
        "model" => CliModel,
        "role" => CliRole,
        "result" => CliResult,
        "session" => LiveSession,
        "settings" => TabSettings,
        "memory" => TabMemory,
        "credentials" => CliCredentials,
        "providers" => ModelsProviders,
        "routing" => ModelsRoles,
        "brain" => RoleBrain,
        "speech" => RoleSpeech,
        "decide" => RoleDecide,
        "motor" => RoleMotor,
        "verify" => RoleVerify,
        "name" => ModelsName,
        "endpoint" => ModelsEndpoint,
        "protocol" => ModelsProtocol,
        "uplinks" => ModelsUplinks,
        "locale" => PanelLanguage,
        "mode" | "execution_mode" => PanelMode,
        "pacing" => PanelPacing,
        "skin" => PanelSkin,
        "hud_style" => HudStyle,
        "hud_anchor" => HudAnchor,
        "hud_scale" => DoctorCheckHudScale,
        _ => return None,
    })
}

fn steer_delivery_message(delivery: SteerDelivery) -> MsgKey {
    match delivery {
        SteerDelivery::Queued => MsgKey::UplinkSteerQueued,
        SteerDelivery::Forwarded => MsgKey::UplinkSteerForwarded,
    }
}

fn print_uplink(
    out: &mut impl Write,
    response: IpcResponse,
    catalog: I18nCatalog,
) -> io::Result<()> {
    use MsgKey::*;
    let t = |key| catalog.text(key);
    match response {
        IpcResponse::Steered(receipt) => {
            writeln!(out, "{}  {}", t(CliLabelJob), receipt.job_ref.0)?;
            writeln!(out, "{}", t(steer_delivery_message(receipt.delivery)))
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

pub fn print_result_localized(data: &impl Serialize, json: bool, locale: Locale) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if json {
        return write_json(out, data);
    }
    fn fields(
        out: &mut impl Write,
        value: &Value,
        catalog: I18nCatalog,
        parent: &str,
        indent: usize,
    ) -> io::Result<()> {
        use unicode_width::UnicodeWidthStr;
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    let label = field_label(parent, key).map_or(key.as_str(), |k| catalog.text(k));
                    write!(out, "{:indent$}{label}", "")?;
                    if value.is_object() || value.is_array() {
                        writeln!(out)?;
                        fields(out, value, catalog, key, indent + 2)?;
                    } else {
                        let pad = 24_usize.saturating_sub(label.width());
                        write!(out, "{:pad$} ", "")?;
                        fields(out, value, catalog, key, indent)?;
                    }
                }
            }
            Value::Array(rows) => {
                for row in rows {
                    if !row.is_object() {
                        write!(out, "{:indent$}", "")?;
                    }
                    fields(out, row, catalog, "", indent)?;
                }
            }
            Value::Bool(b) => {
                let key = if *b {
                    MsgKey::CliLabelYes
                } else {
                    MsgKey::CliLabelNo
                };
                writeln!(out, "{}", catalog.text(key))?;
            }
            Value::String(s) => writeln!(out, "{}", s.replace(char::is_control, " "))?,
            _ => writeln!(out, "{value}")?,
        }
        Ok(())
    }
    let value = serde_json::to_value(data)?;
    let catalog = I18nCatalog::new(locale);
    if value.get("steered").is_some() || value.get("uplink_progress").is_some() {
        return print_uplink(&mut out, serde_json::from_value(value)?, catalog);
    }
    fields(&mut out, &value, catalog, "", 0)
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
            line.to_owned()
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
                eprintln!("{message}");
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
