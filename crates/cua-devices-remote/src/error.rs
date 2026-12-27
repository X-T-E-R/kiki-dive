//! Unified error types and credential redaction helpers for `cua-devices-remote`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Scrubs a single secret value and any `KIKI_PVE_TICKET:<hex>` token from an
/// error or log string before it leaves a driver boundary.
#[must_use]
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_owned();
    if let Some(sec) = secret
        && !sec.is_empty()
    {
        out = out.replace(sec, "[REDACTED]");
    }
    redact_pve_ticket_tokens(&out)
}

/// Scrubs all provided secret values and `KIKI_PVE_TICKET:<hex>` tokens.
#[must_use]
pub fn redact_secrets<'a, I>(text: &str, secrets: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = text.to_owned();
    for sec in secrets {
        if !sec.is_empty() {
            out = out.replace(sec, "[REDACTED]");
        }
    }
    redact_pve_ticket_tokens(&out)
}

/// Scrubs explicit secret values, `KIKI_PVE_TICKET:<hex>` tokens, and common
/// echoed credential/token fields (`Authorization: Bearer ...`, `Basic ...`,
/// `"password":"..."`, `access_token=...`, `refresh_token=...`, `api_key=...`,
/// `token=...`, `secret=...`) from untrusted CLI stderr/stdout diagnostics
/// before storing or surfacing them across calls.
#[must_use]
pub fn redact_diagnostic_text<'a, I>(text: &str, secrets: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let out = redact_secrets(text, secrets);
    if !out.contains('\n') {
        return redact_diagnostic_line(&out);
    }
    let mut rendered = String::with_capacity(out.len());
    for chunk in out.split_inclusive('\n') {
        if let Some(line) = chunk.strip_suffix("\r\n") {
            rendered.push_str(&redact_diagnostic_line(line));
            rendered.push_str("\r\n");
        } else if let Some(line) = chunk.strip_suffix('\n') {
            rendered.push_str(&redact_diagnostic_line(line));
            rendered.push('\n');
        } else {
            rendered.push_str(&redact_diagnostic_line(chunk));
        }
    }
    rendered
}

fn redact_diagnostic_line(line: &str) -> String {
    let trimmed = line.trim();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(mut value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        redact_json_value(&mut value);
        if let Ok(serialized) = serde_json::to_string(&value) {
            return serialized;
        }
    }
    redact_plain_diagnostic_text(line)
}

fn redact_plain_diagnostic_text(input: &str) -> String {
    let mut out = redact_auth_headers_and_schemes(input);
    out = redact_sensitive_json_fields(&out);
    out = redact_sensitive_kv_fields(&out);
    out
}

fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_sensitive_key_name(key) {
                    if val.is_string() {
                        *val = serde_json::Value::String("[REDACTED]".to_owned());
                    } else {
                        redact_json_value(val);
                    }
                } else {
                    redact_json_value(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(text) => {
            *text = redact_plain_diagnostic_text(text);
        }
        _ => {}
    }
}

fn is_sensitive_key_name(raw_key: &str) -> bool {
    let lower = raw_key.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    matches!(
        compact.as_str(),
        "password"
            | "passwd"
            | "passphrase"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "authtoken"
            | "bearertoken"
            | "sessiontoken"
            | "secret"
            | "clientsecret"
            | "apikey"
            | "authorization"
            | "proxyauthorization"
            | "cookie"
            | "setcookie"
            | "credential"
            | "credentials"
            | "ticket"
            | "vncpassword"
            | "xapikey"
    ) || compact.ends_with("password")
        || compact.ends_with("passwd")
        || compact.ends_with("token")
        || compact.ends_with("secret")
        || compact.ends_with("apikey")
}

fn redact_auth_headers_and_schemes(input: &str) -> String {
    let mut out = input.to_owned();
    for scheme in ["bearer ", "basic ", "digest "] {
        out = redact_scheme_token(&out, scheme);
    }
    out
}

fn redact_scheme_token(input: &str, scheme_lower: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(scheme_lower) {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel) = lower[pos..].find(scheme_lower) else {
            out.push_str(&input[pos..]);
            break;
        };
        let start = pos + rel;
        let prev_is_ident = start > 0
            && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let after = start + scheme_lower.len();
        if prev_is_ident {
            out.push_str(&input[pos..after]);
            pos = after;
            continue;
        }
        out.push_str(&input[pos..after]);
        let mut cursor = after;
        while cursor < bytes.len() && bytes[cursor] == b' ' {
            out.push(' ');
            cursor += 1;
        }
        while cursor < bytes.len()
            && !bytes[cursor].is_ascii_whitespace()
            && !matches!(bytes[cursor], b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}')
        {
            cursor += 1;
        }
        out.push_str("[REDACTED]");
        pos = cursor;
    }
    out
}

fn redact_sensitive_json_fields(input: &str) -> String {
    if !input.contains('"') || !input.contains(':') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] != b'"' {
            out.push(bytes[pos] as char);
            pos += 1;
            continue;
        }
        let key_open = pos;
        let mut key_end = pos + 1;
        let mut escaped = false;
        while key_end < bytes.len() {
            let b = bytes[key_end];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                break;
            }
            key_end += 1;
        }
        if key_end >= bytes.len() {
            out.push_str(&input[pos..]);
            break;
        }
        let key_name = &input[key_open + 1..key_end];
        let mut cursor = key_end + 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b':' || !is_sensitive_key_name(key_name) {
            out.push_str(&input[key_open..=key_end]);
            pos = key_end + 1;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'"' {
            out.push_str(&input[key_open..=cursor]);
            cursor += 1;
            let mut val_escaped = false;
            while cursor < bytes.len() {
                let b = bytes[cursor];
                cursor += 1;
                if val_escaped {
                    val_escaped = false;
                } else if b == b'\\' {
                    val_escaped = true;
                } else if b == b'"' {
                    break;
                }
            }
            out.push_str("[REDACTED]\"");
            pos = cursor;
        } else {
            out.push_str(&input[key_open..cursor]);
            pos = cursor;
        }
    }
    out
}

fn redact_sensitive_kv_fields(input: &str) -> String {
    if !input.contains('=') && !input.contains(':') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        let b = bytes[pos];
        if !(b.is_ascii_alphabetic() || b == b'_') {
            let ch = input[pos..].chars().next().unwrap_or('\0');
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }
        let key_start = pos;
        let mut key_end = pos;
        while key_end < bytes.len()
            && (bytes[key_end].is_ascii_alphanumeric()
                || bytes[key_end] == b'_'
                || bytes[key_end] == b'-')
        {
            key_end += 1;
        }
        let key_name = &input[key_start..key_end];
        // A JSON object key is followed by a closing `"` before `:`, so
        // `bytes[key_end]` is `b'"'` rather than `b'='` / `b':'`. Only a
        // sensitive key immediately followed by `=` or `:` (including at the
        // start of a quoted string value such as `"access_token=..."`) enters
        // this branch.
        if key_end >= bytes.len()
            || !matches!(bytes[key_end], b'=' | b':')
            || !is_sensitive_key_name(key_name)
        {
            out.push_str(key_name);
            pos = key_end;
            continue;
        }
        let sep = bytes[key_end];
        out.push_str(key_name);
        out.push(sep as char);
        let mut cursor = key_end + 1;
        while cursor < bytes.len() && bytes[cursor] == b' ' {
            out.push(' ');
            cursor += 1;
        }
        if cursor < bytes.len() && (bytes[cursor] == b'"' || bytes[cursor] == b'\'') {
            let quote = bytes[cursor];
            out.push(quote as char);
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor] != quote {
                cursor += 1;
            }
            out.push_str("[REDACTED]");
            if cursor < bytes.len() && bytes[cursor] == quote {
                out.push(quote as char);
                cursor += 1;
            }
            pos = cursor;
        } else {
            // For header-style `Authorization: <scheme> <cred>` or plain `key=val`,
            // scrub the value token; if the value starts with a scheme word followed
            // by another token, scrub both so nothing leaks.
            let val_start = cursor;
            while cursor < bytes.len()
                && !bytes[cursor].is_ascii_whitespace()
                && !matches!(bytes[cursor], b',' | b';' | b'&' | b')' | b']' | b'}' | b'"' | b'\'')
            {
                cursor += 1;
            }
            let first_word = &input[val_start..cursor];
            let is_auth_header = sep == b':'
                && key_name.to_ascii_lowercase().contains("authorization");
            if is_auth_header
                && matches!(
                    first_word.to_ascii_lowercase().as_str(),
                    "bearer" | "basic" | "digest" | "token"
                )
            {
                out.push_str(first_word);
                while cursor < bytes.len() && bytes[cursor] == b' ' {
                    out.push(' ');
                    cursor += 1;
                }
                while cursor < bytes.len()
                    && !bytes[cursor].is_ascii_whitespace()
                    && !matches!(bytes[cursor], b',' | b';' | b'&' | b')' | b']' | b'}' | b'"' | b'\'')
                {
                    cursor += 1;
                }
            }
            out.push_str("[REDACTED]");
            pos = cursor;
        }
    }
    out
}

fn redact_pve_ticket_tokens(input: &str) -> String {
    const PREFIX: &str = "KIKI_PVE_TICKET:";
    if !input.contains(PREFIX) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(PREFIX) {
        out.push_str(&rest[..idx]);
        out.push_str(PREFIX);
        out.push_str("[REDACTED]");
        let after = &rest[idx + PREFIX.len()..];
        let hex_len = after
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        rest = &after[hex_len..];
    }
    out.push_str(rest);
    out
}

/// Structured capability snapshot attached to `UnicodeInputUnsupported`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnicodeCapabilityDetail {
    pub rfb_extended_clipboard_negotiated: bool,
    pub vdagent_configured: bool,
    pub vdagent_connected: bool,
    pub unicode_clipboard: bool,
    pub guest_agent: bool,
    pub clipboard: bool,
}

/// Unified error surface for remote drivers.
///
/// Every variant guarantees no raw password, VNC ticket, or pairing code is
/// embedded in its formatted message.
#[derive(Debug, Error)]
pub enum RemoteDriverError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("binary or tool not found: {0}")]
    NotFound(String),

    #[error("cli upgrade required: {message}")]
    CliUpgradeRequired { message: String, bin_path: Option<String> },

    #[error("authentication required for {target_id}: {message}")]
    AuthRequired { target_id: String, message: String },

    #[error("authentication failed for {target_id}: {message}")]
    AuthFailed { target_id: String, message: String },

    #[error("human takeover active on {target_id} (external={external}): {reason}")]
    HumanTakeoverActive {
        target_id: String,
        external: bool,
        reason: String,
    },

    #[error("operation unsupported: {0}")]
    Unsupported(String),

    #[error("unicode input unsupported on {target_id}: {reason}")]
    UnicodeInputUnsupported {
        target_id: String,
        reason: String,
        capabilities: UnicodeCapabilityDetail,
    },

    #[error("action not dispatched (safe to switch transport after invalidating geometry): {reason}")]
    NotDispatched { reason: String },

    #[error("non-idempotent transport failure after wire write (replay suppressed, completed_steps={completed_steps}): {reason}")]
    UnknownDelivery {
        reason: String,
        completed_steps: usize,
        replay_suppressed: bool,
    },

    #[error("window focus or foreground check failed for hwnd={hwnd:#x}: {reason}")]
    FocusFailed {
        hwnd: isize,
        foreground_hwnd: isize,
        reason: String,
    },

    #[error("UIPI elevation blocks input to hwnd={hwnd:#x}: {reason}")]
    UipiBlocked { hwnd: isize, reason: String },

    #[error("captured frame is occluded and cannot represent remote content: {0}")]
    OccludedCapture(String),

    #[error("operation '{operation}' cancelled")]
    Cancelled { operation: String },

    #[error("operation '{operation}' timed out after {timeout_ms}ms")]
    Timeout { operation: String, timeout_ms: u64 },

    #[error("target stopped or unavailable ({target_id}): {reason}")]
    TargetStopped { target_id: String, reason: String },

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("execution failed: {0}")]
    ExecutionFailed(String),
}

impl RemoteDriverError {
    /// Returns true when the error happened strictly before any non-idempotent
    /// input byte hit the transport wire.
    #[must_use]
    pub fn is_not_dispatched(&self) -> bool {
        matches!(
            self,
            Self::NotDispatched { .. }
                | Self::InvalidArguments(_)
                | Self::AuthRequired { .. }
                | Self::AuthFailed { .. }
                | Self::TargetStopped { .. }
                | Self::UnicodeInputUnsupported { .. }
                | Self::HumanTakeoverActive { .. }
                | Self::Unsupported(_)
        )
    }

    /// Returns true when bytes may already have reached the remote peer so
    /// automatic replay MUST be suppressed.
    #[must_use]
    pub fn is_unknown_delivery(&self) -> bool {
        matches!(self, Self::UnknownDelivery { .. })
    }
}
