//! Asynchronous redacted session recorder (`--trace` / session bundle).
//!
//! Ported from `OpenDive/src/core/recorder.rs` (MIT): a dedicated writer thread
//! (`mpsc::channel` + `BufWriter`) keeps JSONL trace I/O off the live WebRTC,
//! frame-pump, and command-execution threads. Every recorded value — session
//! metadata, events, inbound/outbound DataChannel payloads, command execution
//! records, and the final summary — is recursively redacted so API keys,
//! `Bearer` tokens, `Authorization` headers, and other credentials never reach
//! disk.
//!
//! Trace lines are written in a unified JSONL shape accepted by both
//! `freefall`'s `Trace` consumers and `OpenDive`'s recorder consumers:
//!
//! - Event lines: `{"seq", "t_ms", "ntp_ms", "video_frame_idx", "kind", "data"}`
//! - DataChannel lines: `{"seq", "t_ms", "ntp_ms", "ts", "video_frame_idx",
//!   "dir": "in"|"out", "kind": "dc.recv"|"dc.send", "event", "data"}`
//!
//! `manifest.json` records session metadata, trace file name, timestamps,
//! `event_count`, `video_frames`, and the redacted final summary.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::protocol::wall_ntp_ms;

/// Replacement text written in place of every redacted secret.
pub const REDACTED: &str = "[REDACTED]";

/// Object key fragments whose values are always replaced with [`REDACTED`]
/// (unless null or boolean). A `"token"` fragment is ignored for recognized
/// token-usage counter keys (`input_tokens`, `output_tokens`, `total_tokens`,
/// `prompt_token_count`, `input_token_details`, `max_tokens`, ...), which carry
/// numeric telemetry rather than credentials.
const SENSITIVE_KEY_FRAGMENTS: [&str; 13] = [
    "authorization",
    "api_key",
    "api-key",
    "apikey",
    "x-api-key",
    "token",
    "secret",
    "password",
    "passwd",
    "cookie",
    "credential",
    "private_key",
    "private-key",
];

/// Session metadata persisted in `manifest.json`.
///
/// Ported from `OpenDive/src/core/recorder.rs` `SessionMeta` (MIT) and adapted
/// for Skydive sessions (`endpoint`, `media_mode`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionMeta {
    pub endpoint: String,
    pub media_mode: String,
    pub prompt: String,
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub frame_width: i32,
    pub frame_height: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    pub screen_width: i32,
    pub screen_height: i32,
    pub session_id: Option<String>,
}

/// Replaces explicit secrets, `Bearer`/`Authorization` credentials, token
/// prefixes (`sk-`, `cpr-`, `eyJ...`), and sensitive key/value fragments.
///
/// Every non-empty secret of at least 4 bytes is replaced verbatim first. The
/// remaining pattern pass is a single left-to-right scan that:
/// - scrubs `Bearer <token>` (case-insensitive) to `Bearer [REDACTED]`;
/// - scrubs `sk-...` / `cpr-...` / `eyJ...` (JWT-like tokens) to `[REDACTED]`;
/// - scrubs `authorization=...`, `api_key=...`, `token=...` header/query
///   fragments (including quoted JSON-style `"token": "..."` fragments).
#[must_use]
pub fn redact_string(input: &str, secrets: &[String]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = input.to_owned();
    let mut candidates: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|secret| secret.len() >= 4)
        .collect();
    // Replace longer secrets first so a shorter secret that is a substring
    // cannot split a longer one and leave its suffix behind.
    candidates.sort_unstable_by(|left, right| right.len().cmp(&left.len()));
    for candidate in candidates {
        out = out.replace(candidate, REDACTED);
    }
    scrub_patterns(&out)
}

/// Recursively redacts JSON values before they are written to disk.
///
/// Object keys whose lowercase name contains any sensitive fragment
/// (`authorization`, `api_key`, `apikey`, `x-api-key`, `token`, `secret`,
/// `password`, `passwd`, `cookie`, `credential`, `private_key`) have their
/// value replaced with [`REDACTED`] unless the value is null or boolean. All
/// other strings — including nested object keys and array elements — are
/// scrubbed with [`redact_string`].
#[must_use]
pub fn redact_value(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::Object(map) => {
            let mut redacted = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                let safe_key = redact_string(key, secrets);
                if is_sensitive_key(key) {
                    let replacement = match item {
                        Value::Null | Value::Bool(_) => item.clone(),
                        // Numeric values on token-named keys are usage counters,
                        // never credentials (strings/objects still get redacted).
                        Value::Number(_) if key.to_ascii_lowercase().contains("token") => {
                            item.clone()
                        }
                        _ => Value::String(REDACTED.to_owned()),
                    };
                    redacted.insert(safe_key, replacement);
                } else {
                    redacted.insert(safe_key, redact_value(item, secrets));
                }
            }
            Value::Object(redacted)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| redact_value(item, secrets)).collect())
        }
        Value::String(text) => Value::String(redact_string(text, secrets)),
        other => other.clone(),
    }
}

/// Recognizes token-usage telemetry keys (`input_tokens`, `output_tokens`,
/// `total_tokens`, `cached_tokens`, `reasoning_tokens`, `prompt_token_count`,
/// `candidates_token_count`, `audio_tokens`, `text_tokens`, `image_tokens`,
/// `input_token_details`, `output_token_details`, `max_tokens`, camelCase
/// variants, ...). These hold numeric counts and must never be redacted as
/// credentials.
fn is_token_usage_key(key: &str) -> bool {
    const USAGE_STEMS: [&str; 46] = [
        "input",
        "output",
        "total",
        "cached",
        "cachedinput",
        "cacheread",
        "cachewrite",
        "cachecreation",
        "cachecreationinput",
        "cachereadinput",
        "cachehit",
        "cachemiss",
        "cachedcontent",
        "promptcachehit",
        "promptcachemiss",
        "tooluseprompt",
        "reasoning",
        "thought",
        "thoughts",
        "audio",
        "text",
        "image",
        "video",
        "prompt",
        "completion",
        "candidate",
        "candidates",
        "billable",
        "credits",
        "max",
        "maxoutput",
        "maxinput",
        "maxcompletion",
        "maxprompt",
        "maxcontext",
        "context",
        "tool",
        "function",
        "request",
        "response",
        "system",
        "user",
        "assistant",
        "thinking",
        "generated",
        "encoded",
    ];
    let lower = key.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-' | ' '))
        .collect();
    if compact.contains("tokencount")
        || compact.contains("tokenscount")
        || compact.contains("tokendetails")
        || compact.contains("tokensdetails")
        || compact.contains("tokenusage")
        || compact.contains("tokensusage")
    {
        return true;
    }
    for suffix in ["_tokens", "-tokens", "tokens"] {
        if let Some(stem) = lower.strip_suffix(suffix) {
            let stem_compact: String = stem
                .chars()
                .filter(|ch| !matches!(ch, '_' | '-' | ' '))
                .collect();
            if USAGE_STEMS.contains(&stem_compact.as_str()) {
                return true;
            }
        }
    }
    false
}

fn is_sensitive_key(key: &str) -> bool {
    if is_token_usage_key(key) {
        return false;
    }
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_FRAGMENTS
        .iter()
        .any(|fragment| lower.contains(fragment))
}

/// Extracts the full `[A-Za-z0-9_-]` key word surrounding a matched fragment
/// in raw text so usage counter keys embedded in strings are not scrubbed.
fn key_word_lower(bytes: &[u8], pos: usize, matched_len: usize) -> String {
    let is_key_char = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    let mut start = pos;
    while start > 0 && is_key_char(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + matched_len;
    while end < bytes.len() && is_key_char(bytes[end]) {
        end += 1;
    }
    String::from_utf8_lossy(&bytes[start..end]).to_ascii_lowercase()
}

fn is_horizontal_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn is_strong_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b','
            | b';'
            | b')'
            | b']'
            | b'}'
            | b'&'
            | b'#'
            | b'<'
            | b'>'
    )
}

fn at_key_boundary(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric()
}

fn eq_ignore_ascii(bytes: &[u8], pos: usize, needle: &[u8]) -> bool {
    bytes.len().saturating_sub(pos) >= needle.len()
        && bytes[pos..pos + needle.len()].eq_ignore_ascii_case(needle)
}

fn starts_with_redacted(bytes: &[u8], pos: usize) -> bool {
    bytes.len().saturating_sub(pos) >= REDACTED.len()
        && bytes[pos..pos + REDACTED.len()] == *REDACTED.as_bytes()
}

fn consume_api_token(bytes: &[u8], mut pos: usize) -> usize {
    let mut last_good = pos;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            pos += 1;
            last_good = pos;
        } else if byte == b'.' || byte == b'+' || byte == b'/' {
            let next_is_token = pos + 1 < bytes.len()
                && (bytes[pos + 1].is_ascii_alphanumeric()
                    || matches!(bytes[pos + 1], b'-' | b'_' | b'.' | b'+' | b'/'));
            if next_is_token {
                pos += 1;
                last_good = pos;
            } else {
                break;
            }
        } else if byte == b'=' && pos > last_good {
            pos += 1;
            last_good = pos;
        } else {
            break;
        }
    }
    last_good
}

fn consume_credential_token(bytes: &[u8], start: usize) -> usize {
    let mut pos = start;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if byte.is_ascii_whitespace() || is_strong_delimiter(byte) {
            break;
        }
        pos += 1;
    }
    pos
}

fn auth_scheme_prefix(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut scheme_end = start;
    while scheme_end < bytes.len() && bytes[scheme_end].is_ascii_alphabetic() {
        scheme_end += 1;
    }
    if scheme_end == start {
        return None;
    }
    let scheme = &bytes[start..scheme_end];
    let is_scheme = scheme.eq_ignore_ascii_case(b"bearer")
        || scheme.eq_ignore_ascii_case(b"basic")
        || scheme.eq_ignore_ascii_case(b"token")
        || scheme.eq_ignore_ascii_case(b"digest");
    if !is_scheme {
        return None;
    }
    if scheme_end >= bytes.len() || !is_horizontal_space(bytes[scheme_end]) {
        return None;
    }
    let mut token_start = scheme_end;
    while token_start < bytes.len() && is_horizontal_space(bytes[token_start]) {
        token_start += 1;
    }
    if token_start == scheme_end
        || token_start >= bytes.len()
        || is_strong_delimiter(bytes[token_start])
    {
        return None;
    }
    Some((scheme_end, token_start))
}

fn try_redact_key_fragment(bytes: &[u8], pos: usize, out: &mut Vec<u8>) -> Option<usize> {
    if !at_key_boundary(bytes, pos) {
        return None;
    }
    for key in SENSITIVE_KEY_FRAGMENTS {
        if !eq_ignore_ascii(bytes, pos, key.as_bytes()) {
            continue;
        }
        if key == "token"
            && is_token_usage_key(&key_word_lower(bytes, pos, key.len()))
        {
            continue;
        }
        let mut cursor = pos + key.len();
        // Allow longer key names that contain a sensitive fragment
        // (`secret_key=`, `authorization_header:`).
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'_' | b'-'))
        {
            cursor += 1;
        }
        // Allow a closing quote on a JSON-style key embedded in a raw string.
        if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
            cursor += 1;
        }
        while cursor < bytes.len() && is_horizontal_space(bytes[cursor]) {
            cursor += 1;
        }
        if cursor >= bytes.len() || !matches!(bytes[cursor], b':' | b'=') {
            continue;
        }
        let mut value_start = cursor + 1;
        while value_start < bytes.len() && is_horizontal_space(bytes[value_start]) {
            value_start += 1;
        }
        out.extend_from_slice(&bytes[pos..value_start]);

        // Quoted value: `"token": "secret"`.
        if value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'') {
            let quote = bytes[value_start];
            out.push(quote);
            let content_start = value_start + 1;
            let mut end = content_start;
            while end < bytes.len() {
                if bytes[end] == quote && (end == content_start || bytes[end - 1] != b'\\') {
                    break;
                }
                end += 1;
            }
            out.extend_from_slice(REDACTED.as_bytes());
            if end < bytes.len() {
                out.push(quote);
                return Some(end + 1);
            }
            return Some(end);
        }

        if value_start >= bytes.len() || is_strong_delimiter(bytes[value_start]) {
            return Some(value_start);
        }
        if starts_with_redacted(bytes, value_start) {
            out.extend_from_slice(REDACTED.as_bytes());
            return Some(value_start + REDACTED.len());
        }
        if let Some((scheme_end, token_start)) = auth_scheme_prefix(bytes, value_start) {
            let scheme = &bytes[value_start..scheme_end];
            if scheme.eq_ignore_ascii_case(b"bearer") {
                out.extend_from_slice(b"Bearer");
            } else {
                out.extend_from_slice(scheme);
            }
            out.extend_from_slice(&bytes[scheme_end..token_start]);
            if starts_with_redacted(bytes, token_start) {
                out.extend_from_slice(REDACTED.as_bytes());
                return Some(token_start + REDACTED.len());
            }
            let token_end = consume_credential_token(bytes, token_start);
            out.extend_from_slice(REDACTED.as_bytes());
            return Some(token_end);
        }
        let end = consume_credential_token(bytes, value_start);
        if end > value_start {
            out.extend_from_slice(REDACTED.as_bytes());
        }
        return Some(end);
    }
    None
}

fn try_redact_bearer(bytes: &[u8], pos: usize, out: &mut Vec<u8>) -> Option<usize> {
    if !at_key_boundary(bytes, pos) || !eq_ignore_ascii(bytes, pos, b"bearer") {
        return None;
    }
    let after_word = pos + 6;
    if after_word >= bytes.len() || !is_horizontal_space(bytes[after_word]) {
        return None;
    }
    let mut token_start = after_word;
    while token_start < bytes.len() && is_horizontal_space(bytes[token_start]) {
        token_start += 1;
    }
    if token_start >= bytes.len() || is_strong_delimiter(bytes[token_start]) {
        return None;
    }
    if starts_with_redacted(bytes, token_start) {
        out.extend_from_slice(b"Bearer ");
        out.extend_from_slice(REDACTED.as_bytes());
        return Some(token_start + REDACTED.len());
    }
    let token_end = consume_credential_token(bytes, token_start);
    if token_end <= token_start {
        return None;
    }
    out.extend_from_slice(b"Bearer ");
    out.extend_from_slice(REDACTED.as_bytes());
    Some(token_end)
}

fn try_redact_token_prefix(bytes: &[u8], pos: usize, out: &mut Vec<u8>) -> Option<usize> {
    if !at_key_boundary(bytes, pos) {
        return None;
    }
    let prefix_len = if eq_ignore_ascii(bytes, pos, b"cpr-") {
        4
    } else if eq_ignore_ascii(bytes, pos, b"sk-") {
        3
    } else if bytes.len().saturating_sub(pos) >= 3 && bytes[pos..pos + 3] == b"eyJ"[..] {
        3
    } else {
        return None;
    };
    let body_start = pos + prefix_len;
    let body_end = consume_api_token(bytes, body_start);
    if body_end <= body_start {
        return None;
    }
    out.extend_from_slice(REDACTED.as_bytes());
    Some(body_end)
}

fn scrub_patterns(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        if let Some(next) = try_redact_key_fragment(bytes, pos, &mut out) {
            pos = next;
            continue;
        }
        if let Some(next) = try_redact_bearer(bytes, pos, &mut out) {
            pos = next;
            continue;
        }
        if let Some(next) = try_redact_token_prefix(bytes, pos, &mut out) {
            pos = next;
            continue;
        }
        out.push(bytes[pos]);
        pos += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| REDACTED.to_owned())
}

fn normalize_secrets(secrets: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    for secret in secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 && !normalized.iter().any(|existing| existing == trimmed) {
            normalized.push(trimmed.to_owned());
        }
    }
    normalized
}

fn redact_meta(meta: &SessionMeta, secrets: &[String]) -> SessionMeta {
    SessionMeta {
        endpoint: redact_string(&meta.endpoint, secrets),
        media_mode: redact_string(&meta.media_mode, secrets),
        prompt: redact_string(&meta.prompt, secrets),
        model: redact_string(&meta.model, secrets),
        reasoning: redact_string(&meta.reasoning, secrets),
        fps: meta.fps,
        frame_width: meta.frame_width,
        frame_height: meta.frame_height,
        screen_origin_x: meta.screen_origin_x,
        screen_origin_y: meta.screen_origin_y,
        screen_width: meta.screen_width,
        screen_height: meta.screen_height,
        session_id: meta
            .session_id
            .as_deref()
            .map(|session_id| redact_string(session_id, secrets)),
    }
}

fn project_datachannel_event_for_trace(event: &Value) -> Value {
    let Some(obj) = event.as_object() else {
        return event.clone();
    };
    let Some(event_type) = super::protocol::canonical_event_type(event) else {
        return event.clone();
    };
    match event_type {
        "tool.call" => {
            let args_bytes = obj.get("arguments").map_or(0usize, |v| match v {
                Value::String(s) => s.len(),
                other => other.to_string().len(),
            });
            json!({
                "type": "tool.call",
                "event_id": obj.get("event_id").cloned().unwrap_or(Value::Null),
                "call_id": obj.get("call_id").cloned().unwrap_or(Value::Null),
                "name": obj.get("name").cloned().unwrap_or(Value::Null),
                "arguments_bytes": args_bytes,
                "arguments": REDACTED,
            })
        }
        "tool.result.submit" => {
            let output_bytes = obj
                .get("output")
                .map(|v| match v {
                    Value::String(s) => s.len(),
                    other => other.to_string().len(),
                })
                .or_else(|| obj.get("result").map(|v| v.to_string().len()))
                .unwrap_or(0usize);
            json!({
                "type": "tool.result.submit",
                "event_id": obj.get("event_id").cloned().unwrap_or(Value::Null),
                "call_id": obj.get("call_id").cloned().unwrap_or(Value::Null),
                "status": obj.get("status").cloned().unwrap_or(Value::Null),
                "output_bytes": output_bytes,
                "output": REDACTED,
            })
        }
        _ => event.clone(),
    }
}

enum RecMsg {
    Event {
        t_ms: u64,
        ntp_ms: i64,
        video_frame_idx: u64,
        kind: &'static str,
        data: Value,
    },
    DataChannel {
        t_ms: u64,
        ntp_ms: i64,
        ts: f64,
        video_frame_idx: u64,
        dir: &'static str,
        kind: &'static str,
        data: Value,
    },
    SetMeta {
        session_id: Option<String>,
    },
    Finalize(Value),
}

/// Full-lifecycle asynchronous session recorder.
///
/// All disk writes happen on a dedicated writer thread so live WebRTC,
/// frame-pump, and command-execution callers never block on file I/O.
pub struct SessionRecorder {
    trace_path: PathBuf,
    manifest_path: PathBuf,
    events_file_name: String,
    started_instant: Instant,
    video_frame_counter: AtomicU64,
    secrets: Vec<String>,
    tx: Mutex<Option<mpsc::Sender<RecMsg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    write_error: Arc<Mutex<Option<String>>>,
    /// Shared OS file lock on `<trace_path>.lock` held for the lifetime of the
    /// open recorder (identical semantics to `SessionStore::is_active_writer`)
    /// so cross-process readers and cleanup can detect live SkyDive writers.
    writer_lock: Mutex<Option<File>>,
}

fn skydive_writer_lock_path(trace_path: &Path) -> PathBuf {
    let mut path = trace_path.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

fn acquire_skydive_writer_lock(trace_path: &Path) -> Result<File, String> {
    let lock_path = skydive_writer_lock_path(trace_path);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path).map_err(|err| {
        format!(
            "Failed creating trace writer lock {}: {err}",
            lock_path.display()
        )
    })?;
    file.lock_shared().map_err(|err| {
        format!(
            "Failed locking trace writer sidecar {}: {err}",
            lock_path.display()
        )
    })?;
    restrict_permissions(&lock_path);
    Ok(file)
}

fn isolated_manifest_path(trace_path: &Path) -> PathBuf {
    let manifest_name = match trace_path.file_stem().and_then(|s| s.to_str()) {
        Some(stem) if !stem.is_empty() => format!("{stem}.manifest.json"),
        _ => {
            let base = trace_path
                .file_name()
                .map_or_else(|| "trace".to_owned(), |n| n.to_string_lossy().into_owned());
            format!("{base}.manifest.json")
        }
    };
    match trace_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => parent.join(manifest_name),
        None => PathBuf::from(manifest_name),
    }
}

fn ensure_isolated_manifest_writable(
    manifest_path: &Path,
    events_file_name: &str,
) -> Result<(), String> {
    let meta = match fs::symlink_metadata(manifest_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "Failed inspecting derived manifest {}: {err}",
                manifest_path.display()
            ));
        }
    };
    if !meta.is_file() {
        return Err(format!(
            "Refusing to overwrite derived manifest {} because it is not a regular file",
            manifest_path.display()
        ));
    }
    let raw = fs::read_to_string(manifest_path).map_err(|err| {
        format!(
            "Refusing to overwrite existing manifest {} because it could not be read: {err}",
            manifest_path.display()
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        format!(
            "Refusing to overwrite existing non-Skydive manifest {} (invalid JSON: {err})",
            manifest_path.display()
        )
    })?;
    let format_ok = parsed.get("format").and_then(Value::as_str) == Some("rustcua-skydive-session");
    let events_owner = parsed
        .get("files")
        .and_then(|files| files.get("events"))
        .and_then(Value::as_str);
    if format_ok && events_owner == Some(events_file_name) {
        return Ok(());
    }
    Err(format!(
        "Refusing to overwrite existing manifest {} (belongs to {:?}, not Skydive trace {:?})",
        manifest_path.display(),
        events_owner,
        events_file_name
    ))
}

impl SessionRecorder {
    /// Records a JSONL trace directly to `trace_path` (truncating any existing
    /// file) and writes an isolated per-trace companion manifest
    /// (`<stem>.manifest.json`) in the same directory without touching any
    /// unrelated `manifest.json` or other trace manifests.
    ///
    /// Fails closed before touching either file when the derived
    /// `<stem>.manifest.json` already exists and does not belong to this exact
    /// trace filename.
    ///
    /// Creates missing parent directories and restricts file permissions to
    /// `0o600` on Unix.
    pub fn start_trace_file(
        trace_path: &Path,
        meta: SessionMeta,
        secrets: Vec<String>,
    ) -> Result<Arc<Self>, String> {
        let parent = trace_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "Failed creating trace directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        let manifest_path = isolated_manifest_path(trace_path);
        let events_file_name = trace_path.file_name().map_or_else(
            || "events.jsonl".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        ensure_isolated_manifest_writable(&manifest_path, &events_file_name)?;
        let started_unix_ms = now_unix_ms();
        Self::start_at(
            trace_path.to_path_buf(),
            manifest_path,
            events_file_name,
            meta,
            secrets,
            started_unix_ms,
        )
    }

    /// Creates `session_<YYYYMMDD_HHMMSS>_<8hex>/` under `base_dir` containing
    /// `events.jsonl` and `manifest.json`.
    pub fn start_bundle(
        base_dir: &Path,
        meta: SessionMeta,
        secrets: Vec<String>,
    ) -> Result<Arc<Self>, String> {
        let started_unix_ms = now_unix_ms();
        let stamp = format_utc_stamp(started_unix_ms / 1000);
        let simple = Uuid::new_v4().simple().to_string();
        let short_id = simple.get(..8).unwrap_or(simple.as_str()).to_owned();
        let dir = base_dir.join(format!("session_{stamp}_{short_id}"));
        fs::create_dir_all(&dir).map_err(|err| {
            format!(
                "Failed creating session recorder dir {}: {err}",
                dir.display()
            )
        })?;
        let trace_path = dir.join("events.jsonl");
        let manifest_path = dir.join("manifest.json");
        Self::start_at(
            trace_path,
            manifest_path,
            "events.jsonl".to_owned(),
            meta,
            secrets,
            started_unix_ms,
        )
    }

    fn start_at(
        trace_path: PathBuf,
        manifest_path: PathBuf,
        events_file_name: String,
        meta: SessionMeta,
        secrets: Vec<String>,
        started_unix_ms: u64,
    ) -> Result<Arc<Self>, String> {
        let secrets = normalize_secrets(secrets);
        let meta = redact_meta(&meta, &secrets);
        let started_ntp_ms = wall_ntp_ms();

        let mut open = OpenOptions::new();
        open.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let trace_file = open.open(&trace_path).map_err(|err| {
            format!(
                "Failed creating trace file {}: {err}",
                trace_path.display()
            )
        })?;
        restrict_permissions(&trace_path);
        let writer_lock = acquire_skydive_writer_lock(&trace_path)?;

        write_manifest(
            &manifest_path,
            &meta,
            started_unix_ms,
            started_ntp_ms,
            None,
            &events_file_name,
            0,
            0,
            None,
        )
        .map_err(|err| {
            format!(
                "Failed writing manifest {}: {err}",
                manifest_path.display()
            )
        })?;

        let (tx, rx) = mpsc::channel::<RecMsg>();
        let manifest_path_w = manifest_path.clone();
        let events_file_name_w = events_file_name.clone();
        let write_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let write_error_w = Arc::clone(&write_error);
        let worker = thread::Builder::new()
            .name("skydive-recorder".to_owned())
            .spawn(move || {
                run_writer(
                    manifest_path_w,
                    events_file_name_w,
                    meta,
                    started_unix_ms,
                    started_ntp_ms,
                    trace_file,
                    rx,
                    write_error_w,
                );
            })
            .map_err(|err| format!("Failed spawning recorder writer thread: {err}"))?;

        Ok(Arc::new(Self {
            trace_path,
            manifest_path,
            events_file_name,
            started_instant: Instant::now(),
            video_frame_counter: AtomicU64::new(0),
            secrets,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
            write_error,
            writer_lock: Mutex::new(Some(writer_lock)),
        }))
    }

    /// Sidecar lock path (`<trace_path>.lock`) used for OS-enforced cross-process
    /// writer liveness without locking the `.jsonl` trace file itself.
    #[must_use]
    pub fn writer_lock_path(trace_path: &Path) -> PathBuf {
        skydive_writer_lock_path(trace_path)
    }

    /// Returns `true` if a live `SessionRecorder` (in this process or any other
    /// OS process) currently holds the shared OS lock on `<trace_path>.lock`.
    /// Never creates, modifies, or deletes files on disk.
    #[must_use]
    pub fn is_active_skydive_writer(trace_path: &Path) -> bool {
        let lock_path = skydive_writer_lock_path(trace_path);
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
            // Windows ERROR_SHARING_VIOLATION (32) indicates an active conflicting handle.
            Err(err) => return err.raw_os_error() == Some(32),
        };
        match file.try_lock() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(_)) => false,
        }
    }

    fn release_writer_lock(&self) {
        if let Ok(mut guard) = self.writer_lock.lock() {
            let _ = guard.take();
        }
    }

    /// Path of the JSONL trace being written.
    #[must_use]
    pub fn trace_path(&self) -> &Path {
        &self.trace_path
    }

    /// Path of the sibling `manifest.json` being written.
    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Basename recorded under `manifest.files.events`.
    #[must_use]
    pub fn events_file_name(&self) -> &str {
        &self.events_file_name
    }

    /// Number of video frames pushed so far.
    #[must_use]
    pub fn current_video_frame_idx(&self) -> u64 {
        self.video_frame_counter.load(Ordering::Relaxed)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_instant.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn send(&self, msg: RecMsg) {
        if let Ok(guard) = self.tx.lock()
            && let Some(sender) = guard.as_ref()
        {
            let _ = sender.send(msg);
        }
    }

    fn send_event(&self, kind: &'static str, data: Value, video_frame_idx: u64) {
        let redacted = redact_value(&data, &self.secrets);
        self.send(RecMsg::Event {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            video_frame_idx,
            kind,
            data: redacted,
        });
    }

    /// Updates the recorded `session_id` in `manifest.json`.
    pub fn update_meta(&self, session_id: Option<String>) {
        let redacted = session_id
            .as_deref()
            .map(|session_id| redact_string(session_id, &self.secrets));
        self.send(RecMsg::SetMeta { session_id: redacted });
    }

    /// Records a generic lifecycle/metadata event after recursive redaction.
    pub fn record_event(&self, kind: &'static str, data: Value) {
        let frame_idx = self.current_video_frame_idx();
        self.send_event(kind, data, frame_idx);
    }

    /// Records a unified inbound DataChannel line carrying both `freefall`
    /// (`dir: "in"`, `event`, `ts`) and `OpenDive` (`kind: "dc.recv"`,
    /// `data`) fields after recursive redaction.
    ///
    /// Sensitive `tool.call` argument bodies are projected to metadata-only
    /// digests so user prompts, credentials, or files passed into tools never
    /// leak verbatim into the session trace.
    pub fn record_inbound(&self, event: &Value) {
        let projected = project_datachannel_event_for_trace(event);
        let redacted = redact_value(&projected, &self.secrets);
        self.send(RecMsg::DataChannel {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            ts: now_unix_secs_f64(),
            video_frame_idx: self.current_video_frame_idx(),
            dir: "in",
            kind: "dc.recv",
            data: redacted,
        });
    }

    /// Records a unified outbound DataChannel line after recursive redaction.
    ///
    /// Sensitive `tool.result.submit` outputs are projected to metadata-only
    /// digests (status, call_id, byte length) so tool payloads do not leak
    /// verbatim into trace logs.
    pub fn record_outbound(&self, event: &Value) {
        let projected = project_datachannel_event_for_trace(event);
        let redacted = redact_value(&projected, &self.secrets);
        self.send(RecMsg::DataChannel {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            ts: now_unix_secs_f64(),
            video_frame_idx: self.current_video_frame_idx(),
            dir: "out",
            kind: "dc.send",
            data: redacted,
        });
    }

    /// Increments the video frame counter and records lightweight frame
    /// metadata. Raw pixel blobs are never written to the trace.
    pub fn record_frame_pushed(
        &self,
        observation_id: u64,
        width: u32,
        height: u32,
        bounds: [i32; 4],
        is_baseline: bool,
    ) {
        self.record_frame_pushed_with_timings(
            observation_id,
            width,
            height,
            bounds,
            is_baseline,
            None,
        );
    }

    /// Records lightweight video frame metadata plus optional local capture/encode
    /// timing telemetry (never sent over the Skydive protocol wire).
    pub fn record_frame_pushed_with_timings(
        &self,
        observation_id: u64,
        width: u32,
        height: u32,
        bounds: [i32; 4],
        is_baseline: bool,
        timings: Option<Value>,
    ) {
        let frame_idx = self.video_frame_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let mut data = json!({
            "frame_idx": frame_idx,
            "observation_id": observation_id,
            "width": width,
            "height": height,
            "bounds": bounds,
            "is_baseline": is_baseline,
        });
        if let Some(timings) = timings
            && let Some(obj) = data.as_object_mut()
        {
            obj.insert("timings".to_owned(), timings);
        }
        self.send_event("video.frame", data, frame_idx);
    }

    /// Records one executed command as `cmd.exec` after recursive redaction.
    pub fn record_command_exec(&self, data: Value) {
        self.record_event("cmd.exec", data);
    }

    /// Returns the first I/O, flush, or manifest error observed on the writer thread.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.write_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Flushes the JSONL trace, writes the final companion manifest (including
    /// `ended_unix_ms`, `event_count`, `video_frames`, and the redacted
    /// summary), joins the writer thread, and returns any write/flush/manifest
    /// failure instead of silently discarding it.
    pub fn finalize(&self, summary: Value) -> Result<(), String> {
        let redacted = redact_value(&summary, &self.secrets);
        self.send(RecMsg::Finalize(redacted));
        let join_err = close_and_join(&self.tx, &self.worker);
        // Release the OS writer lock only after the writer thread has flushed
        // and closed both the JSONL trace and its manifest.
        self.release_writer_lock();
        if let Some(err) = self.last_error() {
            return Err(err);
        }
        if let Some(err) = join_err {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        let _ = close_and_join(&self.tx, &self.worker);
        self.release_writer_lock();
    }
}

fn close_and_join(
    tx: &Mutex<Option<mpsc::Sender<RecMsg>>>,
    worker: &Mutex<Option<JoinHandle<()>>>,
) -> Option<String> {
    if let Ok(mut guard) = tx.lock() {
        guard.take();
    }
    let handle = worker
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    if let Some(handle) = handle
        && handle.join().is_err()
    {
        return Some("Skydive recorder writer thread panicked".to_owned());
    }
    None
}

fn record_writer_error(slot: &Mutex<Option<String>>, message: String) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(message);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer(
    manifest_path: PathBuf,
    events_file_name: String,
    mut meta: SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    events_file: File,
    rx: mpsc::Receiver<RecMsg>,
    write_error: Arc<Mutex<Option<String>>>,
) {
    let mut events_w = BufWriter::with_capacity(64 * 1024, events_file);
    let mut seq: u64 = 0;
    let mut video_frames: u64 = 0;
    let mut final_summary: Option<Value> = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            RecMsg::Event {
                t_ms,
                ntp_ms,
                video_frame_idx,
                kind,
                data,
            } => {
                seq += 1;
                if kind == "video.frame" {
                    video_frames = video_frames.max(video_frame_idx);
                }
                let line = json!({
                    "seq": seq,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "video_frame_idx": video_frame_idx,
                    "kind": kind,
                    "data": data,
                });
                write_jsonl_line(&mut events_w, &line, &write_error);
            }
            RecMsg::DataChannel {
                t_ms,
                ntp_ms,
                ts,
                video_frame_idx,
                dir,
                kind,
                data,
            } => {
                seq += 1;
                let line = json!({
                    "seq": seq,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "ts": ts,
                    "video_frame_idx": video_frame_idx,
                    "dir": dir,
                    "kind": kind,
                    "event": &data,
                    "data": &data,
                });
                write_jsonl_line(&mut events_w, &line, &write_error);
            }
            RecMsg::SetMeta { session_id } => {
                if let Some(session_id) = session_id {
                    meta.session_id = Some(session_id);
                }
                if let Err(err) = write_manifest(
                    &manifest_path,
                    &meta,
                    started_unix_ms,
                    started_ntp_ms,
                    None,
                    &events_file_name,
                    video_frames,
                    seq,
                    None,
                ) {
                    tracing::warn!(%err, "Skydive recorder failed to update manifest");
                    record_writer_error(
                        &write_error,
                        format!("Failed updating manifest {}: {err}", manifest_path.display()),
                    );
                }
            }
            RecMsg::Finalize(summary) => {
                final_summary = Some(summary);
                break;
            }
        }
    }

    if let Err(err) = events_w.flush() {
        tracing::warn!(%err, "Skydive recorder failed to flush trace JSONL");
        record_writer_error(&write_error, format!("Failed flushing trace JSONL: {err}"));
    }
    let ended_unix_ms = now_unix_ms();
    if let Err(err) = write_manifest(
        &manifest_path,
        &meta,
        started_unix_ms,
        started_ntp_ms,
        Some(ended_unix_ms),
        &events_file_name,
        video_frames,
        seq,
        final_summary.as_ref(),
    ) {
        tracing::warn!(%err, "Skydive recorder failed to write manifest");
        record_writer_error(
            &write_error,
            format!("Failed writing manifest {}: {err}", manifest_path.display()),
        );
    }
}

fn write_jsonl_line<W: Write>(
    writer: &mut W,
    value: &Value,
    write_error: &Mutex<Option<String>>,
) {
    if let Err(err) = serde_json::to_writer(&mut *writer, value) {
        tracing::warn!(%err, "Skydive recorder failed to serialize trace event");
        record_writer_error(write_error, format!("Failed serializing trace event: {err}"));
        return;
    }
    if let Err(err) = writer.write_all(b"\n") {
        tracing::warn!(%err, "Skydive recorder failed to write trace line");
        record_writer_error(write_error, format!("Failed writing trace line: {err}"));
    }
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    path: &Path,
    meta: &SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    ended_unix_ms: Option<u64>,
    events_file_name: &str,
    video_frames: u64,
    event_count: u64,
    summary: Option<&Value>,
) -> std::io::Result<()> {
    let manifest_file_name = path.file_name().map_or_else(
        || "manifest.json".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let doc = json!({
        "schema_version": 1,
        "format": "rustcua-skydive-session",
        "started_unix_ms": started_unix_ms,
        "started_ntp_ms": started_ntp_ms,
        "ended_unix_ms": ended_unix_ms,
        "meta": meta,
        "files": {
            "events": events_file_name,
            "manifest": manifest_file_name,
        },
        "video_frames": video_frames,
        "media": {
            "video_frames": video_frames,
        },
        "event_count": event_count,
        "summary": summary,
    });
    let body = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_owned());
    write_private_file(path, body.as_bytes())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut open = OpenOptions::new();
        open.create(true).write(true).truncate(true).mode(0o600);
        let mut file = open.open(path)?;
        file.write_all(bytes)?;
        file.flush()?;
        restrict_permissions(path);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        tracing::warn!(%err, path = %path.display(), "Skydive recorder failed to set 0o600 permissions");
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn now_unix_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Convert Unix epoch seconds to `YYYYMMDD_HHMMSS` UTC.
///
/// Zero-dependency Howard Hinnant civil-from-days algorithm ported verbatim
/// from `OpenDive/src/core/recorder.rs` (MIT).
#[must_use]
pub fn format_utc_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let h = sod / 3600;
    let m = (sod % 3600) / 60;
    let s = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}{mo:02}{d:02}_{h:02}{m:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_meta() -> SessionMeta {
        SessionMeta {
            endpoint: "https://cpr.example.test".to_owned(),
            media_mode: "direct".to_owned(),
            prompt: "test task".to_owned(),
            model: "sd-fast".to_owned(),
            reasoning: "low".to_owned(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            session_id: None,
        }
    }

    #[test]
    fn utc_stamp_matches_opendive_vectors() {
        assert_eq!(format_utc_stamp(0), "19700101_000000");
        assert_eq!(format_utc_stamp(1_700_000_000), "20231114_221320");
    }

    #[test]
    fn redact_string_scrubs_secrets_bearer_tokens_and_fragments() {
        let explicit = vec!["my-top-secret-9876543210".to_owned(), "abc".to_owned()];
        assert_eq!(
            redact_string("use my-top-secret-9876543210 now", &explicit),
            "use [REDACTED] now"
        );
        // Short secrets (< 4 bytes) are ignored.
        assert_eq!(redact_string("keep abc intact", &explicit), "keep abc intact");

        assert_eq!(
            redact_string("Authorization: Bearer abcdef123456", &[]),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_string("authorization: bearer abcdef123456", &[]),
            "authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_string("Bearer sk-test-secret-1234567890", &[]),
            "Bearer [REDACTED]"
        );
        assert_eq!(
            redact_string("key=sk-test-secret-1234567890", &[]),
            "key=[REDACTED]"
        );
        assert_eq!(
            redact_string("key=cpr-secret-key-999", &[]),
            "key=[REDACTED]"
        );
        assert_eq!(
            redact_string(
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig done",
                &[]
            ),
            "jwt [REDACTED] done"
        );
        assert_eq!(
            redact_string("https://x.test/p?api_key=abc123&token=def456&ok=1", &[]),
            "https://x.test/p?api_key=[REDACTED]&token=[REDACTED]&ok=1"
        );
        assert_eq!(
            redact_string("authorization=opaque-header-value", &[]),
            "authorization=[REDACTED]"
        );
        assert_eq!(
            redact_string("Authorization: Basic dXNlcjpwYXNz", &[]),
            "Authorization: Basic [REDACTED]"
        );
        assert_eq!(
            redact_string("{\"token\":\"raw-secret-value\",\"ok\":1}", &[]),
            "{\"token\":\"[REDACTED]\",\"ok\":1}"
        );
        // Ordinary words containing `sk-` after an alphanumeric are untouched.
        assert_eq!(redact_string("disk-usage 42", &[]), "disk-usage 42");
        assert_eq!(redact_string("move 100 200", &[]), "move 100 200");
    }

    #[test]
    fn redact_value_recurses_and_preserves_null_and_bool() {
        let value = json!({
            "Authorization": "Bearer abcdef123456",
            "api_key": "secret-key",
            "nested": {
                "x-api-key": "raw",
                "token": true,
                "password": null,
                "credential": 12345,
                "items": [
                    { "passwd": "hunter2" },
                    { "text": "leaked sk-test-secret-1234567890" },
                    "plain"
                ]
            },
            "safe": "plain text"
        });
        let redacted = redact_value(&value, &[]);
        assert_eq!(redacted["Authorization"], "[REDACTED]");
        assert_eq!(redacted["api_key"], "[REDACTED]");
        assert_eq!(redacted["nested"]["x-api-key"], "[REDACTED]");
        assert_eq!(redacted["nested"]["token"], true);
        assert_eq!(redacted["nested"]["password"], Value::Null);
        assert_eq!(redacted["nested"]["credential"], "[REDACTED]");
        assert_eq!(redacted["nested"]["items"][0]["passwd"], "[REDACTED]");
        assert_eq!(redacted["nested"]["items"][1]["text"], "leaked [REDACTED]");
        assert_eq!(redacted["nested"]["items"][2], "plain");
        assert_eq!(redacted["safe"], "plain text");
    }

    #[test]
    fn redact_value_preserves_token_usage_counters_and_redacts_credential_tokens() {
        let value = json!({
            "usage": {
                "input_tokens": 120,
                "output_tokens": 30,
                "total_tokens": 150,
                "cached_tokens": 12,
                "reasoning_tokens": 7,
                "prompt_token_count": 44,
                "candidates_token_count": 9,
                "prompt_cache_hit_tokens": 77,
                "prompt_cache_miss_tokens": 43,
                "cache_creation_input_tokens": 8,
                "cache_read_input_tokens": 4,
                "audio_tokens": 5,
                "text_tokens": 11,
                "image_tokens": 3,
                "inputTokens": 21,
                "promptTokenCount": 13,
                "input_token_details": { "cached_tokens": 4, "audio_tokens": 2 },
                "output_token_details": { "reasoning_tokens": 6 },
                "max_tokens": 4096
            },
            "token_count": 3,
            "access_token": "sk-live-secret-9999",
            "refresh_token": "refresh-secret-value",
            "id_token": "id-secret",
            "auth_token": "auth-secret",
            "api_token": "api-secret",
            "bearer_token": "bearer-secret",
            "session_token": "session-secret",
            "client_token": "client-secret",
            "oauth_token": "oauth-secret",
            "csrf_token": "csrf-secret",
            "token_secret": "token-secret",
            "token": "raw-token-secret",
            "authToken": "camel-secret",
            "secret_field": "field-secret"
        });
        let redacted = redact_value(&value, &[]);
        let usage = &redacted["usage"];
        assert_eq!(usage["input_tokens"], 120);
        assert_eq!(usage["output_tokens"], 30);
        assert_eq!(usage["total_tokens"], 150);
        assert_eq!(usage["cached_tokens"], 12);
        assert_eq!(usage["reasoning_tokens"], 7);
        assert_eq!(usage["prompt_token_count"], 44);
        assert_eq!(usage["candidates_token_count"], 9);
        assert_eq!(usage["prompt_cache_hit_tokens"], 77);
        assert_eq!(usage["prompt_cache_miss_tokens"], 43);
        assert_eq!(usage["cache_creation_input_tokens"], 8);
        assert_eq!(usage["cache_read_input_tokens"], 4);
        assert_eq!(usage["audio_tokens"], 5);
        assert_eq!(usage["text_tokens"], 11);
        assert_eq!(usage["image_tokens"], 3);
        assert_eq!(usage["inputTokens"], 21);
        assert_eq!(usage["promptTokenCount"], 13);
        assert_eq!(usage["input_token_details"]["cached_tokens"], 4);
        assert_eq!(usage["input_token_details"]["audio_tokens"], 2);
        assert_eq!(usage["output_token_details"]["reasoning_tokens"], 6);
        assert_eq!(usage["max_tokens"], 4096);
        assert_eq!(redacted["token_count"], 3);
        for key in [
            "access_token",
            "refresh_token",
            "id_token",
            "auth_token",
            "api_token",
            "bearer_token",
            "session_token",
            "client_token",
            "oauth_token",
            "csrf_token",
            "token_secret",
            "token",
            "authToken",
            "secret_field",
        ] {
            assert_eq!(redacted[key], "[REDACTED]", "key {key} must stay redacted");
        }

        // Raw-string scanning must preserve JSON usage counters too.
        let raw = r#"{"usage":{"input_tokens":120,"output_tokens":30,"total_tokens":150,"prompt_token_count":44,"prompt_cache_hit_tokens":77,"cache_creation_input_tokens":8,"input_token_details":{"cached_tokens":4}},"access_token":"sk-live-secret-9999"}"#;
        let scrubbed = redact_string(raw, &[]);
        assert!(scrubbed.contains(r#""input_tokens":120"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""output_tokens":30"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""total_tokens":150"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""prompt_token_count":44"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""prompt_cache_hit_tokens":77"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""cache_creation_input_tokens":8"#), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""cached_tokens":4"#), "got: {scrubbed}");
        assert!(!scrubbed.contains("sk-live-secret-9999"), "got: {scrubbed}");
        assert!(scrubbed.contains(r#""access_token":"[REDACTED]""#), "got: {scrubbed}");
        // Query/header credentials still scrub.
        assert_eq!(
            redact_string("https://x.test/p?token=def456&ok=1", &[]),
            "https://x.test/p?token=[REDACTED]&ok=1"
        );
    }

    #[test]
    fn recorder_full_lifecycle_bundle_and_trace_file() {
        // 1. Session bundle (`session_<UTC>_<8hex>/events.jsonl` + manifest.json).
        let base = tempdir().expect("tempdir");
        let rec = SessionRecorder::start_bundle(base.path(), sample_meta(), vec![])
            .expect("start bundle");
        let bundle_dir = rec.trace_path().parent().expect("bundle dir").to_path_buf();
        assert_eq!(rec.trace_path().file_name(), Some(std::ffi::OsStr::new("events.jsonl")));
        assert_eq!(rec.manifest_path().file_name(), Some(std::ffi::OsStr::new("manifest.json")));
        let dir_name = bundle_dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf8 bundle dir name");
        assert!(dir_name.starts_with("session_"), "unexpected dir name {dir_name}");
        assert_eq!(dir_name.len(), "session_".len() + 15 + 1 + 8);

        rec.update_meta(Some("rtc_test_123".to_owned()));
        rec.record_event("session.start", json!({ "model": "sd-fast" }));
        rec.record_inbound(&json!({
            "type": "session.created",
            "event_id": "evt_1",
            "session": { "id": "rtc_test_123" }
        }));
        rec.record_outbound(&json!({
            "type": "computer.command.results",
            "results": []
        }));
        rec.record_frame_pushed(42, 1280, 720, [0, 0, 1920, 1080], true);
        rec.record_command_exec(json!({ "command_id": "cmd_1", "status": "succeeded" }));
        rec.finalize(json!({ "finished": true, "commands_executed": 1 }))
            .expect("finalize bundle");

        let trace_text = fs::read_to_string(rec.trace_path()).expect("read events.jsonl");
        let lines: Vec<&str> = trace_text.lines().filter(|line| !line.trim().is_empty()).collect();
        assert_eq!(lines.len(), 5);
        let parsed: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("parse trace line"))
            .collect();
        assert_eq!(parsed[0]["kind"], "session.start");
        assert_eq!(parsed[1]["kind"], "dc.recv");
        assert_eq!(parsed[1]["dir"], "in");
        assert!(parsed[1]["ts"].is_f64() || parsed[1]["ts"].is_number());
        assert_eq!(parsed[1]["event"], parsed[1]["data"]);
        assert_eq!(parsed[1]["data"]["type"], "session.created");
        assert_eq!(parsed[2]["kind"], "dc.send");
        assert_eq!(parsed[2]["dir"], "out");
        assert_eq!(parsed[3]["kind"], "video.frame");
        assert_eq!(parsed[3]["video_frame_idx"], 1);
        assert_eq!(parsed[3]["data"]["observation_id"], 42);
        assert_eq!(parsed[3]["data"]["is_baseline"], true);
        assert_eq!(parsed[4]["kind"], "cmd.exec");
        assert_eq!(parsed[4]["data"]["command_id"], "cmd_1");
        for (index, line) in parsed.iter().enumerate() {
            assert_eq!(line["seq"], (index + 1) as u64);
            assert!(line["t_ms"].is_u64());
            assert!(line["ntp_ms"].is_i64());
        }

        let manifest_text = fs::read_to_string(rec.manifest_path()).expect("read manifest");
        let manifest: Value = serde_json::from_str(&manifest_text).expect("parse manifest");
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["meta"]["session_id"], "rtc_test_123");
        assert_eq!(manifest["meta"]["endpoint"], "https://cpr.example.test");
        assert_eq!(manifest["meta"]["media_mode"], "direct");
        assert_eq!(manifest["files"]["events"], "events.jsonl");
        assert_eq!(manifest["event_count"], 5);
        assert_eq!(manifest["video_frames"], 1);
        assert_eq!(manifest["media"]["video_frames"], 1);
        assert!(manifest["ended_unix_ms"].is_u64());
        assert_eq!(manifest["summary"]["finished"], true);
        assert_eq!(manifest["summary"]["commands_executed"], 1);

        // 2. Direct trace file (`trace.jsonl` + isolated `trace.manifest.json`), truncating
        //    and NEVER overwriting an unrelated user `manifest.json` in the same directory.
        let nested = base.path().join("nested/acme/trace.jsonl");
        let nested_dir = nested.parent().expect("nested parent");
        fs::create_dir_all(nested_dir).expect("mkdir");
        let unrelated_manifest = nested_dir.join("manifest.json");
        fs::write(&unrelated_manifest, "{\"user_data\":\"keep-me\"}").expect("seed user manifest");
        fs::write(&nested, "stale garbage line\nsecond stale line\n").expect("seed trace");
        let rec2 = SessionRecorder::start_trace_file(&nested, sample_meta(), vec![])
            .expect("start trace file");
        assert_eq!(rec2.trace_path(), nested.as_path());
        assert_eq!(
            rec2.manifest_path(),
            base.path().join("nested/acme/trace.manifest.json").as_path()
        );
        rec2.record_event("session.start", json!({ "ok": true }));
        rec2.finalize(json!({ "done": true }))
            .expect("finalize trace2");

        assert_eq!(
            fs::read_to_string(&unrelated_manifest).expect("read user manifest"),
            "{\"user_data\":\"keep-me\"}",
            "start_trace_file must never overwrite unrelated manifest.json"
        );
        let trace2 = fs::read_to_string(&nested).expect("read trace.jsonl");
        let lines2: Vec<&str> = trace2.lines().filter(|line| !line.trim().is_empty()).collect();
        assert_eq!(lines2.len(), 1, "start_trace_file must truncate existing content");
        assert!(!trace2.contains("stale garbage"));
        let manifest2: Value = serde_json::from_str(
            &fs::read_to_string(rec2.manifest_path()).expect("read sibling manifest"),
        )
        .expect("parse sibling manifest");
        assert_eq!(manifest2["files"]["events"], "trace.jsonl");
        assert_eq!(manifest2["files"]["manifest"], "trace.manifest.json");
        assert_eq!(manifest2["event_count"], 1);
        assert!(manifest2["ended_unix_ms"].is_u64());

        // 3. Drop without explicit finalize still flushes and seals the manifest.
        let drop_trace = base.path().join("drop/trace.jsonl");
        {
            let rec3 = SessionRecorder::start_trace_file(&drop_trace, sample_meta(), vec![])
                .expect("start drop trace");
            rec3.record_event("session.start", json!({ "ok": true }));
        }
        let drop_manifest: Value = serde_json::from_str(
            &fs::read_to_string(base.path().join("drop/trace.manifest.json"))
                .expect("read drop manifest"),
        )
        .expect("parse drop manifest");
        assert_eq!(drop_manifest["event_count"], 1);
        assert!(drop_manifest["ended_unix_ms"].is_u64());
        assert_eq!(
            fs::read_to_string(&drop_trace)
                .expect("read drop trace")
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn recorder_never_writes_any_injected_secret_to_disk() {
        let dir = tempdir().expect("tempdir");
        let secret_key = "sk-test-secret-1234567890";
        let bearer_token = "abcdef123456";
        let explicit_secret = "my-env-secret-9876543210";
        let meta = SessionMeta {
            endpoint: format!(
                "https://cpr.example.test/path?api_key={explicit_secret}&token=meta-query-token-123"
            ),
            media_mode: "direct".to_owned(),
            prompt: format!(
                "use {secret_key} with Authorization: Bearer {bearer_token} and {explicit_secret}"
            ),
            model: "sd-fast".to_owned(),
            reasoning: "low".to_owned(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            session_id: None,
        };
        let trace_path = dir.path().join("trace.jsonl");
        let rec = SessionRecorder::start_trace_file(
            &trace_path,
            meta,
            vec![explicit_secret.to_owned(), bearer_token.to_owned()],
        )
        .expect("start recorder");
        rec.update_meta(Some("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig".to_owned()));
        rec.record_event(
            "session.start",
            json!({
                "Authorization": format!("Bearer {bearer_token}"),
                "api_key": secret_key,
                "nested": {
                    "payload": {
                        "token": "nested-token-value-xyz",
                        "apiKey": "camel-api-key-value-xyz",
                        "note": format!("cpr-standalone-cpr-key-999 and {explicit_secret}")
                    }
                },
                "text": format!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig and api_key=raw-query-secret-123")
            }),
        );
        rec.record_inbound(&json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{
                "op": "begin",
                "id": "c1",
                "command": { "type": "text", "text": format!("Bearer {bearer_token}") }
            }],
            "secret_field": format!("Authorization: Bearer {bearer_token}"),
            "x-api-key": "inbound-x-api-key-value"
        }));
        rec.record_outbound(&json!({
            "type": "computer.command.results",
            "api_key": secret_key,
            "token": "outbound-token-value-abc",
            "results": [{ "output": format!("Bearer {bearer_token}") }]
        }));
        rec.record_command_exec(json!({
            "text": format!("sk-{bearer_token}"),
            "Authorization": "Bearer outbound-bearer-token-99",
            "nested": { "private_key": "private-key-value-abc" }
        }));
        rec.finalize(json!({
            "finished": true,
            "api_key": secret_key,
            "nested": [{ "token": format!("Bearer {bearer_token}") }],
            "note": format!("{explicit_secret} cpr-finish-key-777"),
            "cookie": "session-cookie-value"
        }))
        .expect("finalize redacted trace");

        let trace_text = fs::read_to_string(&trace_path).expect("read trace");
        let manifest_text = fs::read_to_string(rec.manifest_path()).expect("read manifest");
        let forbidden = [
            secret_key,
            bearer_token,
            explicit_secret,
            "meta-query-token-123",
            "nested-token-value-xyz",
            "camel-api-key-value-xyz",
            "standalone-cpr-key-999",
            "raw-query-secret-123",
            "inbound-x-api-key-value",
            "outbound-token-value-abc",
            "outbound-bearer-token-99",
            "private-key-value-abc",
            "cpr-finish-key-777",
            "session-cookie-value",
            "eyJhbGciOiJIUzI1NiJ9",
        ];
        for secret in forbidden {
            assert!(
                !trace_text.contains(secret),
                "trace.jsonl leaked forbidden secret {secret:?}"
            );
            assert!(
                !manifest_text.contains(secret),
                "manifest.json leaked forbidden secret {secret:?}"
            );
        }
        assert!(trace_text.contains(REDACTED));
        assert!(manifest_text.contains(REDACTED));

        // Verify valid JSONL and that redacted event/data are identical objects.
        for line in trace_text.lines().filter(|line| !line.trim().is_empty()) {
            let value: Value = serde_json::from_str(line).expect("valid JSONL line");
            if value["kind"] == "dc.recv" || value["kind"] == "dc.send" {
                assert_eq!(value["event"], value["data"]);
                assert!(value["event"]["type"].is_string());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn recorder_sets_private_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().expect("tempdir");
        let trace_path = dir.path().join("trace.jsonl");
        let rec = SessionRecorder::start_trace_file(&trace_path, sample_meta(), vec![])
            .expect("start trace");
        rec.finalize(json!({ "done": true }))
            .expect("finalize unix perms");
        let trace_mode = fs::metadata(&trace_path)
            .expect("trace metadata")
            .permissions()
            .mode()
            & 0o777;
        let manifest_mode = fs::metadata(rec.manifest_path())
            .expect("manifest metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(trace_mode, 0o600);
        assert_eq!(manifest_mode, 0o600);
    }

    #[test]
    fn recorder_isolates_sibling_manifests_and_surfaces_finalize_errors() {
        let dir = tempdir().expect("tempdir");
        let existing_manifest = dir.path().join("manifest.json");
        fs::write(&existing_manifest, "{\"preserve\":true}").expect("seed manifest.json");

        let trace_a = dir.path().join("run-a.jsonl");
        let trace_b = dir.path().join("run-b.jsonl");
        let rec_a = SessionRecorder::start_trace_file(&trace_a, sample_meta(), vec![])
            .expect("start trace a");
        let rec_b = SessionRecorder::start_trace_file(&trace_b, sample_meta(), vec![])
            .expect("start trace b");

        assert_eq!(rec_a.manifest_path(), dir.path().join("run-a.manifest.json"));
        assert_eq!(rec_b.manifest_path(), dir.path().join("run-b.manifest.json"));
        rec_a.record_event("session.start", json!({ "which": "a" }));
        rec_b.record_event("session.start", json!({ "which": "b" }));
        rec_a.finalize(json!({ "which": "a" })).expect("finalize a");
        rec_b.finalize(json!({ "which": "b" })).expect("finalize b");

        // Unrelated `manifest.json` must remain untouched, and both sibling manifests stay intact.
        assert_eq!(
            fs::read_to_string(&existing_manifest).expect("read existing manifest"),
            "{\"preserve\":true}"
        );
        let man_a: Value =
            serde_json::from_str(&fs::read_to_string(rec_a.manifest_path()).unwrap()).unwrap();
        let man_b: Value =
            serde_json::from_str(&fs::read_to_string(rec_b.manifest_path()).unwrap()).unwrap();
        assert_eq!(man_a["files"]["events"], "run-a.jsonl");
        assert_eq!(man_a["summary"]["which"], "a");
        assert_eq!(man_b["files"]["events"], "run-b.jsonl");
        assert_eq!(man_b["summary"]["which"], "b");

        // Simulate manifest write failure during finalize (replace companion manifest with a directory).
        let trace_fail = dir.path().join("broken.jsonl");
        let rec_fail = SessionRecorder::start_trace_file(&trace_fail, sample_meta(), vec![])
            .expect("start broken trace");
        let broken_manifest = rec_fail.manifest_path().to_path_buf();
        fs::remove_file(&broken_manifest).expect("remove initial manifest");
        fs::create_dir(&broken_manifest).expect("replace manifest path with directory");
        let err = rec_fail
            .finalize(json!({ "done": true }))
            .expect_err("manifest write failure must surface from finalize()");
        assert!(
            err.contains("Failed writing manifest"),
            "unexpected finalize error: {err}"
        );
    }

    #[test]
    fn recorder_refuses_to_overwrite_unrelated_or_colliding_derived_manifest() {
        let dir = tempdir().expect("tempdir");

        // 1. Pre-existing unrelated `experiment.manifest.json` must NOT be overwritten
        //    when the user asks to record `experiment.jsonl`.
        let foreign_manifest = dir.path().join("experiment.manifest.json");
        let foreign_bytes = "{\"existing_project\":true,\"owner\":\"user\"}\n";
        fs::write(&foreign_manifest, foreign_bytes).expect("seed unrelated manifest");

        let trace_exp = dir.path().join("experiment.jsonl");
        let err = SessionRecorder::start_trace_file(&trace_exp, sample_meta(), vec![])
            .err()
            .expect("must refuse overwriting unrelated <stem>.manifest.json");
        assert!(
            err.contains("Refusing to overwrite existing manifest"),
            "unexpected collision error: {err}"
        );
        assert_eq!(
            fs::read_to_string(&foreign_manifest).expect("read foreign manifest"),
            foreign_bytes,
            "unrelated manifest must remain byte-for-byte untouched"
        );
        assert!(
            !trace_exp.exists(),
            "trace file must not be created/truncated when derived manifest conflicts"
        );

        // 2. Recording `a.jsonl` then `a.ndjson` shares stem `a.manifest.json`:
        //    the second recording must fail closed and keep `a.manifest.json` bound to `a.jsonl`.
        let trace_a_jsonl = dir.path().join("a.jsonl");
        let rec_a = SessionRecorder::start_trace_file(&trace_a_jsonl, sample_meta(), vec![])
            .expect("start a.jsonl");
        rec_a.finalize(json!({ "run": 1 })).expect("finalize a.jsonl");
        let manifest_a_path = dir.path().join("a.manifest.json");
        let manifest_a_before = fs::read_to_string(&manifest_a_path).expect("read a.manifest.json");

        let trace_a_ndjson = dir.path().join("a.ndjson");
        let err_ndjson = SessionRecorder::start_trace_file(&trace_a_ndjson, sample_meta(), vec![])
            .err()
            .expect("must refuse overwriting another trace's derived <stem>.manifest.json");
        assert!(
            err_ndjson.contains("Refusing to overwrite existing manifest"),
            "unexpected same-stem error: {err_ndjson}"
        );
        assert_eq!(
            fs::read_to_string(&manifest_a_path).expect("re-read a.manifest.json"),
            manifest_a_before,
            "first trace manifest must stay bound to a.jsonl"
        );
        assert!(
            !trace_a_ndjson.exists(),
            "colliding second trace file must not be created"
        );

        // 3. Re-recording the exact same `a.jsonl` file is allowed because the derived manifest
        //    already belongs to `rustcua-skydive-session` and `files.events == "a.jsonl"`.
        let rec_a_again = SessionRecorder::start_trace_file(&trace_a_jsonl, sample_meta(), vec![])
            .expect("re-recording identical trace filename must succeed");
        rec_a_again
            .finalize(json!({ "run": 2 }))
            .expect("finalize re-recorded a.jsonl");
        let manifest_a_after: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_a_path).unwrap()).unwrap();
        assert_eq!(manifest_a_after["files"]["events"], "a.jsonl");
        assert_eq!(manifest_a_after["summary"]["run"], 2);
    }
}
