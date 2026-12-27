//! Idempotent, read-only startup migration from legacy plugin device ledgers
//! (`kiki-uu-remote` / `kiki-v42` / `kiki-phone`) into `cua-devices`'s non-secret
//! `TomlConfigDeviceStore` (`deskdive.toml` `[targets.devices]`).
//!
//! Guarantees:
//! - Directly delegates parsing & credential filtering to
//!   `cua_devices_remote::migration::MigrationSources` and
//!   `cua_devices_android::adb::import_legacy_phone_config`.
//! - Never modifies or deletes any legacy file.
//! - Never reads, stores, or logs passwords, tokens, pairing codes, seats, or mobiles.
//! - Runs at most once per config directory (tracked via `<config_dir>/run/legacy-import.v1.json`)
//!   so a device later deleted via `LifecycleOp::Forget` is never resurrected on restart.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use cua_devices::{DeviceKind, DeviceStore, SavedDeviceRecord, TargetEndpoint};
use cua_devices_android::adb::{default_legacy_kiki_phone_dir, import_legacy_phone_config};
use cua_devices_remote::migration::{ExistingTarget, ExistingTargetCatalog, MigrationSources};
use cua_devices_remote::types::RemoteTargetKey;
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
    completed_at_ms: u64,
    imported_keys: Vec<String>,
}

fn marker_path_for_config(config_path: &Path) -> PathBuf {
    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base_dir.join("run").join("legacy-import.v1.json")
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
    rec: &cua_devices_remote::migration::MigratedTargetRecord,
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
    let _lock = match cua_contract::atomic_file::lock_path(&marker_path) {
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
                    for k in &marker.imported_keys {
                        previously_imported.insert(cua_devices::canonicalize_target_key(k));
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

    let mut summary = migrate_legacy_ledgers_from_dirs_skipping(
        plugins_dir,
        phone_dir,
        store,
        &previously_imported,
    );

    let mut merged_keys = prior_keys;
    let mut seen_merged: HashSet<String> = merged_keys
        .iter()
        .map(|k| cua_devices::canonicalize_target_key(k))
        .collect();
    for k in &summary.imported_keys {
        let canon = cua_devices::canonicalize_target_key(k);
        if seen_merged.insert(canon) {
            merged_keys.push(k.clone());
        }
    }

    // F09: Always persist already-imported keys into the marker even when another source
    // hit a recoverable I/O error (`completed: false`), so targets deleted via `Forget`
    // before the retry are NEVER resurrected while still retrying the failed source.
    if summary.recoverable_failure && summary.imported_keys.is_empty() {
        return summary;
    }

    let completed = !summary.recoverable_failure;
    let marker = LegacyImportMarker {
        schema_version: 1,
        completed,
        completed_at_ms: cua_devices::now_unix_ms(),
        imported_keys: merged_keys,
    };
    let seal_res = serde_json::to_vec_pretty(&marker)
        .map_err(|e| std::io::Error::other(format!("serialize legacy-import marker: {e}")))
        .and_then(|mut bytes| {
            bytes.push(b'\n');
            cua_contract::atomic_file::replace_unlocked(&marker_path, &bytes)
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
    let mut summary = LegacyMigrationSummary::default();
    let existing_devices = match store.load_devices() {
        Ok(devs) => devs,
        Err(err) => {
            summary.recoverable_failure = true;
            summary
                .warnings
                .push(format!("failed to load existing device store before migration: {err}"));
            return summary;
        }
    };
    let mut existing_keys: HashSet<String> = existing_devices
        .iter()
        .map(|d| cua_devices::canonicalize_target_key(&d.key))
        .collect();
    existing_keys.extend(previously_imported.iter().cloned());

    if let Some(dir) = plugins_data_dir.filter(|p| p.is_dir()) {
        match MigrationSources::load_legacy_plugins_data_dir(dir) {
            Ok(sources) => {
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
                    let canon = cua_devices::canonicalize_target_key(&saved.key);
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
                            summary.recoverable_failure = true;
                            summary
                                .warnings
                                .push(format!("failed to save migrated '{}': {err}", saved.key));
                        }
                    }
                }
            }
            Err(err) => {
                summary.recoverable_failure = true;
                summary
                    .warnings
                    .push(format!("legacy plugins-data read failed: {err}"));
            }
        }
    }

    if let Some(dir) = phone_data_dir.filter(|p| p.is_dir()) {
        let phone_import = import_legacy_phone_config(dir);
        if phone_import
            .warnings
            .iter()
            .any(|w| w.starts_with("failed reading "))
        {
            summary.recoverable_failure = true;
        }
        summary.warnings.extend(phone_import.warnings);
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
            let canon = cua_devices::canonicalize_target_key(&key);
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
                        summary.recoverable_failure = true;
                        summary
                            .warnings
                            .push(format!("failed to save migrated phone '{key}': {err}"));
                    }
                }
            }
        }
    }

    summary
}
