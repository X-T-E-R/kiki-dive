//! Shared model-free locked atomic file replacement primitive.
//!
//! Uses `<path>.lock` advisory file locking, `create_new(true)` sibling
//! temporary file, `sync_all()`, and atomic `fs::rename`.
//! On any error, ONLY the temporary file is removed; the existing target file
//! is NEVER deleted before rename succeeds.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Environment variable overriding the Kiki Dive home directory (highest priority).
pub const KIKIDIVE_HOME_ENV: &str = "KIKIDIVE_HOME";
/// Legacy environment variable overriding the Kiki Dive config directory.
pub const RUSTCUA_CONFIG_DIR_ENV: &str = "RUSTCUA_CONFIG_DIR";
/// Default user home directory name for Kiki Dive state and configuration.
pub const HOME_DIR_NAME: &str = ".kikidive";
/// Primary configuration TOML file name.
pub const PRIMARY_CONFIG_FILE_NAME: &str = "config.toml";
/// Legacy configuration TOML file name (read-only fallback and migration seed).
pub const LEGACY_CONFIG_FILE_NAME: &str = "deskdive.toml";

/// Legacy DeskDive configuration directory (`~/.config/deskdive`).
#[must_use]
pub fn legacy_config_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".config").join("deskdive"))
}

/// Pure testable resolver for the Kiki Dive config directory:
/// `KIKIDIVE_HOME` -> `RUSTCUA_CONFIG_DIR` -> `<home_dir>/.kikidive`.
#[must_use]
pub fn default_config_dir_with(
    kikidive_home: Option<&str>,
    rustcua_config_dir: Option<&str>,
    home_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(explicit) = kikidive_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    if let Some(explicit) = rustcua_config_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    home_dir.map(|home| home.join(HOME_DIR_NAME))
}

/// Resolves the default Kiki Dive configuration directory from process environment
/// and standard-library `std::env::home_dir()`.
#[must_use]
pub fn default_config_dir() -> Option<PathBuf> {
    default_config_dir_with(
        std::env::var(KIKIDIVE_HOME_ENV).ok().as_deref(),
        std::env::var(RUSTCUA_CONFIG_DIR_ENV).ok().as_deref(),
        std::env::home_dir(),
    )
}

/// Normalizes a configuration file path for cross-process identity comparison:
/// resolves relative segments via `std::path::absolute`, canonicalizes the target
/// (or its existing parent directory when the config file does not exist yet),
/// and folds ASCII case on Windows.
#[must_use]
pub fn normalize_config_identity_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = fs::canonicalize(&abs).unwrap_or_else(|_| match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent)
            .map(|canon_parent| canon_parent.join(name))
            .unwrap_or(abs),
        _ => abs,
    });
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Returns the `<config_dir>/run` directory derived from a resolved configuration
/// file path (falling back to `./run` if `config_path` has no parent).
#[must_use]
pub fn run_dir_for_config_path(config_path: &Path) -> PathBuf {
    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base_dir.join("run")
}

/// Pure helper returning `legacy_dir.join(filename)` when `config_dir.join(filename)`
/// does not exist yet and `legacy_dir != config_dir`.
#[must_use]
pub fn legacy_fallback_path_for(
    config_dir: &Path,
    legacy_dir: &Path,
    filename: &str,
) -> Option<PathBuf> {
    if config_dir == legacy_dir || config_dir.join(filename).exists() {
        return None;
    }
    let candidate = legacy_dir.join(filename);
    candidate.exists().then_some(candidate)
}

/// Pure helper resolving the readable configuration TOML file from `config_dir`
/// with explicit `legacy_dir` fallback:
/// `config_dir/config.toml` -> `config_dir/deskdive.toml` ->
/// `legacy_dir/config.toml` -> `legacy_dir/deskdive.toml`.
#[must_use]
pub fn resolve_readable_config_toml_in(
    config_dir: &Path,
    legacy_dir: Option<&Path>,
) -> Option<(PathBuf, bool)> {
    let primary = config_dir.join(PRIMARY_CONFIG_FILE_NAME);
    if primary.exists() {
        return Some((primary, false));
    }
    let same_dir_legacy = config_dir.join(LEGACY_CONFIG_FILE_NAME);
    if same_dir_legacy.exists() {
        return Some((same_dir_legacy, true));
    }
    if let Some(legacy_dir) = legacy_dir {
        if let Some(legacy_primary) =
            legacy_fallback_path_for(config_dir, legacy_dir, PRIMARY_CONFIG_FILE_NAME)
        {
            return Some((legacy_primary, true));
        }
        if let Some(legacy_old) =
            legacy_fallback_path_for(config_dir, legacy_dir, LEGACY_CONFIG_FILE_NAME)
        {
            return Some((legacy_old, true));
        }
    }
    None
}

/// Resolves the readable configuration TOML file from `config_dir` with unified
/// read-only fallback: `config.toml` -> `deskdive.toml` -> (when `config_dir` is
/// the default `~/.kikidive`) `~/.config/deskdive/config.toml` ->
/// `~/.config/deskdive/deskdive.toml`.
#[must_use]
pub fn resolve_readable_config_toml(config_dir: &Path) -> Option<(PathBuf, bool)> {
    let legacy_dir = std::env::home_dir()
        .filter(|home| config_dir == home.join(HOME_DIR_NAME))
        .map(|home| home.join(".config").join("deskdive"));
    resolve_readable_config_toml_in(config_dir, legacy_dir.as_deref())
}

/// Resolves the readable configuration path for a target config file path (such as
/// `<config_dir>/config.toml`).
///
/// If `configured_path` already exists, returns `(configured_path, false)`.
/// Otherwise, when `configured_path` names [`PRIMARY_CONFIG_FILE_NAME`], falls back
/// via [`resolve_readable_config_toml`] on its parent directory so reads and first
/// writes keep using legacy `deskdive.toml` until `config.toml` is created.
#[must_use]
pub fn resolve_readable_config_path(configured_path: &Path) -> Option<(PathBuf, bool)> {
    if configured_path.exists() {
        return Some((configured_path.to_path_buf(), false));
    }
    if configured_path.file_name().and_then(|name| name.to_str()) == Some(PRIMARY_CONFIG_FILE_NAME)
        && let Some(parent) = configured_path.parent()
    {
        return resolve_readable_config_toml(parent);
    }
    None
}

/// Return `<path>.<suffix>` in the same parent directory.
#[must_use]
pub fn sibling(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Acquire an exclusive OS file lock on `<path>.lock`.
///
/// The lock is held until the returned `File` is dropped.
pub fn lock_path(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Non-blocking variant of [`lock_path`] using standard-library `File::try_lock`.
///
/// Returns `Ok(Some(file))` when the exclusive lock was acquired, or `Ok(None)`
/// if another handle currently holds `<path>.lock`.
pub fn try_lock_path(path: &Path) -> io::Result<Option<File>> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Write `bytes` to a brand-new sibling temporary file (`create_new(true)`),
/// `sync_all()`, and atomically rename over `path`.
///
/// Caller should hold [`lock_path`] across any read-modify-write cycle.
/// On failure, only the temporary file is removed; `path` remains untouched.
pub fn replace_unlocked(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let temp = sibling(path, format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&temp)?;
    let write_res = (|| {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// Lock `<path>.lock`, read existing text (or `None` if absent), run `transform`,
/// and atomically replace `path` without ever deleting the existing target on error.
pub fn modify_text_locked<E, F>(path: &Path, transform: F) -> Result<(), E>
where
    E: From<io::Error>,
    F: FnOnce(Option<String>) -> Result<Option<String>, E>,
{
    let _guard = lock_path(path)?;
    let existing = match fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if let Some(updated) = transform(existing)? {
        replace_unlocked(path, updated.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_dir_precedence_and_trim() {
        let home = PathBuf::from("/tmp/fake-home");
        assert_eq!(
            default_config_dir_with(Some(" /custom/kiki "), Some("/legacy/dir"), Some(home.clone())),
            Some(PathBuf::from("/custom/kiki"))
        );
        assert_eq!(
            default_config_dir_with(Some("   "), Some(" /legacy/dir "), Some(home.clone())),
            Some(PathBuf::from("/legacy/dir"))
        );
        assert_eq!(
            default_config_dir_with(None, Some(""), Some(home.clone())),
            Some(home.join(HOME_DIR_NAME))
        );
        assert_eq!(default_config_dir_with(None, None, None), None);
    }

    #[test]
    fn normalize_config_identity_handles_missing_file_parent_and_windows_case() {
        let dir = std::env::temp_dir().join(format!("cua-atomic-id-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");

        let direct = dir.join(PRIMARY_CONFIG_FILE_NAME);
        let dotted = dir.join(".").join(PRIMARY_CONFIG_FILE_NAME);
        let norm_a = normalize_config_identity_path(&direct);
        let norm_b = normalize_config_identity_path(&dotted);
        assert_eq!(
            norm_a, norm_b,
            "non-existent file in existing parent must normalize identically"
        );

        #[cfg(windows)]
        {
            let upper = PathBuf::from(direct.to_string_lossy().to_ascii_uppercase());
            assert_eq!(
                normalize_config_identity_path(&upper),
                norm_a,
                "Windows config identity must fold ASCII case"
            );
        }

        assert_eq!(run_dir_for_config_path(&direct), dir.join("run"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_lock_path_blocks_second_owner_until_dropped() {
        let dir = std::env::temp_dir().join(format!("cua-atomic-lock-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let target = dir.join("state.json");

        let guard = try_lock_path(&target)
            .expect("first try_lock succeeds")
            .expect("lock must be free");
        assert!(
            try_lock_path(&target)
                .expect("contended try_lock returns Ok(None)")
                .is_none(),
            "second lock attempt must report contended while first guard is held"
        );
        drop(guard);
        assert!(
            try_lock_path(&target)
                .expect("reacquire after drop")
                .is_some(),
            "lock must be acquirable after guard drop"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
