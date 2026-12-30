//! The state every command works on.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicU64},
};

use divekit_contract::OverlaySessionState;
use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    config::{
        AppConfig, InvalidField, default_config_dir,
        persist::update_app_config,
    },
    control::ControlSurfaceState,
    daemon::ipc::default_ipc_endpoint,
    delivery::UserMessageDeliveryService,
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    ActiveEngineSession, ByokTaskTracker, CONFIG_FILE_NAME, DaemonLifecycleState, EmbeddedDaemonHandle, ProviderCheck,
    ServiceLinks, TurnProgress, UnsavedChanges, capsule_mode_from_style, friendly_write_error,
    horizontal_anchor_from_config, load_config_from_dir, read_chat_auto_compact_tokens_from_dir, rejection,
    save_config_to_dir,
};
use crate::{
    assistant_power::{AssistantPowerController, AssistantSnapshot},
    capsule::{self, CapsuleStateEvent},
    mic_test::MicLevelTester,
    skydive_oauth::OAuthLoginHandle,
};

/// Why a change of the configuration is not on disk.
pub(super) struct ConfigNotSaved {
    pub message: String,
    /// What it was to be changed from and to, when only the writing failed.
    pub lost: Option<Box<(AppConfig, AppConfig)>>,
}

/// What [`DesktopAppState::try_update_config`] left on disk.
pub(super) struct SavedConfig {
    pub config: AppConfig,
    /// Values that are not valid; only the others were saved.
    pub rejected: Vec<InvalidField>,
    /// Dotted keys of what is different now.
    pub changed: Vec<String>,
}

impl From<String> for ConfigNotSaved {
    fn from(message: String) -> Self {
        Self { message, lost: None }
    }
}

pub struct DesktopAppState {
    pub config_dir: PathBuf,
    pub ipc_endpoint: PathBuf,
    pub session_state: Mutex<OverlaySessionState>,
    pub capsule_state: Mutex<CapsuleStateEvent>,
    pub capsule: capsule::CapsuleMemory,
    /// Held from reading the configuration to writing it, so two changes never
    /// overwrite each other.
    config_write: Mutex<()>,
    pub oauth_login: Arc<Mutex<Option<OAuthLoginHandle>>>,
    pub embedded_daemon: Arc<tokio::sync::Mutex<Option<EmbeddedDaemonHandle>>>,
    pub(super) service_links: Mutex<Option<ServiceLinks>>,
    pub(super) device_authority: Mutex<Option<(uuid::Uuid, divekit_devices::DeviceIpcClient)>>,
    pub daemon_lifecycle: Mutex<DaemonLifecycleState>,
    pub daemon_last_error: Mutex<Option<String>>,
    pub active_engine_session: Arc<Mutex<Option<ActiveEngineSession>>>,
    pub active_engine_join: Arc<tokio::sync::Mutex<Option<(u64, tokio::task::JoinHandle<()>)>>>,
    pub byok_tracker: Arc<ByokTaskTracker>,
    /// Live proactive Chat auto-compaction threshold (`0` = disabled), initialized from
    /// `[chat].auto_compact_tokens` and updated atomically on config save so in-flight
    /// Chat sessions adopt new thresholds immediately.
    pub chat_auto_compact_threshold_live: Arc<AtomicU64>,
    pub(super) stop_in_flight: Mutex<Option<tokio::sync::watch::Receiver<Option<AssistantSnapshot>>>>,
    pub assistant_power: Arc<AssistantPowerController>,
    pub mic_tester: Arc<MicLevelTester>,
    pub voice_preview_cancel: Arc<Mutex<Option<CancellationToken>>>,
    /// Held while a preview has changed how another process's service speaks.
    pub(super) voice_preview_borrows: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "voice-hub")]
    pub voice_models: Arc<crate::voice_models::VoiceModelManager>,
    #[cfg(feature = "voice-hub")]
    fallback_voice_runtime: Mutex<Option<Arc<kiki_dive_runtime::models::voice::VoiceRuntime>>>,
    pub(super) turn: Mutex<Option<TurnProgress>>,
    /// The service's own controls; `None` while none is connected.
    pub(super) control_surface: Mutex<Option<ControlSurfaceState>>,
    /// The start that waits for the desktop to come back.
    pub(super) desktop_wait: Mutex<Option<DropGuard>>,
    pub(super) unsaved: Mutex<UnsavedChanges>,
    pub(super) provider_checks: Mutex<BTreeMap<String, ProviderCheck>>,
    pub(crate) skydive_access: Mutex<crate::skydive_oauth::AccessRecord>,
    pub(super) voice_speech_dedupe: Arc<Mutex<std::collections::VecDeque<(u64, u64, String)>>>,
    pub(super) voice_chat_first_turn_pending: Arc<Mutex<Option<Arc<CancellationToken>>>>,
    pub voice_mutation_lock: Arc<tokio::sync::Mutex<()>>,
    pub auto_spawn_embedded_daemon: bool,
    /// The embedded service gets a pretend desktop: no display, no key hooks.
    #[cfg(test)]
    pub(crate) simulated_service: std::sync::atomic::AtomicBool,
    /// How often that service was started, and how many more starts find the
    /// display asleep.
    #[cfg(test)]
    pub(crate) starts: std::sync::atomic::AtomicU32,
    #[cfg(test)]
    pub(crate) starts_asleep: std::sync::atomic::AtomicU32,
    /// The embedded service opens no window and gets a pretend desktop. The app
    /// (`DesktopAppState::new`) has it off; an isolated instance
    /// (`DesktopAppState::with_config_dir`) has it on, so that no test shows
    /// anything or works the mouse and keyboard of whoever runs it.
    pub embedded_daemon_headless: bool,
}

impl DesktopAppState {
    #[must_use]
    pub fn new() -> Self {
        let config_dir = default_config_dir().unwrap_or_else(|| PathBuf::from(".kikidive"));
        let ipc_endpoint = std::env::var("RUSTCUA_IPC_ENDPOINT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_ipc_endpoint);
        Self {
            daemon_lifecycle: Mutex::new(DaemonLifecycleState::Starting),
            embedded_daemon_headless: false,
            ..Self::at(config_dir, ipc_endpoint)
        }
    }

    /// A state of its own, away from the user's: no windows, its own endpoint.
    #[must_use]
    pub fn with_config_dir(config_dir: PathBuf) -> Self {
        #[cfg(windows)]
        let ipc_endpoint = PathBuf::from(format!(r"\\.\pipe\kiki-dive-test-{}", uuid::Uuid::new_v4()));
        #[cfg(not(windows))]
        let ipc_endpoint = config_dir.join("ipc");
        Self::at(config_dir, ipc_endpoint)
    }

    fn at(config_dir: PathBuf, ipc_endpoint: PathBuf) -> Self {
        let initial_cfg = load_config_from_dir(&config_dir).0;
        let mode = capsule_mode_from_style(initial_cfg.ui.capsule_style);
        let initial_capsule = CapsuleStateEvent {
            visible: initial_cfg.ui.capsule_visible,
            mode,
            anchor: horizontal_anchor_from_config(initial_cfg.ui.capsule_anchor),
            position: initial_cfg.ui.capsule_position,
            layout_revision: 0,
            metrics: Some(capsule::layout::capsule_layout_metrics(mode, 0.0, 1920.0, 1040.0)),
            in_screenshots: None,
        };
        let assistant_power = Arc::new(AssistantPowerController::from_config(&initial_cfg));
        if let Some(pointer) = crate::session_trace::load_active_conversation_pointer(&config_dir.join("run")) {
            assistant_power.hydrate_conversation_pointer(pointer);
        }
        let chat_auto_compact_threshold_live =
            Arc::new(AtomicU64::new(read_chat_auto_compact_tokens_from_dir(&config_dir)));
        #[cfg(feature = "voice-hub")]
        let voice_models = Arc::new(crate::voice_models::VoiceModelManager::new(config_dir.clone()));
        Self {
            config_dir,
            ipc_endpoint,
            session_state: Mutex::new(OverlaySessionState::Idle),
            capsule_state: Mutex::new(initial_capsule),
            capsule: capsule::CapsuleMemory::default(),
            config_write: Mutex::new(()),
            oauth_login: Arc::new(Mutex::new(None)),
            embedded_daemon: Arc::new(tokio::sync::Mutex::new(None)),
            service_links: Mutex::new(None),
            device_authority: Mutex::new(None),
            #[cfg(test)]
            simulated_service: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            starts: std::sync::atomic::AtomicU32::new(0),
            #[cfg(test)]
            starts_asleep: std::sync::atomic::AtomicU32::new(0),
            daemon_lifecycle: Mutex::new(DaemonLifecycleState::Stopped),
            daemon_last_error: Mutex::new(None),
            active_engine_session: Arc::new(Mutex::new(None)),
            active_engine_join: Arc::new(tokio::sync::Mutex::new(None)),
            byok_tracker: Arc::new(ByokTaskTracker::new()),
            chat_auto_compact_threshold_live,
            stop_in_flight: Mutex::new(None),
            assistant_power,
            mic_tester: Arc::new(MicLevelTester::new()),
            voice_preview_cancel: Arc::new(Mutex::new(None)),
            voice_preview_borrows: Arc::default(),
            #[cfg(feature = "voice-hub")]
            voice_models,
            #[cfg(feature = "voice-hub")]
            fallback_voice_runtime: Mutex::new(None),
            turn: Mutex::new(None),
            control_surface: Mutex::new(None),
            desktop_wait: Mutex::new(None),
            unsaved: Mutex::default(),
            provider_checks: Mutex::default(),
            skydive_access: Mutex::default(),
            voice_speech_dedupe: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            voice_chat_first_turn_pending: Arc::new(Mutex::new(None)),
            voice_mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            auto_spawn_embedded_daemon: true,
            embedded_daemon_headless: true,
        }
    }

    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE_NAME)
    }

    /// Returns the actual readable config path on disk (`config.toml` first, falling back
    /// to legacy `deskdive.toml` / `~/.config/deskdive/{config,deskdive}.toml`), or `None`
    /// when no file exists yet.
    #[must_use]
    pub fn config_source_path(&self) -> Option<(PathBuf, bool)> {
        kiki_dive_runtime::config::resolve_readable_config_toml(&self.config_dir)
    }

    pub fn active_session(&self) -> Option<ActiveEngineSession> {
        self.active_engine_session
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn has_embedded_daemon(&self) -> bool {
        self.embedded_daemon
            .try_lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    pub fn embedded_delivery_service(&self) -> Option<Arc<UserMessageDeliveryService>> {
        self.embedded_daemon
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|h| h.server.delivery_service()))
    }

    #[cfg(feature = "voice-hub")]
    pub fn embedded_voice_runtime(&self) -> Option<Arc<kiki_dive_runtime::models::voice::VoiceRuntime>> {
        self.embedded_daemon
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|h| h.server.voice_runtime().cloned()))
    }

    /// Single persistent lazy `VoiceRuntime` fallback per `DesktopAppState`, used ONLY when
    /// running headless without an embedded/external daemon (or for in-process unsaved draft
    /// operations that must not send unsaved draft secrets across external IPC).
    #[cfg(feature = "voice-hub")]
    pub fn fallback_voice_runtime(&self) -> Arc<kiki_dive_runtime::models::voice::VoiceRuntime> {
        let mut guard = self
            .fallback_voice_runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let (cfg, _, _) = self.load_config_checked();
        let rt = kiki_dive_runtime::models::voice::VoiceRuntime::new(
            self.config_dir.clone(),
            &cfg.voice,
            kiki_dive_contract::voice_hub::VoiceHostKind::Embedded,
        );
        rt.set_wake_required(cfg.control.wake_enabled);
        *guard = Some(Arc::clone(&rt));
        rt
    }

    #[cfg(feature = "voice-hub")]
    pub fn existing_fallback_voice_runtime(
        &self,
    ) -> Option<Arc<kiki_dive_runtime::models::voice::VoiceRuntime>> {
        self.fallback_voice_runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Cancel all active in-process voice operations (called on assistant `On -> Off` and app exit).
    pub fn cancel_active_voice_operations(&self) {
        #[cfg(feature = "voice-hub")]
        {
            if let Some(rt) = self.embedded_voice_runtime() {
                for op in rt.snapshot().operations {
                    if !op.phase.is_terminal() {
                        let _ = rt.cancel_operation(&op.operation_id);
                    }
                }
            }
            if let Some(rt) = self.existing_fallback_voice_runtime() {
                for op in rt.snapshot().operations {
                    if !op.phase.is_terminal() {
                        let _ = rt.cancel_operation(&op.operation_id);
                    }
                }
            }
        }
    }

    pub fn shared_duplex_gate(&self) -> Option<Arc<AudioDuplexGate>> {
        self.embedded_delivery_service()
            .map(|service| Arc::clone(service.duplex_gate()))
    }

    pub fn current_lifecycle(&self) -> DaemonLifecycleState {
        self.daemon_lifecycle
            .lock()
            .map(|g| *g)
            .unwrap_or(DaemonLifecycleState::Stopped)
    }

    pub fn set_lifecycle(&self, next: DaemonLifecycleState, error_detail: Option<String>) {
        if let Ok(mut guard) = self.daemon_lifecycle.lock() {
            *guard = next;
        }
        if let Ok(mut err_guard) = self.daemon_last_error.lock() {
            *err_guard = match next {
                DaemonLifecycleState::WaitingForDesktop | DaemonLifecycleState::Error => error_detail,
                _ => None,
            };
        }
    }

    /// Loads `config.toml` (or read-only fallback `deskdive.toml` / `~/.config/deskdive`),
    /// returning the default configuration when the file is missing or invalid.
    pub fn load_config(&self) -> AppConfig {
        load_config_from_dir(&self.config_dir).0
    }

    pub fn load_config_checked(&self) -> (AppConfig, bool, Option<String>) {
        load_config_from_dir(&self.config_dir)
    }

    /// The saved configuration, for what would mislead if it showed the defaults.
    pub(super) fn readable_config(&self) -> Result<AppConfig, String> {
        match self.load_config_checked() {
            (config, _, None) => Ok(config),
            (_, _, Some(error)) => Err(error),
        }
    }

    /// Changes the saved configuration: reads it, applies `edit`, writes it back,
    /// as one step. Fields `edit` leaves alone keep what is on disk.
    ///
    /// # Errors
    /// The file on disk is unreadable (it is left as it is), `edit` declined, or
    /// it could not be written; or some values are not valid, and only the others
    /// were saved.
    pub fn update_config(&self, edit: impl FnOnce(&mut AppConfig) -> Result<(), String>) -> Result<AppConfig, String> {
        let saved = self
            .try_update_config(|cfg| edit(cfg).map(|()| Vec::new()))
            .map_err(|failure| failure.message)?;
        if saved.rejected.is_empty() {
            Ok(saved.config)
        } else {
            Err(rejection(&saved.rejected))
        }
    }

    /// [`update_config`](Self::update_config), telling apart what was saved and
    /// what was not. `edit` returns the keys it set on purpose even where the
    /// value is the default. An error means that nothing was saved.
    pub(super) fn try_update_config(
        &self,
        edit: impl FnOnce(&mut AppConfig) -> Result<Vec<String>, String>,
    ) -> Result<SavedConfig, ConfigNotSaved> {
        let _writing = self
            .config_write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut cfg, _, load_error) = self.load_config_checked();
        if let Some(err) = load_error {
            return Err(err.into());
        }
        let before = cfg.clone();
        let edited = edit(&mut cfg)?;
        if cfg == before && edited.is_empty() {
            return Ok(SavedConfig {
                config: cfg,
                rejected: Vec::new(),
                changed: Vec::new(),
            });
        }
        let path = self.config_path();
        let edited_keys = edited.clone();
        let mut changed = edited.clone();
        let written = update_app_config(&path, |on_disk| {
            // Another program wrote the target (or modified the legacy seed) since it was
            // read above; replay only this edit's delta onto the latest locked source.
            let merged = (*on_disk != before)
                .then(|| UnsavedChanges::between(&before, &cfg).made_to(on_disk).ok())
                .flatten();
            *on_disk = merged.unwrap_or_else(|| cfg.clone());
            edited
        });
        let report = match written {
            Ok(report) => report,
            Err(err) => {
                return Err(ConfigNotSaved {
                    message: friendly_write_error(&err),
                    lost: Some(Box::new((before, cfg))),
                });
            }
        };
        let different = UnsavedChanges::between(&before, &report.config).names();
        let rejected = if edited_keys.is_empty() {
            report.rejected
        } else {
            report
                .rejected
                .into_iter()
                .filter(|field| {
                    let overlaps = |a: &str, b: &str| {
                        a.strip_prefix(b)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                            || b.strip_prefix(a)
                                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                    };
                    edited_keys
                        .iter()
                        .any(|key| overlaps(&field.path, key) || overlaps(&field.isolated_path, key))
                })
                .collect()
        };
        if !rejected.is_empty() && different.is_empty() {
            return Err(rejection(&rejected).into());
        }
        changed.extend(different);
        // Without a daemon nothing else tells it.
        #[cfg(feature = "voice-hub")]
        if let Some(rt) = self.existing_fallback_voice_runtime() {
            rt.set_wake_required(report.config.control.wake_enabled);
        }
        Ok(SavedConfig {
            config: report.config,
            rejected,
            changed,
        })
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<(), String> {
        save_config_to_dir(&self.config_dir, cfg)
    }
}
