//! Official `v42` CLI discovery, binary-kind classification, unified V42
//! context/global options, namespace/computer identity records, JSON list
//! parsing, and the production `list_computers` entry point.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use cua_contract::InputDomain;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{RemoteDriverError, redact_diagnostic_text};
use crate::types::{InputDomainRequirement, RemoteTargetKey};

/// Default timeout for `v42` discovery/command invocations when callers pass `0`.
pub const DEFAULT_V42_COMMAND_TIMEOUT_MS: u64 = 45_000;

/// Discovery-scoped target id used when no specific computer id is applicable.
pub const V42_DISCOVERY_TARGET_ID: &str = "v42:discovery";

/// Official `v42` CLI global option environment fallbacks (`args.rs:27-65`).
const ENV_V42_PROFILE: &str = "V42_PROFILE";
const ENV_V42_TEAM: &str = "V42_TEAM";
const ENV_V42_COMPANION_ROOT: &str = "V42_COMPANION_ROOT";
const ENV_V42_DATA_DIR: &str = "V42_DATA_DIR";

/// How the discovered `v42` executable is actually packaged on disk.
///
/// Classification inspects BOTH the file extension and the file's header magic
/// bytes so a shell/Node wrapper is never misreported as a native executable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum V42BinaryKind {
    NativeExecutable,
    NodeScript,
    ShellWrapper,
    #[default]
    Unknown,
}

impl V42BinaryKind {
    /// Classifies a binary on disk by extension and header magic bytes.
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_owned);
        let header = read_file_prefix(path, 16);
        Self::from_extension_and_header(ext.as_deref(), &header)
    }

    /// Pure classification from an optional file extension and leading header bytes.
    ///
    /// Precedence:
    /// 1. `.mjs` / `.js` / `.cjs` -> `NodeScript`
    /// 2. `.cmd` / `.bat` / `.sh` / `.ps1` -> `ShellWrapper`
    /// 3. Header magic: `MZ` PE / `\x7fELF` / Mach-O -> `NativeExecutable`
    /// 4. Header `#!`: mentions `node` -> `NodeScript`, any other shebang -> `ShellWrapper`
    /// 5. Batch-script text prefix (`@echo`, `@rem`, `rem `) -> `ShellWrapper`
    /// 6. Otherwise `Unknown`
    #[must_use]
    pub fn from_extension_and_header(ext: Option<&str>, header: &[u8]) -> Self {
        if let Some(ext) = ext {
            let lower = ext.trim_start_matches('.').to_ascii_lowercase();
            match lower.as_str() {
                "mjs" | "js" | "cjs" => return Self::NodeScript,
                "cmd" | "bat" | "sh" | "ps1" => return Self::ShellWrapper,
                _ => {}
            }
        }
        if is_native_magic(header) {
            return Self::NativeExecutable;
        }
        if header.starts_with(b"#!") {
            let first_line_end = header
                .iter()
                .position(|byte| *byte == b'\n' || *byte == b'\r')
                .unwrap_or(header.len());
            let shebang = String::from_utf8_lossy(&header[..first_line_end]).to_ascii_lowercase();
            if shebang_mentions_node(&shebang) {
                return Self::NodeScript;
            }
            return Self::ShellWrapper;
        }
        if starts_with_batch_text(header) {
            return Self::ShellWrapper;
        }
        Self::Unknown
    }

    /// True only for a native executable that needs neither Node nor a shell wrapper.
    #[must_use]
    pub fn is_native(self) -> bool {
        matches!(self, Self::NativeExecutable)
    }
}

fn is_native_magic(header: &[u8]) -> bool {
    let Some(first) = header.first() else {
        return false;
    };
    match first {
        // MZ (PE/COFF)
        b'M' => header.get(1) == Some(&b'Z'),
        // ELF
        0x7F => header.get(1..4) == Some(&b"ELF"[..]),
        // Mach-O and universal/fat binaries in both endiannesses
        0xFE => {
            header.get(1..4) == Some(&[0xED, 0xFA, 0xCE][..])
                || header.get(1..4) == Some(&[0xED, 0xFA, 0xCF][..])
        }
        0xCE => header.get(1..4) == Some(&[0xFA, 0xED, 0xFE][..]),
        0xCF => header.get(1..4) == Some(&[0xFA, 0xED, 0xFE][..]),
        0xCA => header.get(1..4) == Some(&[0xFE, 0xBA, 0xBE][..]),
        0xBE => header.get(1..4) == Some(&[0xBA, 0xFE, 0xCA][..]),
        _ => false,
    }
}

fn shebang_mentions_node(shebang: &str) -> bool {
    shebang
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == "node" || token == "nodejs")
}

fn starts_with_batch_text(header: &[u8]) -> bool {
    let first_line_end = header
        .iter()
        .position(|byte| *byte == b'\n' || *byte == b'\r')
        .unwrap_or(header.len());
    let first_line = String::from_utf8_lossy(&header[..first_line_end])
        .trim_start()
        .to_ascii_lowercase();
    first_line.starts_with("@echo")
        || first_line.starts_with("@rem")
        || first_line.starts_with("rem ")
        || first_line.starts_with("::")
}

fn read_file_prefix(path: &Path, max_bytes: usize) -> Vec<u8> {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let mut filled = 0;
    while filled < max_bytes {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return Vec::new(),
        }
    }
    buf.truncate(filled);
    buf
}

fn read_text_prefix(path: &Path, max_bytes: usize) -> String {
    let bytes = read_file_prefix(path, max_bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn shell_wrapper_invokes_node(path: &Path) -> bool {
    let text = read_text_prefix(path, 16 * 1024).to_ascii_lowercase();
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == "node" || token == "nodejs")
}

fn independent_of_node(kind: V42BinaryKind, path: &Path) -> bool {
    match kind {
        V42BinaryKind::NativeExecutable => true,
        V42BinaryKind::NodeScript | V42BinaryKind::Unknown => false,
        V42BinaryKind::ShellWrapper => !shell_wrapper_invokes_node(path),
    }
}

fn normalize_path_key(path: &str) -> String {
    let normalized = path.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() && normalized.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Single unified V42 context source.
///
/// Carries BOTH the CLI global options forwarded before every subcommand AND
/// the namespace material used for canonical target keys and input domains.
/// `control`, `stream`, `list_computers`, and discovery records all derive
/// their argv, [`RemoteTargetKey`], and [`InputDomain`] from this one value so
/// display identity and actual execution identity can never diverge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42GlobalOptions {
    #[serde(default = "default_agent_name")]
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
}

fn default_agent_name() -> String {
    "kiki".to_owned()
}

impl Default for V42GlobalOptions {
    fn default() -> Self {
        Self {
            agent_name: default_agent_name(),
            companion_root: None,
            profile: None,
            team_id: None,
            data_dir: None,
        }
    }
}

impl V42GlobalOptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Projects a legacy [`V42Namespace`] into the unified context.
    #[must_use]
    pub fn from_namespace(namespace: &V42Namespace) -> Self {
        Self {
            agent_name: default_agent_name(),
            companion_root: non_empty(namespace.companion_root.as_deref()).map(str::to_owned),
            profile: non_empty(Some(namespace.profile.as_str())).map(str::to_owned),
            team_id: non_empty(namespace.team_id.as_deref()).map(str::to_owned),
            data_dir: None,
        }
    }

    /// Resolves the effective context using the official CLI env fallbacks
    /// (`V42_PROFILE`, `V42_TEAM`, `V42_COMPANION_ROOT`, `V42_DATA_DIR`).
    ///
    /// Explicit non-empty fields always win. An explicit `"default"` profile
    /// stays explicit so argv carries `--profile default` and overrides any
    /// inherited `V42_PROFILE`; an unset field inherits the matching env value.
    #[must_use]
    pub fn resolve_effective(&self) -> Self {
        self.resolve_effective_with_env(|key| std::env::var(key).ok())
    }

    /// Pure, testable variant of [`V42GlobalOptions::resolve_effective`] with an
    /// injectable env lookup (safe under concurrent tests).
    #[must_use]
    pub fn resolve_effective_with_env<F>(&self, env_lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let pick = |explicit: Option<&str>, env_key: &str| -> Option<String> {
            match non_empty(explicit) {
                Some(value) => Some(value.to_owned()),
                None => env_lookup(env_key)
                    .and_then(|value| non_empty(Some(value.as_str())).map(str::to_owned)),
            }
        };
        Self {
            agent_name: self.agent_name.clone(),
            companion_root: pick(self.companion_root.as_deref(), ENV_V42_COMPANION_ROOT),
            profile: pick(self.profile.as_deref(), ENV_V42_PROFILE),
            team_id: pick(self.team_id.as_deref(), ENV_V42_TEAM),
            data_dir: pick(self.data_dir.as_deref(), ENV_V42_DATA_DIR),
        }
    }

    /// Compatibility projection to [`V42Namespace`].
    #[must_use]
    pub fn namespace(&self) -> V42Namespace {
        let effective = self.resolve_effective();
        V42Namespace {
            profile: effective.profile.unwrap_or_default(),
            team_id: effective.team_id,
            companion_root: effective.companion_root,
        }
    }

    /// Canonical namespace key embedded in [`RemoteTargetKey::V42Desktop`].
    ///
    /// Derived from the effective context (`profile`, `team_id`,
    /// `companion_root`, `data_dir`) so inherited env values and `--data-dir`
    /// always scope target keys and input domains. Empty / `"default"` profile
    /// with no team, companion root, or data dir yields an empty string (the
    /// default namespace).
    #[must_use]
    pub fn namespace_key(&self) -> String {
        self.resolve_effective().namespace_key_effective()
    }

    fn namespace_key_effective(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(profile) = non_empty(self.profile.as_deref())
            && !profile.eq_ignore_ascii_case("default")
        {
            parts.push(format!("profile:{profile}"));
        }
        if let Some(team_id) = non_empty(self.team_id.as_deref()) {
            parts.push(format!("team:{team_id}"));
        }
        if let Some(root) = non_empty(self.companion_root.as_deref()) {
            parts.push(format!("companion:{}", normalize_path_key(root)));
        }
        if let Some(data_dir) = non_empty(self.data_dir.as_deref()) {
            parts.push(format!("data_dir:{}", normalize_path_key(data_dir)));
        }
        parts.join("|")
    }

    #[must_use]
    pub fn is_default_namespace(&self) -> bool {
        self.namespace_key().is_empty()
    }

    /// Canonical desktop target key for `computer_id` under this context.
    #[must_use]
    pub fn canonical_target_key(&self, computer_id: &str) -> RemoteTargetKey {
        RemoteTargetKey::V42Desktop {
            namespace: self.namespace_key(),
            computer_id: computer_id.trim().to_owned(),
        }
    }

    /// Canonical external target id (`v42:<namespace>/<computer_id>:desktop`).
    #[must_use]
    pub fn target_id(&self, computer_id: &str) -> String {
        self.canonical_target_key(computer_id).canonical_id()
    }

    /// Remote input domain for write actions on this computer.
    #[must_use]
    pub fn input_domain(&self, computer_id: &str) -> InputDomain {
        InputDomain::new(format!("remote:{}", self.target_id(computer_id)))
    }

    /// Full input domain requirement for write actions (remote only; never local desktop).
    #[must_use]
    pub fn input_domain_requirement(&self, computer_id: &str) -> InputDomainRequirement {
        self.canonical_target_key(computer_id).write_input_domains()
    }

    /// Canonical CLI global argv prefix matching `v42-client.mjs:buildGlobalArgs`.
    ///
    /// Built from the effective context so any dimension inherited from the
    /// environment (or an explicit `--profile default`) is carried explicitly in
    /// argv, matching the canonical key and input domain derivation.
    #[must_use]
    pub fn to_cli_args(&self) -> Vec<String> {
        self.resolve_effective().to_cli_args_effective()
    }

    fn to_cli_args_effective(&self) -> Vec<String> {
        let agent_name = self.agent_name.trim();
        let agent_name = if agent_name.is_empty() {
            "kiki"
        } else {
            agent_name
        };
        let mut args = vec![
            "--format".to_owned(),
            "json".to_owned(),
            "--agent-name".to_owned(),
            agent_name.to_owned(),
        ];
        if let Some(root) = non_empty(self.companion_root.as_deref()) {
            args.push("--companion-root".to_owned());
            args.push(root.to_owned());
        }
        if let Some(profile) = non_empty(self.profile.as_deref()) {
            args.push("--profile".to_owned());
            args.push(profile.to_owned());
        }
        if let Some(team_id) = non_empty(self.team_id.as_deref()) {
            args.push("--team".to_owned());
            args.push(team_id.to_owned());
        }
        if let Some(data_dir) = non_empty(self.data_dir.as_deref()) {
            args.push("--data-dir".to_owned());
            args.push(data_dir.to_owned());
        }
        args
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_team_id(mut self, team_id: impl Into<String>) -> Self {
        self.team_id = Some(team_id.into());
        self
    }

    #[must_use]
    pub fn with_companion_root(mut self, companion_root: impl Into<String>) -> Self {
        self.companion_root = Some(companion_root.into());
        self
    }

    #[must_use]
    pub fn with_data_dir(mut self, data_dir: impl Into<String>) -> Self {
        self.data_dir = Some(data_dir.into());
        self
    }

    #[must_use]
    pub fn with_agent_name(mut self, agent_name: impl Into<String>) -> Self {
        self.agent_name = agent_name.into();
        self
    }
}

/// Builds the canonical `v42` global argv prefix matching `v42-client.mjs:buildGlobalArgs`.
#[must_use]
pub fn build_global_args(options: &V42GlobalOptions) -> Vec<String> {
    options.to_cli_args()
}

/// Namespace projection scoping V42 computer identity (`profile` / `team` / `companion_root`).
///
/// Retained for compatibility with `parse_computer_list_json`; authority for
/// CLI argv, target keys, and input domains is [`V42GlobalOptions`].
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42Namespace {
    #[serde(default)]
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_root: Option<String>,
}

impl V42Namespace {
    #[must_use]
    pub fn new(
        profile: impl Into<String>,
        team_id: Option<String>,
        companion_root: Option<String>,
    ) -> Self {
        Self {
            profile: profile.into(),
            team_id,
            companion_root,
        }
    }

    /// Canonical namespace key (delegates to the unified [`V42GlobalOptions`] derivation).
    #[must_use]
    pub fn namespace_key(&self) -> String {
        V42GlobalOptions::from_namespace(self).namespace_key()
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        self.namespace_key().is_empty()
    }
}

/// A discovered Vibe42 Computer record keyed strictly by `(namespace, computer_id)`.
///
/// Display labels (`label`) are NOT identity: two computers with the same label
/// remain two distinct records and two distinct target keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42ComputerRecord {
    /// Unified context under which this computer was discovered.
    pub context: V42GlobalOptions,
    pub computer_id: String,
    pub label: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default)]
    pub featureset: Vec<String>,
    pub has_desktop: bool,
}

impl V42ComputerRecord {
    #[must_use]
    pub fn namespace_key(&self) -> String {
        self.context.namespace_key()
    }

    /// Stable target key for this computer's remote desktop.
    #[must_use]
    pub fn target_key(&self) -> RemoteTargetKey {
        self.context.canonical_target_key(&self.computer_id)
    }

    /// Canonical external target ID (`v42:<computer_id>:desktop`, with namespace qualifier when set).
    #[must_use]
    pub fn target_id(&self) -> String {
        self.target_key().canonical_id()
    }

    /// Remote input domain for this computer.
    #[must_use]
    pub fn input_domain(&self) -> InputDomain {
        self.context.input_domain(&self.computer_id)
    }

    /// Identity equality is strictly `(namespace_key, computer_id)`.
    #[must_use]
    pub fn same_identity(&self, other: &Self) -> bool {
        self.context.namespace_key() == other.context.namespace_key()
            && self.computer_id == other.computer_id
    }
}

/// Deduplicating catalog of V42 computers keyed strictly by `(namespace_key, computer_id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct V42ComputerCatalog {
    entries: std::collections::BTreeMap<(String, String), V42ComputerRecord>,
}

impl V42ComputerCatalog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn from_records(records: impl IntoIterator<Item = V42ComputerRecord>) -> Self {
        let mut catalog = Self::new();
        for record in records {
            catalog.insert(record);
        }
        catalog
    }

    /// Inserts a record under `(namespace_key, computer_id)`, returning any previous record.
    pub fn insert(&mut self, record: V42ComputerRecord) -> Option<V42ComputerRecord> {
        let key = (record.namespace_key(), record.computer_id.clone());
        self.entries.insert(key, record)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn get(&self, namespace_key: &str, computer_id: &str) -> Option<&V42ComputerRecord> {
        self.entries
            .get(&(namespace_key.to_owned(), computer_id.to_owned()))
    }

    pub fn records(&self) -> impl Iterator<Item = &V42ComputerRecord> {
        self.entries.values()
    }

    /// Resolves a computer reference: exact `computer_id` first; otherwise a
    /// display-label match only when it is unambiguous across the namespace.
    ///
    /// Ambiguous labels return `InvalidArguments` instead of guessing or merging.
    pub fn resolve_unique(
        &self,
        namespace_key: &str,
        query: &str,
    ) -> Result<&V42ComputerRecord, RemoteDriverError> {
        let needle = query.trim();
        if needle.is_empty() {
            return Err(RemoteDriverError::InvalidArguments(
                "computer reference must not be empty".to_owned(),
            ));
        }
        if let Some(exact) = self.get(namespace_key, needle) {
            return Ok(exact);
        }
        let mut label_matches: Vec<&V42ComputerRecord> = self
            .records()
            .filter(|record| record.namespace_key() == namespace_key && record.label == needle)
            .collect();
        match label_matches.len() {
            0 => Err(RemoteDriverError::NotFound(format!(
                "no V42 computer matched `{needle}` in namespace `{namespace_key}`"
            ))),
            1 => label_matches
                .pop()
                .ok_or_else(|| RemoteDriverError::NotFound(needle.to_owned())),
            _ => Err(RemoteDriverError::InvalidArguments(format!(
                "ambiguous V42 computer label `{needle}`: specify the stable computer_id instead"
            ))),
        }
    }

    /// Resolves a computer reference inside a unified [`V42GlobalOptions`] context.
    pub fn resolve_unique_in_context(
        &self,
        context: &V42GlobalOptions,
        query: &str,
    ) -> Result<&V42ComputerRecord, RemoteDriverError> {
        self.resolve_unique(&context.namespace_key(), query)
    }
}

/// Parses `v42 computer list --format json` output or the `v42 resources` fallback.
///
/// Compatibility wrapper projecting `namespace` into [`V42GlobalOptions`].
pub fn parse_computer_list_json(
    raw: &str,
    namespace: &V42Namespace,
) -> Result<Vec<V42ComputerRecord>, RemoteDriverError> {
    parse_computer_list_json_with_context(raw, &V42GlobalOptions::from_namespace(namespace))
}

/// Parses `v42 computer list --format json` output or the `v42 resources` fallback
/// under the unified [`V42GlobalOptions`] context.
///
/// Accepted shapes:
/// - `{ "ok": true, "data": { "computers": [...] } }`
/// - `{ "ok": true, "data": [...] }`
/// - `{ "computers": [...] }` (including `resources` fallback payloads)
/// - `[...]`
///
/// Individual malformed entries (non-objects or missing `id`) are skipped without
/// failing valid siblings. Records are never merged by display label.
pub fn parse_computer_list_json_with_context(
    raw: &str,
    context: &V42GlobalOptions,
) -> Result<Vec<V42ComputerRecord>, RemoteDriverError> {
    let trimmed = raw.trim();
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        RemoteDriverError::Protocol(format!("invalid v42 computer list JSON: {err}"))
    })?;
    let payload = unwrap_json_envelope(parsed)?;
    parse_computer_payload(payload, context, false)
}

fn parse_computer_payload(
    payload: Value,
    context: &V42GlobalOptions,
    allow_missing_computers: bool,
) -> Result<Vec<V42ComputerRecord>, RemoteDriverError> {
    let items: &[Value] = match &payload {
        Value::Array(items) => items.as_slice(),
        Value::Object(map) => match map.get("computers").and_then(Value::as_array) {
            Some(items) => items.as_slice(),
            None if allow_missing_computers => &[],
            None => {
                return Err(RemoteDriverError::Protocol(
                    "expected a v42 computer array or `{ \"computers\": [...] }`".to_owned(),
                ));
            }
        },
        _ if allow_missing_computers => &[],
        _ => {
            return Err(RemoteDriverError::Protocol(
                "expected a v42 computer array or `{ \"computers\": [...] }`".to_owned(),
            ));
        }
    };
    let effective_context = context.resolve_effective();
    let mut records = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(computer_id) = obj
            .get("id")
            .or_else(|| obj.get("computer_id"))
            .or_else(|| obj.get("computerId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let label = obj
            .get("name")
            .or_else(|| obj.get("displayName"))
            .or_else(|| obj.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(computer_id)
            .to_owned();
        let online = obj
            .get("online")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let platform = obj
            .get("platform")
            .or_else(|| obj.get("os"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let featureset: Vec<String> = obj
            .get("featureset")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        // Mirror `cua-provider.mjs`: an absent featureset means desktop-capable;
        // an explicit featureset must include `desktop.v1`.
        let has_desktop = featureset.is_empty() || featureset.iter().any(|f| f == "desktop.v1");
        records.push(V42ComputerRecord {
            context: effective_context.clone(),
            computer_id: computer_id.to_owned(),
            label,
            online,
            platform,
            featureset,
            has_desktop,
        });
    }
    Ok(records)
}

fn unwrap_json_envelope(value: Value) -> Result<Value, RemoteDriverError> {
    let Value::Object(mut map) = value else {
        return Ok(value);
    };
    if let Some(ok) = map.get("ok").and_then(Value::as_bool) {
        if ok {
            return Ok(map.remove("data").unwrap_or(Value::Null));
        }
        let error = map.get("error");
        let code = error
            .and_then(|err| err.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("v42_error");
        let message = error
            .and_then(|err| err.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("v42 command failed");
        let status = error.and_then(|err| {
            err.get("status")
                .or_else(|| err.get("httpStatus"))
                .or_else(|| err.get("http_status"))
                .and_then(Value::as_u64)
        });
        return Err(classify_v42_cli_error(
            code,
            message,
            status,
            V42_DISCOVERY_TARGET_ID,
        ));
    }
    if !map.contains_key("computers")
        && let Some(data) = map.remove("data")
        && (data.is_array() || data.get("computers").is_some())
    {
        return Ok(data);
    }
    Ok(Value::Object(map))
}

fn is_auth_error_code(code: &str, message: &str, status: Option<u64>) -> bool {
    let code_lower = code.to_ascii_lowercase();
    if matches!(
        code_lower.as_str(),
        "not_logged_in"
            | "unauthorized"
            | "auth_required"
            | "login_required"
            | "unauthenticated"
            | "forbidden"
            | "permission_denied"
            | "capability_denied"
    ) {
        return true;
    }
    if matches!(status, Some(401) | Some(403)) {
        return true;
    }
    let msg = message.to_ascii_lowercase();
    msg.contains("not logged in")
        || msg.contains("login required")
        || msg.contains("sign in")
        || msg.contains("unauthorized")
        || msg.contains("authentication required")
}

fn is_transport_error_code(code: &str, message: &str) -> bool {
    let code_lower = code.to_ascii_lowercase();
    if matches!(
        code_lower.as_str(),
        "companion_unavailable"
            | "transport"
            | "transport_error"
            | "offline"
            | "connection_refused"
            | "econnrefused"
            | "timeout"
            | "desktop_timeout"
            | "network_error"
            | "unreachable"
    ) {
        return true;
    }
    let msg = message.to_ascii_lowercase();
    msg.contains("offline")
        || msg.contains("connection refused")
        || msg.contains("companion unavailable")
        || msg.contains("unreachable")
        || msg.contains("timed out")
}

/// Maps an official CLI error code/message/status onto the unified error surface
/// with immediate diagnostic redaction.
fn classify_v42_cli_error(
    code: &str,
    message: &str,
    status: Option<u64>,
    target_id: &str,
) -> RemoteDriverError {
    let safe_code = redact_diagnostic_text(code, std::iter::empty::<&str>());
    let safe_message = redact_diagnostic_text(message, std::iter::empty::<&str>());
    if safe_code.eq_ignore_ascii_case("cli_upgrade_required") {
        return RemoteDriverError::CliUpgradeRequired {
            message: safe_message,
            bin_path: None,
        };
    }
    if is_auth_error_code(&safe_code, &safe_message, status) {
        return RemoteDriverError::AuthRequired {
            target_id: target_id.to_owned(),
            message: format!("{safe_code}: {safe_message}"),
        };
    }
    if is_transport_error_code(&safe_code, &safe_message) {
        return RemoteDriverError::Transport(format!("v42 CLI transport error ({safe_code}): {safe_message}"));
    }
    RemoteDriverError::ExecutionFailed(format!(
        "v42 CLI error ({safe_code}): {safe_message}"
    ))
}

/// Capabilities detected from `v42 --help` and `v42 desktop --help`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42HelpCapabilities {
    pub has_desktop_control: bool,
    pub has_desktop_stream: bool,
    pub has_computer_list: bool,
    pub has_companion_root_flag: bool,
}

/// Parses top-level and `desktop --help` output into capability flags.
#[must_use]
pub fn parse_help_outputs(global_help: &str, desktop_help: &str) -> V42HelpCapabilities {
    let has_desktop_control = has_leading_subcommand(desktop_help, "control");
    let has_desktop_stream = has_leading_subcommand(desktop_help, "stream");
    let has_computer_list = has_leading_subcommand(global_help, "computer")
        || has_leading_subcommand(desktop_help, "computer");
    let has_companion_root_flag =
        global_help.contains("--companion-root") || desktop_help.contains("--companion-root");
    V42HelpCapabilities {
        has_desktop_control,
        has_desktop_stream,
        has_computer_list,
        has_companion_root_flag,
    }
}

fn has_leading_subcommand(help: &str, name: &str) -> bool {
    help.lines().any(|line| {
        let trimmed = line.trim_start();
        match trimmed.strip_prefix(name) {
            Some(rest) => rest.is_empty() || rest.starts_with(char::is_whitespace),
            None => false,
        }
    })
}

/// Extracts a version string from `v42 --version` output.
#[must_use]
pub fn parse_version_output(output: &str) -> Option<String> {
    let line = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()?;
    if let Ok(parsed) = serde_json::from_str::<Value>(line) {
        if let Some(version) = parsed
            .get("version")
            .or_else(|| parsed.get("data").and_then(|data| data.get("version")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(redact_diagnostic_text(version, std::iter::empty::<&str>()));
        }
    }
    Some(redact_diagnostic_text(line, std::iter::empty::<&str>()))
}

/// Result of probing an installed `v42` binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42CliInfo {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub binary_kind: V42BinaryKind,
    pub independent_of_node: bool,
    pub has_desktop_control: bool,
    pub has_desktop_stream: bool,
    pub has_computer_list: bool,
    pub has_companion_root_flag: bool,
}

/// Probe configuration for discovering and inspecting the official `v42` CLI.
#[derive(Clone, Debug)]
pub struct V42CliProbe {
    pub explicit_override: Option<PathBuf>,
    /// Per subprocess; zero waits for completion or caller cancellation.
    pub probe_timeout_ms: u64,
}

impl Default for V42CliProbe {
    fn default() -> Self {
        Self {
            explicit_override: None,
            probe_timeout_ms: 8_000,
        }
    }
}

impl V42CliProbe {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_override(path: impl Into<PathBuf>) -> Self {
        Self {
            explicit_override: Some(path.into()),
            ..Self::default()
        }
    }

    /// Discovers the `v42` binary using the explicit override, env overrides,
    /// Vibe42 Companion install paths, and `PATH`.
    pub fn discover_binary(&self) -> Result<PathBuf, RemoteDriverError> {
        discover_v42_binary(self.explicit_override.as_deref())
    }

    /// Force a fresh probe of this binary, even during failure backoff.
    pub fn reset_cache(&self) -> Result<(), RemoteDriverError> {
        let path = self.discover_binary()?;
        if let Ok(key) = path.canonicalize() {
            PROBES.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        }
        Ok(())
    }

    /// Discovers and probes the `v42` CLI (`--version`, `--help`, `desktop --help`).
    pub async fn probe(&self) -> Result<V42CliInfo, RemoteDriverError> {
        let path = self.discover_binary()?;
        probe_v42_cli(&path, self.probe_timeout_ms).await
    }
}

/// Discovers an installed `v42` binary without spawning it.
pub fn discover_v42_binary(explicit_override: Option<&Path>) -> Result<PathBuf, RemoteDriverError> {
    if let Some(explicit) = explicit_override {
        if explicit.is_file() {
            return Ok(explicit.to_path_buf());
        }
        return Err(RemoteDriverError::NotFound(format!(
            "configured v42 binary was not found or is not executable: {}",
            explicit.display()
        )));
    }
    for key in ["KIKI_V42_BIN", "V42_BIN"] {
        if let Some(value) = std::env::var_os(key) {
            let trimmed = value.to_string_lossy().trim().to_owned();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    let local_app_data = resolve_local_app_data();
    let home = resolve_home_dir();
    let path_env = std::env::var("PATH")
        .or_else(|_| std::env::var("Path"))
        .unwrap_or_default();
    let is_windows = cfg!(windows);
    for candidate in candidate_v42_paths(
        local_app_data.as_deref(),
        home.as_deref(),
        &path_env,
        is_windows,
    ) {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(RemoteDriverError::NotFound(
        "Vibe42 CLI (v42) was not found. Install Vibe42 Companion, set KIKI_V42_BIN, or pass an explicit override."
            .to_owned(),
    ))
}

fn resolve_home_dir() -> Option<PathBuf> {
    for key in ["USERPROFILE", "HOME"] {
        if let Some(value) = std::env::var_os(key)
            && !value.is_empty()
        {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn resolve_local_app_data() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    if let Some(value) = std::env::var_os("LOCALAPPDATA")
        && !value.is_empty()
    {
        return Some(PathBuf::from(value));
    }
    resolve_home_dir().map(|home| home.join("AppData").join("Local"))
}

/// Pure candidate path enumeration in discovery priority order.
#[must_use]
pub fn candidate_v42_paths(
    local_app_data: Option<&Path>,
    home: Option<&Path>,
    path_env: &str,
    is_windows: bool,
) -> Vec<PathBuf> {
    let bin_names: &[&str] = if is_windows {
        &["v42.exe", "v42.cmd", "v42.ps1", "v42"]
    } else {
        &["v42"]
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_dir = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if is_windows {
        if let Some(local) = local_app_data {
            push_dir(local.join("ai.vibecafe.v42.companion").join("bin"));
            push_dir(local.join("ai.vibecafe.v42.companion"));
            push_dir(local.join("Vibe42").join("bin"));
            push_dir(local.join("Vibe42"));
            push_dir(local.join("Programs").join("Vibe42").join("bin"));
            push_dir(local.join("Programs").join("Vibe42"));
        }
        if let Some(home) = home {
            push_dir(home.join(".v42").join("bin"));
            push_dir(home.join(".vibe42").join("bin"));
            push_dir(home.join(".local").join("bin"));
        }
    } else {
        if let Some(home) = home {
            push_dir(home.join(".v42").join("bin"));
            push_dir(
                home.join("Library")
                    .join("Application Support")
                    .join("ai.vibecafe.v42.companion")
                    .join("bin"),
            );
            push_dir(home.join(".vibe42").join("bin"));
            push_dir(home.join(".local").join("bin"));
        }
        push_dir(PathBuf::from(
            "/Applications/Vibe42.app/Contents/Resources/bin",
        ));
        push_dir(PathBuf::from("/Applications/Vibe42.app/Contents/MacOS"));
        push_dir(PathBuf::from("/usr/local/bin"));
        push_dir(PathBuf::from("/usr/bin"));
    }
    let delimiter = if is_windows { ';' } else { ':' };
    for entry in path_env.split(delimiter).map(str::trim) {
        if !entry.is_empty() {
            push_dir(PathBuf::from(entry));
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in &dirs {
        for name in bin_names {
            let candidate = dir.join(name);
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// Resolves the concrete program + argv used to execute a `v42` binary of the
/// given kind (Node scripts run through `node`, Windows batch wrappers through
/// `cmd.exe /d /s /c`, shell scripts through `sh`).
#[must_use]
pub fn build_program_and_args(
    bin_path: &Path,
    kind: V42BinaryKind,
    args: &[String],
) -> (String, Vec<String>) {
    let bin = bin_path.to_string_lossy().into_owned();
    let ext = bin_path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    match kind {
        V42BinaryKind::NodeScript => {
            let mut full_args = Vec::with_capacity(args.len() + 1);
            full_args.push(bin);
            full_args.extend(args.iter().cloned());
            ("node".to_owned(), full_args)
        }
        V42BinaryKind::ShellWrapper => {
            if cfg!(windows) && (ext == "cmd" || ext == "bat") {
                let mut full_args = vec!["/d".to_owned(), "/s".to_owned(), "/c".to_owned(), bin];
                full_args.extend(args.iter().cloned());
                ("cmd.exe".to_owned(), full_args)
            } else if ext == "ps1" {
                let mut full_args = vec!["-NoProfile".to_owned(), "-File".to_owned(), bin];
                full_args.extend(args.iter().cloned());
                ("pwsh".to_owned(), full_args)
            } else if ext == "sh" {
                let mut full_args = vec![bin];
                full_args.extend(args.iter().cloned());
                ("sh".to_owned(), full_args)
            } else {
                (bin, args.to_vec())
            }
        }
        V42BinaryKind::NativeExecutable | V42BinaryKind::Unknown => (bin, args.to_vec()),
    }
}

/// Applies `CREATE_NO_WINDOW` on Windows so spawned CLI probes never flash a console.
pub(crate) fn apply_no_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(crate::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn effective_timeout_ms(requested: u64, default: u64) -> u64 {
    if requested == 0 { default } else { requested }
}

struct ProbeCapture {
    stdout: String,
    stderr: String,
    success: bool,
}

async fn capture_probe_command(
    bin_path: &Path,
    kind: V42BinaryKind,
    args: &[&str],
    timeout_ms: u64,
) -> Result<ProbeCapture, RemoteDriverError> {
    let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let (program, full_args) = build_program_and_args(bin_path, kind, &owned_args);
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&full_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if std::env::var_os("V42_AGENT_NAME").is_none() {
        cmd.env("V42_AGENT_NAME", "kiki");
    }
    apply_no_window(&mut cmd);
    let operation = if args.is_empty() {
        "v42_probe".to_owned()
    } else {
        redact_diagnostic_text(
            &format!("v42_probe:{}", args.join(" ")),
            std::iter::empty::<&str>(),
        )
    };
    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RemoteDriverError::NotFound(format!(
                "failed to run v42 binary {}: {err}",
                bin_path.display()
            ))
        } else {
            RemoteDriverError::ExecutionFailed(format!(
                "failed to spawn v42 binary {}: {err}",
                bin_path.display()
            ))
        }
    })?;
    let wait = child.wait_with_output();
    let output = if timeout_ms == 0 {
        wait.await
    } else {
        tokio::time::timeout(Duration::from_millis(timeout_ms), wait)
            .await
            .map_err(|_| RemoteDriverError::Timeout { operation, timeout_ms })?
    }
    .map_err(|err| {
        RemoteDriverError::ExecutionFailed(format!(
            "failed to collect v42 probe output from {}: {err}",
            bin_path.display()
        ))
    })?;
    Ok(ProbeCapture {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    })
}

struct CachedProbe {
    stamp: (u64, SystemTime),
    result: Result<V42CliInfo, RemoteDriverError>,
    retry: Option<(Instant, u64)>,
}

type ProbeSlot = Arc<tokio::sync::Mutex<Option<CachedProbe>>>;
static PROBES: LazyLock<Mutex<HashMap<PathBuf, ProbeSlot>>> = LazyLock::new(Mutex::default);

/// Probes a `v42` binary's version, binary kind, Node independence, and desktop
/// / computer-list subcommand support without opening any remote connection.
pub async fn probe_v42_cli(
    bin_path: &Path,
    timeout_ms: u64,
) -> Result<V42CliInfo, RemoteDriverError> {
    let Ok(key) = bin_path.canonicalize() else {
        return inspect_binary(bin_path, timeout_ms).await.map(|(info, _)| info);
    };
    let slot = PROBES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.clone())
        .or_default()
        .clone();
    // Single-flight per binary. Dropping a cancelled probe unlocks its slot for a retry.
    let mut cached = slot.lock().await;
    let Ok(stamp) = key.metadata().and_then(|m| Ok((m.len(), m.modified()?))) else {
        return inspect_binary(bin_path, timeout_ms).await.map(|(info, _)| info);
    };
    if let Some(entry) = cached.as_ref()
        && entry.stamp == stamp
        && entry.retry.is_none_or(|(at, budget)| {
            let backoff = std::env::var("KIKIDIVE_V42_PROBE_BACKOFF_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30_000);
            budget == timeout_ms && at.elapsed() < Duration::from_millis(backoff)
        })
    {
        let mut info = entry.result.clone()?;
        info.path = bin_path.to_string_lossy().into_owned();
        return Ok(info);
    }
    let inspected = inspect_binary(bin_path, timeout_ms).await;
    let complete = matches!(inspected, Ok((_, true)));
    let result = inspected.map(|(info, _)| info);
    *cached = Some(CachedProbe {
        stamp,
        result: result.clone(),
        retry: (!complete).then(|| (Instant::now(), timeout_ms)),
    });
    result
}

async fn inspect_binary(
    bin_path: &Path,
    timeout_ms: u64,
) -> Result<(V42CliInfo, bool), RemoteDriverError> {
    let kind = V42BinaryKind::from_path(bin_path);
    let version_capture = capture_probe_command(bin_path, kind, &["--version"], timeout_ms).await?;
    if !version_capture.success {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "v42_probe:--version failed: {}", combine_help(&version_capture)
        )));
    }
    let version = parse_version_output(&version_capture.stdout)
        .or_else(|| parse_version_output(&version_capture.stderr));
    let global = capture_probe_command(bin_path, kind, &["--help"], timeout_ms).await;
    let desktop = capture_probe_command(bin_path, kind, &["desktop", "--help"], timeout_ms).await;
    // Keep best-effort capability discovery, but never cache transient failures forever.
    let complete = global.as_ref().is_ok_and(|c| c.success) && desktop.as_ref().is_ok_and(|c| c.success);
    let caps = parse_help_outputs(
        &global.as_ref().map(combine_help).unwrap_or_default(),
        &desktop.as_ref().map(combine_help).unwrap_or_default(),
    );
    let info = V42CliInfo {
        path: bin_path.to_string_lossy().into_owned(),
        version,
        binary_kind: kind,
        independent_of_node: independent_of_node(kind, bin_path),
        has_desktop_control: caps.has_desktop_control,
        has_desktop_stream: caps.has_desktop_stream,
        has_computer_list: caps.has_computer_list,
        has_companion_root_flag: caps.has_companion_root_flag,
    };
    Ok((info, complete))
}

fn combine_help(capture: &ProbeCapture) -> String {
    let safe_stdout = redact_diagnostic_text(&capture.stdout, std::iter::empty::<&str>());
    let safe_stderr = redact_diagnostic_text(&capture.stderr, std::iter::empty::<&str>());
    if safe_stdout.trim().is_empty() {
        safe_stderr
    } else if safe_stderr.trim().is_empty() || capture.success {
        safe_stdout
    } else {
        format!("{safe_stdout}\n{safe_stderr}")
    }
}

/// Structured output of one official `v42` CLI invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V42CommandOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Builds the official `computer list --format json` argv for `ctx`.
#[must_use]
pub fn build_list_computers_args(ctx: &V42GlobalOptions) -> Vec<String> {
    let mut argv = ctx.to_cli_args();
    argv.push("computer".to_owned());
    argv.push("list".to_owned());
    argv
}

/// Builds the fallback `resources` argv for `ctx`.
#[must_use]
pub fn build_resources_args(ctx: &V42GlobalOptions) -> Vec<String> {
    let mut argv = ctx.to_cli_args();
    argv.push("resources".to_owned());
    argv
}

/// Runs one `v42` CLI command as a child process (used by [`list_computers`]).
async fn default_v42_command_runner(
    bin_path: std::path::PathBuf,
    argv: Vec<String>,
    timeout_ms: u64,
) -> Result<V42CommandOutput, RemoteDriverError> {
    if !bin_path.is_file() {
        return Err(RemoteDriverError::NotFound(format!(
            "v42 binary was not found or is not executable: {}",
            bin_path.display()
        )));
    }
    let kind = V42BinaryKind::from_path(&bin_path);
    let (program, full_args) = build_program_and_args(&bin_path, kind, &argv);
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&full_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if std::env::var_os("V42_AGENT_NAME").is_none() {
        cmd.env("V42_AGENT_NAME", "kiki");
    }
    apply_no_window(&mut cmd);
    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RemoteDriverError::NotFound(format!(
                "failed to run v42 binary {}: {err}",
                bin_path.display()
            ))
        } else {
            RemoteDriverError::ExecutionFailed(format!(
                "failed to spawn v42 binary {}: {err}",
                bin_path.display()
            ))
        }
    })?;
    let effective_ms = effective_timeout_ms(timeout_ms, DEFAULT_V42_COMMAND_TIMEOUT_MS);
    let operation = redact_diagnostic_text(
        &format!("v42:{}", argv.join(" ")),
        std::iter::empty::<&str>(),
    );
    let output = tokio::time::timeout(
        Duration::from_millis(effective_ms),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| RemoteDriverError::Timeout {
        operation,
        timeout_ms: effective_ms,
    })?
    .map_err(|err| {
        RemoteDriverError::Transport(format!("failed to collect v42 output: {err}"))
    })?;
    Ok(V42CommandOutput {
        exit_code: output.status.code(),
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Classifies a failed `v42` command output.
///
/// Returns `(error, unsupported_command)` where `unsupported_command` is true
/// ONLY when the CLI rejected `computer list` as an unknown subcommand / usage
/// error, in which case `list_computers` falls back to `resources`. Auth,
/// binary-missing, offline/transport, and execution failures NEVER silently
/// fall back to an empty list.
fn classify_command_failure(
    output: &V42CommandOutput,
    ctx: &V42GlobalOptions,
) -> (RemoteDriverError, bool) {
    let stdout_trimmed = output.stdout.trim();
    let stderr_safe = redact_diagnostic_text(&output.stderr, std::iter::empty::<&str>());
    // Try JSON envelope from stdout first, then stderr.
    let envelope_json = serde_json::from_str::<Value>(stdout_trimmed)
        .ok()
        .or_else(|| {
            stderr_safe
                .lines()
                .rev()
                .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        });
    if let Some(Value::Object(map)) = envelope_json {
        if let Some(error_obj) = map.get("error") {
            let code = error_obj
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("v42_error");
            let message = error_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("v42 command failed");
            let status = error_obj
                .get("status")
                .or_else(|| error_obj.get("httpStatus"))
                .or_else(|| error_obj.get("http_status"))
                .and_then(Value::as_u64);
            let code_lower = code.to_ascii_lowercase();
            if is_auth_error_code(code, message, status) {
                return (
                    classify_v42_cli_error(
                        code,
                        message,
                        status,
                        &ctx.target_id("*"),
                    ),
                    false,
                );
            }
            if code_lower == "invalid_argument" || code_lower == "cli_upgrade_required" {
                return (
                    classify_v42_cli_error(code, message, status, &ctx.target_id("*")),
                    true,
                );
            }
            return (
                classify_v42_cli_error(code, message, status, &ctx.target_id("*")),
                false,
            );
        }
    }
    let combined = format!(
        "{}\n{}",
        redact_diagnostic_text(stdout_trimmed, std::iter::empty::<&str>()),
        stderr_safe
    );
    let lower = combined.to_ascii_lowercase();
    if is_auth_error_code("", &combined, None) {
        return (
            RemoteDriverError::AuthRequired {
                target_id: ctx.target_id("*"),
                message: combined.trim().to_owned(),
            },
            false,
        );
    }
    let unrecognized_subcommand = lower.contains("unrecognized subcommand")
        || lower.contains("unknown subcommand")
        || lower.contains("no such subcommand")
        || (lower.contains("unexpected argument") && lower.contains("computer"))
        || lower.contains("unexpected argument 'computer'");
    if unrecognized_subcommand || output.exit_code == Some(2) {
        return (
            RemoteDriverError::InvalidArguments(if combined.trim().is_empty() {
                "v42 command unsupported or invalid".to_owned()
            } else {
                combined.trim().to_owned()
            }),
            unrecognized_subcommand,
        );
    }
    if is_transport_error_code("", &combined) {
        return (
            RemoteDriverError::Transport(format!("v42 command transport error: {}", combined.trim())),
            false,
        );
    }
    (
        RemoteDriverError::ExecutionFailed(format!(
            "v42 command exited with status {:?}: {}",
            output.exit_code,
            combined.trim()
        )),
        false,
    )
}

/// Production async entry point: lists Vibe42 Computers under `ctx`.
///
/// Mirrors `v42-client.mjs:2019-2036`:
/// 1. Tries `computer list --format json` with the unified context global args.
/// 2. If the CLI rejects `computer list` as an unsupported subcommand / invalid
///    argument (older CLI), falls back to `resources --format json`.
/// 3. Strictly distinguishes missing binary (`NotFound`), login/auth failure
///    (`AuthRequired`), offline/transport errors (`Transport`/`ExecutionFailed`),
///    and a valid empty computer list (`Ok(vec![])`).
pub async fn list_computers(
    bin_path: &Path,
    ctx: &V42GlobalOptions,
    timeout_ms: u64,
) -> Result<Vec<V42ComputerRecord>, RemoteDriverError> {
    list_computers_with_runner(
        bin_path,
        ctx,
        timeout_ms,
        default_v42_command_runner,
    )
    .await
}

/// Testable [`list_computers`] variant taking an explicit command runner.
///
/// The runner receives `(bin_path, full_argv, effective_timeout_ms)`.
pub async fn list_computers_with_runner<F, Fut>(
    bin_path: &Path,
    ctx: &V42GlobalOptions,
    timeout_ms: u64,
    runner: F,
) -> Result<Vec<V42ComputerRecord>, RemoteDriverError>
where
    F: Fn(std::path::PathBuf, Vec<String>, u64) -> Fut,
    Fut: Future<Output = Result<V42CommandOutput, RemoteDriverError>>,
{
    let effective_ms = effective_timeout_ms(timeout_ms, DEFAULT_V42_COMMAND_TIMEOUT_MS);
    let primary_args = build_list_computers_args(ctx);
    match runner(bin_path.to_path_buf(), primary_args, effective_ms).await {
        Ok(output) if output.success => {
            let parsed: Value = serde_json::from_str(output.stdout.trim()).map_err(|err| {
                RemoteDriverError::Protocol(format!("invalid v42 computer list JSON: {err}"))
            })?;
            let payload = unwrap_json_envelope(parsed)?;
            return parse_computer_payload(payload, ctx, true);
        }
        Ok(output) => {
            let (err, unsupported_command) = classify_command_failure(&output, ctx);
            if !unsupported_command {
                return Err(err);
            }
            // Fall through to `resources`.
        }
        Err(err) => {
            // Only fall through to `resources` when the primary attempt reported
            // `CliUpgradeRequired`; missing binary/auth/transport/timeout return directly.
            if !matches!(err, RemoteDriverError::CliUpgradeRequired { .. }) {
                return Err(err);
            }
        }
    }

    let resources_args = build_resources_args(ctx);
    let output = runner(bin_path.to_path_buf(), resources_args, effective_ms).await?;
    if !output.success {
        let (err, _) = classify_command_failure(&output, ctx);
        return Err(err);
    }
    let parsed: Value = serde_json::from_str(output.stdout.trim()).map_err(|err| {
        RemoteDriverError::Protocol(format!("invalid v42 resources JSON: {err}"))
    })?;
    let payload = unwrap_json_envelope(parsed)?;
    parse_computer_payload(payload, ctx, true)
}

#[cfg(test)]
mod probe_tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn v42_probe_cache_reuses_only_unchanged_binary_and_backs_off_failures() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join(if cfg!(windows) { "v42.cmd" } else { "v42.sh" });
        let count = || fs::read_to_string(dir.path().join("calls")).unwrap().lines().count();
        #[cfg(windows)]
        let (prefix, success, failure, hang) = (
            "@echo off\r\necho %*>>\"%~dp0calls\"\r\n",
            "echo computer\r\necho control\r\necho v42 1\r\n",
            "echo unavailable 1>&2\r\nexit /b 3\r\n",
            ":wait\r\ngoto wait\r\n",
        );
        #[cfg(unix)]
        let (prefix, success, failure, hang) = (
            "#!/bin/sh\necho \"$*\" >> \"${0%/*}/calls\"\n",
            "echo computer\necho control\necho v42 1\n",
            "echo unavailable >&2\nexit 3\n",
            "while :; do :; done\n",
        );
        fs::write(&script, format!("{prefix}{success}")).unwrap();
        let mut probe = V42CliProbe::with_override(&script);
        assert_eq!(probe.probe_timeout_ms, 8_000);
        let (first, concurrent) = tokio::join!(probe.probe(), probe.probe());
        let first = first.unwrap();
        assert!(first.has_computer_list && first.has_desktop_control);
        assert_eq!(first.version.as_deref(), Some("v42 1"));
        assert_eq!(concurrent.unwrap(), first);
        assert_eq!(count(), 3);
        assert_eq!(probe.probe().await.unwrap(), first);
        assert_eq!(count(), 3);
        fs::write(&script, format!("{prefix}{}", success.replace("v42 1", "v42 22"))).unwrap();
        probe.probe_timeout_ms = 0;
        assert_eq!(probe.probe().await.unwrap().version.as_deref(), Some("v42 22"));
        assert_eq!(count(), 6);
        fs::write(&script, format!("{prefix}{failure}")).unwrap();
        for _ in 0..2 {
            assert!(matches!(probe.probe().await, Err(RemoteDriverError::ExecutionFailed(_))));
        }
        assert_eq!(count(), 7);
        probe.reset_cache().unwrap();
        assert!(probe.probe().await.is_err());
        assert_eq!(count(), 8);
        fs::write(&script, format!("{prefix}{hang}")).unwrap();
        probe.probe_timeout_ms = 500;
        for _ in 0..2 {
            assert!(matches!(probe.probe().await, Err(RemoteDriverError::Timeout { timeout_ms: 500, .. })));
        }
        assert_eq!(count(), 9);
    }
}
