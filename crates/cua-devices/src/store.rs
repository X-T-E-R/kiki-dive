//! Non-secret device catalog and lightweight runtime state persistence port
//! (`DeviceStore`), plus in-memory and atomic `config.toml` implementations.
//!
//! Hard persistence invariants (63A §4.4):
//! - Embedded URI credentials (`scheme://user:pass@host`), explicit secret keys,
//!   live connection generations, and raw frames MUST NEVER be written to disk.
//! - Legitimate hostnames/addresses (e.g. `lab-node.example.org:5900`) are never
//!   rejected by generic text heuristics.
//! - Updating `[targets.devices]` in `config.toml` shares `cua_contract::atomic_file`
//!   file locking (`<path>.lock`), legacy `deskdive.toml` lossless first-write seeding,
//!   and atomic `create_new` + `sync_all` + `rename` replacement, preserving unrelated
//!   sections, comments, and unknown table columns.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use cua_contract::{PhysicalDomainKey, canonicalize_target_key};
use cua_contract::atomic_file;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

use crate::model::{DeviceError, DeviceKind, TargetEndpoint};

/// Non-secret saved device entry stored in `[targets.devices]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDeviceRecord {
    pub key: String,
    /// Actual TOML table identifier under `[targets.devices.<table_key>]` when loaded
    /// from disk (may differ from canonical `resource_id`, e.g. `workstation` vs `pve:campus:103`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_key: Option<String>,
    pub kind: DeviceKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<TargetEndpoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Legacy persisted manual-lock schema kept only for backward-compatible
/// deserialization of older `device-state.json` files (H7: never re-applied on startup).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedManualLock {
    pub domain: PhysicalDomainKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    pub updated_at_ms: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Lightweight persisted runtime preferences (`device-state.json`).
///
/// H7: Persists only harmless preferences such as `selected_by_scope`. Legacy
/// `manual_locks` and `emergency_*` fields remain `#[serde(default)]` so older
/// on-disk files deserialize cleanly without resurrecting ghost locks across restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimePersistedState {
    #[serde(default)]
    pub selected_by_scope: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub manual_locks: BTreeMap<String, PersistedManualLock>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub emergency_latched: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub emergency_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_reason: Option<String>,
}

const FORBIDDEN_PERSISTED_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "bus_token",
    "pairing_code",
    "pair_code",
    "ticket",
    "vnc_password",
    "credential",
    "credential_ref",
    "api_key",
    "apikey",
    "private_key",
    "cookie",
    "authorization",
    "live_generation",
    "connection_generation",
    "frame_bytes",
];

/// Exact RFC 3986 URI userinfo check: detects `scheme://userinfo@host...` without
/// false-positive regex guessing on ordinary domain names like `lab-node.example.org:5900`.
fn has_uri_userinfo(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    authority.contains('@')
}

pub fn reject_if_uri_userinfo(field: &str, value: &str) -> Result<(), DeviceError> {
    if has_uri_userinfo(value) {
        return Err(DeviceError::PersistenceRejected {
            reason: format!(
                "field '{field}' contains embedded URI credentials (userinfo@host) and cannot be persisted"
            ),
        });
    }
    Ok(())
}

/// Fail closed if a caller attempts to persist embedded URI credentials,
/// explicit secret/volatile metadata keys, or empty keys.
///
/// Ordinary hostnames and addresses (e.g. `lab-node.example.org:5900`) are accepted.
pub fn validate_non_secret_saved_device(record: &SavedDeviceRecord) -> Result<(), DeviceError> {
    if record.key.trim().is_empty() {
        return Err(DeviceError::PersistenceRejected {
            reason: "saved device key must not be empty".to_owned(),
        });
    }
    reject_if_uri_userinfo("key", &record.key)?;
    if let Some(table_key) = &record.table_key {
        reject_if_uri_userinfo("table_key", table_key)?;
    }
    reject_if_uri_userinfo("label", &record.label)?;
    if let Some(serial) = &record.serial {
        reject_if_uri_userinfo("serial", serial)?;
    }
    if let Some(provider) = &record.provider {
        reject_if_uri_userinfo("provider", provider)?;
    }
    if let Some(resource_id) = &record.resource_id {
        reject_if_uri_userinfo("resource_id", resource_id)?;
    }
    for (k, v) in &record.metadata {
        let lower = k.trim().to_ascii_lowercase();
        if FORBIDDEN_PERSISTED_KEYS
            .iter()
            .any(|banned| lower == *banned || lower.ends_with(&format!("_{banned}")) || lower.starts_with(&format!("{banned}_")))
        {
            return Err(DeviceError::PersistenceRejected {
                reason: format!("forbidden secret/volatile metadata key '{k}' cannot be persisted"),
            });
        }
        reject_if_uri_userinfo(k, v)?;
    }
    for ep in &record.endpoints {
        reject_if_uri_userinfo("endpoint.kind", &ep.kind)?;
        reject_if_uri_userinfo("endpoint.address", &ep.address)?;
        if let Some(ssh) = &ep.ssh_host {
            reject_if_uri_userinfo("endpoint.ssh_host", ssh)?;
        }
        if let Some(route_id) = &ep.route_id {
            reject_if_uri_userinfo("endpoint.route_id", route_id)?;
        }
    }
    Ok(())
}

/// F08: Apply the exact same structured URI userinfo rejection to `run/device-state.json`
/// (scopes, targets, manual lock causes, and emergency stop reasons).
pub fn validate_non_secret_runtime_state(state: &RuntimePersistedState) -> Result<(), DeviceError> {
    for (scope, target) in &state.selected_by_scope {
        reject_if_uri_userinfo("selected_by_scope.scope", scope)?;
        reject_if_uri_userinfo("selected_by_scope.target", target)?;
    }
    for (key, lock) in &state.manual_locks {
        reject_if_uri_userinfo("manual_locks.key", key)?;
        reject_if_uri_userinfo("manual_locks.domain", &lock.domain.display_label())?;
        if let Some(cause) = &lock.cause {
            reject_if_uri_userinfo("manual_locks.cause", cause)?;
        }
    }
    if let Some(reason) = &state.emergency_reason {
        reject_if_uri_userinfo("emergency_reason", reason)?;
    }
    Ok(())
}

/// Storage port injected into [`crate::DeviceRuntime`].
pub trait DeviceStore: Send + Sync {
    fn load_devices(&self) -> Result<Vec<SavedDeviceRecord>, DeviceError>;
    fn upsert_device(&self, record: SavedDeviceRecord) -> Result<(), DeviceError>;
    fn remove_device(&self, key: &str) -> Result<bool, DeviceError>;
    fn load_runtime_state(&self) -> Result<RuntimePersistedState, DeviceError>;
    fn save_runtime_state(&self, state: &RuntimePersistedState) -> Result<(), DeviceError>;
}

/// In-memory [`DeviceStore`] for minimal Rust consumers and isolated tests.
#[derive(Default)]
pub struct MemoryDeviceStore {
    devices: RwLock<BTreeMap<String, SavedDeviceRecord>>,
    runtime_state: RwLock<RuntimePersistedState>,
}

impl MemoryDeviceStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl DeviceStore for MemoryDeviceStore {
    fn load_devices(&self) -> Result<Vec<SavedDeviceRecord>, DeviceError> {
        Ok(self.devices.read().values().cloned().collect())
    }

    fn upsert_device(&self, record: SavedDeviceRecord) -> Result<(), DeviceError> {
        validate_non_secret_saved_device(&record)?;
        self.devices.write().insert(record.key.clone(), record);
        Ok(())
    }

    fn remove_device(&self, key: &str) -> Result<bool, DeviceError> {
        let canonical = canonicalize_target_key(key);
        let mut guard = self.devices.write();
        if guard.remove(key).is_some() {
            return Ok(true);
        }
        let matched = guard
            .iter()
            .find(|(_, r)| {
                canonicalize_target_key(&r.key) == canonical
                    || r.resource_id
                        .as_deref()
                        .is_some_and(|rid| canonicalize_target_key(rid) == canonical)
                    || r.table_key.as_deref() == Some(key)
            })
            .map(|(k, _)| k.clone());
        Ok(matched.is_some_and(|k| guard.remove(&k).is_some()))
    }

    fn load_runtime_state(&self) -> Result<RuntimePersistedState, DeviceError> {
        Ok(self.runtime_state.read().clone())
    }

    fn save_runtime_state(&self, state: &RuntimePersistedState) -> Result<(), DeviceError> {
        validate_non_secret_runtime_state(state)?;
        *self.runtime_state.write() = state.clone();
        Ok(())
    }
}

/// Atomic file-backed [`DeviceStore`] compatible with Form B's `config.toml`
/// `[targets.devices]` section (with read-only fallback and lossless first-write
/// migration from legacy `deskdive.toml`) plus a sibling lightweight JSON state
/// file for scope selections, persistent manual human locks, and latched
/// emergency stop.
pub struct TomlConfigDeviceStore {
    config_path: PathBuf,
    state_path: PathBuf,
    io_lock: parking_lot::Mutex<()>,
}

impl TomlConfigDeviceStore {
    #[must_use]
    pub fn new(config_path: PathBuf, state_path: PathBuf) -> Self {
        Self {
            config_path,
            state_path,
            io_lock: parking_lot::Mutex::new(()),
        }
    }

    /// Derive default sibling state path `<config_dir>/run/device-state.json`.
    #[must_use]
    pub fn for_config_path(config_path: PathBuf) -> Self {
        let state_path = config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("run")
            .join("device-state.json");
        Self::new(config_path, state_path)
    }

    /// Parse TOML and preserve the original `toml_edit` parse diagnostics for local troubleshooting.
    fn parse_toml(source: &str, path: &Path) -> Result<DocumentMut, DeviceError> {
        source.parse::<DocumentMut>().map_err(|err| DeviceError::AdapterFailure {
            message: format!("invalid TOML syntax in {}: {err}", path.display()),
        })
    }

    fn toml_kind_str(kind: DeviceKind) -> Result<&'static str, DeviceError> {
        match kind {
            DeviceKind::AndroidPhone => Ok("android"),
            DeviceKind::UuRemote | DeviceKind::PveVm | DeviceKind::VncDesktop => Ok("remote"),
            DeviceKind::V42Desktop => Ok("isolated"),
            DeviceKind::LocalDisplay | DeviceKind::LocalWindow => {
                Err(DeviceError::PersistenceRejected {
                    reason: format!(
                        "dynamic local target kind {:?} is discovered at runtime and cannot be persisted into config.toml",
                        kind
                    ),
                })
            }
        }
    }

    fn from_toml_kind(raw: &str, key: &str, provider: Option<&str>) -> DeviceKind {
        match raw {
            "android" => DeviceKind::AndroidPhone,
            "isolated" => DeviceKind::V42Desktop,
            "local_display" => DeviceKind::LocalDisplay,
            "local_window" => DeviceKind::LocalWindow,
            _ => {
                let lower = key.to_ascii_lowercase();
                if lower.starts_with("pve:") || provider == Some("pve") {
                    DeviceKind::PveVm
                } else if lower.starts_with("vnc:") || provider == Some("vnc") {
                    DeviceKind::VncDesktop
                } else if lower.starts_with("v42:") || provider == Some("v42") {
                    DeviceKind::V42Desktop
                } else if lower.starts_with("phone:") || lower.starts_with("android:") {
                    DeviceKind::AndroidPhone
                } else if lower.starts_with("local:window:") {
                    DeviceKind::LocalWindow
                } else if lower.starts_with("local:") {
                    DeviceKind::LocalDisplay
                } else {
                    DeviceKind::UuRemote
                }
            }
        }
    }

    fn find_matching_table_key(
        devices_tbl: &dyn toml_edit::TableLike,
        target_key: &str,
        preferred_table_key: Option<&str>,
    ) -> Option<String> {
        if let Some(tk) = preferred_table_key
            && devices_tbl.get(tk).is_some()
        {
            return Some(tk.to_owned());
        }
        if devices_tbl.get(target_key).is_some() {
            return Some(target_key.to_owned());
        }
        let canonical = canonicalize_target_key(target_key);
        for (id, item) in devices_tbl.iter() {
            if canonicalize_target_key(id) == canonical {
                return Some(id.to_owned());
            }
            if let Some(tbl) = item.as_table_like() {
                if let Some(rid) = tbl.get("resource_id").and_then(Item::as_str)
                    && canonicalize_target_key(rid) == canonical
                {
                    return Some(id.to_owned());
                }
                if tbl.get("kind").and_then(Item::as_str) == Some("android")
                    && let Some(serial) = tbl.get("serial").and_then(Item::as_str)
                    && canonicalize_target_key(&format!("phone:{serial}")) == canonical
                {
                    return Some(id.to_owned());
                }
            }
        }
        None
    }

    /// Reads the target `config_path` under an active file lock, falling back read-only
    /// to a readable legacy seed (such as sibling `deskdive.toml`) when `config.toml`
    /// does not exist yet so first device writes never create a bare `config.toml`
    /// that shadows existing settings.
    fn read_source_locked(&self) -> Result<Option<(String, PathBuf)>, DeviceError> {
        match fs::read_to_string(&self.config_path) {
            Ok(s) => Ok(Some((s, self.config_path.clone()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some((legacy_path, true)) =
                    atomic_file::resolve_readable_config_path(&self.config_path)
                {
                    let s = fs::read_to_string(&legacy_path).map_err(|err| {
                        DeviceError::AdapterFailure {
                            message: format!("read {}: {err}", legacy_path.display()),
                        }
                    })?;
                    Ok(Some((s, legacy_path)))
                } else {
                    Ok(None)
                }
            }
            Err(e) => Err(DeviceError::AdapterFailure {
                message: format!("read {}: {e}", self.config_path.display()),
            }),
        }
    }
}

impl DeviceStore for TomlConfigDeviceStore {
    fn load_devices(&self) -> Result<Vec<SavedDeviceRecord>, DeviceError> {
        let _guard = self.io_lock.lock();
        let _file_lock = atomic_file::lock_path(&self.config_path).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("lock {}: {e}", self.config_path.display()),
            }
        })?;
        let Some((source, source_path)) = self.read_source_locked()? else {
            return Ok(Vec::new());
        };
        let doc = Self::parse_toml(&source, &source_path)?;
        let Some(devices_tbl) = doc
            .get("targets")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("devices"))
            .and_then(Item::as_table_like)
        else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (id, item) in devices_tbl.iter() {
            let Some(tbl) = item.as_table_like() else {
                continue;
            };
            let raw_kind = tbl.get("kind").and_then(Item::as_str).unwrap_or("remote");
            let label = tbl
                .get("label")
                .and_then(Item::as_str)
                .unwrap_or(id)
                .to_owned();
            let serial = tbl
                .get("serial")
                .and_then(Item::as_str)
                .map(str::to_owned);
            let provider = tbl
                .get("provider")
                .and_then(Item::as_str)
                .map(str::to_owned);
            let resource_id = tbl
                .get("resource_id")
                .and_then(Item::as_str)
                .map(str::to_owned);
            let key = resource_id
                .clone()
                .or_else(|| {
                    if raw_kind == "android" {
                        serial.as_ref().map(|s| format!("phone:{s}"))
                    } else {
                        serial.clone()
                    }
                })
                .unwrap_or_else(|| id.to_owned());
            let kind = Self::from_toml_kind(raw_kind, &key, provider.as_deref());
            let mut endpoints = Vec::new();
            if let Some(addr) = tbl.get("address").and_then(Item::as_str) {
                endpoints.push(TargetEndpoint {
                    kind: raw_kind.to_owned(),
                    address: addr.to_owned(),
                    ssh_host: tbl
                        .get("ssh_host")
                        .and_then(Item::as_str)
                        .map(str::to_owned),
                    route_id: tbl
                        .get("route_id")
                        .and_then(Item::as_str)
                        .map(str::to_owned),
                });
            }
            if let Some(arr_tables) = tbl.get("endpoints").and_then(Item::as_array_of_tables) {
                for ep_tbl in arr_tables.iter() {
                    if let Some(addr) = ep_tbl.get("address").and_then(Item::as_str) {
                        endpoints.push(TargetEndpoint {
                            kind: ep_tbl
                                .get("kind")
                                .and_then(Item::as_str)
                                .unwrap_or(raw_kind)
                                .to_owned(),
                            address: addr.to_owned(),
                            ssh_host: ep_tbl
                                .get("ssh_host")
                                .and_then(Item::as_str)
                                .map(str::to_owned),
                            route_id: ep_tbl
                                .get("route_id")
                                .and_then(Item::as_str)
                                .map(str::to_owned),
                        });
                    }
                }
            }
            if let Some(extra) = tbl.get("extra_endpoints").and_then(Item::as_array) {
                for item in extra.iter() {
                    if let Some(inline) = item.as_inline_table()
                        && let Some(addr) = inline.get("address").and_then(Value::as_str)
                    {
                        endpoints.push(TargetEndpoint {
                            kind: inline
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or(raw_kind)
                                .to_owned(),
                            address: addr.to_owned(),
                            ssh_host: inline
                                .get("ssh_host")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            route_id: inline
                                .get("route_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        });
                    }
                }
            }
            let mut metadata = BTreeMap::new();
            if let Some(meta_tbl) = tbl.get("metadata").and_then(Item::as_table_like) {
                for (mk, mitem) in meta_tbl.iter() {
                    let Some(val) = mitem.as_value() else {
                        continue;
                    };
                    let rendered = if let Some(s) = val.as_str() {
                        s.to_owned()
                    } else if let Some(b) = val.as_bool() {
                        b.to_string()
                    } else if let Some(n) = val.as_integer() {
                        n.to_string()
                    } else if let Some(f) = val.as_float() {
                        f.to_string()
                    } else if let Some(arr) = val.as_array() {
                        arr.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    } else {
                        continue;
                    };
                    metadata.insert(mk.to_owned(), rendered);
                }
            }
            out.push(SavedDeviceRecord {
                key,
                table_key: Some(id.to_owned()),
                kind,
                label,
                serial,
                provider,
                resource_id,
                endpoints,
                metadata,
            });
        }
        Ok(out)
    }

    fn upsert_device(&self, record: SavedDeviceRecord) -> Result<(), DeviceError> {
        validate_non_secret_saved_device(&record)?;
        let _guard = self.io_lock.lock();
        let _file_lock = atomic_file::lock_path(&self.config_path).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("lock {}: {e}", self.config_path.display()),
            }
        })?;
        let (source, source_path) = match self.read_source_locked()? {
            Some(found) => found,
            None => ("version = 1\n".to_owned(), self.config_path.clone()),
        };
        let mut doc = Self::parse_toml(&source, &source_path)?;
        let targets_tbl = doc
            .entry("targets")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: "[targets] in config is not a table".to_owned(),
            })?;
        if targets_tbl.get("devices").is_none() {
            targets_tbl.insert("devices", Item::Table(Table::new()));
        }
        let devices_tbl = targets_tbl
            .get_mut("devices")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: "[targets.devices] in config is not a table".to_owned(),
            })?;

        let target_table_key = Self::find_matching_table_key(
            devices_tbl,
            &record.key,
            record.table_key.as_deref(),
        )
        .unwrap_or_else(|| {
            record
                .table_key
                .clone()
                .unwrap_or_else(|| record.key.clone())
        });

        // Edit in-place when table already exists so unrelated user columns & comments stay intact.
        if devices_tbl.get(&target_table_key).is_none() {
            devices_tbl.insert(&target_table_key, Item::Table(Table::new()));
        }
        let entry = devices_tbl
            .get_mut(&target_table_key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: format!("[targets.devices.{target_table_key}] is not a table"),
            })?;

        let toml_kind = Self::toml_kind_str(record.kind)?;
        entry.insert("kind", Item::Value(Value::from(toml_kind)));
        entry.insert("label", Item::Value(Value::from(record.label.as_str())));
        if let Some(serial) = &record.serial {
            entry.insert("serial", Item::Value(Value::from(serial.as_str())));
        } else {
            entry.remove("serial");
        }
        if let Some(provider) = &record.provider {
            entry.insert("provider", Item::Value(Value::from(provider.as_str())));
        } else {
            entry.remove("provider");
        }
        entry.insert(
            "resource_id",
            Item::Value(Value::from(
                record.resource_id.as_deref().unwrap_or(record.key.as_str()),
            )),
        );
        if let Some(ep) = record.endpoints.first() {
            entry.insert("address", Item::Value(Value::from(ep.address.as_str())));
            if let Some(ssh) = &ep.ssh_host {
                entry.insert("ssh_host", Item::Value(Value::from(ssh.as_str())));
            } else {
                entry.remove("ssh_host");
            }
            if let Some(route_id) = &ep.route_id {
                entry.insert("route_id", Item::Value(Value::from(route_id.as_str())));
            } else {
                entry.remove("route_id");
            }
        } else {
            entry.remove("address");
            entry.remove("ssh_host");
            entry.remove("route_id");
        }
        // F09: Always sync secondary routes cleanly so removing extra endpoints
        // deletes stale `extra_endpoints` / `endpoints` entries instead of resurrecting them.
        entry.remove("endpoints");
        if record.endpoints.len() > 1 {
            let mut arr = Array::new();
            for ep in &record.endpoints[1..] {
                let mut tbl = InlineTable::new();
                tbl.insert("kind", Value::from(ep.kind.as_str()));
                tbl.insert("address", Value::from(ep.address.as_str()));
                if let Some(ssh) = &ep.ssh_host {
                    tbl.insert("ssh_host", Value::from(ssh.as_str()));
                }
                if let Some(route_id) = &ep.route_id {
                    tbl.insert("route_id", Value::from(route_id.as_str()));
                }
                arr.push(Value::InlineTable(tbl));
            }
            entry.insert("extra_endpoints", Item::Value(Value::Array(arr)));
        } else {
            entry.remove("extra_endpoints");
        }
        if !record.metadata.is_empty() {
            let mut meta_tbl = Table::new();
            for (mk, mv) in &record.metadata {
                meta_tbl.insert(mk, Item::Value(Value::from(mv.as_str())));
            }
            entry.insert("metadata", Item::Table(meta_tbl));
        } else {
            entry.remove("metadata");
        }

        atomic_file::replace_unlocked(&self.config_path, doc.to_string().as_bytes()).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("atomic replace {}: {e}", self.config_path.display()),
            }
        })
    }

    fn remove_device(&self, key: &str) -> Result<bool, DeviceError> {
        let _guard = self.io_lock.lock();
        let _file_lock = atomic_file::lock_path(&self.config_path).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("lock {}: {e}", self.config_path.display()),
            }
        })?;
        let Some((source, source_path)) = self.read_source_locked()? else {
            return Ok(false);
        };
        let mut doc = Self::parse_toml(&source, &source_path)?;
        let Some(devices_tbl) = doc
            .get_mut("targets")
            .and_then(Item::as_table_like_mut)
            .and_then(|t| t.get_mut("devices"))
            .and_then(Item::as_table_like_mut)
        else {
            return Ok(false);
        };
        let Some(actual_table_key) = Self::find_matching_table_key(devices_tbl, key, None) else {
            return Ok(false);
        };
        let removed = devices_tbl.remove(&actual_table_key).is_some();
        if removed {
            atomic_file::replace_unlocked(&self.config_path, doc.to_string().as_bytes()).map_err(
                |e| DeviceError::AdapterFailure {
                    message: format!("atomic replace {}: {e}", self.config_path.display()),
                },
            )?;
        }
        Ok(removed)
    }

    fn load_runtime_state(&self) -> Result<RuntimePersistedState, DeviceError> {
        let _guard = self.io_lock.lock();
        let _file_lock = atomic_file::lock_path(&self.state_path).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("lock {}: {e}", self.state_path.display()),
            }
        })?;
        let bytes = match fs::read(&self.state_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RuntimePersistedState::default());
            }
            Err(e) => {
                return Err(DeviceError::AdapterFailure {
                    message: format!("read {}: {e}", self.state_path.display()),
                });
            }
        };
        serde_json::from_slice(&bytes).map_err(|e| DeviceError::AdapterFailure {
            message: format!("parse {}: {e}", self.state_path.display()),
        })
    }

    fn save_runtime_state(&self, state: &RuntimePersistedState) -> Result<(), DeviceError> {
        validate_non_secret_runtime_state(state)?;
        let _guard = self.io_lock.lock();
        let _file_lock = atomic_file::lock_path(&self.state_path).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("lock {}: {e}", self.state_path.display()),
            }
        })?;
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| DeviceError::AdapterFailure {
            message: format!("serialize runtime state: {e}"),
        })?;
        atomic_file::replace_unlocked(&self.state_path, &bytes).map_err(|e| {
            DeviceError::AdapterFailure {
                message: format!("atomic replace {}: {e}", self.state_path.display()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vnc(key: &str, label: &str, addr: &str) -> SavedDeviceRecord {
        SavedDeviceRecord {
            key: key.to_owned(),
            table_key: None,
            kind: DeviceKind::VncDesktop,
            label: label.to_owned(),
            serial: None,
            provider: Some("vnc".to_owned()),
            resource_id: Some(key.to_owned()),
            endpoints: vec![TargetEndpoint {
                kind: "remote".to_owned(),
                address: addr.to_owned(),
                ssh_host: None,
                route_id: None,
            }],
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn toml_device_store_losslessly_migrates_legacy_deskdive_toml_and_guards_corrupt() {
        let legacy_raw = concat!(
            "# top device store comment\n",
            "version = 1\n",
            "custom_flag = \"keep-verbatim\"\n",
            "\n",
            "[control.coexistence]\n",
            "# deadband note\n",
            "deadband_px = 18\n",
            "\n",
            "[targets.devices.lab_old]\n",
            "kind = \"remote\"\n",
            "provider = \"vnc\"\n",
            "resource_id = \"vnc:lab_old\"\n",
            "label = \"Lab Old\"\n",
            "address = \"10.0.0.10:5900\"\n",
        );

        // 1. Read-only fallback + lossless upsert migration from deskdive.toml -> config.toml.
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy_path = dir.path().join("deskdive.toml");
        let config_path = dir.path().join("config.toml");
        let state_path = dir.path().join("device-state.json");
        fs::write(&legacy_path, legacy_raw).expect("seed deskdive.toml");

        let store = TomlConfigDeviceStore::new(config_path.clone(), state_path);
        let initial = store.load_devices().expect("load from legacy");
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].key, "vnc:lab_old");
        assert!(!config_path.exists(), "read-only load must not create config.toml");

        store
            .upsert_device(sample_vnc("vnc:lab_new", "Lab New", "10.0.0.20:5900"))
            .expect("upsert migrates into config.toml");
        assert!(config_path.exists());
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("legacy untouched"),
            legacy_raw
        );
        let written = fs::read_to_string(&config_path).expect("read config.toml");
        assert!(written.contains("# top device store comment"), "{written}");
        assert!(written.contains("custom_flag = \"keep-verbatim\""), "{written}");
        assert!(written.contains("# deadband note"), "{written}");
        assert!(written.contains("deadband_px = 18"), "{written}");
        let reloaded = store.load_devices().expect("reload from config.toml");
        assert_eq!(reloaded.len(), 2);
        assert!(reloaded.iter().any(|d| d.key == "vnc:lab_old"));
        assert!(reloaded.iter().any(|d| d.key == "vnc:lab_new"));

        // 2. remove_device on legacy-only directory migrates losslessly without wiping settings.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let legacy2 = dir2.path().join("deskdive.toml");
        let config2 = dir2.path().join("config.toml");
        fs::write(&legacy2, legacy_raw).expect("seed deskdive2");
        let store2 = TomlConfigDeviceStore::new(config2.clone(), dir2.path().join("state.json"));
        assert!(store2.remove_device("vnc:lab_old").expect("remove legacy device"));
        assert_eq!(fs::read_to_string(&legacy2).expect("legacy2 intact"), legacy_raw);
        let written2 = fs::read_to_string(&config2).expect("read config2");
        assert!(written2.contains("custom_flag = \"keep-verbatim\""), "{written2}");
        assert!(written2.contains("deadband_px = 18"), "{written2}");
        assert!(store2.load_devices().expect("empty after remove").is_empty());

        // 3. Corrupt legacy deskdive.toml errors and refuses to create a shadowing config.toml.
        let dir3 = tempfile::tempdir().expect("tempdir3");
        let legacy3 = dir3.path().join("deskdive.toml");
        let config3 = dir3.path().join("config.toml");
        fs::write(&legacy3, "version = 1\n[targets.devices\nbroken = true\n")
            .expect("seed corrupt");
        let store3 = TomlConfigDeviceStore::new(config3.clone(), dir3.path().join("state.json"));
        assert!(store3.load_devices().is_err());
        assert!(
            store3
                .upsert_device(sample_vnc("vnc:lab_new", "Lab New", "10.0.0.20:5900"))
                .is_err()
        );
        assert!(!config3.exists(), "corrupt legacy seed must not create config.toml");
    }
}
