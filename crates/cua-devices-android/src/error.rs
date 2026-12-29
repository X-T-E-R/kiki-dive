//! Structured error types and secret-redaction utilities for `cua-devices-android`.

use thiserror::Error;

/// Redacts every occurrence of `secret` in `text` so pairing codes or sensitive
/// tokens never leak into errors, logs, or diagnostics.
#[must_use]
pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    text.replace(secret, "[REDACTED]")
}

/// Redacts all non-empty secrets in `secrets` from `text`.
#[must_use]
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Structured error domain for the pure Rust Android driver.
#[derive(Debug, Error)]
pub enum AndroidError {
    #[error("adb or helper binary '{binary}' could not be started: {reason}")]
    NotStarted { binary: String, reason: String },

    #[error("operation '{operation}' was cancelled")]
    Cancelled { operation: String },

    #[error("operation '{operation}' timed out after {timeout_ms} ms")]
    Timeout { operation: String, timeout_ms: u64 },

    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("unicode text input requires scrcpy control channel: {0}")]
    UnsupportedUnicodeText(String),

    #[error("device '{target_id}' requires authorization: {reason}")]
    Unauthorized { target_id: String, reason: String },

    #[error("device '{target_id}' is offline: {reason}")]
    Offline { target_id: String, reason: String },

    #[error("device '{target_id}' is protected by a secure lockscreen (PIN/password/pattern)")]
    SecureKeyguard { target_id: String },

    #[error("Tier S pure-vision guardrail blocked accessibility access: {reason}")]
    TierSBlocked {
        reason: String,
        foreground_package: Option<String>,
    },

    #[error("ambiguous Android target '{requested}': {candidates:?}")]
    AmbiguousTarget {
        requested: String,
        candidates: Vec<String>,
    },

    #[error("INJECT_EVENTS rejected on '{target_id}': {reason}")]
    InjectEventsBlocked { target_id: String, reason: String },

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("command execution failed: {0}")]
    ExecutionFailed(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("device '{target_id}' is busy (owned by another configuration/session): {reason}")]
    DeviceBusy { target_id: String, reason: String },

    #[error("scrcpy server asset not found: {0}")]
    AssetNotFound(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl AndroidError {
    /// Constructs a `NotStarted` error from an `io::Error` when spawning a child process.
    #[must_use]
    pub fn not_started(binary: impl Into<String>, err: &std::io::Error) -> Self {
        Self::NotStarted {
            binary: binary.into(),
            reason: err.to_string(),
        }
    }

    /// Returns a copy of this error with any occurrences of `secret` scrubbed.
    #[must_use]
    pub fn redacted(self, secret: &str) -> Self {
        if secret.is_empty() {
            return self;
        }
        match self {
            Self::NotStarted { binary, reason } => Self::NotStarted {
                binary: redact_secret(&binary, secret),
                reason: redact_secret(&reason, secret),
            },
            Self::Cancelled { operation } => Self::Cancelled {
                operation: redact_secret(&operation, secret),
            },
            Self::Timeout {
                operation,
                timeout_ms,
            } => Self::Timeout {
                operation: redact_secret(&operation, secret),
                timeout_ms,
            },
            Self::InvalidArguments(msg) => Self::InvalidArguments(redact_secret(&msg, secret)),
            Self::UnsupportedUnicodeText(msg) => {
                Self::UnsupportedUnicodeText(redact_secret(&msg, secret))
            }
            Self::Unauthorized { target_id, reason } => Self::Unauthorized {
                target_id: redact_secret(&target_id, secret),
                reason: redact_secret(&reason, secret),
            },
            Self::Offline { target_id, reason } => Self::Offline {
                target_id: redact_secret(&target_id, secret),
                reason: redact_secret(&reason, secret),
            },
            Self::SecureKeyguard { target_id } => Self::SecureKeyguard {
                target_id: redact_secret(&target_id, secret),
            },
            Self::TierSBlocked {
                reason,
                foreground_package,
            } => Self::TierSBlocked {
                reason: redact_secret(&reason, secret),
                foreground_package: foreground_package.map(|p| redact_secret(&p, secret)),
            },
            Self::AmbiguousTarget {
                requested,
                candidates,
            } => Self::AmbiguousTarget {
                requested: redact_secret(&requested, secret),
                candidates: candidates
                    .into_iter()
                    .map(|c| redact_secret(&c, secret))
                    .collect(),
            },
            Self::InjectEventsBlocked { target_id, reason } => Self::InjectEventsBlocked {
                target_id: redact_secret(&target_id, secret),
                reason: redact_secret(&reason, secret),
            },
            Self::Protocol(msg) => Self::Protocol(redact_secret(&msg, secret)),
            Self::ExecutionFailed(msg) => Self::ExecutionFailed(redact_secret(&msg, secret)),
            Self::Transport(msg) => Self::Transport(redact_secret(&msg, secret)),
            Self::DeviceBusy { target_id, reason } => Self::DeviceBusy {
                target_id: redact_secret(&target_id, secret),
                reason: redact_secret(&reason, secret),
            },
            Self::AssetNotFound(msg) => Self::AssetNotFound(redact_secret(&msg, secret)),
            Self::Io(err) => Self::Transport(redact_secret(&err.to_string(), secret)),
        }
    }
}
