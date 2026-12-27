//! Dive-owned `scrcpy-server` v4 asset discovery, manifest, and SHA-256 verification.
//!
//! Prioritizes Dive's own bundled/configured v4.0 asset (`crates/cua-devices-android/assets/`
//! or explicit/env/Dive cache paths) and never hard-depends on the legacy `kiki-phone`
//! plugin directory at runtime.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::AndroidError;

/// Official bundled `scrcpy-server` v4 version string.
pub const SCRCPY_SERVER_V4_VERSION: &str = "4.0";
/// Official SHA-256 hex digest of `scrcpy-server-v4.0.jar` (Apache-2.0).
pub const SCRCPY_SERVER_V4_SHA256: &str =
    "84924bd564a1eb6089c872c7521f968058977f91f5ff02514a8c74aff3210f3a";
/// Remote Android staging path for Dive's scrcpy v4 server JAR.
pub const REMOTE_SCRCPY_SERVER_V4_PATH: &str = "/data/local/tmp/dive-scrcpy-server-v4.0.jar";

/// Parsed semantic version of a `scrcpy-server` binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrcpyVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: Option<u32>,
    pub raw: String,
}

impl ScrcpyVersion {
    #[must_use]
    pub fn v4_0() -> Self {
        Self {
            major: 4,
            minor: 0,
            patch: None,
            raw: SCRCPY_SERVER_V4_VERSION.to_owned(),
        }
    }

    #[must_use]
    pub const fn is_v4(&self) -> bool {
        self.major >= 4
    }
}

/// Source that resolved the active `scrcpy-server` asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrcpyAssetSource {
    Explicit,
    EnvVar,
    DiveCache,
    DiveBundled,
    HostPath,
    AdbSibling,
    LegacyProbeHint,
}

/// Resolved and verified `scrcpy-server` asset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedScrcpyAsset {
    pub path: PathBuf,
    pub version: ScrcpyVersion,
    pub sha256: String,
    pub sha256_verified: bool,
    pub source: ScrcpyAssetSource,
}

/// Options controlling `scrcpy-server` v4 asset resolution.
#[derive(Clone, Debug, Default)]
pub struct ScrcpyAssetDiscoveryOptions {
    /// Highest-priority explicit path to `scrcpy-server-v4.0.jar`.
    pub explicit_path: Option<PathBuf>,
    /// Dive-owned cache directory (checks `<dive_data_dir>/scrcpy/scrcpy-server-v4.0.jar`).
    pub dive_data_dir: Option<PathBuf>,
    /// Optional `adb` binary path whose sibling directory is also checked.
    pub adb_path: Option<PathBuf>,
    /// Optional read-only probe hint for legacy locations (never required; still SHA-256 verified).
    pub legacy_probe_dirs: Vec<PathBuf>,
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Reads `path` and returns its lowercase SHA-256 hex digest if readable.
pub fn file_sha256_hex(path: &Path) -> Result<String, AndroidError> {
    let bytes = std::fs::read(path)?;
    Ok(sha256_hex(&bytes))
}

/// Verifies that `path` exists and matches [`SCRCPY_SERVER_V4_SHA256`].
#[must_use]
pub fn verify_v4_jar_sha256(path: &Path) -> bool {
    file_sha256_hex(path)
        .map(|h| h == SCRCPY_SERVER_V4_SHA256)
        .unwrap_or(false)
}

/// Parses `scrcpy --version` stdout or a bare version token (`4.0`, `3.1.2`).
#[must_use]
pub fn parse_scrcpy_version(output: &str) -> Option<ScrcpyVersion> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let candidate = if let Some(rest) = strip_prefix_ci(line, "scrcpy") {
            rest.trim_start().split_whitespace().next()?
        } else {
            line.split_whitespace().next()?
        };
        let cleaned = candidate
            .trim_start_matches(['v', 'V'])
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '+');
        if let Some(parsed) = parse_version_token(cleaned) {
            return Some(parsed);
        }
    }
    None
}

fn parse_version_token(token: &str) -> Option<ScrcpyVersion> {
    if token.is_empty() {
        return None;
    }
    let numeric = token.split(['-', '+']).next().unwrap_or(token);
    let mut parts = numeric.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(p) => Some(p.parse::<u32>().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(ScrcpyVersion {
        major,
        minor,
        patch,
        raw: token.to_owned(),
    })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// Extracts the target `scrcpy` binary path from a Windows `.cmd`/`.bat` or POSIX wrapper shim.
#[must_use]
pub fn parse_wrapper_script_target(contents: &str) -> Option<PathBuf> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("::")
            || strip_prefix_ci(line, "@echo").is_some()
            || strip_prefix_ci(line, "echo ").is_some()
            || strip_prefix_ci(line, "rem ").is_some()
            || strip_prefix_ci(line, "setlocal").is_some()
            || strip_prefix_ci(line, "endlocal").is_some()
        {
            continue;
        }
        let body = line.trim_start_matches('@').trim_start();
        let body = strip_prefix_ci(body, "exec ")
            .or_else(|| strip_prefix_ci(body, "call "))
            .unwrap_or(body)
            .trim_start();

        let token = if let Some(after) = body.strip_prefix('"') {
            after.split('"').next().unwrap_or("")
        } else if let Some(after) = body.strip_prefix('\'') {
            after.split('\'').next().unwrap_or("")
        } else {
            body.split_whitespace().next().unwrap_or("")
        };
        let trimmed = token.trim();
        let lower = trimmed.to_ascii_lowercase();
        let has_dir = trimmed.contains('\\') || trimmed.contains('/');
        let looks_like = lower.ends_with("scrcpy.exe")
            || lower.ends_with("/scrcpy")
            || lower.ends_with("\\scrcpy");
        if has_dir && looks_like {
            return Some(PathBuf::from(trimmed));
        }
    }
    None
}

/// Resolves a SHA-256-verified `scrcpy-server` v4.0 JAR following Dive's asset priority:
/// 1. `options.explicit_path`
/// 2. Env overrides (`DIVE_SCRCPY_SERVER_PATH`, `KIKI_SCRCPY_SERVER`, `SCRCPY_SERVER_PATH`)
/// 3. Dive cache (`<dive_data_dir>/scrcpy/scrcpy-server-v4.0.jar`)
/// 4. Dive bundled assets (`<exe_dir>/assets/scrcpy-server-v4.0.jar`, crate `assets/scrcpy-server-v4.0.jar`)
/// 5. Host `PATH` (including `.cmd`/`.bat` shims) & `adb` sibling directory
/// 6. Optional read-only `options.legacy_probe_dirs` (only if caller supplied them)
pub fn resolve_scrcpy_v4_asset(
    options: &ScrcpyAssetDiscoveryOptions,
) -> Result<ResolvedScrcpyAsset, AndroidError> {
    let mut candidates: Vec<(PathBuf, ScrcpyAssetSource)> = Vec::new();

    if let Some(p) = options.explicit_path.as_ref() {
        candidates.push((p.clone(), ScrcpyAssetSource::Explicit));
    }

    for var in [
        "DIVE_SCRCPY_SERVER_PATH",
        "KIKI_SCRCPY_SERVER",
        "SCRCPY_SERVER_PATH",
    ] {
        if let Some(raw) = std::env::var_os(var) {
            let trimmed = raw.to_string_lossy().trim().to_owned();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_dir() {
                    candidates.push((
                        p.join("scrcpy-server-v4.0.jar"),
                        ScrcpyAssetSource::EnvVar,
                    ));
                    candidates.push((p.join("scrcpy-server"), ScrcpyAssetSource::EnvVar));
                } else {
                    candidates.push((p, ScrcpyAssetSource::EnvVar));
                }
            }
        }
    }

    if let Some(dir) = options.dive_data_dir.as_ref() {
        candidates.push((
            dir.join("scrcpy").join("scrcpy-server-v4.0.jar"),
            ScrcpyAssetSource::DiveCache,
        ));
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push((
            exe_dir.join("assets").join("scrcpy-server-v4.0.jar"),
            ScrcpyAssetSource::DiveBundled,
        ));
        candidates.push((
            exe_dir.join("scrcpy-server-v4.0.jar"),
            ScrcpyAssetSource::DiveBundled,
        ));
    }

    let manifest_asset = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("scrcpy-server-v4.0.jar");
    candidates.push((manifest_asset, ScrcpyAssetSource::DiveBundled));

    if let Some(path_var) = std::env::var_os("PATH") {
        let mut seen = HashSet::new();
        for dir in std::env::split_paths(&path_var) {
            if !seen.insert(dir.clone()) {
                continue;
            }
            for name in ["scrcpy-server-v4.0.jar", "scrcpy-server", "scrcpy-server.jar"] {
                candidates.push((dir.join(name), ScrcpyAssetSource::HostPath));
            }
            if let Some(parent) = dir.parent() {
                candidates.push((
                    parent.join("share").join("scrcpy").join("scrcpy-server"),
                    ScrcpyAssetSource::HostPath,
                ));
            }
            #[cfg(windows)]
            for shim in ["scrcpy.cmd", "scrcpy.bat"] {
                let shim_path = dir.join(shim);
                if let Ok(meta) = std::fs::metadata(&shim_path)
                    && meta.len() <= 16 * 1024
                    && let Ok(text) = std::fs::read_to_string(&shim_path)
                    && let Some(target) = parse_wrapper_script_target(&text)
                    && let Some(target_dir) = target.parent()
                {
                    candidates.push((
                        target_dir.join("scrcpy-server"),
                        ScrcpyAssetSource::HostPath,
                    ));
                    candidates.push((
                        target_dir.join("scrcpy-server.jar"),
                        ScrcpyAssetSource::HostPath,
                    ));
                }
            }
        }
    }

    if let Some(adb_dir) = options.adb_path.as_deref().and_then(Path::parent) {
        for name in ["scrcpy-server-v4.0.jar", "scrcpy-server", "scrcpy-server.jar"] {
            candidates.push((adb_dir.join(name), ScrcpyAssetSource::AdbSibling));
        }
    }

    for legacy_dir in &options.legacy_probe_dirs {
        for name in ["scrcpy-server-v4.0.jar", "scrcpy-server", "scrcpy-server.jar"] {
            candidates.push((legacy_dir.join(name), ScrcpyAssetSource::LegacyProbeHint));
        }
    }

    let mut checked = HashSet::new();
    for (path, source) in candidates {
        if !checked.insert(path.clone()) || !path.is_file() {
            continue;
        }
        if let Ok(hash) = file_sha256_hex(&path)
            && hash == SCRCPY_SERVER_V4_SHA256
        {
            return Ok(ResolvedScrcpyAsset {
                path,
                version: ScrcpyVersion::v4_0(),
                sha256: hash,
                sha256_verified: true,
                source,
            });
        }
    }

    Err(AndroidError::AssetNotFound(format!(
        "verified scrcpy-server v{SCRCPY_SERVER_V4_VERSION} (sha256={SCRCPY_SERVER_V4_SHA256}) not found in Dive assets, env, or PATH"
    )))
}
