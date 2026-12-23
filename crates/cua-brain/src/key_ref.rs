//! `key_ref`-only credential management with zero-leak `SecretValue` and sentinel scanner.
//!
//! Ported from `upstream lymvista/DeskDive (src/config/credentials.rs:1-278)` and
//! `upstream lymvista/DeskDive (src/config/mod.rs:352-407)`, adapted for `cua-brain`.
//!
//! Configuration files never store raw credentials. A [`KeyRef`] names either
//! an environment variable or a private credential-file entry. Resolved values
//! live only in [`SecretValue`], which redacts `Debug`, `Display` and
//! `Serialize` output.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::routing::BrainError;

/// Maximum accepted length of a credential reference name.
pub const MAX_KEY_REF_LEN: usize = 128;

/// Heuristic used by configuration validation to reject embedded credentials.
///
/// Ported from `upstream lymvista/DeskDive (src/config/mod.rs:352-392)`.
pub fn contains_secret_literal(value: &str) -> bool {
    if value
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '='
                        | ':'
                        | '#'
                        | '?'
                        | '&'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '\''
                        | '"'
                        | ','
                        | ';'
                        | '`'
                )
        })
        .any(|part| {
            let part = part.to_ascii_lowercase();
            [
                "sk-",
                "sk_live_",
                "sk_test_",
                "ghp_",
                "github_pat_",
                "xoxb-",
                "aiza",
                "eyj",
            ]
            .iter()
            .any(|prefix| part.starts_with(prefix))
        })
    {
        return true;
    }
    contains_bearer_credential(value)
}

/// Matches `Bearer <credential>` only when an actual credential-like token follows.
/// A standalone technical English word such as `"Use Bearer header for auth"` is not a secret.
fn contains_bearer_credential(value: &str) -> bool {
    let bytes = value.as_bytes();
    let lower = value.to_ascii_lowercase();
    let needle = "bearer";
    let mut search_from = 0usize;
    while let Some(offset) = lower
        .get(search_from..)
        .and_then(|rest| rest.find(needle))
    {
        let start = search_from + offset;
        let end = start + needle.len();
        search_from = end;
        let word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if (start > 0 && word_byte(bytes[start - 1]))
            || (end < bytes.len() && word_byte(bytes[end]))
        {
            continue;
        }
        let mut cursor = end;
        let mut had_space = false;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
            had_space = true;
        }
        if cursor < bytes.len() && matches!(bytes[cursor], b':' | b'=') {
            cursor += 1;
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
        } else if !had_space {
            continue;
        }
        let rest = &value[cursor..];
        let token_len = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}' | '(' | '[' | '{' | '<' | '>'
                    )
            })
            .unwrap_or(rest.len());
        let token = rest[..token_len]
            .trim_matches(|c: char| matches!(c, '.' | ':' | '"' | '\'' | '`' | ',' | ';'));
        if looks_like_bearer_credential(token) {
            return true;
        }
    }
    false
}

fn looks_like_bearer_credential(token: &str) -> bool {
    if token.len() < 12 {
        return false;
    }
    if !token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~'))
    {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("your")
        || lower.contains("placeholder")
        || lower.contains("example")
        || lower.contains("redacted")
        || lower.contains("changeme")
        || lower.contains("insert")
        || lower.contains("replace")
    {
        return false;
    }
    if token
        .bytes()
        .all(|b| matches!(b, b'x' | b'X' | b'*' | b'.'))
    {
        return false;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = token.bytes().any(|b| b.is_ascii_uppercase());
    let has_symbol = token
        .bytes()
        .any(|b| matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~'));
    // Random-looking camelCase/Base64 tokens have many uppercase letters; a
    // TitleCase English word following "Bearer" (e.g. `Authorization`) has one.
    let upper_count = token.bytes().filter(|b| b.is_ascii_uppercase()).count();
    let mixed_case_token =
        has_upper && has_lower && upper_count >= 2 && upper_count * 4 >= token.len();
    let upper_token = has_upper && !has_lower && token.len() >= 16;
    has_digit || has_symbol || mixed_case_token || upper_token
}

fn validate_key_ref(value: &str) -> Result<(), BrainError> {
    let invalid = |reason: &str| BrainError::InvalidKeyRef {
        reason: reason.to_owned(),
    };
    if value.is_empty() {
        return Err(invalid("credential reference must not be empty"));
    }
    if value.len() > MAX_KEY_REF_LEN {
        return Err(invalid("credential reference is too long"));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid(
            "credential reference must not contain whitespace or control characters",
        ));
    }
    if contains_secret_literal(value) || (value.len() >= 16 && value.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(invalid("expected a credential reference name, never a literal secret"));
    }
    let Some(first) = value.bytes().next() else {
        return Err(invalid("credential reference must not be empty"));
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(invalid(
            "credential reference must start with an ASCII letter or underscore",
        ));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(invalid(
            "credential reference may contain only ASCII letters, digits, '_', '.' and '-'",
        ));
    }
    Ok(())
}

/// The name of an environment variable or private credential-file entry.
///
/// Serialized configuration stores only this reference, never a credential
/// value. Deserialization rejects raw secret literals such as `sk-...` or
/// `Bearer ...`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyRef(String);

impl KeyRef {
    /// Parse and validate a credential reference name.
    ///
    /// Error messages never echo the rejected value.
    pub fn new(value: impl AsRef<str>) -> Result<Self, BrainError> {
        let value = value.as_ref();
        validate_key_ref(value)?;
        Ok(Self(value.to_owned()))
    }

    /// Validate an already constructed reference, for programmatic mutations.
    pub fn validate(&self) -> Result<(), BrainError> {
        validate_key_ref(&self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for KeyRef {
    type Error = BrainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for KeyRef {
    type Error = BrainError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl Serialize for KeyRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for KeyRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        // Convert to a generic message so the raw literal is never echoed.
        KeyRef::new(raw).map_err(|error| match error {
            BrainError::InvalidKeyRef { .. } => {
                serde::de::Error::custom("expected a credential reference name, never a literal secret")
            }
            other => serde::de::Error::custom(other.to_string()),
        })
    }
}

/// A resolved credential value. Never renders or serializes its plaintext.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Expose the raw credential to the transport layer that attaches headers.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl Serialize for SecretValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[REDACTED]")
    }
}

/// Where a resolved credential came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretSource {
    EnvVar,
    CredentialsFile,
    Keyless,
}

/// Credential resolution boundary. Implementations must resolve a reference
/// only; they must never persist raw credentials in configuration files.
pub trait KeyRefStore: Send + Sync {
    /// Resolve one reference: environment first, then private credential file.
    fn resolve(&self, key_ref: &KeyRef) -> Result<(Option<SecretValue>, SecretSource), BrainError>;

    /// Persist a value under a reference name in the private credential file.
    ///
    /// The credential is written as plaintext into a private-ACL local file
    /// (owner-only `0600` on Unix, current-user ACL on Windows). This is **not**
    /// OS keychain encryption; error paths never echo the plaintext value.
    fn store(&self, key_ref: &KeyRef, value: &SecretValue) -> Result<(), BrainError>;

    /// Remove a stored value for a reference name.
    fn remove(&self, key_ref: &KeyRef) -> Result<(), BrainError>;
}

/// Resolve an optional reference. `None` is an intentionally keyless route.
pub fn resolve_optional(
    store: &dyn KeyRefStore,
    key_ref: Option<&KeyRef>,
) -> Result<(Option<SecretValue>, SecretSource), BrainError> {
    match key_ref {
        None => Ok((None, SecretSource::Keyless)),
        Some(key_ref) => store.resolve(key_ref),
    }
}

fn io_error(error: io::Error) -> BrainError {
    BrainError::CredentialIo { kind: error.kind() }
}

#[cfg(windows)]
pub fn set_owner_only_acl(path: &Path) -> io::Result<()> {
    use std::ffi::{CStr, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetTokenInformation(
            token: *mut c_void,
            class: i32,
            data: *mut c_void,
            size: u32,
            used: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidA(sid: *mut c_void, text: *mut *mut u8) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorA(
            sddl: *const u8,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            descriptor: *const c_void,
            present: *mut i32,
            dacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            object_name: *mut u16,
            object_type: u32,
            security_info: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    const TOKEN_USER: i32 = 1;
    const PROCESS_TOKEN: *mut c_void = -4isize as *mut c_void;
    const SDDL_REVISION_1: u32 = 1;
    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;

    let mut token_buf = [0usize; 2 + 68usize.div_ceil(size_of::<usize>())];
    let mut used = 0u32;
    let sid_str = {
        // SAFETY: `token_buf` is pointer-aligned and large enough for TOKEN_USER + max SID.
        let ok = unsafe {
            GetTokenInformation(
                PROCESS_TOKEN,
                TOKEN_USER,
                token_buf.as_mut_ptr().cast::<c_void>(),
                size_of_val(&token_buf) as u32,
                &mut used,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `GetTokenInformation` populated TOKEN_USER whose first field is the SID pointer.
        let sid_ptr = unsafe { *token_buf.as_ptr().cast::<*mut c_void>() };
        let mut text = null_mut::<u8>();
        // SAFETY: `sid_ptr` stays valid for the lifetime of `token_buf`; `text` is freed via LocalFree.
        unsafe {
            if ConvertSidToStringSidA(sid_ptr, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let sid = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
            LocalFree(text.cast::<c_void>());
            sid
        }
    };

    let sddl = format!("D:P(A;;FA;;;{sid_str})\0");
    let mut descriptor = null_mut::<c_void>();
    // SAFETY: `sddl` is a NUL-terminated ASCII SDDL string; returned `descriptor` is freed below.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorA(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }

    let result = (|| {
        let mut present = 0i32;
        let mut defaulted = 0i32;
        let mut dacl = null_mut::<c_void>();
        // SAFETY: `descriptor` is a valid security descriptor allocated by Win32 above.
        let got_dacl = unsafe {
            GetSecurityDescriptorDacl(descriptor.cast_const(), &mut present, &mut dacl, &mut defaulted)
        };
        if got_dacl == 0 || present == 0 || dacl.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `dacl` points inside the live `descriptor`.
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    })();

    // SAFETY: `descriptor` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorA`.
    unsafe {
        LocalFree(descriptor);
    }
    result
}

fn sibling(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

fn lock(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(path)?;
    let result = (|| {
        #[cfg(windows)]
        set_owner_only_acl(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = sibling(path, format!("{}.tmp", uuid::Uuid::new_v4()));
    write_new(&temp, bytes)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
    let value = value.trim();
    let value = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => value.get(1..)?.strip_suffix(quote)?,
        _ => value,
    };
    Some((key.trim(), value))
}

/// Environment-first credential store backed by a private credential file.
///
/// On Unix the file must be owned by the current user with mode `0600`. On
/// Windows the owner ACL must grant only the current user.
pub struct EnvAndFileKeyStore {
    pub path: PathBuf,
    pub fallback_path: Option<PathBuf>,
}

impl EnvAndFileKeyStore {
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

    fn read_file(path: &Path) -> io::Result<String> {
        let mut file = match File::open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            result => result?,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = file.metadata()?;
            let uid = std::process::Command::new("/usr/bin/id").arg("-u").output()?;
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

    /// List all valid reference names present in the private credential file (and read-only fallback).
    pub fn names(&self) -> Result<Vec<String>, BrainError> {
        let source = self.read().map_err(io_error)?;
        let mut names = Vec::new();
        let mut suppressed = std::collections::HashSet::new();
        for (key, value) in source.lines().filter_map(entry) {
            if KeyRef::new(key).is_err() {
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
                        KeyRef::new(*key).is_ok()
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

    /// Look up one reference in the private credential file (falling back read-only to legacy path).
    pub fn lookup(&self, key_ref: &KeyRef) -> Result<Option<SecretValue>, BrainError> {
        key_ref.validate()?;
        let source = self.read().map_err(io_error)?;
        if let Some((_, value)) = source
            .lines()
            .filter_map(entry)
            .rev()
            .find(|(key, _)| *key == key_ref.as_str())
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
                .find(|(key, value)| *key == key_ref.as_str() && !value.trim().is_empty())
                .map(|(_, value)| SecretValue::new(value)));
        }
        Ok(None)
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

    fn update(&self, key_ref: &KeyRef, value: Option<&SecretValue>) -> Result<(), BrainError> {
        key_ref.validate()?;
        if let Some(value) = value
            && (value.expose().trim().is_empty() || value.expose().contains(['\r', '\n', '\0', '\'']))
        {
            return Err(BrainError::Config(
                "Expected a nonempty single-line credential without quotes".into(),
            ));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _guard = lock(&self.path).map_err(io_error)?;
        let source = self.read().map_err(io_error)?;
        let mut updated = String::new();
        for line in source.split_inclusive('\n') {
            if entry(line).is_none_or(|(key, _)| key != key_ref.as_str()) {
                updated.push_str(line);
            }
        }
        if let Some(value) = value {
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("{}='{}'\n", key_ref.as_str(), value.expose()));
        } else if self.fallback_has_key(key_ref.as_str()) {
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("{}=''\n", key_ref.as_str()));
        }
        if source != updated {
            replace(&self.path, updated.as_bytes()).map_err(io_error)?;
        }
        Ok(())
    }
}

impl KeyRefStore for EnvAndFileKeyStore {
    fn resolve(&self, key_ref: &KeyRef) -> Result<(Option<SecretValue>, SecretSource), BrainError> {
        key_ref.validate()?;
        if let Ok(value) = std::env::var(key_ref.as_str())
            && !value.trim().is_empty()
        {
            return Ok((Some(SecretValue::new(value)), SecretSource::EnvVar));
        }
        let value = self.lookup(key_ref)?.ok_or_else(|| BrainError::MissingCredential {
            key_ref: key_ref.as_str().to_owned(),
        })?;
        Ok((Some(value), SecretSource::CredentialsFile))
    }

    /// Stores `value` as plaintext in the private-ACL local credential file
    /// (owner-only permissions; **not** OS keychain encryption). Rejections and
    /// I/O failures never echo the credential value.
    fn store(&self, key_ref: &KeyRef, value: &SecretValue) -> Result<(), BrainError> {
        self.update(key_ref, Some(value))
    }

    fn remove(&self, key_ref: &KeyRef) -> Result<(), BrainError> {
        self.update(key_ref, None)
    }
}

/// Surface on which a sentinel leak was observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeakSurface {
    Log,
    HistoryJson,
    Argv,
    Diagnostic,
}

impl LeakSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::HistoryJson => "history_json",
            Self::Argv => "argv",
            Self::Diagnostic => "diagnostic",
        }
    }
}

impl fmt::Display for LeakSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A red leak finding. The sentinel itself is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("sentinel secret leaked into {surface}")]
pub struct SentinelLeak {
    pub surface: LeakSurface,
    pub sentinel_index: usize,
}

/// Scans logs, history JSON, argv slices and diagnostics for planted sentinel
/// credentials, failing red on any plaintext occurrence.
#[derive(Clone, Default)]
pub struct SentinelLeakScanner {
    sentinels: Vec<String>,
}

impl fmt::Debug for SentinelLeakScanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SentinelLeakScanner")
            .field("sentinel_count", &self.sentinels.len())
            .finish()
    }
}

impl SentinelLeakScanner {
    pub fn new<I, S>(sentinels: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut scanner = Self::default();
        for sentinel in sentinels {
            scanner.register(sentinel);
        }
        scanner
    }

    /// Register a sentinel. Empty sentinels are ignored; they would match everything.
    pub fn register(&mut self, sentinel: impl Into<String>) {
        let sentinel = sentinel.into();
        if !sentinel.is_empty() && !self.sentinels.contains(&sentinel) {
            self.sentinels.push(sentinel);
        }
    }

    pub fn sentinel_count(&self) -> usize {
        self.sentinels.len()
    }

    /// Scan one text surface. Returns the first leak finding.
    pub fn scan_text(&self, surface: LeakSurface, text: &str) -> Result<(), SentinelLeak> {
        for (sentinel_index, sentinel) in self.sentinels.iter().enumerate() {
            if text.contains(sentinel.as_str()) {
                return Err(SentinelLeak {
                    surface,
                    sentinel_index,
                });
            }
            // JSON serializers escape some sentinel characters; scan that form too.
            if let Ok(encoded) = serde_json::to_string(sentinel) {
                let escaped = encoded.trim_matches('"');
                if escaped != sentinel && !escaped.is_empty() && text.contains(escaped) {
                    return Err(SentinelLeak {
                        surface,
                        sentinel_index,
                    });
                }
            }
        }
        Ok(())
    }

    /// Scan captured log lines.
    pub fn scan_logs<'a, I>(&self, logs: I) -> Result<(), SentinelLeak>
    where
        I: IntoIterator<Item = &'a str>,
    {
        for log in logs {
            self.scan_text(LeakSurface::Log, log)?;
        }
        Ok(())
    }

    /// Scan serialized history JSON.
    pub fn scan_history_json(&self, history_json: &str) -> Result<(), SentinelLeak> {
        self.scan_text(LeakSurface::HistoryJson, history_json)
    }

    /// Scan a process argv slice.
    pub fn scan_argv(&self, argv: &[String]) -> Result<(), SentinelLeak> {
        for arg in argv {
            self.scan_text(LeakSurface::Argv, arg)?;
        }
        Ok(())
    }

    /// Scan a diagnostic string (doctor output, error details, exports).
    pub fn scan_diagnostic(&self, diagnostic: &str) -> Result<(), SentinelLeak> {
        self.scan_text(LeakSurface::Diagnostic, diagnostic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_ref_rejects_literal_secrets_without_echoing_them() {
        for raw in [
            "sk-live-abcdef123456",
            "Bearer some-token",
            "sk_live_sentinel",
            "ghp_abcdefghijklmnop",
            "eyJhbGciOiJIUzI1NiJ9.payload.sig",
            "0123456789abcdef0123",
            "has space",
            "",
        ] {
            let error = KeyRef::new(raw).expect_err("literal secrets must be rejected");
            assert!(matches!(error, BrainError::InvalidKeyRef { .. }));
            if !raw.is_empty() {
                assert!(!error.to_string().contains(raw));
            }
        }
        assert_eq!(
            KeyRef::new("OPENAI_API_KEY").expect("env ref").as_str(),
            "OPENAI_API_KEY"
        );
        assert_eq!(
            KeyRef::new("cpr.skydive-key_1").expect("store ref").as_str(),
            "cpr.skydive-key_1"
        );
    }

    #[test]
    fn secret_value_redacts_every_display_form() {
        let secret = SecretValue::new("sk-test-sentinel-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(serde_json::to_string(&secret).expect("serialize"), "\"[REDACTED]\"");
    }

    #[test]
    fn scanner_catches_sentinel_on_every_surface() {
        let scanner = SentinelLeakScanner::new(["cua-sentinel-9f3a"]);
        assert!(scanner.scan_logs(["clean", "ok"]).is_ok());
        assert_eq!(
            scanner.scan_logs(["clean", "token=cua-sentinel-9f3a"]),
            Err(SentinelLeak {
                surface: LeakSurface::Log,
                sentinel_index: 0,
            })
        );
        assert_eq!(
            scanner.scan_history_json(r#"{"text":"cua-sentinel-9f3a"}"#),
            Err(SentinelLeak {
                surface: LeakSurface::HistoryJson,
                sentinel_index: 0,
            })
        );
        assert_eq!(
            scanner.scan_argv(&["--key".into(), "cua-sentinel-9f3a".into()]),
            Err(SentinelLeak {
                surface: LeakSurface::Argv,
                sentinel_index: 0,
            })
        );
        assert!(scanner.scan_diagnostic("doctor ok").is_ok());
        assert_eq!(
            scanner.scan_diagnostic("header cua-sentinel-9f3a"),
            Err(SentinelLeak {
                surface: LeakSurface::Diagnostic,
                sentinel_index: 0,
            })
        );
    }

    #[test]
    fn key_ref_store_remove_suppresses_legacy_fallback_without_touching_legacy_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let primary_path = tmp.path().join("primary/env");
        let legacy_path = tmp.path().join("legacy/env");
        let dk = KeyRef::new("DEEPSEEK_API_KEY").unwrap();
        let ok = KeyRef::new("OPENAI_API_KEY").unwrap();
        let legacy_writer = EnvAndFileKeyStore::new(legacy_path.clone());
        legacy_writer
            .store(&dk, &SecretValue::new("legacy-deepseek"))
            .expect("seed legacy deepseek");
        legacy_writer
            .store(&ok, &SecretValue::new("legacy-openai"))
            .expect("seed legacy openai");
        let legacy_bytes = fs::read_to_string(&legacy_path).expect("read seeded legacy");

        let store =
            EnvAndFileKeyStore::new(primary_path).with_read_fallback(Some(legacy_path.clone()));
        assert_eq!(
            store.lookup(&dk).unwrap().unwrap().expose(),
            "legacy-deepseek"
        );

        store
            .store(&dk, &SecretValue::new("fresh-deepseek"))
            .expect("store");
        store.remove(&dk).expect("remove");

        assert!(store.lookup(&dk).unwrap().is_none());
        assert!(!store.names().unwrap().contains(&"DEEPSEEK_API_KEY".to_owned()));
        assert_eq!(
            store.lookup(&ok).unwrap().unwrap().expose(),
            "legacy-openai"
        );
        assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_bytes);
    }

    #[test]
    fn env_and_file_key_store_reads_and_resolves_fast_without_powershell() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("env");
        let store = EnvAndFileKeyStore::new(&env_path);
        let pairs = [
            ("CPR_SKYDIVE_CLIENT_KEY", "cpr-key-001"),
            ("OPENAI_API_KEY", "openai-key-002"),
            ("DEEPSEEK_API_KEY", "deepseek-key-003"),
            ("ANTHROPIC_API_KEY", "anthropic-key-004"),
        ];
        for (name, secret) in pairs {
            let key_ref = KeyRef::new(name).unwrap();
            store.store(&key_ref, &SecretValue::new(secret)).expect("store");
        }

        let start = std::time::Instant::now();
        for (name, expected) in pairs {
            let key_ref = KeyRef::new(name).unwrap();
            let (value, source) = store.resolve(&key_ref).expect("resolve");
            assert_eq!(source, SecretSource::CredentialsFile);
            assert_eq!(value.unwrap().expose(), expected);
            assert_eq!(store.lookup(&key_ref).unwrap().unwrap().expose(), expected);
        }
        let elapsed = start.elapsed();
        #[cfg(windows)]
        assert!(
            elapsed < std::time::Duration::from_millis(10),
            "Windows EnvAndFileKeyStore resolve/lookup took {elapsed:?} (expected < 10ms, 0 powershell spawns)"
        );
    }
}
