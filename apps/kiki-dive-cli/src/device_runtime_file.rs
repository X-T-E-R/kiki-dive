//! Unified `run/device-ipc.runtime.json` discovery path & guard helpers delegating
//! directly to [`divekit_devices::host::DeviceRuntimeDescriptor`].
//!
//! Enables local same-user trusted host clients (such as Kiki Dive UI) to discover
//! the active `divekit-devices` sub-endpoint, protocol version, `runtime_instance`, PID,
//! and process-local `host_token` without ever storing `host_token` in `config.toml`,
//! CLI output, or diagnostic logs.

use std::io;
use std::path::{Path, PathBuf};

use uuid::Uuid;

pub use divekit_devices::host::{
    DEVICE_HOST_DISCOVERY_FILE_NAME, DEVICE_HOST_LOCK_NAME, DEVICE_RUNTIME_FILE_SCHEMA_VERSION,
    DeviceRuntimeDescriptor,
};

pub const DEVICE_RUNTIME_FILE_ENV: &str = "KIKI_DIVE_DEVICE_RUNTIME_FILE";

/// Unified on-disk JSON contract for `run/device-ipc.runtime.json` (re-exported from `divekit-devices`).
pub type DeviceIpcRuntimeDiscovery = DeviceRuntimeDescriptor;

/// Pure testable resolver for the runtime discovery file path:
/// explicit `KIKI_DIVE_DEVICE_RUNTIME_FILE` override -> `<config_dir>/run/device-ipc.runtime.json`
/// via [`divekit_contract::atomic_file::run_dir_for_config_path`].
#[must_use]
pub fn resolve_device_runtime_file_path_with_env(
    config_path: &Path,
    override_env: Option<&str>,
) -> PathBuf {
    if let Some(trimmed) = override_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(trimmed);
    }
    divekit_contract::atomic_file::run_dir_for_config_path(config_path)
        .join(DEVICE_HOST_DISCOVERY_FILE_NAME)
}

/// Resolve the runtime discovery file path for `config_path` (usually `<config_dir>/run/device-ipc.runtime.json`),
/// honoring [`DEVICE_RUNTIME_FILE_ENV`] when set to a non-empty value.
#[must_use]
pub fn resolve_device_runtime_file_path(config_path: &Path) -> PathBuf {
    let env_val = std::env::var_os(DEVICE_RUNTIME_FILE_ENV)
        .map(|raw| raw.to_string_lossy().into_owned());
    resolve_device_runtime_file_path_with_env(config_path, env_val.as_deref())
}

/// Returns an isolated `DeviceHostConfig::lock_base_path` ONLY when an explicit
/// test-isolation env override (`KIKI_DIVE_DEVICE_RUNTIME_FILE` or `RUSTCUA_LOCK_DIR`)
/// is set. Production callers leave both unset so all processes share the single
/// per-user physical domain lock.
#[must_use]
pub fn resolve_device_host_lock_base_override() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(DEVICE_RUNTIME_FILE_ENV) {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).with_file_name(DEVICE_HOST_LOCK_NAME));
        }
    }
    if let Some(raw) = std::env::var_os("RUSTCUA_LOCK_DIR") {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(DEVICE_HOST_LOCK_NAME));
        }
    }
    None
}

/// Resolve the per-user shared discovery file path via `divekit_devices::host`.
#[must_use]
pub fn resolve_per_user_discovery_file_path() -> Option<PathBuf> {
    let base = resolve_device_host_lock_base_override()
        .or_else(|| divekit_devices::host::device_host_lock_base_path().ok())?;
    Some(base.with_file_name(DEVICE_HOST_DISCOVERY_FILE_NAME))
}

/// Read the active [`DeviceRuntimeDescriptor`] for `config_path`, falling back to
/// the per-user shared discovery path when `config_path` does not own one.
#[must_use]
pub fn read_device_runtime_descriptor_for_config(
    config_path: &Path,
) -> Option<DeviceRuntimeDescriptor> {
    let rt_file = resolve_device_runtime_file_path(config_path);
    DeviceRuntimeDescriptor::read_from(&rt_file)
        .ok()
        .flatten()
        .or_else(|| {
            let shared = resolve_per_user_discovery_file_path()?;
            DeviceRuntimeDescriptor::read_from(&shared).ok().flatten()
        })
        .filter(|doc| !doc.endpoint.trim().is_empty())
}

/// RAII guard that atomically writes `run/device-ipc.runtime.json` via
/// [`DeviceRuntimeDescriptor::write_atomic`] and deterministically removes it via
/// [`DeviceRuntimeDescriptor::remove_if_instance`] when dropped.
pub struct DeviceRuntimeFileGuard {
    path: PathBuf,
    runtime_instance: Uuid,
}

impl DeviceRuntimeFileGuard {
    pub fn write_at(
        path: PathBuf,
        endpoint: &Path,
        runtime_instance: Uuid,
        host_token: &str,
    ) -> io::Result<Self> {
        let doc = DeviceRuntimeDescriptor {
            schema_version: DEVICE_RUNTIME_FILE_SCHEMA_VERSION,
            started_at_ms: divekit_devices::now_unix_ms(),
            endpoint: endpoint.to_string_lossy().into_owned(),
            transport: if cfg!(windows) {
                "named_pipe"
            } else {
                "unix_socket"
            }
            .to_owned(),
            token: None,
            host_token: (!host_token.trim().is_empty()).then(|| host_token.to_owned()),
            runtime_instance,
            pid: std::process::id(),
            protocol_version: divekit_devices::DEVICE_IPC_PROTOCOL_VERSION,
            capabilities: Vec::new(),
            config_path: None,
        };
        doc.write_atomic(&path)?;
        Ok(Self {
            path,
            runtime_instance,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DeviceRuntimeFileGuard {
    fn drop(&mut self) {
        // Fail closed on ANY read/parse error — delete ONLY when the file is proven
        // to belong to this `runtime_instance`.
        let _ = DeviceRuntimeDescriptor::remove_if_instance(&self.path, self.runtime_instance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_under_config_run_dir_and_honors_override() {
        let cfg = PathBuf::from("/tmp/profile/config.toml");
        assert_eq!(
            resolve_device_runtime_file_path_with_env(&cfg, None),
            PathBuf::from("/tmp/profile/run/device-ipc.runtime.json")
        );
        assert_eq!(
            resolve_device_runtime_file_path_with_env(&cfg, Some(" /custom/runtime.json ")),
            PathBuf::from("/custom/runtime.json")
        );
    }

    #[test]
    fn guard_writes_atomically_and_only_removes_owned_instance() {
        let dir = std::env::temp_dir().join(format!("cua-dev-rt-file-{}", Uuid::new_v4()));
        let cfg = dir.join("config.toml");
        let rt_path = resolve_device_runtime_file_path_with_env(&cfg, None);
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        let guard1 = DeviceRuntimeFileGuard::write_at(
            rt_path.clone(),
            Path::new("/tmp/ep1"),
            id1,
            "secret-tok-1",
        )
        .expect("write guard1");
        assert!(rt_path.exists());

        // Second owner takes over the discovery file; dropping guard1 must NOT delete guard2's file.
        let guard2 = DeviceRuntimeFileGuard::write_at(
            rt_path.clone(),
            Path::new("/tmp/ep2"),
            id2,
            "secret-tok-2",
        )
        .expect("write guard2");
        drop(guard1);
        assert!(rt_path.exists(), "stale guard drop must not erase newer owner's file");

        drop(guard2);
        assert!(!rt_path.exists(), "active owner drop must clean up its file");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
