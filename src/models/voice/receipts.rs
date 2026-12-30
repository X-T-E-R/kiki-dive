//! Network-free voice package receipt reader and cross-process package lock helpers.
//!
//! Shared by both `deskdive/voice-hub` (resident daemon) and `kiki-desktop-core`
//! (download manager) without the daemon depending on the desktop app.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use kiki_dive_contract::voice_hub::{InstalledPackageReceipt, LayoutEntry, PackageRef, VoiceError};
use sha2::{Digest, Sha256};

/// Layout of `<configDir>/voice/{staging,packages,receipts,locks}`.
#[derive(Clone, Debug)]
pub struct VoiceStoragePaths {
    pub root: PathBuf,
    pub staging_dir: PathBuf,
    pub packages_dir: PathBuf,
    pub receipts_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub hf_cache_dir: PathBuf,
}

impl VoiceStoragePaths {
    pub fn for_config_dir(config_dir: &Path) -> Self {
        let root = config_dir.join("voice");
        Self {
            staging_dir: root.join("staging"),
            packages_dir: root.join("packages"),
            receipts_dir: root.join("receipts"),
            locks_dir: root.join("locks"),
            hf_cache_dir: root.join("hf_cache"),
            root,
        }
    }

    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.staging_dir)?;
        fs::create_dir_all(&self.packages_dir)?;
        fs::create_dir_all(&self.receipts_dir)?;
        fs::create_dir_all(&self.locks_dir)?;
        fs::create_dir_all(&self.hf_cache_dir)?;
        Ok(())
    }

    /// Deterministic filesystem-safe directory/file key derived from `(id, revision, packageKey, target)`.
    /// Never uses untrusted remote strings directly as filesystem paths.
    pub fn safe_package_key(pkg: &PackageRef) -> String {
        let canonical = pkg.canonical_key();
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        let digest = hasher.finalize();
        let hex_prefix: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
        let slug: String = pkg
            .id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .take(36)
            .collect();
        format!("{slug}_{hex_prefix}")
    }

    pub fn package_dir(&self, pkg: &PackageRef) -> PathBuf {
        self.packages_dir.join(Self::safe_package_key(pkg))
    }

    pub fn receipt_path(&self, pkg: &PackageRef) -> PathBuf {
        self.receipts_dir
            .join(format!("{}.json", Self::safe_package_key(pkg)))
    }

    pub fn lock_path(&self, pkg: &PackageRef) -> PathBuf {
        self.locks_dir
            .join(format!("{}.lock", Self::safe_package_key(pkg)))
    }
}

/// Read all valid installed package receipts from `<configDir>/voice/receipts/`.
/// Does zero network access and zero model loading.
pub fn list_installed_receipts(config_dir: &Path) -> Vec<InstalledPackageReceipt> {
    let paths = VoiceStoragePaths::for_config_dir(config_dir);
    let Ok(entries) = fs::read_dir(&paths.receipts_dir) else {
        return Vec::new();
    };
    let mut receipts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let receipt = fs::read_to_string(&path)
            .map_err(|err| err.to_string())
            .and_then(|raw| {
                serde_json::from_str::<InstalledPackageReceipt>(&raw).map_err(|err| err.to_string())
            });
        let mut receipt = match receipt {
            Ok(receipt) => receipt,
            Err(err) => {
                tracing::warn!("Skipping unreadable package receipt {:?}: {err}", entry.file_name());
                continue;
            }
        };
        // Check whether external/managed root path still exists on disk.
        if !Path::new(&receipt.root_path).exists() {
            receipt.needs_relocate = true;
        }
        receipts.push(receipt);
    }
    receipts.sort_by(|a, b| a.package.canonical_key().cmp(&b.package.canonical_key()));
    receipts
}

/// Load one specific installed package receipt by `PackageRef`.
pub fn load_receipt(
    config_dir: &Path,
    pkg: &PackageRef,
) -> Result<InstalledPackageReceipt, VoiceError> {
    let paths = VoiceStoragePaths::for_config_dir(config_dir);
    let path = paths.receipt_path(pkg);
    let raw = fs::read_to_string(&path).map_err(|_| {
        VoiceError::new(
            "not_found",
            "load",
            format!("installed package receipt not found for {}", pkg.canonical_key()),
            false,
        )
    })?;
    let receipt: InstalledPackageReceipt = serde_json::from_str(&raw).map_err(|e| {
        VoiceError::new(
            "corrupt_receipt",
            "load",
            format!("invalid receipt JSON for {}: {e}", pkg.canonical_key()),
            false,
        )
    })?;
    if !Path::new(&receipt.root_path).exists() {
        return Err(VoiceError::new(
            "missing_files",
            "load",
            format!("package files missing at {}", receipt.root_path),
            false,
        ));
    }
    Ok(receipt)
}

/// Safely resolve a layout relative path inside `root_dir`, rejecting traversal outside `root_dir`
/// for managed packages while allowing absolute paths for explicitly external links.
pub fn resolve_layout_file(
    receipt: &InstalledPackageReceipt,
    role: &str,
) -> Option<PathBuf> {
    let entry = receipt.layout.get(role)?;
    let rel = match entry {
        LayoutEntry::Single(s) => s.as_str(),
        LayoutEntry::Multiple(list) => list.first()?.as_str(),
    };
    let root = Path::new(&receipt.root_path);
    let candidate = Path::new(rel);
    if candidate.is_absolute() {
        return Some(candidate.to_path_buf());
    }
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return None;
    }
    Some(root.join(candidate))
}

/// Resolve all layout files for a role (single or comma-separated / multiple list).
pub fn resolve_layout_files(
    receipt: &InstalledPackageReceipt,
    role: &str,
) -> Vec<PathBuf> {
    let Some(entry) = receipt.layout.get(role) else {
        return Vec::new();
    };
    let root = Path::new(&receipt.root_path);
    let list: Vec<&str> = match entry {
        LayoutEntry::Single(s) => vec![s.as_str()],
        LayoutEntry::Multiple(v) => v.iter().map(String::as_str).collect(),
    };
    list.into_iter()
        .filter_map(|rel| {
            let p = Path::new(rel);
            if p.is_absolute() {
                Some(p.to_path_buf())
            } else if p
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
            {
                None
            } else {
                Some(root.join(p))
            }
        })
        .collect()
}

/// Cross-process package lease lock (shared read lock while daemon/engine uses a package,
/// non-blocking exclusive lock attempt during deletion/GC to prevent deleting active files).
pub struct PackageLeaseLock {
    _file: File,
}

impl PackageLeaseLock {
    /// Acquire a shared read lease on `pkg` outside its package directory.
    pub fn acquire_shared(config_dir: &Path, pkg: &PackageRef) -> io::Result<Self> {
        let paths = VoiceStoragePaths::for_config_dir(config_dir);
        fs::create_dir_all(&paths.locks_dir)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(paths.lock_path(pkg))?;
        file.lock_shared()?;
        Ok(Self { _file: file })
    }

    /// Try to acquire an exclusive deletion lock without blocking.
    /// Returns `Ok(None)` if another process (e.g. external daemon) currently holds a shared lease.
    pub fn try_acquire_exclusive(
        config_dir: &Path,
        pkg: &PackageRef,
    ) -> io::Result<Option<Self>> {
        let paths = VoiceStoragePaths::for_config_dir(config_dir);
        fs::create_dir_all(&paths.locks_dir)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(paths.lock_path(pkg))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// Atomically write a receipt JSON file in `<configDir>/voice/receipts/` using `tempfile`.
pub fn write_receipt_atomic(
    config_dir: &Path,
    receipt: &InstalledPackageReceipt,
) -> io::Result<PathBuf> {
    let paths = VoiceStoragePaths::for_config_dir(config_dir);
    paths.ensure_dirs()?;
    let target = paths.receipt_path(&receipt.package);
    let bytes = serde_json::to_vec_pretty(receipt).map_err(io::Error::other)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&paths.receipts_dir)?;
    io::Write::write_all(&mut tmp, &bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target).map_err(|e| e.error)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiki_dive_contract::voice_hub::{CatalogEntryKind, PackageOwnership, VerificationLevel};
    use std::collections::BTreeMap;

    #[test]
    fn shared_lease_blocks_exclusive_delete_lock_until_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = PackageRef {
            id: "sherpa:x-asr".into(),
            revision: "2026-06-05".into(),
            package_key: "int8".into(),
            target: "win-x64".into(),
        };
        let shared = PackageLeaseLock::acquire_shared(tmp.path(), &pkg).unwrap();
        assert!(
            PackageLeaseLock::try_acquire_exclusive(tmp.path(), &pkg)
                .unwrap()
                .is_none(),
            "active shared lease must block exclusive deletion lock"
        );
        drop(shared);
        assert!(
            PackageLeaseLock::try_acquire_exclusive(tmp.path(), &pkg)
                .unwrap()
                .is_some(),
            "exclusive deletion lock must succeed after lease drops"
        );
    }

    #[test]
    fn atomic_receipt_round_trip_and_layout_traversal_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg_dir = tmp.path().join("pkg");
        fs::create_dir_all(&pkg_dir).unwrap();
        let pkg = PackageRef {
            id: "sherpa:x-asr".into(),
            revision: "2026-06-05".into(),
            package_key: "int8".into(),
            target: "win-x64".into(),
        };
        let receipt = InstalledPackageReceipt {
            package: pkg.clone(),
            engine: "sherpa".into(),
            kind: CatalogEntryKind::Asr,
            name: "X-ASR".into(),
            ownership: PackageOwnership::Managed,
            verification_level: VerificationLevel::UpstreamDigest,
            installed_at_ms: 1000,
            root_path: pkg_dir.to_string_lossy().into_owned(),
            total_bytes: 10,
            expanded_bytes: 10,
            files: vec![],
            layout: BTreeMap::from([
                ("encoder".into(), LayoutEntry::Single("encoder.onnx".into())),
                ("bad".into(), LayoutEntry::Single("../escape.onnx".into())),
            ]),
            dependencies: vec![],
            runtime_ref: None,
            missing_runtime: false,
            source_summary: None,
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: None,
        };
        write_receipt_atomic(tmp.path(), &receipt).unwrap();
        let loaded = load_receipt(tmp.path(), &pkg).unwrap();
        assert_eq!(loaded.package, pkg);
        assert_eq!(
            resolve_layout_file(&loaded, "encoder"),
            Some(pkg_dir.join("encoder.onnx"))
        );
        assert_eq!(resolve_layout_file(&loaded, "bad"), None);
    }
}
