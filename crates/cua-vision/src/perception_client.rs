// Ported from
// `upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-core/src/perception_client.rs:1-2443)`
// and `upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-core/src/perception_client/containment.rs:1-915)`
// (commit `b3a4fcebd8f089a362d06e4df4e1a5db95491189`, MIT).
// Adapted for RustCUA: `cua-vision` contract types, stdio/Job-Object
// containment with no listener endpoints, explicit `health`/`self_test`
// entry points, and oversized-image tiled parsing with coordinate remap.

//! Bounded, single-use IPC client for the optional perception worker.

pub mod containment;

use std::borrow::Borrow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::RgbaImage;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

use crate::tiling::{
    MAX_SINGLE_IMAGE_BYTES, MAX_SINGLE_IMAGE_PIXELS, PreparedTile, TileConfig, TileRect, adaptive_split_if_oversized,
    crop_tile_to_png, merge_and_deduplicate_regions, plan_tiles, remap_tile_regions,
};
use crate::visual_contract::{
    ParseVisualRegionsOutput, VISUAL_REGIONS_SCHEMA, VisualActionCoordinateSpace, VisualCaptureProvenance,
    VisualCaptureSource, VisualParseError, VisualParseErrorCode, VisualParseTiming, VisualParseWarning,
    VisualParserMetadata, VisualRegion, VisualRegionKind, VisualScreenshotReference,
};

use containment::{ContainedChild, WorkerExit, WorkerStdin, WorkerStdout};

/// Protocol version spoken by `workers/cua-perception`.
pub const PROTOCOL_VERSION: &str = "cua-perception/1";

// A default-registry capture expands to four base64 bytes per three PNG bytes.
// Leave a fixed envelope for the bounded request metadata and capture ID.
const DEFAULT_MAX_FRAME_BYTES: usize = crate::capture_registry::DEFAULT_MAX_CAPTURE_BYTES.div_ceil(3) * 4 + 64 * 1024;

/// Signed extension identity the launched worker must echo in every result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpectedExtensionIdentity {
    pub id: String,
    pub version: String,
}

/// Configuration for a perception worker process.
#[derive(Clone, Debug)]
pub struct PerceptionWorkerConfig {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub request_timeout: Duration,
    pub max_frame_bytes: usize,
    pub warm_worker: Option<WarmWorkerPolicy>,
    pub expected_extension_identity: Option<ExpectedExtensionIdentity>,
    installed: bool,
    containment: containment::ContainmentLimits,
}

impl PerceptionWorkerConfig {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            args: Vec::new(),
            request_timeout: Duration::from_secs(30),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            warm_worker: None,
            expected_extension_identity: None,
            installed: false,
            containment: containment::ContainmentLimits::default(),
        }
    }

    pub fn with_bounded_reuse(mut self, policy: WarmWorkerPolicy) -> Self {
        self.warm_worker = Some(policy);
        self
    }

    /// Override the default containment ceilings (memory, CPU time, processes).
    pub fn with_containment_limits(mut self, limits: containment::ContainmentLimits) -> Self {
        self.containment = limits;
        self
    }

    /// Configuration for an installed extension.
    ///
    /// The worker starts cold for every parse and is shut down afterwards. Warm
    /// reuse stays behind [`Self::with_bounded_reuse`] until per-platform
    /// cleanup certification passes, so an installed extension never keeps a
    /// worker process — and the screenshot it was handed — alive between
    /// requests by default.
    pub fn installed(executable: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(executable);
        config.installed = true;
        config
    }

    /// Bind an installed worker invocation and its result to the identity from
    /// the verified signed extension manifest.
    ///
    /// The worker CLI must accept these arguments and copy them verbatim to
    /// `result.identity.extension`. A missing or different identity fails the
    /// parse before its result reaches consumers.
    pub fn installed_with_identity(
        executable: impl Into<PathBuf>,
        id: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        let identity = ExpectedExtensionIdentity {
            id: id.into(),
            version: version.into(),
        };
        let mut config = Self::installed(executable);
        config.args.extend([
            "--extension-id".to_owned(),
            identity.id.clone(),
            "--extension-version".to_owned(),
            identity.version.clone(),
        ]);
        config.expected_extension_identity = Some(identity);
        config
    }

    fn containment_limits(&self) -> &containment::ContainmentLimits {
        &self.containment
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WarmWorkerPolicy {
    pub startup_timeout: Duration,
    pub inference_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub idle_ttl: Duration,
}

impl Default for WarmWorkerPolicy {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(15),
            inference_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(2),
            idle_ttl: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Default)]
pub struct PerceptionCancellation {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl PerceptionCancellation {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        self.notify.notified().await;
    }
}

#[derive(Default)]
struct PerceptionState {
    worker: AsyncMutex<Option<WarmWorker>>,
    cancellation_epoch: AtomicU64,
    cancellation_notify: Notify,
}

impl PerceptionState {
    fn shutdown_now(&self) {
        self.cancellation_epoch.fetch_add(1, Ordering::AcqRel);
        self.cancellation_notify.notify_waiters();
        self.drop_idle_worker();
    }

    /// Drop the warm worker only when no request currently owns it. An
    /// in-flight request keeps its worker and finishes normally.
    fn drop_idle_worker(&self) {
        if let Ok(mut worker) = self.worker.try_lock() {
            worker.take();
        }
    }
}

impl Drop for PerceptionState {
    fn drop(&mut self) {
        self.worker.get_mut().take();
    }
}

/// One framed protocol request.
enum WorkerRequest<'a> {
    Health,
    SelfTest,
    Parse {
        capture_id: &'a str,
        width: u32,
        height: u32,
        png_bytes: &'a [u8],
    },
}

impl WorkerRequest<'_> {
    fn method(&self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::SelfTest => "self_test",
            Self::Parse { .. } => "parse",
        }
    }

    fn params(&self) -> Value {
        match self {
            Self::Health | Self::SelfTest => json!({}),
            Self::Parse {
                capture_id,
                width,
                height,
                png_bytes,
            } => json!({
                "capture_id": capture_id,
                "image": {
                    "media_type": "image/png",
                    "width": width,
                    "height": height,
                    "byte_length": png_bytes.len(),
                    "data_base64": BASE64.encode(png_bytes),
                }
            }),
        }
    }
}

#[derive(Clone, Default)]
pub struct PerceptionClient {
    config: Option<Arc<PerceptionWorkerConfig>>,
    state: Arc<PerceptionState>,
}

impl PerceptionClient {
    pub fn unavailable() -> Self {
        Self {
            config: None,
            state: Arc::new(PerceptionState::default()),
        }
    }

    pub fn new(config: PerceptionWorkerConfig) -> Result<Self, VisualParseError> {
        if config
            .expected_extension_identity
            .as_ref()
            .is_some_and(|identity| identity.id.trim().is_empty() || identity.version.trim().is_empty())
        {
            return Err(error(
                VisualParseErrorCode::ArtifactInvalid,
                "the verified perception extension identity must be non-empty",
                false,
                None,
            ));
        }
        if config.installed && config.expected_extension_identity.is_none() {
            return Err(error(
                VisualParseErrorCode::ArtifactInvalid,
                "an installed perception extension must be bound to its verified identity",
                false,
                None,
            ));
        }
        if config.request_timeout.is_zero()
            || config.max_frame_bytes == 0
            || config.max_frame_bytes > u32::MAX as usize
            || config.warm_worker.is_some_and(|policy| {
                policy.startup_timeout.is_zero()
                    || policy.inference_timeout.is_zero()
                    || policy.shutdown_timeout.is_zero()
                    || policy.idle_ttl.is_zero()
            })
        {
            return Err(error(
                VisualParseErrorCode::ResourceLimitExceeded,
                "perception worker limits must be non-zero and fit the framed protocol",
                false,
                None,
            ));
        }
        config.containment_limits().validate()?;
        Ok(Self {
            config: Some(Arc::new(config)),
            state: Arc::new(PerceptionState::default()),
        })
    }

    pub fn is_available(&self) -> bool {
        self.config.is_some()
    }

    /// The verified worker configuration, when an extension is installed.
    pub fn worker_config(&self) -> Option<&PerceptionWorkerConfig> {
        self.config.as_deref()
    }

    /// Cancel any in-flight request and synchronously drop an idle worker.
    pub fn shutdown_now(&self) {
        self.state.shutdown_now();
    }

    /// Query the worker's health payload (`health` method).
    pub async fn health(&self, cancellation: &PerceptionCancellation) -> Result<Value, VisualParseError> {
        self.request(WorkerRequest::Health, cancellation).await
    }

    /// Run the worker's deterministic self-test (`self_test` method).
    pub async fn self_test(&self, cancellation: &PerceptionCancellation) -> Result<Value, VisualParseError> {
        self.request(WorkerRequest::SelfTest, cancellation).await
    }

    /// Launch one worker process (or reuse the warm worker) and issue exactly
    /// one parse. Failures are returned to the caller without replaying the
    /// request.
    pub async fn parse(
        &self,
        capture_id: &str,
        width: u32,
        height: u32,
        png_bytes: &[u8],
        cancellation: &PerceptionCancellation,
    ) -> Result<Value, VisualParseError> {
        self.request(
            WorkerRequest::Parse {
                capture_id,
                width,
                height,
                png_bytes,
            },
            cancellation,
        )
        .await
    }

    /// Parse an RGBA frame of any size.
    ///
    /// Frames that fit the `cua-perception/1` single-frame limits are sent as
    /// one image. Oversized frames are split according to `tile_config` (plus
    /// recursive quartering when a high-entropy tile still exceeds the byte
    /// budget), parsed tile by tile, and returned as one contract-validated
    /// [`ParseVisualRegionsOutput`] whose regions are expressed in full-image
    /// coordinates with cross-seam duplicates removed.
    pub async fn parse_rgba_with_tiling(
        &self,
        capture_id: &str,
        image: &RgbaImage,
        tile_config: impl Borrow<TileConfig>,
        cancellation: &PerceptionCancellation,
    ) -> Result<ParseVisualRegionsOutput, VisualParseError> {
        let tile_config = *tile_config.borrow();
        if self.config.is_none() {
            return Err(not_installed());
        }
        if cancellation.is_cancelled() {
            return Err(cancelled_error());
        }
        let started = Instant::now();
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 {
            return Err(error(
                VisualParseErrorCode::InvalidFrame,
                "image dimensions must be non-zero",
                false,
                None,
            ));
        }
        if capture_id.is_empty() || capture_id.len() > 256 {
            return Err(error(
                VisualParseErrorCode::InvalidFrame,
                "capture_id must contain 1 to 256 bytes",
                false,
                None,
            ));
        }

        let pixels = u64::from(width) * u64::from(height);
        let dimensions_force_tiling = width > tile_config.max_tile_width
            || height > tile_config.max_tile_height
            || pixels > MAX_SINGLE_IMAGE_PIXELS;
        let mut full_png = if dimensions_force_tiling {
            None
        } else {
            Some(crop_tile_to_png(
                image,
                TileRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
            )?)
        };
        let encoded_bytes = full_png
            .as_ref()
            .map_or(MAX_SINGLE_IMAGE_BYTES.saturating_add(1), Vec::len);
        let plan = plan_tiles(width, height, encoded_bytes, tile_config)?;
        let single_payload = if plan.tiles.len() == 1
            && full_png
                .as_ref()
                .is_some_and(|bytes| bytes.len() <= tile_config.max_tile_bytes)
        {
            full_png.take()
        } else {
            None
        };
        let mut prepared = Vec::new();
        if let (Some(tile), Some(png_bytes)) = (plan.tiles.first().copied(), single_payload) {
            prepared.push(PreparedTile { tile, png_bytes });
        } else {
            for tile in &plan.tiles {
                prepared.extend(adaptive_split_if_oversized(image, *tile, tile_config.max_tile_bytes)?);
            }
        }

        let full_rect = TileRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let full_png_sha256 = if prepared.len() == 1 && prepared[0].tile == full_rect {
            Some(sha256_hex(&prepared[0].png_bytes))
        } else {
            None
        };

        let mut worker_results = Vec::with_capacity(prepared.len());
        for tile in prepared {
            if cancellation.is_cancelled() {
                return Err(cancelled_error());
            }
            let value = self
                .parse(
                    capture_id,
                    tile.tile.width,
                    tile.tile.height,
                    &tile.png_bytes,
                    cancellation,
                )
                .await?;
            worker_results.push((tile, value));
        }
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        assemble_tiled_output(
            capture_id,
            width,
            height,
            &tile_config,
            full_png_sha256.as_deref(),
            &worker_results,
            elapsed_ms,
        )
    }

    async fn request(
        &self,
        request: WorkerRequest<'_>,
        cancellation: &PerceptionCancellation,
    ) -> Result<Value, VisualParseError> {
        let config = self.config.as_ref().ok_or_else(not_installed)?;
        if cancellation.is_cancelled() {
            return Err(cancelled_error());
        }

        if let Some(policy) = config.warm_worker {
            return self.request_warm(config, policy, &request, cancellation).await;
        }

        let operation = self.request_cold(config, &request);
        tokio::select! {
            _ = cancellation.cancelled() => Err(cancelled_error()),
            result = tokio::time::timeout(config.request_timeout, operation) => {
                match result {
                    Ok(result) => result,
                    Err(_) => Err(error(
                        VisualParseErrorCode::Timeout,
                        "the perception worker exceeded its request deadline",
                        true,
                        None,
                    )),
                }
            }
        }
    }

    async fn request_cold(
        &self,
        config: &PerceptionWorkerConfig,
        request: &WorkerRequest<'_>,
    ) -> Result<Value, VisualParseError> {
        let (mut worker, health) = WarmWorker::launch(config).await?;
        let result = match request {
            WorkerRequest::Health => health,
            _ => worker.request(config, request).await?,
        };
        // Dropping the writer closes the pipe on every platform, which is what
        // the worker observes as end of file.
        worker.stdin.take();
        match worker.contained.wait().await.map_err(map_crash_error)? {
            WorkerExit::Success => Ok(result),
            exit => Err(map_worker_exit(exit)),
        }
    }

    async fn request_warm(
        &self,
        config: &Arc<PerceptionWorkerConfig>,
        policy: WarmWorkerPolicy,
        request: &WorkerRequest<'_>,
        cancellation: &PerceptionCancellation,
    ) -> Result<Value, VisualParseError> {
        let epoch = self.state.cancellation_epoch.load(Ordering::Acquire);
        let mut slot = tokio::select! {
            _ = cancellation.cancelled() => return Err(cancelled_error()),
            _ = runtime_cancelled(&self.state, epoch) => return Err(cancelled_error()),
            slot = self.state.worker.lock() => slot,
        };

        if slot
            .as_ref()
            .is_some_and(|worker| worker.last_used.elapsed() >= policy.idle_ttl)
        {
            if let Some(worker) = slot.take() {
                shutdown_worker(worker, policy.shutdown_timeout).await;
            }
        }

        if slot.is_none() {
            let launch = WarmWorker::launch(config);
            let (worker, _health) = tokio::select! {
                _ = cancellation.cancelled() => return Err(cancelled_error()),
                _ = runtime_cancelled(&self.state, epoch) => return Err(cancelled_error()),
                result = tokio::time::timeout(policy.startup_timeout, launch) => {
                    match result {
                        Ok(result) => result?,
                        Err(_) => return Err(timeout_error("startup")),
                    }
                }
            };
            *slot = Some(worker);
        }

        let outcome = {
            let Some(worker) = slot.as_mut() else {
                return Err(error(
                    VisualParseErrorCode::WorkerCrashed,
                    "the warm perception worker slot was unexpectedly empty",
                    true,
                    None,
                ));
            };
            let operation = worker.request(config, request);
            tokio::select! {
                _ = cancellation.cancelled() => Err(cancelled_error()),
                _ = runtime_cancelled(&self.state, epoch) => Err(cancelled_error()),
                result = tokio::time::timeout(policy.inference_timeout, operation) => {
                    match result {
                        Ok(result) => result,
                        Err(_) => Err(timeout_error("inference")),
                    }
                }
            }
        };
        let result = match outcome {
            Ok(result) => result,
            Err(failure) => {
                slot.take();
                return Err(failure);
            }
        };

        let Some(worker) = slot.as_mut() else {
            return Err(error(
                VisualParseErrorCode::WorkerCrashed,
                "the warm perception worker disappeared after a successful response",
                true,
                None,
            ));
        };
        worker.last_used = Instant::now();
        worker.idle_generation = worker.idle_generation.wrapping_add(1);
        let idle_generation = worker.idle_generation;
        drop(slot);
        schedule_idle_shutdown(
            Arc::downgrade(&self.state),
            idle_generation,
            policy.idle_ttl,
            policy.shutdown_timeout,
        );
        Ok(result)
    }
}

/// Cheap change detection plus full verification for an installed worker.
///
/// A live client consults the fingerprint before every parse and calls
/// [`resolve`](Self::resolve) only when it changes, so install, update, and
/// removal take effect without a restart while full verification still runs
/// for every newly observed installation state.
pub trait PerceptionClientResolver: Send + Sync + 'static {
    /// Return a token that changes whenever install, update, or removal could
    /// change the resolved client. This must be cheap: it runs on every parse
    /// and must not hash payloads.
    fn fingerprint(&self) -> String;

    /// Fully verify the installed extension and build its client. A missing or
    /// unusable installation yields [`PerceptionClient::unavailable`], which is
    /// kept until the fingerprint changes. [`ResolutionDeferred`] means the
    /// state could not be read right now and the next request resolves again.
    fn resolve(&self) -> Result<PerceptionClient, ResolutionDeferred>;
}

/// The installation could not be inspected now, for example because another
/// command holds the extension lock without changing the fingerprint.
#[derive(Debug)]
pub struct ResolutionDeferred;

/// The perception client a registered `parse_visual_regions` tool uses.
///
/// A fixed handle always returns the same client. A live handle re-resolves
/// its client whenever the resolver's fingerprint changes. Replacing a client
/// never cancels a request already running on it: that request holds its own
/// reference and finishes against the version it started with, after which the
/// replaced worker is released.
#[derive(Clone)]
pub struct PerceptionClientHandle {
    source: Arc<PerceptionClientSource>,
}

enum PerceptionClientSource {
    Fixed(PerceptionClient),
    Live(LivePerceptionClient),
}

struct LivePerceptionClient {
    resolver: Arc<dyn PerceptionClientResolver>,
    /// Serializes full verification so concurrent parses verify one change once.
    resolving: std::sync::Mutex<()>,
    state: std::sync::Mutex<LivePerceptionState>,
}

#[derive(Default)]
struct LivePerceptionState {
    current: Option<(String, PerceptionClient)>,
    /// Replaced clients that may still serve an in-flight request, retained
    /// weakly so a session end can still cancel that request.
    retired: Vec<std::sync::Weak<PerceptionState>>,
}

impl PerceptionClientHandle {
    pub fn fixed(client: PerceptionClient) -> Self {
        Self {
            source: Arc::new(PerceptionClientSource::Fixed(client)),
        }
    }

    pub fn live(resolver: Arc<dyn PerceptionClientResolver>) -> Self {
        Self {
            source: Arc::new(PerceptionClientSource::Live(LivePerceptionClient {
                resolver,
                resolving: std::sync::Mutex::new(()),
                state: std::sync::Mutex::new(LivePerceptionState::default()),
            })),
        }
    }

    /// Return the client for the currently installed extension. A live handle
    /// may perform blocking verification, so async callers use
    /// [`current`](Self::current).
    pub fn current_blocking(&self) -> PerceptionClient {
        match self.source.as_ref() {
            PerceptionClientSource::Fixed(client) => client.clone(),
            PerceptionClientSource::Live(live) => live.current(),
        }
    }

    /// Return the client for the currently installed extension, running any
    /// required verification off the async executor.
    pub async fn current(&self) -> PerceptionClient {
        match self.source.as_ref() {
            PerceptionClientSource::Fixed(client) => client.clone(),
            PerceptionClientSource::Live(_) => {
                let handle = self.clone();
                tokio::task::spawn_blocking(move || handle.current_blocking())
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!("perception client resolution task failed: {error}");
                        PerceptionClient::unavailable()
                    })
            }
        }
    }

    /// Cancel in-flight requests and drop idle workers for the current client
    /// and for any replaced client still serving a request.
    pub fn shutdown_now(&self) {
        match self.source.as_ref() {
            PerceptionClientSource::Fixed(client) => client.shutdown_now(),
            PerceptionClientSource::Live(live) => {
                let mut state = live.lock_state();
                if let Some((_, client)) = &state.current {
                    client.shutdown_now();
                }
                state.retired.retain(|retired| match retired.upgrade() {
                    Some(retired) => {
                        retired.shutdown_now();
                        true
                    }
                    None => false,
                });
            }
        }
    }
}

impl From<PerceptionClient> for PerceptionClientHandle {
    fn from(client: PerceptionClient) -> Self {
        Self::fixed(client)
    }
}

impl LivePerceptionClient {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, LivePerceptionState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cached(&self, fingerprint: &str) -> Option<PerceptionClient> {
        self.lock_state()
            .current
            .as_ref()
            .filter(|(cached, _)| cached == fingerprint)
            .map(|(_, client)| client.clone())
    }

    fn current(&self) -> PerceptionClient {
        let fingerprint = self.resolver.fingerprint();
        if let Some(client) = self.cached(&fingerprint) {
            return client;
        }
        let _resolving = self.resolving.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another caller may have verified this state while we waited.
        let fingerprint = self.resolver.fingerprint();
        if let Some(client) = self.cached(&fingerprint) {
            return client;
        }
        // The fingerprint is sampled before verification, so a change racing
        // with resolution is observed again by the next request.
        let Ok(client) = self.resolver.resolve() else {
            return PerceptionClient::unavailable();
        };
        let mut state = self.lock_state();
        if let Some((_, replaced)) = state.current.replace((fingerprint, client.clone())) {
            replaced.state.drop_idle_worker();
            state.retired.retain(|retired| retired.strong_count() > 0);
            state.retired.push(Arc::downgrade(&replaced.state));
        }
        client
    }
}

struct WarmWorker {
    contained: ContainedChild,
    /// Taken to close the request pipe when the worker should observe end of
    /// file.
    stdin: Option<WorkerStdin>,
    stdout: WorkerStdout,
    _working_directory: tempfile::TempDir,
    last_used: Instant,
    idle_generation: u64,
}

impl WarmWorker {
    async fn launch(config: &PerceptionWorkerConfig) -> Result<(Self, Value), VisualParseError> {
        let working_directory = tempfile::Builder::new()
            .prefix("cua-perception-")
            .tempdir()
            .map_err(|cause| {
                error(
                    VisualParseErrorCode::WorkerLaunchFailed,
                    "failed to create a private perception worker directory",
                    true,
                    Some(cause.to_string()),
                )
            })?;
        let limits = config.containment_limits().clone();
        let mut contained =
            containment::spawn(&config.executable, &config.args, working_directory.path(), &limits).await?;
        let stdin = contained.take_stdin().ok_or_else(|| {
            error(
                VisualParseErrorCode::WorkerLaunchFailed,
                "perception worker stdin was unavailable",
                true,
                None,
            )
        })?;
        let stdout = contained.take_stdout().ok_or_else(|| {
            error(
                VisualParseErrorCode::WorkerLaunchFailed,
                "perception worker stdout was unavailable",
                true,
                None,
            )
        })?;
        let mut worker = Self {
            contained,
            stdin: Some(stdin),
            stdout,
            _working_directory: working_directory,
            last_used: Instant::now(),
            idle_generation: 0,
        };
        let health = worker.request(config, &WorkerRequest::Health).await?;
        Ok((worker, health))
    }

    async fn request(
        &mut self,
        config: &PerceptionWorkerConfig,
        request: &WorkerRequest<'_>,
    ) -> Result<Value, VisualParseError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            error(
                VisualParseErrorCode::WorkerCrashed,
                "the perception worker request pipe was already closed",
                true,
                None,
            )
        })?;
        exchange_request(stdin, &mut self.stdout, config, request).await
    }
}

async fn exchange_request(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncRead + Unpin),
    config: &PerceptionWorkerConfig,
    request: &WorkerRequest<'_>,
) -> Result<Value, VisualParseError> {
    let request_id = format!("{}-{}", request.method(), Uuid::new_v4());
    write_json_frame(
        writer,
        &json!({
            "protocol": PROTOCOL_VERSION,
            "request_id": request_id,
            "method": request.method(),
            "params": request.params(),
        }),
        config.max_frame_bytes,
    )
    .await?;
    let result = read_response(reader, config.max_frame_bytes)
        .await?
        .into_result(&request_id)?;
    match request {
        WorkerRequest::Health => verify_health_result(&result, config)?,
        WorkerRequest::SelfTest | WorkerRequest::Parse { .. } => {
            verify_expected_extension_identity(&result, config.expected_extension_identity.as_ref())?;
        }
    }
    Ok(result)
}

fn verify_health_result(result: &Value, config: &PerceptionWorkerConfig) -> Result<(), VisualParseError> {
    if result.get("ready").and_then(Value::as_bool) != Some(true)
        || result.get("protocol").and_then(Value::as_str) != Some(PROTOCOL_VERSION)
    {
        return Err(error(
            VisualParseErrorCode::IncompatibleProtocol,
            "perception worker health response is incompatible",
            false,
            None,
        ));
    }
    verify_expected_extension_identity(result, config.expected_extension_identity.as_ref())
}

fn verify_expected_extension_identity(
    result: &Value,
    expected: Option<&ExpectedExtensionIdentity>,
) -> Result<(), VisualParseError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let extension = result.get("identity").and_then(|identity| identity.get("extension"));
    let actual_id = extension.and_then(|value| value.get("id")).and_then(Value::as_str);
    let actual_version = extension.and_then(|value| value.get("version")).and_then(Value::as_str);
    if actual_id != Some(expected.id.as_str()) || actual_version != Some(expected.version.as_str()) {
        return Err(error(
            VisualParseErrorCode::ArtifactInvalid,
            "perception worker identity did not match the verified signed extension manifest",
            false,
            None,
        ));
    }
    Ok(())
}

async fn runtime_cancelled(state: &PerceptionState, epoch: u64) {
    loop {
        let notified = state.cancellation_notify.notified();
        if state.cancellation_epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        notified.await;
    }
}

fn schedule_idle_shutdown(
    state: std::sync::Weak<PerceptionState>,
    generation: u64,
    idle_ttl: Duration,
    shutdown_timeout: Duration,
) {
    tokio::spawn(async move {
        tokio::time::sleep(idle_ttl).await;
        let Some(state) = state.upgrade() else {
            return;
        };
        let mut slot = state.worker.lock().await;
        let should_shutdown = slot
            .as_ref()
            .is_some_and(|worker| worker.idle_generation == generation && worker.last_used.elapsed() >= idle_ttl);
        if should_shutdown {
            if let Some(worker) = slot.take() {
                shutdown_worker(worker, shutdown_timeout).await;
            }
        }
    });
}

async fn shutdown_worker(mut worker: WarmWorker, timeout: Duration) {
    worker.stdin.take();
    let outcome = tokio::time::timeout(timeout, worker.contained.wait()).await;
    if outcome.is_err() {
        tracing::warn!("timed out waiting for the perception worker to exit");
    }
}

/// A worker that a containment ceiling ended is reported as a resource limit
/// rather than a crash, so a caller does not retry a request that cannot
/// succeed until the worker is replaced.
fn map_worker_exit(exit: WorkerExit) -> VisualParseError {
    match exit {
        WorkerExit::Success => error(
            VisualParseErrorCode::InferenceFailed,
            "the perception worker reported success without a result",
            false,
            None,
        ),
        WorkerExit::ResourceLimit(detail) => error(
            VisualParseErrorCode::ResourceLimitExceeded,
            "the perception worker exhausted a containment resource ceiling",
            false,
            Some(detail),
        ),
        WorkerExit::Failure(detail) => error(
            VisualParseErrorCode::WorkerCrashed,
            "perception worker exited unsuccessfully after responding",
            true,
            Some(detail),
        ),
    }
}

#[derive(Deserialize)]
struct WorkerResponse {
    protocol: String,
    request_id: Option<String>,
    status: String,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<WorkerError>,
}

#[derive(Deserialize)]
struct WorkerError {
    code: String,
    message: String,
    #[serde(default)]
    details: Option<Value>,
}

impl WorkerResponse {
    fn into_result(self, expected_request_id: &str) -> Result<Value, VisualParseError> {
        if self.protocol != PROTOCOL_VERSION {
            return Err(error(
                VisualParseErrorCode::IncompatibleProtocol,
                "perception worker returned an incompatible protocol version",
                false,
                Some(self.protocol),
            ));
        }
        if self.request_id.as_deref() != Some(expected_request_id) {
            return Err(error(
                VisualParseErrorCode::InvalidFrame,
                "perception worker response request_id did not match",
                false,
                self.request_id,
            ));
        }
        match self.status.as_str() {
            "ok" => self.result.ok_or_else(|| {
                error(
                    VisualParseErrorCode::InvalidFrame,
                    "perception worker success omitted its result",
                    false,
                    None,
                )
            }),
            "error" => {
                let worker = self.error.ok_or_else(|| {
                    error(
                        VisualParseErrorCode::InvalidFrame,
                        "perception worker error omitted its payload",
                        false,
                        None,
                    )
                })?;
                Err(map_worker_error(worker))
            }
            _ => Err(error(
                VisualParseErrorCode::InvalidFrame,
                "perception worker returned an unknown status",
                false,
                Some(self.status),
            )),
        }
    }
}

async fn write_json_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &Value,
    maximum: usize,
) -> Result<(), VisualParseError> {
    let payload = serde_json::to_vec(value).map_err(|cause| {
        error(
            VisualParseErrorCode::ArtifactInvalid,
            "failed to serialize the perception request",
            false,
            Some(cause.to_string()),
        )
    })?;
    if payload.is_empty() || payload.len() > maximum {
        return Err(error(
            VisualParseErrorCode::ResourceLimitExceeded,
            "perception request exceeds the framed IPC limit",
            false,
            Some(payload.len().to_string()),
        ));
    }
    let declared = u32::try_from(payload.len()).map_err(|_| {
        error(
            VisualParseErrorCode::ResourceLimitExceeded,
            "perception request exceeds the framed IPC limit",
            false,
            Some(payload.len().to_string()),
        )
    })?;
    writer.write_all(&declared.to_be_bytes()).await.map_err(map_io_error)?;
    writer.write_all(&payload).await.map_err(map_io_error)?;
    writer.flush().await.map_err(map_io_error)
}

async fn read_response(
    reader: &mut (impl AsyncRead + Unpin),
    maximum: usize,
) -> Result<WorkerResponse, VisualParseError> {
    let mut prefix = [0_u8; 4];
    reader.read_exact(&mut prefix).await.map_err(map_crash_error)?;
    let declared = u32::from_be_bytes(prefix) as usize;
    if declared == 0 || declared > maximum {
        return Err(error(
            VisualParseErrorCode::InvalidFrame,
            "perception worker returned an invalid frame length",
            false,
            Some(declared.to_string()),
        ));
    }
    let mut payload = vec![0_u8; declared];
    reader.read_exact(&mut payload).await.map_err(map_crash_error)?;
    serde_json::from_slice(&payload).map_err(|cause| {
        error(
            VisualParseErrorCode::InvalidFrame,
            "perception worker returned invalid JSON",
            false,
            Some(cause.to_string()),
        )
    })
}

fn map_worker_error(worker: WorkerError) -> VisualParseError {
    let code = match worker.code.as_str() {
        "incompatible_protocol" => VisualParseErrorCode::IncompatibleProtocol,
        "invalid_frame" | "invalid_json" | "invalid_request" => VisualParseErrorCode::InvalidFrame,
        "invalid_image" => VisualParseErrorCode::ArtifactInvalid,
        "resource_limit_exceeded" => VisualParseErrorCode::ResourceLimitExceeded,
        "unsupported_platform" => VisualParseErrorCode::UnsupportedPlatform,
        _ => VisualParseErrorCode::InferenceFailed,
    };
    error(
        code,
        worker.message,
        matches!(code, VisualParseErrorCode::InferenceFailed),
        worker.details.map(|value| value.to_string()),
    )
}

fn map_io_error(cause: std::io::Error) -> VisualParseError {
    error(
        VisualParseErrorCode::WorkerCrashed,
        "perception worker IPC failed",
        true,
        Some(cause.to_string()),
    )
}

fn map_crash_error(cause: std::io::Error) -> VisualParseError {
    error(
        VisualParseErrorCode::WorkerCrashed,
        "perception worker exited before completing its response",
        true,
        Some(cause.to_string()),
    )
}

fn cancelled_error() -> VisualParseError {
    error(
        VisualParseErrorCode::WorkerCancelled,
        "perception worker request was cancelled",
        true,
        None,
    )
}

fn timeout_error(phase: &str) -> VisualParseError {
    error(
        VisualParseErrorCode::Timeout,
        format!("the perception worker exceeded its {phase} deadline"),
        true,
        None,
    )
}

fn not_installed() -> VisualParseError {
    error(
        VisualParseErrorCode::NotInstalled,
        "the optional cua-perception extension is not installed",
        false,
        None,
    )
}

pub(crate) fn error(
    code: VisualParseErrorCode,
    message: impl Into<String>,
    retryable: bool,
    detail: Option<String>,
) -> VisualParseError {
    VisualParseError {
        code,
        message: message.into(),
        retryable,
        detail,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn invalid_worker_artifact(cause: impl ToString) -> VisualParseError {
    error(
        VisualParseErrorCode::ArtifactInvalid,
        "perception worker output failed contract validation",
        false,
        Some(cause.to_string()),
    )
}

#[derive(Deserialize)]
struct WorkerIdentity {
    extension: WorkerExtensionIdentity,
    backend: String,
    #[serde(default)]
    model: Option<WorkerModelIdentity>,
    #[serde(default)]
    onnx_runtime: Option<WorkerRuntimeIdentity>,
    #[serde(default)]
    fixture_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerExtensionIdentity {
    id: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerModelIdentity {
    name: String,
    version: String,
    source_revision: String,
    manifest_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerRuntimeIdentity {
    version: String,
    library_sha256: String,
    intra_threads: usize,
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn worker_parser_metadata(worker: &Value) -> Result<VisualParserMetadata, VisualParseError> {
    let identity: WorkerIdentity = serde_json::from_value(
        worker
            .get("identity")
            .cloned()
            .ok_or_else(|| invalid_worker_artifact("worker result omitted parser identity"))?,
    )
    .map_err(|cause| invalid_worker_artifact(format!("worker identity is malformed: {cause}")))?;
    let runtime = worker
        .get("runtime")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_worker_artifact("worker result omitted runtime identity"))?;
    if identity.extension.id != "cua-perception"
        || identity.extension.version.trim().is_empty()
        || identity.backend.trim().is_empty()
    {
        return Err(invalid_worker_artifact(
            "worker extension or backend identity is invalid",
        ));
    }

    let mut parser = VisualParserMetadata {
        extension_id: identity.extension.id,
        extension_version: identity.extension.version,
        model_id: String::new(),
        model_version: String::new(),
        runtime: Some(runtime.to_owned()),
        backend: Some(identity.backend.clone()),
        model_source_revision: None,
        model_manifest_sha256: None,
        onnx_runtime_version: None,
        onnx_runtime_library_sha256: None,
        fixture_sha256: None,
    };
    match identity.backend.as_str() {
        "onnx_runtime_cpu" => {
            if runtime != "onnx_runtime_cpu" || identity.fixture_sha256.is_some() {
                return Err(invalid_worker_artifact(
                    "worker runtime and production backend identity disagree",
                ));
            }
            let model = identity
                .model
                .ok_or_else(|| invalid_worker_artifact("production worker identity omitted model provenance"))?;
            let onnx_runtime = identity
                .onnx_runtime
                .ok_or_else(|| invalid_worker_artifact("production worker identity omitted ONNX Runtime provenance"))?;
            if model.name.trim().is_empty()
                || model.version.trim().is_empty()
                || model.source_revision.trim().is_empty()
                || !valid_sha256(&model.manifest_sha256)
                || onnx_runtime.version.trim().is_empty()
                || !valid_sha256(&onnx_runtime.library_sha256)
                || !(1..=64).contains(&onnx_runtime.intra_threads)
            {
                return Err(invalid_worker_artifact(
                    "production worker model or runtime identity is invalid",
                ));
            }
            parser.model_id = model.name;
            parser.model_version = model.version;
            parser.model_source_revision = Some(model.source_revision);
            parser.model_manifest_sha256 = Some(model.manifest_sha256);
            parser.onnx_runtime_version = Some(onnx_runtime.version);
            parser.onnx_runtime_library_sha256 = Some(onnx_runtime.library_sha256);
        }
        "deterministic_fixture" => {
            if runtime != "fixture_only" || identity.model.is_some() || identity.onnx_runtime.is_some() {
                return Err(invalid_worker_artifact(
                    "worker runtime and fixture backend identity disagree",
                ));
            }
            let fixture_sha256 = identity
                .fixture_sha256
                .filter(|hash| valid_sha256(hash))
                .ok_or_else(|| invalid_worker_artifact("fixture worker identity omitted a valid fixture hash"))?;
            parser.model_id = "deterministic_fixture".into();
            parser.model_version = "1".into();
            parser.fixture_sha256 = Some(fixture_sha256);
        }
        _ => {
            return Err(invalid_worker_artifact(
                "worker reported an unsupported backend identity",
            ));
        }
    }
    Ok(parser)
}

fn validate_tile_result(
    capture_id: &str,
    tile: &PreparedTile,
    result: &Value,
    expected_parser: &mut Option<VisualParserMetadata>,
) -> Result<Vec<VisualRegion>, VisualParseError> {
    let echoed = result
        .get("capture_id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_worker_artifact("worker result omitted capture_id"))?;
    if echoed != capture_id {
        return Err(invalid_worker_artifact(
            "worker capture_id does not match the requested capture",
        ));
    }
    let image = result
        .get("image")
        .ok_or_else(|| invalid_worker_artifact("worker result omitted image identity"))?;
    let expected_digest = sha256_hex(&tile.png_bytes);
    let digest_matches = image
        .get("sha256")
        .and_then(Value::as_str)
        .is_some_and(|digest| digest.eq_ignore_ascii_case(&expected_digest));
    let dimensions_match = image.get("width").and_then(Value::as_u64) == Some(u64::from(tile.tile.width))
        && image.get("height").and_then(Value::as_u64) == Some(u64::from(tile.tile.height));
    if !digest_matches || !dimensions_match {
        return Err(invalid_worker_artifact(
            "worker image identity does not match the submitted tile",
        ));
    }
    if result
        .get("coordinate_space")
        .and_then(Value::as_str)
        .is_some_and(|space| space != "image_pixels")
    {
        return Err(invalid_worker_artifact(
            "worker regions are not expressed in source image pixels",
        ));
    }
    let parser = worker_parser_metadata(result)?;
    match expected_parser {
        Some(existing) if *existing != parser => {
            return Err(invalid_worker_artifact("worker parser identity changed between tiles"));
        }
        Some(_) => {}
        None => *expected_parser = Some(parser),
    }
    let regions_value = result
        .get("regions")
        .cloned()
        .ok_or_else(|| invalid_worker_artifact("worker result omitted regions"))?;
    let regions: Vec<VisualRegion> = serde_json::from_value(regions_value)
        .map_err(|cause| invalid_worker_artifact(format!("worker returned invalid regions: {cause}")))?;
    for region in &regions {
        if region.id.trim().is_empty() {
            return Err(invalid_worker_artifact("worker region id must not be empty"));
        }
        if region.bounds.width == 0 || region.bounds.height == 0 {
            return Err(invalid_worker_artifact("worker region bounds must be non-empty"));
        }
        let right = u64::from(region.bounds.x) + u64::from(region.bounds.width);
        let bottom = u64::from(region.bounds.y) + u64::from(region.bounds.height);
        if right > u64::from(tile.tile.width) || bottom > u64::from(tile.tile.height) {
            return Err(invalid_worker_artifact(
                "worker region bounds exceed the submitted tile",
            ));
        }
        if !region.confidence.is_finite() || !(0.0..=1.0).contains(&region.confidence) {
            return Err(invalid_worker_artifact(
                "worker region confidence must be finite and between 0 and 1",
            ));
        }
        if region.text.as_ref().is_some_and(|text| text.trim().is_empty())
            || region.label.as_ref().is_some_and(|label| label.trim().is_empty())
        {
            return Err(invalid_worker_artifact("worker region text or label must not be blank"));
        }
        let content_valid = match region.kind {
            VisualRegionKind::Text => region.text.as_deref().is_some_and(|text| !text.trim().is_empty()),
            VisualRegionKind::Icon => region.label.as_deref().is_some_and(|label| !label.trim().is_empty()),
        };
        if !content_valid {
            return Err(invalid_worker_artifact("worker region content does not match its kind"));
        }
    }
    Ok(regions)
}

fn assemble_tiled_output(
    capture_id: &str,
    full_width: u32,
    full_height: u32,
    tile_config: &TileConfig,
    full_png_sha256: Option<&str>,
    worker_results: &[(PreparedTile, Value)],
    elapsed_ms: u64,
) -> Result<ParseVisualRegionsOutput, VisualParseError> {
    if worker_results.is_empty() {
        return Err(invalid_worker_artifact("tiled parse produced no worker results"));
    }
    let mut expected_parser: Option<VisualParserMetadata> = None;
    let mut batches = Vec::with_capacity(worker_results.len());
    for (prepared, result) in worker_results {
        let local_regions = validate_tile_result(capture_id, prepared, result, &mut expected_parser)?;
        batches.push(remap_tile_regions(
            prepared.tile,
            &local_regions,
            full_width,
            full_height,
        ));
    }
    let Some(parser) = expected_parser else {
        return Err(invalid_worker_artifact("worker result omitted parser identity"));
    };
    let regions = merge_and_deduplicate_regions(&batches, tile_config.iou_dedup_threshold);
    let (reference, sha256) = match full_png_sha256 {
        Some(digest) => (format!("png-sha256:{digest}"), Some(digest.to_owned())),
        None => (capture_id.to_owned(), None),
    };
    let mut warnings = Vec::new();
    if worker_results.len() > 1 || full_png_sha256.is_none() {
        warnings.push(VisualParseWarning {
            code: "image_tiled".to_owned(),
            message: "image exceeded single-frame limits and was parsed in tiles".to_owned(),
            detail: Some(format!(
                "{} tiles for {}x{} source",
                worker_results.len(),
                full_width,
                full_height
            )),
        });
    }
    let output = ParseVisualRegionsOutput {
        schema: VISUAL_REGIONS_SCHEMA.to_owned(),
        capture: VisualCaptureProvenance {
            capture_id: capture_id.to_owned(),
            source: VisualCaptureSource::PrimaryDesktop {
                display_id: "primary".to_owned(),
            },
            screenshot: VisualScreenshotReference {
                reference,
                width: full_width,
                height: full_height,
                mime_type: "image/png".to_owned(),
                sha256,
            },
            action_coordinate_space: VisualActionCoordinateSpace::ScreenshotPixels,
            captured_at: None,
        },
        parser,
        regions,
        warnings,
        timing: VisualParseTiming {
            duration_ms: elapsed_ms,
            preprocess_ms: None,
            inference_ms: None,
        },
        request_id: None,
    };
    output
        .validate()
        .map_err(|cause| invalid_worker_artifact(format!("tiled parse output failed contract validation: {cause}")))?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    const FIXTURE_PNG_BASE64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const FIXTURE_SHA256: &str = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";

    fn fixture_png() -> Vec<u8> {
        BASE64.decode(FIXTURE_PNG_BASE64).unwrap()
    }

    fn fixture_identity(version: &str) -> Value {
        json!({
            "extension": {"id": "cua-perception", "version": version},
            "backend": "deterministic_fixture",
            "fixture_sha256": FIXTURE_SHA256,
        })
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn find_real_worker_binary() -> Option<PathBuf> {
        if let Some(configured) = std::env::var_os("CUA_PERCEPTION_WORKER_BIN") {
            let path = PathBuf::from(configured);
            if path.is_file() {
                return Some(path);
            }
        }
        let root = repo_root();
        let names: [&str; 2] = if cfg!(windows) {
            ["cua-perception.exe", "cua-perception"]
        } else {
            ["cua-perception", "cua-perception.exe"]
        };
        for profile in ["debug", "release"] {
            for name in names {
                let direct = root.join("workers/cua-perception/target").join(profile).join(name);
                if direct.is_file() {
                    return Some(direct);
                }
                let root_target = root.join("target").join(profile).join(name);
                if root_target.is_file() {
                    return Some(root_target);
                }
            }
        }
        let target_root = root.join("target");
        let mut entries = std::fs::read_dir(&target_root)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        entries.sort();
        for entry in entries {
            for profile in ["debug", "release"] {
                for name in names {
                    let candidate = entry.join(profile).join(name);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    fn resolve_real_python(candidate: PathBuf) -> PathBuf {
        // On Windows a venv `python.exe` is a launcher stub that spawns the
        // base interpreter as a child process. The worker containment limits
        // the job to one active process, so the scripted worker tests must
        // launch the base interpreter directly when the candidate is a venv
        // shim. Probe via the public `sys._base_executable` attribute and
        // fall back to the candidate when it is not available.
        let probe = std::process::Command::new(&candidate)
            .args(["-c", "import sys; print(sys._base_executable)"])
            .output();
        if let Ok(output) = probe {
            if output.status.success() {
                let base = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                let base = PathBuf::from(base);
                if base != candidate && base.is_file() {
                    return base;
                }
            }
        }
        candidate
    }

    fn find_python() -> Option<PathBuf> {
        if let Some(configured) = std::env::var_os("CUA_TEST_PYTHON") {
            let path = PathBuf::from(configured);
            if path.is_file() {
                return Some(resolve_real_python(path));
            }
        }
        let path_var = std::env::var_os("PATH")?;
        let names: &[&str] = if cfg!(windows) {
            &["python.exe", "python3.exe"]
        } else {
            &["python3", "python"]
        };
        for directory in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = directory.join(name);
                if candidate.is_file() && std::fs::metadata(&candidate).is_ok_and(|meta| meta.len() > 0) {
                    return Some(resolve_real_python(candidate));
                }
            }
        }
        None
    }

    async fn read_worker_request(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Value> {
        let mut prefix = [0_u8; 4];
        stream.read_exact(&mut prefix).await?;
        let length = u32::from_be_bytes(prefix) as usize;
        let mut payload = vec![0_u8; length];
        stream.read_exact(&mut payload).await?;
        serde_json::from_slice(&payload).map_err(std::io::Error::other)
    }

    #[tokio::test]
    async fn unavailable_client_reports_not_installed_everywhere() {
        let client = PerceptionClient::unavailable();
        assert!(!client.is_available());
        assert!(client.worker_config().is_none());
        client.shutdown_now();

        let cancellation = PerceptionCancellation::default();
        assert_eq!(
            client.health(&cancellation).await.unwrap_err().code,
            VisualParseErrorCode::NotInstalled
        );
        assert_eq!(
            client.self_test(&cancellation).await.unwrap_err().code,
            VisualParseErrorCode::NotInstalled
        );
        assert_eq!(
            client
                .parse("capture-1", 1, 1, &[1, 2, 3, 4], &cancellation)
                .await
                .unwrap_err()
                .code,
            VisualParseErrorCode::NotInstalled
        );
        let image = RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        assert_eq!(
            client
                .parse_rgba_with_tiling("capture-1", &image, &TileConfig::default(), &cancellation)
                .await
                .unwrap_err()
                .code,
            VisualParseErrorCode::NotInstalled
        );
        // Even a pre-cancelled unavailable client reports NotInstalled first.
        cancellation.cancel();
        assert_eq!(
            client
                .parse("capture-1", 1, 1, &[1, 2, 3, 4], &cancellation)
                .await
                .unwrap_err()
                .code,
            VisualParseErrorCode::NotInstalled
        );
    }

    #[tokio::test]
    async fn missing_executable_maps_to_not_installed() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("absent-cua-perception.exe");
        let client = PerceptionClient::new(PerceptionWorkerConfig::new(missing)).unwrap();
        let failure = client
            .parse("capture-test", 2, 2, &[1, 2, 3, 4], &PerceptionCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::NotInstalled);
        assert!(!failure.retryable);
    }

    #[test]
    fn default_frame_limit_covers_the_default_capture_registry_limit() {
        let encoded_capture_bytes = crate::capture_registry::DEFAULT_MAX_CAPTURE_BYTES.div_ceil(3) * 4;
        assert!(DEFAULT_MAX_FRAME_BYTES >= encoded_capture_bytes + 64 * 1024);
    }

    #[test]
    fn installed_extension_starts_cold_and_requires_identity() {
        assert!(
            PerceptionWorkerConfig::installed("/opt/cua/worker")
                .warm_worker
                .is_none()
        );
        assert!(
            PerceptionWorkerConfig::installed("/opt/cua/worker")
                .with_bounded_reuse(WarmWorkerPolicy::default())
                .warm_worker
                .is_some()
        );
        let failure = PerceptionClient::new(PerceptionWorkerConfig::installed("/opt/cua/worker"))
            .err()
            .expect("unbound installed workers must be rejected");
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);
    }

    #[test]
    fn installed_extension_identity_is_launch_bound_and_verified() {
        let config = PerceptionWorkerConfig::installed_with_identity("/opt/cua/worker", "cua-perception", "0.1.0");
        assert_eq!(
            config.args,
            ["--extension-id", "cua-perception", "--extension-version", "0.1.0",]
        );
        let expected = config.expected_extension_identity.as_ref();
        assert!(
            verify_expected_extension_identity(
                &json!({
                    "identity": {
                        "extension": {"id": "cua-perception", "version": "0.1.0"}
                    }
                }),
                expected,
            )
            .is_ok()
        );
        let failure = verify_expected_extension_identity(
            &json!({
                "identity": {
                    "extension": {"id": "cua-perception", "version": "0.28.2"}
                }
            }),
            expected,
        )
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);
    }

    #[test]
    fn perception_worker_config_rejects_invalid_limits() {
        let mut config = PerceptionWorkerConfig::new("/opt/cua/worker");
        config.request_timeout = Duration::ZERO;
        assert_eq!(
            PerceptionClient::new(config).err().unwrap().code,
            VisualParseErrorCode::ResourceLimitExceeded
        );
        let mut config = PerceptionWorkerConfig::new("/opt/cua/worker");
        config.max_frame_bytes = 0;
        assert_eq!(
            PerceptionClient::new(config).err().unwrap().code,
            VisualParseErrorCode::ResourceLimitExceeded
        );
        let mut config = PerceptionWorkerConfig::new("/opt/cua/worker").with_bounded_reuse(WarmWorkerPolicy {
            idle_ttl: Duration::ZERO,
            ..WarmWorkerPolicy::default()
        });
        config.expected_extension_identity = None;
        assert_eq!(
            PerceptionClient::new(config).err().unwrap().code,
            VisualParseErrorCode::ResourceLimitExceeded
        );
        let config =
            PerceptionWorkerConfig::new("/opt/cua/worker").with_containment_limits(containment::ContainmentLimits {
                max_processes: 0,
                ..containment::ContainmentLimits::default()
            });
        assert_eq!(
            PerceptionClient::new(config).err().unwrap().code,
            VisualParseErrorCode::ResourceLimitExceeded
        );
    }

    #[test]
    fn worker_config_exposes_expected_fields() {
        let config = PerceptionWorkerConfig::new("/opt/cua/worker");
        assert_eq!(config.executable, PathBuf::from("/opt/cua/worker"));
        assert!(config.args.is_empty());
        assert_eq!(config.request_timeout, Duration::from_secs(30));
        assert_eq!(config.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
        assert!(config.warm_worker.is_none());
        assert!(config.expected_extension_identity.is_none());
    }

    #[tokio::test]
    async fn in_memory_duplex_roundtrips_health_self_test_and_parse() {
        let (client_stream, mut worker_stream) = tokio::io::duplex(1 << 20);
        let (mut read_half, mut write_half) = tokio::io::split(client_stream);
        let expected_png = vec![1_u8, 2, 3, 4];
        let expected_payload = expected_png.clone();
        let worker = tokio::spawn(async move {
            for _ in 0..3 {
                let request = read_worker_request(&mut worker_stream).await.unwrap();
                let request_id = request["request_id"].as_str().unwrap().to_owned();
                assert_eq!(request["protocol"], PROTOCOL_VERSION);
                let result = match request["method"].as_str().unwrap() {
                    "health" => {
                        assert!(request_id.starts_with("health-"));
                        json!({
                            "ready": true,
                            "protocol": PROTOCOL_VERSION,
                            "runtime": "fixture_only",
                            "identity": fixture_identity("0.2.3"),
                        })
                    }
                    "self_test" => {
                        assert!(request_id.starts_with("self_test-"));
                        json!({
                            "passed": true,
                            "identity": fixture_identity("0.2.3"),
                        })
                    }
                    "parse" => {
                        assert!(request_id.starts_with("parse-"));
                        let image = &request["params"]["image"];
                        assert_eq!(image["byte_length"], 4);
                        assert_eq!(image["data_base64"], BASE64.encode(&expected_payload));
                        json!({
                            "capture_id": request["params"]["capture_id"],
                            "image": {
                                "sha256": FIXTURE_SHA256,
                                "width": image["width"],
                                "height": image["height"],
                            },
                            "coordinate_space": "image_pixels",
                            "regions": [{
                                "id": "text-1",
                                "kind": "text",
                                "bounds": {"x": 0, "y": 0, "width": 1, "height": 1},
                                "text": "fixture",
                                "confidence": 1.0,
                                "interactive": false,
                            }],
                            "runtime": "fixture_only",
                            "identity": fixture_identity("0.2.3"),
                        })
                    }
                    other => panic!("unexpected method {other}"),
                };
                let response = json!({
                    "protocol": PROTOCOL_VERSION,
                    "request_id": request_id,
                    "status": "ok",
                    "result": result,
                });
                write_json_frame(&mut worker_stream, &response, 1 << 20).await.unwrap();
            }
        });

        let mut config = PerceptionWorkerConfig::new("/unused/worker");
        config.expected_extension_identity = Some(ExpectedExtensionIdentity {
            id: "cua-perception".to_owned(),
            version: "0.2.3".to_owned(),
        });

        let health = exchange_request(&mut write_half, &mut read_half, &config, &WorkerRequest::Health)
            .await
            .unwrap();
        assert_eq!(health["ready"], true);
        assert_eq!(health["protocol"], PROTOCOL_VERSION);

        let self_test = exchange_request(&mut write_half, &mut read_half, &config, &WorkerRequest::SelfTest)
            .await
            .unwrap();
        assert_eq!(self_test["passed"], true);

        let parsed = exchange_request(
            &mut write_half,
            &mut read_half,
            &config,
            &WorkerRequest::Parse {
                capture_id: "capture-in-memory",
                width: 2,
                height: 2,
                png_bytes: &expected_png,
            },
        )
        .await
        .unwrap();
        assert_eq!(parsed["capture_id"], "capture-in-memory");
        assert_eq!(parsed["regions"][0]["text"], "fixture");

        worker.await.unwrap();
    }

    async fn exchange_with_mock_response(
        config: &PerceptionWorkerConfig,
        request: WorkerRequest<'_>,
        response: impl FnOnce(&Value) -> Value + Send + 'static,
    ) -> Result<Value, VisualParseError> {
        let (client_stream, mut worker_stream) = tokio::io::duplex(1 << 20);
        let (mut read_half, mut write_half) = tokio::io::split(client_stream);
        let worker = tokio::spawn(async move {
            let request = read_worker_request(&mut worker_stream).await.unwrap();
            let response = response(&request);
            write_json_frame(&mut worker_stream, &response, 1 << 20).await.unwrap();
        });
        let result = exchange_request(&mut write_half, &mut read_half, config, &request).await;
        worker.await.unwrap();
        result
    }

    #[tokio::test]
    async fn in_memory_protocol_maps_worker_failures() {
        let config = PerceptionWorkerConfig::new("/unused/worker");
        let request = || WorkerRequest::Parse {
            capture_id: "capture-test",
            width: 1,
            height: 1,
            png_bytes: &[1, 2, 3, 4],
        };

        let failure = exchange_with_mock_response(&config, WorkerRequest::Health, |request| {
            json!({
                "protocol": "cua-perception/2",
                "request_id": request["request_id"],
                "status": "ok",
                "result": {"ready": true},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::IncompatibleProtocol);

        let failure = exchange_with_mock_response(&config, WorkerRequest::Health, |_| {
            json!({
                "protocol": PROTOCOL_VERSION,
                "request_id": "wrong",
                "status": "ok",
                "result": {"ready": true, "protocol": PROTOCOL_VERSION},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::InvalidFrame);

        let failure = exchange_with_mock_response(&config, WorkerRequest::Health, |request| {
            json!({
                "protocol": PROTOCOL_VERSION,
                "request_id": request["request_id"],
                "status": "ok",
                "result": {"ready": false, "protocol": PROTOCOL_VERSION},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::IncompatibleProtocol);

        let failure = exchange_with_mock_response(&config, request(), |request| {
            json!({
                "protocol": PROTOCOL_VERSION,
                "request_id": request["request_id"],
                "status": "error",
                "error": {"code": "invalid_image", "message": "bytes changed"},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);

        let failure = exchange_with_mock_response(&config, request(), |request| {
            json!({
                "protocol": PROTOCOL_VERSION,
                "request_id": request["request_id"],
                "status": "error",
                "error": {"code": "inference_failed", "message": "boom"},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::InferenceFailed);
        assert!(failure.retryable);

        let strict_config =
            PerceptionWorkerConfig::installed_with_identity("/unused/worker", "cua-perception", "9.9.9");
        let failure = exchange_with_mock_response(&strict_config, WorkerRequest::SelfTest, |request| {
            json!({
                "protocol": PROTOCOL_VERSION,
                "request_id": request["request_id"],
                "status": "ok",
                "result": {"passed": true, "identity": fixture_identity("0.2.3")},
            })
        })
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);

        // Oversized outbound frame fails before touching the pipe.
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let tiny_config = PerceptionWorkerConfig {
            max_frame_bytes: 32,
            ..PerceptionWorkerConfig::new("/unused/worker")
        };
        let failure = exchange_request(
            &mut writer,
            &mut reader,
            &tiny_config,
            &WorkerRequest::Parse {
                capture_id: "capture-test",
                width: 1,
                height: 1,
                png_bytes: &[1, 2, 3, 4],
            },
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ResourceLimitExceeded);

        // A declared response length above the configured ceiling is rejected.
        let (client_stream, mut worker_stream) = tokio::io::duplex(1 << 20);
        let (mut read_half, mut write_half) = tokio::io::split(client_stream);
        let worker = tokio::spawn(async move {
            let _ = read_worker_request(&mut worker_stream).await.unwrap();
            let mut oversized = vec![0_u8; 4];
            oversized.copy_from_slice(&((1_u32 << 20).to_be_bytes()));
            worker_stream.write_all(&oversized).await.unwrap();
        });
        let failure = exchange_request(&mut write_half, &mut read_half, &tiny_config, &WorkerRequest::Health)
            .await
            .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ResourceLimitExceeded);
        worker.abort();
    }

    fn tile_worker_result(tile: &PreparedTile, capture_id: &str, regions: Value) -> Value {
        json!({
            "capture_id": capture_id,
            "image": {
                "sha256": sha256_hex(&tile.png_bytes),
                "width": tile.tile.width,
                "height": tile.tile.height,
            },
            "coordinate_space": "image_pixels",
            "regions": regions,
            "runtime": "fixture_only",
            "identity": fixture_identity("0.2.3"),
        })
    }

    #[test]
    fn tiled_assembly_remaps_deduplicates_and_validates_contract() {
        let config = TileConfig {
            max_tile_width: 40,
            max_tile_height: 32,
            overlap_px: 8,
            iou_dedup_threshold: 0.5,
            max_tile_bytes: MAX_SINGLE_IMAGE_BYTES,
        };
        let image = RgbaImage::from_fn(64, 32, |x, y| image::Rgba([(x * 3) as u8, (y * 5) as u8, 128, 255]));
        let plan = plan_tiles(64, 32, 1_000, config).unwrap();
        assert_eq!(plan.tiles.len(), 2);
        let tile_0 = TileRect {
            x: 0,
            y: 0,
            width: 40,
            height: 32,
        };
        let tile_1 = TileRect {
            x: 32,
            y: 0,
            width: 32,
            height: 32,
        };
        assert_eq!(plan.tiles, vec![tile_0, tile_1]);

        let prepared_0 = PreparedTile {
            tile: tile_0,
            png_bytes: crop_tile_to_png(&image, tile_0).unwrap(),
        };
        let prepared_1 = PreparedTile {
            tile: tile_1,
            png_bytes: crop_tile_to_png(&image, tile_1).unwrap(),
        };
        let result_0 = tile_worker_result(
            &prepared_0,
            "cap-1",
            json!([
                {
                    "id": "text-a",
                    "kind": "text",
                    "bounds": {"x": 0, "y": 0, "width": 8, "height": 8},
                    "text": "TopLeft",
                    "confidence": 0.8,
                    "interactive": false
                },
                {
                    "id": "text-seam",
                    "kind": "text",
                    "bounds": {"x": 32, "y": 4, "width": 8, "height": 8},
                    "text": "Seam",
                    "confidence": 0.75,
                    "interactive": false
                },
                {
                    "id": "icon-a",
                    "kind": "icon",
                    "bounds": {"x": 4, "y": 20, "width": 10, "height": 10},
                    "label": "gear",
                    "confidence": 0.7,
                    "interactive": false
                }
            ]),
        );
        let result_1 = tile_worker_result(
            &prepared_1,
            "cap-1",
            json!([
                {
                    "id": "text-seam",
                    "kind": "text",
                    "bounds": {"x": 0, "y": 4, "width": 8, "height": 8},
                    "text": "Seam",
                    "confidence": 0.95,
                    "interactive": false
                },
                {
                    "id": "icon-a",
                    "kind": "icon",
                    "bounds": {"x": 4, "y": 20, "width": 10, "height": 10},
                    "label": "gear",
                    "confidence": 0.7,
                    "interactive": false
                },
                {
                    "id": "text-b",
                    "kind": "text",
                    "bounds": {"x": 10, "y": 10, "width": 20, "height": 10},
                    "text": "BottomRight",
                    "confidence": 0.9,
                    "interactive": false
                }
            ]),
        );

        let output = assemble_tiled_output(
            "cap-1",
            64,
            32,
            &config,
            None,
            &[(prepared_0, result_0), (prepared_1, result_1)],
            12,
        )
        .unwrap();
        output.validate().unwrap();
        assert_eq!(output.schema, VISUAL_REGIONS_SCHEMA);
        assert_eq!(output.capture.capture_id, "cap-1");
        assert_eq!(output.capture.screenshot.width, 64);
        assert_eq!(output.capture.screenshot.height, 32);
        assert!(output.capture.screenshot.sha256.is_none());
        assert_eq!(output.parser.model_id, "deterministic_fixture");
        assert_eq!(output.parser.model_version, "1");
        assert_eq!(output.parser.extension_id, "cua-perception");
        assert_eq!(output.warnings.len(), 1);
        assert_eq!(output.warnings[0].code, "image_tiled");
        assert_eq!(output.timing.duration_ms, 12);

        let seam: Vec<_> = output
            .regions
            .iter()
            .filter(|region| region.bounds.x == 32 && region.bounds.y == 4)
            .collect();
        assert_eq!(seam.len(), 1);
        assert_eq!(seam[0].bounds.width, 8);
        assert_eq!(seam[0].bounds.height, 8);
        assert_eq!(seam[0].confidence, 0.95);
        assert_eq!(seam[0].text.as_deref(), Some("Seam"));

        let top_left = output
            .regions
            .iter()
            .find(|region| region.text.as_deref() == Some("TopLeft"))
            .unwrap();
        assert_eq!(
            (
                top_left.bounds.x,
                top_left.bounds.y,
                top_left.bounds.width,
                top_left.bounds.height
            ),
            (0, 0, 8, 8)
        );
        let bottom_right = output
            .regions
            .iter()
            .find(|region| region.text.as_deref() == Some("BottomRight"))
            .unwrap();
        assert_eq!(bottom_right.bounds.x, 42);
        assert_eq!(bottom_right.bounds.y, 10);
        let icon_positions: Vec<_> = output
            .regions
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Icon)
            .map(|region| region.bounds.x)
            .collect();
        assert_eq!(icon_positions, vec![4, 36]);
        assert_eq!(output.regions.len(), 5);
        let ids: std::collections::HashSet<_> = output.regions.iter().map(|region| region.id.clone()).collect();
        assert_eq!(ids.len(), output.regions.len());
    }

    #[test]
    fn tiled_assembly_rejects_mismatched_tile_digest_and_out_of_tile_regions() {
        let config = TileConfig::default();
        let image = RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
        let tile = TileRect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let prepared = PreparedTile {
            tile,
            png_bytes: crop_tile_to_png(&image, tile).unwrap(),
        };
        let valid_regions = json!([{
            "id": "text-1",
            "kind": "text",
            "bounds": {"x": 0, "y": 0, "width": 4, "height": 4},
            "text": "ok",
            "confidence": 0.9,
            "interactive": false
        }]);

        let mut bad_digest = tile_worker_result(&prepared, "cap-1", valid_regions.clone());
        bad_digest["image"]["sha256"] = json!(FIXTURE_SHA256);
        let failure =
            assemble_tiled_output("cap-1", 8, 8, &config, None, &[(prepared.clone(), bad_digest)], 1).unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);

        let bad_bounds = tile_worker_result(
            &prepared,
            "cap-1",
            json!([{
                "id": "text-1",
                "kind": "text",
                "bounds": {"x": 0, "y": 0, "width": 9, "height": 4},
                "text": "overflow",
                "confidence": 0.9,
                "interactive": false
            }]),
        );
        let failure = assemble_tiled_output("cap-1", 8, 8, &config, None, &[(prepared, bad_bounds)], 1).unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::ArtifactInvalid);
    }

    #[tokio::test]
    async fn real_fixture_worker_roundtrips_health_self_test_and_parse_when_available() {
        let Some(binary) = find_real_worker_binary() else {
            eprintln!("skipping real worker test: cua-perception binary not built");
            return;
        };
        let mut config = PerceptionWorkerConfig::new(&binary);
        config.args.push("--fixture".to_owned());
        let client = PerceptionClient::new(config).unwrap();
        let cancellation = PerceptionCancellation::default();

        let health = client.health(&cancellation).await.unwrap();
        assert_eq!(health["ready"], true);
        assert_eq!(health["protocol"], PROTOCOL_VERSION);
        assert_eq!(health["runtime"], "fixture_only");
        assert_eq!(health["identity"]["extension"]["id"], "cua-perception");

        let self_test = client.self_test(&cancellation).await.unwrap();
        assert_eq!(self_test["passed"], true);
        assert_eq!(self_test["identity"]["extension"]["id"], "cua-perception");

        let png = fixture_png();
        let parsed = client
            .parse("fixture-capture", 1, 1, &png, &cancellation)
            .await
            .unwrap();
        assert_eq!(parsed["capture_id"], "fixture-capture");
        assert_eq!(parsed["image"]["sha256"], FIXTURE_SHA256);
        assert_eq!(parsed["regions"][0]["text"], "fixture");
        assert_eq!(parsed["regions"][0]["confidence"], 1.0);
    }

    #[tokio::test]
    async fn real_fixture_warm_worker_reuses_one_process_and_recovers_when_available() {
        let Some(binary) = find_real_worker_binary() else {
            eprintln!("skipping real warm worker test: cua-perception binary not built");
            return;
        };
        let policy = WarmWorkerPolicy {
            startup_timeout: Duration::from_secs(10),
            inference_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_millis(500),
            idle_ttl: Duration::from_millis(150),
        };
        let mut config = PerceptionWorkerConfig::new(&binary).with_bounded_reuse(policy);
        config.args.push("--fixture".to_owned());
        let client = PerceptionClient::new(config).unwrap();
        let cancellation = PerceptionCancellation::default();
        let png = fixture_png();

        for capture in ["warm-1", "warm-2"] {
            let parsed = client.parse(capture, 1, 1, &png, &cancellation).await.unwrap();
            assert_eq!(parsed["capture_id"], capture);
        }
        let health = client.health(&cancellation).await.unwrap();
        assert_eq!(health["ready"], true);
        let self_test = client.self_test(&cancellation).await.unwrap();
        assert_eq!(self_test["passed"], true);

        tokio::time::sleep(Duration::from_millis(300)).await;
        let parsed = client
            .parse("warm-after-idle", 1, 1, &png, &cancellation)
            .await
            .unwrap();
        assert_eq!(parsed["capture_id"], "warm-after-idle");

        client.shutdown_now();
        let parsed = client
            .parse("warm-after-shutdown", 1, 1, &png, &cancellation)
            .await
            .unwrap();
        assert_eq!(parsed["capture_id"], "warm-after-shutdown");
    }

    #[derive(Default)]
    struct ToggleResolver {
        installed: StdMutex<Option<PerceptionClient>>,
        deferred: StdMutex<bool>,
    }

    impl PerceptionClientResolver for ToggleResolver {
        fn fingerprint(&self) -> String {
            if *self.deferred.lock().unwrap() {
                return "deferred".to_owned();
            }
            match self.installed.lock().unwrap().is_some() {
                true => "installed".to_owned(),
                false => "removed".to_owned(),
            }
        }

        fn resolve(&self) -> Result<PerceptionClient, ResolutionDeferred> {
            if *self.deferred.lock().unwrap() {
                return Err(ResolutionDeferred);
            }
            Ok(self
                .installed
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(PerceptionClient::unavailable))
        }
    }

    #[tokio::test]
    async fn live_handle_resolves_changes_and_defers_unavailable_installs() {
        let resolver = Arc::new(ToggleResolver::default());
        let handle = PerceptionClientHandle::live(Arc::clone(&resolver) as Arc<dyn PerceptionClientResolver>);
        assert!(!handle.current().await.is_available());
        assert!(!handle.current_blocking().is_available());

        *resolver.deferred.lock().unwrap() = true;
        assert!(!handle.current().await.is_available());

        *resolver.deferred.lock().unwrap() = false;
        let mut config = PerceptionWorkerConfig::new("/unused/worker");
        config.expected_extension_identity = Some(ExpectedExtensionIdentity {
            id: "cua-perception".to_owned(),
            version: "0.2.3".to_owned(),
        });
        *resolver.installed.lock().unwrap() = Some(PerceptionClient::new(config).unwrap());
        assert!(handle.current().await.is_available());
        assert!(handle.current_blocking().is_available());

        *resolver.installed.lock().unwrap() = None;
        assert!(!handle.current().await.is_available());

        let fixed = PerceptionClientHandle::from(PerceptionClient::unavailable());
        assert!(!fixed.current().await.is_available());
        handle.shutdown_now();
        fixed.shutdown_now();
    }

    const SCRIPTED_WORKER: &str = r#"
import base64, hashlib, json, os, struct, sys

pid_file = sys.argv[1]
with open(pid_file, "a", encoding="utf-8") as handle:
    handle.write(str(os.getpid()) + "\n")

def read_frame():
    prefix = sys.stdin.buffer.read(4)
    if len(prefix) != 4:
        return None
    size = struct.unpack(">I", prefix)[0]
    payload = sys.stdin.buffer.read(size)
    if len(payload) != size:
        sys.exit(3)
    return json.loads(payload)

def write_frame(value):
    payload = json.dumps(value, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(struct.pack(">I", len(payload)) + payload)
    sys.stdout.buffer.flush()

extension = {"id": "cua-perception", "version": "0.2.3"}
identity = {
    "extension": extension,
    "backend": "deterministic_fixture",
    "fixture_sha256": "0" * 64,
}

while True:
    request = read_frame()
    if request is None:
        break
    request_id = request.get("request_id")
    method = request.get("method")
    if method == "health":
        result = {
            "ready": True,
            "protocol": "cua-perception/1",
            "runtime": "fixture_only",
            "identity": identity,
        }
        write_frame({"protocol": "cua-perception/1", "request_id": request_id, "status": "ok", "result": result})
    elif method == "self_test":
        result = {"passed": True, "identity": identity}
        write_frame({"protocol": "cua-perception/1", "request_id": request_id, "status": "ok", "result": result})
    elif method == "parse":
        with open(pid_file, "a", encoding="utf-8") as handle:
            handle.write("parse\n")
        params = request.get("params", {})
        image = params.get("image", {})
        raw = base64.b64decode(image.get("data_base64", ""))
        width = int(image.get("width", 0))
        height = int(image.get("height", 0))
        digest = hashlib.sha256(raw).hexdigest()
        text_y = 8 if height >= 24 else 0
        text_height = min(16, height)
        text_width = min(32, width)
        right_x = max(width - 32, 0)
        icon_x = 4 if width > 16 else 0
        icon_y = 4 if height > 16 else 0
        icon_width = min(8, width)
        icon_height = min(8, height)
        regions = [
            {
                "id": "text-left",
                "kind": "text",
                "bounds": {"x": 0, "y": text_y, "width": text_width, "height": text_height},
                "text": "Left",
                "confidence": 0.91,
                "interactive": False,
            },
            {
                "id": "text-right",
                "kind": "text",
                "bounds": {"x": right_x, "y": text_y, "width": text_width, "height": text_height},
                "text": "Right",
                "confidence": 0.77,
                "interactive": False,
            },
            {
                "id": "icon-1",
                "kind": "icon",
                "bounds": {"x": icon_x, "y": icon_y, "width": icon_width, "height": icon_height},
                "label": "glyph",
                "confidence": 0.8,
                "interactive": False,
            },
        ]
        result = {
            "capture_id": params.get("capture_id"),
            "image": {"sha256": digest, "width": width, "height": height},
            "coordinate_space": "image_pixels",
            "regions": regions,
            "runtime": "fixture_only",
            "identity": identity,
        }
        write_frame({"protocol": "cua-perception/1", "request_id": request_id, "status": "ok", "result": result})
    else:
        write_frame({
            "protocol": "cua-perception/1",
            "request_id": request_id,
            "status": "error",
            "error": {"code": "invalid_request", "message": "unknown method"},
        })
"#;

    fn write_scripted_worker(directory: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let script = directory.path().join("scripted_worker.py");
        std::fs::write(&script, SCRIPTED_WORKER).unwrap();
        let pid_file = directory.path().join("worker-calls.log");
        (script, pid_file)
    }

    fn call_lines(pid_file: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(pid_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn gradient_image(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8, 255])
        })
    }

    #[tokio::test]
    async fn scripted_worker_tiled_parse_remaps_and_deduplicates_real_subprocess() {
        let Some(python) = find_python() else {
            eprintln!("skipping scripted worker tiled test: no python interpreter available");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let (script, pid_file) = write_scripted_worker(&directory);
        let tile_config = TileConfig {
            max_tile_width: 256,
            max_tile_height: 256,
            overlap_px: 32,
            iou_dedup_threshold: 0.5,
            max_tile_bytes: MAX_SINGLE_IMAGE_BYTES,
        };
        let image = gradient_image(500, 300);
        let cancellation = PerceptionCancellation::default();

        let cold_config =
            PerceptionWorkerConfig::new(&python).with_containment_limits(containment::ContainmentLimits::default());
        let mut cold_config = cold_config;
        cold_config.args = vec![script.display().to_string(), pid_file.display().to_string()];
        let cold_client = PerceptionClient::new(cold_config).unwrap();
        let output = cold_client
            .parse_rgba_with_tiling("cap-tiled", &image, &tile_config, &cancellation)
            .await
            .unwrap();
        output.validate().unwrap();
        assert_eq!(output.capture.capture_id, "cap-tiled");
        assert_eq!(output.capture.screenshot.width, 500);
        assert_eq!(output.capture.screenshot.height, 300);
        assert!(output.capture.screenshot.sha256.is_none());
        assert_eq!(output.warnings.len(), 1);
        assert_eq!(output.warnings[0].code, "image_tiled");
        assert_eq!(output.parser.model_id, "deterministic_fixture");
        assert_eq!(output.regions.len(), 14);

        let seam: Vec<_> = output
            .regions
            .iter()
            .filter(|region| {
                region.kind == VisualRegionKind::Text
                    && region.bounds.x == 224
                    && region.bounds.y == 8
                    && region.bounds.width == 32
                    && region.bounds.height == 16
            })
            .collect();
        assert_eq!(seam.len(), 1);
        assert_eq!(seam[0].confidence, 0.91);
        let ids: std::collections::HashSet<_> = output.regions.iter().map(|region| region.id.clone()).collect();
        assert_eq!(ids.len(), output.regions.len());
        for region in &output.regions {
            assert!(region.bounds.right() <= 500);
            assert!(region.bounds.bottom() <= 300);
        }
        let cold_calls = call_lines(&pid_file);
        assert_eq!(
            cold_calls.iter().filter(|line| line.as_str() == "parse").count(),
            6,
            "cold tiled parse must run one worker per tile: {cold_calls:?}"
        );
        assert_eq!(
            cold_calls
                .iter()
                .filter(|line| line.chars().all(|c| c.is_ascii_digit()))
                .count(),
            6,
            "one process per cold parse: {cold_calls:?}"
        );

        let _ = std::fs::remove_file(&pid_file);
        let warm_policy = WarmWorkerPolicy {
            startup_timeout: Duration::from_secs(10),
            inference_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_millis(500),
            idle_ttl: Duration::from_secs(5),
        };
        let mut warm_config = PerceptionWorkerConfig::new(&python).with_bounded_reuse(warm_policy);
        warm_config.args = vec![script.display().to_string(), pid_file.display().to_string()];
        let warm_client = PerceptionClient::new(warm_config).unwrap();
        let warm_output = warm_client
            .parse_rgba_with_tiling("cap-tiled-warm", &image, &tile_config, &cancellation)
            .await
            .unwrap();
        warm_output.validate().unwrap();
        assert_eq!(warm_output.regions.len(), 14);
        let warm_calls = call_lines(&pid_file);
        assert_eq!(
            warm_calls.iter().filter(|line| line.as_str() == "parse").count(),
            6,
            "warm tiled parse must issue six parse requests: {warm_calls:?}"
        );
        assert_eq!(
            warm_calls
                .iter()
                .filter(|line| line.chars().all(|c| c.is_ascii_digit()))
                .count(),
            1,
            "warm tiled parse must reuse one worker process: {warm_calls:?}"
        );
        warm_client.shutdown_now();
    }

    #[tokio::test]
    async fn scripted_worker_single_tile_parse_keeps_full_png_digest() {
        let Some(python) = find_python() else {
            eprintln!("skipping scripted worker single-tile test: no python interpreter available");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let (script, pid_file) = write_scripted_worker(&directory);
        let mut config = PerceptionWorkerConfig::new(&python);
        config.args = vec![script.display().to_string(), pid_file.display().to_string()];
        let client = PerceptionClient::new(config).unwrap();
        let image = gradient_image(20, 12);
        let output = client
            .parse_rgba_with_tiling(
                "cap-single",
                &image,
                &TileConfig::default(),
                &PerceptionCancellation::default(),
            )
            .await
            .unwrap();
        output.validate().unwrap();
        assert!(output.warnings.is_empty());
        assert!(output.capture.screenshot.sha256.is_some());
        assert!(output.capture.screenshot.reference.starts_with("png-sha256:"));
        assert_eq!(output.capture.screenshot.width, 20);
        assert_eq!(output.capture.screenshot.height, 12);
        let text: Vec<_> = output
            .regions
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Text)
            .collect();
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].bounds.x, 0);
        assert_eq!(text[0].bounds.width, 20);
        assert_eq!(text[0].confidence, 0.91);
        let icons: Vec<_> = output
            .regions
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Icon)
            .collect();
        assert_eq!(icons.len(), 1);
        assert_eq!(
            call_lines(&pid_file)
                .iter()
                .filter(|line| line.as_str() == "parse")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn live_handle_parse_survives_replacement_when_real_worker_is_available() {
        let Some(binary) = find_real_worker_binary() else {
            eprintln!("skipping live handle real worker test: cua-perception binary not built");
            return;
        };
        #[derive(Default)]
        struct ScriptedResolver {
            state: StdMutex<(String, Option<PerceptionClient>)>,
        }
        impl PerceptionClientResolver for ScriptedResolver {
            fn fingerprint(&self) -> String {
                self.state.lock().unwrap().0.clone()
            }
            fn resolve(&self) -> Result<PerceptionClient, ResolutionDeferred> {
                Ok(self
                    .state
                    .lock()
                    .unwrap()
                    .1
                    .clone()
                    .unwrap_or_else(PerceptionClient::unavailable))
            }
        }
        let mut config = PerceptionWorkerConfig::new(&binary);
        config.args.push("--fixture".to_owned());
        let installed = PerceptionClient::new(config).unwrap();
        let resolver = Arc::new(ScriptedResolver {
            state: StdMutex::new(("v1".to_owned(), Some(installed))),
        });
        let handle = PerceptionClientHandle::live(Arc::clone(&resolver) as Arc<dyn PerceptionClientResolver>);
        let png = fixture_png();
        let parsed = handle
            .current()
            .await
            .parse("live-1", 1, 1, &png, &PerceptionCancellation::default())
            .await
            .unwrap();
        assert_eq!(parsed["capture_id"], "live-1");

        *resolver.state.lock().unwrap() = ("removed".to_owned(), None);
        let failure = handle
            .current()
            .await
            .parse("live-2", 1, 1, &png, &PerceptionCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(failure.code, VisualParseErrorCode::NotInstalled);
        handle.shutdown_now();
    }
}
