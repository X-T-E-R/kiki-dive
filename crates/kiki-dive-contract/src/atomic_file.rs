//! Product configuration discovery. Writes and locks always use the primary identity.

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
}
