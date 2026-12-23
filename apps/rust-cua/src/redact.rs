//! Credential redaction applied to every rendered error path and desktop log sink.

use std::{
    path::Path,
    sync::{OnceLock, RwLock},
};

use cua_brain::{catalog::CredentialRef, key_ref::KeyRefStore};

/// Replacement text for any redacted secret.
pub const REDACTED: &str = "[REDACTED]";

/// Environment secrets that must never appear in CLI output or logs.
const SECRET_ENV_VARS: [&str; 2] = ["CPR_SKYDIVE_CLIENT_KEY", "RUSTCUA_CONSOLE_TOKEN"];

/// Non-secret OAuth profile metadata keys stored alongside tokens in `~/.kikidive/env`.
/// The exact key names `kiki_desktop_core::skydive_oauth` writes, so that
/// ordinary profile metadata (email, plan, scope) is never falsely redacted.
const NON_SECRET_METADATA_KEYS: [&str; 5] = [
    "SKYDIVE_OAUTH_SERVICE_STATUS",
    "SKYDIVE_OAUTH_PLAN_TYPE",
    "SKYDIVE_OAUTH_SCOPE",
    "SKYDIVE_OAUTH_EMAIL",
    "SKYDIVE_OAUTH_ACCOUNT_ID",
];

fn dynamic_secrets() -> &'static RwLock<Vec<String>> {
    static SECRETS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();
    SECRETS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Register a secret value into the process-wide fallback redactor for non-HTTP
/// diagnostics. Values shorter than 4 bytes are excluded from global substring
/// replacement to avoid corrupting ordinary log words; short-secret safety on
/// upstream provider errors is guaranteed structurally by never logging raw HTTP
/// response bodies. Never affects local settings plaintext reveal/copy.
pub fn register_redacted_secret(secret: &str) {
    let trimmed = secret.trim();
    if trimmed.len() < 4 {
        return;
    }
    let mut guard = dynamic_secrets().write().unwrap_or_else(|e| e.into_inner());
    if guard.iter().any(|existing| existing == trimmed) {
        return;
    }
    guard.push(trimmed.to_owned());
    guard.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
}

/// Register the exact credential resolved for a concrete route (covering both
/// explicit `api_key_env`/`credential_name` and preset-derived env vars such as
/// `DEEPSEEK_API_KEY`) without scanning unrelated files or maintaining a second
/// provider env-name table.
pub fn register_redacted_route_credential(credential: &CredentialRef, store: &dyn KeyRefStore) {
    match credential {
        CredentialRef::Keyless => {}
        CredentialRef::EnvVar(key_ref) => {
            if let Ok((Some(secret), _)) = store.resolve(key_ref) {
                register_redacted_secret(secret.expose());
            }
        }
        CredentialRef::Stored {
            credential_name,
            env_override,
        } => {
            if let Some(env_ref) = env_override
                && let Ok((Some(secret), _)) = store.resolve(env_ref)
            {
                register_redacted_secret(secret.expose());
            }
            if let Ok((Some(secret), _)) = store.resolve(credential_name) {
                register_redacted_secret(secret.expose());
            }
        }
    }
}

/// Sync stored credential values from `<config_dir>/env` (and their live env
/// overrides) into the process-wide redactor.
pub fn sync_redacted_secrets_from_dir(config_dir: &Path) {
    let store = deskdive::config::EnvFileStore::for_config_dir(config_dir);
    let Ok(snapshot) = store.load_snapshot() else {
        return;
    };
    let mut additions: Vec<String> = Vec::new();
    for (key, value) in snapshot.iter() {
        if NON_SECRET_METADATA_KEYS.contains(&key) {
            continue;
        }
        let trimmed = value.trim();
        if trimmed.len() >= 4 {
            additions.push(trimmed.to_owned());
        }
        if let Ok(env_val) = std::env::var(key) {
            let env_trimmed = env_val.trim();
            if env_trimmed.len() >= 4 {
                additions.push(env_trimmed.to_owned());
            }
        }
    }
    if additions.is_empty() {
        return;
    }
    let mut guard = dynamic_secrets().write().unwrap_or_else(|e| e.into_inner());
    let mut changed = false;
    for secret in additions {
        if !guard.iter().any(|existing| existing == &secret) {
            guard.push(secret);
            changed = true;
        }
    }
    if changed {
        guard.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    }
}

/// Replace configured secret values, dynamically registered route credentials,
/// `Bearer`/`Basic` authorization values, header credentials, token prefixes,
/// and JSON string credential fields using the single shared
/// `cua_brain::skydive::redact_string` primitive.
#[must_use]
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut secrets: Vec<String> = {
        let guard = dynamic_secrets().read().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    };
    for name in SECRET_ENV_VARS {
        if let Ok(value) = std::env::var(name) {
            let trimmed = value.trim();
            if trimmed.len() >= 4 {
                secrets.push(trimmed.to_owned());
            }
        }
    }
    cua_brain::skydive::redact_string(input, &secrets)
}

/// Log output with secrets removed. Expects one whole record per `write`, which is how
/// `tracing_subscriber` hands records over.
pub struct RedactingWriter<W>(pub W);

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, record: &[u8]) -> std::io::Result<usize> {
        self.0
            .write_all(redact_text(&String::from_utf8_lossy(record)).as_bytes())?;
        Ok(record.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_records_are_written_without_secrets() {
        use std::io::Write as _;
        super::register_redacted_secret("log-writer-secret-value");
        let mut out = Vec::new();
        let record = "WARN request failed key=log-writer-secret-value\n";
        super::RedactingWriter(&mut out).write_all(record.as_bytes()).unwrap();
        let written = String::from_utf8(out).unwrap();
        assert!(!written.contains("log-writer-secret-value"), "{written}");
        assert!(written.starts_with("WARN request failed") && written.ends_with('\n'));
    }

    use super::*;

    #[test]
    fn redacts_headers_bearer_basic_quoted_and_json_while_preserving_numeric_token_counts() {
        let line = concat!(
            "Authorization: Bearer sk-live-bearer-1234 ",
            "Authorization: Basic dXNlcjpzZWNyZXQ= ",
            r#"x-api-key: "raw-quoted-ant-key-9999" "#,
            "x-api-key: sk-ant-header-9999 ",
            "api-key: sk-alt-header-8888 ",
            r#"{"api_key":"sk-json-secret-1111","apiKey":"sk-camel-2222","token":"tok-3333","input_tokens":42,"output_tokens":18,"total_tokens":60}"#
        );
        let redacted = redact_text(line);
        assert!(!redacted.contains("sk-live-bearer-1234"));
        assert!(!redacted.contains("dXNlcjpzZWNyZXQ="));
        assert!(!redacted.contains("raw-quoted-ant-key-9999"));
        assert!(!redacted.contains("sk-ant-header-9999"));
        assert!(!redacted.contains("sk-alt-header-8888"));
        assert!(!redacted.contains("sk-json-secret-1111"));
        assert!(!redacted.contains("sk-camel-2222"));
        assert!(!redacted.contains("tok-3333"));
        assert!(redacted.contains(r#""input_tokens":42"#));
        assert!(redacted.contains(r#""output_tokens":18"#));
        assert!(redacted.contains(r#""total_tokens":60"#));
    }
}
