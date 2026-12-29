//! Persistent NDJSON `v42 desktop control` session.
//!
//! Mirrors the official protocol (`desktop-session.mjs:13-30,138-280`,
//! `desktop_cmd.rs:1310-1571`):
//! - startup handshake waits for the first `{"event":"status",...}` line;
//! - requests correlate by monotonic JSON `id`;
//! - only allowlisted control ops/fields are serialized;
//! - `scroll` emits integer `i32` `dx`/`dy` and requires paired `x`/`y`;
//! - `409` / `human_controlling` external locks surface as
//!   [`RemoteDriverError::HumanTakeoverActive`] with `external: true` and are
//!   never silently cleared;
//! - once a side-effect op has been written to stdin, EOF / peer `bye` / local
//!   disconnect / timeout before its explicit JSON reply returns
//!   [`RemoteDriverError::UnknownDelivery`] with `replay_suppressed: true`;
//! - all secrets passed via `unlock` are zeroized on drop and every stderr
//!   capture, closed reason, and error is redacted immediately;
//! - [`V42ControlSession::disconnect`] closes ONLY the local child/stdin
//!   (`{"op":"close"}`) and never invokes any remote seat-closing command.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use cua_contract::InputDomain;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use crate::error::{RemoteDriverError, redact_diagnostic_text};
use crate::types::{InputDomainRequirement, RemoteTargetKey, SecretString};
use crate::v42::cli::{
    V42CliInfo, V42GlobalOptions, apply_no_window, build_program_and_args,
};

/// Default timeout waiting for the startup `{"event":"status"}` handshake line.
///
/// Official `v42-cli` waits up to 30 s for open/unlock and 2 s for status; 45 s
/// leaves headroom and is fully configurable per session (pass `0` for default).
pub const DEFAULT_CONTROL_OPEN_TIMEOUT_MS: u64 = 45_000;
/// Default timeout waiting for an individual control op response.
pub const DEFAULT_CONTROL_COMMAND_TIMEOUT_MS: u64 = 45_000;

/// Graceful wait for a locally-closed child before killing it.
const CLOSE_GRACE_WAIT: Duration = Duration::from_millis(800);

/// Exact allowlisted desktop control ops (`desktop-session.mjs:15-30`).
pub const ALLOWED_CONTROL_OPS: &[&str] = &[
    "screenshot",
    "move",
    "click",
    "drag",
    "scroll",
    "key",
    "type",
    "clipboard_set",
    "clipboard_watch",
    "select_display",
    "select_window",
    "unlock",
    "status",
    "close",
];

/// True for ops that mutate remote input/display/clipboard state once written.
///
/// After these bytes hit stdin without an explicit JSON reply, any EOF / `bye`
/// / disconnect / timeout MUST be reported as [`RemoteDriverError::UnknownDelivery`].
fn is_side_effect_op(op: &str) -> bool {
    matches!(
        op,
        "move"
            | "click"
            | "drag"
            | "scroll"
            | "key"
            | "type"
            | "clipboard_set"
            | "select_display"
            | "select_window"
            | "unlock"
    )
}

/// Returns the exact allowlisted parameter keys for `op`, or `None` if the op is unsupported.
#[must_use]
pub fn allowed_control_fields(op: &str) -> Option<&'static [&'static str]> {
    match op {
        "screenshot" => Some(&["path"]),
        "move" => Some(&["x", "y"]),
        "click" => Some(&["x", "y", "button", "count", "modifiers"]),
        "drag" => Some(&["x1", "y1", "x2", "y2", "button", "steps"]),
        "scroll" => Some(&["x", "y", "dx", "dy"]),
        "key" => Some(&["keys"]),
        "type" => Some(&["text"]),
        "clipboard_set" => Some(&["text"]),
        "clipboard_watch" => Some(&[]),
        "select_display" => Some(&["display"]),
        "select_window" => Some(&["window"]),
        "unlock" => Some(&["password"]),
        "status" | "close" => Some(&[]),
        _ => None,
    }
}

/// True when `op` is on the exact desktop control allowlist.
#[must_use]
pub fn is_allowed_control_op(op: &str) -> bool {
    allowed_control_fields(op).is_some()
}

fn validate_scroll_int(params: &Map<String, Value>, field: &str) -> Result<(), RemoteDriverError> {
    let Some(value) = params.get(field) else {
        return Ok(());
    };
    let Some(number) = value.as_number() else {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "scroll {field} must be an integer i32"
        )));
    };
    if number.is_f64() {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "scroll {field} must be an integer i32, got floating point {value}"
        )));
    }
    let fits = number
        .as_i64()
        .is_some_and(|v| i32::try_from(v).is_ok())
        || number
            .as_u64()
            .is_some_and(|v| i32::try_from(v).is_ok());
    if !fits {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "scroll {field} must fit in i32, got {value}"
        )));
    }
    Ok(())
}

/// Projects raw parameters onto the allowlisted fields for `op`.
///
/// Unknown ops are rejected with [`RemoteDriverError::Unsupported`]. Unknown
/// parameter keys are dropped and never serialized. For `scroll`, `x`/`y` must
/// both be present or both omitted (a lone coordinate returns
/// [`RemoteDriverError::InvalidArguments`]), and `dx`/`dy` must be integers
/// fitting `i32` matching the official CLI's `serde_json::from_value::<i32>`.
pub fn sanitize_control_op(
    op: &str,
    raw_params: &Value,
) -> Result<Map<String, Value>, RemoteDriverError> {
    let allowed = allowed_control_fields(op).ok_or_else(|| {
        RemoteDriverError::Unsupported(format!("Unsupported desktop control op: {op}"))
    })?;
    let mut clean = Map::new();
    clean.insert("op".to_owned(), Value::String(op.to_owned()));
    match raw_params {
        Value::Null => {}
        Value::Object(params) => {
            for key in allowed {
                if let Some(value) = params.get(*key)
                    && !value.is_null()
                {
                    clean.insert((*key).to_owned(), value.clone());
                }
            }
        }
        _ => {
            return Err(RemoteDriverError::InvalidArguments(
                "desktop control params must be a JSON object".to_owned(),
            ));
        }
    }
    if op == "scroll" {
        let has_x = clean.contains_key("x");
        let has_y = clean.contains_key("y");
        if has_x != has_y {
            return Err(RemoteDriverError::InvalidArguments(
                "scroll takes both x and y, or neither".to_owned(),
            ));
        }
        validate_scroll_int(&clean, "dx")?;
        validate_scroll_int(&clean, "dy")?;
    }
    Ok(clean)
}

/// Configuration for opening a `v42 desktop control` session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V42ControlConfig {
    /// Single unified V42 context (namespace + CLI global options).
    pub context: V42GlobalOptions,
    pub computer_id: String,
    pub quality: String,
    pub display_id: Option<u32>,
    /// `0` omits `--max-width` (CLI quality default).
    pub max_width: u32,
    /// `0` omits `--max-height` (CLI quality default).
    pub max_height: u32,
    /// Open handshake timeout in ms; `0` uses [`DEFAULT_CONTROL_OPEN_TIMEOUT_MS`].
    pub open_timeout_ms: u64,
    /// Per-command response timeout in ms; `0` uses [`DEFAULT_CONTROL_COMMAND_TIMEOUT_MS`].
    pub command_timeout_ms: u64,
}

impl V42ControlConfig {
    #[must_use]
    pub fn new(computer_id: impl Into<String>) -> Self {
        Self {
            context: V42GlobalOptions::default(),
            computer_id: computer_id.into(),
            quality: "high".to_owned(),
            display_id: None,
            max_width: 0,
            max_height: 0,
            open_timeout_ms: DEFAULT_CONTROL_OPEN_TIMEOUT_MS,
            command_timeout_ms: DEFAULT_CONTROL_COMMAND_TIMEOUT_MS,
        }
    }

    #[must_use]
    pub fn target_key(&self) -> RemoteTargetKey {
        self.context.canonical_target_key(&self.computer_id)
    }

    #[must_use]
    pub fn target_id(&self) -> String {
        self.target_key().canonical_id()
    }

    #[must_use]
    pub fn input_domain(&self) -> InputDomain {
        self.context.input_domain(&self.computer_id)
    }

    #[must_use]
    pub fn input_domain_requirement(&self) -> InputDomainRequirement {
        self.context.input_domain_requirement(&self.computer_id)
    }

    #[must_use]
    pub fn effective_open_timeout_ms(&self) -> u64 {
        effective_timeout_ms(self.open_timeout_ms, DEFAULT_CONTROL_OPEN_TIMEOUT_MS)
    }

    #[must_use]
    pub fn effective_command_timeout_ms(&self) -> u64 {
        effective_timeout_ms(self.command_timeout_ms, DEFAULT_CONTROL_COMMAND_TIMEOUT_MS)
    }
}

fn effective_timeout_ms(requested: u64, default: u64) -> u64 {
    if requested == 0 { default } else { requested }
}

/// Builds the full argv for `v42 [context global args...] desktop control
/// --quality <q> [--display <d>] [--max-width <w>] [--max-height <h>] <computer_id>`.
///
/// Global args, canonical target key, and input domain all come from
/// `config.context` — the single context source.
#[must_use]
pub fn build_control_args(config: &V42ControlConfig) -> Vec<String> {
    let mut argv = config.context.to_cli_args();
    argv.push("desktop".to_owned());
    argv.push("control".to_owned());
    argv.push("--quality".to_owned());
    let quality = config.quality.trim();
    argv.push(if quality.is_empty() {
        "high".to_owned()
    } else {
        quality.to_owned()
    });
    if let Some(display_id) = config.display_id {
        argv.push("--display".to_owned());
        argv.push(display_id.to_string());
    }
    if config.max_width > 0 {
        argv.push("--max-width".to_owned());
        argv.push(config.max_width.to_string());
    }
    if config.max_height > 0 {
        argv.push("--max-height".to_owned());
        argv.push(config.max_height.to_string());
    }
    argv.push(config.computer_id.trim().to_owned());
    argv
}

#[derive(Clone, Debug)]
struct WireError {
    code: String,
    message: String,
    status: Option<u16>,
    details: Option<Value>,
}

impl WireError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            status: None,
            details: None,
        }
    }

    fn from_error_value(error: Option<&Value>, fallback_message: &str) -> Self {
        let value = error.cloned().unwrap_or(Value::Null);
        if let Some(obj) = value.as_object() {
            let code = obj
                .get("code")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("desktop_op_failed")
                .to_owned();
            let message = obj
                .get("message")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(fallback_message)
                .to_owned();
            let details = obj.get("details").filter(|value| !value.is_null()).cloned();
            let mut status = obj
                .get("status")
                .and_then(status_u16)
                .or_else(|| obj.get("httpStatus").and_then(status_u16))
                .or_else(|| obj.get("http_status").and_then(status_u16));
            if status.is_none()
                && let Some(details_obj) = details.as_ref().and_then(Value::as_object)
            {
                status = details_obj
                    .get("status")
                    .and_then(status_u16)
                    .or_else(|| details_obj.get("httpStatus").and_then(status_u16))
                    .or_else(|| details_obj.get("http_status").and_then(status_u16));
            }
            return Self {
                code,
                message,
                status,
                details,
            };
        }
        if let Some(text) = value.as_str()
            && !text.trim().is_empty()
        {
            return Self::new("desktop_op_failed", text.to_owned());
        }
        Self::new("desktop_op_failed", fallback_message)
    }

    /// Detects external human-control locks signalled via explicit structured error codes or
    /// `details` (`controlledBy="human"` + active / explicit reason), WITHOUT misclassifying
    /// generic HTTP `409` conflicts (even if the free-form message happens to contain `"human"`)
    /// as human takeover.
    fn is_external_human_lock(&self) -> bool {
        let code = self.code.trim().to_ascii_lowercase();
        if code.contains("human_controlling")
            || code.contains("human-controlling")
            || code.contains("human_takeover")
        {
            return true;
        }
        if let Some(details) = self.details.as_ref().and_then(Value::as_object) {
            let human_holder = details
                .get("controlledBy")
                .or_else(|| details.get("controlled_by"))
                .and_then(Value::as_str)
                .is_some_and(|holder| holder.eq_ignore_ascii_case("human"));
            let active = details
                .get("takeoverActive")
                .or_else(|| details.get("takeover_active"))
                .or_else(|| details.get("active"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if human_holder && active {
                return true;
            }
            if details
                .get("reason")
                .or_else(|| details.get("code"))
                .and_then(Value::as_str)
                .is_some_and(|s| {
                    let lc = s.to_ascii_lowercase();
                    lc.contains("human_controlling")
                        || lc.contains("human-controlling")
                        || lc.contains("human_takeover")
                })
            {
                return true;
            }
        }
        let msg_lc = self.message.to_ascii_lowercase();
        msg_lc.contains("human_controlling")
            || msg_lc.contains("human-controlling")
            || msg_lc.contains("human_takeover")
    }

    fn effective_status(&self) -> Option<u16> {
        if let Some(s) = self.status {
            return Some(s);
        }
        self.details
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| {
                obj.get("status")
                    .and_then(status_u16)
                    .or_else(|| obj.get("httpStatus").and_then(status_u16))
                    .or_else(|| obj.get("http_status").and_then(status_u16))
            })
    }
}

fn status_u16(value: &Value) -> Option<u16> {
    let numeric = value.as_u64()?;
    u16::try_from(numeric).ok()
}

fn map_wire_error<F>(target_id: &str, op: &str, error: &WireError, redact: &F) -> RemoteDriverError
where
    F: Fn(&str) -> String,
{
    let message = redact(&error.message);
    if error.is_external_human_lock() {
        return RemoteDriverError::HumanTakeoverActive {
            target_id: target_id.to_owned(),
            external: true,
            reason: message,
        };
    }
    if error.effective_status() == Some(409) {
        return RemoteDriverError::NotDispatched {
            reason: format!(
                "v42_conflict (status=409, code={}): {message}",
                redact(&error.code)
            ),
        };
    }
    match error.code.as_str() {
        "cli_upgrade_required" => RemoteDriverError::CliUpgradeRequired {
            message,
            bin_path: None,
        },
        "invalid_argument" => RemoteDriverError::InvalidArguments(message),
        "not_logged_in" | "unauthorized" | "auth_required" | "login_required" => {
            RemoteDriverError::AuthRequired {
                target_id: target_id.to_owned(),
                message,
            }
        }
        "permission_denied" | "forbidden" | "capability_denied" => {
            RemoteDriverError::AuthFailed {
                target_id: target_id.to_owned(),
                message,
            }
        }
        "desktop_session_ended" | "desktop_session_closed" => RemoteDriverError::TargetStopped {
            target_id: target_id.to_owned(),
            reason: message,
        },
        _ => RemoteDriverError::ExecutionFailed(format!(
            "v42 desktop control `{op}` failed ({}): {message}",
            redact(&error.code)
        )),
    }
}

/// Codes that are an explicit, deterministic rejection (the input itself was
/// refused before/without ambiguity), NOT an uncertain session termination.
fn is_explicit_control_rejection_code(code_lower: &str) -> bool {
    matches!(
        code_lower,
        "invalid_argument"
            | "invalid_arguments"
            | "usage"
            | "usage_error"
            | "permission_denied"
            | "forbidden"
            | "unauthorized"
            | "not_logged_in"
            | "auth_required"
            | "login_required"
            | "capability_denied"
            | "unsupported"
            | "cli_upgrade_required"
            | "desktop_unsupported"
            | "desktop_feature_unsupported"
            | "desktop_view_only"
            | "desktop_disabled"
            | "desktop_permission_screen"
            | "route_denied"
            | "policy_blocked"
            | "display_not_found"
            | "window_not_found"
            | "bad_request"
            | "not_found"
            | "unsupported_version"
            | "unlock_wrong_password"
            | "unlock_not_on_console"
            | "unlock_untypable"
            | "unlock_failed"
            | "human_controlling"
            | "human-controlling"
            | "human_takeover"
    )
}

/// True when a wire error reply for an already-written side-effect op signals
/// an uncertain remote session termination (remote EOF / transport closed /
/// timeout) rather than an explicit refusal.
///
/// Official `v42-cli` (`desktop_cmd.rs:1369-1379`) writes the failed line for
/// the in-flight op FIRST (e.g. `desktop_session_ended` after the remote desktop
/// ended mid-wait) and only then notices the session ended, so such a reply is
/// NOT proof that the input was never delivered.
fn is_post_write_uncertain_session_error(wire: &WireError) -> bool {
    if wire.is_external_human_lock() || wire.effective_status() == Some(409) {
        return false;
    }
    let code = wire.code.trim().to_ascii_lowercase();
    if is_explicit_control_rejection_code(&code) {
        return false;
    }
    if matches!(
        code.as_str(),
        "desktop_session_ended"
            | "desktop_session_closed"
            | "session_ended"
            | "session_closed"
            | "connection_closed"
            | "transport_closed"
            | "channel_closed"
            | "stream_closed"
            | "socket_closed"
            | "disconnected"
            | "disconnect"
            | "eof"
            | "unexpected_eof"
            | "broken_pipe"
            | "timeout"
            | "desktop_timeout"
            | "connect_timeout"
            | "transport_error"
            | "connection_reset"
            | "network_error"
            | "unreachable"
    ) {
        return true;
    }
    if code.contains("session_ended")
        || code.contains("session_closed")
        || code.contains("connection_closed")
        || code.contains("transport_closed")
        || code.contains("broken_pipe")
        || code.contains("disconnected")
        || code.contains("timeout")
        || code.contains("eof")
    {
        return true;
    }
    if wire.status.is_some_and(|status| (500..600).contains(&status)) {
        return true;
    }
    let message = wire.message.to_ascii_lowercase();
    message.contains("session ended")
        || message.contains("session closed")
        || message.contains("connection closed")
        || message.contains("connection reset")
        || message.contains("broken pipe")
        || message.contains("disconnected")
        || message.contains("timed out")
        || message.contains("timeout")
        || message.contains("unexpected eof")
}

/// Zeroizing registry of secrets sent through this session.
#[derive(Default)]
struct SecretRegistry {
    secrets: Vec<SecretString>,
}

impl SecretRegistry {
    fn register(&mut self, secret: &str) {
        if !secret.is_empty() && !self.secrets.iter().any(|existing| existing.expose() == secret) {
            self.secrets.push(SecretString::new(secret));
        }
    }

    fn redact(&self, text: &str) -> String {
        redact_diagnostic_text(text, self.secrets.iter().map(SecretString::expose))
    }
}

enum PendingReply {
    WireOk(Value),
    WireErr(WireError),
    /// Session ended (EOF / `bye` / local disconnect) before an explicit reply
    /// arrived for this request id.
    Terminated { code: String, message: String },
}

struct ControlShared {
    pending: HashMap<u64, oneshot::Sender<PendingReply>>,
    handshake: Option<oneshot::Sender<Result<Value, WireError>>>,
    last_status: Option<Value>,
    last_clipboard: Option<String>,
    closed_reason: Option<String>,
    closed_code: Option<String>,
}

/// Persistent NDJSON `v42 desktop control` session.
///
/// Constructed either from a real child process via [`V42ControlSession::connect`]
/// or from any in-memory duplex stream via [`V42ControlSession::from_stdio`].
pub struct V42ControlSession {
    computer_id: String,
    target_id: String,
    shared: Arc<Mutex<ControlShared>>,
    writer: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    child: Mutex<Option<tokio::process::Child>>,
    stderr_tail: Arc<Mutex<String>>,
    secrets: Arc<StdMutex<SecretRegistry>>,
    next_id: AtomicU64,
    default_timeout_ms: u64,
}

impl V42ControlSession {
    /// Opens a real `v42 desktop control` child process.
    ///
    /// Returns [`RemoteDriverError::CliUpgradeRequired`] when the probed CLI
    /// does not advertise the `desktop control` subcommand.
    pub async fn connect(
        info: &V42CliInfo,
        config: &V42ControlConfig,
    ) -> Result<Self, RemoteDriverError> {
        if !info.has_desktop_control {
            return Err(RemoteDriverError::CliUpgradeRequired {
                message: format!(
                    "The installed v42 CLI ({}) does not support \"v42 desktop control\". Upgrade Vibe42 Companion or configure a newer v42 binary.",
                    info.path
                ),
                bin_path: Some(info.path.clone()),
            });
        }
        let computer_id = config.computer_id.trim();
        if computer_id.is_empty() {
            return Err(RemoteDriverError::InvalidArguments(
                "v42 desktop control requires a non-empty computer_id".to_owned(),
            ));
        }
        let argv = build_control_args(config);
        let target_id = config.target_id();
        let (program, full_args) =
            build_program_and_args(Path::new(&info.path), info.binary_kind, &argv);
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&full_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if std::env::var_os("V42_AGENT_NAME").is_none() {
            cmd.env("V42_AGENT_NAME", "kiki");
        }
        apply_no_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                RemoteDriverError::NotFound(format!(
                    "failed to spawn v42 CLI ({}): {err}",
                    info.path
                ))
            } else {
                RemoteDriverError::ExecutionFailed(format!(
                    "failed to spawn v42 CLI ({}): {err}",
                    info.path
                ))
            }
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            RemoteDriverError::Transport("v42 desktop control child has no stdin".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RemoteDriverError::Transport("v42 desktop control child has no stdout".to_owned())
        })?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let secrets: Arc<StdMutex<SecretRegistry>> =
            Arc::new(StdMutex::new(SecretRegistry::default()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            let registry = Arc::clone(&secrets);
            tokio::spawn(drain_stderr(stderr, tail, registry));
        }
        Self::build_session(
            computer_id.to_owned(),
            target_id,
            stdout,
            stdin,
            Some(child),
            stderr_tail,
            secrets,
            config.open_timeout_ms,
            config.command_timeout_ms,
        )
        .await
    }

    /// Wraps any `AsyncRead + AsyncWrite` pair (e.g. `tokio::io::duplex`) as a
    /// desktop control session and waits for the startup `status` event with the
    /// default open timeout.
    pub async fn from_stdio<R, W>(
        computer_id: impl Into<String>,
        target_id: impl Into<String>,
        reader: R,
        writer: W,
    ) -> Result<Self, RemoteDriverError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::from_stdio_with_timeout(
            computer_id,
            target_id,
            reader,
            writer,
            DEFAULT_CONTROL_OPEN_TIMEOUT_MS,
            DEFAULT_CONTROL_COMMAND_TIMEOUT_MS,
        )
        .await
    }

    /// Like [`V42ControlSession::from_stdio`] with explicit handshake / command
    /// timeouts. Passing `0` selects the generous defaults (45 s), never 1 ms.
    pub async fn from_stdio_with_timeout<R, W>(
        computer_id: impl Into<String>,
        target_id: impl Into<String>,
        reader: R,
        writer: W,
        open_timeout_ms: u64,
        command_timeout_ms: u64,
    ) -> Result<Self, RemoteDriverError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let secrets: Arc<StdMutex<SecretRegistry>> =
            Arc::new(StdMutex::new(SecretRegistry::default()));
        Self::build_session(
            computer_id.into(),
            target_id.into(),
            reader,
            writer,
            None,
            Arc::new(Mutex::new(String::new())),
            secrets,
            open_timeout_ms,
            command_timeout_ms,
        )
        .await
    }

    async fn build_session<R, W>(
        computer_id: String,
        target_id: String,
        reader: R,
        writer: W,
        mut child: Option<tokio::process::Child>,
        stderr_tail: Arc<Mutex<String>>,
        secrets: Arc<StdMutex<SecretRegistry>>,
        open_timeout_ms: u64,
        command_timeout_ms: u64,
    ) -> Result<Self, RemoteDriverError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let open_ms = effective_timeout_ms(open_timeout_ms, DEFAULT_CONTROL_OPEN_TIMEOUT_MS);
        let command_ms = effective_timeout_ms(command_timeout_ms, DEFAULT_CONTROL_COMMAND_TIMEOUT_MS);
        let shared = Arc::new(Mutex::new(ControlShared {
            pending: HashMap::new(),
            handshake: None,
            last_status: None,
            last_clipboard: None,
            closed_reason: None,
            closed_code: None,
        }));
        let (handshake_tx, handshake_rx) = oneshot::channel();
        shared.lock().await.handshake = Some(handshake_tx);
        let task = tokio::spawn(control_reader_loop(
            reader,
            Arc::clone(&shared),
            Arc::clone(&stderr_tail),
            Arc::clone(&secrets),
        ));
        let redact = |text: &str| redact_with(&secrets, text);
        match tokio::time::timeout(Duration::from_millis(open_ms), handshake_rx).await {
            Err(_) => {
                task.abort();
                if let Some(mut child) = child.take() {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(CLOSE_GRACE_WAIT, child.wait()).await;
                }
                Err(RemoteDriverError::Timeout {
                    operation: format!("v42_desktop_control_open:{computer_id}"),
                    timeout_ms: open_ms,
                })
            }
            Ok(Err(_)) => {
                task.abort();
                if let Some(mut child) = child.take() {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(CLOSE_GRACE_WAIT, child.wait()).await;
                }
                Err(RemoteDriverError::Transport(format!(
                    "v42 desktop control reader stopped before handshake on {computer_id}"
                )))
            }
            Ok(Ok(Err(wire))) => {
                task.abort();
                if let Some(mut child) = child.take() {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(CLOSE_GRACE_WAIT, child.wait()).await;
                }
                Err(map_wire_error(&target_id, "open", &wire, &redact))
            }
            Ok(Ok(Ok(_status))) => Ok(Self {
                computer_id,
                target_id,
                shared,
                writer: Mutex::new(Box::new(writer)),
                reader_task: Mutex::new(Some(task)),
                child: Mutex::new(child),
                stderr_tail,
                secrets,
                next_id: AtomicU64::new(0),
                default_timeout_ms: command_ms,
            }),
        }
    }

    fn redact_text(&self, text: &str) -> String {
        redact_with(&self.secrets, text)
    }

    fn register_secret(&self, secret: &str) {
        if let Ok(mut guard) = self.secrets.lock() {
            guard.register(secret);
        }
    }

    #[must_use]
    pub fn computer_id(&self) -> &str {
        &self.computer_id
    }

    #[must_use]
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    /// Latest `{"event":"status",...}` payload received from the CLI.
    pub async fn last_status(&self) -> Option<Value> {
        self.shared.lock().await.last_status.clone()
    }

    /// True/false when `control` is explicitly present in the last status;
    /// `None` when unknown. `control == false` is preserved honestly.
    pub async fn is_control_enabled(&self) -> Option<bool> {
        self.shared
            .lock()
            .await
            .last_status
            .as_ref()
            .and_then(|status| status.get("control"))
            .and_then(Value::as_bool)
    }

    /// Latest clipboard text received via a `{"event":"clipboard","text":...}` event.
    pub async fn last_clipboard(&self) -> Option<String> {
        self.shared.lock().await.last_clipboard.clone()
    }

    /// Bounded tail of child stderr for diagnostics; always redacted.
    pub async fn stderr_tail(&self) -> String {
        let raw = self.stderr_tail.lock().await.clone();
        self.redact_text(&raw)
    }

    /// Session termination reason; always redacted.
    pub async fn closed_reason(&self) -> Option<String> {
        self.shared
            .lock()
            .await
            .closed_reason
            .as_deref()
            .map(|reason| self.redact_text(reason))
    }

    /// Machine-readable terminal code (e.g. peer `bye` code or `desktop_session_ended`).
    pub async fn closed_code(&self) -> Option<String> {
        self.shared
            .lock()
            .await
            .closed_code
            .as_deref()
            .map(|code| self.redact_text(code))
    }

    pub async fn is_closed(&self) -> bool {
        self.shared.lock().await.closed_reason.is_some()
    }

    /// Sends an allowlisted control op with default command timeout.
    pub async fn command(&self, op: &str, params: Value) -> Result<Value, RemoteDriverError> {
        self.command_with_timeout(op, params, 0).await
    }

    /// Sends an allowlisted control op with an explicit response timeout in ms.
    ///
    /// Passing `0` selects the session default timeout (never 1 ms).
    pub async fn command_with_timeout(
        &self,
        op: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, RemoteDriverError> {
        let effective_ms = effective_timeout_ms(timeout_ms, self.default_timeout_ms);
        self.command_with_optional_timeout(
            op,
            params,
            Some(Duration::from_millis(effective_ms)),
        )
        .await
    }

    /// Sends an allowlisted control op with an optional response timeout.
    ///
    /// `None` disables the timeout (waits indefinitely until explicit receipt or
    /// session termination); `Some(Duration::ZERO)` uses the session default.
    pub async fn command_with_optional_timeout(
        &self,
        op: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RemoteDriverError> {
        let clean = sanitize_control_op(op, &params)?;
        let effective_timeout = match timeout {
            None => None,
            Some(duration) if duration.is_zero() => {
                Some(Duration::from_millis(self.default_timeout_ms))
            }
            Some(duration) => Some(duration),
        };
        self.execute_command(op, clean, effective_timeout).await
    }

    async fn execute_command(
        &self,
        op: &str,
        mut clean: Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, RemoteDriverError> {
        let side_effect = is_side_effect_op(op);
        {
            let state = self.shared.lock().await;
            if let Some(reason) = state.closed_reason.as_deref() {
                return Err(RemoteDriverError::TargetStopped {
                    target_id: self.target_id.clone(),
                    reason: self.redact_text(reason),
                });
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        clean.insert("id".to_owned(), Value::from(id));
        if op == "unlock"
            && let Some(password) = clean.get("password").and_then(Value::as_str)
        {
            // Register BEFORE writing so any stderr echo or reply is redacted.
            self.register_secret(password);
        }
        let mut line = serde_json::to_string(&Value::Object(clean)).map_err(|err| {
            RemoteDriverError::Protocol(format!("failed to serialize desktop control op: {err}"))
        })?;
        line.push('\n');
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.shared.lock().await;
            if let Some(reason) = state.closed_reason.as_deref() {
                return Err(RemoteDriverError::TargetStopped {
                    target_id: self.target_id.clone(),
                    reason: self.redact_text(reason),
                });
            }
            state.pending.insert(id, tx);
        }
        let bytes = line.as_bytes();
        let mut written = 0usize;
        let mut write_error: Option<std::io::Error> = None;
        {
            let mut writer = self.writer.lock().await;
            while written < bytes.len() {
                match writer.write(&bytes[written..]).await {
                    Ok(0) => {
                        write_error = Some(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "desktop control stdin closed before write completed",
                        ));
                        break;
                    }
                    Ok(n) => written += n,
                    Err(err) => {
                        write_error = Some(err);
                        break;
                    }
                }
            }
            if write_error.is_none()
                && let Err(err) = writer.flush().await
            {
                write_error = Some(err);
            }
        }
        if let Some(err) = write_error {
            {
                let mut state = self.shared.lock().await;
                state.pending.remove(&id);
            }
            let reason = self.redact_text(&format!(
                "failed to write desktop control op `{op}` after {written} bytes: {err}"
            ));
            if written == 0 || !side_effect {
                return Err(RemoteDriverError::NotDispatched { reason });
            }
            return Err(RemoteDriverError::UnknownDelivery {
                reason,
                completed_steps: 1,
                replay_suppressed: true,
            });
        }
        let reply = match timeout {
            Some(duration) => match tokio::time::timeout(duration, rx).await {
                Ok(reply) => reply,
                Err(_) => {
                    {
                        let mut state = self.shared.lock().await;
                        state.pending.remove(&id);
                    }
                    let _ = self.disconnect().await;
                    let timeout_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                    let reason = self.redact_text(&format!(
                        "v42 desktop control op `{op}` timed out after {timeout_ms}ms before explicit receipt"
                    ));
                    if side_effect {
                        return Err(RemoteDriverError::UnknownDelivery {
                            reason,
                            completed_steps: 1,
                            replay_suppressed: true,
                        });
                    }
                    return Err(RemoteDriverError::Timeout {
                        operation: format!("v42_desktop_control:{op}"),
                        timeout_ms,
                    });
                }
            },
            None => rx.await,
        };
        let redact = |text: &str| self.redact_text(text);
        match reply {
            Ok(PendingReply::WireOk(data)) => Ok(data),
            Ok(PendingReply::WireErr(wire)) => {
                if side_effect && is_post_write_uncertain_session_error(&wire) {
                    let reason = self.redact_text(&format!(
                        "v42 desktop control op `{op}` was written but the remote session ended before confirmation ({}): {}",
                        wire.code, wire.message
                    ));
                    return Err(RemoteDriverError::UnknownDelivery {
                        reason,
                        completed_steps: 1,
                        replay_suppressed: true,
                    });
                }
                Err(map_wire_error(&self.target_id, op, &wire, &redact))
            }
            Ok(PendingReply::Terminated { code, message }) => {
                let reason = self.redact_text(&message);
                if side_effect {
                    return Err(RemoteDriverError::UnknownDelivery {
                        reason: format!(
                            "v42 desktop control op `{op}` was written but the session ended before explicit receipt: {reason}"
                        ),
                        completed_steps: 1,
                        replay_suppressed: true,
                    });
                }
                match code.as_str() {
                    "cli_upgrade_required" | "not_logged_in" | "unauthorized"
                    | "auth_required" | "login_required" | "permission_denied" | "forbidden"
                    | "capability_denied" => Err(map_wire_error(
                        &self.target_id,
                        op,
                        &WireError::new(&code, reason),
                        &redact,
                    )),
                    _ => Err(RemoteDriverError::TargetStopped {
                        target_id: self.target_id.clone(),
                        reason,
                    }),
                }
            }
            Err(_) => {
                let reason = self
                    .redact_text("desktop control session reader stopped before explicit receipt");
                if side_effect {
                    Err(RemoteDriverError::UnknownDelivery {
                        reason,
                        completed_steps: 1,
                        replay_suppressed: true,
                    })
                } else {
                    Err(RemoteDriverError::Transport(reason))
                }
            }
        }
    }

    /// Closes ONLY the local control child / stdio: writes `{"op":"close"}`,
    /// shuts down the local stdin pipe, drops/kills the local child process, and
    /// stops the local reader task. Never invokes any remote seat-closing command.
    pub async fn disconnect(&self) -> Result<(), RemoteDriverError> {
        let should_send_close = {
            let mut state = self.shared.lock().await;
            let was_open = state.closed_reason.is_none();
            if was_open {
                state.closed_reason = Some("local_disconnect".to_owned());
                state.closed_code = Some("local_disconnect".to_owned());
            }
            if was_open {
                if let Some(handshake) = state.handshake.take() {
                    let _ = handshake.send(Err(WireError::new(
                        "desktop_session_closed",
                        "Desktop control session closed locally",
                    )));
                }
                let pending: Vec<_> = state.pending.drain().map(|(_, tx)| tx).collect();
                drop(state);
                for tx in pending {
                    let _ = tx.send(PendingReply::Terminated {
                        code: "desktop_session_closed".to_owned(),
                        message: "Desktop control session closed locally".to_owned(),
                    });
                }
            }
            was_open
        };
        if should_send_close {
            let close_id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let close_line = format!("{{\"id\":{close_id},\"op\":\"close\"}}\n");
            let mut writer = self.writer.lock().await;
            let _ = writer.write_all(close_line.as_bytes()).await;
            let _ = writer.flush().await;
            let _ = writer.shutdown().await;
        }
        if let Some(mut child) = self.child.lock().await.take() {
            if tokio::time::timeout(CLOSE_GRACE_WAIT, child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(CLOSE_GRACE_WAIT, child.wait()).await;
            }
        }
        if let Some(task) = self.reader_task.lock().await.take() {
            task.abort();
        }
        Ok(())
    }

    pub async fn screenshot(&self) -> Result<Value, RemoteDriverError> {
        self.command("screenshot", Value::Object(Map::new())).await
    }

    pub async fn screenshot_to_path(&self, path: &str) -> Result<Value, RemoteDriverError> {
        self.command("screenshot", json!({ "path": path })).await
    }

    pub async fn move_pointer(&self, x: f64, y: f64) -> Result<Value, RemoteDriverError> {
        self.command("move", json!({ "x": x, "y": y })).await
    }

    pub async fn click(&self, x: f64, y: f64) -> Result<Value, RemoteDriverError> {
        self.command("click", json!({ "x": x, "y": y })).await
    }

    pub async fn click_with(
        &self,
        x: f64,
        y: f64,
        button: &str,
        count: u8,
    ) -> Result<Value, RemoteDriverError> {
        self.click_with_modifiers(x, y, button, count, &[]).await
    }

    pub async fn click_with_modifiers(
        &self,
        x: f64,
        y: f64,
        button: &str,
        count: u8,
        modifiers: &[String],
    ) -> Result<Value, RemoteDriverError> {
        let mut params = Map::new();
        params.insert("x".to_owned(), json!(x));
        params.insert("y".to_owned(), json!(y));
        params.insert("button".to_owned(), json!(button));
        params.insert("count".to_owned(), json!(count));
        if !modifiers.is_empty() {
            params.insert("modifiers".to_owned(), json!(modifiers));
        }
        self.command("click", Value::Object(params)).await
    }

    pub async fn drag(
        &self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        button: &str,
        steps: u32,
    ) -> Result<Value, RemoteDriverError> {
        self.command(
            "drag",
            json!({ "x1": x1, "y1": y1, "x2": x2, "y2": y2, "button": button, "steps": steps }),
        )
        .await
    }

    /// Sends a scroll op with official integer `i32` `dx`/`dy`.
    pub async fn scroll(
        &self,
        dx: i32,
        dy: i32,
        at: Option<(f64, f64)>,
    ) -> Result<Value, RemoteDriverError> {
        let mut params = Map::new();
        params.insert("dx".to_owned(), json!(dx));
        params.insert("dy".to_owned(), json!(dy));
        if let Some((x, y)) = at {
            params.insert("x".to_owned(), json!(x));
            params.insert("y".to_owned(), json!(y));
        }
        self.command("scroll", Value::Object(params)).await
    }

    pub async fn key(&self, keys: Value) -> Result<Value, RemoteDriverError> {
        self.command("key", json!({ "keys": keys })).await
    }

    pub async fn type_text(&self, text: &str) -> Result<Value, RemoteDriverError> {
        self.command("type", json!({ "text": text })).await
    }

    pub async fn clipboard_set(&self, text: &str) -> Result<Value, RemoteDriverError> {
        self.command("clipboard_set", json!({ "text": text }))
            .await
    }

    pub async fn clipboard_watch(&self) -> Result<Value, RemoteDriverError> {
        self.command("clipboard_watch", Value::Object(Map::new()))
            .await
    }

    pub async fn select_display(&self, display: u32) -> Result<Value, RemoteDriverError> {
        self.command("select_display", json!({ "display": display }))
            .await
    }

    pub async fn select_window(&self, window: u32) -> Result<Value, RemoteDriverError> {
        self.command("select_window", json!({ "window": window }))
            .await
    }

    /// Sends the `unlock` op. The submitted password is registered in the
    /// session's zeroizing secret registry so it can never leak through errors,
    /// stderr tails, or closed reasons on this or subsequent calls.
    pub async fn unlock(&self, password: &str) -> Result<Value, RemoteDriverError> {
        self.command("unlock", json!({ "password": password })).await
    }

    pub async fn status(&self) -> Result<Value, RemoteDriverError> {
        self.command("status", Value::Object(Map::new())).await
    }
}

fn redact_with(secrets: &Arc<StdMutex<SecretRegistry>>, text: &str) -> String {
    match secrets.lock() {
        Ok(guard) => guard.redact(text),
        Err(poisoned) => poisoned.into_inner().redact(text),
    }
}

async fn control_reader_loop<R>(
    reader: R,
    shared: Arc<Mutex<ControlShared>>,
    stderr_tail: Arc<Mutex<String>>,
    secrets: Arc<StdMutex<SecretRegistry>>,
) where
    R: AsyncRead + Send + Unpin + 'static,
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => {
                terminate_session(
                    &shared,
                    &stderr_tail,
                    &secrets,
                    "desktop_session_ended",
                    None,
                )
                .await;
                break;
            }
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if let Some(event) = msg.get("event").and_then(Value::as_str) {
                    match event {
                        "status" => {
                            let mut state = shared.lock().await;
                            state.last_status = Some(msg.clone());
                            if let Some(handshake) = state.handshake.take() {
                                let _ = handshake.send(Ok(msg));
                            }
                        }
                        "clipboard" => {
                            if let Some(text) = msg.get("text").and_then(Value::as_str) {
                                let mut state = shared.lock().await;
                                state.last_clipboard = Some(text.to_owned());
                            }
                        }
                        "bye" => {
                            let code = msg
                                .get("code")
                                .and_then(Value::as_str)
                                .filter(|value| !value.trim().is_empty())
                                .unwrap_or("desktop_session_ended")
                                .to_owned();
                            let message = msg
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("desktop session ended by peer")
                                .to_owned();
                            terminate_session(&shared, &stderr_tail, &secrets, &code, Some(&message))
                                .await;
                            break;
                        }
                        _ => {}
                    }
                    continue;
                }
                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    let mut state = shared.lock().await;
                    if let Some(tx) = state.pending.remove(&id) {
                        if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                            let data = msg.get("data").cloned().unwrap_or(Value::Null);
                            if data.get("display").is_some_and(Value::is_object) {
                                let current = state
                                    .last_status
                                    .get_or_insert_with(|| Value::Object(Map::new()));
                                if let (Some(current_obj), Some(data_obj)) =
                                    (current.as_object_mut(), data.as_object())
                                {
                                    for (key, value) in data_obj {
                                        current_obj.insert(key.clone(), value.clone());
                                    }
                                }
                            }
                            let _ = tx.send(PendingReply::WireOk(data));
                        } else {
                            let wire = WireError::from_error_value(
                                msg.get("error"),
                                "desktop control op failed",
                            );
                            let _ = tx.send(PendingReply::WireErr(wire));
                        }
                    }
                    continue;
                }
                if msg.get("ok").and_then(Value::as_bool) == Some(false) {
                    let mut state = shared.lock().await;
                    if let Some(handshake) = state.handshake.take() {
                        let wire = WireError::from_error_value(
                            msg.get("error"),
                            "desktop control session failed",
                        );
                        let _ = handshake.send(Err(wire));
                    }
                }
            }
            Err(_) => {
                terminate_session(
                    &shared,
                    &stderr_tail,
                    &secrets,
                    "desktop_session_ended",
                    None,
                )
                .await;
                break;
            }
        }
    }
}

async fn terminate_session(
    shared: &Arc<Mutex<ControlShared>>,
    stderr_tail: &Arc<Mutex<String>>,
    secrets: &Arc<StdMutex<SecretRegistry>>,
    code: &str,
    explicit_message: Option<&str>,
) {
    let message = if let Some(message) = explicit_message {
        redact_with(secrets, message)
    } else {
        let tail = stderr_tail.lock().await.trim().to_owned();
        if tail.is_empty() {
            "Desktop control session ended".to_owned()
        } else {
            redact_with(secrets, &tail)
        }
    };
    let mut state = shared.lock().await;
    if state.closed_reason.is_some() {
        return;
    }
    state.closed_reason = Some(message.clone());
    state.closed_code = Some(code.to_owned());
    if let Some(handshake) = state.handshake.take() {
        let _ = handshake.send(Err(WireError::new(code, message.clone())));
    }
    let pending: Vec<_> = state.pending.drain().map(|(_, tx)| tx).collect();
    drop(state);
    for tx in pending {
        let _ = tx.send(PendingReply::Terminated {
            code: code.to_owned(),
            message: message.clone(),
        });
    }
}

async fn drain_stderr(
    mut stderr: tokio::process::ChildStderr,
    tail: Arc<Mutex<String>>,
    secrets: Arc<StdMutex<SecretRegistry>>,
) {
    use tokio::io::AsyncReadExt;

    let mut buf = [0u8; 1024];
    let mut pending = String::new();
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).into_owned();
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let line = pending.get(..pos).unwrap_or("").to_owned();
                    pending = pending.get(pos + 1..).unwrap_or("").to_owned();
                    push_redacted_line(&tail, &secrets, &line).await;
                }
            }
            Err(_) => break,
        }
    }
    let remainder = pending.trim().to_owned();
    if !remainder.is_empty() {
        push_redacted_line(&tail, &secrets, &remainder).await;
    }
}

async fn push_redacted_line(
    tail: &Arc<Mutex<String>>,
    secrets: &Arc<StdMutex<SecretRegistry>>,
    line: &str,
) {
    let safe = redact_with(secrets, line);
    let mut guard = tail.lock().await;
    guard.push_str(&safe);
    guard.push('\n');
    trim_tail(&mut guard, 4096);
}

fn trim_tail(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = text.len() - max_bytes;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    let tail = text.get(cut..).unwrap_or("").to_owned();
    *text = tail;
}

#[cfg(test)]
mod r3_10_v42_conflict_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn r3_10_distinguishes_human_controlling_from_generic_409_conflict_and_transport_drop() {
        let no_redact = |s: &str| s.to_owned();

        // 1. Explicit 409 + human_controlling -> HumanTakeoverActive (external=true).
        let human_wire = WireError::from_error_value(
            Some(&json!({
                "code": "human_controlling",
                "status": 409,
                "message": "human operator holds desktop control"
            })),
            "fallback",
        );
        assert!(human_wire.is_external_human_lock());
        assert!(!is_post_write_uncertain_session_error(&human_wire));
        let mapped_human = map_wire_error("v42:lab:desk", "click", &human_wire, &no_redact);
        assert!(
            matches!(
                mapped_human,
                RemoteDriverError::HumanTakeoverActive {
                    external: true,
                    ..
                }
            ),
            "expected HumanTakeoverActive, got {mapped_human:?}"
        );

        // 2. Generic HTTP 409 conflict (NOT human_controlling) -> NotDispatched("v42_conflict ..."),
        // MUST NOT be misclassified as HumanTakeoverActive.
        let generic_409 = WireError::from_error_value(
            Some(&json!({
                "code": "resource_conflict",
                "status": 409,
                "message": "concurrent workspace snapshot lock"
            })),
            "fallback",
        );
        assert!(
            !generic_409.is_external_human_lock(),
            "generic 409 resource_conflict must NOT be treated as external human lock"
        );
        assert!(!is_post_write_uncertain_session_error(&generic_409));
        let mapped_conflict = map_wire_error("v42:lab:desk", "click", &generic_409, &no_redact);
        assert!(
            matches!(
                mapped_conflict,
                RemoteDriverError::NotDispatched { ref reason }
                    if reason.starts_with("v42_conflict") && reason.contains("resource_conflict")
            ),
            "generic 409 must map to NotDispatched(v42_conflict), got {mapped_conflict:?}"
        );

        // 2b. Generic HTTP 409 conflict whose free-form body happens to contain `"human"`
        // (e.g. `"conflict"`, empty code, or `"desktop_op_failed"`) MUST NOT be guessed as
        // human takeover!
        for code in ["conflict", "desktop_op_failed", ""] {
            let human_word_409 = WireError::from_error_value(
                Some(&json!({
                    "code": code,
                    "status": 409,
                    "message": "cannot overwrite human-resources document while locked by sync"
                })),
                "fallback",
            );
            assert!(
                !human_word_409.is_external_human_lock(),
                "generic 409 (code={code:?}) containing 'human' in body must NOT be guessed as human takeover"
            );
            let mapped = map_wire_error("v42:lab:desk", "click", &human_word_409, &no_redact);
            assert!(
                matches!(
                    mapped,
                    RemoteDriverError::NotDispatched { ref reason }
                        if reason.starts_with("v42_conflict")
                ),
                "generic 409 with 'human' in body must stay v42_conflict, got {mapped:?}"
            );
        }

        // 3. Structured details with controlledBy=human + active=true -> HumanTakeoverActive.
        let structured_human = WireError::from_error_value(
            Some(&json!({
                "code": "conflict",
                "status": 409,
                "message": "locked",
                "details": { "controlledBy": "human", "takeoverActive": true }
            })),
            "fallback",
        );
        assert!(structured_human.is_external_human_lock());

        // 4. Transport/session termination -> uncertain post-write session error (NOT human lock).
        let drop_wire = WireError::from_error_value(
            Some(&json!({
                "code": "desktop_session_ended",
                "message": "EOF from peer"
            })),
            "fallback",
        );
        assert!(!drop_wire.is_external_human_lock());
        assert!(is_post_write_uncertain_session_error(&drop_wire));
    }
}
