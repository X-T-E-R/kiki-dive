//! Unified error types and credential redaction helpers for `cua-devices-remote`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Scrubs an explicit caller-supplied secret value from an error or log string
/// before it leaves an authentication boundary, without running speculative
/// regex or prefix scans over arbitrary local diagnostics.
#[must_use]
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(sec) if !sec.is_empty() => text.replace(sec, "[REDACTED]"),
        _ => text.to_owned(),
    }
}

/// Scrubs all explicit caller-supplied secret values from `text`.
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
    out
}

/// Scrubs only explicit caller-supplied runtime secrets (e.g. a live password or
/// one-time ticket value) from diagnostic text while preserving arbitrary local
/// stderr/stdout and upstream error messages verbatim without speculative regex
/// or prefix scanning.
#[must_use]
pub fn redact_diagnostic_text<'a, I>(text: &str, secrets: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    redact_secrets(text, secrets)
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
#[derive(Clone, Debug, Error)]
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

#[cfg(test)]
mod r3_error_redaction_tests {
    use super::*;

    #[test]
    fn r3_10_redaction_only_scrubs_explicit_secrets_without_speculative_prefix_scan() {
        // Explicit runtime secret MUST be redacted.
        let scrubbed = redact_diagnostic_text(
            "auth failed for pw=SuperSecret99 with local ref KIKI_PVE_TICKET:deadbeef and detail=401",
            ["SuperSecret99"],
        );
        assert!(!scrubbed.contains("SuperSecret99"));
        assert!(scrubbed.contains("pw=[REDACTED]"));
        // Arbitrary local diagnostic text is NOT mangled by speculative prefix scanning.
        assert!(
            scrubbed.contains("KIKI_PVE_TICKET:deadbeef") && scrubbed.contains("detail=401"),
            "arbitrary local diagnostic body must stay intact: {scrubbed}"
        );

        // No secrets supplied -> original diagnostic text preserved verbatim.
        let raw = "stderr: KIKI_PVE_TICKET:11223344 token=abc123 path=/tmp/diag";
        assert_eq!(redact_diagnostic_text(raw, std::iter::empty::<&str>()), raw);
        assert_eq!(redact_secret(raw, None), raw);
        assert_eq!(redact_secret(raw, Some("")), raw);
    }
}
