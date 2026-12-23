use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use cua_contract::InputDomain;

const LOCK_DIR_ENV: &str = "RUSTCUA_LOCK_DIR";

/// Errors produced when acquiring a process-level desktop actuation claim.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error("Another acting DeskDive process already holds {0}")]
    Busy(PathBuf),
    #[error("Failed to acquire desktop claim at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Process-level advisory file lock (`runtime.lock`) enforcing at most one acting host.
#[derive(Debug)]
pub struct DesktopClaim {
    _files: Vec<File>,
    path: PathBuf,
}

impl DesktopClaim {
    /// Canonical per-user lock root shared by every process targeting an
    /// [`InputDomain`], independent of any process's `--config` or temporary
    /// directory.
    ///
    /// `RUSTCUA_LOCK_DIR`, when set and non-empty, overrides the root so
    /// isolated multi-process tests never collide with a live desktop daemon.
    pub fn domain_lock_dir() -> PathBuf {
        if let Some(override_dir) = std::env::var_os(LOCK_DIR_ENV)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
        {
            return override_dir;
        }
        platform_lock_dir()
    }

    /// Non-blockingly acquires the lock for `domain` under [`Self::domain_lock_dir`].
    pub fn try_acquire_domain(domain: &InputDomain) -> Result<Self, ClaimError> {
        Self::try_acquire_domain_in(&Self::domain_lock_dir(), domain)
    }

    /// Non-blockingly acquires the canonical [`InputDomain`] lock and, when
    /// `RUSTCUA_LOCK_DIR` is not overriding the lock root, also holds the
    /// optional legacy `runtime_dir` lock so older DeskDive processes and
    /// Form A/B hosts share mutual exclusion atomically.
    pub fn try_acquire_domain_with_legacy(
        domain: &InputDomain,
        legacy_runtime_dir: Option<&Path>,
    ) -> Result<Self, ClaimError> {
        let mut primary = Self::try_acquire_domain(domain)?;
        let env_overridden = std::env::var_os(LOCK_DIR_ENV)
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        if !env_overridden
            && let Some(dir) = legacy_runtime_dir
            && dir.join("runtime.lock") != primary.path
        {
            let compat = Self::try_acquire(dir)?;
            primary._files.extend(compat._files);
        }
        Ok(primary)
    }

    /// Non-blockingly acquires `<lock_root>/<domain.lock_key()>/runtime.lock`.
    ///
    /// The lock file is never unlinked on drop so inode identity remains stable
    /// across concurrent contenders; the OS releases the lock when the fd closes.
    pub fn try_acquire_domain_in(lock_root: &Path, domain: &InputDomain) -> Result<Self, ClaimError> {
        Self::try_acquire(&lock_root.join(domain.lock_key()))
    }

    /// Non-blockingly acquires `runtime.lock` under `runtime_dir`.
    ///
    /// The lock file is never unlinked on drop so inode identity remains stable
    /// across concurrent contenders; the OS releases the lock when the fd closes.
    pub fn try_acquire(runtime_dir: &Path) -> Result<Self, ClaimError> {
        std::fs::create_dir_all(runtime_dir).map_err(|source| ClaimError::Io {
            path: runtime_dir.to_path_buf(),
            source,
        })?;
        let path = runtime_dir.join("runtime.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| ClaimError::Io {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                _files: vec![file],
                path,
            }),
            Err(TryLockError::WouldBlock) => Err(ClaimError::Busy(path)),
            Err(TryLockError::Error(source)) => Err(ClaimError::Io { path, source }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(windows)]
fn platform_lock_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        return local.join("RustCUA").join("locks");
    }
    std::env::temp_dir().join("rustcua-locks")
}

#[cfg(unix)]
fn platform_lock_dir() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && runtime.is_absolute()
    {
        return runtime.join("rustcua").join("locks");
    }
    PathBuf::from(format!("/tmp/rustcua-{}/locks", current_uid()))
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX geteuid takes no arguments and cannot fail.
    unsafe { geteuid() }
}

#[cfg(not(any(unix, windows)))]
fn platform_lock_dir() -> PathBuf {
    std::env::temp_dir().join("rustcua-locks")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_input_domain_contends_and_releases_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let domain = InputDomain::local_desktop();

        let first = DesktopClaim::try_acquire_domain_in(root.path(), &domain).unwrap();
        let expected = root.path().join(domain.lock_key()).join("runtime.lock");
        assert_eq!(first.path(), expected);

        // Two acquisitions for the same input domain share one lock file.
        let contended = DesktopClaim::try_acquire_domain_in(root.path(), &domain);
        assert!(matches!(contended, Err(ClaimError::Busy(path)) if path == expected));

        let lock_path = first.path().to_path_buf();
        drop(first);
        assert!(lock_path.exists());

        // Dropping the first claim releases the lock without unlinking the file.
        let reacquired = DesktopClaim::try_acquire_domain_in(root.path(), &domain).unwrap();
        assert_eq!(reacquired.path(), lock_path);
    }

    #[test]
    fn distinct_input_domains_acquire_concurrently() {
        let root = tempfile::tempdir().unwrap();
        let desktop = InputDomain::local_desktop();
        let remote = InputDomain::new("remote:session-42");

        let desktop_claim = DesktopClaim::try_acquire_domain_in(root.path(), &desktop).unwrap();
        let remote_claim = DesktopClaim::try_acquire_domain_in(root.path(), &remote).unwrap();
        assert_ne!(desktop_claim.path(), remote_claim.path());
        assert_eq!(
            desktop_claim.path(),
            root.path().join(desktop.lock_key()).join("runtime.lock")
        );
        assert_eq!(
            remote_claim.path(),
            root.path().join(remote.lock_key()).join("runtime.lock")
        );

        // Both remain independently held and each domain still has a single writer.
        assert!(matches!(
            DesktopClaim::try_acquire_domain_in(root.path(), &desktop),
            Err(ClaimError::Busy(_))
        ));
        assert!(matches!(
            DesktopClaim::try_acquire_domain_in(root.path(), &remote),
            Err(ClaimError::Busy(_))
        ));
        drop(desktop_claim);
        drop(remote_claim);
    }

    #[test]
    fn legacy_runtime_dir_claim_still_contends_and_survives_drop() {
        let dir = tempfile::tempdir().unwrap();
        let claim = DesktopClaim::try_acquire(dir.path()).unwrap();
        assert_eq!(claim.path(), dir.path().join("runtime.lock"));
        assert!(matches!(
            DesktopClaim::try_acquire(dir.path()),
            Err(ClaimError::Busy(_))
        ));
        let path = claim.path().to_path_buf();
        drop(claim);
        assert!(path.exists());
        let _reacquired = DesktopClaim::try_acquire(dir.path()).unwrap();
    }
}
