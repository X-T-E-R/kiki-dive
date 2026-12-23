use super::{KeyRef, ProviderConfig, ProviderConfigExt, invalid, reference};
use crate::models::ModelError;
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretSource {
    EnvVar,
    CredentialsFile,
    Keyless,
}

pub trait CredentialsStore: Send + Sync {
    /// Environment first, then the named file entry. Only keyless routes return None.
    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError>;
    fn store(&self, name: &str, value: &SecretValue) -> Result<(), ModelError>;
    fn remove(&self, name: &str) -> Result<(), ModelError>;
}

pub struct EnvFileStore {
    pub path: PathBuf,
    pub fallback_path: Option<PathBuf>,
}

impl EnvFileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            fallback_path: None,
        }
    }

    /// Attach a read-only fallback credential file (e.g. legacy `~/.config/deskdive/env`).
    /// Writes and removals always target `self.path` exclusively.
    #[must_use]
    pub fn with_read_fallback(mut self, fallback: Option<PathBuf>) -> Self {
        self.fallback_path = fallback.filter(|p| p != &self.path);
        self
    }

    /// Construct an `EnvFileStore` for `config_dir` (`config_dir/env`) with automatic
    /// read-only fallback to `~/.config/deskdive/env` when `config_dir` is the default
    /// `~/.kikidive` home.
    #[must_use]
    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self::new(config_dir.join("env"))
            .with_read_fallback(super::legacy_env_fallback_path(config_dir))
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

pub(super) fn io_error(e: io::Error) -> ModelError {
    ModelError::ConfigFile { kind: e.kind() }
}

/// Why reading or writing a file failed, in the user's words.
pub(crate) fn io_reason(kind: io::ErrorKind) -> String {
    match kind {
        io::ErrorKind::NotFound => "找不到文件".to_owned(),
        io::ErrorKind::PermissionDenied => "没有权限".to_owned(),
        io::ErrorKind::InvalidData => "文件内容无法识别".to_owned(),
        io::ErrorKind::IsADirectory => "这个位置是一个文件夹".to_owned(),
        io::ErrorKind::ReadOnlyFilesystem => "磁盘是只读的".to_owned(),
        io::ErrorKind::StorageFull => "磁盘空间不足".to_owned(),
        other => other.to_string(),
    }
}

pub(super) fn sibling(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn lock(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(path)?;
    let result = (|| {
        #[cfg(windows)]
        cua_brain::key_ref::set_owner_only_acl(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

pub(super) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = sibling(path, format!("{}.tmp", uuid::Uuid::new_v4()));
    write_new(&temp, bytes)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (key, value) = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .split_once('=')?;
    let value = value.trim();
    let value = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => value[1..].strip_suffix(quote)?,
        _ => value,
    };
    Some((key.trim(), value))
}

impl EnvFileStore {
    fn read_file(path: &Path) -> io::Result<String> {
        let mut file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            result => result?,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = file.metadata()?;
            let uid = std::process::Command::new("/usr/bin/id")
                .arg("-u")
                .output()?;
            if !uid.status.success()
                || String::from_utf8_lossy(&uid.stdout).trim() != meta.uid().to_string()
                || !meta.is_file()
                || meta.permissions().mode() & 0o777 != 0o600
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let mut source = String::new();
        file.read_to_string(&mut source)?;
        Ok(source)
    }

    fn read(&self) -> io::Result<String> {
        Self::read_file(&self.path)
    }

    pub fn names(&self) -> Result<Vec<String>, ModelError> {
        let source = self.read().map_err(io_error)?;
        let mut names = Vec::new();
        let mut suppressed = std::collections::HashSet::new();
        for (key, value) in source.lines().filter_map(entry) {
            if reference(key, false).is_err() {
                continue;
            }
            if value.trim().is_empty() {
                suppressed.insert(key.to_owned());
            } else {
                suppressed.remove(key);
                names.push(key.to_owned());
            }
        }
        if let Some(fallback) = self.fallback_path.as_deref()
            && let Ok(fb_source) = Self::read_file(fallback)
        {
            names.extend(
                fb_source
                    .lines()
                    .filter_map(entry)
                    .filter(|(key, value)| {
                        reference(key, false).is_ok()
                            && !value.trim().is_empty()
                            && !suppressed.contains(*key)
                    })
                    .map(|(key, _)| key.to_owned()),
            );
        }
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Pre-load and parse primary + optional read-only fallback credential files once
    /// into an in-memory snapshot so repeated lookups during startup or config snapshot
    /// generation do not re-read the disk.
    pub fn load_snapshot(&self) -> Result<EnvFileSnapshot, ModelError> {
        let mut entries: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        let source = self.read().map_err(io_error)?;
        for (key, value) in source.lines().filter_map(entry) {
            if value.trim().is_empty() {
                entries.insert(key.to_owned(), None);
            } else {
                entries.insert(key.to_owned(), Some(value.to_owned()));
            }
        }
        if let Some(fallback) = self.fallback_path.as_deref()
            && let Ok(fb_source) = Self::read_file(fallback)
        {
            let mut fb_entries: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for (key, value) in fb_source.lines().filter_map(entry) {
                if !value.trim().is_empty() {
                    fb_entries.insert(key.to_owned(), value.to_owned());
                }
            }
            for (key, value) in fb_entries {
                entries.entry(key).or_insert(Some(value));
            }
        }
        Ok(EnvFileSnapshot { entries })
    }

    pub fn lookup(&self, name: &str) -> Result<Option<SecretValue>, ModelError> {
        reference(name, false)?;
        let source = self.read().map_err(io_error)?;
        if let Some((_, value)) = source
            .lines()
            .filter_map(entry)
            .rev()
            .find(|(key, _)| *key == name)
        {
            return if value.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(SecretValue::new(value)))
            };
        }
        if let Some(fallback) = self.fallback_path.as_deref()
            && let Ok(fb_source) = Self::read_file(fallback)
        {
            return Ok(fb_source
                .lines()
                .filter_map(entry)
                .rev()
                .find(|(key, value)| *key == name && !value.trim().is_empty())
                .map(|(_, value)| SecretValue::new(value)));
        }
        Ok(None)
    }

    /// Resolve a credential reference (`key_ref`): environment variable first, then the credentials file.
    pub fn resolve_key_ref(&self, key_ref: &str) -> Result<Option<SecretValue>, ModelError> {
        reference(key_ref, false)?;
        if let Ok(value) = std::env::var(key_ref)
            && !value.trim().is_empty()
        {
            return Ok(Some(SecretValue::new(value)));
        }
        self.lookup(key_ref)
    }

    fn fallback_has_key(&self, name: &str) -> bool {
        self.fallback_path
            .as_deref()
            .and_then(|path| Self::read_file(path).ok())
            .is_some_and(|fb_source| {
                fb_source
                    .lines()
                    .filter_map(entry)
                    .any(|(key, value)| key == name && !value.trim().is_empty())
            })
    }

    fn update(&self, name: &str, value: Option<&SecretValue>) -> Result<(), ModelError> {
        reference(name, false)?;
        if let Some(value) = value
            && (value.expose().trim().is_empty() || value.expose().contains(['\r', '\n', '\0']))
        {
            return Err(invalid("Expected a nonempty single-line credential"));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _guard = lock(&self.path).map_err(io_error)?;
        let source = self.read().map_err(io_error)?;
        let mut updated = String::new();
        for line in source.split_inclusive('\n') {
            if entry(line).is_none_or(|(key, _)| key != name) {
                updated.push_str(line);
            }
        }
        if let Some(value) = value {
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("{name}='{}'\n", value.expose()));
        } else if self.fallback_has_key(name) {
            // Write an explicit empty tombstone in the primary store so read-only
            // legacy fallback never resurrects a key the user explicitly removed,
            // while leaving the legacy file untouched byte-for-byte.
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("{name}=''\n"));
        }
        if source != updated {
            replace(&self.path, updated.as_bytes()).map_err(io_error)?;
        }
        Ok(())
    }
}

/// Read-only in-memory snapshot of an [`EnvFileStore`] parsed once from disk.
#[derive(Clone, Default)]
pub struct EnvFileSnapshot {
    entries: std::collections::HashMap<String, Option<String>>,
}

impl fmt::Debug for EnvFileSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut keys: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        keys.sort_unstable();
        f.debug_struct("EnvFileSnapshot")
            .field("keys", &keys)
            .finish()
    }
}

impl EnvFileSnapshot {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .filter_map(|(k, v)| v.as_deref().map(|val| (k.as_str(), val)))
    }

    pub fn lookup(&self, name: &str) -> Result<Option<SecretValue>, ModelError> {
        reference(name, false)?;
        Ok(self
            .entries
            .get(name)
            .and_then(|v| v.as_deref())
            .map(SecretValue::new))
    }

    pub fn resolve_key_ref(&self, key_ref: &str) -> Result<Option<SecretValue>, ModelError> {
        reference(key_ref, false)?;
        if let Ok(value) = std::env::var(key_ref)
            && !value.trim().is_empty()
        {
            return Ok(Some(SecretValue::new(value)));
        }
        self.lookup(key_ref)
    }
}

fn resolve_provider_with_lookup(
    provider: &ProviderConfig,
    lookup: impl FnOnce(&str) -> Result<Option<SecretValue>, ModelError>,
) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
    for key in [provider.api_key_env.as_ref(), provider.credential_name.as_ref()]
        .into_iter()
        .flatten()
    {
        key.validate().map_err(crate::models::brain_error)?;
    }
    let profile = provider.legacy_profile();
    let variable = if crate::models::EnginePresetId::from_kind(provider.kind.trim())
        .is_known_local_engine()
    {
        provider.api_key_env.as_ref().map(KeyRef::as_str)
    } else {
        profile.credential_env()
    };
    let Some(name) = provider
        .credential_name
        .as_ref()
        .map(KeyRef::as_str)
        .or(variable)
    else {
        return Ok((None, SecretSource::Keyless));
    };
    if let Ok(value) = std::env::var(variable.unwrap_or(name))
        && !value.trim().is_empty()
    {
        return Ok((Some(SecretValue::new(value)), SecretSource::EnvVar));
    }
    let value = lookup(name)?.ok_or_else(|| ModelError::MissingEnv {
        variable: variable.unwrap_or(name).into(),
        profile: name.into(),
    })?;
    Ok((Some(value), SecretSource::CredentialsFile))
}

impl CredentialsStore for EnvFileSnapshot {
    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
        resolve_provider_with_lookup(provider, |name| self.lookup(name))
    }

    fn store(&self, _name: &str, _value: &SecretValue) -> Result<(), ModelError> {
        Err(ModelError::Unavailable(
            "EnvFileSnapshot is read-only".into(),
        ))
    }

    fn remove(&self, _name: &str) -> Result<(), ModelError> {
        Err(ModelError::Unavailable(
            "EnvFileSnapshot is read-only".into(),
        ))
    }
}

impl CredentialsStore for EnvFileStore {
    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
        resolve_provider_with_lookup(provider, |name| self.lookup(name))
    }
    fn store(&self, name: &str, value: &SecretValue) -> Result<(), ModelError> {
        self.update(name, Some(value))
    }
    fn remove(&self, name: &str) -> Result<(), ModelError> {
        self.update(name, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_primary_secret_tombstones_legacy_fallback_without_mutating_legacy_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let primary_path = tmp.path().join("primary/env");
        let legacy_path = tmp.path().join("legacy/env");
        let legacy_writer = EnvFileStore::new(legacy_path.clone());
        legacy_writer
            .store("TEST_KEY", &SecretValue::new("legacy-secret-value"))
            .expect("seed legacy TEST_KEY");
        legacy_writer
            .store("OTHER_KEY", &SecretValue::new("keep-from-legacy"))
            .expect("seed legacy OTHER_KEY");
        let legacy_original = fs::read_to_string(&legacy_path).expect("read seeded legacy env");

        let store = EnvFileStore::new(primary_path).with_read_fallback(Some(legacy_path.clone()));
        assert_eq!(
            store.lookup("TEST_KEY").unwrap().unwrap().expose(),
            "legacy-secret-value"
        );

        // Overwrite in primary, then explicitly remove.
        store
            .store("TEST_KEY", &SecretValue::new("new-primary-value"))
            .expect("store primary");
        assert_eq!(
            store.lookup("TEST_KEY").unwrap().unwrap().expose(),
            "new-primary-value"
        );
        store.remove("TEST_KEY").expect("remove primary");

        // Removed key MUST NOT resurrect from legacy fallback.
        assert!(store.lookup("TEST_KEY").unwrap().is_none());
        let names = store.names().expect("names");
        assert!(!names.contains(&"TEST_KEY".to_owned()));
        // Unrelated legacy key remains readable and legacy file is untouched byte-for-byte.
        assert!(names.contains(&"OTHER_KEY".to_owned()));
        assert_eq!(
            store.lookup("OTHER_KEY").unwrap().unwrap().expose(),
            "keep-from-legacy"
        );
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("read legacy"),
            legacy_original
        );

        // Re-storing lifts the tombstone cleanly.
        store
            .store("TEST_KEY", &SecretValue::new("restored-value"))
            .expect("re-store");
        assert_eq!(
            store.lookup("TEST_KEY").unwrap().unwrap().expose(),
            "restored-value"
        );
    }

    #[test]
    fn env_file_snapshot_matches_env_file_store_legacy_last_value_and_primary_tombstone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let primary_path = tmp.path().join("primary/env");
        let legacy_path = tmp.path().join("legacy/env");
        fs::create_dir_all(primary_path.parent().unwrap()).expect("mkdir primary");
        fs::create_dir_all(legacy_path.parent().unwrap()).expect("mkdir legacy");

        // Legacy file has duplicate appended keys (`A` -> `B`) plus trailing blank line
        // on `TRAILING_KEY` and a key `TOMB_KEY` that primary will tombstone.
        let legacy_contents = concat!(
            "APPEND_KEY=legacy-A\n",
            "APPEND_KEY=legacy-B\n",
            "TRAILING_KEY=legacy-first\n",
            "TRAILING_KEY=legacy-second\n",
            "TRAILING_KEY=\n",
            "TOMB_KEY=legacy-should-stay-hidden\n",
            "OVERRIDE_KEY=legacy-old\n",
        );
        replace(&legacy_path, legacy_contents.as_bytes()).expect("write legacy env with acl");

        // Primary file tombstones `TOMB_KEY` and overrides `OVERRIDE_KEY` (`P1` -> `P2`).
        let primary_contents = concat!(
            "TOMB_KEY=\n",
            "OVERRIDE_KEY=primary-P1\n",
            "OVERRIDE_KEY=primary-P2\n",
        );
        replace(&primary_path, primary_contents.as_bytes()).expect("write primary env with acl");

        let raw = EnvFileStore::new(primary_path).with_read_fallback(Some(legacy_path));
        let snapshot = raw.load_snapshot().expect("load_snapshot");

        for (key, expected) in [
            ("APPEND_KEY", Some("legacy-B")),
            ("TRAILING_KEY", Some("legacy-second")),
            ("TOMB_KEY", None),
            ("OVERRIDE_KEY", Some("primary-P2")),
            ("MISSING_KEY", None),
        ] {
            let raw_val = raw
                .lookup(key)
                .expect("raw lookup")
                .map(|s| s.expose().to_owned());
            let snap_val = snapshot
                .lookup(key)
                .expect("snapshot lookup")
                .map(|s| s.expose().to_owned());
            assert_eq!(
                raw_val.as_deref(),
                expected,
                "EnvFileStore::lookup mismatch for {key}"
            );
            assert_eq!(
                snap_val.as_deref(),
                raw_val.as_deref(),
                "EnvFileSnapshot::lookup must match EnvFileStore::lookup exactly for {key}"
            );
        }

        // Also verify CredentialsStore::resolve via EnvFileSnapshot for legacy appended key,
        // primary tombstone (MissingEnv), and keyless local engine on empty snapshot.
        let append_provider = ProviderConfig {
            kind: "openai-compatible".to_owned(),
            credential_name: Some(KeyRef::new("APPEND_KEY").unwrap()),
            ..Default::default()
        };
        let (resolved, source) = snapshot
            .resolve(&append_provider)
            .expect("resolve APPEND_KEY via snapshot");
        assert_eq!(source, SecretSource::CredentialsFile);
        assert_eq!(resolved.unwrap().expose(), "legacy-B");

        let tomb_provider = ProviderConfig {
            kind: "openai-compatible".to_owned(),
            credential_name: Some(KeyRef::new("TOMB_KEY").unwrap()),
            ..Default::default()
        };
        assert!(matches!(
            snapshot.resolve(&tomb_provider),
            Err(ModelError::MissingEnv { .. })
        ));

        let keyless_local = ProviderConfig {
            kind: "ollama".to_owned(),
            ..Default::default()
        };
        let (local_secret, local_source) = EnvFileSnapshot::default()
            .resolve(&keyless_local)
            .expect("keyless local provider resolves without env file");
        assert!(local_secret.is_none());
        assert_eq!(local_source, SecretSource::Keyless);
    }

    #[test]
    fn env_file_store_reads_and_resolves_fast_without_spawning_powershell() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("env");
        let store = EnvFileStore::new(&env_path);
        for (k, v) in [
            ("CPR_SKYDIVE_CLIENT_KEY", "cpr-secret-001"),
            ("OPENAI_API_KEY", "sk-test-openai-002"),
            ("DEEPSEEK_API_KEY", "sk-test-deepseek-003"),
            ("GEMINI_API_KEY", "gemini-key-004"),
            ("CUSTOM_RELAY_TOKEN", "relay-tok-005"),
        ] {
            store.store(k, &SecretValue::new(v)).expect("store key");
        }

        let start = std::time::Instant::now();
        for (k, expected) in [
            ("CPR_SKYDIVE_CLIENT_KEY", "cpr-secret-001"),
            ("OPENAI_API_KEY", "sk-test-openai-002"),
            ("DEEPSEEK_API_KEY", "sk-test-deepseek-003"),
            ("GEMINI_API_KEY", "gemini-key-004"),
            ("CUSTOM_RELAY_TOKEN", "relay-tok-005"),
        ] {
            let found = store.lookup(k).expect("lookup").expect("present");
            assert_eq!(found.expose(), expected);
        }
        let snapshot = store.load_snapshot().expect("load_snapshot");
        assert_eq!(
            snapshot
                .lookup("CPR_SKYDIVE_CLIENT_KEY")
                .unwrap()
                .unwrap()
                .expose(),
            "cpr-secret-001"
        );
        let provider = ProviderConfig {
            kind: "openai-compatible".to_owned(),
            credential_name: Some(KeyRef::new("CUSTOM_RELAY_TOKEN").unwrap()),
            ..Default::default()
        };
        let (resolved, source) = store.resolve(&provider).expect("resolve via store");
        assert_eq!(source, SecretSource::CredentialsFile);
        assert_eq!(resolved.unwrap().expose(), "relay-tok-005");
        let (snap_resolved, snap_source) =
            snapshot.resolve(&provider).expect("resolve via snapshot");
        assert_eq!(snap_source, SecretSource::CredentialsFile);
        assert_eq!(snap_resolved.unwrap().expose(), "relay-tok-005");

        let debug_repr = format!("{snapshot:?}");
        assert!(debug_repr.contains("CPR_SKYDIVE_CLIENT_KEY"));
        assert!(debug_repr.contains("CUSTOM_RELAY_TOKEN"));
        for secret in [
            "cpr-secret-001",
            "sk-test-openai-002",
            "sk-test-deepseek-003",
            "gemini-key-004",
            "relay-tok-005",
        ] {
            assert!(
                !debug_repr.contains(secret),
                "EnvFileSnapshot Debug must never expose plaintext secret {secret}: {debug_repr}"
            );
        }

        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "expected native env reads without powershell to finish quickly, took {elapsed:?}"
        );
        #[cfg(windows)]
        assert!(
            elapsed < std::time::Duration::from_millis(10),
            "Windows EnvFileStore read/lookup/resolve took {elapsed:?} (expected < 10ms, 0 powershell spawns)"
        );
    }

    #[test]
    fn a_key_file_that_cannot_be_used_is_told_in_the_users_words() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A folder where the key file belongs.
        fs::create_dir(dir.path().join("env")).expect("folder");
        let store = EnvFileStore::for_config_dir(dir.path());
        for error in [store.lookup("A_KEY").unwrap_err(), store.remove("A_KEY").unwrap_err()] {
            let told = error.to_string();
            assert!(told.starts_with("本机配置或密钥文件读写失败（"), "{told}");
            assert!(!told.contains(|c: char| c.is_ascii_alphabetic()), "{told}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn env_file_store_reads_plain_user_created_env_file_on_windows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("env");
        fs::write(
            &env_path,
            "CPR_SKYDIVE_CLIENT_KEY='manual-key-123'\nDEEPSEEK_API_KEY='ds-key-456'\n",
        )
        .expect("write plain env");
        let store = EnvFileStore::new(&env_path);
        let start = std::time::Instant::now();
        assert_eq!(
            store.lookup("CPR_SKYDIVE_CLIENT_KEY").unwrap().unwrap().expose(),
            "manual-key-123"
        );
        assert_eq!(
            store.lookup("DEEPSEEK_API_KEY").unwrap().unwrap().expose(),
            "ds-key-456"
        );
        assert!(start.elapsed() < std::time::Duration::from_millis(10));
    }
}
