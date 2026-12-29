//! Local diagnostic passthrough helpers.
//!
//! Per `AGENTS.md`, Kiki Dive is a personal local desktop assistant: local
//! diagnostics, error messages, traces, URLs, event types, and log streams
//! must never undergo mechanical regex redaction, character-set whitelist
//! wiping, or hard length truncation. The public signatures are preserved so
//! callers across `apps/rust-cua` and desktop commands compile without churn,
//! while all functions pass diagnostic text through verbatim with zero locking
//! or pattern scanning.

use std::path::Path;

use cua_brain::{catalog::CredentialRef, key_ref::KeyRefStore};

/// Legacy constant retained for API compatibility.
pub const REDACTED: &str = "[REDACTED]";

/// No-op retained for API compatibility.
pub fn register_redacted_secret(_secret: &str) {}

/// No-op retained for API compatibility.
pub fn register_redacted_route_credential(_credential: &CredentialRef, _store: &dyn KeyRefStore) {}

/// No-op retained for API compatibility (no longer scans `<config_dir>/env`).
pub fn sync_redacted_secrets_from_dir(_config_dir: &Path) {}

/// Lossless verbatim passthrough for local diagnostics and error messages.
#[must_use]
pub fn redact_text(input: &str) -> String {
    input.to_owned()
}

/// Pass-through log writer retained for API compatibility.
pub struct RedactingWriter<W>(pub W);

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, record: &[u8]) -> std::io::Result<usize> {
        self.0.write_all(record)?;
        Ok(record.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_text_and_writer_preserve_long_errors_cjk_paths_urls_and_json_verbatim() {
        use std::io::Write as _;

        register_redacted_secret("ignored-runtime-secret-value");
        let long_error = format!(
            "错误 500 路径=C:\\用户\\排障\\诊断日志.txt URL=https://api.example.test/v1/chat?account_id=acct_9f2c8b1e4a7d6c5b3a2f1e0d&code=123456 {}",
            "长报错内容".repeat(120)
        );
        assert!(long_error.chars().count() > 500);
        assert_eq!(redact_text(&long_error), long_error);

        let upstream_json = r#"{"error":{"code":"upstream_500","message":"上游失败：未找到模型","detail":{"path":"C:\\模型\\权重.bin","input_tokens":42}}}"#;
        assert_eq!(redact_text(upstream_json), upstream_json);

        let mut out = Vec::new();
        let record = format!("WARN {long_error}\n{upstream_json}\n");
        RedactingWriter(&mut out).write_all(record.as_bytes()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), record);
    }
}
