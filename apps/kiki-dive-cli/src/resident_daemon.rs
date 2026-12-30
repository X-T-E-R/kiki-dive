//! Shared resident daemon launcher used by both `kikidive daemon run` and the
//! daemon the desktop app (`kiki-dive`) runs in its own process.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use kiki_dive_runtime::{
    audio,
    config::{AppConfig, CredentialsStore, EnvFileStore, default_config_dir},
    control::{self, ControlHandle, ControlRuntime, DesktopClaim, ExecutionMode},
    daemon::{DaemonServer, watch::Watcher},
    desktop,
    models::{BrainPlan, Catalog, DecisionPlan, ModelBundle, ModelError, RoutePlan, SessionMeter},
    overlay::{self, HudOptions, Overlay},
    recording,
    telemetry::JsonlLedger,
};

use crate::error::Error;
use divekit_devices::host::{DeviceHost, DeviceHostConfig};
use divekit_devices::{ActorOrigin, CatalogScope, ControlKind, DeviceRuntime};
use tokio_util::sync::CancellationToken;

type SharedDeviceRuntimeEntry = (Arc<divekit_devices::DeviceRuntime>, Option<PathBuf>);

static SHARED_DEVICE_RUNTIME: OnceLock<RwLock<Option<SharedDeviceRuntimeEntry>>> =
    OnceLock::new();

fn shared_device_runtime_slot() -> &'static RwLock<Option<SharedDeviceRuntimeEntry>> {
    SHARED_DEVICE_RUNTIME.get_or_init(|| RwLock::new(None))
}

fn normalized_config_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Installs the resident daemon's authoritative [`divekit_devices::DeviceRuntime`] so all
/// in-process phone entrypoints (Device IPC, BYOK `AndroidPhoneAdapter`, Mosaic `surfaces::phone`,
/// Operator, and SkyDive CLI) traverse the single shared runtime, domain arbiter, and scrcpy v4
/// session without spawning a second owner.
pub fn install_shared_device_runtime(runtime: Arc<divekit_devices::DeviceRuntime>) {
    install_shared_device_runtime_for_config(runtime, None);
}

/// Same as [`install_shared_device_runtime`], tagging the shared runtime with the resolved
/// `config_path` it was initialized from so explicit `--config <other>/config.toml` invocations
/// never accidentally reuse a runtime bound to a different configuration directory.
pub fn install_shared_device_runtime_for_config(
    runtime: Arc<divekit_devices::DeviceRuntime>,
    config_path: Option<PathBuf>,
) {
    let norm = config_path.as_deref().map(normalized_config_path);
    *shared_device_runtime_slot()
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some((runtime, norm));
}

/// Returns the in-process resident [`divekit_devices::DeviceRuntime`] if mounted in this process.
/// Never lazily fabricates a second parallel adapter/runtime behind the daemon's back; cross-process
/// callers attach via `run/device-ipc.runtime.json` (`DeviceIpcClient`).
#[must_use]
pub fn shared_device_runtime() -> Option<Arc<divekit_devices::DeviceRuntime>> {
    shared_device_runtime_for_config(None)
}

/// Returns the in-process shared [`divekit_devices::DeviceRuntime`] if mounted and compatible with
/// `config_path` (`None` matches any installed runtime; `Some(p)` requires matching config path).
#[must_use]
pub fn shared_device_runtime_for_config(
    config_path: Option<&Path>,
) -> Option<Arc<divekit_devices::DeviceRuntime>> {
    let guard = shared_device_runtime_slot()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let (rt, installed_path) = guard.as_ref()?;
    match config_path {
        None => Some(Arc::clone(rt)),
        Some(req) => {
            let req_norm = normalized_config_path(req);
            installed_path
                .as_ref()
                .is_some_and(|p| p == &req_norm)
                .then(|| Arc::clone(rt))
        }
    }
}

/// Clears the in-process shared [`divekit_devices::DeviceRuntime`] slot ONLY when the
/// currently installed runtime matches `expected_instance` (called by `DeviceHost`
/// `on_owner_dispose` while the physical domain lock is still held).
pub fn clear_shared_device_runtime_if_instance(expected_instance: uuid::Uuid) {
    let mut guard = shared_device_runtime_slot()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if guard
        .as_ref()
        .is_some_and(|(rt, _)| rt.runtime_instance() == expected_instance)
    {
        *guard = None;
    }
}

/// Builds a store-backed [`divekit_devices::DeviceRuntime`] for `DeviceHost::open_or_attach`
/// closures ONLY (never called outside a physical domain lock).
pub(crate) fn build_device_runtime_for_host_closure(
    runtime_instance: uuid::Uuid,
    runtime_config: divekit_devices::RuntimeConfig,
    cfg_path: &Path,
) -> Arc<divekit_devices::DeviceRuntime> {
    let rt = build_owner(runtime_instance, runtime_config, cfg_path, Default::default());
    // A standalone phone host owns the control domain but no desktop writer. Publish
    // the domain so an attached E1 and its capsule can watch and toggle its lock.
    rt.upsert_record(divekit_devices::TargetRecord {
        key: "local:primary".into(),
        aliases: Vec::new(),
        kind: divekit_devices::DeviceKind::LocalDisplay,
        label: "Local desktop".into(),
        origin: divekit_devices::TargetOrigin::System,
        saved: false,
        endpoints: Vec::new(),
        presence: divekit_devices::TargetPresence::Unknown,
        connection: Default::default(),
        caps: Default::default(),
        last_verified_at_ms: None,
        stale_since_ms: None,
        geometry: None,
        input_domains: vec![divekit_contract::PhysicalDomainKey::Local],
        control: Default::default(),
        revision: 0,
    });
    rt
}

fn build_owner(
    runtime_instance: uuid::Uuid,
    runtime_config: divekit_devices::RuntimeConfig,
    cfg_path: &Path,
    core: Arc<divekit_contract::UnifiedDomainArbiter>,
) -> Arc<DeviceRuntime> {
    let mut store = divekit_devices::TomlConfigDeviceStore::for_config_path(cfg_path.to_path_buf());
    if let Some((legacy, true)) = kiki_dive_contract::atomic_file::resolve_readable_config_path(cfg_path) {
        store = store.with_read_fallback(legacy);
    }
    let device_store: Arc<dyn divekit_devices::DeviceStore> = Arc::new(store);
    let rt = DeviceRuntime::with_store_and_config(
        runtime_instance,
        Arc::new(divekit_devices::UnifiedDomainArbiter::from_contract(core)),
        Arc::clone(&device_store),
        runtime_config,
    );
    rt.register_adapter(Arc::new(
        divekit_devices::RfbPveDeviceAdapter::with_real_pve_bridge(Arc::clone(&device_store)),
    ));
    rt.register_adapter(Arc::new(divekit_devices::V42DeviceAdapter::new()));
    let initial_cfg = load_android_adapter_config(cfg_path, device_store.as_ref());
    rt.register_android_adapter(Arc::new(divekit_devices::AndroidDeviceAdapter::with_config(
        initial_cfg,
    )));
    rt
}

/// Parses real user-configured Android anti-detect / vision / touch preferences from
/// `config_path` (`[android]` / `[targets.android]` TOML tables) and any saved Android
/// device metadata stored in `DeviceStore` — never replays stale in-memory adapter defaults.
#[must_use]
pub fn load_android_adapter_config(
    config_path: &Path,
    store: &dyn divekit_devices::DeviceStore,
) -> divekit_devices::AndroidAdapterConfig {
    let readable = kiki_dive_contract::atomic_file::resolve_readable_config_path(config_path);
    let path = readable.as_ref().map_or(config_path, |(path, _)| path.as_path());
    divekit_devices::AndroidAdapterConfig::load_from_config_and_store(path, store)
}

pub fn sanitized_id(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.:".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || !out.as_bytes()[0].is_ascii_alphanumeric() {
        out.insert(0, 'x');
    }
    out.truncate(96);
    out
}

pub fn fs_ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

pub fn desktop_claim_for(app: &AppConfig, config_dir: &Path) -> Result<Option<DesktopClaim>, Error> {
    if app.control.execution_mode >= ExecutionMode::DryRun {
        return Ok(None);
    }
    let legacy_runtime = config_dir.join("run");
    Ok(Some(DesktopClaim::try_acquire_domain_with_legacy(
        &kiki_dive_runtime::control::InputDomain::local_desktop(),
        Some(legacy_runtime.as_path()),
    )?))
}

/// Configure resident host roles: optional cloud routes that lack credentials
/// fall back to built-in/disabled roles so the local daemon always boots cleanly.
pub fn configure_host_roles(
    app: &mut AppConfig,
    store: &dyn CredentialsStore,
    mcp: bool,
) -> Result<(), ModelError> {
    if mcp {
        app.routing.speech = "disabled".into();
        app.routing.brain = "disabled".into();
    }
    let mut routing = app.routing.clone();
    for (role, route, fallback) in [
        ("brain", &mut routing.brain, "disabled"),
        ("speech", &mut routing.speech, "disabled"),
        ("decide", &mut routing.decide, "local"),
        ("motor", &mut routing.motor, "direct"),
        ("verify", &mut routing.verify, "os"),
    ] {
        let Some(provider) = app.active_provider(role, route)? else {
            continue;
        };
        match store.resolve(&provider) {
            Ok(_) => continue,
            Err(ModelError::MissingEnv { .. }) => {
                tracing::warn!(
                    role,
                    fallback,
                    "Missing credential, using built-in route for this session"
                );
                *route = fallback.into();
            }
            Err(error) => return Err(error),
        }
    }
    app.routing = routing;
    let is_builtin_kind = |route: &kiki_dive_runtime::config::RoleRoute, expected: &str| {
        let name = route.provider();
        name == expected
            || app
                .providers
                .get(name)
                .is_some_and(|p| p.kind == expected && p.protocol.is_none())
    };
    if is_builtin_kind(&app.routing.brain, "disabled")
        && is_builtin_kind(&app.routing.speech, "passthrough")
    {
        app.routing.speech = "disabled".into();
    }
    Ok(())
}

fn bind_runtime(
    app: &AppConfig,
    store: &dyn CredentialsStore,
    ledger: Arc<JsonlLedger>,
    #[cfg(feature = "voice-hub")] voice_runtime: Option<&Arc<kiki_dive_runtime::models::voice::VoiceRuntime>>,
) -> Result<(ModelBundle, ControlRuntime, DecisionPlan), ModelError> {
    let plan = RoutePlan::resolve(app, &Catalog::builtin())?;
    let meter = SessionMeter::new(app.control.max_session_micro_usd);
    let usage_ledger: Arc<JsonlLedger> = Arc::clone(&ledger);
    let usage_sink: Arc<dyn kiki_dive_runtime::telemetry::TelemetrySink> = usage_ledger;
    meter.set_usage_sink(kiki_dive_runtime::telemetry::usage::auxiliary_usage_sink(usage_sink));
    let mut models = plan.bind(app, store, Some(meter.clone()))?;
    #[cfg(feature = "voice-hub")]
    if matches!(plan.speech, kiki_dive_runtime::models::SpeechPlan::VoiceHub)
        && let Some(rt) = voice_runtime
    {
        models.speech = rt.speech_adapter(kiki_dive_contract::voice_hub::VoiceScope::All);
    }
    models.speech =
        kiki_dive_runtime::models::speech::with_eot(models.speech, app.control.speech_eot.as_ref())?;
    let (provider, model, tariff) = match &plan.brain {
        BrainPlan::Remote(route) => (
            route.engine.as_str(),
            route.model.as_deref().unwrap_or("unknown"),
            route.tariff,
        ),
        BrainPlan::Disabled => ("disabled", "unknown", None),
    };
    let runtime = ControlRuntime {
        pricing: Some(Arc::new(move |usage| {
            tariff.map(|rate| rate.quote_micro_usd(&usage))
        })),
        session_meter: Some(meter),
        telemetry: Some((ledger, sanitized_id(provider), sanitized_id(model))),
        ..Default::default()
    };
    Ok((models, runtime, plan.decide))
}

/// Construct the production [`Overlay`] backend for the resident daemon.
///
/// - `overlay_override`: test/explicit override wins.
/// - `headless == true`: `NoopOverlay` (no GUI windows).
/// - `!headless` (both embedded desktop app and standalone CLI daemon): mounts the unified
///   `kiki_dive_runtime::overlay::NativeOverlay` in `feedback_only = true` mode (single click-through
///   `WDA_EXCLUDEFROMCAPTURE` canvas HWND backed by `HudOverlayEngine`, never spawning the
///   legacy DeskDive pill/panel window; desktop tray, floating orb, and floating bar belong
///   exclusively to `kiki-dive`).
///
/// If native overlay construction fails on a headless or constrained desktop session,
/// logs a warning and degrades honestly to [`overlay::NoopOverlay`] instead of aborting
/// resident daemon startup (H03).
pub fn build_daemon_overlay(
    app: &AppConfig,
    hud: HudOptions,
    config_path: Option<PathBuf>,
    headless: bool,
    embedded: bool,
    overlay_override: Option<Arc<dyn Overlay>>,
) -> Result<Arc<dyn Overlay>, Error> {
    build_daemon_overlay_with_hub(
        app,
        hud,
        config_path,
        headless,
        embedded,
        overlay_override,
        None,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonOverlayMode {
    HeadlessNoop,
    FeedbackOnly,
}

fn select_daemon_overlay_mode(headless: bool, _embedded: bool) -> DaemonOverlayMode {
    if headless {
        DaemonOverlayMode::HeadlessNoop
    } else {
        DaemonOverlayMode::FeedbackOnly
    }
}

/// Standalone CLI daemons never mount the legacy DeskDive Win32 tray; desktop tray,
/// floating orb, floating bar, and settings UI belong exclusively to `kiki-dive`.
const fn should_mount_legacy_tray(_headless: bool, _embedded: bool) -> bool {
    false
}

/// Same as [`build_daemon_overlay`], additionally binding the shared resident
/// [`kiki_dive_runtime::delivery::RuntimeEventHub`] so HUD events publish even without
/// microphone, TTS, or delivery SQLite storage.
pub fn build_daemon_overlay_with_hub(
    app: &AppConfig,
    hud: HudOptions,
    _config_path: Option<PathBuf>,
    headless: bool,
    embedded: bool,
    overlay_override: Option<Arc<dyn Overlay>>,
    event_hub: Option<kiki_dive_runtime::delivery::RuntimeEventHub>,
) -> Result<Arc<dyn Overlay>, Error> {
    Ok(open_daemon_overlay(app, hud, headless, embedded, overlay_override, event_hub).0)
}

/// The overlay and, when one was wanted, whether it came up.
fn open_daemon_overlay(
    app: &AppConfig,
    mut hud: HudOptions,
    headless: bool,
    embedded: bool,
    overlay_override: Option<Arc<dyn Overlay>>,
    event_hub: Option<kiki_dive_runtime::delivery::RuntimeEventHub>,
) -> (Arc<dyn Overlay>, Option<Result<(), String>>) {
    if let Some(overlay) = overlay_override {
        return (overlay, Some(Ok(())));
    }
    let mode = select_daemon_overlay_mode(headless, embedded);
    if mode == DaemonOverlayMode::HeadlessNoop {
        return (Arc::new(overlay::NoopOverlay::new()), None);
    }
    hud.feedback_only = true;
    hud.initial_feedback = Some(app.ui.feedback.clone());
    let (overlay, outcome) =
        overlay_or_reason(overlay::platform_overlay_with_options_and_hub(hud, event_hub));
    (overlay, Some(outcome))
}

/// The overlay, or a stand-in that draws nothing together with why.
fn overlay_or_reason(
    opened: Result<Arc<dyn Overlay>, overlay::OverlayError>,
) -> (Arc<dyn Overlay>, Result<(), String>) {
    match opened {
        Ok(native) => (native, Ok(())),
        Err(error) => {
            tracing::warn!(%error, "On-screen feedback is unavailable; the service continues without it");
            (
                Arc::new(overlay::NoopOverlay::new()),
                Err(crate::redact::redact_text(&error.to_string())),
            )
        }
    }
}

const BROWSER_LOOKUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

fn mount_browser(server: DaemonServer, ego: cua_browser::EgoRunner) -> DaemonServer {
    tracing::info!(cli = %ego.cli_path().display(), "Mounted Ego browser runtime on Form B daemon");
    server.with_browser(Arc::new(control::EgoBrowserAdapter::new(ego)))
}

/// Mount the browser executor once the user has installed it.
async fn mount_browser_when_found(
    server: DaemonServer,
    lookup_interval: std::time::Duration,
    find: impl Fn() -> Option<cua_browser::EgoRunner> + Clone + Send + 'static,
) {
    let cancel = server.cancellation_token();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(lookup_interval) => {}
        }
        if let Ok(Some(ego)) = tokio::task::spawn_blocking(find.clone()).await {
            mount_browser(server, ego);
            return;
        }
    }
}

/// Start the single writable desktop owner that hosts the E1 + delivery IPC service.
///
/// Shared by both `kikidive daemon run` and the desktop app's in-process daemon. When
/// `embedded` is true, native tray creation is skipped because the app has its own tray icon.
pub async fn launch_resident_daemon(
    app: AppConfig,
    hud: HudOptions,
    config_dir: Option<PathBuf>,
    config_path: PathBuf,
    headless: bool,
    embedded: bool,
) -> Result<DaemonServer, Error> {
    launch_resident_daemon_with_backends(
        app,
        hud,
        config_dir,
        config_path,
        headless,
        embedded,
        Backends::default(),
    )
    .await
}

/// What stands in for this machine's own devices, so that tests can run the real
/// wiring without a sound, a window or a hand on somebody's mouse.
#[derive(Default)]
pub struct Backends {
    pub audio: Option<Arc<dyn audio::AudioBackend>>,
    pub overlay: Option<Arc<dyn Overlay>>,
    /// The machine's own desktop needs a lit display and belongs to one process at a
    /// time. With another one it is neither opened nor claimed.
    pub desktop: Option<Arc<dyn desktop::DesktopBackend>>,
    /// Optional custom Operator runner (defaults to `FormBOperatorRunner::new()`).
    pub operator_runner: Option<Arc<dyn kiki_dive_runtime::daemon::OperatorRunner>>,
}

/// Normalize a filesystem path into a user-facing string, stripping the
/// Windows `\\?\` verbatim extended-length prefix when present.
#[must_use]
pub fn clean_host_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return stripped.to_owned();
        }
    }
    raw.into_owned()
}

/// Build [`kiki_dive_runtime::daemon::HostIdentityInfo`] for the current process with an explicit
/// product version supplied by the embedding host.
#[must_use]
pub fn host_identity_with_version(
    host_kind: &str,
    build_version: impl Into<String>,
) -> kiki_dive_runtime::daemon::HostIdentityInfo {
    let host_exe = std::env::current_exe()
        .ok()
        .map(|exe| exe.canonicalize().unwrap_or(exe))
        .map(|exe| clean_host_path_string(&exe));
    kiki_dive_runtime::daemon::HostIdentityInfo {
        host_kind: host_kind.to_owned(),
        host_exe,
        build_version: Some(build_version.into()),
    }
}

/// Build the default [`kiki_dive_runtime::daemon::HostIdentityInfo`] for the `kikidive` process.
#[must_use]
pub fn default_host_identity(host_kind: &str) -> kiki_dive_runtime::daemon::HostIdentityInfo {
    host_identity_with_version(host_kind, env!("CARGO_PKG_VERSION"))
}

/// Mounted `divekit-devices` host handle bound to a resident [`DaemonServer`],
/// owning or attaching via [`divekit_devices::host::DeviceHost`] so only one physical
/// domain owner exists per user and teardown drains cleanly via `host.dispose().await`.
pub struct MountedDeviceIpc {
    current: tokio::sync::watch::Receiver<Arc<DeviceHost>>,
    supervisor: Option<tokio::task::JoinHandle<io::Result<()>>>,
}

pub(crate) async fn dispose_host(host: &DeviceHost) -> io::Result<()> {
    let report = host.dispose().await;
    tracing::debug!(?report, "device host disposed");
    if !report.adapter_errors.is_empty() || (host.runtime().is_some() && !(report.ipc_stopped && report.lock_released))
    {
        let err = io::Error::other(format!("device cleanup unconfirmed: {report:?}"));
        tracing::error!(%err);
        return Err(err);
    }
    Ok(())
}

impl MountedDeviceIpc {
    pub fn host(&self) -> Arc<DeviceHost> {
        self.current.borrow().clone()
    }

    /// Caller first cancels the daemon, stopping any owner handover.
    pub async fn shutdown(mut self) -> io::Result<()> {
        let joined = match self.supervisor.take() {
            Some(task) => task.await.map_err(io::Error::other).and_then(|res| res),
            None => Ok(()),
        };
        let cleanup = dispose_host(&self.host()).await;
        joined.and(cleanup)
    }
}

struct ResidentDeviceFactory {
    config: DeviceHostConfig,
    desktop: Arc<dyn desktop::DesktopBackend>,
    mode: ExecutionMode,
    native_win32: bool,
    simulated: bool,
    coexistence: control::CoexistencePolicy,
}

impl ResidentDeviceFactory {
    async fn open(
        &self,
        core: Option<&Arc<divekit_contract::UnifiedDomainArbiter>>,
    ) -> Result<Arc<DeviceHost>, divekit_devices::DeviceError> {
        let path = self.config.config_path.as_deref().expect("resident config path");
        DeviceHost::open_or_attach(
            |id, options| {
                let rt = build_owner(id, options, path, core.cloned().unwrap_or_default());
                let migration = crate::legacy_migration::migrate_legacy_ledgers_once(path, rt.store().as_ref());
                if !migration.imported_keys.is_empty() {
                    tracing::info!(count = migration.imported_keys.len(), "imported legacy device records");
                    if let Err(err) = rt.reload_saved_devices_from_store() {
                        tracing::warn!(%err, "refresh after device import");
                    }
                    rt.update_android_config(load_android_adapter_config(path, rt.store().as_ref()));
                }
                if !migration.warnings.is_empty() {
                    tracing::warn!(warnings = ?migration.warnings, "legacy device ledger import warnings");
                }
                rt.register_adapter(Arc::new(divekit_devices::LocalDesktopAdapter::new_with_mode(
                    self.desktop.clone(),
                    self.mode,
                    self.native_win32,
                )));
                rt.register_adapter(Arc::new(divekit_devices::UuRemoteDeviceAdapter::with_desktop_backend(
                    self.desktop.clone(),
                    self.mode,
                )));
                rt.sync_local_policy_from_host(divekit_devices::ControlPolicy {
                    auto_yield: self.coexistence.auto_yield,
                    deadband_px: self.coexistence.deadband_px,
                    last_actor_wins: rt
                        .arbiter()
                        .control_state(&divekit_contract::PhysicalDomainKey::Local)
                        .policy
                        .last_actor_wins,
                });
                install_shared_device_runtime_for_config(rt.clone(), Some(path.to_owned()));
                rt
            },
            self.config.clone(),
        )
        .await
        .map(Arc::new)
    }
}

fn advertise_host(server: &DaemonServer, host: &DeviceHost) {
    let doc = host.discovery().expect("open_or_attach always has a descriptor");
    use kiki_dive_runtime::daemon::DeviceOwnerMode;
    server.set_device_ipc_info(kiki_dive_runtime::daemon::DeviceIpcAdvertisedInfo {
        owner_mode: if host.runtime().is_some() { DeviceOwnerMode::Owner } else { DeviceOwnerMode::Attached },
        endpoint: doc.endpoint.clone(),
        protocol_version: doc.protocol_version,
        capabilities: doc.capabilities.clone(),
        runtime_instance_id: doc.runtime_instance.to_string(),
    });
    if let Some(rt) = host.runtime() {
        let provider = divekit_devices::DeviceIpcServer::new(
            PathBuf::from(&doc.endpoint),
            Arc::clone(rt),
            CancellationToken::new(),
        )
        .capabilities_provider();
        server.set_device_capabilities_provider(provider);
    } else {
        let static_caps = doc.capabilities.clone();
        server.set_device_capabilities_provider(Arc::new(move || static_caps.clone()));
    }
}

/// Bind and spawn BOTH the main resident IPC server and the companion `divekit-devices`
/// sub-endpoint through one coordinated lifecycle handle.
///
/// When `server.cancellation_token()` is cancelled (or the main IPC loop exits), the
/// returned task awaits `DeviceHost::dispose()` so shutdown deterministically drains
/// requests, shuts down adapters, removes this instance's discovery files, clears the
/// shared runtime slot, and releases the per-user domain lock.
pub async fn spawn_resident_ipc_servers(
    main_endpoint: PathBuf,
    server: DaemonServer,
    mounted: MountedDeviceIpc,
) -> Result<tokio::task::JoinHandle<std::io::Result<()>>, Error> {
    let main_handle = match kiki_dive_runtime::daemon::spawn_ipc_server(main_endpoint, server.clone()) {
        Ok(handle) => handle,
        Err(err) => {
            server.cancellation_token().cancel();
            mounted.shutdown().await?;
            return Err(Box::new(err));
        }
    };
    let cancel = server.cancellation_token();
    Ok(tokio::spawn(async move {
        let main_res = match main_handle.await {
            Ok(res) => res,
            Err(join_err) => Err(std::io::Error::other(format!(
                "resident main IPC task failed: {join_err}"
            ))),
        };
        cancel.cancel();
        let cleanup = mounted.shutdown().await;
        main_res.and(cleanup)
    }))
}

/// [`launch_resident_daemon`] with some of the devices replaced.
pub async fn launch_resident_daemon_with_backends(
    app: AppConfig,
    hud: HudOptions,
    config_dir: Option<PathBuf>,
    config_path: PathBuf,
    headless: bool,
    embedded: bool,
    backends: Backends,
) -> Result<DaemonServer, Error> {
    let (server, _devices) = launch_resident_daemon_with_device_runtime(
        app,
        hud,
        config_dir,
        config_path,
        headless,
        embedded,
        backends,
    )
    .await?;
    Ok(server)
}

/// Start the single writable desktop owner together with the unified
/// [`divekit_devices::DeviceRuntime`] sharing the exact same `runtime_instance`,
/// [`desktop::DesktopBackend`], `DesktopClaim`, and [`divekit_devices::UnifiedDomainArbiter`].
pub async fn launch_resident_daemon_with_device_runtime(
    app: AppConfig,
    hud: HudOptions,
    config_dir: Option<PathBuf>,
    config_path: PathBuf,
    headless: bool,
    embedded: bool,
    backends: Backends,
) -> Result<(DaemonServer, Arc<divekit_devices::DeviceRuntime>), Error> {
    let endpoint = if cfg!(windows) {
        PathBuf::from(format!(r"\\.\pipe\kikidive-{}", uuid::Uuid::new_v4()))
    } else {
        config_path.with_extension("sock")
    };
    let (server, mounted) = launch_resident_with_host(
        app,
        hud,
        config_dir,
        config_path,
        headless,
        embedded,
        backends,
        &endpoint,
    )
    .await?;
    let Some(runtime) = mounted.host().runtime().cloned() else {
        server.cancellation_token().cancel();
        mounted.shutdown().await?;
        return Err("in-process runtime requested but another process owns the devices".into());
    };
    let cancel = server.cancellation_token();
    tokio::spawn(async move {
        cancel.cancelled().await;
        if let Err(err) = mounted.shutdown().await {
            tracing::error!(%err, "in-process device shutdown");
        }
    });
    Ok((server, runtime))
}

pub async fn launch_resident_with_host(
    app: AppConfig,
    hud: HudOptions,
    config_dir: Option<PathBuf>,
    config_path: PathBuf,
    headless: bool,
    embedded: bool,
    backends: Backends,
    main_endpoint: &Path,
) -> Result<(DaemonServer, MountedDeviceIpc), Error> {
    let simulated = backends.desktop.is_some();
    let Backends {
        audio: audio_override,
        overlay: overlay_override,
        desktop: desktop_override,
        operator_runner: operator_override,
    } = backends;
    let boot_start = std::time::Instant::now();
    let root = match config_dir {
        Some(dir) => dir,
        None => default_config_dir().ok_or("Home directory unavailable")?,
    };
    let initial_power_on = !embedded;
    let (power_tx, _power_rx) = tokio::sync::watch::channel(initial_power_on);
    let (watcher_tx, watcher_rx) = tokio::sync::watch::channel(initial_power_on);
    let has_audio_override = audio_override.is_some();
    let is_native_win32 = desktop_override.is_none() && cfg!(target_os = "windows");
    let hud_for_init = hud.clone();
    let root_for_init = root.clone();
    // Create the single resident `RuntimeEventHub` up front before overlay,
    // controller, and delivery assembly so native HUD feedback works even when
    // microphone, TTS, or delivery SQLite are unavailable (63A §4.1).
    let event_hub = kiki_dive_runtime::delivery::RuntimeEventHub::default();
    let event_hub_for_init = event_hub.clone();
    let (
        app,
        claim,
        desktop,
        ledger,
        overlay_backend,
        hud_outcome,
        models,
        mut runtime,
        decision,
        effective_delivery,
        effective_audio_input,
        audio_tap,
        duplex_gate,
        audio_device,
        delivery_store_res,
        tts_pair,
        ego_runner,
        voice_runtime,
    ) = tokio::task::spawn_blocking(move || -> Result<_, Error> {
        let _ = fs_ensure_private_dir(&root_for_init);
        let t_claim = std::time::Instant::now();
        let claim = match desktop_override {
            Some(_) => None,
            None => desktop_claim_for(&app, &root_for_init)?,
        };
        let claim_ms = t_claim.elapsed().as_millis();

        let t_env = std::time::Instant::now();
        let store = EnvFileStore::for_config_dir(&root_for_init);
        let env_snapshot = store.load_snapshot()?;
        let mut app = app;
        configure_host_roles(&mut app, &env_snapshot, false)?;
        let env_and_roles_ms = t_env.elapsed().as_millis();

        #[cfg(target_os = "linux")]
        if let Some(gap_ms) = app.control.x11_repeat_key_gap_ms {
            divekit_desktop::desktop::X11Desktop::set_repeat_key_gap_ms(gap_ms);
        }
        let desktop = match desktop_override {
            Some(desktop) => desktop,
            None => desktop::platform_desktop()?,
        };
        let ledger = Arc::new(JsonlLedger::new(root_for_init.join("telemetry"))?);
        let (overlay_backend, hud_outcome) = open_daemon_overlay(
            &app,
            hud_for_init,
            headless,
            embedded,
            overlay_override,
            Some(event_hub_for_init),
        );
        #[cfg(feature = "voice-hub")]
        let voice_runtime = {
            let host_kind = if embedded {
                kiki_dive_contract::voice_hub::VoiceHostKind::Embedded
            } else {
                kiki_dive_contract::voice_hub::VoiceHostKind::External
            };
            let runtime = kiki_dive_runtime::models::voice::VoiceRuntime::new_with_power(
                root_for_init.clone(),
                &app.voice,
                host_kind,
                initial_power_on,
            );
            runtime.set_wake_required(app.control.wake_enabled);
            runtime
        };
        #[cfg(not(feature = "voice-hub"))]
        let voice_runtime = ();
        let t_bind = std::time::Instant::now();
        #[cfg(feature = "voice-hub")]
        let (models, runtime, decision) =
            bind_runtime(&app, &env_snapshot, Arc::clone(&ledger), Some(&voice_runtime))?;
        #[cfg(not(feature = "voice-hub"))]
        let (models, runtime, decision) = bind_runtime(&app, &env_snapshot, Arc::clone(&ledger))?;
        let bind_ms = t_bind.elapsed().as_millis();

        let mut effective_delivery = app
            .resolve_delivery(None, None, false)
            .map(|r| r.effective)
            .unwrap_or_default();
        let effective_audio_input = app
            .resolve_audio_input(None, None, false)
            .map(|r| r.effective)
            .unwrap_or_default();
        let audio_tap = audio::AudioTap::new();
        // Single shared duplex gate wired into ControlRuntime, UserMessageDeliveryService,
        // and in-process SkyDive uplinks.
        let duplex_gate = audio::AudioDuplexGate::new();
        duplex_gate.apply_config(&effective_audio_input, false);
        if initial_power_on {
            #[cfg(feature = "voice-hub")]
            duplex_gate.set_mic_route_speech_text(
                voice_runtime.is_speech_text_routed(kiki_dive_contract::voice_hub::VoiceScope::All),
            );
            duplex_gate.set_authorizations(
                true,
                effective_audio_input.mic_mode != kiki_dive_contract::MicMode::Off
                    || models.capabilities.speech_input,
                effective_audio_input.system_audio,
            );
        } else {
            duplex_gate.set_authorizations(false, false, false);
        }
        let needs_audio_device = models.capabilities.speech_input
            || models.capabilities.brain_audio_output
            || effective_delivery.tts.backend != kiki_dive_contract::TtsBackendKind::Disabled
            || effective_audio_input.mic_mode != kiki_dive_contract::MicMode::Off;
        let t_audio = std::time::Instant::now();
        let audio_device = if let Some(device) = audio_override {
            Some(device)
        } else if needs_audio_device {
            match audio::platform_audio_with_tap(Some(Arc::clone(&audio_tap))) {
                Ok(device) => {
                    let explicit_out = effective_delivery.tts.output_device.trim();
                    if !explicit_out.is_empty() && explicit_out != "default" {
                        if let Err(err) = device.set_output_device(Some(explicit_out.to_owned())) {
                            tracing::warn!(
                                output_device = explicit_out,
                                "Configured TTS output device unavailable; degrading delivery to text_only: {err}"
                            );
                            effective_delivery.mode = kiki_dive_contract::DeliveryMode::TextOnly;
                            effective_delivery.mode_downgrade_reason =
                                Some("output_device_unavailable".to_owned());
                        }
                    }
                    let explicit_in = effective_audio_input.mic_device.trim();
                    if !explicit_in.is_empty() && explicit_in != "default" {
                        if let Err(err) = device.set_input_device(Some(explicit_in.to_owned())) {
                            tracing::warn!(
                                input_device = explicit_in,
                                "Configured input audio device unavailable; capture stays locked until reselected: {err}"
                            );
                        }
                    }
                    Some(device)
                }
                Err(error) => {
                    tracing::warn!("Daemon audio unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        let audio_ms = t_audio.elapsed().as_millis();

        let t_delivery = std::time::Instant::now();
        let delivery_run_dir = root_for_init.join("run");
        let _ = fs_ensure_private_dir(&delivery_run_dir);
        let delivery_db_path = delivery_run_dir.join("delivery.sqlite3");
        let delivery_store_res = kiki_dive_runtime::delivery::DeliveryStore::open(&delivery_db_path);
        let tts_pair = if delivery_store_res.is_ok() {
            #[cfg(feature = "voice-hub")]
            let pair = kiki_dive_runtime::models::tts::build_tts_backend_with_voice_runtime(
                &app,
                &store,
                &effective_delivery,
                Some(&voice_runtime),
                kiki_dive_contract::voice_hub::VoiceScope::All,
            );
            #[cfg(not(feature = "voice-hub"))]
            let pair = kiki_dive_runtime::models::tts::build_tts_backend(&app, &store, &effective_delivery);
            Some(pair)
        } else {
            None
        };
        let delivery_open_ms = t_delivery.elapsed().as_millis();
        let ego_runner = cua_browser::EgoRunner::discover();
        tracing::info!(
            claim_ms,
            env_and_roles_ms,
            bind_ms,
            audio_ms,
            delivery_open_ms,
            "resident_daemon_blocking_init_done"
        );
        Ok((
            app,
            claim,
            desktop,
            ledger,
            overlay_backend,
            hud_outcome,
            models,
            runtime,
            decision,
            effective_delivery,
            effective_audio_input,
            audio_tap,
            duplex_gate,
            audio_device,
            delivery_store_res,
            tts_pair,
            ego_runner,
            voice_runtime,
        ))
    })
    .await
    .map_err(|err| format!("resident daemon init task panicked: {err}"))??;

    let recording_controller = recording::RecordingController::new(
        app.recording.clone(),
        app.control.monitor_id.clone(),
        Some(Arc::clone(&audio_tap)),
    );
    let delivery_meter = runtime.session_meter.clone();
    let delivery_budget = runtime
        .session_meter
        .as_ref()
        .map(|meter| meter.budget_guard());
    let build_watcher = {
        let meter = runtime.session_meter.clone();
        let decider = Arc::clone(&models.decider);
        let desktop = Arc::clone(&desktop);
        let overlay = Arc::clone(&overlay_backend);
        move |app: &AppConfig| -> Result<Option<Watcher>, String> {
            let Some(meter) = meter.clone().filter(|_| app.watch.enabled) else {
                return Ok(None);
            };
            Ok(Some(
                Watcher::new(
                    app,
                    decision.clone(),
                    meter,
                    Arc::clone(&decider),
                    Arc::clone(&desktop),
                    Arc::clone(&overlay),
                )
                .with_power_gate(watcher_rx.clone()),
            ))
        }
    };
    let watcher = build_watcher(&app)?;
    runtime.duplex_gate = Some(Arc::clone(&duplex_gate));
    runtime.event_hub = Some(event_hub.clone());
    #[cfg(feature = "voice-hub")]
    {
        runtime.voice_runtime = Some(Arc::clone(&voice_runtime));
    }
    let mut control_config = control::ControlConfig::from(&app);
    control_config.start_powered_on = initial_power_on;
    let control_handle = ControlHandle::start_with_runtime(
        control_config,
        Arc::clone(&desktop),
        Arc::clone(&overlay_backend),
        audio_device.clone(),
        models.clone(),
        runtime,
    )
    .await?;
    let device_config_path = config_path.clone();
    let mut server = DaemonServer::new_with_options(
        control_handle,
        overlay_backend,
        config_path,
        &app,
        ledger,
        Some(&hud),
        should_mount_legacy_tray(headless, embedded).then(kiki_dive_runtime::tray::platform_tray),
        claim,
        Some(Arc::clone(&desktop)),
    )?
    .with_power_channel(power_tx)
    .with_watcher_power_channel(watcher_tx);

    let discovery_path = crate::device_runtime_file::resolve_device_runtime_file_path(&device_config_path);
    let factory = ResidentDeviceFactory {
        config: DeviceHostConfig {
            runtime_instance: server.instance().nonce,
            lock_base_path: crate::device_runtime_file::resolve_device_host_lock_base_override()
                .or_else(|| simulated.then(|| discovery_path.with_file_name("device-host"))),
            discovery_path: Some(discovery_path),
            config_path: Some(device_config_path.clone()),
            ipc_endpoint: Some(
                divekit_devices::device_endpoint_for_main(main_endpoint)
                    .to_string_lossy()
                    .into_owned(),
            ),
            on_owner_dispose: Some(Arc::new(clear_shared_device_runtime_if_instance)),
            ..Default::default()
        },
        desktop: desktop.clone(),
        mode: app.control.execution_mode,
        native_win32: is_native_win32,
        simulated,
        coexistence: app.control.coexistence.clone(),
    };
    let host = factory.open(None).await?;
    advertise_host(&server, &host);
    let core = host.runtime().map(|rt| rt.arbiter().as_contract()).unwrap_or_default();
    server = server.with_domain_arbiter(core.clone());
    if let Some(rt) = host.runtime() {
        wire_owner(&server, rt, &device_config_path, simulated).await;
    }
    let (host_tx, current) = tokio::sync::watch::channel(host.clone());
    if let Some(client) = host.ipc_client() {
        // Start E1 with the existing owner's latch, not an empty local view.
        match client.snapshot(Default::default()).await {
            Ok(snapshot) => project_controls(&core, &snapshot),
            Err(err) => {
                server.cancellation_token().cancel();
                dispose_host(&host).await?;
                return Err(Box::new(err));
            }
        }
        let owner = current.clone();
        server.set_on_host_resume(Arc::new(move || {
            let host = owner.borrow().clone();
            if let Some(client) = host.ipc_client().cloned() {
                tokio::spawn(async move {
                    if let Err(err) = release_attached_local_lock(&client).await {
                        tracing::error!(%err, "attached host local release failed");
                    }
                });
            }
        }));
    }
    wire_hotkeys(&server, current.clone()).await;
    server = server.with_recording(recording_controller);
    server = server.with_operator(operator_override.unwrap_or_else(|| {
        let runner = crate::operator::FormBOperatorRunner::new();
        Arc::new(match host.runtime() {
            Some(rt) => runner.with_device_runtime(rt.clone()),
            None => runner,
        })
    }));
    #[cfg(not(feature = "voice-hub"))]
    let _ = voice_runtime;
    #[cfg(feature = "voice-hub")]
    {
        let idle_rt = Arc::clone(&voice_runtime);
        let idle_cancel = server.cancellation_token();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = idle_cancel.cancelled() => {
                        idle_rt.set_power_state(false, u64::MAX);
                        break;
                    }
                    _ = interval.tick() => {
                        let _ = idle_rt.sweep_idle_unloads(std::time::Instant::now());
                    }
                }
            }
        });
        server = server.with_voice_runtime(voice_runtime);
    }
    if let Some(watcher) = watcher {
        server = server.with_watcher(watcher);
    }
    server = server.with_watcher_factory(build_watcher);
    if let Some(outcome) = hud_outcome {
        server = server.with_hud_outcome(outcome);
    }
    if let Some(audio_device) = audio_device.clone() {
        server = server.with_voice_device(audio_device);
    }
    match (delivery_store_res, tts_pair) {
        (Ok(delivery_store), Some((synthesizer, tts_req))) => {
            let delivery = kiki_dive_runtime::delivery::UserMessageDeliveryService::new(
                delivery_store,
                event_hub,
                audio_device,
                duplex_gate,
                Some(synthesizer),
                None,
                effective_delivery,
                tts_req,
            );
            if !has_audio_override {
                let lazy_tap = Arc::clone(&audio_tap);
                delivery.set_audio_factory(Arc::new(move || {
                    audio::platform_audio_with_tap(Some(Arc::clone(&lazy_tap)))
                        .map_err(|err| err.to_string())
                }));
            }
            if delivery_meter.is_some() {
                delivery.bind_session_meter(delivery_meter);
            } else {
                delivery.bind_session_budget(delivery_budget);
            }
            delivery.set_duplex_timings(
                effective_audio_input.duplex.gate_timeout_ms,
                effective_audio_input.duplex.echo_tail_ms,
            );
            if let Err(err) = delivery.recover_after_restart().await {
                tracing::warn!("Delivery restart recovery warning: {err}");
            }
            let tick_service = Arc::clone(&delivery);
            let tick_cancel = server.cancellation_token();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(25));
                loop {
                    tokio::select! {
                        biased;
                        _ = tick_cancel.cancelled() => break,
                        _ = interval.tick() => {
                            tick_service.tick().await;
                        }
                    }
                }
            });
            server = server.with_delivery(delivery);
        }
        (Err(error), _) => {
            tracing::warn!("Form B delivery store unavailable: {error}");
        }
        (Ok(_), None) => {}
    }
    if let Some(ego) = ego_runner {
        server = mount_browser(server, ego);
    } else {
        tracing::info!("ego-browser CLI not found; ego_v1 stays off until it is installed");
        tokio::spawn(mount_browser_when_found(
            server.clone(),
            BROWSER_LOOKUP_INTERVAL,
            cua_browser::EgoRunner::discover,
        ));
    }
    // Install non-blocking domain revocation hook AFTER all `.with_*` builder
    // methods finish (so `Arc::get_mut` above sees unique ownership).
    server.install_domain_revocation_hook();
    server.set_host_identity(default_host_identity(if embedded {
        "desktop_gui"
    } else {
        "cli_daemon"
    }));
    tracing::info!(
        elapsed_ms = boot_start.elapsed().as_millis(),
        embedded,
        runtime_instance = %host.runtime_instance(),
        "resident_daemon_launch_ready"
    );
    let supervisor = host
        .ipc_client()
        .map(|_| tokio::spawn(follow_device_owner(server.clone(), factory, core, host_tx)));
    Ok((server, MountedDeviceIpc { current, supervisor }))
}

pub fn local_manual_lock(snapshot: &divekit_devices::SnapshotResponse) -> bool {
    snapshot.records.iter().any(|rec| {
        rec.key == "local:primary"
            && rec.control.holder == divekit_devices::ControlHolder::Human
            && rec.control.kind == ControlKind::ManualLock
    })
}

// The standalone owner has no desktop writer. Project its controls into E1's
// admission checks; device writes themselves always go through the live owner.
fn project_controls(core: &divekit_contract::UnifiedDomainArbiter, snapshot: &divekit_devices::SnapshotResponse) {
    use divekit_contract::{DomainArbiter, PhysicalDomainKey::Local};
    if snapshot.emergency_latched && !core.is_emergency_latched() {
        core.engage_emergency_stop("device_owner".into());
    } else if !snapshot.emergency_latched && core.is_emergency_latched() {
        core.restore_emergency_state(false, snapshot.emergency_epoch, None);
    }
    let locked = core.control_state(&Local).kind == ControlKind::ManualLock;
    match (locked, local_manual_lock(snapshot)) {
        (false, true) => {
            if let Err(err) = core.engage_takeover(
                &[Local],
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "device_owner",
                None,
            ) {
                tracing::error!(%err, "E1 takeover sync failed");
            }
        }
        (true, false) => {
            if let Err(err) = core.release_takeover(&[Local], ActorOrigin::Human, None) {
                tracing::error!(%err, "E1 release sync failed");
            }
        }
        _ => {}
    }
}

async fn follow_device_owner(
    server: DaemonServer,
    factory: ResidentDeviceFactory,
    core: Arc<divekit_contract::UnifiedDomainArbiter>,
    current: tokio::sync::watch::Sender<Arc<DeviceHost>>,
) -> io::Result<()> {
    let cancel = server.cancellation_token();
    let mut host = current.borrow().clone();
    let mut cleanup = Ok(());
    while let Some(client) = host.ipc_client() {
        let follow = async {
            let scope = CatalogScope::default();
            let snapshot = client.snapshot(scope.clone()).await?;
            project_controls(&core, &snapshot);
            let mut events = client.watch(snapshot.rev, scope.clone()).await?;
            while let Some(ev) = events.recv().await {
                match ev {
                    divekit_devices::WatchEvent::Upsert { record, .. } if record.key != "local:primary" => continue,
                    divekit_devices::WatchEvent::Selection { .. } => continue,
                    _ => project_controls(&core, &client.snapshot(scope.clone()).await?),
                }
            }
            Ok::<_, divekit_devices::DeviceError>(())
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            res = follow => if let Err(err) = res { tracing::warn!(%err, "device owner disconnected"); }
        }
        cleanup = cleanup.and(dispose_host(&host).await);
        // EOF precedes adapter teardown and release of the owner's physical lock.
        // Retry only during this handover, never replay an input request.
        let mut retry = std::time::Duration::from_millis(1);
        loop {
            if cancel.is_cancelled() {
                return cleanup;
            }
            match factory.open(Some(&core)).await {
                Ok(next) => {
                    host = next;
                    if let Some(rt) = host.runtime() {
                        wire_owner(
                            &server,
                            rt,
                            factory.config.config_path.as_deref().unwrap(),
                            factory.simulated,
                        )
                        .await;
                    }
                    advertise_host(&server, &host);
                    current.send_replace(host.clone());
                    break;
                }
                Err(err) => tracing::warn!(%err, "device owner handover pending"),
            }
            tokio::select! {
                () = cancel.cancelled() => return cleanup,
                () = tokio::time::sleep(retry) => {}
            }
            retry = (retry * 2).min(factory.config.attach_timeout);
        }
    }
    cleanup
}

async fn release_attached_local_lock(client: &divekit_devices::DeviceIpcClient) -> Result<(), divekit_devices::DeviceError> {
    let snapshot = client.snapshot(Default::default()).await?;
    if let Some(record) = snapshot.records.iter().find(|r| r.key == "local:primary" && r.control.holder == divekit_devices::ControlHolder::Human) {
        let receipt = client.release_takeover(
            "local:primary", ActorOrigin::Human, record.control.owner_id.clone(), Some("host_resume_unlock".into()),
        ).await?;
        if !receipt.cleanup_unconfirmed.is_empty() {
            tracing::error!(errors=?receipt.cleanup_unconfirmed, "attached host local cleanup unconfirmed");
        }
    }
    Ok(())
}

async fn toggle_host_takeover(
    host: &DeviceHost,
) -> Result<divekit_devices::ControlTransitionReceipt, divekit_devices::DeviceError> {
    if let Some(rt) = host.runtime() {
        return toggle_local_takeover_hotkey(rt).await;
    }
    let client = host.ipc_client().expect("attached host");
    let snapshot = client.snapshot(CatalogScope::default()).await?;
    if local_manual_lock(&snapshot) {
        client
            .release_takeover(
                "local:primary",
                ActorOrigin::Human,
                None,
                Some("hotkey_takeover_release".into()),
            )
            .await
    } else {
        client
            .takeover(
                "local:primary",
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human_hotkey",
                Some("hotkey_takeover".into()),
            )
            .await
    }
}

fn dispatch_host_estop(host: Arc<DeviceHost>) -> tokio::task::JoinHandle<()> {
    let local = host.runtime().map(dispatch_physical_estop_hotkey);
    tokio::spawn(async move {
        let receipt = match local {
            Some(task) => task.await.map_err(io::Error::other),
            None => host
                .ipc_client()
                .expect("attached host")
                .emergency_stop("hotkey_emergency_stop")
                .await
                .map_err(io::Error::other),
        };
        match receipt {
            Err(err) => tracing::error!(%err, "device emergency stop unconfirmed"),
            Ok(r) if !r.cleanup_unconfirmed.is_empty() => {
                tracing::error!(errors=?r.cleanup_unconfirmed, "emergency cleanup unconfirmed")
            }
            Ok(_) => {}
        }
    })
}

async fn wire_hotkeys(server: &DaemonServer, current: tokio::sync::watch::Receiver<Arc<DeviceHost>>) {
    {
        // F03/H3/H4: ONLY real physical emergency-stop hotkey events (`GlobalHotkeyEvent::Estop`)
        // trigger `emergency_stop`. `GlobalHotkeyEvent::Takeover` (`Alt+T`) is the single
        // authoritative symmetric toggle (`ManualLock` <-> `Free`). Slow device cleanup I/O is
        // detached from the hotkey consumer loop so an in-flight takeover cleanup can never block
        // a subsequent physical emergency stop.
        if let Ok(mut hotkey_rx) = server.control().hotkey_events().await {
            let rt_for_hotkey = current.clone();
            let cancel_for_hotkey = server.cancellation_token();
            let (takeover_tx, mut takeover_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            {
                let rt_for_takeover = current.clone();
                let cancel_for_takeover = server.cancellation_token();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel_for_takeover.cancelled() => break,
                            Some(()) = takeover_rx.recv() => {
                                let host = rt_for_takeover.borrow().clone();
                                if let Err(err) = toggle_host_takeover(&host).await {
                                    tracing::error!(%err, "hotkey takeover failed");
                                }
                            }
                            else => break,
                        }
                    }
                });
            }
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel_for_hotkey.cancelled() => break,
                        ev = hotkey_rx.recv() => match ev {
                            Ok(kiki_dive_runtime::control::GlobalHotkeyEvent::Estop) => {
                                dispatch_host_estop(rt_for_hotkey.borrow().clone());
                            }
                            Ok(kiki_dive_runtime::control::GlobalHotkeyEvent::Takeover) => {
                                let _ = takeover_tx.send(());
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            });
        }
    }
}

async fn wire_owner(
    server: &DaemonServer,
    device_runtime: &Arc<DeviceRuntime>,
    device_config_path: &Path,
    simulated: bool,
) {
    const HOST_SESSION_PAUSED_OWNER: &str = "host_session_paused";
    // Discover the local display before advertising E1 readiness. External
    // discovery runs separately and is never started for simulated desktops.
    if let Err(err) = device_runtime
        .refresh_adapter("local-desktop", CancellationToken::new())
        .await
    {
        tracing::warn!(%err, "local-desktop startup refresh failed");
    }
    if !simulated {
        let bg_runtime = Arc::clone(device_runtime);
        let bg_cancel = server.cancellation_token();
        tokio::spawn(async move {
            let _ = bg_runtime.refresh_all(bg_cancel).await;
        });
    }

    // Bidirectional synchronization between Core control surface and DeviceRuntime (F01/F03/F09).
    // Suppress only reentrant control.stop() echoes, not another physical press.
    let estop_control_stop_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let rt_for_cfg = Arc::clone(device_runtime);
        let cfg_path_for_reload = device_config_path.to_owned();
        let store_for_reload = device_runtime.store();
        server.set_on_config_applied(Arc::new(move |cfg| {
            let current_law = rt_for_cfg
                .arbiter()
                .control_state(&divekit_contract::PhysicalDomainKey::Local)
                .policy
                .last_actor_wins;
            rt_for_cfg.sync_local_policy_from_host(divekit_devices::ControlPolicy {
                auto_yield: cfg.control.coexistence.auto_yield,
                deadband_px: cfg.control.coexistence.deadband_px,
                last_actor_wins: current_law,
            });
            rt_for_cfg.set_local_execution_mode(cfg.control.execution_mode);
            if let Err(err) = rt_for_cfg.reload_saved_devices_from_store() {
                tracing::warn!(%err, "failed to reload saved devices on config apply");
            }
            // A03: Re-parse real user config & saved device preferences from disk/store and
            // hot-apply onto live VisionGuard + AndroidInputRouter (never replay stale in-memory state).
            let parsed_android_cfg = load_android_adapter_config(&cfg_path_for_reload, store_for_reload.as_ref());
            rt_for_cfg.update_android_config(parsed_android_cfg);
        }));
    }
    {
        let rt_for_coex = Arc::clone(device_runtime);
        server.set_on_coexistence_changed(Arc::new(move |policy| {
            let current_law = rt_for_coex
                .arbiter()
                .control_state(&divekit_contract::PhysicalDomainKey::Local)
                .policy
                .last_actor_wins;
            rt_for_coex.sync_local_policy_from_host(divekit_devices::ControlPolicy {
                auto_yield: policy.auto_yield,
                deadband_px: policy.deadband_px,
                last_actor_wins: current_law,
            });
        }));
    }
    {
        let rt_for_state = Arc::clone(device_runtime);
        server.set_on_host_session_state(Arc::new(move |state| match state {
            divekit_contract::SessionState::Paused => {
                // Synchronously stamp host-owned soft pause so callers observe it
                // immediately, then flush held local inputs asynchronously.
                rt_for_state.engage_host_soft_pause_sync(
                    "local:primary",
                    HOST_SESSION_PAUSED_OWNER,
                    Some("host_paused".to_owned()),
                );
                let rt = Arc::clone(&rt_for_state);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        rt.release_local_inputs().await;
                    });
                }
            }
            divekit_contract::SessionState::Ready
            | divekit_contract::SessionState::Listening
            | divekit_contract::SessionState::Running => {
                // Symmetrically clear ONLY the host-session soft pause; never touch
                // an explicit Human ManualLock or another owner's lock.
                rt_for_state.release_host_soft_pause_sync(
                    "local:primary",
                    HOST_SESSION_PAUSED_OWNER,
                    Some("host_resumed".to_owned()),
                );
            }
            _ => {}
        }));
    }
    {
        let rt_for_resume = Arc::clone(device_runtime);
        server.set_on_host_resume(Arc::new(move || {
            rt_for_resume.release_host_soft_pause_sync(
                "local:primary",
                HOST_SESSION_PAUSED_OWNER,
                Some("host_resumed".to_owned()),
            );
            // Explicit desktop Resume also clears a local Human ManualLock/Soft lock
            // synchronously on the arbiter (distinct from automatic internal SessionState
            // transitions which only touch `HOST_SESSION_PAUSED_OWNER`).
            let local_cs = rt_for_resume
                .arbiter()
                .control_state(&divekit_contract::PhysicalDomainKey::Local);
            if local_cs.holder == divekit_contract::ControlHolder::Human {
                let _ = rt_for_resume.arbiter().release_takeover(
                    &[divekit_contract::PhysicalDomainKey::Local],
                    divekit_devices::ActorOrigin::Human,
                    Some("host_resume_unlock".to_owned()),
                );
                let rt = Arc::clone(&rt_for_resume);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = rt
                            .release_takeover(
                                "local:primary",
                                divekit_devices::ActorOrigin::Human,
                                Some("host_resume_unlock".to_owned()),
                            )
                            .await;
                    });
                }
            }
        }));
    }
    {
        // Routine Core `Stop` or daemon `Shutdown` cancels in-flight local device
        // writes and releases held keys WITHOUT latching persistent emergency stop.
        // When the synchronous stop originated from `GlobalHotkeyEvent::Estop` or our
        // own `on_emergency_stop -> control.stop()` echo, skip the duplicate local revocation.
        let rt_for_stop = Arc::clone(device_runtime);
        let in_flight_for_stop = Arc::clone(&estop_control_stop_in_flight);
        let stop_hub = server.control().browser_stop_hub();
        let stop_hub_for_cb = Arc::downgrade(&stop_hub);
        stop_hub.register_stop_listener(Arc::new(move |_epoch, latched| {
            if !latched {
                return;
            }
            if stop_hub_for_cb.upgrade().is_some_and(|hub| hub.is_estop_in_progress())
                || in_flight_for_stop.load(std::sync::atomic::Ordering::Acquire) > 0
            {
                return;
            }
            let rt = Arc::clone(&rt_for_stop);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    rt.revoke_local_without_estop("host_stop_or_shutdown").await;
                });
            }
        }));
    }
    {
        // F01: Zero-polling lazy dead-holder reclamation hook for exited TTL-less
        // Core lease peers when divekit-devices encounters a `core:*` conflict.
        let control_for_reclaim = server.control().clone();
        device_runtime.set_on_reclaim_stale_holders(Arc::new(move || {
            let control = control_for_reclaim.clone();
            Box::pin(async move {
                let _ = control.status().await;
            })
        }));
    }
    {
        let control_for_policy = server.control().clone();
        device_runtime.set_on_local_policy_changed(Arc::new(move |policy| {
            let control = control_for_policy.clone();
            Box::pin(async move {
                let current = control.coexistence_policy().await.unwrap_or_default();
                let updated = kiki_dive_runtime::control::CoexistencePolicy {
                    operation_mode: current.operation_mode,
                    auto_yield: policy.auto_yield,
                    deadband_px: policy.deadband_px,
                };
                if let Err(err) = control.set_coexistence_policy(updated).await {
                    tracing::warn!(%err, "failed to sync device policy back to CoreControlHandle");
                }
            })
        }));
    }
    {
        let control_for_estop = server.control().clone();
        let in_flight_for_estop = Arc::clone(&estop_control_stop_in_flight);
        device_runtime.set_on_emergency_stop(Arc::new(move |_reason| {
            in_flight_for_estop.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let control = control_for_estop.clone();
            let counter = Arc::clone(&in_flight_for_estop);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = control.stop().await;
                    counter.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                });
            } else {
                in_flight_for_estop.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }));
    }
}

/// Synchronously revokes all write grants and latches emergency stop immediately on the
/// caller's thread, then detaches the slow concurrent adapter key-release flush onto a
/// background task so a second physical E-stop press during a slow flush window is never
/// blocked or dropped (H3).
pub fn dispatch_physical_estop_hotkey(
    rt: &Arc<divekit_devices::DeviceRuntime>,
) -> tokio::task::JoinHandle<divekit_devices::ControlTransitionReceipt> {
    use futures::FutureExt;
    let rt = Arc::clone(rt);
    // emergency_stop revokes synchronously before its first await. Poll once here,
    // then move that same future (not another engage) to the cleanup task.
    let mut stop = Box::pin(async move { rt.emergency_stop("hotkey_emergency_stop").await });
    match stop.as_mut().now_or_never() {
        Some(done) => tokio::spawn(std::future::ready(done)),
        None => tokio::spawn(stop),
    }
}

/// Authoritative symmetric `Alt+T` toggle for `local:primary`: if the local domain
/// currently holds an explicit Human `ManualLock`, release it; otherwise engage `ManualLock`.
pub async fn toggle_local_takeover_hotkey(
    rt: &divekit_devices::DeviceRuntime,
) -> Result<divekit_devices::ControlTransitionReceipt, divekit_devices::DeviceError> {
    let cs = rt
        .arbiter()
        .control_state(&divekit_contract::PhysicalDomainKey::Local);
    if cs.holder == divekit_contract::ControlHolder::Human
        && cs.kind == divekit_devices::ControlKind::ManualLock
    {
        rt.release_takeover(
            "local:primary",
            divekit_devices::ActorOrigin::Human,
            Some("hotkey_takeover_release".to_owned()),
        )
        .await
    } else {
        rt.takeover(
            "local:primary",
            divekit_devices::ActorOrigin::Human,
            divekit_devices::ControlKind::ManualLock,
            "human_hotkey",
            Some("hotkey_takeover".to_owned()),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) mod startup_tests {
    use super::*;

    pub(crate) async fn isolated_devices(dir: &Path, pipe: &Path) -> (DaemonServer, MountedDeviceIpc) {
        let server = idle_server(dir).await;
        let host = DeviceHost::open_or_attach(
            |_, _| DeviceRuntime::new_in_memory(),
            DeviceHostConfig {
                config_path: Some(dir.join("deskdive.toml")),
                lock_base_path: Some(dir.join("run/device-host")),
                ipc_endpoint: Some(divekit_devices::device_endpoint_for_main(pipe).to_string_lossy().into_owned()),
                ..Default::default()
            },
        ).await.unwrap();
        advertise_host(&server, &host);
        let server = server.with_domain_arbiter(host.runtime().unwrap().arbiter().as_contract());
        let (_, current) = tokio::sync::watch::channel(Arc::new(host));
        (server, MountedDeviceIpc { current, supervisor: None })
    }

    #[test]
    fn an_overlay_that_cannot_open_leaves_a_reason() {
        let (overlay, outcome) = overlay_or_reason(Err(overlay::OverlayError::Unavailable(
            "no display".into(),
        )));
        assert!(!overlay.is_visible_surface());
        assert!(outcome.unwrap_err().contains("no display"));

        let (_, wanted) = open_daemon_overlay(
            &AppConfig::default(),
            HudOptions::default(),
            true,
            false,
            None,
            None,
        );
        assert_eq!(wanted, None, "headless never asked for on-screen feedback");
    }

    async fn idle_server(dir: &Path) -> DaemonServer {
        let app = AppConfig::default();
        let models =
            kiki_dive_runtime::models::routing::build_models_for_app(&app, &EnvFileStore::new(dir)).unwrap();
        let desktop: Arc<dyn desktop::DesktopBackend> =
            Arc::new(desktop::FakeDesktop::with_monitors(vec![desktop::MonitorInfo {
                id: "primary".into(),
                bounds: desktop::Rect { x: 0, y: 0, width: 64, height: 64 },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
            .unwrap());
        let overlay: Arc<dyn Overlay> = Arc::new(overlay::NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            control::ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .unwrap();
        DaemonServer::new_with_options(
            control,
            overlay,
            dir.join("deskdive.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.to_path_buf()).unwrap()),
            None,
            None,
            None,
            Some(desktop),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_browser_installed_later_is_mounted_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let server = idle_server(dir.path()).await;
        assert!(!server.capabilities().ego_v1);
        let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let find = {
            let lookups = Arc::clone(&lookups);
            move || {
                (lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0)
                    .then(|| cua_browser::EgoRunner::new("ego-browser".into()))
            }
        };
        mount_browser_when_found(server.clone(), std::time::Duration::from_millis(1), find).await;
        assert!(server.capabilities().ego_v1);
        assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.cancellation_token().cancel();
    }

    #[tokio::test]
    async fn the_service_tells_clients_why_nothing_is_drawn() {
        use kiki_dive_runtime::daemon::{IpcRequest, IpcResponse};
        let dir = tempfile::tempdir().unwrap();
        let server = idle_server(dir.path())
            .await
            .with_hud_outcome(Err("no display".into()));
        assert_eq!(
            server.request(IpcRequest::GetHudStatus).await,
            IpcResponse::HudStatus {
                available: false,
                reason: Some("no display".into()),
            }
        );
        server.cancellation_token().cancel();
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use divekit_contract::{CursorSemantic, MouseButton, NormPoint, OverlaySessionState, PointerButtonPhase};
    use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload};
    use kiki_dive_runtime::overlay::CaptureStrategy;

    #[test]
    fn daemon_overlay_mode_selects_unified_feedback_only_and_headless_stays_noop() {
        assert_eq!(
            select_daemon_overlay_mode(true, true),
            DaemonOverlayMode::HeadlessNoop
        );
        assert_eq!(
            select_daemon_overlay_mode(true, false),
            DaemonOverlayMode::HeadlessNoop
        );
        assert_eq!(
            select_daemon_overlay_mode(false, true),
            DaemonOverlayMode::FeedbackOnly
        );
        assert_eq!(
            select_daemon_overlay_mode(false, false),
            DaemonOverlayMode::FeedbackOnly
        );
        assert!(!should_mount_legacy_tray(false, false));
        assert!(!should_mount_legacy_tray(false, true));
        assert!(!should_mount_legacy_tray(true, false));
        assert!(!should_mount_legacy_tray(true, true));

        // Headless mode creates zero Win32 windows and returns NoopOverlay.
        let app = AppConfig::default();
        let hub = kiki_dive_runtime::delivery::RuntimeEventHub::default();
        let headless_overlay = build_daemon_overlay_with_hub(
            &app,
            HudOptions::default(),
            None,
            true,
            true,
            None,
            Some(hub),
        )
        .expect("headless overlay");
        assert!(headless_overlay.hud_diagnostics().is_none());

        // Explicit overlay_override always short-circuits without spawning Win32 windows.
        let custom: Arc<dyn Overlay> = Arc::new(overlay::NoopOverlay::new());
        let overridden = build_daemon_overlay_with_hub(
            &app,
            HudOptions::default(),
            None,
            false,
            true,
            Some(Arc::clone(&custom)),
            None,
        )
        .expect("override overlay");
        assert!(overridden.hud_diagnostics().is_none());
    }

    #[test]
    #[ignore = "live desktop gui e2e"]
    fn embedded_daemon_mounts_live_native_hud_not_noop_while_headless_stays_noop() {
        let app = AppConfig::default();

        // Headless mode MUST stay NoopOverlay (negative control).
        let headless_overlay = build_daemon_overlay(
            &app,
            HudOptions::default(),
            None,
            true,
            true,
            None,
        )
        .expect("headless overlay");
        assert!(headless_overlay.hud_diagnostics().is_none());

        // Embedded desktop daemon (embedded=true, headless=false) MUST mount unified NativeOverlay!
        let embedded_overlay = build_daemon_overlay(
            &app,
            HudOptions::default(),
            None,
            false,
            true,
            None,
        )
        .expect("embedded native HUD overlay");
        let diag = embedded_overlay
            .hud_diagnostics()
            .expect("embedded NativeOverlay must expose capture diagnostics");
        assert_eq!(
            diag.1,
            CaptureStrategy::Native,
            "embedded NativeOverlay must verify WDA_EXCLUDEFROMCAPTURE readback"
        );
        assert!(
            embedded_overlay.hud_window_bounds().is_none(),
            "feedback_only embedded overlay must not allocate a pill/panel window"
        );

        // Symmetric positive: push real BYOK pointer/click/key events straight into the mounted overlay.
        embedded_overlay.runtime_event(RuntimeEvent {
            seq: 1,
            ts_ms: 100,
            session_id: "embedded-test".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::SessionState {
                state: OverlaySessionState::Working,
                reason: None,
            },
        });
        embedded_overlay.runtime_event(RuntimeEvent {
            seq: 2,
            ts_ms: 110,
            session_id: "embedded-test".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::PointerMove {
                point: NormPoint { x: 0.45, y: 0.48 },
                vx: 300.0,
                vy: 120.0,
                semantic: CursorSemantic::Pointer,
            },
        });
        embedded_overlay.runtime_event(RuntimeEvent {
            seq: 3,
            ts_ms: 120,
            session_id: "embedded-test".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::PointerButton {
                point: NormPoint { x: 0.45, y: 0.48 },
                button: MouseButton::Left,
                phase: PointerButtonPhase::Click,
                count: 1,
            },
        });
        embedded_overlay.runtime_event(RuntimeEvent {
            seq: 4,
            ts_ms: 130,
            session_id: "embedded-test".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::Hotkey {
                chord: vec!["Ctrl".into(), "N".into()],
                repeat: 1,
                anchor_norm: None,
                hold_ms: None,
                app_name: None,
            },
        });

        // Deterministic teardown on drop.
        drop(embedded_overlay);
    }
}

#[cfg(test)]
mod host_role_tests {
    use super::*;

    #[test]
    fn a_missing_key_never_starts_asking_before_each_step() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EnvFileStore::for_config_dir(dir.path());
        let mut app = AppConfig::from_toml_str(
            "version = 1\n[routing]\ndecide = 'judge'\n[providers.judge]\nkind = 'openai'\nmodel = 'gpt-4o-mini'\napi_key_env = 'RUSTCUA_ABSENT_DECIDE_KEY'\n",
        )
        .expect("config");
        configure_host_roles(&mut app, &store, false).expect("roles");
        assert_eq!(app.routing.decide.provider(), "local");
        assert_eq!(app.control.execution_mode, ExecutionMode::Standard);
    }

    #[test]
    fn r2_a03_android_config_save_reload_updates_live_runtime_and_persists_across_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            "version = 1\n[android]\nhumanize_profile = \"balanced\"\ntouch_transport = \"auto\"\nclipboard_restore = \"if_unchanged\"\n",
        )
        .expect("write initial toml");
        let store = divekit_devices::TomlConfigDeviceStore::for_config_path(cfg_path.clone());
        let initial = load_android_adapter_config(&cfg_path, &store);
        assert_eq!(
            initial.humanize_profile,
            divekit_devices_android::input::HumanizeProfile::Balanced
        );
        assert!(!initial.bottom_edge.enabled);
        assert_eq!(initial.scroll_duration_ms, None);

        let rt = divekit_devices::DeviceRuntime::new_in_memory();
        let adapter = Arc::new(divekit_devices::AndroidDeviceAdapter::with_config(initial));
        rt.register_android_adapter(Arc::clone(&adapter));

        // User edits config.toml on disk and hot-reloads — MUST parse new values (never replay old!).
        std::fs::write(
            &cfg_path,
            "version = 1\n[android]\nhumanize_profile = \"fast\"\ntouch_transport = \"uhid_touch\"\nclipboard_restore = \"off\"\nbottom_edge_enabled = true\nnew_frame_budget_ms = 120\n",
        )
        .expect("write updated toml");
        let reloaded = load_android_adapter_config(&cfg_path, &store);
        rt.update_android_config(reloaded);

        let live = adapter.config();
        assert_eq!(
            live.humanize_profile,
            divekit_devices_android::input::HumanizeProfile::Fast
        );
        assert_eq!(
            live.touch_transport,
            divekit_devices_android::input::TouchTransport::UhidTouch
        );
        assert_eq!(
            live.clipboard_restore,
            divekit_devices_android::input::ClipboardRestorePolicy::Off
        );
        assert!(live.bottom_edge.enabled);
        assert_eq!(live.new_frame_budget_ms, 120);

        // Cold restart reads back identical values from disk.
        let cold_restart = load_android_adapter_config(&cfg_path, &store);
        assert_eq!(cold_restart.humanize_profile, live.humanize_profile);
        assert_eq!(cold_restart.touch_transport, live.touch_transport);
        assert_eq!(cold_restart.clipboard_restore, live.clipboard_restore);
        assert_eq!(cold_restart.bottom_edge.enabled, live.bottom_edge.enabled);
    }

    #[tokio::test]
    async fn w3c_reverse_start_hotkeys_reach_standalone_and_resident_takes_over_after_exit() {
        use divekit_contract::{DomainArbiter, DomainReservation, PhysicalDomainKey};
        let dir = tempfile::tempdir().unwrap();
        let resident = dir.path().join("B/config.toml");
        let standalone = dir.path().join("A/config.toml");
        let run = resident.parent().unwrap().join("run");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\w3c-{}", uuid::Uuid::new_v4()))
        } else {
            dir.path().join("ipc.sock")
        };
        let owner = DeviceHost::open_or_attach(
            |id, cfg| build_device_runtime_for_host_closure(id, cfg, &standalone),
            DeviceHostConfig {
                config_path: Some(standalone.clone()),
                lock_base_path: Some(run.join("device-host")),
                ipc_endpoint: Some(
                    divekit_devices::device_endpoint_for_main(&pipe)
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let rt = owner.runtime().unwrap();
        let (server, mut mounted) = launch_resident_with_host(
            Default::default(),
            Default::default(),
            Some(resident.parent().unwrap().into()),
            resident.clone(),
            true,
            false,
            Backends {
                desktop: Some(Arc::new(desktop::FakeDesktop::new())),
                audio: Some(Arc::new(audio::MockAudio::new())),
                ..Default::default()
            },
            &pipe,
        )
        .await
        .unwrap();
        use divekit_contract::{ClientIdentity, CoreIpcRequest, CoreIpcResponse, GrantOwner, InputDomain};
        use kiki_dive_runtime::daemon::{DeviceOwnerMode, IpcRequest, IpcResponse};
        assert!(mounted.host().runtime().is_none());
        assert!(shared_device_runtime_for_config(Some(&resident)).is_none());
        let acquire = || CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("reverse", GrantOwner::Cli, Some(std::process::id())),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        };
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else { panic!() };
        assert_eq!(status.device_owner_mode, Some(DeviceOwnerMode::Attached));
        assert_eq!(status.authoritative_device_runtime_instance, Some(owner.runtime_instance().to_string()));
        let held = rt.arbiter().acquire_lease("external", &[DomainReservation::write(PhysicalDomainKey::Local)], false).unwrap();
        let focus = CoreIpcRequest::DesktopDirect {
            lease: None,
            envelope: None,
            request: divekit_contract::DesktopDirect::FocusWindow { window: "0x1234".into() },
        };
        for operation in [acquire(), focus] {
            assert!(matches!(server.core_request(operation).await,
                CoreIpcResponse::Error { message, .. } if message == "attached_owner_write_requires_device_ipc"));
        }
        let request = serde_json::from_value(serde_json::json!({"contract": {
            "schema_version": 2, "mode": "execute", "allowed_side_effects": ["click"],
            "goal": "click", "acceptance_criteria": [{"id":"c1", "description":"clicked"}]
        }})).unwrap();
        assert!(matches!(server.request(IpcRequest::OperatorRunV2(request)).await,
            IpcResponse::Error { code, .. } if code == "attached_owner_write_requires_device_ipc"));
        assert!(rt.arbiter().as_contract().has_active_write(&PhysicalDomainKey::Local));
        assert!(!held.cancel.is_cancelled());
        assert!(!server.domain_arbiter().has_active_write(&PhysicalDomainKey::Local));
        assert_eq!(
            server.device_ipc_info().unwrap().runtime_instance_id,
            owner.runtime_instance().to_string()
        );
        toggle_host_takeover(&mounted.host()).await.unwrap();
        assert_eq!(
            rt.arbiter().control_state(&PhysicalDomainKey::Local).kind,
            ControlKind::ManualLock
        );
        toggle_host_takeover(&mounted.host()).await.unwrap();
        assert!(!local_manual_lock(&rt.snapshot(&Default::default())));
        let phone = PhysicalDomainKey::Phone("test".into());
        let lease = rt
            .arbiter()
            .acquire_lease("writer", &[DomainReservation::write(phone)], false)
            .unwrap();
        dispatch_host_estop(mounted.host()).await.unwrap();
        assert!(lease.cancel.is_cancelled());
        assert!(rt.arbiter().is_emergency_latched());
        dispose_host(&owner).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), mounted.current.changed())
            .await
            .unwrap()
            .unwrap();
        let next = mounted.host();
        assert!(next.runtime().is_some());
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else { panic!() };
        assert_eq!(status.device_owner_mode, Some(DeviceOwnerMode::Owner));
        assert_eq!(status.authoritative_device_runtime_instance, Some(next.runtime_instance().to_string()));
        // The explicit emergency stop above is independent of device ownership.
        next.runtime().unwrap().clear_emergency_stop(ActorOrigin::System).unwrap();
        let result = server.core_request(acquire()).await;
        let CoreIpcResponse::LeaseGranted(grant) = result else { panic!("{result:?}") };
        assert!(next.runtime().unwrap().arbiter().as_contract().has_active_write(&PhysicalDomainKey::Local));
        server.core_request(CoreIpcRequest::ReleaseLease { lease_id: grant.lease_id, holder: grant.holder }).await;
        assert_eq!(
            shared_device_runtime_for_config(Some(&resident))
                .unwrap()
                .runtime_instance(),
            next.runtime_instance()
        );
        server.cancellation_token().cancel();
        mounted.shutdown().await.unwrap();
        assert!(shared_device_runtime_for_config(Some(&resident)).is_none());
        assert!(!run.join(divekit_devices::DEVICE_HOST_DISCOVERY_FILE_NAME).exists());
    }

    #[tokio::test]
    async fn h3_secondary_physical_estop_not_dropped_while_first_active() {
        use divekit_devices::*;
        use futures::future::BoxFuture;
        struct SlowRelease(tokio::sync::Semaphore);
        impl DeviceAdapter for SlowRelease {
            fn adapter_id(&self) -> &'static str {
                "slow"
            }
            fn owns_target(&self, key: &str) -> bool {
                key == "phone:slow"
            }
            fn discover_targets(&self, _: CancellationToken) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                unreachable!()
            }
            fn connect(
                &self,
                _: &str,
                _: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                unreachable!()
            }
            fn disconnect(&self, _: &str, _: CancellationToken) -> BoxFuture<'_, Result<(), DeviceError>> {
                unreachable!()
            }
            fn observe(
                &self,
                _: &str,
                _: &ObserveOptions,
                _: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                unreachable!()
            }
            fn execute_steps(
                &self,
                _: &str,
                _: &TargetGeometry,
                _: u64,
                _: Option<&FrameTransform>,
                _: Option<&WriteFence>,
                _: CoordinateMode,
                _: &[ActionStep],
                _: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                unreachable!()
            }
            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async move {
                    self.0.acquire().await.unwrap().forget();
                    Ok(())
                })
            }
        }
        let rt = DeviceRuntime::new_in_memory();
        let slow = Arc::new(SlowRelease(tokio::sync::Semaphore::new(0)));
        rt.register_adapter(slow.clone());
        let arb = rt.arbiter();
        let before = arb.emergency_epoch();
        let first = dispatch_physical_estop_hotkey(&rt);
        assert!(arb.is_emergency_latched());
        assert_eq!(arb.emergency_epoch(), before + 1);
        rt.clear_emergency_stop(ActorOrigin::System).unwrap();
        let other = PhysicalDomainKey::Phone("other".into());
        let grant = arb
            .acquire_lease("writer", &[DomainReservation::write(other.clone())], false)
            .unwrap();
        assert!(arb.has_active_write(&other));
        assert!(!first.is_finished());
        let epoch = arb.emergency_epoch();
        let second = dispatch_physical_estop_hotkey(&rt);
        assert!(arb.is_emergency_latched());
        assert_eq!(arb.emergency_epoch(), epoch + 1);
        assert!(grant.cancel.is_cancelled());
        assert!(!arb.has_active_write(&other));
        slow.0.add_permits(2);
        for task in [first, second] {
            let receipt = task.await.unwrap();
            assert_eq!(receipt.released_adapters, ["slow"]);
        }
        assert_eq!(arb.emergency_epoch(), epoch + 1);
    }
}
