//! Versioned local private store for custom voice provider & download source definitions.
//!
//! Stores the complete `VoiceProviderDefinition` / `VoiceSourceDefinition` (which may carry
//! arbitrary commands, env vars, URLs, headers, or API tokens) inside `EnvFileStore`
//! (the same private `.env` file used for secrets) as single-line base64-encoded UTF-8 JSON
//! keyed by `KIKI_VOICE_DEF_<KIND>_<SLUG>_R<REV>` + a pointer index key
//! `KIKI_VOICE_DEF_INDEX`.
//!
//! - TOML (`deskdive.toml`) NEVER stores plaintext custom scripts/headers/tokens — only `spec_ref`.
//! - Uses `EnvFileStore::lookup` directly so unrelated process env vars NEVER shadow managed definitions.
//! - Supports local plaintext readback & copy in the settings window while keeping logs/broadcasts clean.

use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use kiki_dive_contract::voice_hub::{
    CustomProviderKind, VoiceDefinitionKind, VoiceDefinitionRecord, VoiceError,
    VoiceProviderDefinition, VoiceProviderSummary, VoiceSourceDefinition, VoiceSourceSummary,
};
use serde::{Deserialize, Serialize};

use crate::config::credentials::{CredentialsStore, SecretValue};
use crate::config::EnvFileStore;

const DEF_INDEX_KEY: &str = "KIKI_VOICE_DEF_INDEX";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DefinitionIndex {
    #[serde(default)]
    providers: BTreeMap<String, IndexEntry>,
    #[serde(default)]
    sources: BTreeMap<String, IndexEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IndexEntry {
    id: String,
    revision: u64,
    env_key: String,
}

fn encode_id_hex(id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    if out.is_empty() {
        "EMPTY".to_owned()
    } else {
        out
    }
}

fn legacy_sanitize_env_slug(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "UNNAMED".to_owned()
    } else {
        out
    }
}

fn def_env_key(kind: VoiceDefinitionKind, id: &str, revision: u64) -> String {
    let tag = match kind {
        VoiceDefinitionKind::Provider => "PROVIDER",
        VoiceDefinitionKind::Source => "SOURCE",
    };
    format!("KIKI_VOICE_DEF_{tag}_H{}_R{revision}", encode_id_hex(id))
}

fn legacy_def_env_key(kind: VoiceDefinitionKind, id: &str, revision: u64) -> String {
    let tag = match kind {
        VoiceDefinitionKind::Provider => "PROVIDER",
        VoiceDefinitionKind::Source => "SOURCE",
    };
    format!(
        "KIKI_VOICE_DEF_{tag}_{}_R{revision}",
        legacy_sanitize_env_slug(id)
    )
}

fn encode_json_b64<T: Serialize>(value: &T) -> Result<String, VoiceError> {
    let raw = serde_json::to_vec(value)
        .map_err(|e| VoiceError::new("encode_error", "store", e.to_string(), false))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(raw))
}

fn decode_json_b64<T: for<'de> Deserialize<'de>>(encoded: &str) -> Result<T, VoiceError> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| VoiceError::new("decode_error", "store", e.to_string(), false))?;
    serde_json::from_slice(&raw)
        .map_err(|e| VoiceError::new("decode_error", "store", e.to_string(), false))
}

/// Managed local store for custom script/HTTP providers and download sources.
pub struct VoiceDefinitionStore {
    store: EnvFileStore,
}

impl VoiceDefinitionStore {
    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self {
            store: EnvFileStore::for_config_dir(config_dir),
        }
    }

    fn load_index(&self) -> Result<DefinitionIndex, VoiceError> {
        let Some(raw) = self
            .store
            .lookup(DEF_INDEX_KEY)
            .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))?
        else {
            return Ok(DefinitionIndex::default());
        };
        decode_json_b64(raw.expose())
    }

    fn save_index(&self, index: &DefinitionIndex) -> Result<(), VoiceError> {
        let encoded = encode_json_b64(index)?;
        self.store
            .store(DEF_INDEX_KEY, &SecretValue::new(encoded))
            .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))
    }

    pub fn get(
        &self,
        kind: VoiceDefinitionKind,
        id: &str,
        revision: Option<u64>,
    ) -> Result<VoiceDefinitionRecord, VoiceError> {
        let index = self.load_index()?;
        let map = match kind {
            VoiceDefinitionKind::Provider => &index.providers,
            VoiceDefinitionKind::Source => &index.sources,
        };
        let entry = map.get(id).ok_or_else(|| {
            VoiceError::new(
                "not_found",
                "store",
                format!("voice definition '{id}' not found"),
                false,
            )
            .with_field("id")
        })?;
        let target_rev = revision.unwrap_or(entry.revision);
        let env_key = if target_rev == entry.revision {
            entry.env_key.clone()
        } else {
            def_env_key(kind, id, target_rev)
        };
        let secret = match self
            .store
            .lookup(&env_key)
            .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))?
        {
            Some(found) => found,
            None => {
                // Backwards-compatible read fallback for pre-hex legacy slug revisions.
                let legacy_key = legacy_def_env_key(kind, id, target_rev);
                self.store
                    .lookup(&legacy_key)
                    .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))?
                    .ok_or_else(|| {
                        VoiceError::new(
                            "not_found",
                            "store",
                            format!("voice definition '{id}' revision {target_rev} missing"),
                            false,
                        )
                    })?
            }
        };

        match kind {
            VoiceDefinitionKind::Provider => {
                let provider: VoiceProviderDefinition = decode_json_b64(secret.expose())?;
                Ok(VoiceDefinitionRecord {
                    kind,
                    id: id.to_owned(),
                    revision: target_rev,
                    provider: Some(provider),
                    source: None,
                })
            }
            VoiceDefinitionKind::Source => {
                let source: VoiceSourceDefinition = decode_json_b64(secret.expose())?;
                Ok(VoiceDefinitionRecord {
                    kind,
                    id: id.to_owned(),
                    revision: target_rev,
                    provider: None,
                    source: Some(source),
                })
            }
        }
    }

    /// Save a provider or source definition as a new versioned env entry, then update the index.
    /// Zero arbitrary security/whitelist gating on user commands or URLs.
    pub fn save(
        &self,
        kind: VoiceDefinitionKind,
        id: &str,
        expected_revision: Option<u64>,
        provider: Option<VoiceProviderDefinition>,
        source: Option<VoiceSourceDefinition>,
    ) -> Result<VoiceDefinitionRecord, VoiceError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(VoiceError::new(
                "validation_failed",
                "validate",
                "definition id must not be empty",
                false,
            )
            .with_field("id"));
        }

        let mut index = self.load_index()?;
        let map = match kind {
            VoiceDefinitionKind::Provider => &mut index.providers,
            VoiceDefinitionKind::Source => &mut index.sources,
        };
        let current_rev = map.get(id).map_or(0, |e| e.revision);
        if let Some(expected) = expected_revision
            && expected != current_rev
        {
            return Err(VoiceError::new(
                "revision_conflict",
                "store",
                format!("expected revision {expected} does not match current {current_rev}"),
                false,
            )
            .with_field("expectedRevision"));
        }
        let next_rev = current_rev.saturating_add(1);
        let env_key = def_env_key(kind, id, next_rev);

        let record = match kind {
            VoiceDefinitionKind::Provider => {
                let mut def = provider.ok_or_else(|| {
                    VoiceError::new(
                        "validation_failed",
                        "validate",
                        "provider payload is required when kind=provider",
                        false,
                    )
                    .with_field("provider")
                })?;
                def.id = id.to_owned();
                let encoded = encode_json_b64(&def)?;
                self.store
                    .store(&env_key, &SecretValue::new(encoded))
                    .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))?;
                VoiceDefinitionRecord {
                    kind,
                    id: id.to_owned(),
                    revision: next_rev,
                    provider: Some(def),
                    source: None,
                }
            }
            VoiceDefinitionKind::Source => {
                let mut def = source.ok_or_else(|| {
                    VoiceError::new(
                        "validation_failed",
                        "validate",
                        "source payload is required when kind=source",
                        false,
                    )
                    .with_field("source")
                })?;
                def.id = id.to_owned();
                let encoded = encode_json_b64(&def)?;
                self.store
                    .store(&env_key, &SecretValue::new(encoded))
                    .map_err(|e| VoiceError::new("io_error", "store", e.to_string(), false))?;
                VoiceDefinitionRecord {
                    kind,
                    id: id.to_owned(),
                    revision: next_rev,
                    provider: None,
                    source: Some(def),
                }
            }
        };

        let old_key = map.insert(
            id.to_owned(),
            IndexEntry {
                id: id.to_owned(),
                revision: next_rev,
                env_key,
            },
        );
        self.save_index(&index)?;
        // Best-effort cleanup of the immediately superseded env key once index points to next_rev.
        if let Some(prev) = old_key {
            let _ = self.store.remove(&prev.env_key);
        }
        Ok(record)
    }

    pub fn remove(&self, kind: VoiceDefinitionKind, id: &str) -> Result<bool, VoiceError> {
        let mut index = self.load_index()?;
        let map = match kind {
            VoiceDefinitionKind::Provider => &mut index.providers,
            VoiceDefinitionKind::Source => &mut index.sources,
        };
        let Some(removed) = map.remove(id) else {
            return Ok(false);
        };
        self.save_index(&index)?;
        let _ = self.store.remove(&removed.env_key);
        Ok(true)
    }

    /// Return non-secret summaries of all saved custom providers for `VoiceInventory`.
    pub fn list_provider_summaries(&self) -> Vec<VoiceProviderSummary> {
        self.readable_definitions(|index| index.providers.values())
            .map(|(def, revision)| summarize_provider(&def, revision))
            .collect()
    }

    /// Return non-secret summaries of all saved custom download sources for `VoiceInventory`.
    pub fn list_source_summaries(&self) -> Vec<VoiceSourceSummary> {
        self.readable_definitions(|index| index.sources.values())
            .map(|(def, revision)| summarize_source(&def, revision))
            .collect()
    }

    /// Definitions that still decode. The others stay in the file and are logged by id.
    fn readable_definitions<T: serde::de::DeserializeOwned>(
        &self,
        entries: impl for<'a> Fn(
            &'a DefinitionIndex,
        ) -> std::collections::btree_map::Values<'a, String, IndexEntry>,
    ) -> std::vec::IntoIter<(T, u64)> {
        let index = match self.load_index() {
            Ok(index) => index,
            Err(err) => {
                tracing::warn!("Saved voice providers and sources are unreadable: {}", err.code);
                return Vec::new().into_iter();
            }
        };
        let mut out = Vec::new();
        for entry in entries(&index) {
            let definition = self
                .store
                .lookup(&entry.env_key)
                .ok()
                .flatten()
                .and_then(|secret| decode_json_b64::<T>(secret.expose()).ok());
            match definition {
                Some(definition) => out.push((definition, entry.revision)),
                None => tracing::warn!("Saved voice definition {:?} is unreadable", entry.id),
            }
        }
        out.into_iter()
    }

    /// Collect all sensitive values (headers, URL query/userinfo, proxy userinfo, HTTP JSON/form/
    /// multipart/raw body templates, `extraJson` string leaves, and script env/argument literals)
    /// from a provider definition so diagnostic/error sinks scrub them even if upstream 401/500
    /// echoes them back verbatim.
    pub fn extract_secrets_for_redaction(def: &VoiceProviderDefinition) -> Vec<String> {
        fn push_secret(secrets: &mut Vec<String>, raw: &str) {
            let trimmed = raw.trim();
            if trimmed.len() >= 4
                && !(trimmed.starts_with('{') && trimmed.ends_with('}'))
                && !secrets.iter().any(|existing| existing == trimmed)
            {
                secrets.push(trimmed.to_owned());
            }
        }
        fn collect_json_strings(val: &serde_json::Value, out: &mut Vec<String>) {
            match val {
                serde_json::Value::String(s) => {
                    let trimmed = s.trim();
                    push_secret(out, trimmed);
                    let lower = trimmed.to_ascii_lowercase();
                    for scheme in ["bearer ", "basic ", "token "] {
                        if lower.starts_with(scheme) {
                            push_secret(out, &trimmed[scheme.len()..]);
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        collect_json_strings(item, out);
                    }
                }
                serde_json::Value::Object(map) => {
                    for (_, v) in map {
                        collect_json_strings(v, out);
                    }
                }
                _ => {}
            }
        }
        let mut secrets = Vec::new();
        if let Some(http) = &def.http {
            for h in &http.headers {
                let v = h.value.trim();
                push_secret(&mut secrets, v);
                let lower = v.to_ascii_lowercase();
                for scheme in ["bearer ", "basic ", "token "] {
                    if lower.starts_with(scheme) {
                        push_secret(&mut secrets, &v[scheme.len()..]);
                    }
                }
            }
            if let Ok(parsed) = url::Url::parse(&http.endpoint) {
                if let Some(pw) = parsed.password() {
                    push_secret(&mut secrets, pw);
                }
                for (_, v) in parsed.query_pairs() {
                    push_secret(&mut secrets, &v);
                }
            }
            if let Some(proxy) = &http.proxy
                && let Ok(parsed) = url::Url::parse(proxy)
                && let Some(pw) = parsed.password()
            {
                push_secret(&mut secrets, pw);
            }
            match &http.body {
                kiki_dive_contract::voice_hub::HttpBodySpec::Json { template } => {
                    collect_json_strings(template, &mut secrets);
                }
                kiki_dive_contract::voice_hub::HttpBodySpec::Multipart { fields, .. }
                | kiki_dive_contract::voice_hub::HttpBodySpec::Form { fields } => {
                    for v in fields.values() {
                        push_secret(&mut secrets, v);
                    }
                }
                kiki_dive_contract::voice_hub::HttpBodySpec::Raw { template, .. }
                | kiki_dive_contract::voice_hub::HttpBodySpec::Text { template, .. } => {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(template) {
                        collect_json_strings(&parsed, &mut secrets);
                    }
                }
            }
            if let Some(extra) = &http.extra_json {
                collect_json_strings(extra, &mut secrets);
            }
        }
        if let Some(script) = &def.script {
            for v in script.env.values() {
                push_secret(&mut secrets, v);
            }
            let args: &[String] = match &script.launch {
                kiki_dive_contract::voice_hub::ScriptLaunch::Argv { args, .. }
                | kiki_dive_contract::voice_hub::ScriptLaunch::Shell { args, .. } => args,
            };
            for arg in args {
                if let Some((_, rhs)) = arg.split_once('=') {
                    push_secret(&mut secrets, rhs);
                } else if !arg.starts_with('-') {
                    push_secret(&mut secrets, arg);
                }
            }
        }
        secrets
    }
}

pub fn summarize_provider(def: &VoiceProviderDefinition, revision: u64) -> VoiceProviderSummary {
    let summary = match def.kind {
        CustomProviderKind::Script => match &def.script {
            Some(s) => match &s.launch {
                kiki_dive_contract::voice_hub::ScriptLaunch::Argv { program, .. } => {
                    format!("argv: {program}")
                }
                kiki_dive_contract::voice_hub::ScriptLaunch::Shell { program, .. } => {
                    format!("shell: {program}")
                }
            },
            None => "script (incomplete)".to_owned(),
        },
        CustomProviderKind::Http => match &def.http {
            Some(h) => {
                // Strip query/userinfo from summary so secrets never leak into inventory broadcasts.
                let safe_url = url::Url::parse(&h.endpoint)
                    .map(|mut u| {
                        let _ = u.set_username("");
                        let _ = u.set_password(None);
                        u.set_query(None);
                        u.set_fragment(None);
                        u.to_string()
                    })
                    .unwrap_or_else(|_| h.endpoint.split(['?', '#']).next().unwrap_or("").to_owned());
                format!("{} {safe_url}", h.method.to_uppercase())
            }
            None => "http (incomplete)".to_owned(),
        },
    };
    let validation_error = match def.kind {
        CustomProviderKind::Script if def.script.is_none() => {
            Some("missing script specification".to_owned())
        }
        CustomProviderKind::Http if def.http.is_none() => {
            Some("missing http specification".to_owned())
        }
        _ => None,
    };
    VoiceProviderSummary {
        id: def.id.clone(),
        name: def.name.clone(),
        slot: def.slot,
        kind: def.kind,
        revision,
        summary,
        idle_unload_secs: def.idle_unload_secs,
        validation_error,
    }
}

pub fn summarize_source(def: &VoiceSourceDefinition, revision: u64) -> VoiceSourceSummary {
    let summary = def
        .base_url
        .as_deref()
        .or(def.repo.as_deref())
        .map(|s| s.split(['?', '#']).next().unwrap_or(s).to_owned())
        .unwrap_or_else(|| def.id.clone());
    VoiceSourceSummary {
        id: def.id.clone(),
        name: def.name.clone(),
        kind: def.kind,
        revision,
        summary,
        priority: def.priority,
        mirrors_first: def.mirrors_first,
    }
}

/// Scrub all known secrets (plus their base64/percent-encoded forms) and generic token patterns
/// from arbitrary error / stderr / HTTP diagnostic text.
pub fn redact_voice_text(raw: &str, extra_secrets: &[String]) -> String {
    let mut out = kiki_dive_contract::sanitize_preserving_whitespace(raw, true);
    for secret in extra_secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
            let b64 = base64::engine::general_purpose::STANDARD.encode(secret.as_bytes());
            if b64.len() >= 6 {
                out = out.replace(&b64, "[REDACTED]");
            }
            let pct: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
            if pct != *secret && pct.len() >= 4 {
                out = out.replace(&pct, "[REDACTED]");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiki_dive_contract::voice_hub::*;

    #[test]
    fn definition_store_saves_reads_plaintext_and_never_leaks_secrets_in_summary() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VoiceDefinitionStore::for_config_dir(tmp.path());
        let secret_tok = "sk-voice-super-secret-998877";
        let def = VoiceProviderDefinition {
            id: "local-tts".into(),
            name: "Local TTS".into(),
            slot: VoiceSlot::Tts,
            kind: CustomProviderKind::Http,
            script: None,
            http: Some(HttpSpec {
                preset: None,
                method: "POST".into(),
                endpoint: format!("http://127.0.0.1:5000/say?api_key={secret_tok}"),
                headers: vec![HttpHeader {
                    name: "Authorization".into(),
                    value: format!("Bearer {secret_tok}"),
                }],
                model: None,
                voice: Some("vivian".into()),
                body: HttpBodySpec::Json {
                    template: serde_json::json!({"text": "{text}"}),
                },
                extra_json: None,
                response: HttpResponseSpec::Audio {
                    format: ScriptAudioFormat::Wav,
                    streaming: false,
                    sample_rate_hz: None,
                    channels: None,
                    sample_format: None,
                },
                timeout_ms: 0,
                tls: HttpTlsSpec::default(),
                proxy: None,
                redirects: None,
            }),
            idle_unload_secs: 0,
        };

        let saved = store
            .save(VoiceDefinitionKind::Provider, "local-tts", None, Some(def.clone()), None)
            .unwrap();
        assert_eq!(saved.revision, 1);

        // Plaintext readback works for local settings editor.
        let readback = store
            .get(VoiceDefinitionKind::Provider, "local-tts", None)
            .unwrap();
        assert_eq!(
            readback.provider.as_ref().unwrap().http.as_ref().unwrap().headers[0].value,
            format!("Bearer {secret_tok}")
        );

        // Summary strips query params and headers so broadcasts never leak secrets.
        let summaries = store.list_provider_summaries();
        assert_eq!(summaries.len(), 1);
        assert!(!summaries[0].summary.contains(secret_tok));
        assert_eq!(summaries[0].summary, "POST http://127.0.0.1:5000/say");

        // Redaction scrubs upstream 401/500 echoes.
        let secrets = VoiceDefinitionStore::extract_secrets_for_redaction(&def);
        let upstream_echo = format!("HTTP 401 Unauthorized: invalid token {secret_tok}");
        let clean = redact_voice_text(&upstream_echo, &secrets);
        assert!(!clean.contains(secret_tok));
        assert!(clean.contains("[REDACTED]"));
    }
}
