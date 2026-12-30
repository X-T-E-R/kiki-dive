//! audio.cpp v0.9.9 managed loopback server supervisor (owned by W3).
//!
//! Kiki Dive never links audio.cpp: it stages a private `audiocpp_server.exe --config <json>`
//! on an ephemeral `127.0.0.1` port through [`SupervisedStdChild`] (hidden console window +
//! Job Object/process-group teardown), verifies readiness against the real HTTP contract
//! (`/health`, `/openapi.json`, `/v1/models?include_spec=true&include_params=true`,
//! `/v1/audio/voices?model=<id>`), and reuses the same process/config while the launch
//! fingerprint is unchanged. Unloading models goes through `POST /v1/tasks/unload_models`
//! (the server stays alive; its next request lazily reloads), and shutdown terminates only
//! the process tree this manager spawned.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiki_dive_contract::voice_hub::{LayoutEntry, PackageRef};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::models::ModelError;

use super::process_tree::SupervisedStdChild;
use super::receipts::{PackageLeaseLock, load_receipt, resolve_layout_file, resolve_layout_files};

/// Environment variable overriding audio.cpp server executable discovery.
pub const AUDIOCPP_SERVER_EXE_ENV: &str = "KIKI_AUDIOCPP_SERVER_EXE";

const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 20_000;
const MAX_START_ATTEMPTS: u32 = 3;
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(60);
const BLOCKED_SERVER_EXE_NAMES: &[&str] = &["audiocpp_server", "audiocpp-server", "audio.cpp-server"];

/// Manager-level configuration for [`AudioCppServerManager`].
#[derive(Debug, Clone)]
pub struct AudioCppServerConfig {
    /// Default startup readiness timeout in milliseconds; `0` disables the overall wall-clock
    /// deadline so only shutdown cancellation or an early child exit end the wait.
    pub startup_timeout_ms: u64,
}

impl Default for AudioCppServerConfig {
    fn default() -> Self {
        Self {
            startup_timeout_ms: DEFAULT_STARTUP_TIMEOUT_MS,
        }
    }
}

/// Everything needed to launch (or reuse) the managed audio.cpp loopback server for one model.
#[derive(Debug, Clone)]
pub struct AudioCppLaunchSpec {
    /// Explicit `audiocpp_server` executable override (tests / packaged runtime).
    pub exe: Option<PathBuf>,
    /// Runtime package whose receipt declares the server executable layout.
    pub runtime_package: Option<PackageRef>,
    /// Unique model id registered in the server config and referenced by `/v1/audio/speech`.
    /// When empty a deterministic `kiki-<stem>-<hash>` id is derived from the model path.
    pub model_id: String,
    /// audio.cpp model family (`qwen3_tts`, `voxcpm2`, ...).
    pub family: String,
    /// `streaming` or `offline`.
    pub mode: String,
    /// Absolute path to the GGUF/model directory.
    pub model_path: PathBuf,
    /// `cpu`, `cuda`, `rocm`, `vulkan`, `metal`, `webgpu`, or `sycl`. Empty/`auto` derives the
    /// default backend from `runtime_package` and falls back to `cpu`.
    pub backend: String,
    /// Backend device index (>= 0).
    pub device: i64,
    /// Optional backend thread count (> 0).
    pub threads: Option<u32>,
    /// Maximum resident models (`0` disables the limit; default `1`).
    pub max_loaded_models: u32,
    /// Defer model loading/session creation to the first request.
    pub lazy_load: bool,
    /// Per-model `voice_presets` object.
    pub voice_presets: Option<Value>,
    /// Per-model `default_voice_preset` (preset name string or preset object).
    pub default_voice_preset: Option<Value>,
    /// Per-model `load_options` object.
    pub load_options: Option<Value>,
    /// Per-model `session_options` object.
    pub session_options: Option<Value>,
    /// Per-model `default_request_options` object.
    pub default_request_options: Option<Value>,
    /// Startup readiness timeout override in milliseconds. `None` inherits
    /// [`AudioCppServerConfig::startup_timeout_ms`]; `Some(0)` disables the overall wall-clock
    /// deadline (only shutdown cancellation and early child exit end the wait).
    pub startup_timeout_ms: Option<u64>,
}

impl Default for AudioCppLaunchSpec {
    fn default() -> Self {
        Self {
            exe: None,
            runtime_package: None,
            model_id: String::new(),
            family: String::new(),
            mode: "streaming".into(),
            model_path: PathBuf::new(),
            backend: String::new(),
            device: 0,
            threads: None,
            max_loaded_models: 1,
            lazy_load: true,
            voice_presets: None,
            default_voice_preset: None,
            load_options: None,
            session_options: None,
            default_request_options: None,
            startup_timeout_ms: None,
        }
    }
}

/// Endpoint of a verified, running managed audio.cpp server instance.
#[derive(Debug, Clone)]
pub struct AudioCppServerEndpoint {
    pub base_url: String,
    pub model_id: String,
    pub mode: String,
    pub family: String,
    pub pid: u32,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
    pub generation: u64,
    /// `/v1/models?include_spec=true&include_params=true` entry for this model.
    pub model_entry: Option<Value>,
    /// Backend actually reported by the running server's `/health` or `/v1/models` response.
    /// `None` when the server did not report one (never copied from the requested config).
    pub actual_backend: Option<String>,
    /// Device actually reported by the running server's `/health` or `/v1/models` response.
    /// `None` when the server did not report one.
    pub actual_device: Option<String>,
}

/// Managed loopback `audiocpp_server` process (at most one per manager).
pub struct AudioCppServerManager {
    config_dir: PathBuf,
    config: AudioCppServerConfig,
    state: Mutex<Option<RunningServer>>,
    start_lock: AsyncMutex<()>,
    generation: AtomicU64,
    /// Bumped by [`AudioCppServerManager::shutdown_blocking`] so an in-flight start aborts and
    /// never inserts a server after shutdown was requested.
    shutdown_epoch: AtomicU64,
}

struct RunningServer {
    endpoint: AudioCppServerEndpoint,
    fingerprint: String,
    child: SupervisedStdChild,
    /// Shared read locks for the loaded model package and its dependencies, released once
    /// `/v1/tasks/unload_models` is confirmed or the server process shuts down.
    model_leases: Vec<PackageLeaseLock>,
    /// Shared read locks for the `audio.cpp` runtime binary package, held while the child
    /// server process stays alive.
    runtime_leases: Vec<PackageLeaseLock>,
}

impl RunningServer {
    fn endpoint(&self) -> AudioCppServerEndpoint {
        self.endpoint.clone()
    }
}

struct LaunchedServer {
    supervised: SupervisedStdChild,
    base_url: String,
    config_path: PathBuf,
    log_path: PathBuf,
    model_entry: Option<Value>,
    actual_backend: Option<String>,
    actual_device: Option<String>,
}

/// Private files of a server that is still starting. They go away with every way a launch can
/// end other than success, including the caller dropping the future.
struct LaunchFiles {
    paths: [PathBuf; 2],
    keep: bool,
}

impl Drop for LaunchFiles {
    fn drop(&mut self) {
        if !self.keep {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

enum LaunchFailure {
    /// The process exited before becoming ready; a fresh port may succeed (port race).
    Retryable(String),
    /// Deterministic startup/verification failure.
    Fatal(String),
    /// `shutdown_blocking` ran while the server was starting.
    Shutdown,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

impl AudioCppServerManager {
    pub fn new(config_dir: PathBuf) -> Self {
        Self::with_config(config_dir, AudioCppServerConfig::default())
    }

    /// Create a manager with an explicit [`AudioCppServerConfig`] (default startup timeout or
    /// `0` for no overall wall-clock limit).
    pub fn with_config(config_dir: PathBuf, config: AudioCppServerConfig) -> Self {
        Self {
            config_dir,
            config,
            state: Mutex::new(None),
            start_lock: AsyncMutex::new(()),
            generation: AtomicU64::new(0),
            shutdown_epoch: AtomicU64::new(0),
        }
    }

    /// Ensure a verified loopback server is running for `spec`, reusing the live process when
    /// the effective launch fingerprint is unchanged and rebuilding it otherwise.
    pub async fn ensure_server(
        &self,
        spec: AudioCppLaunchSpec,
    ) -> Result<AudioCppServerEndpoint, ModelError> {
        self.ensure_server_with_leases(spec, Vec::new(), Vec::new())
            .await
    }

    /// Like [`Self::ensure_server`], holding `model_leases` and `runtime_leases` from before
    /// process startup until unload/shutdown so concurrent deletion cannot remove in-use files.
    pub async fn ensure_server_with_leases(
        &self,
        spec: AudioCppLaunchSpec,
        model_leases: Vec<PackageLeaseLock>,
        runtime_leases: Vec<PackageLeaseLock>,
    ) -> Result<AudioCppServerEndpoint, ModelError> {
        let _start_guard = self.start_lock.lock().await;
        let mut spec = spec;
        spec.backend = resolve_launch_backend(&self.config_dir, &spec);
        let spec = normalize_launch_spec(spec)?;
        let base_model_id = resolve_model_id(&spec);
        let exe = self.resolve_server_exe(&spec)?;
        if !spec.model_path.is_file() {
            return Err(ModelError::Config(format!(
                "audio.cpp model file not found at {}",
                spec.model_path.display()
            )));
        }
        let fingerprint = launch_fingerprint(&spec, &base_model_id, &exe);

        {
            let mut state = lock(&self.state);
            if let Some(running) = state.as_mut()
                && running.fingerprint == fingerprint
                && matches!(running.child.child.try_wait(), Ok(None))
            {
                if running.model_leases.is_empty() && !model_leases.is_empty() {
                    running.model_leases = model_leases;
                }
                if running.runtime_leases.is_empty() && !runtime_leases.is_empty() {
                    running.runtime_leases = runtime_leases;
                }
                return Ok(running.endpoint());
            }
        }

        // Spec changed or the previous child died: tear down only what we own.
        let previous = {
            let mut state = lock(&self.state);
            state.take()
        };
        if let Some(mut previous) = previous {
            tracing::info!(
                "Replacing audio.cpp server (pid {}) for model '{}'",
                previous.endpoint.pid,
                previous.endpoint.model_id
            );
            previous.child.terminate_tree();
            let _ = std::fs::remove_file(&previous.endpoint.config_path);
            let _ = std::fs::remove_file(&previous.endpoint.log_path);
        }

        let shutdown_epoch = self.shutdown_epoch.load(Ordering::SeqCst);
        let startup_timeout_ms = spec
            .startup_timeout_ms
            .unwrap_or(self.config.startup_timeout_ms);
        let timeout = (startup_timeout_ms > 0)
            .then(|| Duration::from_millis(startup_timeout_ms));
        let mut last_retryable = String::new();
        for attempt in 1..=MAX_START_ATTEMPTS {
            if self.shutdown_epoch.load(Ordering::SeqCst) != shutdown_epoch {
                return Err(ModelError::Cancelled);
            }
            let port = pick_free_loopback_port()?;
            // Every managed launch gets a unique model id so readiness probing cannot accept a
            // stale or foreign loopback server that answers `/health` on the same port.
            let model_id = instance_model_id(&base_model_id);
            match self
                .launch_once(&spec, &model_id, &exe, port, timeout, shutdown_epoch)
                .await
            {
                Ok(launched) => {
                    if self.shutdown_epoch.load(Ordering::SeqCst) != shutdown_epoch {
                        let mut launched = launched;
                        launched.supervised.terminate_tree();
                        let _ = std::fs::remove_file(&launched.config_path);
                        let _ = std::fs::remove_file(&launched.log_path);
                        return Err(ModelError::Cancelled);
                    }
                    let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                    let pid = launched.supervised.id();
                    let endpoint = AudioCppServerEndpoint {
                        base_url: launched.base_url.clone(),
                        model_id: model_id.clone(),
                        mode: spec.mode.clone(),
                        family: spec.family.clone(),
                        pid,
                        config_path: launched.config_path.clone(),
                        log_path: launched.log_path.clone(),
                        generation,
                        model_entry: launched.model_entry.clone(),
                        actual_backend: launched.actual_backend.clone(),
                        actual_device: launched.actual_device.clone(),
                    };
                    tracing::info!(
                        "audio.cpp server ready (pid {pid}, port {}, model '{}', family {}, mode {})",
                        launched
                            .base_url
                            .rsplit(':')
                            .next()
                            .unwrap_or(&launched.base_url),
                        model_id,
                        spec.family,
                        spec.mode
                    );
                    let mut state = lock(&self.state);
                    *state = Some(RunningServer {
                        endpoint: endpoint.clone(),
                        fingerprint,
                        child: launched.supervised,
                        model_leases,
                        runtime_leases,
                    });
                    return Ok(endpoint);
                }
                Err(LaunchFailure::Retryable(reason)) => {
                    last_retryable = reason;
                    tracing::warn!(
                        "audio.cpp server start attempt {attempt}/{MAX_START_ATTEMPTS} failed: {last_retryable}"
                    );
                }
                Err(LaunchFailure::Fatal(reason)) => {
                    return Err(ModelError::Unavailable(format!(
                        "audio.cpp server failed to start: {reason}"
                    )));
                }
                Err(LaunchFailure::Shutdown) => return Err(ModelError::Cancelled),
            }
        }
        Err(ModelError::Unavailable(format!(
            "audio.cpp server failed to start after {MAX_START_ATTEMPTS} attempts: {last_retryable}"
        )))
    }

    /// The currently running server endpoint, if any and still alive.
    pub fn current_endpoint(&self) -> Option<AudioCppServerEndpoint> {
        let mut state = lock(&self.state);
        let running = state.as_mut()?;
        match running.child.child.try_wait() {
            Ok(None) => Some(running.endpoint()),
            _ => None,
        }
    }

    /// Ask the server to unload its resident model via `POST /v1/tasks/unload_models` while
    /// keeping the server process alive (its next request lazily reloads). Returns an explicit
    /// error on non-2xx HTTP status, explicit failure fields in the response body
    /// (`{"error": ...}`, `{"ok": false}`, ...), request failure, or timeout so callers never
    /// report `confirmed = true` when unload was not acknowledged.
    pub fn unload_models_blocking(&self) -> Result<(), ModelError> {
        let Some(endpoint) = self.current_endpoint() else {
            return Ok(());
        };
        let url = format!("{}/v1/tasks/unload_models", endpoint.base_url);
        let model_id = endpoint.model_id;
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let spawned = thread::Builder::new()
            .name("audiocpp-unload".into())
            .spawn(move || {
                let result = (|| -> Result<(), String> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| err.to_string())?;
                    let client = reqwest::Client::builder()
                        .no_proxy()
                        .connect_timeout(Duration::from_secs(2))
                        .timeout(Duration::from_secs(3))
                        .build()
                        .map_err(|err| err.to_string())?;
                    let body = json!({ "model_ids": [model_id] });
                    runtime.block_on(async {
                        let response = client
                            .post(&url)
                            .json(&body)
                            .send()
                            .await
                            .map_err(|err| format!("request failed: {err}"))?;
                        let status = response.status();
                        let text = response
                            .text()
                            .await
                            .map_err(|err| format!("failed reading unload response body: {err}"))?;
                        if !status.is_success() {
                            return Err(format!(
                                "rejected with HTTP {}: {}",
                                status.as_u16(),
                                response_snippet(&text)
                            ));
                        }
                        if let Some(reason) = unload_body_error(&text) {
                            return Err(format!("reported failure in HTTP {} body: {reason}", status.as_u16()));
                        }
                        Ok(())
                    })
                })();
                let _ = tx.send(result);
            });
        if let Err(err) = spawned {
            return Err(ModelError::Unavailable(format!(
                "failed to spawn audio.cpp unload helper thread: {err}"
            )));
        }
        match rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => {
                // Release model package locks only AFTER unload is genuinely confirmed;
                // runtime_leases remain held while the server process stays alive.
                let mut state = lock(&self.state);
                if let Some(running) = state.as_mut() {
                    running.model_leases.clear();
                }
                tracing::debug!("audio.cpp resident models unloaded");
                Ok(())
            }
            Ok(Err(reason)) => Err(ModelError::Transport(format!(
                "audio.cpp unload_models {reason}"
            ))),
            Err(_) => Err(ModelError::DeadlineExceeded),
        }
    }

    /// Deterministically stop the managed server process tree and remove its private config
    /// and log files. Idempotent; never touches processes it did not spawn.
    pub fn shutdown_blocking(&self) {
        self.shutdown_epoch.fetch_add(1, Ordering::SeqCst);
        let running = {
            let mut state = lock(&self.state);
            state.take()
        };
        if let Some(mut running) = running {
            tracing::info!(
                "Stopping audio.cpp server (pid {})",
                running.endpoint.pid
            );
            running.child.terminate_tree();
            let _ = std::fs::remove_file(&running.endpoint.config_path);
            let _ = std::fs::remove_file(&running.endpoint.log_path);
        }
    }

    fn resolve_server_exe(&self, spec: &AudioCppLaunchSpec) -> Result<PathBuf, ModelError> {
        if let Some(exe) = &spec.exe {
            if exe.is_file() {
                return Ok(exe.clone());
            }
            return Err(ModelError::Config(format!(
                "audio.cpp server executable not found at {}",
                exe.display()
            )));
        }
        locate_server_exe(&self.config_dir, spec.runtime_package.as_ref())
    }

    async fn launch_once(
        &self,
        spec: &AudioCppLaunchSpec,
        model_id: &str,
        exe: &Path,
        port: u16,
        timeout: Option<Duration>,
        shutdown_epoch: u64,
    ) -> Result<LaunchedServer, LaunchFailure> {
        let dir = self.config_dir.join("voice").join("audiocpp");
        std::fs::create_dir_all(&dir).map_err(|err| {
            LaunchFailure::Fatal(format!(
                "failed to create audio.cpp config directory {}: {err}",
                dir.display()
            ))
        })?;
        let nonce = unique_nonce();
        let config_path = dir.join(format!("server-{nonce}.json"));
        let log_path = dir.join(format!("server-{nonce}.log"));
        // Declared before the child, so the child is gone before its files are removed.
        let mut files = LaunchFiles {
            paths: [config_path.clone(), log_path.clone()],
            keep: false,
        };
        let config = build_server_config(spec, model_id, port)
            .map_err(|err| LaunchFailure::Fatal(err.to_string()))?;
        let config_json = serde_json::to_vec_pretty(&config).map_err(|err| {
            LaunchFailure::Fatal(format!("failed to serialize audio.cpp config: {err}"))
        })?;
        if let Err(err) = std::fs::write(&config_path, config_json) {
            return Err(LaunchFailure::Fatal(format!(
                "failed to write audio.cpp config {}: {err}",
                config_path.display()
            )));
        }
        let log_file = match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            Ok(file) => file,
            Err(err) => {
                return Err(LaunchFailure::Fatal(format!(
                    "failed to open audio.cpp log {}: {err}",
                    log_path.display()
                )));
            }
        };
        let stderr_file = match log_file.try_clone() {
            Ok(file) => file,
            Err(err) => {
                return Err(LaunchFailure::Fatal(format!(
                    "failed to duplicate audio.cpp log handle: {err}"
                )));
            }
        };
        let mut command = ProcessCommand::new(exe);
        command.arg("--config").arg(&config_path);
        if let Some(parent) = exe.parent() {
            command.current_dir(parent);
        }
        command.env("PATH", path_with_dir(exe.parent()));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file));
        // Built before the launch: it can take half a second, which is not the server's to answer for
        // and must not extend its startup limit.
        let client = match reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(1500))
            .timeout(Duration::from_secs(4))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                return Err(LaunchFailure::Fatal(format!(
                    "failed to build audio.cpp HTTP client: {err}"
                )));
            }
        };
        let mut supervised = match SupervisedStdChild::spawn(command) {
            Ok(child) => child,
            Err(err) => {
                return Err(LaunchFailure::Fatal(format!(
                    "failed to launch audio.cpp server {}: {err}",
                    exe.display()
                )));
            }
        };
        let base_url = format!("http://127.0.0.1:{port}");
        let deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
        let health_url = format!("{base_url}/health");
        let mut health_body: Option<Value> = None;
        loop {
            if self.shutdown_epoch.load(Ordering::SeqCst) != shutdown_epoch {
                return Err(LaunchFailure::Shutdown);
            }
            if let Ok(Some(status)) = supervised.child.try_wait() {
                let tail = log_tail(&log_path, 1200);
                return Err(LaunchFailure::Retryable(format!(
                    "audio.cpp server exited before becoming healthy ({status}){tail}"
                )));
            }
            let probe = async {
                let response = client.get(&health_url).send().await.ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let body = response.json::<Value>().await.ok()?;
                (body.get("status").and_then(Value::as_str) == Some("ok")).then_some(body)
            };
            let probed = match deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, probe).await {
                    Ok(result) => result,
                    Err(_) => break,
                },
                None => probe.await,
            };
            if let Some(body) = probed {
                health_body = Some(body);
                break;
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                break;
            }
            let poll = match deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(HEALTH_POLL_INTERVAL),
                None => HEALTH_POLL_INTERVAL,
            };
            if poll.is_zero() {
                break;
            }
            tokio::time::sleep(poll).await;
        }
        let Some(health_body) = health_body else {
            let tail = log_tail(&log_path, 1200);
            let reason = match timeout {
                Some(timeout) => format!(
                    "audio.cpp server did not report healthy within {}ms{tail}",
                    timeout.as_millis()
                ),
                None => format!("audio.cpp server did not report healthy before exiting{tail}"),
            };
            return Err(LaunchFailure::Fatal(reason));
        };

        // Readiness must come from the child this manager spawned: a stale or foreign loopback
        // server answering `/health` on the same port is not ours.
        if let Some(status) = child_exit_status(&mut supervised) {
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(
                "managed child exited right after reporting healthy".into(),
                Some(status),
                tail,
            ));
        }
        if let Err(reason) = verify_openapi(&client, &base_url).await {
            let exited = child_exit_status(&mut supervised);
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(reason, exited, tail));
        }
        if let Some(status) = child_exit_status(&mut supervised) {
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(
                "managed child exited while verifying the OpenAPI document".into(),
                Some(status),
                tail,
            ));
        }
        let (model_entry, models_body) = match verify_model(&client, &base_url, model_id, &spec.mode).await {
            Ok(found) => found,
            Err(reason) => {
                let exited = child_exit_status(&mut supervised);
                let tail = log_tail(&log_path, 1200);
                return Err(verification_failure(reason, exited, tail));
            }
        };
        if let Some(status) = child_exit_status(&mut supervised) {
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(
                "managed child exited while verifying /v1/models".into(),
                Some(status),
                tail,
            ));
        }
        if let Err(reason) = verify_voices(&client, &base_url, model_id).await {
            let exited = child_exit_status(&mut supervised);
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(reason, exited, tail));
        }
        if let Some(status) = child_exit_status(&mut supervised) {
            let tail = log_tail(&log_path, 1200);
            return Err(verification_failure(
                "managed child exited while verifying /v1/audio/voices".into(),
                Some(status),
                tail,
            ));
        }
        let (actual_backend, actual_device) = parse_reported_backend_device(
            model_entry.as_ref(),
            Some(&models_body),
            Some(&health_body),
        );

        tracing::debug!(
            "audio.cpp server pid {} verified on {base_url} (model '{model_id}', reported backend {:?}, device {:?})",
            supervised.id(),
            actual_backend,
            actual_device
        );
        files.keep = true;
        Ok(LaunchedServer {
            supervised,
            base_url,
            config_path,
            log_path,
            model_entry,
            actual_backend,
            actual_device,
        })
    }
}

impl Drop for AudioCppServerManager {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

// ───────────────────────── Config construction ─────────────────────────

fn normalize_mode(mode: &str) -> Result<String, ModelError> {
    let normalized = mode.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" | "streaming" => Ok("streaming".into()),
        "offline" => Ok("offline".into()),
        other => Err(ModelError::Config(format!(
            "audio.cpp model mode must be 'streaming' or 'offline', got '{other}'"
        ))),
    }
}

fn is_unset_backend(backend: &str) -> bool {
    matches!(
        backend.trim().to_ascii_lowercase().as_str(),
        "" | "auto" | "best" | "best_available" | "bestavailable"
    )
}

fn normalize_backend(backend: &str) -> String {
    let normalized = backend.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" | "auto" | "best" | "best_available" | "bestavailable" => "cpu".into(),
        "hip" => "rocm".into(),
        other => other.to_owned(),
    }
}

/// Derive the audio.cpp compute backend from free-form runtime package metadata (package key,
/// package id, display name, source summary, or layout file names).
fn backend_from_hint_text(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("vulkan") {
        Some("vulkan")
    } else if lower.contains("cuda") {
        Some("cuda")
    } else if lower.contains("rocm") {
        Some("rocm")
    } else if lower.contains("metal") {
        Some("metal")
    } else if lower.contains("cpu") {
        Some("cpu")
    } else {
        None
    }
}

/// Derive the audio.cpp compute backend from a runtime [`PackageRef`] (`package_key` first,
/// then `id`).
pub fn backend_from_package_ref(pkg: &PackageRef) -> Option<&'static str> {
    backend_from_hint_text(&pkg.package_key).or_else(|| backend_from_hint_text(&pkg.id))
}

/// Derive the audio.cpp compute backend from the selected runtime package and, when its
/// receipt is installed, its receipt metadata (`package_key` / `id` / `name` / `source_summary`
/// / layout paths).
pub fn infer_runtime_backend(config_dir: &Path, pkg: &PackageRef) -> Option<String> {
    if let Some(backend) = backend_from_package_ref(pkg) {
        return Some(backend.to_owned());
    }
    let receipt = load_receipt(config_dir, pkg).ok()?;
    if let Some(backend) = backend_from_package_ref(&receipt.package) {
        return Some(backend.to_owned());
    }
    if let Some(backend) = backend_from_hint_text(&receipt.name) {
        return Some(backend.to_owned());
    }
    if let Some(summary) = receipt.source_summary.as_deref()
        && let Some(backend) = backend_from_hint_text(summary)
    {
        return Some(backend.to_owned());
    }
    for entry in receipt.layout.values() {
        match entry {
            LayoutEntry::Single(rel) => {
                if let Some(backend) = backend_from_hint_text(rel) {
                    return Some(backend.to_owned());
                }
            }
            LayoutEntry::Multiple(list) => {
                for rel in list {
                    if let Some(backend) = backend_from_hint_text(rel) {
                        return Some(backend.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn resolve_launch_backend(config_dir: &Path, spec: &AudioCppLaunchSpec) -> String {
    if !is_unset_backend(&spec.backend) {
        return normalize_backend(&spec.backend);
    }
    if let Some(pkg) = spec.runtime_package.as_ref()
        && let Some(derived) = infer_runtime_backend(config_dir, pkg)
    {
        return derived;
    }
    "cpu".to_owned()
}

fn normalize_launch_spec(mut spec: AudioCppLaunchSpec) -> Result<AudioCppLaunchSpec, ModelError> {
    spec.mode = normalize_mode(&spec.mode)?;
    if is_unset_backend(&spec.backend)
        && let Some(derived) = spec
            .runtime_package
            .as_ref()
            .and_then(backend_from_package_ref)
    {
        spec.backend = derived.to_owned();
    } else {
        spec.backend = normalize_backend(&spec.backend);
    }
    spec.family = spec.family.trim().to_owned();
    if spec.family.is_empty() {
        return Err(ModelError::Config(
            "audio.cpp model family is required".into(),
        ));
    }
    spec.model_id = spec.model_id.trim().to_owned();
    if spec.device < 0 {
        return Err(ModelError::Config(
            "audio.cpp device must be >= 0".into(),
        ));
    }
    if spec.threads == Some(0) {
        return Err(ModelError::Config(
            "audio.cpp threads must be > 0".into(),
        ));
    }
    if spec.model_path.as_os_str().is_empty() {
        return Err(ModelError::Config(
            "audio.cpp model path is required".into(),
        ));
    }
    spec.model_path = std::path::absolute(&spec.model_path).unwrap_or(spec.model_path);
    Ok(spec)
}

/// Deterministic instance model id for a managed launch: the stable base id plus a unique
/// process/instance nonce. Readiness probing requires `/v1/models` to list this exact id.
fn instance_model_id(base: &str) -> String {
    format!("{base}-{}", unique_nonce())
}

/// Deterministic model id for a launch spec: explicit `model_id` when provided, otherwise
/// `kiki-<stem>-<hash>` over the model path, family, and mode.
pub fn resolve_model_id(spec: &AudioCppLaunchSpec) -> String {
    let trimmed = spec.model_id.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let stem = spec
        .model_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("model");
    let slug: String = stem
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(24)
        .collect();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let fingerprint_text = format!(
        "{}|{}|{}",
        spec.model_path.to_string_lossy(),
        spec.family,
        spec.mode
    );
    for byte in fingerprint_text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let hash_part = format!("{hash:016x}");
    if slug.is_empty() {
        format!("kiki-{}", &hash_part[..12])
    } else {
        format!("kiki-{slug}-{}", &hash_part[..12])
    }
}

fn launch_fingerprint(spec: &AudioCppLaunchSpec, base_model_id: &str, exe: &Path) -> String {
    let exe = std::path::absolute(exe).unwrap_or_else(|_| exe.to_path_buf());
    json!({
        "exe": exe.to_string_lossy(),
        "model_id": base_model_id,
        "family": spec.family,
        "mode": spec.mode,
        "model_path": spec.model_path.to_string_lossy(),
        "backend": spec.backend,
        "device": spec.device,
        "threads": spec.threads,
        "max_loaded_models": spec.max_loaded_models,
        "lazy_load": spec.lazy_load,
        "voice_presets": spec.voice_presets,
        "default_voice_preset": spec.default_voice_preset,
        "load_options": spec.load_options,
        "session_options": spec.session_options,
        "default_request_options": spec.default_request_options,
    })
    .to_string()
}

fn option_map(value: &Value, label: &str) -> Result<Value, ModelError> {
    let Some(object) = value.as_object() else {
        return Err(ModelError::Config(format!(
            "audio.cpp {label} must be a JSON object"
        )));
    };
    let mut out = Map::new();
    for (key, entry) in object {
        let text = match entry {
            Value::String(text) => text.clone(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            Value::Null => continue,
            _ => {
                return Err(ModelError::Config(format!(
                    "audio.cpp {label}.{key} must be a string, number, or boolean"
                )));
            }
        };
        out.insert(key.clone(), Value::String(text));
    }
    Ok(Value::Object(out))
}

fn normalize_preset_object(
    preset: &Value,
    label: &str,
) -> Result<Value, ModelError> {
    let Some(object) = preset.as_object() else {
        return Err(ModelError::Config(format!(
            "audio.cpp {label} must be a JSON object"
        )));
    };
    let mut out = Map::new();
    for (key, canonical) in [
        ("voice_id", "voice_id"),
        ("voiceId", "voice_id"),
        ("voice_ref", "voice_ref"),
        ("voiceRef", "voice_ref"),
        ("reference_text", "reference_text"),
        ("referenceText", "reference_text"),
    ] {
        if let Some(value) = object.get(key) {
            if value.is_null() {
                continue;
            }
            let Some(text) = value.as_str() else {
                return Err(ModelError::Config(format!(
                    "audio.cpp {label}.{key} must be a string"
                )));
            };
            out.entry(canonical.to_owned())
                .or_insert_with(|| Value::String(text.to_owned()));
        }
    }
    if let Some(options) = object.get("options")
        && !options.is_null()
    {
        out.insert(
            "options".to_owned(),
            option_map(options, &format!("{label}.options"))?,
        );
    }
    Ok(Value::Object(out))
}

fn normalize_voice_presets(value: &Value) -> Result<Value, ModelError> {
    let Some(object) = value.as_object() else {
        return Err(ModelError::Config(
            "audio.cpp voice_presets must be a JSON object of named presets".into(),
        ));
    };
    let mut out = Map::new();
    for (name, preset) in object {
        if name.trim().is_empty() {
            return Err(ModelError::Config(
                "audio.cpp voice_presets preset names cannot be empty".into(),
            ));
        }
        out.insert(
            name.clone(),
            normalize_preset_object(preset, &format!("voice_presets.{name}"))?,
        );
    }
    Ok(Value::Object(out))
}

fn normalize_default_voice_preset(value: &Value) -> Result<Value, ModelError> {
    match value {
        Value::String(name) if !name.trim().is_empty() => Ok(Value::String(name.clone())),
        Value::String(_) => Err(ModelError::Config(
            "audio.cpp default_voice_preset name cannot be empty".into(),
        )),
        Value::Object(_) => normalize_preset_object(value, "default_voice_preset"),
        _ => Err(ModelError::Config(
            "audio.cpp default_voice_preset must be a preset name or preset object".into(),
        )),
    }
}

/// Build the JSON config passed to `audiocpp_server --config`.
pub fn build_server_config(
    spec: &AudioCppLaunchSpec,
    model_id: &str,
    port: u16,
) -> Result<Value, ModelError> {
    if port == 0 {
        return Err(ModelError::Config("audio.cpp port must be in 1..65535".into()));
    }
    let spec = normalize_launch_spec(spec.clone())?;
    let mut model = Map::new();
    model.insert("id".into(), Value::String(model_id.to_owned()));
    model.insert("family".into(), Value::String(spec.family.clone()));
    model.insert("task".into(), Value::String("tts".into()));
    model.insert(
        "path".into(),
        Value::String(spec.model_path.to_string_lossy().into_owned()),
    );
    model.insert("mode".into(), Value::String(spec.mode.clone()));
    if let Some(load_options) = &spec.load_options {
        model.insert("load_options".into(), option_map(load_options, "load_options")?);
    }
    if let Some(session_options) = &spec.session_options {
        model.insert(
            "session_options".into(),
            option_map(session_options, "session_options")?,
        );
    }
    if let Some(default_request_options) = &spec.default_request_options {
        model.insert(
            "default_request_options".into(),
            option_map(default_request_options, "default_request_options")?,
        );
    }
    if let Some(voice_presets) = &spec.voice_presets
        && !voice_presets.is_null()
    {
        model.insert("voice_presets".into(), normalize_voice_presets(voice_presets)?);
    }
    if let Some(default_voice_preset) = &spec.default_voice_preset
        && !default_voice_preset.is_null()
    {
        model.insert(
            "default_voice_preset".into(),
            normalize_default_voice_preset(default_voice_preset)?,
        );
    }

    let mut root = Map::new();
    root.insert("host".into(), Value::String("127.0.0.1".into()));
    root.insert("port".into(), Value::from(port));
    root.insert("backend".into(), Value::String(spec.backend.clone()));
    root.insert("device".into(), Value::from(spec.device));
    if let Some(threads) = spec.threads {
        root.insert("threads".into(), Value::from(threads));
    }
    root.insert("lazy_load".into(), Value::Bool(spec.lazy_load));
    root.insert(
        "max_loaded_models".into(),
        Value::from(spec.max_loaded_models),
    );
    root.insert("ui".into(), Value::Bool(false));
    root.insert("ui_management".into(), Value::Bool(false));
    root.insert("models".into(), Value::Array(vec![Value::Object(model)]));
    Ok(Value::Object(root))
}

// ───────────────────────── Executable resolution ─────────────────────────

/// Find the `audiocpp_server` executable without starting it: the environment override, then the
/// given runtime package, then the app and `<config>/voice` directories.
pub(crate) fn locate_server_exe(
    config_dir: &Path,
    runtime_package: Option<&PackageRef>,
) -> Result<PathBuf, ModelError> {
    if let Some(env_exe) = std::env::var_os(AUDIOCPP_SERVER_EXE_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
    {
        if env_exe.is_file() {
            return Ok(env_exe);
        }
        return Err(ModelError::Unavailable(format!(
            "{AUDIOCPP_SERVER_EXE_ENV} points to a missing audio.cpp server executable: {}",
            env_exe.display()
        )));
    }
    if let Some(pkg) = runtime_package {
        let receipt = load_receipt(config_dir, pkg).map_err(|err| {
            ModelError::Unavailable(format!(
                "audio.cpp runtime package receipt unavailable: {}",
                err.message
            ))
        })?;
        return find_server_in_receipt(&receipt).ok_or_else(|| {
            ModelError::Unavailable(format!(
                "audio.cpp runtime package '{}' does not provide an audiocpp_server executable",
                pkg.id
            ))
        });
    }
    // Fallback lookups relative to the app and config dir.
    let mut candidates = Vec::new();
    for file_name in server_exe_file_names() {
        candidates.push(config_dir.join("voice").join("bin").join(&file_name));
        candidates.push(
            config_dir
                .join("voice")
                .join("runtime")
                .join(&file_name),
        );
        if let Ok(current) = std::env::current_exe()
            && let Some(dir) = current.parent()
        {
            candidates.push(dir.join(&file_name));
            candidates.push(dir.join("bin").join(&file_name));
            candidates.push(dir.join("resources").join(&file_name));
        }
    }
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return Ok(found);
    }
    Err(ModelError::Unavailable(format!(
        "audio.cpp server executable not found; install the audio.cpp runtime package, place {} next to the Kiki Dive executable, or set {AUDIOCPP_SERVER_EXE_ENV}",
        server_exe_file_names().join(" / ")
    )))
}

fn server_exe_file_names() -> Vec<String> {
    BLOCKED_SERVER_EXE_NAMES
        .iter()
        .map(|stem| format!("{stem}{}", std::env::consts::EXE_SUFFIX))
        .collect()
}

fn is_server_exe_file(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                BLOCKED_SERVER_EXE_NAMES
                    .iter()
                    .any(|stem| lower == format!("{stem}{}", std::env::consts::EXE_SUFFIX))
            })
}

pub(crate) fn find_server_in_receipt(receipt: &kiki_dive_contract::voice_hub::InstalledPackageReceipt) -> Option<PathBuf> {
    for role in [
        "server",
        "audiocpp_server",
        "audiocpp-server",
        "binary",
        "exe",
        "bin",
        "runtime",
    ] {
        if let Some(path) = resolve_layout_file(receipt, role) {
            if is_server_exe_file(&path) {
                return Some(path);
            }
            if let Some(found) = scan_dir_for_server_exe(&path, 2) {
                return Some(found);
            }
        }
    }
    for role in receipt.layout.keys() {
        for path in resolve_layout_files(receipt, role) {
            if is_server_exe_file(&path) {
                return Some(path);
            }
            if path.is_dir()
                && let Some(found) = scan_dir_for_server_exe(&path, 2)
            {
                return Some(found);
            }
        }
    }
    let root = Path::new(&receipt.root_path);
    scan_dir_for_server_exe(root, 3)
}

fn scan_dir_for_server_exe(dir: &Path, depth: u8) -> Option<PathBuf> {
    if depth == 0 || !dir.is_dir() {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if is_server_exe_file(&path) {
            return Some(path);
        }
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    for subdir in subdirs {
        if let Some(found) = scan_dir_for_server_exe(&subdir, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn path_with_dir(dir: Option<&Path>) -> std::ffi::OsString {
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(dir) = dir {
        entries.push(dir.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(entries).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

// ───────────────────────── Startup verification ─────────────────────────

fn pick_free_loopback_port() -> Result<u16, ModelError> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|err| {
        ModelError::Unavailable(format!(
            "failed to reserve a loopback port for the audio.cpp server: {err}"
        ))
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            ModelError::Unavailable(format!("failed to read reserved audio.cpp loopback port: {err}"))
        })?
        .port();
    drop(listener);
    Ok(port)
}

fn unique_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{}-{}", nanos, std::process::id(), count)
}

fn log_tail(path: &Path, max_chars: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(max_chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("; server log tail: {}", tail.replace(['\r', '\n'], " | "))
}

fn response_snippet(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= 240 {
        return trimmed.to_owned();
    }
    let snippet: String = trimmed.chars().take(240).collect();
    format!("{snippet}…")
}

async fn verify_openapi(client: &reqwest::Client, base_url: &str) -> Result<(), String> {
    let response = client
        .get(format!("{base_url}/openapi.json"))
        .send()
        .await
        .map_err(|err| format!("GET /openapi.json failed: {err}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "GET /openapi.json returned HTTP {}: {}",
            status.as_u16(),
            response_snippet(&body)
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|err| format!("GET /openapi.json returned invalid JSON: {err}"))?;
    if !value.is_object() {
        return Err("GET /openapi.json did not return a JSON object".into());
    }
    Ok(())
}

fn model_entries(body: &Value) -> Vec<Value> {
    if let Some(entries) = body.as_array() {
        return entries.clone();
    }
    for key in ["data", "models"] {
        if let Some(entries) = body.get(key).and_then(Value::as_array) {
            return entries.clone();
        }
    }
    Vec::new()
}

async fn verify_model(
    client: &reqwest::Client,
    base_url: &str,
    model_id: &str,
    mode: &str,
) -> Result<(Option<Value>, Value), String> {
    let response = client
        .get(format!(
            "{base_url}/v1/models?include_spec=true&include_params=true"
        ))
        .send()
        .await
        .map_err(|err| format!("GET /v1/models failed: {err}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "GET /v1/models returned HTTP {}: {}",
            status.as_u16(),
            response_snippet(&body)
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|err| format!("GET /v1/models returned invalid JSON: {err}"))?;
    let entries = model_entries(&value);
    let Some(entry) = entries
        .into_iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(model_id))
    else {
        return Err(format!(
            "GET /v1/models did not list configured model '{model_id}'"
        ));
    };
    if entry.get("configured").and_then(Value::as_bool) == Some(false) {
        return Err(format!("model '{model_id}' is not reported as configured"));
    }
    if let Some(task) = entry.get("task").and_then(Value::as_str)
        && !task.eq_ignore_ascii_case("tts")
    {
        return Err(format!(
            "model '{model_id}' registered with task '{task}' instead of 'tts'"
        ));
    }
    if let Some(entry_mode) = entry.get("mode").and_then(Value::as_str)
        && !entry_mode.eq_ignore_ascii_case(mode)
    {
        return Err(format!(
            "model '{model_id}' registered with mode '{entry_mode}' instead of '{mode}'"
        ));
    }
    Ok((Some(entry), value))
}

async fn verify_voices(
    client: &reqwest::Client,
    base_url: &str,
    model_id: &str,
) -> Result<(), String> {
    let response = client
        .get(format!("{base_url}/v1/audio/voices"))
        .query(&[("model", model_id)])
        .send()
        .await
        .map_err(|err| format!("GET /v1/audio/voices failed: {err}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "GET /v1/audio/voices?model={model_id} returned HTTP {}: {}",
            status.as_u16(),
            response_snippet(&body)
        ));
    }
    serde_json::from_str::<Value>(&body)
        .map_err(|err| format!("GET /v1/audio/voices returned invalid JSON: {err}"))?;
    Ok(())
}

/// List of `(key, value)` string options for diagnostics/tests.
pub fn server_config_model_ids(config: &Value) -> Vec<String> {
    config
        .get("models")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Snapshot of key/value pairs in a config object, used by tests and diagnostics.
pub fn config_string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = value {
        for (key, entry) in map {
            if let Some(text) = entry.as_str() {
                out.insert(key.clone(), text.to_owned());
            }
        }
    }
    out
}

fn child_exit_status(supervised: &mut SupervisedStdChild) -> Option<String> {
    match supervised.child.try_wait() {
        Ok(Some(status)) => Some(status.to_string()),
        Ok(None) => None,
        Err(err) => Some(format!("unable to query child status: {err}")),
    }
}

fn verification_failure(
    reason: String,
    child_exited: Option<String>,
    log_tail: String,
) -> LaunchFailure {
    match child_exited {
        Some(status) => LaunchFailure::Retryable(format!(
            "audio.cpp server exited during readiness verification ({status}): {reason}{log_tail}"
        )),
        None => LaunchFailure::Fatal(format!("{reason}{log_tail}")),
    }
}

fn normalized_field_name(key: &str) -> String {
    key.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn collect_field_values<'a>(value: &'a Value, out: &mut Vec<(String, &'a Value)>, depth: u32) {
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                out.push((normalized_field_name(key), entry));
                if entry.is_object() || entry.is_array() {
                    collect_field_values(entry, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_field_values(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn clean_reported_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "auto" | "unknown" | "none" | "null" | "n/a" | "default"
            ) {
                return None;
            }
            Some(trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

const BACKEND_FIELD_NAMES: &[&str] = &[
    "actualbackend",
    "backend",
    "activebackend",
    "computebackend",
    "runtimebackend",
    "executionbackend",
    "backendname",
];

const DEVICE_FIELD_NAMES: &[&str] = &[
    "devicename",
    "devicedescription",
    "device",
    "gpuname",
    "gpu",
    "gpudevice",
    "devicekey",
];

fn first_reported_field(
    sources: &[Option<&Value>],
    field_names: &[&str],
    lowercase_result: bool,
) -> Option<String> {
    for source in sources.iter().flatten() {
        let mut fields = Vec::new();
        collect_field_values(source, &mut fields, 0);
        let mut best: Option<(usize, String)> = None;
        for (name, value) in &fields {
            let Some(priority) = field_names.iter().position(|wanted| *wanted == name.as_str())
            else {
                continue;
            };
            if best.as_ref().is_some_and(|(current, _)| priority >= *current) {
                continue;
            }
            if let Some(mut text) = clean_reported_text(value) {
                if lowercase_result {
                    text = text.to_ascii_lowercase();
                }
                best = Some((priority, text));
            }
        }
        if let Some((_, text)) = best {
            return Some(text);
        }
    }
    None
}

/// Extract the backend/device actually reported by the running server. Checks the matched
/// `/v1/models` entry first, then the `/v1/models` envelope, then `/health`. Returns `None` for
/// any field the server did not report (never falls back to the requested config).
fn parse_reported_backend_device(
    model_entry: Option<&Value>,
    models_body: Option<&Value>,
    health_body: Option<&Value>,
) -> (Option<String>, Option<String>) {
    let sources = [model_entry, models_body, health_body];
    let backend = first_reported_field(&sources, BACKEND_FIELD_NAMES, true);
    let device = first_reported_field(&sources, DEVICE_FIELD_NAMES, false);
    (backend, device)
}

fn error_value_message(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        return message.to_owned();
    }
    response_snippet(&value.to_string())
}

/// Inspect a 2xx `unload_models` response body for explicit failure markers.
fn unload_body_error(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return None;
    };
    let Some(map) = value.as_object() else {
        return None;
    };
    for key in ["ok", "success"] {
        if map.get(key).and_then(Value::as_bool) == Some(false) {
            let detail = map
                .get("error")
                .filter(|error| !error.is_null())
                .map(error_value_message)
                .unwrap_or_else(|| response_snippet(trimmed));
            return Some(format!("{key}=false: {detail}"));
        }
    }
    if let Some(error) = map
        .get("error")
        .filter(|error| !error.is_null() && **error != Value::Bool(false))
    {
        if let Some(text) = error.as_str() {
            if !text.trim().is_empty() {
                return Some(text.trim().to_owned());
            }
        } else {
            return Some(error_value_message(error));
        }
    }
    if let Some(errors) = map.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        return Some(response_snippet(
            &serde_json::to_string(errors).unwrap_or_default(),
        ));
    }
    if let Some(status) = map.get("status").and_then(Value::as_str)
        && matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure"
        )
    {
        return Some(format!("status={status}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(model_path: &str) -> AudioCppLaunchSpec {
        AudioCppLaunchSpec {
            family: "qwen3_tts".into(),
            mode: "streaming".into(),
            model_path: PathBuf::from(model_path),
            backend: "auto".into(),
            ..Default::default()
        }
    }

    #[test]
    fn config_pins_loopback_no_ui_and_lazy_load() {
        let spec = spec("model/qwen3-tts.gguf");
        let id = resolve_model_id(&spec);
        assert!(id.starts_with("kiki-qwen3tts-"), "unexpected id {id}");
        let config = build_server_config(&spec, &id, 41234).unwrap();
        assert_eq!(config["host"], "127.0.0.1");
        assert_eq!(config["port"], 41234);
        assert_eq!(config["backend"], "cpu");
        assert_eq!(config["lazy_load"], true);
        assert_eq!(config["max_loaded_models"], 1);
        assert_eq!(config["ui"], false);
        assert_eq!(config["ui_management"], false);
        let models = config["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], id);
        assert_eq!(models[0]["family"], "qwen3_tts");
        assert_eq!(models[0]["task"], "tts");
        assert_eq!(models[0]["mode"], "streaming");
        assert!(models[0]["path"].as_str().unwrap().ends_with("qwen3-tts.gguf"));
    }

    #[test]
    fn model_id_is_stable_and_mode_specific() {
        let a = resolve_model_id(&spec("model/a.gguf"));
        let b = resolve_model_id(&spec("model/a.gguf"));
        assert_eq!(a, b);
        let mut offline = spec("model/a.gguf");
        offline.mode = "offline".into();
        assert_ne!(a, resolve_model_id(&offline));
    }

    #[test]
    fn option_maps_normalize_scalars_and_presets() {
        let mut s = spec("model/a.gguf");
        s.load_options = Some(json!({"language": "english", "threads": 4, "flag": true}));
        s.voice_presets = Some(json!({
            "vivian": {"voiceId": "Vivian", "options": {"speed": 1.1}},
            "clone": {"voice_ref": "voices/a.wav", "reference_text": "hi"}
        }));
        s.default_voice_preset = Some(json!("vivian"));
        let config = build_server_config(&s, "m1", 40000).unwrap();
        let model = &config["models"][0];
        assert_eq!(model["load_options"]["threads"], "4");
        assert_eq!(model["load_options"]["flag"], "true");
        assert_eq!(model["voice_presets"]["vivian"]["voice_id"], "Vivian");
        assert_eq!(model["voice_presets"]["vivian"]["options"]["speed"], "1.1");
        assert_eq!(model["voice_presets"]["clone"]["reference_text"], "hi");
        assert_eq!(model["default_voice_preset"], "vivian");
    }

    #[test]
    fn invalid_mode_is_rejected() {
        let mut s = spec("model/a.gguf");
        s.mode = "turbo".into();
        assert!(build_server_config(&s, "m1", 40000).is_err());
    }

    #[test]
    fn runtime_package_key_derives_default_backend() {
        for (key, expected) in [
            ("vulkan", "vulkan"),
            ("vulkan-portable", "vulkan"),
            ("cuda12.4", "cuda"),
            ("cuda13.3", "cuda"),
            ("cuda-custom", "cuda"),
            ("cpu", "cpu"),
            ("cpu-portable", "cpu"),
        ] {
            let pkg = PackageRef {
                id: "ac:runtime-windows-x64".into(),
                revision: "v0.9.9".into(),
                package_key: key.into(),
                target: "windows-x64".into(),
            };
            assert_eq!(backend_from_package_ref(&pkg), Some(expected), "key {key}");
            let mut s = spec("model/qwen3-tts.gguf");
            s.backend = String::new();
            s.runtime_package = Some(pkg);
            let config = build_server_config(&s, "m1", 40000).unwrap();
            assert_eq!(config["backend"], expected, "config backend for {key}");
        }
        // Explicit backend still wins over the runtime package.
        let mut explicit = spec("model/qwen3-tts.gguf");
        explicit.backend = "cpu".into();
        explicit.runtime_package = Some(PackageRef {
            id: "ac:runtime-windows-x64".into(),
            revision: "v0.9.9".into(),
            package_key: "vulkan".into(),
            target: "windows-x64".into(),
        });
        let config = build_server_config(&explicit, "m1", 40000).unwrap();
        assert_eq!(config["backend"], "cpu");
    }

    #[test]
    fn startup_timeout_override_preserves_zero_and_default() {
        let mut s = spec("model/a.gguf");
        assert_eq!(s.startup_timeout_ms, None);
        s.startup_timeout_ms = Some(0);
        let normalized = normalize_launch_spec(s.clone()).unwrap();
        assert_eq!(normalized.startup_timeout_ms, Some(0), "explicit 0 means no wall-clock limit");
        s.startup_timeout_ms = Some(250);
        assert_eq!(normalize_launch_spec(s).unwrap().startup_timeout_ms, Some(250));
        let default = AudioCppServerConfig::default();
        assert_eq!(default.startup_timeout_ms, DEFAULT_STARTUP_TIMEOUT_MS);
    }

    #[test]
    fn reported_backend_and_device_parse_only_from_server_fields() {
        let health = json!({
            "status": "ok",
            "actual_backend": "Vulkan",
            "device_name": "NVIDIA RTX 4090"
        });
        let entry = json!({"id": "m", "configured": true, "task": "tts", "mode": "streaming"});
        let (backend, device) = parse_reported_backend_device(Some(&entry), None, Some(&health));
        assert_eq!(backend.as_deref(), Some("vulkan"));
        assert_eq!(device.as_deref(), Some("NVIDIA RTX 4090"));

        // Nested model fields win over the health envelope.
        let models = json!({
            "data": [{
                "id": "m",
                "backend": "cuda",
                "spec": {"device_name": "CUDA:0"}
            }]
        });
        let entry = &models["data"][0];
        let health = json!({"status": "ok", "backend": "cpu", "device": 0});
        let (backend, device) = parse_reported_backend_device(Some(entry), Some(&models), Some(&health));
        assert_eq!(backend.as_deref(), Some("cuda"));
        assert_eq!(device.as_deref(), Some("CUDA:0"));

        // Numeric device and `gpu` string are accepted; booleans and placeholders are not.
        let health = json!({"status": "ok", "device": 1, "gpu": false});
        let (backend, device) = parse_reported_backend_device(None, None, Some(&health));
        assert_eq!(backend, None);
        assert_eq!(device.as_deref(), Some("1"));
        let health = json!({"status": "ok", "backend": "auto", "gpu": true});
        let (backend, device) = parse_reported_backend_device(None, None, Some(&health));
        assert_eq!(backend, None, "placeholder backend is not an actual backend");
        assert_eq!(device, None, "boolean gpu flag is not a device name");

        // Missing fields stay None.
        let health = json!({"status": "ok"});
        let (backend, device) = parse_reported_backend_device(None, None, Some(&health));
        assert_eq!(backend, None);
        assert_eq!(device, None);
    }

    #[test]
    fn unload_body_error_flags_explicit_failures() {
        assert!(unload_body_error(r#"{"error":"model unload failed"}"#).is_some());
        assert!(unload_body_error(r#"{"error":{"message":"busy"}}"#).is_some());
        assert!(unload_body_error(r#"{"ok":false}"#).is_some());
        assert!(unload_body_error(r#"{"success":false,"error":"denied"}"#).is_some());
        assert!(unload_body_error(r#"{"status":"error"}"#).is_some());
        assert!(unload_body_error(r#"{"errors":["nope"]}"#).is_some());
        assert!(unload_body_error(r#"{"status":"ok"}"#).is_none());
        assert!(unload_body_error(r#"{"ok":true}"#).is_none());
        assert!(unload_body_error(r#"{"error":null,"error":false}"#).is_none());
        assert!(unload_body_error("").is_none());
        assert!(unload_body_error("ok").is_none());
    }

    #[test]
    fn instance_model_id_is_unique_with_stable_base() {
        let s = spec("model/qwen3-tts.gguf");
        let base = resolve_model_id(&s);
        let a = instance_model_id(&base);
        let b = instance_model_id(&base);
        assert!(a.starts_with(&base), "{a} must keep base {base}");
        assert_ne!(a, b, "each managed launch needs a unique model id");
    }
}
