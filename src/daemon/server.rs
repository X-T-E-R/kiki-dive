use super::{watch::Watcher, *};
use crate::{
    config::{
        AppConfig, MemoryProfileId, MemoryStore, UplinkKind, default_config_dir,
        load_readable_config_from_path, persist::save_runtime_settings_patch,
    },
    control::{
        BrowserRuntime, BrowserServiceAdapter, CommandOrigin, ControlError, ControlHandle,
        DesktopClaim, ExecutionMode, SessionResetOutcome, SessionResetReason, SessionState,
    },
    desktop::DesktopBackend,
    host::{Host, HostError, HostObservation, LocalHost, ObserveResult},
    models::{BrainPlan, Catalog, RoutePlan},
    overlay::{
        HudOptions, Overlay,
        companion::SkinCatalog,
        panel::{PanelAction, QuickPanel},
    },
    recording::{RecordingController, RecordingError, RecordingErrorCode},
    telemetry::JsonlLedger,
};
use divekit_contract::DomainArbiter;
use futures::StreamExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    io,
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

mod hints;
mod jobs;
mod managed;

const ATTACHED_WRITE: &str = "attached_owner_write_requires_device_ipc";
mod operator_v2;
use hints::Hints;
use jobs::Job;

/// Builds the passive watcher for a new `[watch]` section, or `None` when it is
/// switched off.
pub type WatcherFactory = dyn Fn(&AppConfig) -> Result<Option<Watcher>, String> + Send + Sync;

type AudioDevice = Arc<dyn crate::audio::AudioBackend>;

#[derive(Clone, Debug)]
pub struct DeliverySessionGrant {
    pub session_id: String,
    pub channel: cua_brain::catalog::ToolChannel,
    pub capabilities: BTreeSet<cua_brain::catalog::ToolCapability>,
    pub is_root_session: bool,
    pub epoch: divekit_contract::ExecutionEpoch,
}

#[derive(Clone)]
pub struct DaemonServer(Arc<Resident>);

/// In the refusal of a message whose session lost the desktop to the user.
pub const DELIVERY_SUPERSEDED: &str = "superseded by host epoch";

struct Resident {
    host: LocalHost,
    root: PathBuf,
    /// The brain in use; replaced when a hot apply binds another one.
    route: std::sync::Mutex<ActiveRoute>,
    overlay: Arc<dyn Overlay>,
    ledger: Arc<JsonlLedger>,
    config: PathBuf,
    profile: MemoryProfileId,
    settings: watch::Sender<RuntimeSettings>,
    updates: Mutex<Option<DesktopClaim>>,
    cancel: CancellationToken,
    instance: InstanceMetadata,
    routes: BTreeMap<String, (UplinkKind, Arc<dyn UplinkAdaptor>)>,
    job: Mutex<Option<Job>>,
    operators: Mutex<jobs::OperatorJobs>,
    progress: std::sync::Mutex<VecDeque<jobs::JobProgress>>,
    operator_runner: Option<Arc<dyn OperatorRunner>>,
    operator_store: std::sync::Mutex<Option<Result<Arc<OperatorStore>, String>>>,
    operator_notify: watch::Sender<u64>,
    operator_session_locks: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Arc<Mutex<()>>>>,
    /// In-flight v2 submissions currently resolving targets/starting before SQLite commit (R4-01).
    inflight_submissions:
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, operator_v2::InFlightSubmissionEntry>>,
    /// Fallback terminal settlement receipts kept in memory if SQLite settlement persistence fails (R4-02).
    failed_settlements:
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, operator_v2::FailedSettlementRecord>>,
    domain_arbiter: Arc<divekit_contract::UnifiedDomainArbiter>,
    core_lease_domains: Arc<std::sync::Mutex<std::collections::HashMap<divekit_contract::GrantId, jobs::CoreLeaseDomain>>>,
    on_config_applied: std::sync::Mutex<Option<Arc<dyn Fn(&AppConfig) + Send + Sync>>>,
    on_coexistence_changed:
        std::sync::Mutex<Option<Arc<dyn Fn(crate::control::CoexistencePolicy) + Send + Sync>>>,
    on_host_session_state: std::sync::Mutex<Option<Arc<dyn Fn(SessionState) + Send + Sync>>>,
    on_host_resume: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    managed: std::sync::OnceLock<(watch::Sender<managed::Activity>, std::time::Duration)>,
    device_ipc_info: std::sync::Mutex<Option<DeviceIpcAdvertisedInfo>>,
    device_capabilities_provider:
        std::sync::Mutex<Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>>,
    host_identity: std::sync::Mutex<Option<HostIdentityInfo>>,
    ipc_endpoint: std::sync::Mutex<Option<PathBuf>>,
    desktop: Option<Arc<dyn DesktopBackend>>,
    tray: Arc<dyn crate::tray::TrayHost>,
    recording: Option<RecordingController>,
    watcher: watch::Sender<Option<Arc<Watcher>>>,
    watcher_factory: Option<Arc<WatcherFactory>>,
    /// Shared with the owner; also set when a speech rebind had to open it.
    voice_device: std::sync::Mutex<Option<AudioDevice>>,
    /// The configured microphone could not be opened at the last rebind.
    mic_missing: std::sync::atomic::AtomicBool,
    /// Set by the host; unlike `ResidentRouteInfo::local_only` it is a policy,
    /// not a description of the routes in use.
    force_local_only: bool,
    /// The file as this process last put it into force. Settings without a
    /// live setter still carry the value read at startup.
    in_force: std::sync::Mutex<AppConfig>,
    hints: Mutex<Hints>,
    delivery: Option<Arc<crate::delivery::UserMessageDeliveryService>>,
    delivery_catalog: Arc<cua_brain::catalog::DiveToolCatalog>,
    delivery_port: Option<Arc<dyn cua_brain::catalog::DeliveryPort>>,
    delivery_bound_sessions: Arc<std::sync::Mutex<BTreeMap<String, DeliverySessionGrant>>>,
    delivery_revoked_sessions: Arc<std::sync::Mutex<HashSet<String>>>,
    browser: std::sync::OnceLock<BrowserRuntime>,
    panel: std::sync::Mutex<QuickPanel>,
    power_active: watch::Sender<bool>,
    watcher_active: watch::Sender<bool>,
    hud: std::sync::OnceLock<Result<(), String>>,
    power_transition_lock: Mutex<()>,
    speech_route_signature: std::sync::Mutex<Option<RouteSignature>>,
    #[cfg(feature = "voice-hub")]
    voice_runtime: Option<Arc<crate::models::voice::VoiceRuntime>>,
    power_session_epoch: std::sync::atomic::AtomicU64,
}

struct GrantGuard {
    id: crate::control::GrantId,
    control: ControlHandle,
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        self.control.try_release_grant(self.id);
    }
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Control(e) => e.into(),
            HostError::Busy(owner) => Self::Busy(owner),
            HostError::Blocked(_) => Self::Invalid("blocked"),
            HostError::Invalid(_) => Self::Invalid("invalid_request"),
            _ => Self::Invalid("control_unavailable"),
        }
    }
}

type Response = Result<IpcResponse, Failure>;
#[derive(Debug)]
enum Failure {
    Busy(GrantOwner),
    Invalid(&'static str),
}
impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Busy(owner) => Self::Busy(owner),
            ControlError::Blocked(_) => Self::Invalid("blocked"),
            ControlError::BackgroundStrictDenied => Self::Invalid("background_strict_denied"),
            ControlError::LeaseRejected { .. }
            | ControlError::InvalidRequest(_)
            | ControlError::InvalidRoi { .. } => Self::Invalid("invalid_request"),
            _ => Self::Invalid("control_unavailable"),
        }
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Invalid(match e.kind() {
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::AlreadyExists => "revision_conflict",
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => "invalid_data",
            _ => "io_error",
        })
    }
}
impl From<Failure> for IpcResponse {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Busy(owner) => Self::Busy { owner },
            Failure::Invalid(code) => Self::Error {
                code: code.into(),
                message: code.replace('_', " "),
            },
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(_) | Self::Invalid("busy") => f.write_str("桌面正被另一个任务占用"),
            Self::Invalid("blocked") => f.write_str("当前任务状态不允许更改，请先停止任务"),
            Self::Invalid("control_unavailable") => f.write_str("控制服务不可用"),
            Self::Invalid(code) => write!(f, "未被接受（{code}）"),
        }
    }
}

impl From<HostObservation> for IpcResponse {
    fn from(obs: HostObservation) -> Self {
        Self::Observation {
            observation_id: obs.observation_id,
            bounds: obs.bounds,
            image: obs.image,
            monitors: obs.monitors,
            active_window: obs.active_window,
            pointer: obs.pointer,
        }
    }
}

impl From<RecordingError> for IpcResponse {
    fn from(error: RecordingError) -> Self {
        use RecordingErrorCode::*;
        let code = match error.code {
            NoFfmpeg => "no_ffmpeg",
            CleanUnsupported => "clean_unsupported",
            DiskFull => "disk_full",
            AlreadyActive => "already_active",
            NotActive => "not_active",
            Unavailable => "unavailable",
            IoError => "io_error",
            EncoderFailed => "encoder_failed",
            PermissionDenied => "permission_denied",
        };
        Self::Error {
            code: code.into(),
            message: error.detail,
        }
    }
}

impl DaemonServer {
    /// Supply the absolute path of DeskDive's settings file, never a workspace path.
    pub fn new(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: JsonlLedger,
    ) -> io::Result<Self> {
        Self::new_with_options(
            control,
            overlay,
            config,
            app,
            Arc::new(ledger),
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: Arc<JsonlLedger>,
        hud_override: Option<&HudOptions>,
        tray: Option<Arc<dyn crate::tray::TrayHost>>,
        claim: Option<DesktopClaim>,
        desktop: Option<Arc<dyn DesktopBackend>>,
    ) -> io::Result<Self> {
        let config = config.into();
        if !config.is_absolute() || config.file_name().is_none() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        app.validate().map_err(|_| io::ErrorKind::InvalidData)?;
        let root = default_config_dir().ok_or(io::ErrorKind::NotFound)?;
        let plan = RoutePlan::resolve(app, &Catalog::builtin()).map_err(io::Error::other)?;
        let mut routes = BTreeMap::new();
        for (name, cfg) in &app.uplinks {
            if cfg.enabled {
                routes.insert(name.clone(), (cfg.kind, uplink::from_config(cfg)?));
            }
        }
        let default_locale = app
            .ui
            .locale
            .as_deref()
            .and_then(crate::i18n::Locale::from_tag)
            .unwrap_or_else(crate::i18n::Locale::detect_system);
        let initial = RuntimeSettings {
            mode: app.control.execution_mode,
            pacing: app.control.pacing,
            motion_trail: app.ui.feedback.pointer_trail,
            skin: hud_override.map_or_else(|| app.ui.skin.clone(), |h| h.skin.clone()),
            locale: hud_override.map_or(default_locale, |h| h.locale),
            hud_anchor: hud_override.map_or(app.ui.hud_anchor, |h| h.anchor),
            hud_style: hud_override.map_or(app.ui.hud_style, |h| h.style),
            ..Default::default()
        };
        // `app` may have been adjusted for this run (roles without credentials
        // are switched off), so later edits are compared with the file instead.
        let in_force = load_readable_config_from_path(&config)
            .ok()
            .flatten()
            .map_or_else(|| app.clone(), |(loaded, _, _)| loaded.config);
        let service_instance_id = control.service_instance_id();
        let delivery_catalog = Arc::new(
            cua_brain::catalog::DiveToolCatalog::with_builtin_delivery()
                .map_err(|e| io::Error::other(e.to_string()))?,
        );
        let initial_speech_sig = {
            let sig_dir = config
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| root.clone());
            let init_store = match crate::config::EnvFileStore::for_config_dir(&sig_dir)
                .load_snapshot()
            {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    tracing::warn!(
                        context = "daemon_init_speech_signature",
                        config_dir = %sig_dir.display(),
                        error_kind = %speech_snapshot_error_kind(&err),
                        "credential snapshot load failed; falling back to empty snapshot"
                    );
                    crate::config::credentials::EnvFileSnapshot::default()
                }
            };
            let cred_fp = speech_credential_fingerprint(app, &init_store);
            let brain_fp =
                role_credential_fingerprint(app, "brain", &app.routing.brain, &init_store);
            RouteSignature::of(app, cred_fp, brain_fp, None)
        };
        let server = Self(Arc::new(Resident {
            host: LocalHost::new(control).with_monitor(app.control.monitor_id.clone()),
            root,
            route: std::sync::Mutex::new(ActiveRoute::of(&plan)),
            overlay,
            config,
            ledger,
            profile: app.memory.profile.clone(),
            settings: watch::channel(initial).0,
            updates: Mutex::new(claim),
            cancel: CancellationToken::new(),
            instance: InstanceMetadata {
                pid: std::process::id(),
                nonce: service_instance_id,
                protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            },
            routes,
            job: Mutex::new(None),
            operators: Mutex::new(jobs::OperatorJobs::default()),
            progress: Default::default(),
            operator_runner: None,
            operator_store: std::sync::Mutex::new(None),
            operator_notify: watch::channel(0u64).0,
            operator_session_locks: Default::default(),
            inflight_submissions: Default::default(),
            failed_settlements: Default::default(),
            domain_arbiter: Arc::new(divekit_contract::UnifiedDomainArbiter::new()),
            core_lease_domains: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            on_config_applied: std::sync::Mutex::new(None),
            on_coexistence_changed: std::sync::Mutex::new(None),
            on_host_session_state: std::sync::Mutex::new(None),
            on_host_resume: std::sync::Mutex::new(None),
            managed: Default::default(),
            device_ipc_info: std::sync::Mutex::new(None),
            device_capabilities_provider: std::sync::Mutex::new(None),
            host_identity: std::sync::Mutex::new(None),
            ipc_endpoint: std::sync::Mutex::new(None),
            desktop,
            tray: tray.unwrap_or_else(|| Arc::new(crate::tray::NoopTrayHost)),
            recording: None,
            watcher: watch::channel(None).0,
            watcher_factory: None,
            voice_device: std::sync::Mutex::new(None),
            mic_missing: std::sync::atomic::AtomicBool::new(false),
            force_local_only: false,
            in_force: std::sync::Mutex::new(in_force),
            hints: Mutex::new(Hints::new(app.ui.feedback.clone())),
            delivery: None,
            delivery_catalog,
            delivery_port: None,
            delivery_bound_sessions: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            delivery_revoked_sessions: Arc::new(std::sync::Mutex::new(HashSet::new())),
            browser: std::sync::OnceLock::new(),
            panel: Default::default(),
            power_active: watch::channel(true).0,
            watcher_active: watch::channel(true).0,
            hud: std::sync::OnceLock::new(),
            power_transition_lock: Mutex::new(()),
            speech_route_signature: std::sync::Mutex::new(Some(initial_speech_sig)),
            #[cfg(feature = "voice-hub")]
            voice_runtime: None,
            power_session_epoch: std::sync::atomic::AtomicU64::new(0),
        }));
        if let Err(reason) = server.apply_ui_pack(app.ui.plugins.active_ui_pack.as_deref()) {
            tracing::warn!(%reason, "UI pack not in use");
        }
        server.wire_control_domain_hooks();
        Ok(server)
    }

    /// Attach the Form B Operator task runner before cloning/sharing the server.
    /// Also initializes the single-writer SQLite Operator v2 session index under
    /// `<config_dir>/run/operator/index.sqlite3` and runs crash recovery immediately.
    pub fn with_operator(mut self, runner: Arc<dyn OperatorRunner>) -> Self {
        let resident =
            Arc::get_mut(&mut self.0).expect("attach operator runner before sharing the server");
        let config_dir = resident
            .config
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| resident.root.clone());
        let store = match OperatorStore::open_for_config_dir(&config_dir) {
            Ok(store) => Ok(Arc::new(store)),
            Err(err) => {
                tracing::warn!(
                    code = err.code,
                    detail = %err.message,
                    config_dir = %config_dir.display(),
                    "failed to open operator sqlite index"
                );
                Err(format!("{}: {}", err.code, err.message))
            }
        };
        resident.operator_runner = Some(runner);
        *resident
            .operator_store
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(store);
        self
    }

    /// Release the SQLite operator index and its single-writer [`DesktopClaim`] lock on shutdown.
    pub fn release_operator_store(&self) {
        let _ = self
            .0
            .operator_store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    pub(crate) fn operator_store(&self) -> Result<Arc<OperatorStore>, (String, String)> {
        let guard = self
            .0
            .operator_store
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(Ok(store)) => Ok(Arc::clone(store)),
            Some(Err(msg)) => {
                let (code, detail) = msg
                    .split_once(": ")
                    .unwrap_or(("store_unavailable", msg.as_str()));
                Err((code.to_owned(), detail.to_owned()))
            }
            None => Err((
                "operator_unavailable".to_owned(),
                "Operator store is not mounted on this daemon instance".to_owned(),
            )),
        }
    }

    pub(crate) fn operator_session_lock(&self, session_id: uuid::Uuid) -> Arc<Mutex<()>> {
        let mut guard = self
            .0
            .operator_session_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(session_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Attach the shared [`divekit_contract::UnifiedDomainArbiter`] before cloning the server so Form B
    /// Operator/Uplink and `DeviceRuntime` share one physical write authority.
    pub fn with_domain_arbiter(
        mut self,
        arbiter: Arc<divekit_contract::UnifiedDomainArbiter>,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach domain arbiter before sharing the server")
            .domain_arbiter = arbiter;
        self.wire_control_domain_hooks();
        self
    }

    fn wire_control_domain_hooks(&self) {
        let lease_domains = Arc::clone(&self.0.core_lease_domains);
        self.control().set_on_lease_ended(Arc::new(move |lease_id| {
            let removed = lease_domains
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&lease_id);
            drop(removed);
        }));
        let arbiter = Arc::clone(&self.0.domain_arbiter);
        self.control()
            .set_external_local_write_active(Arc::new(move || {
                arbiter.has_active_write(&divekit_contract::PhysicalDomainKey::Local)
            }));
    }

    #[must_use]
    pub fn domain_arbiter(&self) -> Arc<dyn divekit_contract::DomainArbiter> {
        self.0.domain_arbiter.clone()
    }

    /// Subscribe the daemon to high-priority revocation events (human takeover /
    /// emergency stop) from the mounted [`divekit_contract::DomainArbiter`] using a
    /// weak back-reference. Call after all `.with_*` builder methods complete.
    pub fn install_domain_revocation_hook(&self) {
        let weak = Arc::downgrade(&self.0);
        let handle = tokio::runtime::Handle::try_current().ok();
        self.0
            .domain_arbiter
            .subscribe_revocations(Arc::new(move |event| {
                let Some(resident) = weak.upgrade() else {
                    return;
                };
                let server = DaemonServer(resident);
                let trigger = async move {
                    server.cancel_revoked_domains_nonblocking(event).await;
                };
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(trigger);
                } else if let Some(rt) = &handle {
                    rt.spawn(trigger);
                }
            }));
    }

    /// Advertise the mounted `divekit-devices` sub-endpoint on [`DaemonStatus`].
    pub fn set_device_ipc_info(&self, info: DeviceIpcAdvertisedInfo) {
        *self
            .0
            .device_ipc_info
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(info);
    }

    fn attached_device_owner(&self) -> bool {
        self.0.device_ipc_info.lock().unwrap_or_else(|e| e.into_inner())
            .as_ref().is_some_and(|info| info.owner_mode == DeviceOwnerMode::Attached)
    }

    /// Advertise the host executable identity and role on [`DaemonStatus`].
    pub fn set_host_identity(&self, info: HostIdentityInfo) {
        *self
            .0
            .host_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(info);
    }

    #[must_use]
    pub fn host_identity(&self) -> Option<HostIdentityInfo> {
        self.0
            .host_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Register a live callback that returns the currently effective device
    /// IPC capabilities on every `DaemonStatus` query so hot-reloads (e.g.
    /// `Standard -> StepConfirm/DryRun`) immediately reflect on main status (F01).
    pub fn set_device_capabilities_provider(
        &self,
        provider: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) {
        *self
            .0
            .device_capabilities_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(provider);
    }

    pub(super) async fn try_acquire_domain_with_reclaim(
        &self,
        owner_id: &str,
        reservations: &[divekit_contract::DomainReservation],
    ) -> Result<divekit_contract::ReservationReceipt, Vec<divekit_contract::DomainConflict>> {
        match self.0.domain_arbiter.try_acquire(owner_id, reservations) {
            Ok(receipt) => Ok(receipt),
            Err(conflicts) if conflicts.iter().any(|c| c.holder_id.starts_with("core:")) => {
                // Lazily trigger Owner's dead-holder reclamation (zero polling) so an
                // exited TTL-less Core lease peer frees its shared guard immediately.
                let _ = self.control().status().await;
                self.0.domain_arbiter.try_acquire(owner_id, reservations)
            }
            Err(conflicts) => Err(conflicts),
        }
    }

    #[must_use]
    pub fn device_ipc_info(&self) -> Option<DeviceIpcAdvertisedInfo> {
        self.0
            .device_ipc_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Register a callback invoked whenever `apply_config` applies updated
    /// host settings (`control.coexistence`, `execution_mode`, `[targets.devices]`).
    pub fn set_on_config_applied(&self, hook: Arc<dyn Fn(&AppConfig) + Send + Sync>) {
        *self
            .0
            .on_config_applied
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Register a callback invoked whenever `CoreIpcRequest::UpdateCoexistence`
    /// changes live coexistence policy directly.
    pub fn set_on_coexistence_changed(
        &self,
        hook: Arc<dyn Fn(crate::control::CoexistencePolicy) + Send + Sync>,
    ) {
        *self
            .0
            .on_coexistence_changed
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Register a callback invoked when the Core control session transitions
    /// (e.g. real hotkey takeover -> `Paused`, real emergency stop -> `Terminated`).
    pub fn set_on_host_session_state(&self, hook: Arc<dyn Fn(SessionState) + Send + Sync>) {
        *self
            .0
            .on_host_session_state
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Resume local desktop ownership only. Global emergency-stop clear is an
    /// explicit device request, never a side effect of host session recovery.
    pub fn set_on_host_resume(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .0
            .on_host_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    fn notify_host_session_state(&self, state: SessionState) {
        let hook = self
            .0
            .on_host_session_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(state);
        }
    }

    async fn resume_local_control(&self) -> Result<(), ControlError> {
        self.control().resume().await?;
        if self.0.domain_arbiter.is_emergency_latched() {
            // Keep global delivery suspended, but still release the local takeover below.
            self.notify_host_session_state(SessionState::Ready);
        } else if let Some(delivery) = &self.0.delivery {
            delivery.resume_host_authority(self.control().browser_stop_hub().snapshot().epoch);
        }
        let hook = self
            .0
            .on_host_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    pub(crate) fn set_ipc_endpoint(&self, endpoint: PathBuf) {
        let mut guard = self
            .0
            .ipc_endpoint
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(endpoint);
    }

    pub(crate) fn ipc_endpoint(&self) -> PathBuf {
        self.0
            .ipc_endpoint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(default_ipc_endpoint)
    }

    pub(crate) fn subscribe_operator_updates(&self) -> watch::Receiver<u64> {
        self.0.operator_notify.subscribe()
    }

    pub(crate) fn notify_operator_update(&self) {
        self.0
            .operator_notify
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    #[must_use]
    pub fn has_operator(&self) -> bool {
        self.0.operator_runner.is_some()
    }

    #[cfg(feature = "voice-hub")]
    pub fn with_voice_runtime(
        mut self,
        runtime: Arc<crate::models::voice::VoiceRuntime>,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach voice runtime before sharing the server")
            .voice_runtime = Some(runtime);
        self
    }

    #[cfg(feature = "voice-hub")]
    pub fn voice_runtime(&self) -> Option<&Arc<crate::models::voice::VoiceRuntime>> {
        self.0.voice_runtime.as_ref()
    }

    /// Attach a shared assistant power channel before cloning the server.
    /// Embedded desktop mode initializes this to `false` so cold startup has
    /// zero mic capture, zero watcher screenshots, and zero hot-config re-authorization.
    pub fn with_power_channel(mut self, power_active: watch::Sender<bool>) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach power channel before sharing the server")
            .power_active = power_active;
        self
    }

    /// Attach a dedicated BYOK watcher power channel so turning on SkyDive
    /// never starts the BYOK passive screen watcher.
    pub fn with_watcher_power_channel(mut self, watcher_active: watch::Sender<bool>) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach watcher power channel before sharing the server")
            .watcher_active = watcher_active;
        self
    }

    #[must_use]
    pub fn is_assistant_power_active(&self) -> bool {
        *self.0.power_active.borrow()
    }

    #[must_use]
    pub fn is_watcher_power_active(&self) -> bool {
        *self.0.watcher_active.borrow()
    }

    #[must_use]
    pub fn subscribe_assistant_power(&self) -> watch::Receiver<bool> {
        self.0.power_active.subscribe()
    }

    /// Rebinds `Owner`'s live speech model (and synced realtime `brain` + capabilities
    /// when passthrough or speech routes change, plus lazy audio backend attachment)
    /// using a single-read `EnvFileStore::load_snapshot()` so credentials are read once
    /// per call. A role without credentials or a failed binding falls back to
    /// `Disabled` without touching Chat availability on independent routes.
    ///
    /// Returns what could not be put into force; empty means the live models and
    /// microphone match `app`.
    async fn rebind_speech_from_config(&self, app: &AppConfig) -> Vec<ConfigApplyIssue> {
        #[cfg(feature = "voice-hub")]
        if let Some(rt) = &self.0.voice_runtime {
            rt.set_wake_required(app.control.wake_enabled);
        }
        let prev_sig = self
            .0
            .speech_route_signature
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let owner_rt = self.control().assistant_runtime().await.unwrap_or_default();
        let mut cfg = app.clone();
        cfg.local_only |= self.0.force_local_only;
        let config_dir = self
            .0
            .config
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.0.root.clone());
        let voice_device = self.voice_device();
        let mic_missing = self
            .0
            .mic_missing
            .load(std::sync::atomic::Ordering::Acquire);
        #[cfg(feature = "voice-hub")]
        let voice_runtime = self.0.voice_runtime.clone();
        let bind_res = tokio::task::spawn_blocking(move || {
            use crate::config::CredentialsStore;
            // An unreadable store is not an empty one: treating it as empty would
            // switch off routes that are working right now.
            let store = crate::config::EnvFileStore::for_config_dir(&config_dir)
                .load_snapshot()
                .map_err(RebindError::Store)?;
            let cred_fp = speech_credential_fingerprint(&cfg, &store);
            let brain_fp = role_credential_fingerprint(&cfg, "brain", &cfg.routing.brain, &store);
            // Set while a local recognizer listens instead of `routing.speech`.
            #[cfg(feature = "voice-hub")]
            let local_speech = voice_runtime.as_ref().and_then(|rt| {
                let sc = rt.active_scope();
                rt.is_speech_text_routed(sc).then(|| {
                    (
                        sc,
                        rt.effective_binding(sc, kiki_dive_contract::voice_hub::VoiceSlot::Asr),
                        rt.effective_binding(sc, kiki_dive_contract::voice_hub::VoiceSlot::Refiner),
                        rt.effective_mic_route(sc),
                    )
                })
            });
            #[cfg(not(feature = "voice-hub"))]
            let local_speech = None;
            let sig = RouteSignature::of(&cfg, cred_fp, brain_fp, local_speech.as_ref());
            let voice_hub_live_routed = local_speech.is_some();
            let wants_speech = !is_builtin_route_kind(&cfg, &cfg.routing.speech, "disabled")
                || voice_hub_live_routed;
            let speech_cred_ok = cred_fp.0 != 0 || voice_hub_live_routed;
            let same_brain = prev_sig.as_ref().is_some_and(|prev| prev.brain == sig.brain);
            let same_listening = prev_sig.is_some_and(|prev| prev.listening == sig.listening);
            let mic_device = cfg
                .resolve_audio_input(None, None, false)
                .ok()
                .map(|resolved| resolved.effective.mic_device.trim().to_owned())
                .filter(|device| !device.is_empty() && device != "default");
            // The device outlives rebinds, so a new choice has to reach it. One
            // that was missing may have been plugged in since.
            let mic_issue = match &voice_device {
                Some(device) if !same_listening || mic_missing => device
                    .set_input_device(mic_device.clone())
                    .err()
                    .map(mic_unavailable),
                _ => None,
            };
            let mic_returned = mic_missing && mic_issue.is_none();
            let mut issues = Vec::from_iter(mic_issue);
            let mut routing = cfg.routing.clone();
            if voice_hub_live_routed {
                // The service chosen there is not in use, so nor is its key.
                routing.speech = "voice-hub".into();
            }
            for (role, route, fallback) in [
                ("brain", &mut routing.brain, "disabled"),
                ("speech", &mut routing.speech, "disabled"),
                ("decide", &mut routing.decide, "local"),
                ("motor", &mut routing.motor, "direct"),
                ("verify", &mut routing.verify, "os"),
            ] {
                if let Ok(Some(provider)) = cfg.active_provider(role, route)
                    && matches!(
                        store.resolve(&provider),
                        Err(crate::models::ModelError::MissingEnv { .. })
                    )
                {
                    // The others are fixed at startup; the caller reports them.
                    if matches!(role, "brain" | "speech") {
                        issues.push(ConfigApplyIssue::new(
                            format!("routing.{role}"),
                            format!("服务「{}」没有可用的密钥", route.provider()),
                        ));
                    }
                    *route = fallback.into();
                }
            }
            // Opening the microphone anew loses what is being said right now.
            let keep_listening = same_listening
                && !mic_returned
                && (!(wants_speech && speech_cred_ok) || owner_rt.speech_capable);
            if keep_listening && same_brain {
                return Ok::<_, RebindError>(Rebind::Unchanged(issues));
            }
            if is_builtin_route_kind(&cfg, &routing.brain, "disabled")
                && is_builtin_route_kind(&cfg, &routing.speech, "passthrough")
            {
                routing.speech = "disabled".into();
            }
            cfg.routing = routing;
            let plan = RoutePlan::resolve(&cfg, &Catalog::builtin())?;
            let route = ActiveRoute::of(&plan);
            #[cfg(feature = "voice-hub")]
            let mut models = plan.bind(&cfg, &store, None)?;
            #[cfg(not(feature = "voice-hub"))]
            let models = plan.bind(&cfg, &store, None)?;
            #[cfg(feature = "voice-hub")]
            if matches!(plan.speech, crate::models::SpeechPlan::VoiceHub)
                && let Some(ref rt) = voice_runtime
            {
                models.speech = rt.speech_adapter(kiki_dive_contract::voice_hub::VoiceScope::All);
            }
            let speech =
                crate::models::speech::with_eot(models.speech, cfg.control.speech_eot.as_ref())?;
            let speech_input = models.capabilities.speech_input;
            let brain_update = Some((models.brain, models.capabilities));
            let audio = if speech_input && !keep_listening {
                voice_device.or_else(|| {
                    let opened = crate::audio::platform_audio_with_tap(None).and_then(|device| {
                        device.set_input_device(mic_device)?;
                        Ok(device)
                    });
                    opened
                        .inspect_err(|error| {
                            issues.push(mic_unavailable(error));
                        })
                        .ok()
                })
            } else {
                None
            };
            Ok(Rebind::Bound(Box::new((
                (sig, route),
                (!keep_listening).then_some((speech, speech_input)),
                brain_update,
                audio,
                issues,
            ))))
        })
        .await;
        match bind_res {
            Ok(Ok(Rebind::Unchanged(issues))) => issues,
            Ok(Ok(Rebind::Bound(bound))) => {
                let ((sig, route), listening, brain_update, audio, mut issues) = *bound;
                let opened = audio.clone();
                match self
                    .control()
                    .rebind_models(listening, brain_update, audio)
                    .await
                {
                    Ok(_) => {
                        *self.route() = route;
                        if let Some(device) = opened {
                            *self
                                .0
                                .voice_device
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(device);
                        }
                        self.0.mic_missing.store(
                            issues.iter().any(|issue| issue.field == MIC_DEVICE_KEY),
                            std::sync::atomic::Ordering::Release,
                        );
                        if let Ok(mut guard) = self.0.speech_route_signature.lock() {
                            *guard = Some(sig);
                        }
                    }
                    Err(error) => {
                        issues.push(ConfigApplyIssue::new("routing", control_reason(error)));
                    }
                }
                issues
            }
            Ok(Err(RebindError::Store(err))) => {
                tracing::warn!("Speech route rebind skipped; keeping the live routes: {err}");
                vec![ConfigApplyIssue::new(
                    "routing",
                    format!("密钥文件无法读取，已保持当前服务：{err}"),
                )]
            }
            Ok(Err(RebindError::Bind(err))) => {
                tracing::warn!("Speech route rebind failed; disabling live speech listener: {err}");
                let disabled: Arc<dyn crate::models::Speech> =
                    Arc::new(crate::models::speech::Disabled);
                if self
                    .control()
                    .rebind_models(Some((disabled, false)), None, None)
                    .await
                    .is_ok()
                    && let Ok(mut guard) = self.0.speech_route_signature.lock()
                {
                    *guard = None;
                }
                vec![ConfigApplyIssue::new(
                    "routing",
                    format!("当前设置无法连接服务，语音监听已停用（{err}）"),
                )]
            }
            Err(err) => {
                tracing::warn!("Speech route rebind worker failed: {err}");
                vec![ConfigApplyIssue::new("routing", "切换服务的任务异常中断")]
            }
        }
    }

    /// Rebind to the saved settings; the live routes stay as they are when the
    /// file cannot be read. Without a file the defaults are what is in force.
    #[cfg(feature = "voice-hub")]
    async fn rebind_from_disk(&self) -> Result<(), String> {
        let app = self
            .read_config()
            .await?
            .map(|loaded| loaded.config)
            .unwrap_or_default();
        let mut issues = self.rebind_speech_from_config(&app).await;
        issues.retain(|issue| issue.field != "routing.brain");
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigApplyReport::sentence(&issues))
        }
    }

    /// Authoritatively toggles assistant power on this daemon server:
    /// updates watcher gate, control owner listening state, and audio duplex authorizations.
    /// Serialized via `power_transition_lock` so a rollback `active = false` always settles
    /// strictly after any in-flight `active = true` transition.
    pub async fn set_assistant_power(
        &self,
        active: bool,
        mic_mode: Option<kiki_dive_contract::MicMode>,
        system_audio: Option<bool>,
        enable_byok_background: bool,
    ) -> Result<(), String> {
        let _transition_guard = self.0.power_transition_lock.lock().await;
        // Before anything is authorized: defaults in place of an unreadable file
        // could open a microphone the user had switched off.
        let loaded_cfg = if active {
            self.read_config().await?.map(|loaded| loaded.config)
        } else {
            None
        };
        let epoch = self
            .0
            .power_session_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        #[cfg(feature = "voice-hub")]
        let active_scope = if enable_byok_background {
            kiki_dive_contract::voice_hub::VoiceScope::Chat
        } else {
            kiki_dive_contract::voice_hub::VoiceScope::Skydive
        };
        #[cfg(feature = "voice-hub")]
        if let Some(ref rt) = self.0.voice_runtime {
            rt.set_active_scope(active_scope);
            if !active {
                rt.set_power_state(false, epoch);
            }
        }
        #[cfg(not(feature = "voice-hub"))]
        let _ = epoch;
        self.0.power_active.send_replace(active);
        self.0
            .watcher_active
            .send_replace(active && enable_byok_background);
        #[cfg(feature = "voice-hub")]
        let speech_text_routed = active
            && self
                .0
                .voice_runtime
                .as_ref()
                .is_some_and(|rt| rt.is_speech_text_routed(active_scope));
        #[cfg(not(feature = "voice-hub"))]
        let speech_text_routed = false;
        let skydive_speech_text = active && !enable_byok_background && speech_text_routed;
        if active && (enable_byok_background || skydive_speech_text) && let Some(ref app) = loaded_cfg {
            for issue in self.rebind_speech_from_config(app).await {
                tracing::warn!(field = %issue.field, reason = %issue.reason, "Assistant powered on without a configured item");
            }
        }
        if let Some(delivery) = &self.0.delivery {
            if active {
                let (eff_mic, eff_sys) = if let (Some(m), Some(s)) = (mic_mode, system_audio) {
                    (m, s)
                } else {
                    let resolved = loaded_cfg
                        .as_ref()
                        .and_then(|cfg| cfg.resolve_audio_input(None, None, false).ok())
                        .map(|r| r.effective)
                        .unwrap_or_default();
                    (
                        mic_mode.unwrap_or(resolved.mic_mode),
                        system_audio.unwrap_or(resolved.system_audio),
                    )
                };
                delivery
                    .duplex_gate()
                    .set_mic_route_speech_text(speech_text_routed);
                delivery.duplex_gate().set_mic_mode(eff_mic);
                delivery.duplex_gate().set_authorizations(
                    true,
                    eff_mic != kiki_dive_contract::MicMode::Off,
                    eff_sys,
                );
            } else {
                delivery.duplex_gate().set_mic_route_speech_text(false);
                delivery.duplex_gate().set_authorizations(false, false, false);
                delivery.duplex_gate().ptt_release();
                delivery.barge_in_all().await;
                self.revoke_active_delivery_sessions(false);
            }
        }
        let _ = self
            .control()
            .set_speech_text_forward_only(skydive_speech_text)
            .await;
        if let Err(err) = self
            .control()
            .set_assistant_power(active, enable_byok_background)
            .await
        {
            if active {
                // Atomic server-side rollback under `_transition_guard`: if `Owner::resume()`
                // started `listen()` before failing (e.g. `present().await?`), immediately
                // revoke power/watcher/duplex/voice authorizations and stop `Owner::listen()` so
                // an explicit `power_transition_failed` error never leaves the daemon capturing.
                #[cfg(feature = "voice-hub")]
                if let Some(ref rt) = self.0.voice_runtime {
                    rt.set_power_state(false, epoch);
                }
                self.0.power_active.send_replace(false);
                self.0.watcher_active.send_replace(false);
                if let Some(delivery) = &self.0.delivery {
                    delivery.duplex_gate().set_mic_route_speech_text(false);
                    delivery.duplex_gate().set_authorizations(false, false, false);
                    delivery.duplex_gate().ptt_release();
                    delivery.barge_in_all().await;
                    self.revoke_active_delivery_sessions(false);
                }
                let _ = self.control().set_speech_text_forward_only(false).await;
                let _ = self.control().set_assistant_power(false, false).await;
            }
            return Err(err.to_string());
        }
        #[cfg(feature = "voice-hub")]
        if active && let Some(ref rt) = self.0.voice_runtime {
            rt.set_power_state(true, epoch);
        }
        if active && let Some(delivery) = &self.0.delivery {
            delivery.resume_host_authority(self.control().browser_stop_hub().snapshot().epoch);
        }
        Ok(())
    }

    async fn build_assistant_power_state(&self) -> IpcResponse {
        let active = self.is_assistant_power_active();
        let (session_authorized, mic_authorized, system_audio_authorized, gate_speaking) = self
            .0
            .delivery
            .as_ref()
            .map(|d| {
                let g = d.duplex_gate();
                (
                    g.is_session_authorized(),
                    g.is_mic_authorized(),
                    g.is_system_audio_authorized(),
                    g.is_speaking(),
                )
            })
            .unwrap_or((false, false, false, false));
        let owner_rt = self
            .control()
            .assistant_runtime()
            .await
            .unwrap_or_default();
        let watcher_running = self.0.watcher.borrow().is_some()
            && self.is_watcher_power_active()
            && !matches!(
                self.watch_status().state,
                crate::daemon::watch::WatchState::LocalOnly
                    | crate::daemon::watch::WatchState::Unavailable
            );
        let uplink_jobs = self
            .0
            .job
            .try_lock()
            .map(|g| usize::from(g.is_some()))
            .unwrap_or(0);
        let operator_jobs = self
            .0
            .operators
            .try_lock()
            .map(|g| g.active.len())
            .unwrap_or(0);
        let active_jobs = uplink_jobs + operator_jobs;
        IpcResponse::AssistantPowerState {
            active,
            session_authorized,
            mic_authorized,
            system_audio_authorized,
            byok_background_enabled: owner_rt.byok_background_enabled,
            watcher_running,
            speech_listening: owner_rt.speech_listening,
            speaking: gate_speaking || owner_rt.playback_active,
            active_jobs,
        }
    }

    fn apply_ui_pack(&self, pack_id: Option<&str>) -> Result<(), String> {
        self.0
            .config
            .parent()
            .map_or(Ok(()), |dir| self.0.overlay.set_ui_pack(dir, pack_id))
    }

    /// Mounts a model-free `ego.v1` browser backend adapter onto this Form B service.
    ///
    /// Side-effecting browser scripts inherit the daemon's live
    /// [`ExecutionMode`] (`RuntimeSettings.mode`): `dry_run`, `step_confirm`,
    /// and `guide` refuse `BrowserRequest::Run` without
    /// starting `ego-browser`, while read-only `Status` remains available.
    pub fn with_browser(self, adapter: Arc<dyn BrowserServiceAdapter>) -> Self {
        let mode_rx = self.0.settings.subscribe();
        let control = self.control().clone();
        let runtime = BrowserRuntime::new(self.control().browser_stop_hub(), adapter)
            .with_execution_mode_source(move || mode_rx.borrow().mode)
            .with_run_observer(move |running| control.note_browser_run(running));
        let _ = self.0.browser.set(runtime);
        self
    }

    /// Mounts a pre-configured [`BrowserRuntime`] onto this Form B service,
    /// binding it to this daemon's live [`ExecutionMode`].
    pub fn with_browser_runtime(self, runtime: BrowserRuntime) -> Self {
        let mode_rx = self.0.settings.subscribe();
        let control = self.control().clone();
        let runtime = runtime
            .with_execution_mode_source(move || mode_rx.borrow().mode)
            .with_run_observer(move |running| control.note_browser_run(running));
        let _ = self.0.browser.set(runtime);
        self
    }

    /// Apply a `VoiceApply` payload with live cancellation support (called from `ipc.rs` on
    /// client disconnect / abort so slow On-state trial-loads never commit after the caller
    /// left, `B0-3`).
    pub async fn request_voice_apply_cancellable(
        &self,
        payload: kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload,
        cancel: tokio_util::sync::CancellationToken,
    ) -> IpcResponse {
        #[cfg(feature = "voice-hub")]
        if let Some(rt) = &self.0.voice_runtime {
            let applied_slot = payload.slot;
            let rt_apply = Arc::clone(rt);
            let cancel_for_apply = cancel.clone();
            let apply_res = match tokio::task::spawn_blocking(move || {
                rt_apply.apply_selection_cancellable(payload, &cancel_for_apply)
            })
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    return IpcResponse::Error {
                        code: "voice_apply_join_failed".into(),
                        message: "voice apply worker task panicked".into(),
                    };
                }
            };
            return match apply_res {
                Ok(mut res) => {
                    if !cancel.is_cancelled()
                        && res.status != kiki_dive_contract::voice_hub::SelectVoiceStatus::Reverted
                    {
                        let power_active = self.is_assistant_power_active();
                        let active_scope = rt.active_scope();
                        let speech_text = rt.is_speech_text_routed(active_scope);
                        if let Some(delivery) = &self.0.delivery {
                            delivery
                                .duplex_gate()
                                .set_mic_route_speech_text(speech_text && power_active);
                        }
                        if power_active {
                            if active_scope == kiki_dive_contract::voice_hub::VoiceScope::Skydive
                                && !speech_text
                            {
                                let _ = self
                                    .control()
                                    .set_speech_text_forward_only(false)
                                    .await;
                            }
                            if matches!(
                                applied_slot,
                                kiki_dive_contract::voice_hub::VoiceSlot::Asr
                                    | kiki_dive_contract::voice_hub::VoiceSlot::Refiner
                            ) && (active_scope == kiki_dive_contract::voice_hub::VoiceScope::Chat
                                || speech_text)
                            {
                                if let Err(reason) = self.rebind_from_disk().await {
                                    res.error.get_or_insert_with(|| {
                                        kiki_dive_contract::voice_hub::VoiceError::new(
                                            "voice_rebind_failed",
                                            "select",
                                            format!("语音引擎已选好，但未能切换正在进行的监听：{reason}"),
                                            true,
                                        )
                                    });
                                }
                            }
                            if active_scope == kiki_dive_contract::voice_hub::VoiceScope::Skydive
                                && speech_text
                            {
                                let _ = self
                                    .control()
                                    .set_speech_text_forward_only(true)
                                    .await;
                            }
                            if speech_text {
                                let _ = self.control().ensure_speech_listening().await;
                            }
                        }
                    }
                    IpcResponse::VoiceSelectResult(res)
                }
                Err(err) => IpcResponse::VoiceError(err),
            };
        }
        #[cfg(not(feature = "voice-hub"))]
        let _ = (payload, cancel);
        IpcResponse::VoiceError(kiki_dive_contract::voice_hub::VoiceError::new(
            "unsupported_host",
            "select",
            "当前守护服务不支持此引擎",
            false,
        ))
    }

    pub fn capabilities(&self) -> divekit_contract::ServiceCapabilities {
        divekit_contract::ServiceCapabilities {
            ego_v1: self.0.browser.get().is_some(),
            desktop_batch: true,
            observe_view: true,
        }
    }

    pub fn route_info(&self) -> divekit_contract::ResidentRouteInfo {
        self.route().info.clone()
    }

    /// Overrides the sanitized resident route identity advertised over
    /// `CoreIpcResponse::Status` before sharing the server.
    pub fn with_route_info(mut self, mut route: divekit_contract::ResidentRouteInfo) -> Self {
        route.endpoint = route.endpoint.as_deref().and_then(sanitize_endpoint);
        Arc::get_mut(&mut self.0).expect("attach route info before sharing the server");
        self.route().info = route;
        self
    }

    /// Forces `local_only` for this run, regardless of what the file says, and
    /// advertises it in `CoreIpcResponse::Status`.
    pub fn with_local_only(mut self, local_only: bool) -> Self {
        let resident =
            Arc::get_mut(&mut self.0).expect("attach local_only before sharing the server");
        resident.force_local_only = local_only;
        self.route().info.local_only = local_only;
        self
    }

    /// Attach the local operator's recorder before cloning the server.
    pub fn with_recording(mut self, controller: RecordingController) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach recording before sharing the server")
            .recording = Some(controller);
        self
    }

    /// Record whether the on-screen overlay came up. Not called when none was wanted.
    pub fn with_hud_outcome(self, outcome: Result<(), String>) -> Self {
        let _ = self.0.hud.set(outcome);
        self
    }

    fn hud_status(&self) -> IpcResponse {
        let outcome = self.0.hud.get();
        IpcResponse::HudStatus {
            available: matches!(outcome, Some(Ok(()))),
            reason: outcome.and_then(|outcome| outcome.as_ref().err().cloned()),
        }
    }

    pub fn with_watcher(mut self, watcher: Watcher) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach watcher before sharing the server")
            .watcher
            .send_replace(Some(Arc::new(watcher)));
        self
    }

    /// Lets a changed `[watch]` section take effect without a restart.
    pub fn with_watcher_factory(
        mut self,
        factory: impl Fn(&AppConfig) -> Result<Option<Watcher>, String> + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach watcher factory before sharing the server")
            .watcher_factory = Some(Arc::new(factory));
        self
    }

    /// Stop the running watcher, if any, and run `watcher` in its place.
    pub fn replace_watcher(&self, watcher: Option<Watcher>) {
        self.0.watcher.send_replace(watcher.map(Arc::new));
    }

    pub fn with_voice_device(mut self, audio: Arc<dyn crate::audio::AudioBackend>) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach voice device before sharing the server")
            .voice_device = std::sync::Mutex::new(Some(audio));
        self
    }

    pub fn with_delivery(
        mut self,
        delivery: Arc<crate::delivery::UserMessageDeliveryService>,
    ) -> Self {
        let port: Arc<dyn cua_brain::catalog::DeliveryPort> =
            Arc::new(crate::delivery::ArcDeliveryPort(Arc::clone(&delivery)));
        let bound_sessions = Arc::clone(&self.0.delivery_bound_sessions);
        let revoked_sessions = Arc::clone(&self.0.delivery_revoked_sessions);
        let del_for_stop = Arc::clone(&delivery);
        // Sync current host epoch into delivery service and bind a 0 ms synchronous
        // stop listener on BrowserStopHub.
        // Only true latched emergency stop (`latched == true`) revokes all bound sessions
        // and latches AudioDuplexGate; non-latched rotations bump playback generation
        // without wiping unrelated bound sessions or permanently locking the gate.
        let initial_epoch = self.control().browser_stop_hub().snapshot().epoch;
        delivery.resume_host_authority(initial_epoch);
        self.control().browser_stop_hub().register_stop_listener(Arc::new(
            move |new_epoch, latched| {
                if latched {
                    let mut bound = bound_sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let mut revoked = revoked_sessions.lock().unwrap_or_else(|e| e.into_inner());
                    for (sid, _) in std::mem::take(&mut *bound) {
                        revoked.insert(sid);
                    }
                }
                del_for_stop.latch_host_stop(new_epoch, latched);
            },
        ));
        let resident =
            Arc::get_mut(&mut self.0).expect("attach delivery service before sharing the server");
        #[cfg(feature = "voice-hub")]
        if let Some(ref rt) = resident.voice_runtime {
            let del_for_unload = Arc::clone(&delivery);
            rt.set_slot_unload_hook(Arc::new(move |_scope, slot| {
                if slot == kiki_dive_contract::voice_hub::VoiceSlot::Tts {
                    del_for_unload.barge_in_all_sync();
                }
            }));
        }
        resident.delivery = Some(delivery);
        resident.delivery_port = Some(port);
        self
    }

    pub fn delivery(&self) -> Option<&Arc<crate::delivery::UserMessageDeliveryService>> {
        self.0.delivery.as_ref()
    }

    pub fn delivery_catalog(&self) -> &Arc<cua_brain::catalog::DiveToolCatalog> {
        &self.0.delivery_catalog
    }

    /// Explicitly bind a host-authorized session grant for Form B delivery tools.
    /// Unbound sessions cannot self-mint root or delivery capabilities via submit strings.
    pub fn bind_delivery_session(
        &self,
        session_id: impl Into<String>,
        channel: cua_brain::catalog::ToolChannel,
        is_root_session: bool,
        capabilities: BTreeSet<cua_brain::catalog::ToolCapability>,
    ) -> Result<DeliverySessionGrant, &'static str> {
        let Some(delivery) = &self.0.delivery else {
            return Err("delivery_unavailable");
        };
        if delivery.is_stopped_latched() {
            return Err("closed");
        }
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            return Err("invalid_request");
        }
        let grant = DeliverySessionGrant {
            session_id: session_id.clone(),
            channel,
            capabilities,
            is_root_session,
            epoch: delivery.authority_epoch(),
        };
        self.0
            .delivery_revoked_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session_id);
        self.0
            .delivery_bound_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, grant.clone());
        Ok(grant)
    }

    fn revoke_active_delivery_sessions(&self, latched: bool) {
        {
            let mut bound = self
                .0
                .delivery_bound_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut revoked = self
                .0
                .delivery_revoked_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (sid, _) in std::mem::take(&mut *bound) {
                revoked.insert(sid);
            }
        }
        if let Some(delivery) = &self.0.delivery {
            let epoch = self.control().browser_stop_hub().snapshot().epoch;
            delivery.latch_host_stop(epoch, latched);
        }
    }

    fn invoke_delivery_tool<'a>(
        &'a self,
        wire_name: &'a str,
        session_id: String,
        task_id: String,
        input_segment_id: String,
        call_key: String,
        args: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + 'a>> {
        Box::pin(async move {
            let delivery = self
                .0
                .delivery
                .as_ref()
                .ok_or(Failure::Invalid("delivery_unavailable"))?;
            let port = self
                .0
                .delivery_port
                .clone()
                .ok_or(Failure::Invalid("delivery_unavailable"))?;

            // Host-side session revocation & E-stop authority check before entering catalog.
            let is_session_revoked = self
                .0
                .delivery_revoked_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&session_id);
            if is_session_revoked || delivery.is_stopped_latched() {
                return Ok(IpcResponse::Error {
                    code: "closed".into(),
                    message: format!("session '{session_id}' delivery authority revoked"),
                });
            }

            // Resolve the real host-bound session grant (NEVER self-mint Zenpi/HostDelivery/root).
            let grant = self
                .0
                .delivery_bound_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session_id)
                .cloned();
            let Some(grant) = grant else {
                return Ok(IpcResponse::Error {
                    code: "not_authorized".into(),
                    message: format!(
                        "session '{session_id}' is not bound to an active host delivery grant"
                    ),
                });
            };
            if grant.epoch != delivery.authority_epoch() {
                return Ok(IpcResponse::Error {
                    code: "closed".into(),
                    message: format!(
                        "session '{session_id}' delivery grant epoch {} {DELIVERY_SUPERSEDED} {}",
                        grant.epoch.0,
                        delivery.authority_epoch().0
                    ),
                });
            }

            let scope_epoch = grant.epoch;
            let view = self
                .0
                .delivery_catalog
                .freeze_view(&cua_brain::catalog::ViewFilter {
                    channel: grant.channel,
                    device_capabilities: grant.capabilities.clone(),
                    user_grants: grant.capabilities.clone(),
                    is_root_session: grant.is_root_session,
                });

            let rev_set = Arc::clone(&self.0.delivery_revoked_sessions);
            let del_check = Arc::clone(delivery);
            let sid_check = session_id.clone();
            let scope = cua_brain::catalog::InvocationScope::new(
                session_id.clone(),
                task_id,
                input_segment_id,
                call_key,
                grant.channel,
                scope_epoch,
                grant.is_root_session,
                grant.capabilities,
                delivery.effective_config(),
                self.0.cancel.child_token(),
                Some(port),
            )
            .with_live_revocation_check(Arc::new(move || {
                del_check.is_stopped_latched()
                    || del_check.authority_epoch() != scope_epoch
                    || rev_set
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(&sid_check)
            }));

            match view.invoke(wire_name, &scope, args).await {
                Ok(_) => {
                    let Some(accepted) = scope.take_delivery_receipt() else {
                        return Ok(IpcResponse::Error {
                            code: "internal".into(),
                            message: "delivery tool completed without authoritative receipt".into(),
                        });
                    };
                    Ok(IpcResponse::DeliveryAccepted {
                        id: accepted.id,
                        wants_stop: accepted.wants_stop,
                    })
                }
                Err(err) => Ok(IpcResponse::Error {
                    code: err.code().to_owned(),
                    message: err.to_string(),
                }),
            }
        })
    }

    pub fn with_uplink_route(
        mut self,
        name: impl Into<String>,
        kind: UplinkKind,
        adapter: Arc<dyn UplinkAdaptor>,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach uplink route before sharing the server")
            .routes
            .insert(name.into(), (kind, adapter));
        self
    }

    fn watch_status(&self) -> WatchStatus {
        self.0
            .watcher
            .borrow()
            .as_deref()
            .map_or_else(Default::default, Watcher::status)
    }

    pub fn instance(&self) -> &InstanceMetadata {
        &self.0.instance
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.0.cancel.clone()
    }

    /// Expose the single resident `UserMessageDeliveryService` (and its shared
    /// `AudioDuplexGate`) for in-process hosts such as the desktop shell.
    pub fn delivery_service(&self) -> Option<Arc<crate::delivery::UserMessageDeliveryService>> {
        self.0.delivery.clone()
    }
    pub fn settings(&self) -> watch::Receiver<RuntimeSettings> {
        self.0.settings.subscribe()
    }
    pub fn host(&self) -> &LocalHost {
        &self.0.host
    }
    pub fn control(&self) -> &ControlHandle {
        self.0.host.control()
    }

    pub fn browser_runtime(&self) -> Option<&crate::control::BrowserRuntime> {
        self.0.browser.get()
    }

    async fn acquire_grant(&self, owner: GrantOwner) -> Result<GrantGuard, Failure> {
        match self.control().acquire_grant(owner, None).await? {
            Ok(lease) => Ok(GrantGuard {
                id: lease.id,
                control: self.control().clone(),
            }),
            Err(holder) => Err(Failure::Busy(holder)),
        }
    }

    pub fn run_background(&self) -> tokio::task::JoinHandle<()> {
        let server = self.clone();
        let mut actions =
            futures::stream::select(self.0.overlay.panel_actions(), self.0.tray.actions());
        let mut tray_avail = self.0.tray.availability();
        let mut watch_tray = true;
        let mut events = self.0.overlay.events();
        let mut recording = self
            .0
            .recording
            .as_ref()
            .map(RecordingController::subscribe);
        tokio::spawn(async move {
            let Ok(mut changes) = server.control().events().await else {
                server.0.cancel.cancel();
                server.shutdown().await;
                return;
            };
            server
                .0
                .overlay
                .set_tray_availability(*tray_avail.borrow_and_update());
            let mut watchers = server.0.watcher.subscribe();
            let mut watched: Option<watch::Receiver<WatchStatus>> = None;
            let mut watcher_stop = CancellationToken::new();
            let mut worker: Option<tokio::task::JoinHandle<()>> = None;
            watchers.mark_changed();
            server.refresh_panel().await;
            loop {
                tokio::select! {
                    biased;
                    _ = server.0.cancel.cancelled() => break,
                    Some(action) = actions.next() => {
                        let urgent = matches!(action, PanelAction::Stop | PanelAction::Pause | PanelAction::Quit | PanelAction::TogglePanel);
                        let target = server.clone();
                        let dispatch = async move {
                            if let IpcResponse::Error {code, ..} = target.panel_action(action).await {
                                tracing::warn!(%code, "Panel action failed");
                            }
                        };
                        if urgent {
                            dispatch.await;
                        } else {
                            tokio::spawn(dispatch);
                        }
                    }
                    res = tray_avail.changed(), if watch_tray => match res {
                        Ok(()) => {
                            server
                                .0
                                .overlay
                                .set_tray_availability(*tray_avail.borrow_and_update());
                        }
                        Err(_) => watch_tray = false,
                    },
                    Some(Ok(event)) = events.next() => server.permission_event(event).await,
                    Ok(()) = async { match recording.as_mut() { Some(rx) => rx.changed().await, None => std::future::pending().await } }, if recording.is_some() => {
                        // Elapsed time changes every second. Reuse the trace and skin list.
                        server.publish_panel(None);
                    }
                    Ok(()) = watchers.changed() => {
                        watcher_stop.cancel();
                        watcher_stop = server.0.cancel.child_token();
                        let next = watchers.borrow_and_update().clone();
                        watched = next.as_deref().map(Watcher::subscribe);
                        let (previous, stop) = (worker.take(), watcher_stop.clone());
                        // One watcher at a time: both would hide the HUD to capture.
                        worker = Some(tokio::spawn(async move {
                            if let Some(previous) = previous {
                                let _ = previous.await;
                            }
                            if let Some(next) = next {
                                next.run(stop).await;
                            }
                        }));
                        server.publish_panel(None);
                    }
                    Ok(()) = async { match watched.as_mut() { Some(rx) => rx.changed().await, None => std::future::pending().await } }, if watched.is_some() => {
                        server.publish_panel(None);
                    }
                    change = changes.recv() => match change {
                        Ok(crate::control::SessionEvent::State(state)) => {
                            let host_state_hook = server
                                .0
                                .on_host_session_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(hook) = host_state_hook {
                                hook(state);
                            }
                            let res = match state {
                                SessionState::Paused => {
                                    // Local human takeover only cancels tasks touching Local;
                                    // parallel phone/remote tasks keep running undisturbed.
                                    Some(server.cancel_local_with_reason(OperatorCancelReason::HumanTakeover).await)
                                }
                                SessionState::Terminated => {
                                    // H5: Only genuine physical E-stop halts everything across all devices;
                                    // normal session_stop / API stop only cancels Local tasks and never
                                    // misclassifies as physical EmergencyStop or kills phone/PVE tasks.
                                    if server.control().last_stop_was_physical_estop()
                                        || server.0.domain_arbiter.is_emergency_latched()
                                    {
                                        Some(server.cancel_all_with_reason(OperatorCancelReason::EmergencyStop).await)
                                    } else {
                                        Some(server.cancel_local_with_reason(OperatorCancelReason::SessionStopped).await)
                                    }
                                }
                                _ => None,
                            };
                            if let Some(Err(e)) = res {
                                tracing::error!(?e, "Failed to cancel active job");
                            }
                            server.refresh_panel().await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => server.0.cancel.cancel(),
                        _ => {}
                    }
                }
            }
            server.shutdown().await;
            if let Some(worker) = worker
                && let Err(e) = worker.await
            {
                tracing::warn!(%e, "Watcher stopped unexpectedly");
            }
        })
    }

    async fn shutdown(&self) {
        // Revoke authority and release synthetic inputs before waiting for the encoder.
        self.revoke_active_delivery_sessions(false);
        if let Err(e) = self.control().stop().await {
            tracing::error!(?e, "Host shutdown control stop failed");
        }
        if let Err(e) = self
            .cancel_all_with_reason(OperatorCancelReason::SessionStopped)
            .await
        {
            tracing::error!(?e, "Host shutdown task cancellation failed");
        }
        self.0.overlay.cancel_visual_replay();
        if let Some(recording) = &self.0.recording {
            recording.shutdown().await;
        }
    }

    fn voice_device(&self) -> Option<AudioDevice> {
        self.0
            .voice_device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Read the settings file. `Ok(None)` means it does not exist yet; an
    /// unreadable file is an error and must never stand in for defaults.
    async fn read_config(&self) -> Result<Option<crate::config::LoadedConfig>, String> {
        let path = self.0.config.clone();
        tokio::task::spawn_blocking(move || {
            load_readable_config_from_path(&path)
                .map(|opt| opt.map(|(loaded, _, _)| loaded))
                .map_err(|e| format!("无法读取配置文件：{e}"))
        })
        .await
        .unwrap_or_else(|_| Err("读取配置文件的任务异常中断".to_owned()))
    }

    /// [`Self::read_config`] for hot applies. As at startup, nothing saved yet
    /// means the defaults.
    async fn read_saved_config(&self) -> Result<AppConfig, String> {
        let loaded = self.read_config().await?;
        Ok(loaded.map_or_else(AppConfig::default, |loaded| loaded.config))
    }

    fn route(&self) -> std::sync::MutexGuard<'_, ActiveRoute> {
        self.0.route.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn in_force(&self) -> std::sync::MutexGuard<'_, AppConfig> {
        self.0.in_force.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn status(&self) -> Result<DaemonStatus, Failure> {
        let (config_issues, config_error) = match self.read_config().await {
            Ok(Some(loaded)) => {
                if let Some(recording) = &self.0.recording {
                    recording.update_settings(loaded.config.recording);
                }
                (loaded.invalid_fields, None)
            }
            Ok(None) => (Vec::new(), None),
            Err(error) => (Vec::new(), Some(error)),
        };
        // A job releases its grant before unlocking the job slot.
        let job = self.0.job.lock().await;
        let operators = self.0.operators.lock().await;
        let active_operator_count = operators.active.len();
        drop(operators);
        let session = self.0.host.status().await?;
        let grant_owner = session.grant_owner;
        let has_operator = self.0.operator_runner.is_some();
        let device = self.device_ipc_info();
        Ok(DaemonStatus {
            lifecycle_mode: if self.0.managed.get().is_some() {
                LifecycleMode::Managed
            } else {
                LifecycleMode::Standalone
            },
            device_owner_mode: device.as_ref().map(|d| d.owner_mode),
            authoritative_device_runtime_instance: device.as_ref().map(|d| d.runtime_instance_id.clone()),
            session,
            grant_owner,
            settings: self.0.settings.borrow().clone(),
            active_route: self.route().name.clone(),
            active_jobs: usize::from(job.is_some()) + active_operator_count,
            permission_pending: job.as_ref().is_some_and(Job::has_pending_permission),
            instance: Some(self.instance().clone()),
            recording: self
                .0
                .recording
                .as_ref()
                .map_or_else(Default::default, RecordingController::status),
            watch: self.watch_status(),
            voice_device: self
                .voice_device()
                .map_or_else(Default::default, |a| a.voice_device_state()),
            config_issues,
            config_error,
            operator_version: has_operator.then_some(OPERATOR_PROTOCOL_VERSION),
            operator_versions: if has_operator {
                OPERATOR_SUPPORTED_VERSIONS.to_vec()
            } else {
                Vec::new()
            },
            operator_capabilities: if has_operator {
                vec![
                    "discover".into(),
                    "concurrent_resources".into(),
                    "managed_browser_owner.v1".into(),
                    "v2_predicates".into(),
                    "sessions".into(),
                    "queue_steer".into(),
                    "paused_human".into(),
                    "inspect".into(),
                    "chunked_artifacts".into(),
                    "wait".into(),
                    "nonblocking_mcp".into(),
                ].into_iter().chain(cua_brain::turn_engine::turn_engine_available()
                    .then(|| "byok_cross_target".into())).collect()
            } else {
                Vec::new()
            },
            config_path: Some(self.0.config.to_string_lossy().into_owned()),
            device_ipc_endpoint: device.as_ref().map(|i| i.endpoint.clone()),
            device_protocol_version: device.as_ref().map(|i| i.protocol_version),
            device_capabilities: {
                let provider = self
                    .0
                    .device_capabilities_provider
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(p) = provider {
                    p()
                } else {
                    device.as_ref()
                        .map(|i| i.capabilities.clone())
                        .unwrap_or_default()
                }
            },
            runtime_instance_id: device.map(|i| i.runtime_instance_id),
            host_kind: self.host_identity().map(|i| i.host_kind),
            host_exe: self.host_identity().and_then(|i| i.host_exe),
            build_version: self.host_identity().and_then(|i| i.build_version),
        })
    }
    async fn refresh_panel(&self) {
        if let Ok(s) = self.status().await {
            let ledger = self.0.ledger.clone();
            let root = self.0.root.clone();
            let (last_trace, available_skins) = tokio::task::spawn_blocking(move || {
                let last = ledger.latest_spatial_trace(7).unwrap_or_else(|e| {
                    tracing::warn!(%e, "Cannot read replay history");
                    None
                });
                let skins = SkinCatalog::new(&root)
                    .and_then(|cat| cat.list_skins())
                    .unwrap_or_else(|e| {
                        tracing::warn!(%e, "Cannot list skins");
                        Vec::new()
                    });
                (last, skins)
            })
            .await
            .unwrap_or_else(|e| {
                tracing::error!(%e, "Panel refresh aborted");
                Default::default()
            });
            self.publish_panel(Some(QuickPanel {
                active_route: s.active_route,
                active_jobs: s.active_jobs,
                permission_pending: s.permission_pending,
                session_state: Some(s.session.state),
                available_skins,
                last_trace,
                settings: s.settings,
                recording: s.recording,
                watch: s.watch,
                uplink_progress: None,
            }));
        }
    }

    fn publish_panel(&self, refreshed: Option<QuickPanel>) {
        let mut panel = self.0.panel.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(refreshed) = refreshed {
            *panel = refreshed;
        }
        // A full refresh may have waited for disk I/O while live data changed.
        panel.uplink_progress = self.latest_progress();
        panel.watch = self.watch_status();
        if let Some(recording) = &self.0.recording {
            panel.recording = recording.status();
        }
        if let Err(e) = self.0.tray.update(panel.clone()) {
            tracing::warn!(%e, "Tray update failed");
        }
        self.0.overlay.set_quick_panel(panel.clone());
    }

    /// Normal local session stop (invoked by MCP `session_stop` / `IpcRequest::Stop`).
    ///
    /// H5: Stops only the local desktop session and local-writing tasks; NEVER latches
    /// physical emergency stop or kills independent phone / PVE / remote tasks.
    async fn stop(&self) -> Result<(), Failure> {
        self.revoke_active_delivery_sessions(false);
        let stopped = self.control().stop().await;
        self.cancel_local_with_reason(OperatorCancelReason::SessionStopped)
            .await?;
        self.0.overlay.cancel_visual_replay();
        stopped.map_err(Into::into)
    }

    /// Origin is chosen by an in-process caller. Wire prompts are always CLI.
    pub async fn prompt(&self, owner: GrantOwner, text: String) -> IpcResponse {
        self.run_prompt(owner, text)
            .await
            .unwrap_or_else(Into::into)
    }
    async fn run_prompt(&self, owner: GrantOwner, text: String) -> Response {
        if self.attached_device_owner() {
            return Err(Failure::Invalid(ATTACHED_WRITE));
        }
        let origin = match owner {
            GrantOwner::Cli => CommandOrigin::Cli,
            GrantOwner::Tui => CommandOrigin::Tui,
            GrantOwner::Voice if self.0.settings.borrow().muted => {
                return Err(Failure::Invalid("muted"));
            }
            GrantOwner::Voice => CommandOrigin::CommittedSpeech,
            _ => return Err(Failure::Invalid("invalid_origin")),
        };
        if text.trim().is_empty() {
            return Err(Failure::Invalid("empty_prompt"));
        }
        let grant = self.acquire_grant(owner).await?;
        let control = self.control().clone();
        match control.status().await?.state {
            SessionState::Paused | SessionState::Terminated => {
                return Err(Failure::Invalid("blocked"));
            }
            SessionState::Running | SessionState::Reviewing | SessionState::Editing => {
                return Err(Failure::Invalid("session_busy"));
            }
            _ => {}
        }
        // Disconnecting a client must not release ownership of an executing turn.
        let outcome = tokio::spawn(async move {
            let _grant = grant;
            control.command_with_origin(origin, text).await
        })
        .await
        .map_err(|_| Failure::Invalid("command_aborted"))??;
        self.0.overlay.set_companion_outcome(outcome);
        Ok(IpcResponse::CommandOutcome(outcome))
    }

    pub async fn request(&self, request: IpcRequest) -> IpcResponse {
        self.dispatch(request).await.unwrap_or_else(Into::into)
    }

    async fn borrow_operator_domain(
        &self,
        holder: &divekit_contract::ClientIdentity,
        peer_pid: Option<u32>,
        domains: &[divekit_contract::PhysicalDomainKey],
    ) -> Option<divekit_contract::ArbiterCancelToken> {
        // Only the transport knows the peer PID. A client-supplied PID or task UUID alone
        // is not proof that the request came from this daemon's running engine.
        if peer_pid != Some(std::process::id())
            || holder.pid != peer_pid
            || holder.owner != GrantOwner::Cli
        {
            return None;
        }
        let task = JobRef(holder.client_id.strip_prefix("operator:")?.parse().ok()?);
        let ops = self.0.operators.lock().await;
        let job = ops.active.get(&task)?;
        if job.cancelling || job.cancel.is_cancelled() {
            return None;
        }
        job.domain_guard
            .as_ref()?
            .borrow_for_operator(&holder.client_id, domains)
    }

    fn track_core_lease(
        &self,
        lease: &divekit_contract::LeaseToken,
        domain: jobs::CoreLeaseDomain,
    ) -> bool {
        let borrowed = match &domain {
            jobs::CoreLeaseDomain::Operator(token) => Some(token.clone()),
            jobs::CoreLeaseDomain::Owned(_) => None,
        };
        let id = lease.lease_id;
        self.0
            .core_lease_domains
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, domain);
        let Some(token) = borrowed else { return true };

        // Release even TTL-less inner leases when the exact outer grant ends. Register
        // after insertion: on_cancel fires inline if revocation raced Core admission.
        let weak = Arc::downgrade(&self.0);
        let rt = tokio::runtime::Handle::current();
        let holder = lease.holder.clone();
        token.on_cancel(move || {
            let Some(resident) = weak.upgrade() else { return };
            let removed = resident
                .core_lease_domains
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if removed.is_some() {
                rt.spawn(async move {
                    let _ = DaemonServer(resident).control().release_lease(id, holder).await;
                });
            }
        });
        !token.is_cancelled()
    }

    fn core_lease_valid(&self, id: divekit_contract::GrantId, peer_pid: Option<u32>) -> bool {
        self.0
            .core_lease_domains
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .is_some_and(|domain| domain.valid_for_peer(peer_pid))
    }

    /// Dispatches a model-free `CoreIpcRequest` directly onto this server's
    /// single production `Owner`, sharing `Authority`, `CoexistencePolicy`,
    /// execution queue, and `DesktopCore` with Form B clients.
    pub async fn core_request(
        &self,
        request: divekit_contract::CoreIpcRequest,
    ) -> divekit_contract::CoreIpcResponse {
        self.core_request_with_peer_pid(request, None).await
    }

    pub(crate) async fn core_request_with_peer_pid(
        &self,
        request: divekit_contract::CoreIpcRequest,
        peer_pid: Option<u32>,
    ) -> divekit_contract::CoreIpcResponse {
        use divekit_contract::{
            CoreIpcRequest, CoreIpcResponse, ExecutionReceipt, IpcErrorCode,
        };
        let _lease = if !matches!(request, CoreIpcRequest::Status) {
            match self.keep_alive() {
                Ok(lease) => lease,
                Err(err) => return CoreIpcResponse::Error {
                    code: IpcErrorCode::ControlUnavailable, message: err.to_string(),
                },
            }
        } else {
            None
        };
        let control = self.control();
        let writes_device = match &request {
            CoreIpcRequest::AcquireLease { .. } => true,
            CoreIpcRequest::Submit { action, .. } => !matches!(action, divekit_contract::CoreAction::Stop),
            CoreIpcRequest::DesktopDirect { request, .. } => crate::control::desktop_ops::direct_is_mutating(request),
            _ => false,
        };
        if writes_device && self.attached_device_owner() {
            return CoreIpcResponse::Error {
                code: IpcErrorCode::Blocked,
                message: ATTACHED_WRITE.into(),
            };
        }
        match request {
            CoreIpcRequest::Status => {
                let session = match control.status().await {
                    Ok(session) => session,
                    Err(error) => return form_b_control_error_to_core(error),
                };
                let coexistence = match control.coexistence_policy().await {
                    Ok(policy) => policy,
                    Err(error) => return form_b_control_error_to_core(error),
                };
                CoreIpcResponse::Status {
                    session,
                    coexistence,
                    instance: self.instance().clone(),
                    capabilities: self.capabilities(),
                    route: Some(self.route_info()),
                }
            }
            CoreIpcRequest::ListMonitors => match control.display_topology().await {
                Ok(topology) => CoreIpcResponse::Monitors(topology),
                Err(error) => form_b_control_error_to_core(error),
            },
            CoreIpcRequest::Observe(capture) => {
                let before = control.boundary_snapshot();
                match self.0.host.observe(capture, None).await {
                    Ok(obs) => {
                        let after = control.boundary_snapshot();
                        // H6: Only reject on genuine session/generation reset; read-only
                        // observations remain allowed across Paused / Terminated / Editing.
                        if after.session_id != before.session_id
                            || after.generation_id != before.generation_id
                        {
                            CoreIpcResponse::Error {
                                code: IpcErrorCode::Blocked,
                                message: "Observation superseded by session reset".into(),
                            }
                        } else {
                            CoreIpcResponse::Observation {
                                observation_id: obs.observation_id,
                                bounds: obs.bounds.into(),
                                image: obs.image,
                                monitors: obs.monitors.into_iter().map(Into::into).collect(),
                                active_window: obs.active_window.map(Into::into),
                                pointer: obs.pointer.map(Into::into),
                            }
                        }
                    }
                    Err(error) => form_b_host_error_to_core(error),
                }
            }
            CoreIpcRequest::ObservePassive(capture) => {
                let obs = match control.observe_passive(capture).await {
                    Ok(obs) => obs,
                    Err(error) => return form_b_control_error_to_core(error),
                };
                let frame = obs.frame.clone();
                let encoded = tokio::task::spawn_blocking(move || {
                    divekit_frame::encode_jpeg_rgba(
                        frame.as_ref(),
                        divekit_contract::DEFAULT_JPEG_QUALITY,
                        divekit_contract::JpegSubsampling::S444,
                    )
                })
                .await;
                match encoded {
                    Ok(Ok(image)) => CoreIpcResponse::Observation {
                        observation_id: obs.observation_id,
                        bounds: obs.bounds.into(),
                        image,
                        monitors: obs.monitors.into_iter().map(Into::into).collect(),
                        active_window: obs.active_window.map(Into::into),
                        pointer: obs.pointer.map(Into::into),
                    },
                    Ok(Err(error)) => CoreIpcResponse::Error {
                        code: IpcErrorCode::ControlUnavailable,
                        message: format!("JPEG encode failed: {error}"),
                    },
                    Err(error) => CoreIpcResponse::Error {
                        code: IpcErrorCode::ControlUnavailable,
                        message: format!("Capture encode task aborted: {error}"),
                    },
                }
            }
            CoreIpcRequest::ObserveView(req) => match control.observe_view(req).await {
                Ok((meta, image)) => CoreIpcResponse::ObservationView { meta, image },
                Err(error) => form_b_control_error_to_core(error),
            },
            CoreIpcRequest::DesktopDirectCapabilities => {
                CoreIpcResponse::DesktopDirectCapabilities(control.desktop_direct_capabilities())
            }
            CoreIpcRequest::DesktopDirect {
                lease,
                envelope,
                request,
            } => {
                // Single physical write authority: mutating DesktopDirect calls MUST
                // either ride on a lease already admitted into `domain_arbiter` or
                // acquire a transient `Local` write guard from `domain_arbiter`.
                let _transient_guard = if crate::control::desktop_ops::direct_is_mutating(&request) {
                    let already_admitted = lease
                        .as_ref()
                        .is_some_and(|l| self.core_lease_valid(l.lease_id, peer_pid));
                    if !already_admitted
                        && lease.as_ref().is_some_and(|l| l.holder.client_id.starts_with("operator:"))
                    {
                        return CoreIpcResponse::Error {
                            code: IpcErrorCode::LeaseInvalid,
                            message: "Operator lease is not active for this peer".into(),
                        };
                    }
                    if !already_admitted {
                        let holder = match lease.as_ref() {
                            Some(l) => format!("core-direct:{}", l.holder.client_id),
                            None => "core-direct:anonymous".to_owned(),
                        };
                        match self
                            .try_acquire_domain_with_reclaim(
                                &holder,
                                &[divekit_contract::DomainReservation::write(
                                    divekit_contract::PhysicalDomainKey::Local,
                                )],
                            )
                            .await
                        {
                            Ok(receipt) => Some(jobs::DomainGrantGuard::new(
                                receipt.grant_id,
                                holder,
                                vec![divekit_contract::PhysicalDomainKey::Local],
                                Arc::clone(&self.0.domain_arbiter),
                            )),
                            Err(_) => {
                                return CoreIpcResponse::Busy {
                                    owner: GrantOwner::Cli,
                                };
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                match control.desktop_direct(lease, envelope, request).await {
                    Ok(response) => CoreIpcResponse::DesktopDirect(response),
                    Err(error) => form_b_control_error_to_core(error),
                }
            }
            CoreIpcRequest::AcquireLease {
                holder,
                domain,
                ttl_ms,
            } => {
                // Single physical write authority: reserve physical domain(s) in the
                // shared `DomainArbiter` BEFORE granting a Core lease.
                let mut domains = divekit_contract::canonical_domains_for_target(domain.as_str());
                if domains.is_empty() {
                    domains.push(divekit_contract::PhysicalDomainKey::Local);
                }
                let domain_guard = if holder.client_id.starts_with("operator:") {
                    let Some(token) = self.borrow_operator_domain(&holder, peer_pid, &domains).await else {
                        return CoreIpcResponse::Busy { owner: GrantOwner::Cli };
                    };
                    jobs::CoreLeaseDomain::Operator(token)
                } else {
                    let reservations: Vec<_> = domains
                        .iter()
                        .cloned()
                        .map(divekit_contract::DomainReservation::write)
                        .collect();
                    let owner = format!("core:{}", holder.client_id);
                    let Ok(receipt) = self.try_acquire_domain_with_reclaim(&owner, &reservations).await else {
                        return CoreIpcResponse::Busy { owner: GrantOwner::Cli };
                    };
                    jobs::CoreLeaseDomain::Owned(jobs::DomainGrantGuard::new(
                        receipt.grant_id,
                        owner,
                        domains,
                        Arc::clone(&self.0.domain_arbiter),
                    ))
                };
                match control
                    .acquire_lease_with_peer_pid(
                        holder,
                        domain,
                        ttl_ms.map(std::time::Duration::from_millis),
                        peer_pid,
                    )
                    .await
                {
                    Ok(Ok(lease)) => {
                        if self.track_core_lease(&lease, domain_guard) {
                            CoreIpcResponse::LeaseGranted(lease)
                        } else {
                            CoreIpcResponse::Error {
                                code: IpcErrorCode::LeaseInvalid,
                                message: "Operator grant was revoked during lease acquisition".into(),
                            }
                        }
                    }
                    Ok(Err(owner)) => CoreIpcResponse::Busy { owner },
                    Err(error) => form_b_control_error_to_core(error),
                }
            }
            CoreIpcRequest::ReleaseLease { lease_id, holder } => {
                if holder.client_id.starts_with("operator:") && peer_pid != Some(std::process::id()) {
                    return CoreIpcResponse::Error {
                        code: IpcErrorCode::LeaseInvalid,
                        message: "Operator lease belongs to another peer".into(),
                    };
                }
                // F01: Validate and release in Core FIRST. Only remove/drop the shared
                // physical domain guard when Core genuinely released the lease (never on
                // holder_mismatch or lease_invalid).
                match control.release_lease(lease_id, holder).await {
                    Ok(true) => {
                        let released_domain = self
                            .0
                            .core_lease_domains
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&lease_id);
                        drop(released_domain);
                        CoreIpcResponse::LeaseReleased
                    }
                    Ok(false) => CoreIpcResponse::Error {
                        code: IpcErrorCode::LeaseInvalid,
                        message: "Lease is not active or was already released".into(),
                    },
                    Err(error) => form_b_control_error_to_core(error),
                }
            }
            CoreIpcRequest::Submit {
                lease,
                envelope,
                action,
            } => {
                if !matches!(action, divekit_contract::CoreAction::Stop) {
                    let still_valid = self.core_lease_valid(lease.lease_id, peer_pid);
                    if !still_valid {
                        return CoreIpcResponse::Error {
                            code: IpcErrorCode::LeaseInvalid,
                            message: "Lease is not active or was revoked by shared domain arbiter"
                                .into(),
                        };
                    }
                }
                match control.submit_core_with_lease(lease, envelope, action).await {
                Ok(crate::control::ResultMsg::Executed { receipt, timings }) => {
                    CoreIpcResponse::Submitted {
                        receipt: ExecutionReceipt {
                            observation_id: receipt.observation_id,
                            queued_ms: u64::try_from(timings.queued.as_millis())
                                .unwrap_or(u64::MAX),
                            grounding_ms: timings.grounding.map(|d| {
                                u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
                            }),
                            execution_ms: u64::try_from(timings.execution.as_millis())
                                .unwrap_or(u64::MAX),
                        },
                    }
                }
                Ok(crate::control::ResultMsg::Verified(v)) => CoreIpcResponse::Submitted {
                    receipt: ExecutionReceipt {
                        observation_id: v.observation_id,
                        queued_ms: 0,
                        grounding_ms: None,
                        execution_ms: u64::try_from(v.elapsed.as_millis()).unwrap_or(u64::MAX),
                    },
                },
                Ok(crate::control::ResultMsg::AppliedUnverified { receipt, .. }) => {
                    CoreIpcResponse::Submitted {
                        receipt: ExecutionReceipt {
                            observation_id: receipt.observation_id,
                            queued_ms: 0,
                            grounding_ms: None,
                            execution_ms: u64::try_from(
                                receipt
                                    .completed_at
                                    .saturating_duration_since(receipt.started_at)
                                    .as_millis(),
                            )
                            .unwrap_or(u64::MAX),
                        },
                    }
                }
                Ok(crate::control::ResultMsg::Planned { observation_id, .. }) => {
                    CoreIpcResponse::Planned {
                        observation_id: Some(observation_id),
                        planned_steps: Some(1),
                    }
                }
                Ok(crate::control::ResultMsg::Batch(receipt)) => {
                    CoreIpcResponse::BatchSubmitted { receipt }
                }
                Ok(crate::control::ResultMsg::Block(_)) => CoreIpcResponse::Accepted,
                Ok(crate::control::ResultMsg::Nack {
                    reason,
                    current_generation,
                    current_revision,
                }) => CoreIpcResponse::Error {
                    code: IpcErrorCode::RevisionConflict,
                    message: format!(
                        "{reason} (generation {current_generation}, revision {current_revision})"
                    ),
                },
                Ok(crate::control::ResultMsg::Failed(message)) => CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    message,
                },
                Err(error) => form_b_control_error_to_core(error),
            }
            }
            CoreIpcRequest::CancelActive { lease } => match control.cancel_active(lease).await {
                Ok((cancelled, cleanup_confirmed)) => CoreIpcResponse::ActiveCancelled {
                    cancelled,
                    cleanup_confirmed,
                },
                Err(error) => form_b_control_error_to_core(error),
            },
            CoreIpcRequest::Stop => {
                // H5: Normal Core IPC Stop halts local desktop control & local tasks without
                // latching physical emergency stop or cancelling independent phone/PVE tasks.
                self.revoke_active_delivery_sessions(false);
                let report = control.stop_with_report().await;
                let server = self.clone();
                tokio::spawn(async move {
                    let _ = server
                        .cancel_local_with_reason(OperatorCancelReason::SessionStopped)
                        .await;
                });
                self.0.overlay.cancel_visual_replay();
                match report {
                    Ok(report) => CoreIpcResponse::Stopped(report),
                    Err(error) => form_b_control_error_to_core(error),
                }
            }
            CoreIpcRequest::Pause => match self.dispatch(IpcRequest::Pause).await {
                Ok(_) => CoreIpcResponse::Accepted,
                Err(error) => form_b_failure_to_core(error),
            },
            CoreIpcRequest::Resume => match self.resume_local_control().await {
                Ok(()) => {
                    self.refresh_panel().await;
                    CoreIpcResponse::Accepted
                }
                Err(error) => form_b_control_error_to_core(error),
            },
            CoreIpcRequest::ResetSession => match self.dispatch(IpcRequest::ResetSession).await {
                Ok(IpcResponse::Reset(SessionResetOutcome::Reset { .. })) => {
                    CoreIpcResponse::Accepted
                }
                Ok(IpcResponse::Reset(_)) => CoreIpcResponse::Error {
                    code: IpcErrorCode::Blocked,
                    message: "Reset blocked by active review or permission".into(),
                },
                Ok(_) => CoreIpcResponse::Accepted,
                Err(error) => form_b_failure_to_core(error),
            },
            CoreIpcRequest::UpdateCoexistence(policy) => {
                match control.set_coexistence_policy(policy).await {
                    Ok(effective) => {
                        if let Some(hook) = self
                            .0
                            .on_coexistence_changed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                        {
                            hook(effective);
                        }
                        CoreIpcResponse::Accepted
                    }
                    Err(error) => form_b_control_error_to_core(error),
                }
            }
            CoreIpcRequest::Browser(call) => {
                let Some(browser) = self.0.browser.get() else {
                    return CoreIpcResponse::Error {
                        code: IpcErrorCode::BrowserBackendUnavailable,
                        message: "Browser backend (ego.v1) is not mounted on this service".into(),
                    };
                };
                CoreIpcResponse::Browser(browser.execute(call).await)
            }
            CoreIpcRequest::BrowserCancel { command_id, caller } => {
                let Some(browser) = self.0.browser.get() else {
                    return CoreIpcResponse::Error {
                        code: IpcErrorCode::BrowserBackendUnavailable,
                        message: "Browser backend (ego.v1) is not mounted on this service".into(),
                    };
                };
                CoreIpcResponse::Browser(browser.cancel(command_id, &caller))
            }
            CoreIpcRequest::Shutdown => CoreIpcResponse::Accepted,
        }
    }
    async fn dispatch(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let control = self.control();
        match request {
            Status | StatusCurrent => return Ok(IpcResponse::Status(self.status().await?)),
            Prompt { text } => return self.run_prompt(GrantOwner::Cli, text).await,
            Observe(request) => return Ok(self.0.host.observe(request, None).await?.into()),
            ObserveRoi { request, roi } => {
                return Ok(self.0.host.observe(request, Some(roi)).await?.into());
            }
            ObserveSince {
                request,
                roi,
                since,
            } => {
                return Ok(
                    match self.0.host.observe_since(request, roi, since).await? {
                        ObserveResult::Full(obs) => obs.into(),
                        ObserveResult::Unchanged {
                            observation_id,
                            bounds,
                            monitors,
                            active_window,
                            pointer,
                            digest,
                        } => IpcResponse::ObservationUnchanged {
                            observation_id,
                            bounds,
                            monitors,
                            active_window,
                            pointer,
                            digest,
                        },
                    },
                );
            }
            Submit {
                envelope,
                update,
                owner,
            } => {
                // D1: Route ordinary `IpcRequest::Submit` (including MCP `desktop_act`) through
                // the same shared `domain_arbiter` Local write-domain admission as `DesktopDirect`
                // so Local `ManualLock` / human takeover / E-stop can NEVER be bypassed.
                let _local_domain_guard = if !matches!(update, crate::control::Update::Cancelled(_))
                {
                    if self.attached_device_owner() {
                        return Err(Failure::Invalid(ATTACHED_WRITE));
                    }
                    let holder = format!("ipc-submit:{:?}", owner.unwrap_or(GrantOwner::Cli));
                    match self
                        .try_acquire_domain_with_reclaim(
                            &holder,
                            &[divekit_contract::DomainReservation::write(
                                divekit_contract::PhysicalDomainKey::Local,
                            )],
                        )
                        .await
                    {
                        Ok(receipt) => Some(jobs::DomainGrantGuard::new(
                            receipt.grant_id,
                            holder,
                            vec![divekit_contract::PhysicalDomainKey::Local],
                            Arc::clone(&self.0.domain_arbiter),
                        )),
                        Err(conflicts) => {
                            if self.0.domain_arbiter.is_emergency_latched() {
                                return Ok(IpcResponse::Submitted(
                                    crate::host::SubmissionOutcome::Rejected(
                                        crate::host::Rejection::Blocked(SessionState::Terminated),
                                    ),
                                ));
                            }
                            let is_human_blocked = conflicts.iter().any(|c| {
                                let r = c.reason.to_ascii_lowercase();
                                r.contains("human")
                                    || r.contains("takeover")
                                    || r.contains("manual")
                                    || r.contains("lock")
                                    || r.contains("paused")
                            });
                            if is_human_blocked {
                                return Ok(IpcResponse::Submitted(
                                    crate::host::SubmissionOutcome::Rejected(
                                        crate::host::Rejection::Blocked(SessionState::Paused),
                                    ),
                                ));
                            }
                            return Err(Failure::Busy(GrantOwner::Cli));
                        }
                    }
                } else {
                    None
                };
                let outcome = self.0.host.submit(owner, envelope, update).await?;
                return Ok(IpcResponse::Submitted(outcome));
            }
            CancelCommand { owner, command_id } => {
                control.cancel_active_command(owner, command_id).await?;
            }
            Pause => {
                control.pause().await?;
                self.notify_host_session_state(SessionState::Paused);
                // Local pause / human takeover cancels only tasks touching Local;
                // parallel phone/remote tasks continue undisturbed.
                self.cancel_local_with_reason(OperatorCancelReason::HumanTakeover)
                    .await?;
            }
            Resume => self.resume_local_control().await?,
            Stop => self.stop().await?,
            Shutdown => return Ok(IpcResponse::Accepted),
            ResetSession => {
                let job = self.0.job.lock().await;
                if job.as_ref().is_some_and(Job::has_pending_permission) {
                    return Ok(IpcResponse::Reset(
                        SessionResetOutcome::AgentPermissionActive,
                    ));
                }
                let outcome = control
                    .reset_session(SessionResetReason::UserRequested)
                    .await?;
                let active = job.as_ref().map(|j| j.id);
                drop(job);
                if matches!(outcome, SessionResetOutcome::Reset { .. }) {
                    // Seal prior session's delivery authority and advance epoch cleanly.
                    self.revoke_active_delivery_sessions(false);
                    self.control().browser_stop_hub().cancel_all_active();
                    if let Some(delivery) = &self.0.delivery {
                        delivery.resume_host_authority(
                            self.control().browser_stop_hub().snapshot().epoch,
                        );
                    }
                    if let Some(id) = active {
                        self.cancel_active_with_reason(
                            Some(id),
                            OperatorCancelReason::SessionStopped,
                        )
                        .await?;
                    }
                    self.cancel_local_with_reason(OperatorCancelReason::SessionStopped)
                        .await?;
                }
                self.refresh_panel().await;
                return Ok(IpcResponse::Reset(outcome));
            }
            UpdateSettings(patch) => return self.update_settings(patch, false, false).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                let ledger = self.0.ledger.clone();
                let steps = tokio::task::spawn_blocking(move || {
                    ledger.find_history_steps_at(session_id, timestamp_ms)
                })
                .await
                .map_err(|_| Failure::Invalid("history_unavailable"))??
                .ok_or(Failure::Invalid("history_not_found"))?;
                if !matches!(
                    control.status().await?.state,
                    SessionState::Ready | SessionState::Listening | SessionState::Paused
                ) {
                    return Err(Failure::Invalid("session_busy"));
                }
                self.0
                    .overlay
                    .start_visual_replay(steps)
                    .await
                    .map_err(|_| Failure::Invalid("replay_unavailable"))?;
            }
            MemoryRead { .. } | MemoryAppend { .. } | MemoryForget { .. } | MemoryReload => {
                return self.memory(request).await;
            }
            UplinkList => return Ok(IpcResponse::Uplinks(self.uplink_list().await)),
            UplinkPrompt { name, text } => return self.start_job(name, text).await,
            UplinkSteer { job_ref, text } => return self.steer(job_ref, text).await,
            UplinkProgress {
                job_ref,
                after_seq,
                limit,
            } => return self.progress(job_ref, after_seq, limit),
            UplinkCancel { job_ref } => self.cancel_active_uplink(job_ref).await?,
            OperatorStart { task_id, contract } => {
                return self.operator_start(task_id, contract).await;
            }
            OperatorStartManaged { task_id, mut contract } => {
                contract.forbid_standalone_ego = true;
                return self.operator_start(task_id, contract).await;
            }
            OperatorControlManaged(control) => {
                if let super::OperatorControl::Steer { task_id, .. } = &control {
                    let store = self.operator_store().map_err(|_| Failure::Invalid("store_unavailable"))?;
                    let turn = store.load_turn(*task_id).map_err(|_| Failure::Invalid("store_unavailable"))?
                        .ok_or(Failure::Invalid("task_not_found"))?;
                    if let Err(err) = turn.contract.check_browser_owner(true) {
                        return Ok(IpcResponse::Error { code: err.code.into(), message: err.detail });
                    }
                }
                return self.operator_control(control).await;
            }
            OperatorControl(control) => return self.operator_control(control).await,
            OperatorWatch { .. } => return Err(Failure::Invalid("streaming_only")),
            OperatorRunV2(req) => return self.operator_run_v2(req, false).await,
            OperatorRunManagedV2(req) => return self.operator_run_v2(req, true).await,
            OperatorControlV2(control) => return self.operator_control_v2(control).await,
            ObserveViewPassive(req) => {
                let (meta, image) = control.observe_view_passive(req).await?;
                return Ok(IpcResponse::ObservationView { meta, image });
            }
            RecordStart | RecordStop | RecordStatus => {
                if matches!(request, RecordStart | RecordStatus) {
                    // The recorder takes its options from the file at this moment.
                    if let Ok(Some(loaded)) = self.read_config().await
                        && let Some(recording) = &self.0.recording
                    {
                        recording.update_settings(loaded.config.recording);
                    }
                }
                let recording = self
                    .0
                    .recording
                    .as_ref()
                    .ok_or(Failure::Invalid("unavailable"))?;
                let status = match request {
                    RecordStart => recording.start().await,
                    RecordStop => recording.stop().await,
                    _ => Ok(recording.status()),
                };
                return Ok(status
                    .map(IpcResponse::Recording)
                    .unwrap_or_else(Into::into));
            }
            DeliveryBindSession {
                session_id,
                channel,
                is_root_session,
                allow_host_delivery,
            } => {
                let parsed_channel = match channel
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("zenpi")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "zenpi" => cua_brain::catalog::ToolChannel::Zenpi,
                    "skydive" => cua_brain::catalog::ToolChannel::Skydive,
                    "gemini_live" | "geminilive" => cua_brain::catalog::ToolChannel::GeminiLive,
                    "qwen_omni" | "qwenomni" => cua_brain::catalog::ToolChannel::QwenOmni,
                    other => {
                        return Ok(IpcResponse::Error {
                            code: "invalid_request".into(),
                            message: format!("unknown delivery channel '{other}'"),
                        });
                    }
                };
                let mut caps = BTreeSet::new();
                if allow_host_delivery {
                    caps.insert(cua_brain::catalog::ToolCapability::HostDelivery);
                }
                match self.bind_delivery_session(session_id, parsed_channel, is_root_session, caps)
                {
                    Ok(_) => return Ok(IpcResponse::Accepted),
                    Err(code) => {
                        return Ok(IpcResponse::Error {
                            code: code.into(),
                            message: format!("failed to bind delivery session ({code})"),
                        });
                    }
                }
            }
            DeliverySubmit {
                session_id,
                task_id,
                input_segment_id,
                call_key,
                text,
                continue_work,
                severity,
            } => {
                let args = serde_json::json!({
                    "text": text,
                    "continue_work": continue_work,
                    "severity": severity,
                });
                return self
                    .invoke_delivery_tool(
                        cua_brain::catalog::TOOL_SEND_USER_MESSAGE,
                        session_id,
                        task_id,
                        input_segment_id,
                        call_key,
                        args,
                    )
                    .await;
            }
            DeliverySubmitArtifact {
                session_id,
                task_id,
                input_segment_id,
                call_key,
                title,
                kind,
                content,
                language,
            } => {
                let args = serde_json::json!({
                    "title": title,
                    "kind": kind,
                    "content": content,
                    "language": language,
                });
                return self
                    .invoke_delivery_tool(
                        cua_brain::catalog::TOOL_SEND_ARTIFACT,
                        session_id,
                        task_id,
                        input_segment_id,
                        call_key,
                        args,
                    )
                    .await;
            }
            DeliveryGetArtifact { session_id, id } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                return match delivery.get_artifact(session_id, id).await {
                    Ok(Some(record)) => Ok(IpcResponse::DeliveryArtifact(record)),
                    Ok(None) => Err(Failure::Invalid("not_found")),
                    Err(_) => Err(Failure::Invalid("store_unavailable")),
                };
            }
            DeliveryWindow { session_id } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                return Ok(IpcResponse::DeliveryWindow(
                    delivery.visible_window(&session_id),
                ));
            }
            DeliveryHistory {
                session_id,
                before_id,
                limit,
            } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                return match delivery
                    .list_history_before(session_id, before_id, limit.unwrap_or(100))
                    .await
                {
                    Ok(items) => Ok(IpcResponse::DeliveryHistory(items)),
                    Err(_) => Err(Failure::Invalid("store_unavailable")),
                };
            }
            DeliveryInterrupt { session_id } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                match session_id {
                    Some(sid) => delivery.barge_in(&sid).await,
                    // Interrupt active playback across sessions without latching global
                    // emergency-stop (emergency stop is reserved for explicit E-Stop).
                    None => delivery.barge_in_all().await,
                }
                return Ok(IpcResponse::Accepted);
            }
            DeliverySetSpeechMuted { muted } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                delivery.set_speech_muted(muted);
                return Ok(IpcResponse::Accepted);
            }
            DeliveryApplyConfig {
                channel,
                patch,
                force_local_only,
            } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                let mut app = match self.read_saved_config().await {
                    Ok(cfg) => cfg,
                    Err(message) => {
                        return Ok(IpcResponse::Error {
                            code: "invalid_delivery_config".into(),
                            message,
                        });
                    }
                };
                if force_local_only || self.0.force_local_only {
                    app.local_only = true;
                }
                let resolved = match app.resolve_delivery(
                    channel.as_deref(),
                    patch.as_ref(),
                    delivery.is_speech_muted(),
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        return Ok(IpcResponse::Error {
                            code: "invalid_delivery_config".into(),
                            message: err.to_string(),
                        });
                    }
                };
                if let Err(err) = app.validate_effective_tts_binding(&resolved.effective) {
                    return Ok(IpcResponse::Error {
                        code: "invalid_delivery_config".into(),
                        message: err.to_string(),
                    });
                }
                let store = crate::config::EnvFileStore::for_config_dir(
                    self.0.config.parent().unwrap_or(&self.0.root),
                );
                #[cfg(feature = "voice-hub")]
                let (synth, tts_req) =
                    crate::models::tts::build_tts_backend_with_voice_runtime(
                        &app,
                        &store,
                        &resolved.effective,
                        self.0.voice_runtime.as_ref(),
                        kiki_dive_contract::voice_hub::VoiceScope::All,
                    );
                #[cfg(not(feature = "voice-hub"))]
                let (synth, tts_req) =
                    crate::models::tts::build_tts_backend(&app, &store, &resolved.effective);
                let degraded = resolved.effective.mode != kiki_dive_contract::DeliveryMode::TextOnly
                    && tts_req.backend != resolved.effective.tts.backend;
                delivery.update_config(resolved.effective.clone(), tts_req, Some(synth));
                if degraded {
                    return Ok(IpcResponse::Error {
                        code: "tts_backend_unavailable".into(),
                        message: "所选的朗读服务无法启动，朗读已停用".into(),
                    });
                }
                return Ok(IpcResponse::DeliveryConfig(delivery.effective_config()));
            }
            AudioSetInputMuted { muted } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                // Mute microphone uplink independently so system loopback audio
                // remains available when the microphone is closed/muted.
                delivery.duplex_gate().set_mic_muted(muted, now_ms);
                return Ok(IpcResponse::Accepted);
            }
            AudioSetPushToTalk { active } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                if active {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let hold_ms = delivery.duplex_gate().mic_priority_hold_ms();
                    delivery.duplex_gate().ptt_press(now_ms, hold_ms);
                } else {
                    delivery.duplex_gate().ptt_release();
                }
                return Ok(IpcResponse::Accepted);
            }
            AudioApplyConfig {
                channel,
                patch,
                force_local_only,
            } => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                let mut app = match self.read_saved_config().await {
                    Ok(cfg) => cfg,
                    Err(message) => {
                        return Ok(IpcResponse::Error {
                            code: "invalid_audio_config".into(),
                            message,
                        });
                    }
                };
                if force_local_only || self.0.force_local_only {
                    app.local_only = true;
                }
                let resolved = match app.resolve_audio_input(channel.as_deref(), patch.as_ref(), true) {
                    Ok(r) => r.effective,
                    Err(err) => {
                        return Ok(IpcResponse::Error {
                            code: "invalid_audio_config".into(),
                            message: err.to_string(),
                        });
                    }
                };
                let powered_on = self.is_assistant_power_active();
                delivery.duplex_gate().apply_config(&resolved, true);
                delivery.duplex_gate().set_authorizations(
                    powered_on,
                    powered_on && resolved.mic_mode != kiki_dive_contract::MicMode::Off,
                    powered_on && resolved.system_audio,
                );
                delivery.set_duplex_timings(
                    resolved.duplex.gate_timeout_ms,
                    resolved.duplex.echo_tail_ms,
                );
                let report = ConfigApplyReport {
                    failed: self.rebind_speech_from_config(&app).await,
                    restart_required: startup_only_changes(&self.in_force(), &app, &MODEL_KEYS),
                };
                return Ok(report.into());
            }
            AudioGetGateState => {
                let delivery = self
                    .0
                    .delivery
                    .as_ref()
                    .ok_or(Failure::Invalid("delivery_unavailable"))?;
                let gate = delivery.duplex_gate();
                let telemetry = gate.telemetry();
                return Ok(IpcResponse::AudioGateState {
                    global_muted: gate.is_global_muted(),
                    mic_muted: gate.is_mic_muted(),
                    ptt_active: gate.is_ptt_held(),
                    capture_level: telemetry.capture_level,
                    speaking: telemetry.speaking,
                });
            }
            SetAssistantPower {
                active,
                mic_mode,
                system_audio,
                enable_byok_background,
            } => {
                if let Err(message) = self
                    .set_assistant_power(
                        active,
                        mic_mode,
                        system_audio,
                        enable_byok_background.unwrap_or(true),
                    )
                    .await
                {
                    return Ok(IpcResponse::Error {
                        code: "power_transition_failed".into(),
                        message,
                    });
                }
                return Ok(self.build_assistant_power_state().await);
            }
            GetAssistantPower => {
                return Ok(self.build_assistant_power_state().await);
            }
            GetHudStatus => return Ok(self.hud_status()),
            ControlApplyConfig => {
                return Ok(match self.read_saved_config().await {
                    Ok(app) => self.apply_control_config(&app).await.into(),
                    Err(message) => IpcResponse::Error {
                        code: "invalid_control_config".into(),
                        message,
                    },
                });
            }
            ControlGetState => {
                let state = self.control().surface().borrow().clone();
                return Ok(IpcResponse::ControlState(state));
            }
            OverlayPreview { feedback } => {
                return Ok(match self.control().preview_feedback(feedback).await {
                    Ok(()) => IpcResponse::Accepted,
                    Err(error) => IpcResponse::Error {
                        code: error.code().into(),
                        message: error.to_string(),
                    },
                });
            }
            ApprovalRespond {
                approval_id,
                approve,
            } => {
                return Ok(match self.control().answer_approval(approval_id, approve).await {
                    Ok(()) => IpcResponse::Accepted,
                    Err(error) => IpcResponse::Error {
                        code: "approval_not_pending".into(),
                        message: error.to_string(),
                    },
                });
            }
            SetCursorMotion(policy) => {
                self.control().set_cursor_motion(policy).await?;
                return Ok(IpcResponse::Accepted);
            }
            ClearAnnotations => {
                if !self.0.overlay.supports_skydive_canvas() {
                    return Ok(IpcResponse::Error {
                        code: "no_active_canvas".into(),
                        message: "No active overlay canvas is mounted.".into(),
                    });
                }
                if let Err(err) = self.0.overlay.clear_skydive_canvas().await {
                    return Ok(IpcResponse::Error {
                        code: "clear_annotations_failed".into(),
                        message: format!("failed to clear skydive annotations: {err}"),
                    });
                }
                return Ok(IpcResponse::Accepted);
            }
            VoiceInspect => {
                #[cfg(feature = "voice-hub")]
                if let Some(rt) = &self.0.voice_runtime {
                    return Ok(IpcResponse::VoiceState(rt.snapshot()));
                }
                return Ok(IpcResponse::VoiceError(
                    kiki_dive_contract::voice_hub::VoiceError::new(
                        "unsupported_host",
                        "ipc",
                        "当前守护服务不支持此引擎",
                        false,
                    ),
                ));
            }
            VoiceApply(payload) => {
                return Ok(self
                    .request_voice_apply_cancellable(
                        payload,
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await);
            }
            VoiceUnload(req) => {
                #[cfg(feature = "voice-hub")]
                if let Some(rt) = &self.0.voice_runtime {
                    let action = req.action;
                    let slot = req.slot;
                    let req_scope = req.scope;
                    // Only stop or reopen the live Owner speech listener when the target scope
                    // is the exact slot scope currently borrowed by the active session (`B0-1` /
                    // `B0-3`); unloading another scope's ASR (e.g. unloading SkyDive ASR while
                    // Chat uses its own independent ASR) must never interrupt active listening.
                    let active_scope = rt.active_scope();
                    let borrowed_asr_scope =
                        rt.resolve_slot_scope(active_scope, kiki_dive_contract::voice_hub::VoiceSlot::Asr);
                    let affects_active_listener = slot == kiki_dive_contract::voice_hub::VoiceSlot::Asr
                        && req_scope == borrowed_asr_scope;
                    if affects_active_listener
                        && action == kiki_dive_contract::voice_hub::VoiceResidencyAction::Unload
                    {
                        // Drop the Owner's active speech stream BEFORE draining slot leases so
                        // `VoiceHubSpeech`'s `SlotLeaseGuard` releases immediately (`B0-3`).
                        let _ = self.control().stop_speech_listening().await;
                    }
                    let rt_residency = Arc::clone(rt);
                    let residency_res = tokio::task::spawn_blocking(move || {
                        rt_residency.set_residency(req)
                    })
                    .await
                    .map_err(|_| Failure::Invalid("voice_unload_join_failed"))?;
                    return match residency_res {
                        Ok(mut res) => {
                            if affects_active_listener {
                                match action {
                                    kiki_dive_contract::voice_hub::VoiceResidencyAction::Unload => {
                                        if res.confirmed {
                                            let _ = self.control().stop_speech_listening().await;
                                        }
                                    }
                                    kiki_dive_contract::voice_hub::VoiceResidencyAction::Resume => {
                                        if res.confirmed && self.is_assistant_power_active() {
                                            let active_scope = rt.active_scope();
                                            let speech_text = rt.is_speech_text_routed(active_scope);
                                            if let Some(delivery) = &self.0.delivery {
                                                delivery
                                                    .duplex_gate()
                                                    .set_mic_route_speech_text(speech_text);
                                            }
                                            let wants_listen = !matches!(
                                                rt.effective_binding(
                                                    active_scope,
                                                    kiki_dive_contract::voice_hub::VoiceSlot::Asr
                                                ),
                                                kiki_dive_contract::voice_hub::VoiceBinding::Disabled
                                                    | kiki_dive_contract::voice_hub::VoiceBinding::NativeEngine
                                            ) && (active_scope
                                                == kiki_dive_contract::voice_hub::VoiceScope::Chat
                                                || speech_text);
                                            if wants_listen {
                                                if active_scope
                                                    == kiki_dive_contract::voice_hub::VoiceScope::Skydive
                                                {
                                                    let _ = self
                                                        .control()
                                                        .set_speech_text_forward_only(true)
                                                        .await;
                                                }
                                                let mut reason = None;
                                                let mut listening = self
                                                    .control()
                                                    .ensure_speech_listening()
                                                    .await
                                                    .unwrap_or(false);
                                                if !listening {
                                                    reason = self.rebind_from_disk().await.err();
                                                    listening = self
                                                        .control()
                                                        .ensure_speech_listening()
                                                        .await
                                                        .unwrap_or(false);
                                                }
                                                if !listening {
                                                    let err = kiki_dive_contract::voice_hub::VoiceError::new(
                                                        "resume_listen_failed",
                                                        "residency",
                                                        match reason {
                                                            Some(reason) => format!("恢复语音槽位后未能重新打开受控监听：{reason}"),
                                                            None => "恢复语音槽位后未能重新打开受控监听。".to_owned(),
                                                        },
                                                        true,
                                                    );
                                                    res.confirmed = false;
                                                    res.slot_state.phase =
                                                        kiki_dive_contract::voice_hub::VoiceSlotPhase::Paused;
                                                    res.slot_state.error = Some(err.clone());
                                                    res.error = Some(err);
                                                }
                                            }
                                        }
                                    }
                                    kiki_dive_contract::voice_hub::VoiceResidencyAction::SetTtl => {}
                                }
                            }
                            Ok(IpcResponse::VoiceResidencyResult(res))
                        }
                        Err(err) => Ok(IpcResponse::VoiceError(err)),
                    };
                }
                #[cfg(not(feature = "voice-hub"))]
                let _ = req;
                return Ok(IpcResponse::VoiceError(
                    kiki_dive_contract::voice_hub::VoiceError::new(
                        "unsupported_host",
                        "residency",
                        "当前守护服务不支持此引擎",
                        false,
                    ),
                ));
            }
            VoiceSelfTest(payload) => {
                #[cfg(feature = "voice-hub")]
                if let Some(rt) = &self.0.voice_runtime {
                    let op = rt.start_silent_self_test(payload);
                    return Ok(IpcResponse::VoiceOperation(op));
                }
                #[cfg(not(feature = "voice-hub"))]
                let _ = payload;
                return Ok(IpcResponse::VoiceError(
                    kiki_dive_contract::voice_hub::VoiceError::new(
                        "unsupported_host",
                        "test",
                        "当前守护服务不支持此引擎",
                        false,
                    ),
                ));
            }
            VoiceCancelTest { operation_id } => {
                #[cfg(feature = "voice-hub")]
                if let Some(rt) = &self.0.voice_runtime {
                    return match rt.cancel_operation(&operation_id) {
                        Ok(op) => Ok(IpcResponse::VoiceOperation(op)),
                        Err(err) => Ok(IpcResponse::VoiceError(err)),
                    };
                }
                #[cfg(not(feature = "voice-hub"))]
                let _ = operation_id;
                return Ok(IpcResponse::VoiceError(
                    kiki_dive_contract::voice_hub::VoiceError::new(
                        "unsupported_host",
                        "cancel",
                        "当前守护服务不支持此引擎",
                        false,
                    ),
                ));
            }
            VoiceGetOperation { operation_id } => {
                #[cfg(feature = "voice-hub")]
                if let Some(rt) = &self.0.voice_runtime {
                    return match rt.get_operation(&operation_id) {
                        Ok(op) => Ok(IpcResponse::VoiceOperation(op)),
                        Err(err) => Ok(IpcResponse::VoiceError(err)),
                    };
                }
                #[cfg(not(feature = "voice-hub"))]
                let _ = operation_id;
                return Ok(IpcResponse::VoiceError(
                    kiki_dive_contract::voice_hub::VoiceError::new(
                        "unsupported_host",
                        "inspect",
                        "当前守护服务不支持此引擎",
                        false,
                    ),
                ));
            }
            DeliverySubscribeEvents { .. }
            | ControlSubscribeHotkeys
            | ControlSubscribeState { .. }
            | AttachLease { .. }
            | ControlShowBrowserRun
            | AudioSubscribeTelemetry
            | VoiceSubscribeEvents
            | VoiceSubscribeSpeech => {
                return Err(Failure::Invalid("subscribe_requires_stream_connection"));
            }
        }
        self.refresh_panel().await;
        Ok(IpcResponse::Accepted)
    }

    async fn memory(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let profile = match &request {
            MemoryRead { profile }
            | MemoryAppend { profile, .. }
            | MemoryForget { profile, .. } => profile.as_ref(),
            _ => None,
        }
        .unwrap_or(&self.0.profile);
        let store = MemoryStore::new(&self.0.root, profile)?;
        let reload = !matches!(request, MemoryRead { .. });
        let explicit_reload = matches!(request, MemoryReload);
        let snapshot = tokio::task::spawn_blocking(move || match request {
            MemoryAppend { entry, .. } => store.append(&entry),
            MemoryForget {
                revision, index, ..
            } => store.forget(revision, index),
            MemoryRead { .. } | MemoryReload => store.load(),
            _ => unreachable!(),
        })
        .await
        .map_err(|_| Failure::Invalid("memory_unavailable"))??;
        if reload {
            if self.control().reload_memory().await.is_err() {
                return Err(Failure::Invalid(if explicit_reload {
                    "memory_reload_failed"
                } else {
                    "memory_saved_reload_failed"
                }));
            }
            self.refresh_panel().await;
        }
        Ok(IpcResponse::Memory {
            profile: snapshot.profile,
            revision: snapshot.revision,
            entries: snapshot.text.lines().map(String::from).collect(),
        })
    }
}

impl DaemonServer {
    pub async fn panel_action(&self, action: PanelAction) -> IpcResponse {
        use PanelAction::*;
        let mut patch = RuntimeSettingsPatch::default();
        match action {
            TogglePanel => {
                self.0.overlay.toggle_quick_panel();
                return IpcResponse::Accepted;
            }
            Pause => return self.request(IpcRequest::Pause).await,
            Resume => return self.request(IpcRequest::Resume).await,
            Stop => return self.request(IpcRequest::Stop).await,
            ResetSession => return self.request(IpcRequest::ResetSession).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                return self
                    .request(IpcRequest::ReplayHistory {
                        session_id,
                        timestamp_ms: Some(timestamp_ms),
                    })
                    .await;
            }
            ShowAgentPermission => return self.show_permission().await.unwrap_or_else(Into::into),
            Quit => {
                self.0.cancel.cancel();
                return IpcResponse::Accepted;
            }
            OpenConsole => {
                let exe = std::env::current_exe().ok();
                let spawned = exe.is_some_and(|exe| spawn_console(&exe));
                return if spawned {
                    IpcResponse::Accepted
                } else {
                    Failure::Invalid("console_unavailable").into()
                };
            }
            SetMode(v) => patch.mode = Some(v),
            SetPacing(v) => patch.pacing = Some(v),
            SelectSkin(v) => patch.skin = Some(v),
            SetLocale(v) => patch.locale = Some(v),
            SetHudStyle(v) => patch.hud_style = Some(v),
            SetHudAnchor(v) => patch.hud_anchor = Some(v),
            ToggleMute => {
                return self
                    .update_settings(patch, true, true)
                    .await
                    .unwrap_or_else(Into::into);
            }
            StartRecording => return self.request(IpcRequest::RecordStart).await,
            StopRecording => return self.request(IpcRequest::RecordStop).await,
        }
        self.update_settings(patch, true, false)
            .await
            .unwrap_or_else(Into::into)
    }

    /// Stop work the stricter mode forbids before the switch.
    async fn suspend_for_mode(
        &self,
        old: ExecutionMode,
        new: ExecutionMode,
    ) -> Result<(), Failure> {
        if !new.is_stricter_than(old) {
            return Ok(());
        }
        let control = self.control();
        if matches!(
            control.status().await?.state,
            SessionState::Running | SessionState::Reviewing
        ) {
            control.pause().await?;
        }
        if matches!(new, ExecutionMode::Guide | ExecutionMode::DryRun) {
            self.cancel_active(None).await?;
        }
        Ok(())
    }

    async fn enter_mode(
        &self,
        mode: ExecutionMode,
        entering: Option<DesktopClaim>,
        held: &mut Option<DesktopClaim>,
    ) -> Result<(), Failure> {
        self.control().set_execution_mode(mode).await?;
        if mode >= ExecutionMode::DryRun || entering.is_some() {
            *held = entering;
        }
        Ok(())
    }

    /// Put `app`'s control and HUD settings into force one by one. An item that
    /// fails keeps its previous value and does not stop the others.
    async fn apply_control_config(&self, app: &AppConfig) -> ConfigApplyReport {
        let mut report = ConfigApplyReport::default();
        let control = self.control();
        let before = self.in_force().clone();
        let mut hotkeys = app.ui.hotkeys.clone();
        let ptt = |app: &AppConfig| {
            app.resolve_audio_input(None, None, false)
                .map(|resolved| resolved.effective.ptt_shortcut)
                .unwrap_or_default()
        };
        let mut ptt_shortcut = ptt(app);
        // The input tracker unbinds a chord it cannot parse, which for the
        // emergency stop must not happen by way of a typo.
        for (field, chord, previous) in [
            ("ui.hotkeys.summon", &mut hotkeys.summon, &before.ui.hotkeys.summon),
            ("ui.hotkeys.takeover", &mut hotkeys.takeover, &before.ui.hotkeys.takeover),
            ("ui.hotkeys.estop", &mut hotkeys.estop, &before.ui.hotkeys.estop),
            ("audio_input.ptt_shortcut", &mut ptt_shortcut, &ptt(&before)),
        ] {
            if !chord.trim().is_empty()
                && crate::control::normalize_hotkey_chord(chord).is_none()
            {
                report.failed.push(ConfigApplyIssue::new(
                    field,
                    format!("无法识别快捷键「{chord}」，未生效"),
                ));
                chord.clone_from(previous);
            }
        }
        let non_empty = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let double_escape_window = if hotkeys.double_escape_estop {
            crate::control::DEFAULT_DOUBLE_ESCAPE_WINDOW
        } else {
            std::time::Duration::ZERO
        };
        let prev_ptt_norm = crate::control::normalize_hotkey_chord(&ptt(&before));
        let next_ptt_norm = crate::control::normalize_hotkey_chord(&ptt_shortcut);
        let ptt_binding_changed = prev_ptt_norm != next_ptt_norm;
        let next_audio_eff = app.resolve_audio_input(None, None, false).ok().map(|r| r.effective);
        report.record(
            "ui.hotkeys",
            control
                .set_hotkeys_config(
                    non_empty(&hotkeys.summon),
                    non_empty(&hotkeys.takeover),
                    non_empty(&ptt_shortcut),
                    non_empty(&hotkeys.estop),
                    double_escape_window,
                )
                .await
                .map_err(control_reason),
        );
        if let Some(delivery) = &self.0.delivery {
            let gate = delivery.duplex_gate();
            let lost_ptt_capability = next_audio_eff
                .as_ref()
                .is_some_and(|eff| eff.mic_mode != kiki_dive_contract::MicMode::Ptt);
            // Release a held PTT latch ONLY when the PTT binding actually changed,
            // mic mode left PTT, or microphone/session authorization was revoked.
            if ptt_binding_changed || lost_ptt_capability || !gate.is_mic_authorized() {
                gate.ptt_release();
            }
        }
        let coexistence_applied = report.record(
            "control.coexistence",
            control
                .set_coexistence_policy(app.control.coexistence)
                .await
                .map_err(control_reason),
        );
        let effective_coexistence = if coexistence_applied {
            app.control.coexistence
        } else {
            before.control.coexistence
        };
        let mut effective_app = app.clone();
        let hearing = control.set_speech_input(app.into()).await;
        let hears_as_saved = report.record("control.wake_words", hearing.map_err(control_reason));

        let mut claim = self.0.updates.lock().await;
        let old = self.0.settings.borrow().clone();
        let mut next = old.clone();
        let mode = effective_app.control.execution_mode;
        let switched = async {
            if mode != old.mode {
                let entering = claim_for_mode(old.mode, mode)?;
                self.suspend_for_mode(old.mode, mode).await?;
                self.enter_mode(mode, entering, &mut claim).await?;
            }
            Ok::<_, Failure>(())
        }
        .await;
        if report.record("control.execution_mode", switched) {
            next.mode = mode;
        }
        // F01: Sync ONLY the host's genuinely active execution mode & coexistence
        // policy to `divekit-devices` AFTER OS claim acquisition & mode switch settle.
        // If `DryRun -> Standard` failed because the OS lock is held externally,
        // `next.mode` stays `DryRun` and `divekit-devices` remains read-only.
        effective_app.control.execution_mode = next.mode;
        effective_app.control.coexistence = effective_coexistence;
        let config_hook = self
            .0
            .on_config_applied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = config_hook {
            hook(&effective_app);
        }
        let paced = control.set_pacing(app.control.pacing).await;
        if report.record("control.pacing", paced.map_err(control_reason)) {
            next.pacing = app.control.pacing;
        }
        let shown = self.show_feedback(app.ui.feedback.clone()).await;
        if report.record("ui.feedback", shown.map_err(control_reason)) {
            next.motion_trail = app.ui.feedback.pointer_trail;
        }
        report.record(
            "ui.plugins.active_ui_pack",
            self.apply_ui_pack(app.ui.plugins.active_ui_pack.as_deref()),
        );

        // Only what the user edited: the CLI may have overridden these for the
        // current run, and an unrelated save must not undo that.
        let overlay = &self.0.overlay;
        if app.ui.skin != before.ui.skin {
            next.skin = app.ui.skin.clone();
            overlay.set_skin(next.skin.clone());
        }
        if app.ui.locale != before.ui.locale {
            next.locale = app
                .ui
                .locale
                .as_deref()
                .and_then(crate::i18n::Locale::from_tag)
                .unwrap_or_else(crate::i18n::Locale::detect_system);
            overlay.set_locale(next.locale);
        }
        if app.ui.hud_anchor != before.ui.hud_anchor {
            next.hud_anchor = app.ui.hud_anchor;
            overlay.set_hud_anchor(next.hud_anchor);
        }
        if app.ui.hud_style != before.ui.hud_style {
            next.hud_style = app.ui.hud_style;
            overlay.set_hud_style(next.hud_style);
        }
        if next != old {
            next.revision = old.revision + 1;
            self.0.settings.send_replace(next);
        }
        drop(claim);

        if app.watch != before.watch {
            match self.0.watcher_factory.as_ref().map(|build| build(app)) {
                Some(Ok(watcher)) => {
                    self.replace_watcher(watcher);
                    self.in_force().watch = app.watch.clone();
                }
                Some(Err(reason)) => report.failed.push(ConfigApplyIssue::new("watch", reason)),
                None => report.restart_required.push(needs_restart("watch")),
            }
        }
        {
            let mut in_force = self.in_force();
            in_force.ui = app.ui.clone();
            in_force.ui.hud_scale = before.ui.hud_scale;
            in_force.ui.hotkeys = hotkeys;
            in_force.audio_input.ptt_shortcut = Some(ptt_shortcut);
            if hears_as_saved {
                let (live, saved) = (&mut in_force.control, &app.control);
                live.wake_enabled = saved.wake_enabled;
                live.wake_words.clone_from(&saved.wake_words);
                live.early_asr_ms = saved.early_asr_ms;
                live.min_silence_ms = saved.min_silence_ms;
                live.min_speech_ms = saved.min_speech_ms;
            }
            report
                .restart_required
                .extend(startup_only_changes(&in_force, app, &CONTROL_KEYS));
        }
        report
    }

    async fn update_settings(
        &self,
        p: RuntimeSettingsPatch,
        local: bool,
        toggle: bool,
    ) -> Response {
        let mut claim = self.0.updates.lock().await;
        let old = self.0.settings.borrow().clone();
        let mut s = RuntimeSettings {
            revision: old.revision,
            mode: p.mode.unwrap_or(old.mode),
            pacing: p.pacing.unwrap_or(old.pacing),
            motion_trail: p.motion_trail.unwrap_or(old.motion_trail),
            skin: p.skin.unwrap_or_else(|| old.skin.clone()),
            locale: p.locale.unwrap_or(old.locale),
            hud_anchor: p.hud_anchor.unwrap_or(old.hud_anchor),
            hud_style: p.hud_style.unwrap_or(old.hud_style),
            muted: old.muted,
        };
        if !local && s.mode < old.mode {
            return Err(Failure::Invalid("local_mode_change_required"));
        }
        // Acquire before persisting or exposing a more permissive mode. A
        // failed settings write drops this provisional claim.
        let entering = claim_for_mode(old.mode, s.mode)?;
        let control = self.control();
        // A config writer may hold the file lock. Suspend incompatible work
        // before waiting on it, even if persistence ultimately fails.
        self.suspend_for_mode(old.mode, s.mode).await?;
        s.muted = if toggle {
            !old.muted
        } else {
            p.muted.unwrap_or(old.muted)
        };
        if s == old {
            return Ok(IpcResponse::Settings(s));
        }
        let persisted_changed = s.mode != old.mode
            || s.pacing != old.pacing
            || s.motion_trail != old.motion_trail
            || s.skin != old.skin
            || s.locale != old.locale
            || s.hud_anchor != old.hud_anchor
            || s.hud_style != old.hud_style;
        if persisted_changed {
            let path = self.0.config.clone();
            let patch = RuntimeSettingsPatch {
                mode: (s.mode != old.mode).then_some(s.mode),
                pacing: (s.pacing != old.pacing).then_some(s.pacing),
                motion_trail: (s.motion_trail != old.motion_trail).then_some(s.motion_trail),
                skin: (s.skin != old.skin).then(|| s.skin.clone()),
                locale: (s.locale != old.locale).then_some(s.locale),
                hud_anchor: (s.hud_anchor != old.hud_anchor).then_some(s.hud_anchor),
                hud_style: (s.hud_style != old.hud_style).then_some(s.hud_style),
                muted: None,
            };
            tokio::task::spawn_blocking(move || save_runtime_settings_patch(&path, &patch))
                .await
                .map_err(|_| Failure::Invalid("settings_unavailable"))??;
        }
        if old.mode != s.mode {
            self.enter_mode(s.mode, entering, &mut claim).await?;
        }
        if old.pacing != s.pacing {
            control.set_pacing(s.pacing).await?;
        }
        if old.motion_trail != s.motion_trail {
            let mut feedback = match self.read_saved_config().await {
                Ok(app) => app.ui.feedback,
                Err(_) => self.in_force().ui.feedback.clone(),
            };
            feedback.pointer_trail = s.motion_trail;
            self.show_feedback(feedback).await?;
        }
        if old.muted != s.muted {
            control.set_muted(s.muted).await?;
            if let Some(delivery) = &self.0.delivery {
                delivery.set_speech_muted(s.muted);
                #[cfg(feature = "audio")]
                {
                    let now_ms = crate::recording::audio::timestamp_ns() / 1_000_000;
                    delivery.duplex_gate().set_global_muted(s.muted, now_ms);
                }
            }
        }
        let overlay = &self.0.overlay;
        overlay.set_locale(s.locale);
        overlay.set_skin(s.skin.clone());
        overlay.set_hud_anchor(s.hud_anchor);
        overlay.set_hud_style(s.hud_style);
        {
            // Saved and applied, so a later edit is compared with these.
            let ui = &mut self.in_force().ui;
            if s.skin != old.skin {
                ui.skin = s.skin.clone();
            }
            if s.locale != old.locale {
                ui.locale = Some(s.locale.tag().to_owned());
            }
            if s.hud_anchor != old.hud_anchor {
                ui.hud_anchor = s.hud_anchor;
            }
            if s.hud_style != old.hud_style {
                ui.hud_style = s.hud_style;
            }
        }
        s.revision += 1;
        self.0.settings.send_replace(s.clone());
        self.refresh_panel().await;
        Ok(IpcResponse::Settings(s))
    }
}

/// [`Failure`] reasons for the user, keeping the detail of a rejected value.
fn control_reason(error: ControlError) -> String {
    match error {
        ControlError::InvalidRequest(detail) => detail,
        ControlError::Busy(_) | ControlError::Blocked(_) | ControlError::Unavailable => {
            Failure::from(error).to_string()
        }
        other => other.to_string(),
    }
}

/// Leaving a mode that never touches the desktop requires owning it.
fn claim_for_mode(
    old: ExecutionMode,
    new: ExecutionMode,
) -> Result<Option<DesktopClaim>, Failure> {
    if old < ExecutionMode::DryRun || new >= ExecutionMode::DryRun {
        return Ok(None);
    }
    let legacy_runtime = crate::config::default_config_dir().map(|dir| dir.join("run"));
    DesktopClaim::try_acquire_domain_with_legacy(
        &crate::control::InputDomain::local_desktop(),
        legacy_runtime.as_deref(),
    )
    .map(Some)
    .map_err(|e| match e {
        crate::control::ClaimError::Busy(_) => Failure::Invalid("busy"),
        crate::control::ClaimError::Io { source, .. } => source.into(),
    })
}

enum RebindError {
    /// The credential store could not be read, so nothing was changed.
    Store(crate::models::ModelError),
    Bind(crate::models::ModelError),
}

impl From<crate::models::ModelError> for RebindError {
    fn from(error: crate::models::ModelError) -> Self {
        Self::Bind(error)
    }
}

type BoundModels = (
    (RouteSignature, ActiveRoute),
    // `None` keeps the listener that is running.
    Option<(Arc<dyn crate::models::Speech>, bool)>,
    Option<(Arc<dyn crate::models::Brain>, crate::models::ModelCapabilities)>,
    Option<AudioDevice>,
    Vec<ConfigApplyIssue>,
);

enum Rebind {
    /// Routes already match; carries what is still missing for them to work.
    Unchanged(Vec<ConfigApplyIssue>),
    Bound(Box<BoundModels>),
}

const MIC_DEVICE_KEY: &str = "audio_input.mic_device";

/// Models the running session keeps for its lifetime; speech and brain are
/// rebound live.
const MODEL_KEYS: [&str; 3] = ["routing.decide", "routing.motor", "routing.verify"];

/// Control settings copied into the session when it starts.
const CONTROL_KEYS: [&str; 9] = [
    "control.max_session_micro_usd",
    "control.model_timeout_secs",
    "control.monitor_id",
    "control.verify_roi",
    "control.action_block_enabled",
    "control.x11_repeat_key_gap_ms",
    "memory",
    "uplinks",
    "ui.hud_scale",
];

fn mic_unavailable(error: impl std::fmt::Display) -> ConfigApplyIssue {
    ConfigApplyIssue::new(MIC_DEVICE_KEY, format!("所选设备不可用（{error}）"))
}

fn needs_restart(key: &str) -> ConfigApplyIssue {
    ConfigApplyIssue::new(key, "重启守护服务后生效")
}

/// Keys among `keys` whose saved value differs from the one in force.
fn startup_only_changes(
    in_force: &AppConfig,
    saved: &AppConfig,
    keys: &[&str],
) -> Vec<ConfigApplyIssue> {
    let provider = |app: &AppConfig, route: &crate::config::RoleRoute| {
        app.providers.get(route.provider()).cloned()
    };
    let (a, b) = (in_force, saved);
    keys.iter()
        .filter(|key| match **key {
            "routing.decide" => {
                a.routing.decide != b.routing.decide
                    || provider(a, &a.routing.decide) != provider(b, &b.routing.decide)
            }
            "routing.motor" => {
                a.routing.motor != b.routing.motor
                    || provider(a, &a.routing.motor) != provider(b, &b.routing.motor)
            }
            "routing.verify" => {
                a.routing.verify != b.routing.verify
                    || provider(a, &a.routing.verify) != provider(b, &b.routing.verify)
            }
            "control.max_session_micro_usd" => {
                a.control.max_session_micro_usd != b.control.max_session_micro_usd
            }
            "control.model_timeout_secs" => {
                a.control.model_timeout_secs != b.control.model_timeout_secs
            }
            "control.monitor_id" => a.control.monitor_id != b.control.monitor_id,
            "control.verify_roi" => a.control.verify_roi != b.control.verify_roi,
            "control.action_block_enabled" => {
                a.control.action_block_enabled != b.control.action_block_enabled
            }
            "control.x11_repeat_key_gap_ms" => {
                a.control.x11_repeat_key_gap_ms != b.control.x11_repeat_key_gap_ms
            }
            "memory" => a.memory != b.memory,
            "uplinks" => a.uplinks != b.uplinks,
            "ui.hud_scale" => a.ui.hud_scale != b.ui.hud_scale,
            _ => false,
        })
        .map(|key| needs_restart(key))
        .collect()
}

/// Termination signal that stopped the resident daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownSignal {
    SigInt,
    SigTerm,
}

/// Bind the IPC endpoint, run until it stops on its own or the process receives
/// a termination signal, then drain the server task before returning.
pub async fn run_server_until_signal(
    endpoint: PathBuf,
    server: DaemonServer,
) -> io::Result<Option<ShutdownSignal>> {
    let mut task = spawn_ipc_server(endpoint, server.clone())?;
    let shutdown = async {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                r = tokio::signal::ctrl_c() => r.map(|()| ShutdownSignal::SigInt),
                _ = sigterm.recv() => Ok(ShutdownSignal::SigTerm),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .map(|()| ShutdownSignal::SigInt)
        }
    };
    tokio::select! {
        res = &mut task => {
            res.map_err(io::Error::other)??;
            Ok(None)
        }
        sig = shutdown => {
            server.cancellation_token().cancel();
            task.await.map_err(io::Error::other)??;
            Ok(Some(sig?))
        }
    }
}

fn desktop_client_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "kiki-dive.exe"
    } else {
        "kiki-dive"
    }
}

fn desktop_client(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let sibling = exe.parent()?.join(desktop_client_binary_name());
    sibling.is_file().then_some(sibling)
}

fn spawn_console(exe: &std::path::Path) -> bool {
    use std::process::{Command, Stdio};
    let Some(desktop_exe) = desktop_client(exe) else {
        return false;
    };
    let mut cmd = Command::new(desktop_exe);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn form_b_control_error_to_core(error: ControlError) -> divekit_contract::CoreIpcResponse {
    use divekit_contract::{CoreIpcResponse, IpcErrorCode};
    match error {
        ControlError::Busy(owner) => CoreIpcResponse::Busy { owner },
        ControlError::LeaseRejected { code, message } => CoreIpcResponse::Error { code, message },
        ControlError::BackgroundStrictDenied => CoreIpcResponse::Error {
            code: IpcErrorCode::BackgroundStrictDenied,
            message: ControlError::BackgroundStrictDenied.to_string(),
        },
        other @ ControlError::CleanupPending(_) => CoreIpcResponse::Error {
            code: IpcErrorCode::ControlUnavailable,
            message: other.to_string(),
        },
        other => {
            let code = match &other {
                ControlError::Unavailable => IpcErrorCode::ControlUnavailable,
                ControlError::Blocked(_) => IpcErrorCode::Blocked,
                ControlError::InvalidRequest(_) | ControlError::InvalidRoi { .. } => {
                    IpcErrorCode::InvalidRequest
                }
                ControlError::StaleBinding(_) => IpcErrorCode::StaleBinding,
                ControlError::Desktop(desktop) => match desktop {
                    crate::desktop::DesktopError::Unavailable(_)
                    | crate::desktop::DesktopError::Backend(_) => IpcErrorCode::ControlUnavailable,
                    crate::desktop::DesktopError::StaleObservation(_)
                    | crate::desktop::DesktopError::InvalidInput(_) => IpcErrorCode::InvalidRequest,
                    crate::desktop::DesktopError::Cancelled => IpcErrorCode::Blocked,
                },
                ControlError::Overlay(_) | ControlError::Audio(_) | ControlError::Model(_) => {
                    IpcErrorCode::ControlUnavailable
                }
                ControlError::Busy(_)
                | ControlError::LeaseRejected { .. }
                | ControlError::BackgroundStrictDenied
                | ControlError::CleanupPending(_) => IpcErrorCode::ControlUnavailable,
            };
            CoreIpcResponse::Error {
                code,
                message: other.to_string(),
            }
        }
    }
}

fn form_b_host_error_to_core(error: HostError) -> divekit_contract::CoreIpcResponse {
    use divekit_contract::{CoreIpcResponse, IpcErrorCode};
    match error {
        HostError::Control(err) => form_b_control_error_to_core(err),
        HostError::Busy(owner) => CoreIpcResponse::Busy { owner },
        HostError::Blocked(_) => CoreIpcResponse::Error {
            code: IpcErrorCode::Blocked,
            message: error.to_string(),
        },
        HostError::Invalid(_) => CoreIpcResponse::Error {
            code: IpcErrorCode::InvalidRequest,
            message: error.to_string(),
        },
        _ => CoreIpcResponse::Error {
            code: IpcErrorCode::ControlUnavailable,
            message: error.to_string(),
        },
    }
}

fn form_b_failure_to_core(failure: Failure) -> divekit_contract::CoreIpcResponse {
    use divekit_contract::{CoreIpcResponse, IpcErrorCode};
    match failure {
        Failure::Busy(owner) => CoreIpcResponse::Busy { owner },
        Failure::Invalid(code) => CoreIpcResponse::Error {
            code: match code {
                "blocked" => IpcErrorCode::Blocked,
                "busy" => IpcErrorCode::Busy,
                "revision_conflict" => IpcErrorCode::RevisionConflict,
                "background_strict_denied" => IpcErrorCode::BackgroundStrictDenied,
                "control_unavailable" => IpcErrorCode::ControlUnavailable,
                "io_error" => IpcErrorCode::IoError,
                _ => IpcErrorCode::InvalidRequest,
            },
            message: code.replace('_', " "),
        },
    }
}

/// Redacted error classification for credential snapshot load failures (`ASM-01-R2`).
/// Never logs file contents, secret values, or raw tokens.
fn speech_snapshot_error_kind(err: &crate::models::ModelError) -> &'static str {
    match err {
        crate::models::ModelError::Config(_) => "config_or_io",
        crate::models::ModelError::MissingEnv { .. } => "missing_env",
        crate::models::ModelError::Unavailable(_) => "unavailable",
        crate::models::ModelError::ConfigFile { .. } => "config_or_io",
        crate::models::ModelError::Transport(_) => "transport",
        crate::models::ModelError::Protocol(_) => "protocol",
        crate::models::ModelError::DeadlineExceeded => "deadline_exceeded",
        crate::models::ModelError::Cancelled => "cancelled",
    }
}

/// Matches `src/models/catalog.rs` built-in route classification: accepts both the
/// literal built-in name (`"disabled"`, `"passthrough"`) and any provider alias whose
/// `kind` equals `expected` with `protocol.is_none()`.
fn is_builtin_route_kind(
    app: &AppConfig,
    route: &crate::config::RoleRoute,
    expected: &str,
) -> bool {
    let name = route.provider();
    name == expected
        || app
            .providers
            .get(name)
            .is_some_and(|p| p.kind == expected && p.protocol.is_none())
}

/// Non-reversible in-memory digest of the live credential resolution state for `role`:
/// `(0, 0)` = missing/error, `(1, 0)` = no credential required, `(2, xxh3_128)` = present.
/// Uses the caller's single-read `CredentialsStore` and never stores or logs plaintext.
/// How the bound brain is described to clients.
struct ActiveRoute {
    name: Option<String>,
    info: divekit_contract::ResidentRouteInfo,
}

impl ActiveRoute {
    fn of(plan: &RoutePlan) -> Self {
        let local_only = !route_plan_has_cloud(plan);
        match &plan.brain {
            BrainPlan::Disabled => Self {
                name: None,
                info: divekit_contract::ResidentRouteInfo {
                    provider: None,
                    model: None,
                    endpoint: None,
                    local_only,
                },
            },
            BrainPlan::Remote(route) => Self {
                name: Some(match &route.model {
                    Some(model) => format!("{}/{model}", route.provider_name),
                    None => route.provider_name.clone(),
                }),
                info: divekit_contract::ResidentRouteInfo {
                    provider: Some(route.provider_name.clone()),
                    model: route.model.clone(),
                    endpoint: sanitize_endpoint(route.endpoint.as_str()),
                    local_only,
                },
            },
        }
    }
}

fn role_credential_fingerprint(
    app: &AppConfig,
    role: &str,
    route: &crate::config::RoleRoute,
    store: &dyn crate::config::CredentialsStore,
) -> (u8, u128) {
    match app.active_provider(role, route) {
        Ok(Some(provider)) => match store.resolve(&provider) {
            Ok((Some(secret), _)) => (2, xxhash_rust::xxh3::xxh3_128(secret.expose().as_bytes())),
            Ok((None, _)) => (1, 0),
            Err(_) => (0, 0),
        },
        Ok(None) => (1, 0),
        Err(_) => (0, 0),
    }
}

fn speech_credential_fingerprint(
    app: &AppConfig,
    store: &dyn crate::config::CredentialsStore,
) -> (u8, u128) {
    if is_builtin_route_kind(app, &app.routing.speech, "passthrough") {
        role_credential_fingerprint(app, "brain", &app.routing.brain, store)
    } else if is_builtin_route_kind(app, &app.routing.speech, "disabled") {
        (1, 0)
    } else {
        role_credential_fingerprint(app, "speech", &app.routing.speech, store)
    }
}

#[cfg(feature = "voice-hub")]
type LocalSpeech = (
    kiki_dive_contract::voice_hub::VoiceScope,
    kiki_dive_contract::voice_hub::VoiceBinding,
    kiki_dive_contract::voice_hub::VoiceBinding,
    kiki_dive_contract::voice_hub::MicRoute,
);
#[cfg(not(feature = "voice-hub"))]
type LocalSpeech = ();

/// What a live rebind puts into force, in two parts: a change that has nothing to
/// do with listening must not reopen the microphone.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RouteSignature {
    /// Includes the brain when speech goes straight to it.
    listening: String,
    brain: String,
}

impl RouteSignature {
    /// `local_speech` is the recognizer that listens instead of `routing.speech`.
    fn of(
        app: &AppConfig,
        speech_key: (u8, u128),
        brain_key: (u8, u128),
        local_speech: Option<&LocalSpeech>,
    ) -> Self {
        use crate::config::ProviderConfig;
        let provider = |route: &crate::config::RoleRoute| {
            app.providers.get(route.provider()).map(|provider| ProviderConfig {
                display_name: None,
                ..provider.clone()
            })
        };
        let brain = format!(
            "{:?}",
            (&app.routing.brain, provider(&app.routing.brain), app.local_only, brain_key)
        );
        let mic_device = app
            .resolve_audio_input(None, None, false)
            .ok()
            .map(|resolved| resolved.effective.mic_device);
        let speech = &app.routing.speech;
        let recognizer = if let Some(local) = local_speech {
            format!("{local:?}")
        } else if is_builtin_route_kind(app, speech, "disabled") {
            String::new()
        } else if speech_needs_brain(app) {
            format!("{:?}", (speech, provider(speech), speech_key, &brain))
        } else {
            let provider = provider(speech).map(|provider| ProviderConfig {
                dialect: None,
                thinking: None,
                reasoning_effort: None,
                vision: None,
                vision_max_edge: None,
                vision_detail: None,
                cache: None,
                ..provider
            });
            format!("{:?}", (speech, provider, speech_key, app.local_only))
        };
        Self {
            listening: format!("{:?}", (recognizer, &app.control.speech_eot, mic_device)),
            brain,
        }
    }
}

/// Whether the microphone feeds the brain itself, or a connection shared with it.
fn speech_needs_brain(app: &AppConfig) -> bool {
    use crate::models::WireProtocol::{Aggregate, DashScopeRealtime, GeminiLive, OpenAiRealtime};
    let speech = &app.routing.speech;
    is_builtin_route_kind(app, speech, "passthrough")
        || app.providers.get(speech.provider()).is_none_or(|provider| {
            Catalog::builtin()
                .resolve_protocol(provider)
                .map_or(true, |wire| {
                    matches!(wire, Aggregate | DashScopeRealtime | GeminiLive | OpenAiRealtime)
                })
        })
}

fn sanitize_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = url::Url::parse(trimmed).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string().trim_end_matches('/').to_owned())
}

fn route_plan_has_cloud(plan: &RoutePlan) -> bool {
    use crate::models::{DecisionPlan, DisclosureTier, MotorPlan, SpeechPlan, VerificationPlan};
    let is_cloud = |route: &crate::models::ResolvedRoute| route.disclosure == DisclosureTier::Cloud;
    matches!(&plan.speech, SpeechPlan::Remote(r) if is_cloud(r))
        || matches!(&plan.brain, BrainPlan::Remote(r) if is_cloud(r))
        || matches!(&plan.decide, DecisionPlan::Composite { remote, .. } if is_cloud(remote))
        || matches!(&plan.motor, MotorPlan::Remote(r) if is_cloud(r))
        || matches!(
            &plan.verify,
            VerificationPlan::Remote(r) | VerificationPlan::OsThenRemote(r) if is_cloud(r)
        )
}

#[cfg(test)]
mod route_info_tests {
    use super::*;

    #[test]
    fn sanitize_endpoint_strips_credentials_query_and_fragment() {
        assert_eq!(
            sanitize_endpoint("https://alice:topsecret@api.example.com:8443/v1/?api_key=sk-123#frag"),
            Some("https://api.example.com:8443/v1".to_owned())
        );
        assert_eq!(
            sanitize_endpoint("  http://127.0.0.1:11434/v1/  "),
            Some("http://127.0.0.1:11434/v1".to_owned())
        );
        assert_eq!(sanitize_endpoint(""), None);
        assert_eq!(sanitize_endpoint("not a url"), None);
    }
}

#[cfg(test)]
mod apply_issue_tests {
    use super::*;

    #[test]
    fn everything_that_can_wait_for_a_restart_has_a_name_for_the_user() {
        for key in MODEL_KEYS.iter().chain(&CONTROL_KEYS).chain(&["watch", MIC_DEVICE_KEY]) {
            let told = needs_restart(key).describe();
            assert!(told.ends_with("：重启守护服务后生效") && !told.contains(key), "{key}: {told}");
        }
    }
}

#[cfg(test)]
mod route_signature_tests {
    use super::*;

    const SPEECH: &str = "version = 1\n[routing]\nspeech = \"asr\"\nbrain = \"chat\"\n[providers.asr]\nkind = \"openai-transcribe\"\nmodel = \"whisper-1\"\nendpoint = \"http://127.0.0.1:9/v1\"\n[providers.chat]\nkind = \"vllm\"\nmodel = \"m\"\n";

    fn app(source: &str) -> AppConfig {
        AppConfig::from_toml_str(source).unwrap()
    }

    fn signature(app: &AppConfig) -> RouteSignature {
        RouteSignature::of(app, (1, 0), (1, 0), None)
    }

    #[test]
    fn what_does_not_shape_listening_leaves_the_microphone_alone() {
        let before = signature(&app(SPEECH));
        let mut other = app(SPEECH);
        other.voice.tts = Some("reader".into());
        other.voice.selection_revision = 7;
        other.voice.default_idle_unload_secs = 60;
        other.control.pacing = crate::control::ActionPacing::Calm;
        let asr = other.providers.get_mut("asr").unwrap();
        asr.display_name = Some("我的听写".into());
        asr.vision = Some(false);
        other.providers.get_mut("chat").unwrap().display_name = Some("我的模型".into());
        assert_eq!(signature(&other), before);

        other.providers.get_mut("chat").unwrap().model = Some("n".into());
        let another_brain = signature(&other);
        assert_ne!(another_brain.brain, before.brain);
        assert_eq!(another_brain.listening, before.listening);
    }

    #[test]
    fn what_shapes_listening_opens_the_microphone_anew() {
        let before = signature(&app(SPEECH)).listening;
        let changes: [fn(&mut AppConfig); 4] = [
            |a| a.providers.get_mut("asr").unwrap().model = Some("whisper-2".into()),
            |a| a.providers.get_mut("asr").unwrap().endpoint = Some("http://127.0.0.1:8/v1".into()),
            |a| a.audio_input.mic_device = Some("desk mic".into()),
            |a| a.routing.speech = "disabled".into(),
        ];
        for (at, change) in changes.iter().enumerate() {
            let mut other = app(SPEECH);
            change(&mut other);
            assert_ne!(signature(&other).listening, before, "change {at}");
        }
        let other_key = RouteSignature::of(&app(SPEECH), (2, 5), (1, 0), None);
        assert_ne!(other_key.listening, before);
    }

    #[test]
    fn speech_through_the_brain_follows_the_brain() {
        let source = "version = 1\n[routing]\nspeech = \"passthrough\"\nbrain = \"live\"\n[providers.live]\nkind = \"gemini-live\"\nmodel = \"a\"\n";
        let before = signature(&app(source)).listening;
        let after = signature(&app(&source.replace("\"a\"", "\"b\""))).listening;
        assert_ne!(after, before);
    }

    #[cfg(feature = "voice-hub")]
    #[test]
    fn a_local_recognizer_does_not_depend_on_the_service_it_replaces() {
        use kiki_dive_contract::voice_hub::{MicRoute, VoiceBinding, VoiceScope};
        let local = |id: &str| {
            (
                VoiceScope::All,
                VoiceBinding::Profile { profile_id: id.into() },
                VoiceBinding::Disabled,
                MicRoute::SpeechText,
            )
        };
        let of = |app: &AppConfig, id: &str| {
            RouteSignature::of(app, (0, 0), (1, 0), Some(&local(id))).listening
        };
        let mut other = app(SPEECH);
        other.providers.get_mut("asr").unwrap().model = Some("whisper-2".into());
        assert_eq!(of(&other, "a"), of(&app(SPEECH), "a"));
        assert_ne!(of(&other, "a"), of(&other, "b"));
    }

    #[test]
    fn spawn_console_prefers_sibling_kiki_dive_and_never_passes_ui_to_kikidive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kikidive_exe = dir.path().join(if cfg!(target_os = "windows") {
            "kikidive.exe"
        } else {
            "kikidive"
        });
        assert_eq!(desktop_client(&kikidive_exe), None);
        let desktop_exe = dir.path().join(desktop_client_binary_name());
        std::fs::write(&desktop_exe, b"stub").unwrap();
        assert_eq!(desktop_client(&kikidive_exe), Some(desktop_exe));
    }

    async fn test_daemon_server(config_path: PathBuf, app: &AppConfig) -> DaemonServer {
        let desktop: Arc<dyn DesktopBackend> = Arc::new(crate::desktop::FakeDesktop::new());
        let overlay: Arc<dyn Overlay> = Arc::new(crate::overlay::NoopOverlay::new());
        let env_dir = config_path.parent().expect("config parent");
        let env_store = crate::config::EnvFileStore::new(env_dir.join("env"));
        let models = crate::models::routing::build_models_for_app(app, &env_store).unwrap();
        let control = ControlHandle::start_with_runtime(
            crate::control::ControlConfig::from(app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            crate::control::ControlRuntime::default(),
        )
        .await
        .expect("control handle");
        let ledger = Arc::new(JsonlLedger::new(env_dir.join("ledger")).unwrap());
        DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server")
    }

    #[tokio::test]
    async fn daemon_read_config_honors_legacy_fallback_primary_priority_and_strict_errors() {
        // 1. Target is config.toml while only legacy deskdive.toml exists on disk:
        //    startup `in_force`, hot reload `read_saved_config`, and first `UpdateSettings`
        //    must read legacy values and migrate losslessly into config.toml.
        let legacy_dir = tempfile::tempdir().expect("tempdir");
        let legacy_path = legacy_dir.path().join("deskdive.toml");
        let primary_path = legacy_dir.path().join("config.toml");
        let legacy_toml = concat!(
            "# keep-header\n",
            "version = 1\n",
            "custom_note = \"from-legacy\"\n",
            "[control.coexistence]\n",
            "deadband_px = 18\n",
            "[ui]\n",
            "motion_trail = false\n",
            "[ui.feedback]\n",
            "pointer_trail = false\n",
        );
        std::fs::write(&legacy_path, legacy_toml).expect("write legacy");

        // Deliberately pass default `app` (deadband_px != 18, motion_trail = true) to prove
        // `DaemonServer::new_with_options` loads `in_force` from disk fallback, not `app`.
        let server = test_daemon_server(primary_path.clone(), &AppConfig::default()).await;
        assert_eq!(server.in_force().control.coexistence.deadband_px, 18);
        let reloaded = server
            .read_saved_config()
            .await
            .expect("read_saved_config should read legacy deskdive.toml");
        assert_eq!(reloaded.control.coexistence.deadband_px, 18);
        assert!(!reloaded.ui.feedback.pointer_trail);
        let status = server.status().await.expect("status");
        assert!(status.config_error.is_none());

        // Trigger real IPC UpdateSettings -> must write config.toml preserving legacy keys/comments
        // without mutating legacy deskdive.toml.
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-j2-1-legacy-{}",
                uuid::Uuid::new_v4().simple()
            ))
        } else {
            legacy_dir.path().join("daemon-j2-1.sock")
        };
        let handle = spawn_ipc_server(pipe.clone(), server.clone()).expect("spawn ipc");
        let client = LocalIpcClient::new(pipe);
        let resp = client
            .request(IpcRequest::UpdateSettings(RuntimeSettingsPatch {
                motion_trail: Some(false),
                ..Default::default()
            }))
            .await
            .expect("update settings ipc");
        assert!(
            matches!(resp, IpcResponse::Settings(ref s) if !s.motion_trail),
            "expected Settings response with motion_trail=false, got {resp:?}"
        );
        let _ = client.request(IpcRequest::Shutdown).await;
        handle.abort();

        assert!(
            primary_path.exists(),
            "first write must create config.toml"
        );
        assert_eq!(
            std::fs::read_to_string(&legacy_path).expect("read legacy"),
            legacy_toml,
            "legacy deskdive.toml must remain untouched"
        );
        let written_raw = std::fs::read_to_string(&primary_path).expect("read config.toml");
        assert!(written_raw.contains("# keep-header"));
        assert!(written_raw.contains("custom_note = \"from-legacy\""));
        let written_loaded =
            crate::config::load_app_config_lenient(&primary_path).expect("parse config.toml");
        assert_eq!(written_loaded.config.control.coexistence.deadband_px, 18);
        assert!(!written_loaded.config.ui.feedback.pointer_trail);

        // 2. Both config.toml and deskdive.toml exist -> config.toml takes precedence.
        let both_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            both_dir.path().join("deskdive.toml"),
            "version = 1\n[control.coexistence]\ndeadband_px = 11\n",
        )
        .expect("write legacy");
        let both_primary = both_dir.path().join("config.toml");
        std::fs::write(
            &both_primary,
            "version = 1\n[control.coexistence]\ndeadband_px = 24\n",
        )
        .expect("write primary");
        let both_server = test_daemon_server(both_primary.clone(), &AppConfig::default()).await;
        assert_eq!(both_server.in_force().control.coexistence.deadband_px, 24);
        assert_eq!(
            both_server
                .read_saved_config()
                .await
                .expect("read primary")
                .control
                .coexistence
                .deadband_px,
            24
        );

        // 3. Corrupt config.toml alongside valid deskdive.toml -> must return Err, never downgrade.
        std::fs::write(&both_primary, "version = [").expect("corrupt primary");
        assert!(
            both_server.read_config().await.is_err(),
            "corrupt config.toml must error instead of falling back to deskdive.toml"
        );
        let err_status = both_server.status().await.expect("status");
        assert!(
            err_status.config_error.is_some(),
            "status must surface config_error on corrupt primary"
        );

        // 4. Explicit custom missing path next to valid deskdive.toml -> Ok(None), never peeks sibling.
        let custom_missing = both_dir.path().join("missing-custom.toml");
        let custom_server = test_daemon_server(custom_missing, &AppConfig::default()).await;
        assert!(
            custom_server
                .read_config()
                .await
                .expect("missing custom path returns Ok(None)")
                .is_none(),
            "missing non-config.toml path must not fall back to sibling deskdive.toml"
        );
    }
}
