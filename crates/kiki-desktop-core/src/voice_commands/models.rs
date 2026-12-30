//! Voice model packages: catalogue, download, import, deletion.

use kiki_dive_contract::voice_hub::{
    CancelVoiceDownloadRequest, CleanupVoiceModelsRequest, CleanupVoiceModelsResult, DeleteOutcome,
    DeleteVoiceModelRequest, DeleteVoiceModelResult, DownloadJob, DownloadPlanResult,
    DownloadVoiceModelRequest, ImportLocalReceipt, ImportLocalVoiceModelRequest, ModelCatalogEntry,
    PackageRef, PlanVoiceDownloadRequest, ResolveVoiceSourceRequest, ResolveVoiceSourceResult,
    VoiceBinding, VoiceError, VoiceInventory, VoiceScope, VoiceSlot,
};
use kiki_dive_runtime::config::VoiceConfig;

use super::{
    emit_inventory_changed, fetch_voice_state,
    live::{reload_playback, save_voice_settings},
    selection::{selection_conflict, sync_config_routes_for_voice_binding},
    source::{bound_slots, rebind_live},
};
#[cfg(feature = "voice-hub")]
use super::selection::validate_candidate_binding_on_disk;
#[cfg(feature = "voice-hub")]
use crate::voice_models::DownloadObserver;
use crate::{
    commands::DesktopAppState,
    host::{DesktopApp, DesktopEvent},
};

fn collect_binding_package_refs(binding: &VoiceBinding, out: &mut Vec<String>) {
    if let VoiceBinding::Package {
        package, runtime, ..
    } = binding
    {
        out.push(package.canonical_key());
        if let Some(rt) = runtime {
            out.push(rt.canonical_key());
        }
    }
}

async fn collect_active_package_refs(state: &DesktopAppState) -> Vec<String> {
    let mut refs = Vec::new();
    let (cfg, _, _) = state.load_config_checked();
    for (_, _, binding) in bound_slots(&cfg.voice) {
        collect_binding_package_refs(&binding, &mut refs);
    }
    let live = fetch_voice_state(state).await;
    for slot_state in &live.bindings {
        collect_binding_package_refs(&slot_state.desired, &mut refs);
        collect_binding_package_refs(&slot_state.active, &mut refs);
    }
    refs.sort();
    refs.dedup();
    refs
}

pub async fn list_voice_models_impl(state: &DesktopAppState) -> Result<VoiceInventory, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let voice_state = fetch_voice_state(state).await;
        Ok(state.voice_models.list_inventory(voice_state))
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = state;
        Err(super::voice_hub_unsupported())
    }
}

pub async fn resolve_voice_source_impl(
    state: &DesktopAppState,
    request: ResolveVoiceSourceRequest,
) -> Result<ResolveVoiceSourceResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        state.voice_models.resolve_source(request).await
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, request);
        Err(super::voice_hub_unsupported())
    }
}

pub fn plan_voice_download_impl(
    state: &DesktopAppState,
    request: PlanVoiceDownloadRequest,
) -> Result<DownloadPlanResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        state.voice_models.plan_download(&request)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, request);
        Err(super::voice_hub_unsupported())
    }
}

#[cfg(feature = "voice-hub")]
fn download_observer(app: Option<&DesktopApp>) -> DownloadObserver {
    let Some(app) = app else {
        return DownloadObserver::default();
    };
    let progress_app = app.clone();
    let inventory_app = app.clone();
    DownloadObserver::default()
        .with_progress(move |job| {
            progress_app.emit(DesktopEvent::VoiceDownload(job.clone()));
        })
        .with_inventory_changed(move |ev| {
            inventory_app.emit(DesktopEvent::VoiceInventoryChanged(ev.clone()));
        })
}

pub fn download_voice_model_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: DownloadVoiceModelRequest,
) -> Result<DownloadJob, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        state
            .voice_models
            .start_download(request, download_observer(app))
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn cancel_voice_model_download_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: CancelVoiceDownloadRequest,
) -> Result<DownloadJob, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let job = state.voice_models.cancel_download(request).await?;
        if let Some(app_handle) = app {
            app_handle.emit(DesktopEvent::VoiceDownload(job.clone()));
        }
        Ok(job)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn import_local_voice_model_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: ImportLocalVoiceModelRequest,
) -> Result<ImportLocalReceipt, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let result = state.voice_models.import_local(request).await?;
        if let Some(receipt) = &result.receipt {
            emit_inventory_changed(app, vec![receipt.package.canonical_key()], Vec::new());
        }
        Ok(result)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn delete_voice_model_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: DeleteVoiceModelRequest,
) -> Result<DeleteVoiceModelResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let _guard = state.voice_mutation_lock.lock().await;
        let (cfg, _, load_err) = state.load_config_checked();
        if let Some(err) = load_err {
            return Err(VoiceError::new(
                "config_invalid",
                "delete",
                format!("无法读取当前配置：{err}"),
                false,
            ));
        }
        let mut selection_revision = cfg.voice.selection_revision;
        if request.expected_selection_revision != selection_revision {
            return Err(selection_conflict(
                "delete",
                request.expected_selection_revision,
                selection_revision,
            ));
        }

        let target_key = request.package.canonical_key();
        // Checked before a slot is turned off for a deletion that cannot happen.
        let dependents = state.voice_models.dependents(&request.package);
        if !dependents.is_empty() {
            return Ok(DeleteVoiceModelResult {
                outcome: DeleteOutcome::RetainedByReferences,
                package: request.package,
                selection_revision,
                reclaimed_bytes: 0,
                referenced_by: dependents.iter().map(PackageRef::canonical_key).collect(),
                message: Some("其他模型还需要它，请先删除那些模型。".to_owned()),
            });
        }
        let used_by: Vec<(VoiceScope, VoiceSlot)> = slots_using(&cfg.voice, &target_key);
        let mut problems = Vec::new();
        if !used_by.is_empty() && (request.replace_with.is_some() || request.disable_slot) {
            let replacement = request
                .replace_with
                .clone()
                .unwrap_or(VoiceBinding::Disabled);
            validate_candidate_binding_on_disk(state, &replacement)?;
            let saved = save_voice_settings(state, app, |cfg| {
                cfg.voice.selection_revision = cfg.voice.selection_revision.saturating_add(1);
                selection_revision = cfg.voice.selection_revision;
                for (scope, slot) in &used_by {
                    sync_config_routes_for_voice_binding(cfg, *scope, *slot, &replacement, None);
                }
                Ok(())
            })
            .map_err(|err| VoiceError::new("io_error", "delete", err, false))?;
            problems = rebind_live(state, app, &used_by, &replacement).await;
            if used_by.iter().any(|(_, slot)| *slot == VoiceSlot::Tts) {
                problems.extend(reload_playback(state, saved.config.local_only).await);
            }
        }

        let active_refs = collect_active_package_refs(state).await;
        let mut res = state.voice_models.delete_model(&request, &active_refs)?;
        res.selection_revision = selection_revision;
        if !problems.is_empty() {
            let kept = res.message.take().unwrap_or_default();
            res.message = Some(format!("{kept}正在运行的服务没有完全应用：{}", problems.join("；")));
        }

        if matches!(
            res.outcome,
            DeleteOutcome::Removed | DeleteOutcome::Unregistered | DeleteOutcome::PendingCleanup
        ) {
            emit_inventory_changed(app, Vec::new(), vec![target_key]);
        }
        Ok(res)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

fn slots_using(voice: &VoiceConfig, package_key: &str) -> Vec<(VoiceScope, VoiceSlot)> {
    bound_slots(voice)
        .into_iter()
        .filter(|(_, _, binding)| {
            let mut refs = Vec::new();
            collect_binding_package_refs(binding, &mut refs);
            refs.iter().any(|key| key == package_key)
        })
        .map(|(scope, slot, _)| (scope, slot))
        .collect()
}

/// What stands in the way of deleting a package.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceModelUsers {
    /// Where it is chosen. Deleting with `disable_slot` turns these off.
    pub slots: Vec<(VoiceScope, VoiceSlot)>,
    /// Installed packages and downloads under way that need it. They have to go
    /// first.
    pub packages: Vec<PackageRef>,
}

pub fn voice_model_users(state: &DesktopAppState, package: &PackageRef) -> VoiceModelUsers {
    let (cfg, _, _) = state.load_config_checked();
    VoiceModelUsers {
        slots: slots_using(&cfg.voice, &package.canonical_key()),
        #[cfg(feature = "voice-hub")]
        packages: state.voice_models.dependents(package),
        #[cfg(not(feature = "voice-hub"))]
        packages: Vec::new(),
    }
}

/// Why each of these catalogue entries is of no use on this machine; `None` for
/// one that is.
pub fn voice_model_unavailable_reasons(
    state: &DesktopAppState,
    entries: &[ModelCatalogEntry],
) -> Vec<Option<String>> {
    #[cfg(feature = "voice-hub")]
    {
        state.voice_models.unavailable_reasons(entries)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = state;
        vec![Some(super::voice_hub_unsupported().message); entries.len()]
    }
}

pub async fn cleanup_voice_models_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: CleanupVoiceModelsRequest,
) -> Result<CleanupVoiceModelsResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let active_refs = collect_active_package_refs(state).await;
        let res = state
            .voice_models
            .cleanup_voice_models(&request, &active_refs)?;
        if !res.dry_run && res.reclaimed_bytes > 0 {
            let removed: Vec<String> = res
                .items
                .iter()
                .filter(|item| item.removed)
                .map(|item| item.item_id.clone())
                .collect();
            emit_inventory_changed(app, Vec::new(), removed);
        }
        Ok(res)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn list_voice_models(state: &DesktopAppState) -> Result<VoiceInventory, VoiceError> {
    list_voice_models_impl(state).await
}

pub async fn resolve_voice_source(
    state: &DesktopAppState,
    request: ResolveVoiceSourceRequest,
) -> Result<ResolveVoiceSourceResult, VoiceError> {
    resolve_voice_source_impl(state, request).await
}

pub async fn plan_voice_download(
    state: &DesktopAppState,
    request: PlanVoiceDownloadRequest,
) -> Result<DownloadPlanResult, VoiceError> {
    plan_voice_download_impl(state, request)
}

/// Starts a download, or goes on with a paused or failed one of the package
/// with the runtime and source it was started with.
pub async fn download_voice_model(
    app: &DesktopApp,
    request: DownloadVoiceModelRequest,
) -> Result<DownloadJob, VoiceError> {
    download_voice_model_impl(app, Some(app), request)
}

/// Stops a download and keeps what it has. [`download_voice_model`] goes on.
pub async fn pause_voice_model_download(
    app: &DesktopApp,
    job_id: String,
) -> Result<DownloadJob, VoiceError> {
    cancel_voice_model_download(
        app,
        CancelVoiceDownloadRequest {
            job_id,
            keep_partial: true,
        },
    )
    .await
}

/// Ends a running, paused or failed download and deletes what it has.
pub async fn cancel_voice_model_download(
    app: &DesktopApp,
    request: CancelVoiceDownloadRequest,
) -> Result<DownloadJob, VoiceError> {
    cancel_voice_model_download_impl(app, Some(app), request).await
}

pub async fn import_local_voice_model(
    app: &DesktopApp,
    request: ImportLocalVoiceModelRequest,
) -> Result<ImportLocalReceipt, VoiceError> {
    import_local_voice_model_impl(app, Some(app), request).await
}

pub async fn delete_voice_model(
    app: &DesktopApp,
    request: DeleteVoiceModelRequest,
) -> Result<DeleteVoiceModelResult, VoiceError> {
    delete_voice_model_impl(app, Some(app), request).await
}

pub async fn cleanup_voice_models(
    app: &DesktopApp,
    request: CleanupVoiceModelsRequest,
) -> Result<CleanupVoiceModelsResult, VoiceError> {
    cleanup_voice_models_impl(app, Some(app), request).await
}
