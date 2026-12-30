//! Idempotent, read-only startup migration from legacy plugin device ledgers
//! (`kiki-uu-remote` / `kiki-v42` / `kiki-phone`) into `divekit-devices`'s non-secret
//! `TomlConfigDeviceStore` (`deskdive.toml` `[targets.devices]`).
//!
//! Guarantees:
//! - Directly delegates parsing & credential filtering to
//!   `divekit_devices_remote::migration::MigrationSources` and
//!   `divekit_devices_android::adb::import_legacy_phone_config`.
//! - Never modifies or deletes any legacy file.
//! - Never reads, stores, or logs passwords, tokens, pairing codes, seats, or mobiles.
//! - Runs at most once per config directory (tracked via `<config_dir>/run/legacy-import.v1.json`)
//!   so a device later deleted via `LifecycleOp::Forget` is never resurrected on restart.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use divekit_devices::{DeviceKind, DeviceStore, SavedDeviceRecord, TargetEndpoint};
use divekit_devices_android::adb::{default_legacy_kiki_phone_dir, import_legacy_phone_config};
use divekit_devices_remote::migration::{ExistingTarget, ExistingTargetCatalog, MigrationSources};
use divekit_devices_remote::types::RemoteTargetKey;
use serde::{Deserialize, Serialize};

pub const LEGACY_PLUGINS_DIR_ENV: &str = "KIKI_DIVE_LEGACY_PLUGINS_DIR";
pub const LEGACY_PHONE_DIR_ENV: &str = "KIKI_DIVE_LEGACY_PHONE_DIR";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMigrationSummary {
    pub already_imported: bool,
    pub imported_keys: Vec<String>,
    pub skipped_existing: usize,
    pub warnings: Vec<String>,
    /// True when a transient/recoverable I/O failure prevented reading a legacy
    /// source or persisting an imported target; in that case no completion marker
    /// is sealed so a subsequent restart retries cleanly.
    #[serde(default)]
    pub recoverable_failure: bool,
    /// True when the completion marker was successfully written (or already existed).
    #[serde(default)]
    pub marker_written: bool,
    /// Non-empty when sealing the completion marker itself failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_error: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LegacyImportMarker {
    schema_version: u32,
    #[serde(default = "default_true")]
    completed: bool,
    #[serde(default)]
    plugins_completed: bool,
    #[serde(default)]
    phone_completed: bool,
    completed_at_ms: u64,
    imported_keys: Vec<String>,
}

fn marker_path_for_config(config_path: &Path) -> PathBuf {
    let (primary, legacy) = marker_paths_for_config(config_path);
    if !primary.is_file()
        && let Some(old) = legacy
        && old.is_file()
    {
        return old;
    }
    primary
}

fn marker_paths_for_config(config_path: &Path) -> (PathBuf, Option<PathBuf>) {
    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
    if file_name.eq_ignore_ascii_case(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME)
        || file_name.eq_ignore_ascii_case("deskdive.toml")
    {
        return (base_dir.join("run").join("legacy-import.v1.json"), None);
    }
    let stem = config_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let safe_stem: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .take(24)
        .collect();
    let hash = format!(
        "{:016x}",
        xxhash_rust::xxh3::xxh3_64(file_name.as_bytes())
    );
    let primary = base_dir
        .join("run")
        .join(format!("legacy-import-{safe_stem}-{hash}.v1.json"));
    // Read-only compatibility path for pre-xxhash FNV marker files.
    let mut fnv: u32 = 0x811c_9dc5;
    for &b in file_name.as_bytes() {
        fnv ^= u32::from(b);
        fnv = fnv.wrapping_mul(0x0100_0193);
    }
    let legacy = base_dir
        .join("run")
        .join(format!("legacy-import-{safe_stem}-{fnv:08x}.v1.json"));
    (primary, Some(legacy))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceImportStatus {
    Imported,
    NotConfigured,
    TemporarilyUnavailable(String),
    RepairableError(Vec<String>),
}

fn is_isolated_config_override() -> bool {
    ["KIKIDIVE_HOME", "RUSTCUA_CONFIG_DIR", "DESKDIVE_HOME"]
        .iter()
        .any(|k| {
            std::env::var_os(k)
                .is_some_and(|v| !v.to_string_lossy().trim().is_empty())
        })
}

fn resolve_legacy_plugins_dir(config_path: &Path) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(LEGACY_PLUGINS_DIR_ENV) {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        return (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    }
    if is_isolated_config_override() {
        let local = config_path.parent()?.join("plugins-data");
        return local.is_dir().then_some(local);
    }
    if let Some(kiki_home) = std::env::var_os("KIKI_HOME") {
        let p = PathBuf::from(kiki_home).join("plugins-data");
        if p.is_dir() {
            return Some(p);
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let candidate = PathBuf::from(home).join(".kiki").join("plugins-data");
    candidate.is_dir().then_some(candidate)
}

fn resolve_legacy_phone_dir(config_path: &Path) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(LEGACY_PHONE_DIR_ENV) {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        return (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    }
    if is_isolated_config_override() {
        let local = config_path.parent()?.join("kiki-phone");
        return local.is_dir().then_some(local);
    }
    default_legacy_kiki_phone_dir().filter(|p| p.is_dir())
}

fn build_existing_catalog(saved: &[SavedDeviceRecord]) -> ExistingTargetCatalog {
    let targets = saved.iter().map(|dev| ExistingTarget {
        target_id: dev.key.clone(),
        ssh_host: dev.endpoints.iter().find_map(|e| e.ssh_host.clone()),
        vmid: None,
        host: None,
        port: None,
        label: Some(dev.label.clone()),
        vm_name: None,
        desktop_name: None,
        width: None,
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    ExistingTargetCatalog::from_targets(targets)
}

fn migrated_record_to_saved(
    rec: &divekit_devices_remote::migration::MigratedTargetRecord,
) -> Option<SavedDeviceRecord> {
    let (kind, endpoints, serial) = match &rec.key {
        RemoteTargetKey::PveVm { ssh_host, vmid } => (
            DeviceKind::PveVm,
            vec![TargetEndpoint {
                kind: "pve".to_owned(),
                address: format!("{ssh_host}:{vmid}"),
                ssh_host: Some(ssh_host.clone()),
                route_id: Some(rec.target_id.clone()),
            }],
            None,
        ),
        RemoteTargetKey::Vnc {
            host,
            port,
            ssh_host,
        } => (
            DeviceKind::VncDesktop,
            vec![TargetEndpoint {
                kind: if ssh_host.is_some() {
                    "ssh_vnc".to_owned()
                } else {
                    "vnc".to_owned()
                },
                address: format!("{host}:{port}"),
                ssh_host: ssh_host.clone(),
                route_id: Some(rec.target_id.clone()),
            }],
            None,
        ),
        RemoteTargetKey::UuDevice { device_id } => (
            DeviceKind::UuRemote,
            vec![TargetEndpoint {
                kind: "uu".to_owned(),
                address: device_id.clone(),
                ssh_host: None,
                route_id: Some(rec.target_id.clone()),
            }],
            Some(device_id.clone()),
        ),
        RemoteTargetKey::V42Desktop { computer_id, .. } => (
            DeviceKind::V42Desktop,
            vec![TargetEndpoint {
                kind: "v42".to_owned(),
                address: computer_id.clone(),
                ssh_host: None,
                route_id: Some(rec.target_id.clone()),
            }],
            Some(computer_id.clone()),
        ),
        // Historical bare `uu:<hwnd>` windows are transient session handles, not saved devices.
        RemoteTargetKey::UuWindow { .. } => return None,
    };

    let label = rec
        .label
        .as_deref()
        .or(rec.vm_name.as_deref())
        .or(rec.desktop_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&rec.target_id)
        .to_owned();

    let provider = match kind {
        DeviceKind::PveVm => "pve",
        DeviceKind::VncDesktop => "vnc",
        DeviceKind::UuRemote => "uu",
        DeviceKind::V42Desktop => "v42",
        _ => "remote",
    };

    Some(SavedDeviceRecord {
        key: rec.target_id.clone(),
        table_key: None,
        kind,
        label,
        serial,
        provider: Some(provider.to_owned()),
        resource_id: Some(rec.target_id.clone()),
        endpoints,
        metadata: BTreeMap::new(),
    })
}

/// Run the read-only, idempotent legacy ledger import once for `config_path`.
pub fn migrate_legacy_ledgers_once(
    config_path: &Path,
    store: &dyn DeviceStore,
) -> LegacyMigrationSummary {
    let plugins_dir = resolve_legacy_plugins_dir(config_path);
    let phone_dir = resolve_legacy_phone_dir(config_path);
    migrate_legacy_ledgers_once_with_dirs(
        config_path,
        plugins_dir.as_deref(),
        phone_dir.as_deref(),
        store,
    )
}

/// Run the read-only, idempotent one-shot legacy ledger import with explicit legacy directories.
pub fn migrate_legacy_ledgers_once_with_dirs(
    config_path: &Path,
    plugins_dir: Option<&Path>,
    phone_dir: Option<&Path>,
    store: &dyn DeviceStore,
) -> LegacyMigrationSummary {
    let marker_path = marker_path_for_config(config_path);
    // F09: Acquire the marker lock across the ENTIRE read -> import -> write cycle so
    // lock contention aborts BEFORE mutating `deskdive.toml`, preventing untracked imports
    // that could later resurrect forgotten targets.
    let _lock = match divekit_contract::atomic_file::lock_path(&marker_path) {
        Ok(lock) => lock,
        Err(err) => {
            let msg = format!(
                "failed to lock legacy-import marker '{}': {err}",
                marker_path.display()
            );
            return LegacyMigrationSummary {
                recoverable_failure: true,
                marker_written: false,
                marker_error: Some(msg.clone()),
                warnings: vec![msg],
                ..LegacyMigrationSummary::default()
            };
        }
    };

    let mut prior_keys: Vec<String> = Vec::new();
    let mut previously_imported: HashSet<String> = HashSet::new();
    let mut prior_plugins_completed = false;
    let mut prior_phone_completed = false;
    if marker_path.is_file() {
        match std::fs::read(&marker_path) {
            Ok(bytes) => match serde_json::from_slice::<LegacyImportMarker>(&bytes) {
                Ok(marker) if marker.completed => {
                    return LegacyMigrationSummary {
                        already_imported: true,
                        marker_written: true,
                        ..LegacyMigrationSummary::default()
                    };
                }
                Ok(marker) => {
                    prior_plugins_completed = marker.plugins_completed;
                    prior_phone_completed = marker.phone_completed;
                    for k in &marker.imported_keys {
                        previously_imported.insert(divekit_devices::canonicalize_target_key(k));
                    }
                    prior_keys = marker.imported_keys;
                }
                Err(err) => {
                    let msg = format!(
                        "failed to parse legacy-import marker '{}': {err}",
                        marker_path.display()
                    );
                    return LegacyMigrationSummary {
                        recoverable_failure: true,
                        marker_written: false,
                        marker_error: Some(msg.clone()),
                        warnings: vec![msg],
                        ..LegacyMigrationSummary::default()
                    };
                }
            },
            Err(err) => {
                let msg = format!(
                    "failed to read legacy-import marker '{}': {err}",
                    marker_path.display()
                );
                return LegacyMigrationSummary {
                    recoverable_failure: true,
                    marker_written: false,
                    marker_error: Some(msg.clone()),
                    warnings: vec![msg],
                    ..LegacyMigrationSummary::default()
                };
            }
        }
    }

    if plugins_dir.is_none() && phone_dir.is_none() {
        return LegacyMigrationSummary::default();
    }

    let (mut summary, plugins_status, phone_status) = migrate_legacy_ledgers_structured(
        if prior_plugins_completed { None } else { plugins_dir },
        if prior_phone_completed { None } else { phone_dir },
        store,
        &previously_imported,
    );

    let plugins_done = prior_plugins_completed
        || matches!(
            plugins_status,
            SourceImportStatus::Imported | SourceImportStatus::NotConfigured
        );
    let phone_done = prior_phone_completed
        || matches!(
            phone_status,
            SourceImportStatus::Imported | SourceImportStatus::NotConfigured
        );
    if !plugins_done || !phone_done {
        summary.recoverable_failure = true;
    }

    let mut merged_keys = prior_keys;
    let mut seen_merged: HashSet<String> = merged_keys
        .iter()
        .map(|k| divekit_devices::canonicalize_target_key(k))
        .collect();
    for k in &summary.imported_keys {
        let canon = divekit_devices::canonicalize_target_key(k);
        if seen_merged.insert(canon) {
            merged_keys.push(k.clone());
        }
    }

    // Do not seal an empty completed marker when explicit legacy source directories are
    // currently unavailable/unmounted (e.g. external drive not yet mounted), or when a source
    // failed with a repairable error and nothing was imported.
    let nothing_configured_or_available = matches!(
        plugins_status,
        SourceImportStatus::NotConfigured | SourceImportStatus::TemporarilyUnavailable(_)
    ) && matches!(
        phone_status,
        SourceImportStatus::NotConfigured | SourceImportStatus::TemporarilyUnavailable(_)
    );
    if nothing_configured_or_available && !prior_plugins_completed && !prior_phone_completed {
        return summary;
    }
    if summary.recoverable_failure && summary.imported_keys.is_empty() && merged_keys.is_empty() {
        return summary;
    }

    let completed = !summary.recoverable_failure && plugins_done && phone_done;
    let marker = LegacyImportMarker {
        schema_version: 1,
        completed,
        plugins_completed: plugins_done,
        phone_completed: phone_done,
        completed_at_ms: divekit_devices::now_unix_ms(),
        imported_keys: merged_keys,
    };
    let seal_res = serde_json::to_vec_pretty(&marker)
        .map_err(|e| std::io::Error::other(format!("serialize legacy-import marker: {e}")))
        .and_then(|mut bytes| {
            bytes.push(b'\n');
            divekit_contract::atomic_file::replace_unlocked(&marker_path, &bytes)
        });
    match seal_res {
        Ok(()) => {
            summary.marker_written = completed;
        }
        Err(err) => {
            let msg = format!(
                "failed to write legacy-import completion marker '{}': {err}",
                marker_path.display()
            );
            summary.recoverable_failure = true;
            summary.marker_written = false;
            summary.marker_error = Some(msg.clone());
            summary.warnings.push(msg);
        }
    }
    summary
}

/// Core read-only import from explicit optional legacy directories into `store`.
///
/// Always idempotent against existing keys in `store` (never overwrites existing records,
/// never mutates or deletes source files, never persists credentials).
pub fn migrate_legacy_ledgers_from_dirs(
    plugins_data_dir: Option<&Path>,
    phone_data_dir: Option<&Path>,
    store: &dyn DeviceStore,
) -> LegacyMigrationSummary {
    migrate_legacy_ledgers_from_dirs_skipping(
        plugins_data_dir,
        phone_data_dir,
        store,
        &HashSet::new(),
    )
}

fn migrate_legacy_ledgers_from_dirs_skipping(
    plugins_data_dir: Option<&Path>,
    phone_data_dir: Option<&Path>,
    store: &dyn DeviceStore,
    previously_imported: &HashSet<String>,
) -> LegacyMigrationSummary {
    migrate_legacy_ledgers_structured(plugins_data_dir, phone_data_dir, store, previously_imported).0
}

fn migrate_legacy_ledgers_structured(
    plugins_data_dir: Option<&Path>,
    phone_data_dir: Option<&Path>,
    store: &dyn DeviceStore,
    previously_imported: &HashSet<String>,
) -> (LegacyMigrationSummary, SourceImportStatus, SourceImportStatus) {
    let mut summary = LegacyMigrationSummary::default();
    let existing_devices = match store.load_devices() {
        Ok(devs) => devs,
        Err(err) => {
            let msg = format!("failed to load existing device store before migration: {err}");
            summary.recoverable_failure = true;
            summary.warnings.push(msg.clone());
            return (
                summary,
                SourceImportStatus::RepairableError(vec![msg.clone()]),
                SourceImportStatus::RepairableError(vec![msg]),
            );
        }
    };
    let mut existing_keys: HashSet<String> = existing_devices
        .iter()
        .map(|d| divekit_devices::canonicalize_target_key(&d.key))
        .collect();
    existing_keys.extend(previously_imported.iter().cloned());

    let plugins_status = match plugins_data_dir {
        None => SourceImportStatus::NotConfigured,
        Some(dir) if !dir.is_dir() => {
            let msg = format!(
                "explicit legacy plugins-data directory '{}' is currently unavailable",
                dir.display()
            );
            summary.recoverable_failure = true;
            summary.warnings.push(msg.clone());
            SourceImportStatus::TemporarilyUnavailable(msg)
        }
        Some(dir) => match MigrationSources::load_legacy_plugins_data_dir(dir) {
            Ok(sources) => {
                let mut source_errors = Vec::new();
                let catalog = build_existing_catalog(&existing_devices);
                let dry_run = sources.dry_run(&catalog);
                for skipped in &dry_run.skipped {
                    summary
                        .warnings
                        .push(format!("{}: {}", skipped.record_id, skipped.reason));
                }
                for rec in &dry_run.added {
                    let Some(saved) = migrated_record_to_saved(rec) else {
                        continue;
                    };
                    let canon = divekit_devices::canonicalize_target_key(&saved.key);
                    if existing_keys.contains(&canon) {
                        summary.skipped_existing += 1;
                        continue;
                    }
                    match store.upsert_device(saved.clone()) {
                        Ok(()) => {
                            existing_keys.insert(canon);
                            summary.imported_keys.push(saved.key);
                        }
                        Err(err) => {
                            let msg = format!("failed to save migrated '{}': {err}", saved.key);
                            summary.recoverable_failure = true;
                            summary.warnings.push(msg.clone());
                            source_errors.push(msg);
                        }
                    }
                }
                if source_errors.is_empty() {
                    SourceImportStatus::Imported
                } else {
                    SourceImportStatus::RepairableError(source_errors)
                }
            }
            Err(err) => {
                let msg = format!("legacy plugins-data read failed: {err}");
                summary.recoverable_failure = true;
                summary.warnings.push(msg.clone());
                SourceImportStatus::RepairableError(vec![msg])
            }
        },
    };

    let phone_status = match phone_data_dir {
        None => SourceImportStatus::NotConfigured,
        Some(dir) if !dir.is_dir() => {
            let msg = format!(
                "explicit legacy phone directory '{}' is currently unavailable",
                dir.display()
            );
            summary.recoverable_failure = true;
            summary.warnings.push(msg.clone());
            SourceImportStatus::TemporarilyUnavailable(msg)
        }
        Some(dir) => {
            // R7-02: Single canonical reader in `divekit_devices_android::adb::import_legacy_phone_config`
            // (all read/JSON-parse errors are returned directly in `phone_import.warnings`).
            let phone_import = import_legacy_phone_config(dir);
            let mut source_errors = phone_import.warnings.clone();
            summary.warnings.extend(phone_import.warnings);
            if !source_errors.is_empty() {
                summary.recoverable_failure = true;
            }
            if let Some(selected_id) = phone_import
                .selected_device_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let key = if selected_id.starts_with("phone:") {
                    selected_id.to_owned()
                } else {
                    format!("phone:{selected_id}")
                };
                let canon = divekit_devices::canonicalize_target_key(&key);
                if existing_keys.contains(&canon) {
                    summary.skipped_existing += 1;
                } else {
                    let serial = canon
                        .strip_prefix("phone:")
                        .unwrap_or(selected_id)
                        .to_owned();
                    let saved = SavedDeviceRecord {
                        key: canon.clone(),
                        table_key: None,
                        kind: DeviceKind::AndroidPhone,
                        label: format!("Android ({serial})"),
                        serial: Some(serial.clone()),
                        provider: Some("android".to_owned()),
                        resource_id: Some(canon.clone()),
                        endpoints: vec![TargetEndpoint {
                            kind: "adb".to_owned(),
                            address: serial,
                            ssh_host: None,
                            route_id: None,
                        }],
                        metadata: BTreeMap::new(),
                    };
                    match store.upsert_device(saved) {
                        Ok(()) => {
                            existing_keys.insert(canon.clone());
                            summary.imported_keys.push(canon);
                        }
                        Err(err) => {
                            let msg = format!("failed to save migrated phone '{key}': {err}");
                            summary.recoverable_failure = true;
                            summary.warnings.push(msg.clone());
                            source_errors.push(msg);
                        }
                    }
                }
            }
            if source_errors.is_empty() {
                SourceImportStatus::Imported
            } else {
                SourceImportStatus::RepairableError(source_errors)
            }
        }
    };

    (summary, plugins_status, phone_status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use divekit_devices::MemoryDeviceStore;

    #[test]
    fn r7_02_malformed_selected_device_json_does_not_seal_completed_and_imports_after_repair() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_path = tmp.path().join("deskdive.toml");
        let plugins_dir = tmp.path().join("legacy-plugins");
        let phone_dir = tmp.path().join("legacy-phone");
        std::fs::create_dir_all(&plugins_dir).expect("mkdir plugins");
        std::fs::create_dir_all(&phone_dir).expect("mkdir phone");

        // 1. Corrupt `selected-device.json` -> must report recoverable_failure and MUST NOT seal `completed=true`.
        let selected_path = phone_dir.join("selected-device.json");
        std::fs::write(&selected_path, "{broken json").expect("write corrupt json");

        let store = MemoryDeviceStore::default();
        let first = migrate_legacy_ledgers_once_with_dirs(
            &config_path,
            Some(&plugins_dir),
            Some(&phone_dir),
            &store,
        );
        assert!(
            first.recoverable_failure,
            "corrupt selected-device.json must set recoverable_failure=true, got {first:?}"
        );
        assert!(first.imported_keys.is_empty());
        assert!(
            first
                .warnings
                .iter()
                .any(|w| w.contains("selected-device.json")),
            "warnings must mention selected-device.json: {:?}",
            first.warnings
        );

        let marker_path = marker_path_for_config(&config_path);
        assert!(
            !first.marker_written && !marker_path.exists(),
            "corrupt phone ledger with zero imported keys must NOT write completion marker"
        );

        // 2. Repair `selected-device.json` and re-run -> phone is imported and marker seals `completed=true`.
        std::fs::write(&selected_path, r#"{"id":"ZX1G22","platform":"android"}"#)
            .expect("write valid json");
        let second = migrate_legacy_ledgers_once_with_dirs(
            &config_path,
            Some(&plugins_dir),
            Some(&phone_dir),
            &store,
        );
        assert!(
            !second.recoverable_failure,
            "repaired migration must succeed cleanly: {second:?}"
        );
        assert!(!second.already_imported);
        assert!(
            second.imported_keys.contains(&"phone:ZX1G22".to_owned()),
            "expected phone:ZX1G22 imported, got {:?}",
            second.imported_keys
        );
        let saved = store.load_devices().expect("list store");
        assert!(saved.iter().any(|d| d.key == "phone:ZX1G22"));

        let marker_after: LegacyImportMarker = serde_json::from_slice(
            &std::fs::read(&marker_path).expect("read marker after repair"),
        )
        .expect("parse marker after repair");
        assert!(marker_after.completed);
        assert!(marker_after.phone_completed);

        // 3. Third run is a no-op because migration is now sealed complete.
        let third = migrate_legacy_ledgers_once_with_dirs(
            &config_path,
            Some(&plugins_dir),
            Some(&phone_dir),
            &store,
        );
        assert!(third.already_imported);
        assert!(third.imported_keys.is_empty());
    }

    #[test]
    fn r7_02_explicit_missing_phone_dir_does_not_seal_completed_until_mounted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("deskdive.toml");
        let plugins_dir = dir.path().join("plugins-data");
        let uu_dir = plugins_dir.join("kiki-uu-remote");
        std::fs::create_dir_all(&uu_dir).expect("mkdir uu");
        std::fs::write(
            uu_dir.join("pve-targets.json"),
            r#"{"targets":[{"id":"pve:lab:201","sshHost":"lab","vmid":201,"label":"LabVM"}]}"#,
        )
        .expect("write pve ledger");
        let phone_dir = dir.path().join("unmounted-kiki-phone");
        let store = MemoryDeviceStore::default();

        // 1. Plugins dir exists, explicit phone dir does NOT exist yet -> plugins imported,
        //    marker MUST NOT seal `completed = true` or `phone_completed = true`.
        let first = migrate_legacy_ledgers_once_with_dirs(
            &config_path,
            Some(&plugins_dir),
            Some(&phone_dir),
            &store,
        );
        assert!(first.recoverable_failure);
        assert!(!first.marker_written);
        assert!(first.imported_keys.iter().any(|k| k.contains("pve:lab:201")));

        let marker_path = marker_path_for_config(&config_path);
        let marker_mid: LegacyImportMarker = serde_json::from_slice(
            &std::fs::read(&marker_path).expect("read partial marker"),
        )
        .expect("parse partial marker");
        assert!(!marker_mid.completed, "must not seal completed while explicit phone dir is missing");
        assert!(marker_mid.plugins_completed);
        assert!(!marker_mid.phone_completed);

        // 2. Mount phone dir -> second run imports phone without duplicating PVE and seals complete.
        std::fs::create_dir_all(&phone_dir).expect("mount phone dir");
        std::fs::write(
            phone_dir.join("selected-device.json"),
            r#"{"id":"MOUNTED99","platform":"android"}"#,
        )
        .expect("write phone selected");
        let second = migrate_legacy_ledgers_once_with_dirs(
            &config_path,
            Some(&plugins_dir),
            Some(&phone_dir),
            &store,
        );
        assert!(!second.already_imported);
        assert!(!second.recoverable_failure);
        assert!(second.marker_written);
        assert_eq!(second.imported_keys, vec!["phone:MOUNTED99".to_owned()]);
    }
}
