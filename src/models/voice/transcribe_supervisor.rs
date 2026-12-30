//! Handy `EngineSupervisor` parent-side supervisor for `voice-transcribe.exe` (owned by W3).
//!
//! Ported from Handy (`donors/Handy/src-tauri/src/engine_supervisor/supervisor.rs`,
//! author: cjpais, v0.10.3 / snapshot `da0efb5`, MIT license), adapted to Kiki Dive:
//! - The parent NEVER links `transcribe-cpp-sys`; it speaks the shared plain-data
//!   wire protocol in `kiki_dive_contract::transcribe_wire`.
//! - The worker executable is the standalone `voice-transcribe.exe` (resolved from an
//!   explicit path, `KIKI_VOICE_TRANSCRIBE_EXE`, or the packaged/dev release layout).
//! - Subprocesses are spawned through [`SupervisedStdChild`] so Windows gets
//!   `CREATE_NO_WINDOW` plus a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object and
//!   Unix gets a dedicated process group: no console flash, no orphaned descendants.
//!
//! One owner thread owns the single worker slot, the loaded model spec, and any active
//! stream. Callers' commands queue behind it; `cancel()` and `probe_devices()` bypass
//! the queue (a cancel kills the in-flight worker; a device probe runs its own short-lived
//! model-less worker). Same-PID multi-round reuse is preserved: `ensure_loaded` keeps the
//! resident worker while the requested spec is unchanged.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use kiki_dive_contract::transcribe_wire::{
    DeviceSelector, TRANSCRIBE_CPU_ONLY_FLAG, TRANSCRIBE_LOG_LEVEL_ENV, TRANSCRIBE_LOG_LINE_PREFIX,
    TRANSCRIBE_WIRE_PROTOCOL_VERSION, TRANSCRIBE_WORKER_FLAG, TranscribeBackend,
    TranscribeDeviceInfo, TranscribeLoadedInfo, TranscribeRunOptions, TranscribeStreamOptions,
    TranscribeStreamText, TranscribeStreamUpdate, TranscribeTranscript, WorkerRequest,
    WorkerResponse, encode_message, read_message,
};

use super::process_tree::SupervisedStdChild;
use super::receipts::PackageLeaseLock;

/// Environment variable overriding worker executable discovery.
pub const TRANSCRIBE_WORKER_EXE_ENV: &str = "KIKI_VOICE_TRANSCRIBE_EXE";

/// Spawn, backend init and device listing (GPU listing may compile Metal shaders on macOS).
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// Model loads stay generous: a slow load is slow, not hung.
const LOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// Floor for stream calls that do no decoding (begin, reset).
const CALL_FLOOR: Duration = Duration::from_secs(30);
/// How long a worker gets to exit after its stdin closes before it is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Native stderr lines kept for crash reports (a `GGML_ASSERT` lands here right before abort).
const STDERR_TAIL_LINES: usize = 64;
const SAMPLE_RATE: f64 = 16_000.0;

/// How long decoding work may take before its worker counts as hung, by device.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Deadlines {
    call_floor: Duration,
    run_floor: Duration,
    audio_factor: f64,
}

const GPU_DEADLINES: Deadlines = Deadlines {
    call_floor: Duration::from_secs(30),
    run_floor: Duration::from_secs(60),
    audio_factor: 10.0,
};

/// A single CPU feed or finalize can take well over 10 s, and a large model on an
/// older CPU runs slower than real time.
const CPU_DEADLINES: Deadlines = Deadlines {
    call_floor: Duration::from_secs(120),
    run_floor: Duration::from_secs(300),
    audio_factor: 20.0,
};

impl Deadlines {
    fn for_device(on_gpu: bool) -> Self {
        if on_gpu { GPU_DEADLINES } else { CPU_DEADLINES }
    }

    fn audio(&self, samples: usize) -> Duration {
        self.call_floor.max(Duration::from_secs_f64(
            samples as f64 / SAMPLE_RATE * self.audio_factor,
        ))
    }

    fn run(&self, samples: usize) -> Duration {
        self.run_floor.max(self.audio(samples))
    }
}

fn ms_to_samples(ms: i64) -> usize {
    (ms.max(0) as usize) * (SAMPLE_RATE as usize / 1000)
}

/// What to load. The supervisor keeps it so a dead worker can be replaced transparently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSpec {
    pub path: PathBuf,
    pub backend: TranscribeBackend,
    pub device: DeviceSelector,
}

impl LoadSpec {
    /// An explicitly chosen device (`Index`) never falls back to CPU: failures are reported.
    pub fn pinned(&self) -> bool {
        matches!(self.device, DeviceSelector::Index(_))
    }

    pub fn cpu_only(&self) -> bool {
        self.backend == TranscribeBackend::Cpu
    }

    pub fn cpu(&self) -> Self {
        Self {
            path: self.path.clone(),
            backend: TranscribeBackend::Cpu,
            device: DeviceSelector::Auto,
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    /// [`TranscribeSupervisor::cancel`] stopped the work.
    Cancelled,
    /// No model, a transcribe.cpp error, or a worker failure that could not be recovered.
    Failed(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("transcription was cancelled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EngineError {}

/// Names one caller's work; see [`TranscribeSupervisor::cancel_mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelMark(u64);

/// The result of one stream feed handed to the stream's callback.
pub struct StreamProgress {
    pub update: TranscribeStreamUpdate,
    /// Present only when committed or tentative text changed.
    pub text: Option<TranscribeStreamText>,
    /// Time from sending the frame to the worker until its answer.
    pub elapsed: Duration,
}

pub struct Finalized {
    pub update: TranscribeStreamUpdate,
    pub text: TranscribeStreamText,
    /// The model's detected language, when asked for.
    pub language: Option<String>,
    pub elapsed: Duration,
}

type Reply<T> = mpsc::Sender<T>;
type OnProgress = Box<dyn FnMut(StreamProgress) + Send>;

enum Command {
    EnsureLoaded {
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
        epoch: u64,
        reply: Reply<Result<TranscribeLoadedInfo, EngineError>>,
    },
    Load {
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
        epoch: u64,
        reply: Reply<Result<TranscribeLoadedInfo, EngineError>>,
    },
    Unload(Reply<()>),
    Shutdown(Reply<()>),
    Transcribe {
        pcm: Vec<f32>,
        run: TranscribeRunOptions,
        epoch: u64,
        reply: Reply<Result<TranscribeTranscript, EngineError>>,
    },
    StreamBegin {
        active: ActiveStream,
        run: TranscribeRunOptions,
        stream: TranscribeStreamOptions,
        reply: Reply<Result<(), EngineError>>,
    },
    Feed {
        id: u64,
        pcm: Vec<f32>,
    },
    Finalize {
        id: u64,
        want_language: bool,
        epoch: u64,
        reply: Reply<Result<Option<Finalized>, EngineError>>,
    },
    StreamReset {
        id: u64,
        reply: Option<Reply<()>>,
    },
}

struct WorkerExeConfig {
    exe_override: Option<PathBuf>,
    config_dir: PathBuf,
}

impl WorkerExeConfig {
    fn resolve(&self) -> io::Result<PathBuf> {
        if let Some(exe) = &self.exe_override {
            if exe.is_file() {
                return Ok(exe.clone());
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "voice-transcribe worker executable not found at {}",
                    exe.display()
                ),
            ));
        }
        locate_worker_exe(&self.config_dir)
    }
}

/// Find the `voice-transcribe` worker without starting it: the environment override, then next
/// to the running executable (packaged layout), then a source checkout, then `<config>/voice`.
pub(crate) fn locate_worker_exe(config_dir: &Path) -> io::Result<PathBuf> {
    if let Some(env_exe) = std::env::var_os(TRANSCRIBE_WORKER_EXE_ENV)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        if env_exe.is_file() {
            return Ok(env_exe);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "环境变量 {TRANSCRIBE_WORKER_EXE_ENV} 指向的转写组件不存在：{}",
                env_exe.display()
            ),
        ));
    }

    let file_name = format!("voice-transcribe{}", std::env::consts::EXE_SUFFIX);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let mut candidates = Vec::new();
    if let Some(dir) = &exe_dir {
        candidates.push(dir.join(&file_name));
        candidates.push(dir.join("bin").join(&file_name));
        candidates.push(dir.join("resources").join(&file_name));
    }
    // A release build must not run a binary just because it sits under the directory the user
    // happened to start it from, so only debug builds search upwards from there.
    let cwd = cfg!(debug_assertions)
        .then(|| std::env::current_dir().ok())
        .flatten();
    for root in exe_dir.iter().chain(&cwd) {
        for dir in root.ancestors().take(6) {
            for target in [dir.join("workers/voice-transcribe/target"), dir.join("target")] {
                candidates.push(target.join("release").join(&file_name));
                candidates.push(target.join("debug").join(&file_name));
            }
        }
    }
    let voice_dir = config_dir.join("voice");
    candidates.push(voice_dir.join("bin").join(&file_name));
    candidates.push(voice_dir.join("runtime").join(&file_name));

    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "找不到转写组件 {file_name}，它应与主程序放在同一目录。请重新安装应用，或用环境变量 {TRANSCRIBE_WORKER_EXE_ENV} 指定它的位置"
                ),
            )
        })
}

/// State readable without going through the owner queue.
struct Shared {
    exe: WorkerExeConfig,
    /// Whether this host may use a GPU at all. When not, every worker is CPU-only.
    gpu_allowed: bool,
    /// A worker with GPU backends crashed or hung (backend init, device listing, load or
    /// inference). Models load in CPU-only workers and devices are not listed again.
    gpu_unavailable: AtomicBool,
    /// The logically loaded model (stays set while its worker is replaced after a crash/cancel).
    loaded: Mutex<Option<TranscribeLoadedInfo>>,
    /// The spec that produced [`Shared::loaded`], used to avoid restarting an identical load.
    loaded_spec: Mutex<Option<LoadSpec>>,
    /// Compute devices as last listed by a worker; `None` until one has.
    devices: Mutex<Option<Vec<TranscribeDeviceInfo>>>,
    /// Held for the length of a device probe so concurrent callers wait for one probe.
    probing: Mutex<()>,
    /// The next caller's epoch. Every caller works under its own.
    next_epoch: AtomicU64,
    /// Work under an epoch below this one was stopped by `cancel()`.
    cancelled_below: AtomicU64,
    /// Later epochs stopped one by one by `cancel_since()`.
    cancelled_epochs: Mutex<BTreeSet<u64>>,
    /// The call the owner is waiting on, if any. A cancel takes it and kills its worker.
    in_flight: Mutex<Option<InFlight>>,
    /// Bumped by every `unload()` as it is called so the model reads unloaded at once.
    unloads_requested: AtomicU64,
    next_id: AtomicU64,
    /// Live model-worker PID (`0` when no worker is resident).
    worker_pid: AtomicU32,
    /// Last 64 stderr lines from the current/last worker (raw native + structured logs).
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

struct InFlight {
    what: &'static str,
    epoch: u64,
    control: Arc<Control>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(exe: WorkerExeConfig) -> Self {
        Self {
            exe,
            gpu_allowed: true,
            gpu_unavailable: AtomicBool::new(false),
            loaded: Mutex::new(None),
            loaded_spec: Mutex::new(None),
            devices: Mutex::new(None),
            probing: Mutex::new(()),
            next_epoch: AtomicU64::new(0),
            cancelled_below: AtomicU64::new(0),
            cancelled_epochs: Mutex::new(BTreeSet::new()),
            in_flight: Mutex::new(None),
            unloads_requested: AtomicU64::new(0),
            next_id: AtomicU64::new(0),
            worker_pid: AtomicU32::new(0),
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES))),
        }
    }

    fn gpu_unavailable(&self) -> bool {
        self.gpu_unavailable.load(Ordering::Acquire)
    }

    fn mark_gpu_unavailable(&self, reason: impl fmt::Display) {
        if !self.gpu_unavailable.swap(true, Ordering::AcqRel) {
            tracing::warn!("Transcription GPU marked unavailable: {reason}");
        }
    }

    fn new_epoch(&self) -> u64 {
        self.next_epoch.fetch_add(1, Ordering::SeqCst)
    }

    fn cancelled_since(&self, epoch: u64) -> bool {
        epoch < self.cancelled_below.load(Ordering::SeqCst)
            || lock(&self.cancelled_epochs).contains(&epoch)
    }

    /// Kill the worker if `ours` accepts the call it is answering. Returns whether it did.
    fn kill_in_flight(&self, ours: impl FnOnce(u64) -> bool) -> bool {
        let Some(call) = lock(&self.in_flight).take_if(|call| ours(call.epoch)) else {
            return false;
        };
        tracing::info!(
            "Cancelling the {} by stopping its worker (pid {})",
            call.what,
            call.control.pid
        );
        call.control.kill();
        true
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn set_devices(&self, new_devices: Vec<TranscribeDeviceInfo>) {
        let mut current = lock(&self.devices);
        if let Some(old) = current.as_ref() {
            let identity = |d: &TranscribeDeviceInfo| (d.key.clone(), d.index);
            if !old.iter().map(identity).eq(new_devices.iter().map(identity)) {
                tracing::info!(
                    "transcribe-cpp compute devices changed: [{}]",
                    new_devices
                        .iter()
                        .map(|d| format!("{} ({})", d.name, d.kind))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        *current = Some(new_devices);
    }

    /// Start a model-less worker just to list devices. If it may use the GPU and crashes or
    /// hangs doing so, the GPU is marked unavailable.
    fn probe_devices(&self) {
        let cpu_only = !self.gpu_allowed;
        match self.hello(cpu_only, true) {
            Ok(worker) => drop(worker),
            Err(failure) => {
                tracing::error!(
                    "Could not start a transcription worker to list compute devices: {failure}"
                );
                if failure.worker_lost() && !cpu_only {
                    self.mark_gpu_unavailable(format!(
                        "a worker with GPU backends {failure} while listing compute devices"
                    ));
                }
            }
        }
    }

    /// Start a worker and say hello, publishing its device list if it lists one.
    /// When `epoch` is `Some`, registers the in-flight handshake so `cancel()` kills a hung
    /// startup immediately and returns `Failure::Cancelled`.
    fn hello(&self, cpu_only: bool, list_devices: bool) -> Result<Worker, Failure> {
        self.hello_cancellable(cpu_only, list_devices, None)
    }

    fn hello_cancellable(
        &self,
        cpu_only: bool,
        list_devices: bool,
        epoch: Option<u64>,
    ) -> Result<Worker, Failure> {
        if let Some(ep) = epoch
            && self.cancelled_since(ep)
        {
            return Err(Failure::Cancelled);
        }
        let exe = self.exe.resolve().map_err(Failure::Spawn)?;
        let mut worker = Worker::spawn(cpu_only, &exe, Arc::clone(&self.stderr_tail))?;
        let request = WorkerRequest::Hello { list_devices };
        let response = match epoch {
            Some(ep) => worker.call_cancellable(&request, None, HELLO_TIMEOUT, self, ep)?,
            None => worker.call(&request, None, HELLO_TIMEOUT)?,
        };
        match response {
            WorkerResponse::Hello {
                protocol_version,
                devices,
            } => {
                if let Some(version) = protocol_version
                    && version != TRANSCRIBE_WIRE_PROTOCOL_VERSION
                {
                    return Err(Failure::Remote(format!(
                        "voice-transcribe protocol version {version} is incompatible with expected version {TRANSCRIBE_WIRE_PROTOCOL_VERSION}"
                    )));
                }
                if let Some(devices) = devices {
                    self.set_devices(devices);
                }
                Ok(worker)
            }
            other => Err(unexpected(&other)),
        }
    }
}

/// Owns the one transcribe.cpp worker slot. Cheap to clone across threads via `Arc`.
pub struct TranscribeSupervisor {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl TranscribeSupervisor {
    /// Start the owner thread. No worker runs until something needs one.
    pub fn new(config_dir: PathBuf) -> Self {
        Self::create(config_dir, None)
    }

    /// Like [`Self::new`], but pins the worker executable (tests / packaged layouts).
    pub fn with_worker_exe(config_dir: PathBuf, exe: PathBuf) -> Self {
        Self::create(config_dir, Some(exe))
    }

    fn create(config_dir: PathBuf, exe_override: Option<PathBuf>) -> Self {
        let (commands, queue) = mpsc::channel();
        let shared = Arc::new(Shared::new(WorkerExeConfig {
            exe_override,
            config_dir,
        }));
        let owner = Owner {
            shared: Arc::clone(&shared),
            worker: None,
            spec: None,
            package_leases: Vec::new(),
            stream: None,
            unloads_done: 0,
            gpu_backend_error: false,
        };
        if let Err(err) = thread::Builder::new()
            .name("transcribe-engine".into())
            .spawn(move || owner.run(queue))
        {
            tracing::error!("failed to start transcription engine thread: {err}");
        }
        Self { commands, shared }
    }

    fn ask<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.commands.send(command(reply)).ok()?;
        answer.recv().ok()
    }

    /// Load a model, replacing the current one. The old worker fully exits before the new
    /// one starts, so two models are never held at once.
    pub fn load(&self, spec: LoadSpec) -> Result<TranscribeLoadedInfo, EngineError> {
        self.load_with_leases(spec, Vec::new())
    }

    /// Like [`Self::load`], holding `leases` across the entire lifetime of the loaded worker
    /// until it is replaced, unloaded, or shut down.
    pub fn load_with_leases(
        &self,
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
    ) -> Result<TranscribeLoadedInfo, EngineError> {
        let epoch = self.shared.new_epoch();
        self.ask(|reply| Command::Load {
            spec,
            leases,
            epoch,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))
    }

    /// Load `spec` unless the same spec is already resident with a live worker, in which case
    /// the existing worker (same PID) and its [`TranscribeLoadedInfo`] are reused.
    pub fn ensure_loaded(&self, spec: LoadSpec) -> Result<TranscribeLoadedInfo, EngineError> {
        self.ensure_loaded_with_leases(spec, Vec::new())
    }

    /// Like [`Self::ensure_loaded`], keeping `leases` held while the worker remains resident.
    pub fn ensure_loaded_with_leases(
        &self,
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
    ) -> Result<TranscribeLoadedInfo, EngineError> {
        self.ensure_loaded_since(self.cancel_mark(), spec, leases)
    }

    /// [`Self::ensure_loaded_with_leases`] as part of the work under `mark`.
    pub(crate) fn ensure_loaded_since(
        &self,
        mark: CancelMark,
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
    ) -> Result<TranscribeLoadedInfo, EngineError> {
        let epoch = mark.0;
        self.ask(|reply| Command::EnsureLoaded {
            spec,
            leases,
            epoch,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))
    }

    /// Unload the model without waiting. Reads as unloaded at once; the unload is queued ahead
    /// of anything requested later. [`Unloading::wait`] returns once the worker has exited.
    pub fn unload(&self) -> Unloading {
        let (reply, exited) = mpsc::channel();
        {
            let mut loaded = lock(&self.shared.loaded);
            self.shared.unloads_requested.fetch_add(1, Ordering::SeqCst);
            *loaded = None;
            *lock(&self.shared.loaded_spec) = None;
            if self.commands.send(Command::Unload(reply)).is_err() {
                return Unloading(None);
            }
        }
        Unloading(Some(exited))
    }

    /// Gracefully shut the resident worker down (`Shutdown` request + stdin close) and stop
    /// the owner thread. Cancels any in-flight `Hello`/`Load`/`Run` first so a slow/hung load
    /// is terminated immediately rather than blocking shutdown (`B2-1`).
    pub fn shutdown(&self) {
        self.cancel();
        let (reply, done) = mpsc::channel();
        if self.commands.send(Command::Shutdown(reply)).is_ok() {
            let _ = done.recv_timeout(SHUTDOWN_GRACE + Duration::from_secs(4));
        }
        *lock(&self.shared.loaded) = None;
        *lock(&self.shared.loaded_spec) = None;
        self.shared.worker_pid.store(0, Ordering::SeqCst);
    }

    /// The loaded model snapshot; never waits on the queue.
    pub fn current_loaded(&self) -> Option<TranscribeLoadedInfo> {
        lock(&self.shared.loaded).clone()
    }

    /// The spec currently loaded (or being reloaded after a worker loss).
    pub fn loaded_spec(&self) -> Option<LoadSpec> {
        lock(&self.shared.loaded_spec).clone()
    }

    /// PID of the resident model worker, if any.
    pub fn worker_pid(&self) -> Option<u32> {
        let pid = self.shared.worker_pid.load(Ordering::SeqCst);
        (pid != 0).then_some(pid)
    }

    /// Last 64 stderr lines (raw native output and structured `\u{1}` log lines).
    pub fn stderr_tail(&self) -> Vec<String> {
        lock(&self.shared.stderr_tail).iter().cloned().collect()
    }

    /// Transcribe 16 kHz mono f32 PCM with the loaded model.
    pub fn transcribe(
        &self,
        pcm: Vec<f32>,
        options: TranscribeRunOptions,
    ) -> Result<TranscribeTranscript, EngineError> {
        self.transcribe_since(self.cancel_mark(), pcm, options)
    }

    /// A mark for everything one caller is about to do. `cancel_since(mark)` and any `cancel()`
    /// after this stop all of it together.
    pub fn cancel_mark(&self) -> CancelMark {
        CancelMark(self.shared.new_epoch())
    }

    /// [`Self::transcribe`] as part of the work under `mark`.
    pub fn transcribe_since(
        &self,
        mark: CancelMark,
        pcm: Vec<f32>,
        options: TranscribeRunOptions,
    ) -> Result<TranscribeTranscript, EngineError> {
        let epoch = mark.0;
        self.ask(|reply| Command::Transcribe {
            pcm,
            run: options,
            epoch,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))
    }

    /// Begin a live stream on the loaded model. `on_progress` runs on the owner thread after
    /// every feed, so it must not block or call back into the supervisor.
    pub fn stream_begin(
        &self,
        run: TranscribeRunOptions,
        stream: TranscribeStreamOptions,
        on_progress: impl FnMut(StreamProgress) + Send + 'static,
    ) -> Result<StreamHandle, EngineError> {
        self.stream_begin_since(self.cancel_mark(), run, stream, on_progress)
    }

    /// [`Self::stream_begin`] as part of the work under `mark`.
    pub(crate) fn stream_begin_since(
        &self,
        mark: CancelMark,
        run: TranscribeRunOptions,
        stream: TranscribeStreamOptions,
        on_progress: impl FnMut(StreamProgress) + Send + 'static,
    ) -> Result<StreamHandle, EngineError> {
        let id = self.shared.next_id();
        let epoch = mark.0;
        let closed = Arc::new(AtomicBool::new(false));
        self.ask(|reply| Command::StreamBegin {
            active: ActiveStream {
                id,
                epoch,
                closed: Arc::clone(&closed),
                on_progress: Box::new(on_progress),
                pending_ms: 0,
            },
            run,
            stream,
            reply,
        })
        .unwrap_or_else(|| Err(engine_stopped()))?;
        Ok(StreamHandle {
            id,
            epoch,
            closed,
            commands: self.commands.clone(),
            finished: false,
        })
    }

    /// Feed one 16 kHz mono f32 chunk into a stream handle.
    pub fn stream_feed(&self, stream: &StreamHandle, pcm: Vec<f32>) {
        stream.feed(pcm);
    }

    /// Flush a stream and return its final text (`Ok(None)` when the stream was lost).
    pub fn stream_finalize(
        &self,
        stream: StreamHandle,
        want_language: bool,
    ) -> Result<Option<Finalized>, EngineError> {
        stream.finalize(want_language)
    }

    /// Explicitly reset a stream without finalizing, waiting for the worker acknowledgement.
    pub fn stream_reset(&self, stream: StreamHandle) {
        stream.reset();
    }

    /// Stop the in-flight work and any queued behind it. Bypasses the queue and kills the
    /// worker doing the work, so the next use starts a fresh worker and reloads the model.
    pub fn cancel(&self) {
        let below = self.shared.next_epoch.load(Ordering::SeqCst);
        self.shared.cancelled_below.fetch_max(below, Ordering::SeqCst);
        lock(&self.shared.cancelled_epochs).retain(|epoch| *epoch >= below);
        self.shared.kill_in_flight(|_| true);
    }

    /// Stop only the work under `mark`. What other callers queued behind it still runs, on a
    /// fresh worker if this one had to be killed, which the result tells.
    pub fn cancel_since(&self, mark: CancelMark) -> bool {
        lock(&self.shared.cancelled_epochs).insert(mark.0);
        self.shared.kill_in_flight(|epoch| epoch == mark.0)
    }

    /// Compute devices as last listed by a worker. If none listed yet, starts a short-lived
    /// model-less worker on the caller's thread to list them.
    pub fn probe_devices(&self) -> Option<Vec<TranscribeDeviceInfo>> {
        let _probing = lock(&self.shared.probing);
        if lock(&self.shared.devices).is_none() && !self.shared.gpu_unavailable() {
            self.shared.probe_devices();
        }
        lock(&self.shared.devices).clone()
    }
}

/// An unload in progress; see [`TranscribeSupervisor::unload`].
pub struct Unloading(Option<mpsc::Receiver<()>>);

impl Unloading {
    /// Wait until the worker has exited; `false` when it did not within the grace period.
    pub fn wait(self) -> bool {
        self.0.is_none_or(|exited| {
            exited
                .recv_timeout(SHUTDOWN_GRACE + Duration::from_secs(2))
                .is_ok()
        })
    }
}

/// A live stream in the worker. Feeds are queued in order with finalize.
pub struct StreamHandle {
    id: u64,
    epoch: u64,
    closed: Arc<AtomicBool>,
    commands: mpsc::Sender<Command>,
    finished: bool,
}

impl StreamHandle {
    pub fn feed(&self, pcm: Vec<f32>) {
        let _ = self.commands.send(Command::Feed { id: self.id, pcm });
    }

    /// Flush the stream and return its final text. `Ok(None)` if the stream was lost or
    /// failed; fall back to batch transcription then. `Err(Cancelled)` if cancelled.
    pub fn finalize(mut self, want_language: bool) -> Result<Option<Finalized>, EngineError> {
        self.finished = true;
        let (reply, answer) = mpsc::channel();
        let command = Command::Finalize {
            id: self.id,
            want_language,
            epoch: self.epoch,
            reply,
        };
        if self.commands.send(command).is_err() {
            return Ok(None);
        }
        answer.recv().unwrap_or(Ok(None))
    }

    /// Reset and close the stream without producing a final result.
    pub fn reset(mut self) {
        self.finished = true;
        let (reply, done) = mpsc::channel();
        if self
            .commands
            .send(Command::StreamReset {
                id: self.id,
                reply: Some(reply),
            })
            .is_ok()
        {
            let _ = done.recv_timeout(CALL_FLOOR);
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        if !self.finished {
            // Queued feeds for this stream are skipped from here on.
            self.closed.store(true, Ordering::Release);
            let _ = self.commands.send(Command::StreamReset {
                id: self.id,
                reply: None,
            });
        }
    }
}

fn engine_stopped() -> EngineError {
    EngineError::Failed("the transcription engine has stopped".to_string())
}

fn not_loaded() -> EngineError {
    EngineError::Failed("no transcription model is loaded".to_string())
}

/// How a call to the worker failed.
#[derive(Debug)]
enum Failure {
    Spawn(io::Error),
    Remote(String),
    Crashed(String),
    Hung(Duration),
    Backend(String),
    Cancelled,
}

impl Failure {
    fn worker_lost(&self) -> bool {
        matches!(self, Self::Crashed(_) | Self::Hung(_) | Self::Backend(_))
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to start transcription worker: {e}"),
            Self::Remote(message) => f.write_str(message),
            Self::Crashed(detail) => write!(f, "transcription worker crashed ({detail})"),
            Self::Hung(t) => write!(f, "transcription worker did not respond within {t:?}"),
            Self::Backend(message) => write!(f, "transcription backend failed ({message})"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Self::Spawn(err)
    }
}

impl From<Failure> for EngineError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Cancelled => Self::Cancelled,
            other => Self::Failed(other.to_string()),
        }
    }
}

fn unexpected(response: &WorkerResponse) -> Failure {
    Failure::Remote(format!(
        "unexpected transcription worker response: {response:?}"
    ))
}

// --- Owner thread ---------------------------------------------------------

struct ActiveStream {
    id: u64,
    epoch: u64,
    closed: Arc<AtomicBool>,
    on_progress: OnProgress,
    pending_ms: i64,
}

struct Owner {
    shared: Arc<Shared>,
    worker: Option<Worker>,
    /// The model the app asked for. Outlives its worker: after a crash, hang or cancel the
    /// next use starts a fresh worker for it.
    spec: Option<LoadSpec>,
    /// Cross-process shared read locks for the currently loaded model package + dependencies +
    /// runtime, held from before spawn until after the worker process exits.
    package_leases: Vec<PackageLeaseLock>,
    stream: Option<ActiveStream>,
    unloads_done: u64,
    /// A backend error on the GPU since its last successful run.
    gpu_backend_error: bool,
}

impl Owner {
    fn run(mut self, queue: mpsc::Receiver<Command>) {
        while let Ok(command) = queue.recv() {
            match command {
                Command::EnsureLoaded {
                    spec,
                    leases,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.ensure_loaded(spec, leases, epoch));
                }
                Command::Load {
                    spec,
                    leases,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.load(spec, leases, epoch));
                }
                Command::Unload(reply) => {
                    self.unload();
                    self.unloads_done += 1;
                    let _ = reply.send(());
                }
                Command::Shutdown(reply) => {
                    self.shutdown();
                    self.unloads_done += 1;
                    let _ = reply.send(());
                    return;
                }
                Command::Transcribe {
                    pcm,
                    run,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.transcribe(&pcm, &run, epoch));
                }
                Command::StreamBegin {
                    active,
                    run,
                    stream,
                    reply,
                } => {
                    let _ = reply.send(self.stream_begin(active, &run, &stream));
                }
                Command::Feed { id, pcm } => self.feed(id, &pcm),
                Command::Finalize {
                    id,
                    want_language,
                    epoch,
                    reply,
                } => {
                    let _ = reply.send(self.finalize(id, want_language, epoch));
                }
                Command::StreamReset { id, reply } => {
                    if self.stream.as_ref().is_some_and(|s| s.id == id) {
                        self.end_stream();
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(());
                    }
                }
            }
        }
        // Every handle is gone.
        self.unload();
    }

    fn ensure_loaded(
        &mut self,
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
        epoch: u64,
    ) -> Result<TranscribeLoadedInfo, EngineError> {
        if self.shared.cancelled_since(epoch) {
            return Err(EngineError::Cancelled);
        }
        if self.spec.as_ref() == Some(&spec) {
            if self.package_leases.is_empty() && !leases.is_empty() {
                self.package_leases = leases;
            }
            self.ensure_worker_for_epoch(Some(epoch))?;
            if let Some(info) = self.worker.as_ref().and_then(|w| w.info.clone()) {
                return Ok(info);
            }
            // Reload if worker had no info yet while preserving leases.
            let retained = std::mem::take(&mut self.package_leases);
            return self.load(spec, retained, epoch);
        }
        self.load(spec, leases, epoch)
    }

    fn load(
        &mut self,
        spec: LoadSpec,
        leases: Vec<PackageLeaseLock>,
        epoch: u64,
    ) -> Result<TranscribeLoadedInfo, EngineError> {
        self.unload();
        if self.shared.cancelled_since(epoch) {
            return Err(EngineError::Cancelled);
        }
        self.spec = Some(spec);
        self.package_leases = leases;
        let result = self.start(Some(epoch));
        if result.is_err() {
            self.spec = None;
            self.package_leases.clear();
        }
        result
    }

    fn unload(&mut self) {
        // The worker's exit ends any stream; no need to reset it first.
        self.stream = None;
        if let Some(worker) = self.worker.take() {
            let started = Instant::now();
            let pid = worker.control.pid;
            drop(worker);
            tracing::debug!(
                "Transcription worker (pid {pid}) stopped in {}ms",
                started.elapsed().as_millis()
            );
        }
        self.spec = None;
        self.package_leases.clear();
        self.shared.worker_pid.store(0, Ordering::SeqCst);
        *lock(&self.shared.loaded) = None;
        *lock(&self.shared.loaded_spec) = None;
    }

    fn shutdown(&mut self) {
        self.stream = None;
        if let Some(mut worker) = self.worker.take() {
            let pid = worker.control.pid;
            match worker.call(&WorkerRequest::Shutdown, None, SHUTDOWN_GRACE) {
                Ok(_) => {}
                Err(err) => tracing::debug!("Transcription worker (pid {pid}) shutdown reply: {err}"),
            }
            drop(worker);
            tracing::debug!("Transcription worker (pid {pid}) shut down");
        }
        self.spec = None;
        self.package_leases.clear();
        self.shared.worker_pid.store(0, Ordering::SeqCst);
        *lock(&self.shared.loaded) = None;
        *lock(&self.shared.loaded_spec) = None;
    }

    /// The spec a fresh worker should load: CPU while the GPU is marked unavailable unless the
    /// device was chosen explicitly.
    fn effective_spec(&self, spec: &LoadSpec) -> LoadSpec {
        if spec.pinned() || spec.cpu_only() || !self.shared.gpu_unavailable() {
            return spec.clone();
        }
        tracing::info!("Loading the transcription model on CPU: the GPU failed earlier");
        spec.cpu()
    }

    /// Whether a worker for `spec` registers only the CPU backends.
    fn cpu_only_worker(&self, spec: &LoadSpec) -> bool {
        spec.cpu_only() || !self.shared.gpu_allowed
    }

    fn start_worker(
        &self,
        spec: &LoadSpec,
        epoch: Option<u64>,
    ) -> Result<(Worker, TranscribeLoadedInfo), Failure> {
        let cpu_only = self.cpu_only_worker(spec);
        let mut worker = self.shared.hello_cancellable(cpu_only, !cpu_only, epoch)?;
        let info = match epoch {
            Some(ep) => worker.load_cancellable(spec, &self.shared, ep)?,
            None => worker.load(spec)?,
        };
        Ok((worker, info))
    }

    /// Start a worker and load the current spec in it. If a worker with GPU backends is lost on
    /// the way (backend init, device listing or load), mark the GPU unavailable and retry once
    /// in a CPU-only worker. Never retries when cancelled (`Failure::Cancelled`).
    fn start(&mut self, epoch: Option<u64>) -> Result<TranscribeLoadedInfo, EngineError> {
        let spec = self.spec.clone().ok_or_else(not_loaded)?;
        let started = Instant::now();
        let wanted = self.effective_spec(&spec);
        let (worker, info) = match self.start_worker(&wanted, epoch) {
            Ok(started) => started,
            Err(Failure::Cancelled) => return Err(EngineError::Cancelled),
            Err(failure)
                if failure.worker_lost() && !self.cpu_only_worker(&wanted) && !wanted.pinned() =>
            {
                if let Some(ep) = epoch
                    && self.shared.cancelled_since(ep)
                {
                    return Err(EngineError::Cancelled);
                }
                self.shared.mark_gpu_unavailable(format!(
                    "a worker for '{}' with GPU backends {failure}",
                    wanted.path.display()
                ));
                tracing::warn!("Retrying in a CPU-only worker");
                self.start_worker(&wanted.cpu(), epoch)?
            }
            Err(failure) => return Err(failure.into()),
        };
        if let Some(ep) = epoch
            && self.shared.cancelled_since(ep)
        {
            drop(worker);
            return Err(EngineError::Cancelled);
        }
        tracing::debug!(
            "Worker (pid {}) spawned and loaded the model in {}ms",
            worker.control.pid,
            started.elapsed().as_millis()
        );
        self.shared
            .worker_pid
            .store(worker.control.pid, Ordering::SeqCst);
        self.publish_loaded(&info);
        self.worker = Some(worker);
        Ok(info)
    }

    /// Report the model loaded unless an unload was requested since and is still queued.
    fn publish_loaded(&self, info: &TranscribeLoadedInfo) {
        let mut loaded = lock(&self.shared.loaded);
        if self.shared.unloads_requested.load(Ordering::SeqCst) == self.unloads_done {
            *loaded = Some(info.clone());
            *lock(&self.shared.loaded_spec) = self.spec.clone();
        }
    }

    /// Make sure the slot holds a worker with the model loaded, starting a fresh one if the
    /// last one died or was cancelled.
    fn ensure_worker(&mut self) -> Result<(), EngineError> {
        self.ensure_worker_for_epoch(None)
    }

    fn ensure_worker_for_epoch(&mut self, epoch: Option<u64>) -> Result<(), EngineError> {
        if self.worker.is_some() {
            return Ok(());
        }
        if self.spec.is_none() {
            return Err(not_loaded());
        }
        tracing::info!("Starting a fresh transcription worker for the loaded model");
        if let Err(err) = self.start(epoch) {
            self.spec = None;
            self.package_leases.clear();
            self.shared.worker_pid.store(0, Ordering::SeqCst);
            *lock(&self.shared.loaded) = None;
            *lock(&self.shared.loaded_spec) = None;
            return Err(err);
        }
        Ok(())
    }

    /// Drop a worker that crashed, hung or hit a backend error. If it was on a GPU, mark the
    /// GPU unavailable so the next worker uses CPU, except after a first backend error.
    /// Keeps `self.package_leases` alive while `self.spec` remains armed for automatic worker
    /// restart (`B1-2`); callers that abandon retries clear `self.package_leases`.
    fn worker_lost(&mut self, during: &str, failure: &Failure) -> bool {
        let info = self.worker.take().and_then(|worker| worker.info.clone());
        self.shared.worker_pid.store(0, Ordering::SeqCst);
        let pinned = self.spec.as_ref().is_some_and(LoadSpec::pinned);
        match info {
            Some(info) if info.on_gpu => {
                if matches!(failure, Failure::Backend(_)) && !self.gpu_backend_error {
                    self.gpu_backend_error = true;
                    tracing::warn!(
                        "{failure} during {during} on GPU '{}' ({}); restarting the worker",
                        info.device,
                        info.backend
                    );
                } else if !pinned {
                    self.shared.mark_gpu_unavailable(format!(
                        "{failure} during {during} on GPU '{}' ({})",
                        info.device, info.backend
                    ));
                }
                true
            }
            _ => false,
        }
    }

    fn deadlines(&self) -> Deadlines {
        Deadlines::for_device(self.worker_on_gpu())
    }

    fn worker_on_gpu(&self) -> bool {
        self.worker
            .as_ref()
            .and_then(|worker| worker.info.as_ref())
            .is_some_and(|info| info.on_gpu)
    }

    /// A call that `cancel()` can stop. Returns `Cancelled` if a cancel came after `epoch`,
    /// whatever the worker said.
    fn call_work(
        &mut self,
        request: &WorkerRequest,
        pcm: Option<&[f32]>,
        deadline: Duration,
        epoch: u64,
    ) -> Result<WorkerResponse, Failure> {
        let worker = self.worker.as_mut().expect("caller ensured a worker");
        let frame = encode_request(request, pcm)?;
        let sent = {
            let mut in_flight = lock(&self.shared.in_flight);
            if self.shared.cancelled_since(epoch) {
                return Err(Failure::Cancelled);
            }
            let sent = worker.control.send(frame);
            *in_flight = Some(InFlight {
                what: request_name(request),
                epoch,
                control: Arc::clone(&worker.control),
            });
            sent
        };
        let result = if sent {
            worker.wait(request, deadline)
        } else {
            Err(worker.died())
        };
        let killed = lock(&self.shared.in_flight).take().is_none();
        if killed || self.shared.cancelled_since(epoch) {
            if killed || result.as_ref().is_err_and(Failure::worker_lost) {
                self.worker = None;
                self.package_leases.clear();
                self.shared.worker_pid.store(0, Ordering::SeqCst);
            }
            return Err(Failure::Cancelled);
        }
        result
    }

    fn run_succeeded(&mut self) {
        if self.worker_on_gpu() {
            self.gpu_backend_error = false;
        }
    }

    /// Retry once after a crash, hang or backend error, on CPU if it happened on the GPU.
    fn transcribe(
        &mut self,
        pcm: &[f32],
        run: &TranscribeRunOptions,
        epoch: u64,
    ) -> Result<TranscribeTranscript, EngineError> {
        self.end_stream();
        let request = WorkerRequest::Run {
            options: run.clone(),
        };
        let mut retried = false;
        loop {
            if self.shared.cancelled_since(epoch) {
                return Err(EngineError::Cancelled);
            }
            self.ensure_worker()?;
            let deadline = self.deadlines().run(pcm.len());
            match self.call_work(&request, Some(pcm), deadline, epoch) {
                Ok(WorkerResponse::Transcript(transcript)) => {
                    self.run_succeeded();
                    return Ok(transcript);
                }
                Ok(other) => return Err(unexpected(&other).into()),
                Err(failure) if failure.worker_lost() => {
                    let on_gpu = self.worker_lost("transcription", &failure);
                    let pinned = self.spec.as_ref().is_some_and(LoadSpec::pinned);
                    let failed_on_cpu =
                        !on_gpu && matches!(failure, Failure::Hung(_) | Failure::Backend(_));
                    let fresh_gpu = on_gpu && !self.shared.gpu_unavailable();
                    if pinned || failed_on_cpu || (retried && !fresh_gpu) {
                        self.package_leases.clear();
                        return Err(failure.into());
                    }
                    if fresh_gpu {
                        tracing::warn!("Retrying the transcription in a fresh GPU worker");
                    } else {
                        tracing::warn!("Retrying the transcription in a fresh worker");
                        retried = true;
                    }
                }
                Err(failure) => return Err(failure.into()),
            }
        }
    }

    fn stream_begin(
        &mut self,
        active: ActiveStream,
        run: &TranscribeRunOptions,
        stream: &TranscribeStreamOptions,
    ) -> Result<(), EngineError> {
        self.end_stream();
        if self.shared.cancelled_since(active.epoch) {
            return Err(EngineError::Cancelled);
        }
        self.ensure_worker()?;
        let worker = self.worker.as_mut().expect("worker was just ensured");
        let request = WorkerRequest::StreamBegin {
            run: run.clone(),
            stream: stream.clone(),
        };
        match worker.call(&request, None, CALL_FLOOR) {
            Ok(WorkerResponse::Ok) => {
                self.stream = Some(active);
                Ok(())
            }
            Ok(other) => Err(unexpected(&other).into()),
            Err(failure) => {
                if failure.worker_lost() {
                    self.worker_lost("stream start", &failure);
                    self.package_leases.clear();
                }
                Err(failure.into())
            }
        }
    }

    fn feed(&mut self, id: u64, pcm: &[f32]) {
        let Some(stream) = self.stream.as_ref().filter(|s| s.id == id) else {
            return;
        };
        if stream.closed.load(Ordering::Acquire)
            || self.shared.cancelled_since(stream.epoch)
            || self.worker.is_none()
        {
            return;
        }
        let epoch = stream.epoch;
        let deadline = self
            .deadlines()
            .audio(pcm.len() + ms_to_samples(stream.pending_ms));
        let started = Instant::now();
        match self.call_work(&WorkerRequest::Feed, Some(pcm), deadline, epoch) {
            Ok(WorkerResponse::Fed { update, text }) => {
                let Some(stream) = self.stream.as_mut() else {
                    return;
                };
                stream.pending_ms = pending_ms(&update);
                let progress = StreamProgress {
                    update,
                    text,
                    elapsed: started.elapsed(),
                };
                if catch_unwind(AssertUnwindSafe(|| (stream.on_progress)(progress))).is_err() {
                    tracing::error!("Live transcription callback panicked");
                }
            }
            Ok(other) => tracing::warn!("Stream feed failed: {}", unexpected(&other)),
            Err(Failure::Remote(message)) => tracing::warn!("Stream feed failed: {message}"),
            Err(Failure::Cancelled) => {}
            Err(failure) => {
                self.stream = None;
                self.worker_lost("stream feed", &failure);
            }
        }
    }

    fn finalize(
        &mut self,
        id: u64,
        want_language: bool,
        epoch: u64,
    ) -> Result<Option<Finalized>, EngineError> {
        if self.shared.cancelled_since(epoch) {
            if self.stream.as_ref().is_some_and(|s| s.id == id) {
                self.end_stream();
            }
            return Err(EngineError::Cancelled);
        }
        let Some(stream) = self.stream.take_if(|s| s.id == id) else {
            return Ok(None);
        };
        if self.worker.is_none() {
            return Ok(None);
        }
        let deadline = self.deadlines().audio(ms_to_samples(stream.pending_ms));
        let started = Instant::now();
        match self.call_work(
            &WorkerRequest::Finalize { want_language },
            None,
            deadline,
            epoch,
        ) {
            Ok(WorkerResponse::Finalized {
                update,
                text,
                language,
            }) => {
                self.run_succeeded();
                Ok(Some(Finalized {
                    update,
                    text,
                    language,
                    elapsed: started.elapsed(),
                }))
            }
            Ok(other) => {
                tracing::error!("Stream finalize failed: {}", unexpected(&other));
                Ok(None)
            }
            Err(Failure::Cancelled) => {
                self.reset_worker_stream();
                Err(EngineError::Cancelled)
            }
            Err(Failure::Remote(message)) => {
                tracing::error!("Stream finalize failed: {message}");
                Ok(None)
            }
            Err(failure) => {
                self.worker_lost("stream finalize", &failure);
                Ok(None)
            }
        }
    }

    fn end_stream(&mut self) {
        if self.stream.take().is_some() {
            self.reset_worker_stream();
        }
    }

    fn reset_worker_stream(&mut self) {
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        match worker.call(&WorkerRequest::StreamReset, None, CALL_FLOOR) {
            Ok(_) => {}
            Err(Failure::Remote(message)) => tracing::debug!("Stream reset: {message}"),
            Err(failure) => {
                self.worker_lost("stream reset", &failure);
            }
        }
    }
}

fn pending_ms(update: &TranscribeStreamUpdate) -> i64 {
    update
        .buffered_ms
        .max(update.input_received_ms - update.audio_committed_ms)
        .max(0)
}

// --- Worker process handle ------------------------------------------------

struct Control {
    pid: u32,
    child: Mutex<SupervisedStdChild>,
    stdin: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
}

impl Control {
    fn send(&self, frame: Vec<u8>) -> bool {
        lock(&self.stdin)
            .as_ref()
            .is_some_and(|stdin| stdin.send(frame).is_ok())
    }

    /// Closing stdin tells the worker to exit (it exits cleanly on EOF at a frame boundary).
    fn close_stdin(&self) {
        lock(&self.stdin).take();
    }

    /// Deterministically terminate the whole worker process tree.
    fn kill(&self) {
        let mut child = lock(&self.child);
        child.terminate_tree();
    }
}

struct Worker {
    control: Arc<Control>,
    responses: mpsc::Receiver<WorkerResponse>,
    stderr_done: mpsc::Receiver<()>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    info: Option<TranscribeLoadedInfo>,
}

impl Worker {
    /// Start a worker process. A `cpu_only` worker never registers a GPU backend.
    fn spawn(
        cpu_only: bool,
        exe: &Path,
        stderr_tail: Arc<Mutex<VecDeque<String>>>,
    ) -> io::Result<Self> {
        let mut command = ProcessCommand::new(exe);
        command.arg(TRANSCRIBE_WORKER_FLAG);
        if cpu_only {
            command.arg(TRANSCRIBE_CPU_ONLY_FLAG);
        }
        let log_level = std::env::var(TRANSCRIBE_LOG_LEVEL_ENV).unwrap_or_else(|_| "info".into());
        command.env(TRANSCRIBE_LOG_LEVEL_ENV, log_level);
        if let Some(dir) = exe.parent() {
            command.current_dir(dir);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut supervised = SupervisedStdChild::spawn(command)?;
        let pid = supervised.id();
        let stdin = supervised.child.stdin.take();
        let stdout = supervised.child.stdout.take();
        let stderr = supervised.child.stderr.take();
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            supervised.terminate_tree();
            return Err(io::Error::other(
                "failed to capture worker stdio pipes",
            ));
        };

        lock(&stderr_tail).clear();
        let (stdin_tx, frames) = mpsc::channel();
        let (response_tx, responses) = mpsc::channel();
        let (stderr_done_tx, stderr_done) = mpsc::channel();
        let worker = Self {
            control: Arc::new(Control {
                pid,
                child: Mutex::new(supervised),
                stdin: Mutex::new(Some(stdin_tx)),
            }),
            responses,
            stderr_done,
            stderr_tail: Arc::clone(&stderr_tail),
            info: None,
        };

        thread::Builder::new()
            .name("transcribe-worker-in".into())
            .spawn(move || write_frames(stdin, frames))?;
        thread::Builder::new()
            .name("transcribe-worker-out".into())
            .spawn(move || read_responses(stdout, response_tx))?;
        let tail = Arc::clone(&stderr_tail);
        thread::Builder::new()
            .name("transcribe-worker-err".into())
            .spawn(move || {
                // Split on raw bytes: native code may write non-UTF-8 paths; `lines()` would
                // stop the loop there and lose the abort message.
                for line in BufReader::new(stderr).split(b'\n') {
                    let Ok(line) = line else { break };
                    let line = String::from_utf8_lossy(&line);
                    let line = line.strip_suffix('\r').unwrap_or(&line).to_string();
                    forward_worker_log(&line);
                    let mut tail = lock(&tail);
                    if tail.len() == STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
                let _ = stderr_done_tx.send(());
            })?;

        tracing::debug!(
            "Started {}transcription worker (pid {pid})",
            if cpu_only { "CPU-only " } else { "" }
        );
        Ok(worker)
    }

    fn load(&mut self, spec: &LoadSpec) -> Result<TranscribeLoadedInfo, Failure> {
        let request = WorkerRequest::Load {
            path: spec.path.clone(),
            backend: spec.backend,
            device: spec.device.clone(),
        };
        match self.call(&request, None, LOAD_TIMEOUT)? {
            WorkerResponse::Loaded(info) => {
                self.info = Some(info.clone());
                Ok(info)
            }
            other => Err(unexpected(&other)),
        }
    }

    /// Like [`Self::load`], registering the worker in `shared.in_flight` so `cancel()` kills a
    /// slow or hung model load immediately and returns `Failure::Cancelled` (`B2-1`/`B0-3`).
    fn load_cancellable(
        &mut self,
        spec: &LoadSpec,
        shared: &Shared,
        epoch: u64,
    ) -> Result<TranscribeLoadedInfo, Failure> {
        let request = WorkerRequest::Load {
            path: spec.path.clone(),
            backend: spec.backend,
            device: spec.device.clone(),
        };
        match self.call_cancellable(&request, None, LOAD_TIMEOUT, shared, epoch)? {
            WorkerResponse::Loaded(info) => {
                self.info = Some(info.clone());
                Ok(info)
            }
            other => Err(unexpected(&other)),
        }
    }

    fn call_cancellable(
        &mut self,
        request: &WorkerRequest,
        pcm: Option<&[f32]>,
        deadline: Duration,
        shared: &Shared,
        epoch: u64,
    ) -> Result<WorkerResponse, Failure> {
        let frame = encode_request(request, pcm)?;
        let sent = {
            let mut in_flight = lock(&shared.in_flight);
            if shared.cancelled_since(epoch) {
                return Err(Failure::Cancelled);
            }
            let sent = self.control.send(frame);
            *in_flight = Some(InFlight {
                what: request_name(request),
                epoch,
                control: Arc::clone(&self.control),
            });
            sent
        };
        let result = if sent {
            self.wait(request, deadline)
        } else {
            Err(self.died())
        };
        let killed = lock(&shared.in_flight).take().is_none();
        if killed || shared.cancelled_since(epoch) {
            return Err(Failure::Cancelled);
        }
        result
    }

    fn call(
        &mut self,
        request: &WorkerRequest,
        pcm: Option<&[f32]>,
        deadline: Duration,
    ) -> Result<WorkerResponse, Failure> {
        if !self.control.send(encode_request(request, pcm)?) {
            return Err(self.died());
        }
        self.wait(request, deadline)
    }

    fn wait(&mut self, request: &WorkerRequest, deadline: Duration) -> Result<WorkerResponse, Failure> {
        match self.responses.recv_timeout(deadline) {
            Ok(WorkerResponse::Error(message)) => Err(Failure::Remote(message)),
            Ok(WorkerResponse::BackendError(message)) => Err(Failure::Backend(message)),
            Ok(response) => Ok(response),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.control.kill();
                let tail = self.native_tail();
                tracing::error!(
                    "Transcription worker (pid {}) did not answer {} within {deadline:?}; killed it{}",
                    self.control.pid,
                    request_name(request),
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!(". Native output before the hang:\n{}", tail.join("\n"))
                    }
                );
                Err(Failure::Hung(deadline))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.died()),
        }
    }

    /// The worker's stdout closed: collect exit status and last native output.
    fn died(&mut self) -> Failure {
        let _ = self.stderr_done.recv_timeout(Duration::from_secs(1));
        let status = {
            let mut supervised = lock(&self.control.child);
            match wait_exit(&mut supervised.child, Duration::from_secs(1)) {
                Some(status) => status.to_string(),
                None => {
                    supervised.terminate_tree();
                    "unresponsive after closing its output; killed".to_string()
                }
            }
        };
        let tail = self.native_tail();
        if tail.is_empty() {
            tracing::error!(
                "Transcription worker (pid {}) died: {status}",
                self.control.pid
            );
        } else {
            tracing::error!(
                "Transcription worker (pid {}) died: {status}. Native output before exit:\n{}",
                self.control.pid,
                tail.join("\n")
            );
        }
        Failure::Crashed(match tail.last() {
            Some(last) => format!("{status}: {last}"),
            None => status,
        })
    }

    /// Recent raw native output (structured worker log lines excluded: already re-logged).
    fn native_tail(&self) -> Vec<String> {
        lock(&self.stderr_tail)
            .iter()
            .filter(|line| !line.starts_with(TRANSCRIBE_LOG_LINE_PREFIX))
            .cloned()
            .collect()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.control.close_stdin();
        let mut supervised = lock(&self.control.child);
        if wait_exit(&mut supervised.child, SHUTDOWN_GRACE).is_none() {
            tracing::warn!(
                "Transcription worker (pid {}) did not exit within {SHUTDOWN_GRACE:?}; killing it",
                self.control.pid
            );
            supervised.terminate_tree();
        }
    }
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => return None,
        }
    }
}

fn encode_request(request: &WorkerRequest, pcm: Option<&[f32]>) -> Result<Vec<u8>, Failure> {
    encode_message(request, pcm).map_err(|e| Failure::Remote(format!("failed to encode request: {e}")))
}

fn write_frames(mut stdin: ChildStdin, frames: mpsc::Receiver<Vec<u8>>) {
    for frame in frames {
        if stdin
            .write_all(&frame)
            .and_then(|()| stdin.flush())
            .is_err()
        {
            break;
        }
    }
}

fn read_responses(stdout: ChildStdout, responses: mpsc::Sender<WorkerResponse>) {
    let mut stdout = BufReader::new(stdout);
    loop {
        match read_message::<WorkerResponse>(&mut stdout) {
            Ok(Some((response, _))) => {
                if responses.send(response).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::error!("Transcription worker protocol error: {err}");
                break;
            }
        }
    }
}

fn request_name(request: &WorkerRequest) -> &'static str {
    match request {
        WorkerRequest::Hello { .. } => "hello",
        WorkerRequest::Load { .. } => "model load",
        WorkerRequest::Run { .. } => "transcription",
        WorkerRequest::StreamBegin { .. } => "stream begin",
        WorkerRequest::Feed => "stream feed",
        WorkerRequest::Finalize { .. } => "stream finalize",
        WorkerRequest::StreamReset => "stream reset",
        WorkerRequest::Unload => "unload",
        WorkerRequest::Shutdown => "shutdown",
    }
}

/// Re-log a worker stderr line in the parent. Structured `\u{1}LEVEL\ttarget\tmessage` lines
/// keep their level; anything else is raw native output.
fn forward_worker_log(line: &str) {
    const TARGET: &str = "voice_transcribe";
    if let Some(rest) = line.strip_prefix(TRANSCRIBE_LOG_LINE_PREFIX) {
        let mut parts = rest.splitn(3, '\t');
        if let (Some(level), Some(target), Some(message)) =
            (parts.next(), parts.next(), parts.next())
        {
            match level.to_ascii_uppercase().as_str() {
                "ERROR" => tracing::error!(target: TARGET, "[{target}] {message}"),
                "WARN" => tracing::warn!(target: TARGET, "[{target}] {message}"),
                "DEBUG" => tracing::debug!(target: TARGET, "[{target}] {message}"),
                "TRACE" => tracing::trace!(target: TARGET, "[{target}] {message}"),
                _ => tracing::info!(target: TARGET, "[{target}] {message}"),
            }
            return;
        }
    }
    tracing::info!(target: TARGET, "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_scale_with_audio_above_floor() {
        let gpu = Deadlines::for_device(true);
        assert_eq!(gpu.audio(0), gpu.call_floor);
        assert_eq!(gpu.run(16_000), gpu.run_floor);
        let cpu = Deadlines::for_device(false);
        assert!(cpu.audio(16_000 * 10) >= gpu.audio(16_000 * 10));
        assert!(cpu.run(16_000 * 10) >= gpu.run(16_000 * 10));
        assert_eq!(ms_to_samples(1500), 24_000);
        assert_eq!(ms_to_samples(-5), 0);
    }

    #[test]
    fn load_spec_cpu_fallback_clears_pinned_device() {
        let pinned = LoadSpec {
            path: PathBuf::from("model.gguf"),
            backend: TranscribeBackend::Auto,
            device: DeviceSelector::Index(0),
        };
        assert!(pinned.pinned());
        assert!(!pinned.cpu_only());
        let cpu = pinned.cpu();
        assert_eq!(cpu.backend, TranscribeBackend::Cpu);
        assert_eq!(cpu.device, DeviceSelector::Auto);
        assert!(cpu.cpu_only());
    }
}
