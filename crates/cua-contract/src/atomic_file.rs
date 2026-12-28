//! Shared model-free locked atomic file replacement primitive.
//!
//! Uses `<path>.lock` advisory file locking, `create_new(true)` sibling
//! temporary file, `sync_all()`, and atomic `fs::rename`.
//! On any error, ONLY the temporary file is removed; the existing target file
//! is NEVER deleted before rename succeeds.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Default user home directory name for Kiki Dive state and configuration.
pub const HOME_DIR_NAME: &str = ".kikidive";
/// Primary configuration TOML file name.
pub const PRIMARY_CONFIG_FILE_NAME: &str = "config.toml";
/// Legacy configuration TOML file name (read-only fallback and migration seed).
pub const LEGACY_CONFIG_FILE_NAME: &str = "deskdive.toml";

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
