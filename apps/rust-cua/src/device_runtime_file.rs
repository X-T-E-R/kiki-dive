//! Atomic `run/device-ipc.runtime.json` discovery file writer & RAII cleanup guard.
//!
//! Enables local same-user trusted host clients (such as Kiki Dive UI) to discover
//! the active `cua-devices` sub-endpoint, protocol version, `runtime_instance`, PID,
//! and process-local `host_token` without ever storing `host_token` in `deskdive.toml`,
//! CLI output, or diagnostic logs.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DEVICE_RUNTIME_FILE_SCHEMA_VERSION: u32 = 1;
pub const DEVICE_RUNTIME_FILE_ENV: &str = "KIKI_DIVE_DEVICE_RUNTIME_FILE";

/// On-disk JSON contract for `run/device-ipc.runtime.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIpcRuntimeDiscovery {
    pub schema_version: u32,
    pub endpoint: String,
    pub protocol_version: u32,
    pub runtime_instance: String,
    pub pid: u32,
    pub host_token: String,
}

impl fmt::Debug for DeviceIpcRuntimeDiscovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIpcRuntimeDiscovery")
            .field("schema_version", &self.schema_version)
            .field("endpoint", &self.endpoint)
            .field("protocol_version", &self.protocol_version)
            .field("runtime_instance", &self.runtime_instance)
            .field("pid", &self.pid)
            .field("host_token", &"[REDACTED]")
            .finish()
    }
}

/// Resolve the runtime discovery file path for `config_path` (usually `<config_dir>/run/device-ipc.runtime.json`),
/// honoring [`DEVICE_RUNTIME_FILE_ENV`] when set to a non-empty value.
#[must_use]
pub fn resolve_device_runtime_file_path(config_path: &Path) -> PathBuf {
    if let Some(raw) = std::env::var_os(DEVICE_RUNTIME_FILE_ENV) {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base_dir.join("run").join("device-ipc.runtime.json")
}

/// RAII guard that atomically writes `run/device-ipc.runtime.json` (with `0o600` on Unix)
/// and deterministically removes it when dropped (only if the file still belongs to this
/// `runtime_instance`).
pub struct DeviceRuntimeFileGuard {
    path: PathBuf,
    runtime_instance: String,
}

impl DeviceRuntimeFileGuard {
    pub fn write_for_config(
        config_path: &Path,
        endpoint: &Path,
        runtime_instance: Uuid,
        host_token: &str,
    ) -> io::Result<Self> {
        let path = resolve_device_runtime_file_path(config_path);
        Self::write_at(path, endpoint, runtime_instance, host_token)
    }

    pub fn write_at(
        path: PathBuf,
        endpoint: &Path,
        runtime_instance: Uuid,
        host_token: &str,
    ) -> io::Result<Self> {
        let instance_str = runtime_instance.to_string();
        let doc = DeviceIpcRuntimeDiscovery {
            schema_version: DEVICE_RUNTIME_FILE_SCHEMA_VERSION,
            endpoint: endpoint.to_string_lossy().into_owned(),
            protocol_version: cua_devices::DEVICE_IPC_PROTOCOL_VERSION,
            runtime_instance: instance_str.clone(),
            pid: std::process::id(),
            host_token: host_token.to_owned(),
        };
        let mut bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|e| io::Error::other(format!("serialize device-ipc.runtime.json: {e}")))?;
        bytes.push(b'\n');
        let _lock = cua_contract::atomic_file::lock_path(&path)?;
        cua_contract::atomic_file::replace_unlocked(&path, &bytes)?;
        Ok(Self {
            path,
            runtime_instance: instance_str,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DeviceRuntimeFileGuard {
    fn drop(&mut self) {
        // F10: Coordinate cleanup with publish via the shared `<path>.lock` and fail
        // closed on ANY read/parse error (e.g. a newer v2 schema written by another
        // owner) — delete ONLY when the file is proven to belong to this `runtime_instance`.
        let Ok(_lock) = cua_contract::atomic_file::lock_path(&self.path) else {
            return;
        };
        let owned_by_self = match std::fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str::<DeviceIpcRuntimeDiscovery>(&raw)
                .map(|doc| doc.runtime_instance == self.runtime_instance)
                .unwrap_or(false),
            Err(_) => false,
        };
        if owned_by_self {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
