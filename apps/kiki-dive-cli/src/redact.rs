//! Minimal legacy diagnostic passthrough symbols retained only for callers
//! outside the W4-Z write scope (`capability_report`, `console/http`, `desktop_hud`,
//! `mcp_runtime`, `resident_daemon`, `skydive_cli`, `commands/credentials`).

/// Legacy constant retained for API compatibility.
pub const REDACTED: &str = "[REDACTED]";

/// No-op retained for API compatibility.
pub fn register_redacted_secret(_secret: &str) {}

/// Lossless verbatim passthrough for local diagnostics and error messages.
#[must_use]
pub fn redact_text(input: &str) -> String {
    input.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_text_preserves_long_errors_cjk_paths_urls_and_json_verbatim() {
        register_redacted_secret("ignored-runtime-secret-value");
        let long_error = format!(
            "错误 500 路径=C:\\用户\\排障\\诊断日志.txt URL=https://api.example.test/v1/chat?account_id=acct_9f2c8b1e4a7d6c5b3a2f1e0d&code=123456 {}",
            "长报错内容".repeat(120)
        );
        assert!(long_error.chars().count() > 500);
        assert_eq!(redact_text(&long_error), long_error);

        let upstream_json = r#"{"error":{"code":"upstream_500","message":"上游失败：未找到模型","detail":{"path":"C:\\模型\\权重.bin","input_tokens":42}}}"#;
        assert_eq!(redact_text(upstream_json), upstream_json);
    }
}
