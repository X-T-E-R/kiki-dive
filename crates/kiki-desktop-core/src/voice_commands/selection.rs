//! Which voice engine is used, and whether it stays loaded.

use kiki_dive_contract::{
    TtsBackendKind,
    voice_hub::{
        CatalogEntryKind, DaemonVoiceApplyPayload, InstalledPackageReceipt, MicRoute,
        SelectVoiceModelRequest, SelectVoiceResult, SelectVoiceStatus, SetVoiceResidencyRequest,
        SetVoiceResidencyResult, VoiceBinding, VoiceDefinitionKind, VoiceError,
        VoiceResidencyAction, VoiceScope, VoiceSlot, VoiceSlotPhase, VoiceSlotState,
    },
};
#[cfg(feature = "voice-hub")]
use kiki_dive_runtime::models::voice::{
    VoiceDefinitionStore, receipts::load_receipt, sherpa_tts::validate_tts_recipe_for_selection,
};
use kiki_dive_runtime::{
    config::{AppConfig, RoleRoute, VoiceConfig},
    daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
};

use super::{
    VOICE_IPC_APPLY_TIMEOUT, VOICE_IPC_CONTROL_TIMEOUT, emit_runtime_state, fetch_voice_state,
    live::{apply_voice_to_live_daemon_only, config_dir_id, reload_playback, save_voice_settings},
    source::{SCOPES, clear_bindings},
};
#[cfg(feature = "voice-hub")]
use super::{
    live::{sync_active_skydive_gate_from_voice_state, tell_fallback},
    offline_capabilities,
};
use crate::{
    commands::{DesktopAppState, DesktopConfigSnapshot},
    host::DesktopApp,
};

fn any_scope_uses_voice_hub(voice: &VoiceConfig, slot: VoiceSlot) -> bool {
    SCOPES
        .into_iter()
        .any(|scope| {
            matches!(
                voice.desired_binding(scope, slot),
                VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
            )
        })
}

fn any_scope_uses_system_voice(voice: &VoiceConfig, slot: VoiceSlot) -> bool {
    SCOPES
        .into_iter()
        .any(|scope| matches!(voice.desired_binding(scope, slot), VoiceBinding::SystemVoice { .. }))
}

pub(super) fn sync_config_routes_for_voice_binding(
    cfg: &mut AppConfig,
    scope: VoiceScope,
    slot: VoiceSlot,
    binding: &VoiceBinding,
    mic_route: Option<MicRoute>,
) {
    cfg.voice.set_desired_binding(scope, slot, binding.clone());
    if let Some(route) = mic_route {
        let scope_key = match scope {
            VoiceScope::All => "all",
            VoiceScope::Chat => "chat",
            VoiceScope::Skydive => "skydive",
        };
        cfg.voice.mic_routes.insert(scope_key.to_owned(), route);
    }

    match slot {
        VoiceSlot::Asr => {
            if any_scope_uses_voice_hub(&cfg.voice, VoiceSlot::Asr) {
                cfg.routing.speech = RoleRoute::Named("voice-hub".to_owned());
            } else if cfg.routing.speech.provider() == "voice-hub" {
                cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
            }
        }
        VoiceSlot::Tts => {
            let tts = cfg.delivery.tts.get_or_insert_with(Default::default);
            if any_scope_uses_voice_hub(&cfg.voice, VoiceSlot::Tts) {
                tts.backend = Some(TtsBackendKind::VoiceHub);
            } else if matches!(binding, VoiceBinding::SystemVoice { .. })
                || any_scope_uses_system_voice(&cfg.voice, VoiceSlot::Tts)
            {
                tts.backend = Some(TtsBackendKind::Winrt);
            } else if tts.backend == Some(TtsBackendKind::VoiceHub) {
                tts.backend = Some(TtsBackendKind::Disabled);
            }
        }
        VoiceSlot::Refiner => {}
    }
}

/// Lightweight package-level compatibility check for desktop UI lists/cards (ZERO ONNX loading).
/// Returns a human-readable migration/unavailability reason when the installed package cannot be
/// activated on this runtime (e.g. a legacy espeak-only Piper package without a lexicon).
#[cfg(feature = "voice-hub")]
pub fn package_usability_error(receipt: &InstalledPackageReceipt) -> Option<String> {
    if receipt.engine == "sherpa" && receipt.kind == CatalogEntryKind::Tts {
        return validate_tts_recipe_for_selection(receipt, &std::collections::BTreeMap::new())
            .err()
            .map(|err| err.message);
    }
    None
}

#[cfg(not(feature = "voice-hub"))]
pub fn package_usability_error(_receipt: &InstalledPackageReceipt) -> Option<String> {
    None
}

#[cfg(feature = "voice-hub")]
pub(super) fn validate_candidate_binding_on_disk(
    state: &DesktopAppState,
    binding: &VoiceBinding,
) -> Result<(), VoiceError> {
    validate_candidate_binding_on_disk_for_slot(state, None, binding)
}

#[cfg(feature = "voice-hub")]
fn validate_candidate_binding_on_disk_for_slot(
    state: &DesktopAppState,
    slot: Option<VoiceSlot>,
    binding: &VoiceBinding,
) -> Result<(), VoiceError> {
    match binding {
        VoiceBinding::Package {
            package,
            runtime,
            options,
        } => {
            let receipt = load_receipt(&state.config_dir, package).map_err(|err| {
                VoiceError::new("not_found", "select", err.message, false).with_field("binding")
            })?;
            if let Some(rt_pkg) = runtime {
                load_receipt(&state.config_dir, rt_pkg).map_err(|err| {
                    VoiceError::new("runtime_missing", "select", err.message, false)
                        .with_field("runtime")
                })?;
            } else if receipt.missing_runtime && receipt.runtime_ref.is_none() {
                return Err(VoiceError::new(
                    "runtime_missing",
                    "select",
                    format!(
                        "模型包 '{}' 缺少关联运行时包，请先安装对应运行时。",
                        package.canonical_key()
                    ),
                    false,
                )
                .with_field("runtime"));
            }
            let is_tts = slot == Some(VoiceSlot::Tts) || receipt.kind == CatalogEntryKind::Tts;
            if receipt.engine == "sherpa" && is_tts {
                let recipe = validate_tts_recipe_for_selection(&receipt, options)?;
                for (label, path) in &recipe.required_files {
                    let meta = std::fs::metadata(path).map_err(|_| {
                        VoiceError::new(
                            "missing_files",
                            "select",
                            format!(
                                "package {} missing file for role '{label}': {}",
                                package.id,
                                path.display()
                            ),
                            false,
                        )
                    })?;
                    if meta.is_file() && meta.len() == 0 {
                        return Err(VoiceError::new(
                            "corrupt_package",
                            "select",
                            format!(
                                "package {} has empty file for role '{label}': {}",
                                package.id,
                                path.display()
                            ),
                            false,
                        ));
                    }
                }
            }
            Ok(())
        }
        VoiceBinding::Profile { profile_id } => {
            let store = VoiceDefinitionStore::for_config_dir(&state.config_dir);
            store
                .get(VoiceDefinitionKind::Provider, profile_id, None)
                .map_err(|err| {
                    VoiceError::new("not_found", "select", err.message, false).with_field("binding")
                })?;
            Ok(())
        }
        VoiceBinding::SystemVoice { .. } | VoiceBinding::NativeEngine | VoiceBinding::Disabled => {
            Ok(())
        }
    }
}

/// Refuses what cannot run on this computer. A running service checks for itself
/// and may find engines this process does not.
#[cfg(feature = "voice-hub")]
fn require_engine_here(state: &DesktopAppState, binding: &VoiceBinding) -> Result<(), VoiceError> {
    let engine = match binding {
        VoiceBinding::SystemVoice { .. } => "winrt".to_owned(),
        VoiceBinding::Package { package, .. } => load_receipt(&state.config_dir, package)?.engine,
        VoiceBinding::Profile { .. } | VoiceBinding::NativeEngine | VoiceBinding::Disabled => {
            return Ok(());
        }
    };
    let status = offline_capabilities(state)
        .engine_status
        .into_iter()
        .find(|status| status.engine == engine && !status.available);
    match status {
        Some(status) => Err(VoiceError::new(
            status.code.unwrap_or_else(|| "unsupported_engine".to_owned()),
            "select",
            status.reason.unwrap_or_default(),
            false,
        )),
        None => Ok(()),
    }
}

/// What a selection changes in the configuration. Everything else on disk is
/// kept: a trial load can take minutes, and settings change meanwhile.
#[cfg(feature = "voice-hub")]
#[derive(Clone, Copy)]
struct Selection<'a> {
    scope: VoiceScope,
    slot: VoiceSlot,
    binding: &'a VoiceBinding,
    mic_route: Option<MicRoute>,
    /// Drops what the slot is bound to in every other scope.
    exclusive: bool,
}

#[cfg(feature = "voice-hub")]
fn persist_voice_selection(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    expected_prev_rev: u64,
    next_rev: u64,
    selection: Selection<'_>,
) -> Result<DesktopConfigSnapshot, VoiceError> {
    let mut conflict = None;
    let saved = save_voice_settings(state, app, |cfg| {
        let current = cfg.voice.selection_revision;
        if current != expected_prev_rev && current > next_rev {
            conflict = Some(current);
            return Err("selection_conflict".to_owned());
        }
        cfg.voice.selection_revision = next_rev.max(current);
        choose_voice_binding(cfg, selection);
        Ok(())
    });
    match conflict {
        Some(current) => Err(selection_conflict("select", expected_prev_rev, current)),
        None => saved.map_err(|err| VoiceError::new("io_error", "select", err, false)),
    }
}

pub(super) fn selection_conflict(stage: &str, expected: u64, current: u64) -> VoiceError {
    VoiceError::new(
        "selection_conflict",
        stage,
        format!("语音设置刚在别处改过（版本 {expected} → {current}），请刷新后重试。"),
        false,
    )
    .with_field("expectedSelectionRevision")
}

/// Records what the user chose. Off and the engine's own audio are choices too:
/// they replace a service that was in use, not only a local model.
#[cfg(feature = "voice-hub")]
fn choose_voice_binding(cfg: &mut AppConfig, selection: Selection<'_>) {
    let Selection {
        scope,
        slot,
        binding,
        mic_route,
        exclusive,
    } = selection;
    if exclusive {
        clear_bindings(&mut cfg.voice, slot);
    }
    sync_config_routes_for_voice_binding(cfg, scope, slot, binding, mic_route);
    if scope != VoiceScope::All {
        return;
    }
    match (slot, binding) {
        (VoiceSlot::Asr, VoiceBinding::NativeEngine)
            if !any_scope_uses_voice_hub(&cfg.voice, slot) =>
        {
            cfg.routing.speech = RoleRoute::Named("passthrough".to_owned());
        }
        (VoiceSlot::Asr, VoiceBinding::Disabled) if !any_scope_uses_voice_hub(&cfg.voice, slot) => {
            cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
        }
        (VoiceSlot::Tts, VoiceBinding::Disabled)
            if !any_scope_uses_voice_hub(&cfg.voice, slot)
                && !any_scope_uses_system_voice(&cfg.voice, slot) =>
        {
            cfg.delivery.tts.get_or_insert_default().backend = Some(TtsBackendKind::Disabled);
        }
        _ => {}
    }
}

pub async fn select_voice_model_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: SelectVoiceModelRequest,
) -> Result<SelectVoiceResult, VoiceError> {
    let _guard = state.voice_mutation_lock.lock().await;
    select_locked(state, app, request, false).await
}

#[cfg(not(feature = "voice-hub"))]
pub(super) async fn select_locked(
    _state: &DesktopAppState,
    _app: Option<&DesktopApp>,
    _request: SelectVoiceModelRequest,
    _exclusive: bool,
) -> Result<SelectVoiceResult, VoiceError> {
    Err(super::voice_hub_unsupported())
}

/// [`select_voice_model_impl`] for a caller that holds the mutation lock.
/// `exclusive` makes it the only choice for the slot, whatever the scope.
#[cfg(feature = "voice-hub")]
pub(super) async fn select_locked(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: SelectVoiceModelRequest,
    exclusive: bool,
) -> Result<SelectVoiceResult, VoiceError> {
    let (prev_cfg, _, load_err) = state.load_config_checked();
    if let Some(err) = load_err {
        return Err(VoiceError::new(
            "config_invalid",
            "select",
            format!("无法读取当前配置：{err}"),
            false,
        ));
    }
    let prev_rev = prev_cfg.voice.selection_revision;
    if request.expected_selection_revision != prev_rev {
        return Err(selection_conflict(
            "select",
            request.expected_selection_revision,
            prev_rev,
        ));
    }

    validate_candidate_binding_on_disk_for_slot(state, Some(request.slot), &request.binding)?;

    let prev_binding = prev_cfg.voice.desired_binding(request.scope, request.slot);
    let prev_mic_route = request
        .mic_route
        .map(|_| prev_cfg.voice.mic_route_for(request.scope));
    let next_rev = prev_rev.saturating_add(1);
    let selection = Selection {
        scope: request.scope,
        slot: request.slot,
        binding: &request.binding,
        mic_route: request.mic_route,
        exclusive,
    };

    let op_id = if request.request_id.trim().is_empty() {
        format!("vop-select-{}", uuid::Uuid::new_v4())
    } else {
        format!("vop-select-{}", request.request_id)
    };
    let payload = DaemonVoiceApplyPayload {
        config_dir_id: config_dir_id(state),
        session_epoch: state.assistant_power.current_epoch(),
        selection_revision: next_rev,
        operation_id: op_id.clone(),
        scope: request.scope,
        slot: request.slot,
        binding: request.binding.clone(),
        mic_route: request.mic_route,
    };

    // Validate & commit on the live daemon BEFORE persisting (`B0-3`):
    // - If trial-load fails (`Reverted`) or client cancels/disconnects, disk stays untouched;
    // - If the live daemon commits (`Active` / `SavedForNextUse`), re-read the freshest on-disk
    //   config and merge ONLY this voice selection so concurrent non-voice edits (e.g. muting
    //   the mic from AssistantBar during a slow load) are preserved;
    // - If persisting fails after daemon commit, roll back the daemon binding so runtime and
    //   disk stay converged.
    let result = match apply_voice_to_live_daemon_only(
        state,
        payload.clone(),
        VOICE_IPC_APPLY_TIMEOUT,
    )
    .await
    {
        Ok(Some(mut res)) => {
            if res.status != SelectVoiceStatus::Reverted {
                match persist_voice_selection(state, app, prev_rev, next_rev, selection) {
                    Ok(saved) => {
                        // Listening was switched by the settings from before this was
                        // saved, so what it failed on may be the choice being left.
                        let failed_before_saving = res
                            .error
                            .take_if(|err| err.code == "voice_rebind_failed")
                            .is_some();
                        let problem = finish_live_switch(
                            state,
                            &saved.config,
                            payload,
                            failed_before_saving,
                        )
                        .await;
                        note_not_applied(&mut res, problem);
                    }
                    Err(save_err) => {
                        let rollback = DaemonVoiceApplyPayload {
                            config_dir_id: config_dir_id(state),
                            session_epoch: state.assistant_power.current_epoch(),
                            selection_revision: next_rev.saturating_add(1),
                            operation_id: format!("{op_id}-rollback"),
                            scope: request.scope,
                            slot: request.slot,
                            binding: prev_binding,
                            mic_route: prev_mic_route,
                        };
                        let _ = apply_voice_to_live_daemon_only(
                            state,
                            rollback,
                            VOICE_IPC_CONTROL_TIMEOUT,
                        )
                        .await;
                        sync_active_skydive_gate_from_voice_state(state, app).await;
                        return Err(save_err);
                    }
                }
                sync_active_skydive_gate_from_voice_state(state, app).await;
            }
            res
        }
        Ok(None) => {
            require_engine_here(state, &request.binding)?;
            persist_voice_selection(state, app, prev_rev, next_rev, selection)?;
            tell_fallback(state, payload);
            SelectVoiceResult {
                selection_revision: next_rev,
                status: SelectVoiceStatus::SavedForNextUse,
                active_binding: VoiceBinding::Disabled,
                desired_binding: request.binding.clone(),
                operation_id: Some(op_id),
                error: None,
            }
        }
        Err(err) => {
            // If an external daemon still committed right as the IPC transport failed, merge
            // only this voice selection onto the freshest disk config so disk matches daemon.
            let live_after = fetch_voice_state(state).await;
            if live_after.selection_revision >= next_rev {
                let _ = persist_voice_selection(
                    state,
                    app,
                    prev_rev,
                    live_after.selection_revision,
                    selection,
                );
            }
            return Err(err);
        }
    };

    let live = fetch_voice_state(state).await;
    emit_runtime_state(app, &live);
    Ok(result)
}

/// Has the running service take what it could not know before the selection was
/// saved. It listens with a local recognizer as soon as that is applied, and
/// starting over would lose what is being said.
#[cfg(feature = "voice-hub")]
async fn finish_live_switch(
    state: &DesktopAppState,
    cfg: &AppConfig,
    applied: DaemonVoiceApplyPayload,
    failed_before_saving: bool,
) -> Option<String> {
    if applied.slot == VoiceSlot::Tts {
        return reload_playback(state, cfg.local_only).await;
    }
    // Which recognizer replaces a local one is in the saved settings.
    let left_local_recognizer = applied.slot == VoiceSlot::Asr
        && !(matches!(
            applied.binding,
            VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
        ) && cfg.voice.mic_route_for(applied.scope) == MicRoute::SpeechText);
    if !left_local_recognizer && !failed_before_saving {
        return None;
    }
    match apply_voice_to_live_daemon_only(state, applied, VOICE_IPC_APPLY_TIMEOUT).await {
        Ok(result) => Some(result?.error?.message),
        Err(err) => Some(err.message),
    }
}

/// The choice is saved; says so if the running service did not take all of it.
#[cfg(feature = "voice-hub")]
fn note_not_applied(result: &mut SelectVoiceResult, problem: Option<String>) {
    if result.error.is_none()
        && let Some(problem) = problem
    {
        result.error = Some(VoiceError::new(
            "apply_failed",
            "select",
            format!("已保存，但正在运行的服务没有完全应用：{problem}"),
            true,
        ));
    }
}

pub async fn set_voice_residency_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: SetVoiceResidencyRequest,
) -> Result<SetVoiceResidencyResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let _guard = state.voice_mutation_lock.lock().await;
        if request.action == VoiceResidencyAction::SetTtl
            && let Some(secs) = request.idle_unload_secs
        {
            save_voice_settings(state, app, |cfg| {
                cfg.voice.set_idle_unload_secs(request.scope, request.slot, secs);
                Ok(())
            })
            .map_err(|err| VoiceError::new("io_error", "residency", err, false))?;
        }

        let client = LocalIpcClient::new(state.ipc_endpoint.clone())
            .with_timeout(VOICE_IPC_CONTROL_TIMEOUT);
        let res = match client.request(IpcRequest::VoiceUnload(request.clone())).await {
            Ok(IpcResponse::VoiceResidencyResult(res)) => res,
            Ok(IpcResponse::VoiceError(err)) => return Err(err),
            Ok(IpcResponse::Error { code, message }) => {
                return Err(VoiceError::new(
                    if code == "unknown_request" {
                        "unsupported_host"
                    } else {
                        "ipc_error"
                    },
                    "residency",
                    format!("守护进程拒绝驻留控制（{code}）：{message}"),
                    false,
                ));
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    || err.kind() == std::io::ErrorKind::ConnectionRefused =>
            {
                if let Some(rt) = state.existing_fallback_voice_runtime() {
                    rt.set_residency(request.clone())?
                } else {
                    let (cfg, _, _) = state.load_config_checked();
                    SetVoiceResidencyResult {
                        confirmed: true,
                        slot_state: VoiceSlotState {
                            scope: request.scope,
                            slot: request.slot,
                            desired: cfg.voice.desired_binding(request.scope, request.slot),
                            active: VoiceBinding::Disabled,
                            resident: false,
                            // Nothing is loaded, and nothing would remember a pause.
                            phase: VoiceSlotPhase::Unloaded,
                            actual_backend: None,
                            device: None,
                            idle_unload_secs: cfg
                                .voice
                                .idle_unload_secs_for(request.scope, request.slot),
                            mic_route: (request.slot == VoiceSlot::Asr)
                                .then(|| cfg.voice.mic_route_for(request.scope)),
                            error: None,
                        },
                        error: None,
                    }
                }
            }
            Ok(_) => {
                return Err(VoiceError::new(
                    "ipc_error",
                    "residency",
                    "守护进程返回了非预期的驻留响应。",
                    true,
                ));
            }
            Err(err) => {
                return Err(VoiceError::new(
                    "ipc_error",
                    "residency",
                    format!("驻留控制 IPC 失败：{err}"),
                    true,
                ));
            }
        };

        sync_active_skydive_gate_from_voice_state(state, app).await;
        let live = fetch_voice_state(state).await;
        emit_runtime_state(app, &live);
        Ok(res)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn select_voice_model(
    app: &DesktopApp,
    request: SelectVoiceModelRequest,
) -> Result<SelectVoiceResult, VoiceError> {
    select_voice_model_impl(app, Some(app), request).await
}

pub async fn set_voice_residency(
    app: &DesktopApp,
    request: SetVoiceResidencyRequest,
) -> Result<SetVoiceResidencyResult, VoiceError> {
    set_voice_residency_impl(app, Some(app), request).await
}
