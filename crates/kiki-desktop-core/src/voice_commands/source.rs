//! The one speech source in use each way, and switching it.
//!
//! The configuration has a binding per voice slot and a separately chosen
//! service, and either could be left over from an earlier choice. These types
//! say which one counts, and switching clears the rest.

use kiki_dive_contract::{
    TtsBackendKind, TtsProfileConfig,
    voice_hub::{
        DaemonVoiceApplyPayload, MicRoute, SelectVoiceModelRequest, SelectVoiceStatus,
        SetVoiceResidencyRequest, VoiceBinding, VoiceError, VoiceResidencyAction, VoiceScope,
        VoiceSlot,
    },
};
use kiki_dive_runtime::{
    config::{AppConfig, RoleRoute, VoiceConfig},
    daemon::{DaemonIpc, IpcRequest, LocalIpcClient},
};

use super::{
    VOICE_IPC_APPLY_TIMEOUT, VOICE_IPC_CONTROL_TIMEOUT, emit_runtime_state, fetch_voice_state,
    live::{apply_voice_to_live_daemon_only, config_dir_id, reload_playback, save_voice_settings},
    selection::select_locked,
};
#[cfg(feature = "voice-hub")]
use super::live::{sync_active_skydive_gate_from_voice_state, tell_fallback};
use crate::{commands::DesktopAppState, host::DesktopApp};

/// Every scope a slot can be bound in, the widest first.
pub(super) const SCOPES: [VoiceScope; 3] =
    [VoiceScope::All, VoiceScope::Chat, VoiceScope::Skydive];

/// What reads replies aloud.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeechOutputSource {
    Off,
    /// The voice that comes with the operating system.
    SystemVoice { voice: Option<String> },
    /// A downloaded model or one of the user's own providers.
    VoiceHub { binding: VoiceBinding },
    /// A service in `tts_profiles`.
    Service { profile: String },
}

impl SpeechOutputSource {
    #[must_use]
    pub fn of(cfg: &AppConfig) -> Self {
        let tts = cfg.delivery.tts.as_ref();
        let bound = first_binding(&cfg.voice, VoiceSlot::Tts);
        match tts.and_then(|tts| tts.backend).unwrap_or_default() {
            TtsBackendKind::Disabled => Self::Off,
            TtsBackendKind::Winrt => Self::SystemVoice {
                voice: match bound {
                    Some((_, VoiceBinding::SystemVoice { voice })) => voice,
                    _ => None,
                },
            },
            TtsBackendKind::VoiceHub => match bound {
                Some((_, binding)) => Self::VoiceHub { binding },
                None => Self::Off,
            },
            TtsBackendKind::OpenAiCompatible
            | TtsBackendKind::Elevenlabs
            | TtsBackendKind::Bridge => Self::Service {
                profile: tts.and_then(|tts| tts.profile.clone()).unwrap_or_default(),
            },
        }
    }
}

/// What turns the user's speech into text.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeechInputSource {
    Off,
    /// The assistant's model hears the microphone itself; nothing is transcribed.
    EngineAudio,
    /// A downloaded model or one of the user's own providers.
    VoiceHub {
        binding: VoiceBinding,
        mic_route: MicRoute,
    },
    /// A service in `providers`.
    Provider { id: String },
}

impl SpeechInputSource {
    #[must_use]
    pub fn of(cfg: &AppConfig) -> Self {
        let bound = first_binding(&cfg.voice, VoiceSlot::Asr);
        let route = cfg.routing.speech.provider();
        match bound {
            Some((
                scope,
                binding @ (VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }),
            )) if route == "voice-hub"
                || cfg.voice.mic_route_for(scope) == MicRoute::SpeechText =>
            {
                Self::VoiceHub {
                    binding,
                    mic_route: cfg.voice.mic_route_for(scope),
                }
            }
            Some((_, VoiceBinding::NativeEngine)) if matches!(route, "disabled" | "voice-hub") => {
                Self::EngineAudio
            }
            _ => match route {
                "disabled" | "voice-hub" => Self::Off,
                "passthrough" => Self::EngineAudio,
                id => Self::Provider { id: id.to_owned() },
            },
        }
    }
}

/// The backend that speaks for a service of the user's.
pub(super) fn service_backend(profile: &TtsProfileConfig) -> TtsBackendKind {
    match profile.backend {
        TtsBackendKind::Disabled => TtsBackendKind::OpenAiCompatible,
        backend => backend,
    }
}

/// Every slot that is bound to something, with what.
pub(super) fn bound_slots(voice: &VoiceConfig) -> Vec<(VoiceScope, VoiceSlot, VoiceBinding)> {
    [VoiceSlot::Asr, VoiceSlot::Refiner, VoiceSlot::Tts]
        .into_iter()
        .flat_map(|slot| SCOPES.map(|scope| (scope, slot)))
        .map(|(scope, slot)| (scope, slot, voice.desired_binding(scope, slot)))
        .filter(|(_, _, binding)| *binding != VoiceBinding::Disabled)
        .collect()
}

fn first_binding(voice: &VoiceConfig, slot: VoiceSlot) -> Option<(VoiceScope, VoiceBinding)> {
    SCOPES
        .into_iter()
        .map(|scope| (scope, voice.desired_binding(scope, slot)))
        .find(|(_, binding)| *binding != VoiceBinding::Disabled)
}

/// Unbinds `slot` everywhere. Returns where it was bound.
pub(super) fn clear_bindings(voice: &mut VoiceConfig, slot: VoiceSlot) -> Vec<VoiceScope> {
    let bound = SCOPES
        .into_iter()
        .filter(|scope| voice.desired_binding(*scope, slot) != VoiceBinding::Disabled)
        .collect();
    for scope in [VoiceScope::Chat, VoiceScope::Skydive] {
        voice
            .desired_bindings
            .remove(&VoiceConfig::slot_key(scope, slot));
    }
    voice.set_desired_binding(VoiceScope::All, slot, VoiceBinding::Disabled);
    bound
}

/// Makes `source` the only thing that reads replies aloud. Returns what the
/// running service has not taken; the choice is saved either way.
///
/// # Errors
/// Nothing changed.
pub async fn set_speech_output_source(
    app: &DesktopApp,
    source: SpeechOutputSource,
) -> Result<Vec<String>, VoiceError> {
    set_speech_output_source_impl(app, Some(app), source).await
}

pub async fn set_speech_output_source_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    source: SpeechOutputSource,
) -> Result<Vec<String>, VoiceError> {
    let _guard = state.voice_mutation_lock.lock().await;
    let binding = match source {
        SpeechOutputSource::Off => VoiceBinding::Disabled,
        SpeechOutputSource::SystemVoice { voice } => VoiceBinding::SystemVoice { voice },
        SpeechOutputSource::VoiceHub { binding } => binding,
        SpeechOutputSource::Service { profile } => {
            return use_service(state, app, VoiceSlot::Tts, |cfg| {
                let backend = service_backend(
                    cfg.tts_profiles
                        .get(&profile)
                        .ok_or("找不到这个语音服务，它可能已被删除。")?,
                );
                let tts = cfg.delivery.tts.get_or_insert_default();
                tts.backend = Some(backend);
                tts.profile = Some(profile);
                Ok(())
            })
            .await;
        }
    };
    use_binding(state, app, VoiceSlot::Tts, binding, None).await
}

/// Makes `source` the only thing that hears the user. Returns what the running
/// service has not taken; the choice is saved either way.
///
/// # Errors
/// Nothing changed.
pub async fn set_speech_input_source(
    app: &DesktopApp,
    source: SpeechInputSource,
) -> Result<Vec<String>, VoiceError> {
    set_speech_input_source_impl(app, Some(app), source).await
}

pub async fn set_speech_input_source_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    source: SpeechInputSource,
) -> Result<Vec<String>, VoiceError> {
    let _guard = state.voice_mutation_lock.lock().await;
    let (binding, mic_route) = match source {
        SpeechInputSource::Off => (VoiceBinding::Disabled, None),
        SpeechInputSource::EngineAudio => (VoiceBinding::NativeEngine, Some(MicRoute::EngineAudio)),
        SpeechInputSource::VoiceHub { binding, mic_route } => (binding, Some(mic_route)),
        SpeechInputSource::Provider { id } => {
            return use_service(state, app, VoiceSlot::Asr, |cfg| {
                if !cfg.providers.contains_key(&id) {
                    return Err("找不到这个识别服务，它可能已被删除。".to_owned());
                }
                cfg.routing.speech = RoleRoute::Named(id);
                Ok(())
            })
            .await;
        }
    };
    use_binding(state, app, VoiceSlot::Asr, binding, mic_route).await
}

async fn use_binding(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    slot: VoiceSlot,
    binding: VoiceBinding,
    mic_route: Option<MicRoute>,
) -> Result<Vec<String>, VoiceError> {
    let (cfg, _, _) = state.load_config_checked();
    let narrower: Vec<VoiceScope> = [VoiceScope::Chat, VoiceScope::Skydive]
        .into_iter()
        .filter(|scope| cfg.voice.desired_binding(*scope, slot) != VoiceBinding::Disabled)
        .collect();
    let request = SelectVoiceModelRequest {
        request_id: String::new(),
        scope: VoiceScope::All,
        slot,
        binding,
        mic_route,
        expected_selection_revision: cfg.voice.selection_revision,
    };
    let result = select_locked(state, app, request, true).await?;
    if result.status == SelectVoiceStatus::Reverted {
        return Err(result.error.unwrap_or_else(|| {
            VoiceError::new(
                "reverted",
                "select",
                "没有切换成功，仍在使用原来的选择。",
                true,
            )
        }));
    }
    let mut not_applied: Vec<String> = result.error.into_iter().map(|err| err.message).collect();
    not_applied.extend(release(state, app, slot, &narrower).await);
    Ok(not_applied)
}

async fn use_service(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    slot: VoiceSlot,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<Vec<String>, VoiceError> {
    let mut released = Vec::new();
    let saved = save_voice_settings(state, app, |cfg| {
        released = clear_bindings(&mut cfg.voice, slot);
        cfg.voice.selection_revision = cfg.voice.selection_revision.saturating_add(1);
        edit(cfg)
    })
    .map_err(|err| VoiceError::new("io_error", "select", err, false))?;
    // Letting go of the widest scope is also what has listening start again with
    // the service.
    if !released.contains(&VoiceScope::All) {
        released.push(VoiceScope::All);
    }
    let mut not_applied = release(state, app, slot, &released).await;
    if slot == VoiceSlot::Tts {
        not_applied.extend(reload_playback(state, saved.config.local_only).await);
    }
    Ok(not_applied)
}

async fn release(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    slot: VoiceSlot,
    scopes: &[VoiceScope],
) -> Vec<String> {
    let slots: Vec<_> = scopes.iter().map(|scope| (*scope, slot)).collect();
    rebind_live(state, app, &slots, &VoiceBinding::Disabled).await
}

/// Has the running service let go of what it holds for `slots` and use `binding`
/// there, as the saved configuration already says. Returns what it did not take.
pub(super) async fn rebind_live(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    slots: &[(VoiceScope, VoiceSlot)],
    binding: &VoiceBinding,
) -> Vec<String> {
    let mut problems: Vec<String> = Vec::new();
    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_CONTROL_TIMEOUT);
    let (cfg, _, _) = state.load_config_checked();
    for (scope, slot) in slots {
        // Unloading frees the files, but also keeps the slot off until it is
        // bound again, so it comes first.
        let _ = client
            .request(IpcRequest::VoiceUnload(SetVoiceResidencyRequest {
                scope: *scope,
                slot: *slot,
                action: VoiceResidencyAction::Unload,
                idle_unload_secs: None,
            }))
            .await;
        let payload = DaemonVoiceApplyPayload {
            config_dir_id: config_dir_id(state),
            session_epoch: state.assistant_power.current_epoch(),
            selection_revision: cfg.voice.selection_revision,
            operation_id: format!("vop-rebind-{}", uuid::Uuid::new_v4()),
            scope: *scope,
            slot: *slot,
            binding: binding.clone(),
            mic_route: None,
        };
        let problem =
            match apply_voice_to_live_daemon_only(state, payload.clone(), VOICE_IPC_APPLY_TIMEOUT)
                .await
            {
                Ok(Some(result)) => result.error,
                // Nothing is running, so nothing holds it.
                Ok(None) => {
                    #[cfg(feature = "voice-hub")]
                    tell_fallback(state, payload);
                    None
                }
                Err(err) => Some(err),
            };
        // Every scope switches the same listening, and fails the same way.
        if let Some(problem) = problem
            && !problems.contains(&problem.message)
        {
            problems.push(problem.message);
        }
    }
    if !slots.is_empty() {
        #[cfg(feature = "voice-hub")]
        sync_active_skydive_gate_from_voice_state(state, app).await;
        emit_runtime_state(app, &fetch_voice_state(state).await);
    }
    problems
}
