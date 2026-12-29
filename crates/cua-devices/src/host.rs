//! Model-free device host shared by the resident, embedded hosts and IPC clients.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use cua_contract::atomic_file::{self, lock_path, replace_unlocked, try_lock_path};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

#[cfg(feature = "ipc")]
use crate::ipc::{
    DeviceIpcClient, DeviceIpcRequest, DeviceIpcResponse, DeviceIpcServer, default_device_ipc_endpoint,
    dispatch_oneshot,
};
#[cfg(feature = "ipc")]
use crate::model::{DEVICE_IPC_PROTOCOL_VERSION, now_unix_ms};
use crate::model::{DeviceError, RuntimeConfig};
use crate::runtime::DeviceRuntime;

pub const DEVICE_HOST_LOCK_NAME: &str = "device-host";
pub const DEVICE_HOST_DISCOVERY_FILE_NAME: &str = "device-ipc.runtime.json";
pub const DEVICE_RUNTIME_FILE_SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    DEVICE_RUNTIME_FILE_SCHEMA_VERSION
}

/// The physical domain belongs to the OS user, not a config profile or working directory.
pub fn device_host_lock_base_path() -> io::Result<PathBuf> {
    let home = atomic_file::default_config_dir_with(None, None, std::env::home_dir())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home for device host lock"))?;
    Ok(home.join("run").join(DEVICE_HOST_LOCK_NAME))
}

/// Never unlink the advisory lock: replacing its inode would allow two owners.
#[derive(Debug)]
pub struct DeviceHostLock {
    lock_file_path: PathBuf,
    _file: File,
}

impl DeviceHostLock {
    pub fn try_acquire(base_path: &Path) -> io::Result<Option<Self>> {
        Ok(try_lock_path(base_path)?.map(|file| Self {
            lock_file_path: atomic_file::sibling(base_path, "lock"),
            _file: file,
        }))
    }

    #[must_use]
    pub fn lock_file_path(&self) -> &Path {
        &self.lock_file_path
    }
}

/// Compatible with the resident's six-field v1 `device-ipc.runtime.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRuntimeDescriptor {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub started_at_ms: u64,
    pub endpoint: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub host_token: Option<String>,
    pub runtime_instance: Uuid,
    pub pid: u32,
    pub protocol_version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub config_path: Option<String>,
}

impl std::fmt::Debug for DeviceRuntimeDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceRuntimeDescriptor")
            .field("schema_version", &self.schema_version)
            .field("protocol_version", &self.protocol_version)
            .field("endpoint", &self.endpoint)
            .field("transport", &self.transport)
            .field("runtime_instance", &self.runtime_instance)
            .field("pid", &self.pid)
            .field("config_path", &self.config_path)
            .field("capabilities", &self.capabilities)
            .field("started_at_ms", &self.started_at_ms)
            .finish_non_exhaustive()
    }
}

impl DeviceRuntimeDescriptor {
    pub fn write_atomic(&self, path: &Path) -> io::Result<()> {
        let _guard = lock_path(path)?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        replace_unlocked(path, &bytes)
    }

    pub fn read_from(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn remove_if_instance(path: &Path, expected_instance: Uuid) -> io::Result<bool> {
        let _guard = lock_path(path)?;
        if Self::read_from(path)?.is_some_and(|doc| doc.runtime_instance == expected_instance) {
            std::fs::remove_file(path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[derive(Clone)]
pub struct DeviceHostConfig {
    pub runtime_instance: Uuid,
    /// Explicit isolated physical domain, e.g. a simulated backend in a test directory.
    /// Production callers leave this unset regardless of the config directory.
    pub lock_base_path: Option<PathBuf>,
    /// Optional additional resident discovery path, besides the per-user path.
    pub discovery_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    /// Remove the matching resident slot after adapter shutdown, before unlocking.
    pub on_owner_dispose: Option<Arc<dyn Fn(Uuid) + Send + Sync>>,
    #[cfg(feature = "ipc")]
    pub ipc_endpoint: Option<String>,
    #[cfg(feature = "ipc")]
    pub host_token: Option<String>,
    #[cfg(feature = "ipc")]
    pub extra_capabilities: Vec<String>,
    #[cfg(feature = "ipc")]
    pub required_capabilities: Vec<String>,
    #[cfg(feature = "ipc")]
    pub attach_timeout: std::time::Duration,
    pub runtime_config: RuntimeConfig,
}

impl std::fmt::Debug for DeviceHostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceHostConfig")
            .field("runtime_instance", &self.runtime_instance)
            .field("lock_base_path", &self.lock_base_path)
            .field("discovery_path", &self.discovery_path)
            .field("config_path", &self.config_path)
            .field("runtime_config", &self.runtime_config)
            .finish_non_exhaustive()
    }
}

impl Default for DeviceHostConfig {
    fn default() -> Self {
        Self {
            runtime_instance: Uuid::new_v4(),
            lock_base_path: None,
            discovery_path: None,
            config_path: None,
            on_owner_dispose: None,
            #[cfg(feature = "ipc")]
            ipc_endpoint: None,
            #[cfg(feature = "ipc")]
            host_token: None,
            #[cfg(feature = "ipc")]
            extra_capabilities: Vec::new(),
            #[cfg(feature = "ipc")]
            required_capabilities: Vec::new(),
            #[cfg(feature = "ipc")]
            attach_timeout: crate::ipc::DEVICE_IPC_TIMEOUT,
            runtime_config: RuntimeConfig::default(),
        }
    }
}

impl DeviceHostConfig {
    fn lock_base(&self) -> Result<PathBuf, DeviceError> {
        self.lock_base_path
            .clone()
            .map_or_else(device_host_lock_base_path, Ok)
            .map_err(persistence_error)
    }

    fn discovery_paths(&self, base: &Path) -> Vec<PathBuf> {
        let mut paths = vec![base.with_file_name(DEVICE_HOST_DISCOVERY_FILE_NAME)];
        let resident = self.discovery_path.clone().or_else(|| {
            self.config_path.as_deref().map(|config| {
                atomic_file::run_dir_for_config_path(config).join(DEVICE_HOST_DISCOVERY_FILE_NAME)
            })
        });
        if let Some(path) = resident
            && path != paths[0]
        {
            paths.push(path);
        }
        paths
    }
}

fn persistence_error(err: io::Error) -> DeviceError {
    DeviceError::PersistenceRejected {
        reason: err.to_string(),
    }
}

fn busy(base: &Path) -> DeviceError {
    DeviceError::ResourceBusy {
        detail: format!("device host '{}' is owned or not yet published", base.display()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceHostMode {
    Owned,
    #[cfg(feature = "ipc")]
    Attached,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceHostDisposeReport {
    pub already_disposed: bool,
    pub ipc_stopped: bool,
    pub discovery_removed: bool,
    pub lock_released: bool,
    pub adapter_errors: Vec<String>,
}

struct OwnedResources {
    ipc_cancel: CancellationToken,
    ipc_task: Option<JoinHandle<io::Result<()>>>,
    published: Vec<PathBuf>,
    on_owner_dispose: Option<Arc<dyn Fn(Uuid) + Send + Sync>>,
    lock: DeviceHostLock,
}

enum HostInner {
    Owned {
        runtime: Arc<DeviceRuntime>,
        #[cfg(feature = "ipc")]
        extra_capabilities: Vec<String>,
        resources: Mutex<Option<OwnedResources>>,
    },
    #[cfg(feature = "ipc")]
    Attached(DeviceIpcClient),
}

type Shutdown = Shared<BoxFuture<'static, DeviceHostDisposeReport>>;

pub struct DeviceHost {
    runtime_instance: Uuid,
    discovery: Option<DeviceRuntimeDescriptor>,
    inner: HostInner,
    stopped: AtomicBool,
    calls: TaskTracker,
    shutdown: OnceLock<Shutdown>,
}

impl std::fmt::Debug for DeviceHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceHost")
            .field("mode", &self.mode())
            .field("runtime_instance", &self.runtime_instance)
            .field("disposed", &self.is_disposed())
            .finish()
    }
}

impl DeviceHost {
    fn new(runtime_instance: Uuid, discovery: Option<DeviceRuntimeDescriptor>, inner: HostInner) -> Self {
        Self {
            runtime_instance,
            discovery,
            inner,
            stopped: AtomicBool::new(false),
            calls: TaskTracker::new(),
            shutdown: OnceLock::new(),
        }
    }

    /// Explicit in-process ownership without an IPC listener. A published peer
    /// needs the async attach path, even when it predates the physical lock.
    pub fn open_owned(runtime: Arc<DeviceRuntime>, config: DeviceHostConfig) -> Result<Self, DeviceError> {
        let base = config.lock_base()?;
        let lock = DeviceHostLock::try_acquire(&base)
            .map_err(persistence_error)?
            .ok_or_else(|| busy(&base))?;
        for path in config.discovery_paths(&base) {
            if path.try_exists().map_err(persistence_error)? {
                return Err(busy(&base));
            }
        }
        Ok(Self::new(
            runtime.runtime_instance(),
            None,
            HostInner::Owned {
                runtime,
                #[cfg(feature = "ipc")]
                extra_capabilities: config.extra_capabilities,
                resources: Mutex::new(Some(OwnedResources {
                    ipc_cancel: CancellationToken::new(),
                    ipc_task: None,
                    published: Vec::new(),
                    on_owner_dispose: config.on_owner_dispose,
                    lock,
                })),
            },
        ))
    }

    #[cfg(feature = "ipc")]
    pub async fn start_owned_with_ipc(
        runtime: Arc<DeviceRuntime>,
        config: DeviceHostConfig,
    ) -> Result<Self, DeviceError> {
        let host = Self::open_or_attach(|_, _| runtime, config).await?;
        if host.mode() == DeviceHostMode::Attached {
            return Err(DeviceError::ResourceBusy {
                detail: "device host already active".into(),
            });
        }
        Ok(host)
    }

    /// Build only after acquiring the per-user domain and excluding a live legacy
    /// v1 endpoint. The closure may inject an existing shared runtime/arbiter.
    #[cfg(feature = "ipc")]
    pub async fn open_or_attach<F>(build_runtime: F, config: DeviceHostConfig) -> Result<Self, DeviceError>
    where
        F: FnOnce(Uuid, RuntimeConfig) -> Arc<DeviceRuntime>,
    {
        let base = config.lock_base()?;
        let lock = DeviceHostLock::try_acquire(&base).map_err(persistence_error)?;
        let paths = config.discovery_paths(&base);
        for path in &paths {
            let Some(mut doc) = DeviceRuntimeDescriptor::read_from(path).map_err(persistence_error)? else {
                continue;
            };
            if doc.schema_version != DEVICE_RUNTIME_FILE_SCHEMA_VERSION {
                return Err(DeviceError::InvalidRequest {
                    message: format!("unsupported device discovery schema {}", doc.schema_version),
                });
            }
            if doc.protocol_version != DEVICE_IPC_PROTOCOL_VERSION {
                return Err(DeviceError::ProtocolVersionMismatch {
                    client_version: DEVICE_IPC_PROTOCOL_VERSION,
                    server_version: doc.protocol_version,
                });
            }
            let mut client = DeviceIpcClient::new(&doc.endpoint).with_timeout(config.attach_timeout);
            if let Some(token) = &doc.host_token {
                client = client.with_host_token(token);
            }
            let hello = DeviceIpcRequest::Handshake {
                client_name: "device-host-attached".into(),
                required_capabilities: config.required_capabilities.clone(),
            };
            let ack = match client.exchange(hello).await {
                Ok(DeviceIpcResponse::HandshakeAck(ack)) => ack,
                Ok(DeviceIpcResponse::Error(err)) => return Err(err),
                Ok(_) => {
                    return Err(DeviceError::InvalidRequest {
                        message: "expected device handshake".into(),
                    });
                }
                Err(err)
                    if lock.is_some()
                        && matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(DeviceError::TransportBeforeDispatch {
                        message: err.to_string(),
                    });
                }
            };
            if ack.protocol_version != doc.protocol_version {
                return Err(DeviceError::ProtocolVersionMismatch {
                    client_version: doc.protocol_version,
                    server_version: ack.protocol_version,
                });
            }
            if ack.runtime_instance != doc.runtime_instance {
                return Err(DeviceError::StaleObservation {
                    reason: "discovery and live runtime instances differ".into(),
                });
            }
            for capability in config.required_capabilities.iter().chain(&doc.capabilities) {
                if !ack.capabilities.contains(capability) {
                    return Err(DeviceError::UnsupportedCapability {
                        capability: capability.clone(),
                    });
                }
            }
            client.pin_instance(&ack);
            doc.capabilities = ack.capabilities;
            return Ok(Self::new(
                ack.runtime_instance,
                Some(doc),
                HostInner::Attached(client.with_timeout(crate::ipc::DEVICE_IPC_TIMEOUT)),
            ));
        }
        let lock = lock.ok_or_else(|| busy(&base))?;
        let runtime = build_runtime(config.runtime_instance, config.runtime_config);
        let instance = runtime.runtime_instance();
        let endpoint = config
            .ipc_endpoint
            .map(PathBuf::from)
            .unwrap_or_else(default_device_ipc_endpoint);
        let cancel = CancellationToken::new();
        let mut server = DeviceIpcServer::new(endpoint.clone(), runtime.clone(), cancel.clone())
            .with_extra_capabilities(config.extra_capabilities.clone());
        if let Some(token) = config.host_token {
            server = server.with_host_control_token(token);
        }
        let descriptor = DeviceRuntimeDescriptor {
            schema_version: DEVICE_RUNTIME_FILE_SCHEMA_VERSION,
            started_at_ms: now_unix_ms(),
            endpoint: endpoint.to_string_lossy().into_owned(),
            transport: if cfg!(windows) { "named_pipe" } else { "unix_socket" }.into(),
            token: None,
            host_token: Some(server.host_control_token().to_owned()),
            runtime_instance: instance,
            pid: std::process::id(),
            protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
            capabilities: server.capabilities(),
            config_path: config.config_path.map(|p| p.to_string_lossy().into_owned()),
        };
        let task = match server.spawn() {
            Ok(task) => task,
            Err(err) => {
                let errors = runtime.shutdown_all_adapters().await;
                if let Some(clear) = config.on_owner_dispose {
                    clear(instance);
                }
                return Err(DeviceError::AdapterFailure {
                    message: format!(
                        "binding device IPC {}: {err}; cleanup errors: {errors:?}",
                        endpoint.display()
                    ),
                });
            }
        };
        let host = Self::new(
            instance,
            Some(descriptor.clone()),
            HostInner::Owned {
                runtime,
                extra_capabilities: config.extra_capabilities,
                resources: Mutex::new(Some(OwnedResources {
                    ipc_cancel: cancel,
                    ipc_task: Some(task),
                    published: paths.clone(),
                    on_owner_dispose: config.on_owner_dispose,
                    lock,
                })),
            },
        );
        for path in paths {
            if let Err(err) = descriptor.write_atomic(&path) {
                host.dispose().await;
                return Err(persistence_error(err));
            }
        }
        Ok(host)
    }

    #[must_use]
    pub fn mode(&self) -> DeviceHostMode {
        match &self.inner {
            HostInner::Owned { .. } => DeviceHostMode::Owned,
            #[cfg(feature = "ipc")]
            HostInner::Attached(_) => DeviceHostMode::Attached,
        }
    }

    #[must_use]
    pub fn runtime_instance(&self) -> Uuid {
        self.runtime_instance
    }

    #[must_use]
    pub fn runtime(&self) -> Option<&Arc<DeviceRuntime>> {
        match &self.inner {
            HostInner::Owned { runtime, .. } => Some(runtime),
            #[cfg(feature = "ipc")]
            HostInner::Attached(_) => None,
        }
    }

    #[must_use]
    pub fn discovery(&self) -> Option<&DeviceRuntimeDescriptor> {
        self.discovery.as_ref()
    }

    #[cfg(feature = "ipc")]
    #[must_use]
    pub fn ipc_client(&self) -> Option<&DeviceIpcClient> {
        match &self.inner {
            HostInner::Owned { .. } => None,
            HostInner::Attached(client) => Some(client),
        }
    }

    #[must_use]
    pub fn is_disposed(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    #[cfg(feature = "ipc")]
    pub async fn exchange_oneshot(
        &self,
        req: DeviceIpcRequest,
        is_trusted_host: bool,
        cancel: CancellationToken,
    ) -> DeviceIpcResponse {
        let _op = self.calls.token();
        if self.is_disposed() || cancel.is_cancelled() {
            return DeviceIpcResponse::Error(DeviceError::Cancelled {
                reason: "device request cancelled".into(),
            });
        }
        match &self.inner {
            HostInner::Owned {
                runtime,
                extra_capabilities,
                ..
            } => dispatch_oneshot(req, runtime, extra_capabilities, is_trusted_host, cancel).await,
            HostInner::Attached(client) => {
                let client = if is_trusted_host {
                    client.clone()
                } else {
                    client.without_host_token()
                };
                client
                    .exchange_mutating("attached device", req)
                    .await
                    .unwrap_or_else(DeviceIpcResponse::Error)
            }
        }
    }

    /// The task owns the lock through the entire teardown, including when the
    /// first caller awaiting `dispose` gets cancelled.
    fn start_shutdown(&self) -> Shutdown {
        self.shutdown
            .get_or_init(|| {
                self.calls.close();
                let calls = self.calls.clone();
                let task = match &self.inner {
                    HostInner::Owned { runtime, resources, .. } => {
                        let runtime = runtime.clone();
                        let resources = resources.lock().take().expect("shutdown initialized once");
                        runtime.begin_shutdown();
                        resources.ipc_cancel.cancel();
                        tokio::spawn(async move {
                            let mut report = DeviceHostDisposeReport::default();
                            if let Some(task) = resources.ipc_task {
                                match task.await {
                                    Ok(Ok(())) => report.ipc_stopped = true,
                                    Ok(Err(err)) => report.adapter_errors.push(err.to_string()),
                                    Err(err) => report.adapter_errors.push(err.to_string()),
                                }
                            }
                            calls.wait().await;
                            report.adapter_errors.extend(runtime.shutdown_all_adapters().await);
                            for path in resources.published {
                                match DeviceRuntimeDescriptor::remove_if_instance(&path, runtime.runtime_instance()) {
                                    Ok(removed) => report.discovery_removed |= removed,
                                    Err(err) => report.adapter_errors.push(format!("{}: {err}", path.display())),
                                }
                            }
                            if let Some(clear) = resources.on_owner_dispose {
                                clear(runtime.runtime_instance());
                            }
                            drop(resources.lock);
                            report.lock_released = true;
                            report
                        })
                    }
                    #[cfg(feature = "ipc")]
                    HostInner::Attached(client) => {
                        let client = client.clone();
                        tokio::spawn(async move {
                            let errors = client.dispose().await;
                            calls.wait().await;
                            DeviceHostDisposeReport {
                                adapter_errors: errors,
                                ..Default::default()
                            }
                        })
                    }
                };
                async move {
                    task.await.unwrap_or_else(|err| DeviceHostDisposeReport {
                        adapter_errors: vec![err.to_string()],
                        ..Default::default()
                    })
                }
                .boxed()
                .shared()
            })
            .clone()
    }

    pub async fn dispose(&self) -> DeviceHostDisposeReport {
        let already_disposed = self.stopped.swap(true, Ordering::AcqRel);
        let mut report = self.start_shutdown().await;
        report.already_disposed = already_disposed;
        report
    }
}

impl Drop for DeviceHost {
    fn drop(&mut self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            if tokio::runtime::Handle::try_current().is_ok() {
                drop(self.start_shutdown());
            } else if let HostInner::Owned { resources, .. } = &self.inner
                && let Some(resources) = resources.lock().as_ref()
            {
                resources.ipc_cancel.cancel();
            }
        }
    }
}
