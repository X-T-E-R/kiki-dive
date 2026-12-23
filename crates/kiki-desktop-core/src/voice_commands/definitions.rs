//! The user's own voice providers and download sources.

use cua_contract::voice_hub::{
    GetVoiceDefinitionRequest, RemoveVoiceDefinitionRequest, RemoveVoiceDefinitionResult,
    SaveVoiceDefinitionRequest, VoiceBinding, VoiceDefinitionKind, VoiceDefinitionRecord,
    VoiceError, VoiceScope, VoiceSlot,
};
use deskdive::config::VoiceConfig;
#[cfg(feature = "voice-hub")]
use deskdive::models::voice::VoiceDefinitionStore;

use super::{
    emit_inventory_changed,
    source::{bound_slots, rebind_live},
};
use crate::{commands::DesktopAppState, host::DesktopApp};

pub fn get_voice_definition_impl(
    state: &DesktopAppState,
    request: GetVoiceDefinitionRequest,
) -> Result<VoiceDefinitionRecord, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let store = VoiceDefinitionStore::for_config_dir(&state.config_dir);
        store.get(request.kind, &request.id, request.revision)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, request);
        Err(super::voice_hub_unsupported())
    }
}

/// `loaded_id` is the definition the edited one was opened from, if any. Saving
/// under another id makes a new definition and leaves that one alone.
pub fn save_voice_definition_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: SaveVoiceDefinitionRequest,
    loaded_id: Option<&str>,
) -> Result<VoiceDefinitionRecord, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let id = request.id.trim();
        let is_new = loaded_id.is_some_and(|loaded| loaded.trim() != id);
        let store = VoiceDefinitionStore::for_config_dir(&state.config_dir);
        let record = store
            .save(
                request.kind,
                id,
                if is_new {
                    Some(0)
                } else {
                    request.expected_revision
                },
                request.provider,
                request.source,
            )
            .map_err(|err| match err.code.as_str() {
                "revision_conflict" if is_new => VoiceError::new(
                    "revision_conflict",
                    "store",
                    format!("已经有标识为「{id}」的配置，请换一个标识。"),
                    false,
                )
                .with_field("id"),
                "revision_conflict" => VoiceError::new(
                    "revision_conflict",
                    "store",
                    "这个配置刚在别处改过或已被删除，请重新打开后再保存。",
                    false,
                )
                .with_field("expectedRevision"),
                _ => err,
            })?;
        // Refresh process redaction registry so any newly saved HTTP tokens/headers are scrubbed.
        rust_cua::redact::sync_redacted_secrets_from_dir(&state.config_dir);
        emit_inventory_changed(app, vec![format!("def:{}", record.id)], Vec::new());
        Ok(record)
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

pub async fn remove_voice_definition_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    request: RemoveVoiceDefinitionRequest,
) -> Result<RemoveVoiceDefinitionResult, VoiceError> {
    #[cfg(feature = "voice-hub")]
    {
        let _guard = state.voice_mutation_lock.lock().await;
        if request.kind == VoiceDefinitionKind::Provider {
            let (cfg, _, load_err) = state.load_config_checked();
            if let Some(err) = load_err {
                return Err(VoiceError::new(
                    "config_invalid",
                    "delete",
                    format!("读不出当前配置，不知道它是否在使用，没有删除：{err}"),
                    false,
                ));
            }
            let referenced_by: Vec<String> = slots_using(&cfg.voice, &request.id)
                .into_iter()
                .map(|(scope, slot)| VoiceConfig::slot_key(scope, slot))
                .collect();
            if !referenced_by.is_empty() {
                return Ok(RemoveVoiceDefinitionResult {
                    removed: false,
                    id: request.id,
                    referenced_by,
                });
            }
        }
        let store = VoiceDefinitionStore::for_config_dir(&state.config_dir);
        let removed = store.remove(request.kind, &request.id)?;
        if removed {
            emit_inventory_changed(app, Vec::new(), vec![format!("def:{}", request.id)]);
        }
        Ok(RemoveVoiceDefinitionResult {
            removed,
            id: request.id,
            referenced_by: Vec::new(),
        })
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = (state, app, request);
        Err(super::voice_hub_unsupported())
    }
}

/// A definition as it is saved now.
#[derive(Clone, Debug)]
pub struct SavedVoiceDefinition {
    pub record: VoiceDefinitionRecord,
    /// What the running service did not take of it.
    pub not_applied: Vec<String>,
}

/// A deleted definition, to put back if the user changes their mind.
#[derive(Clone, Debug)]
pub struct RemovedVoiceDefinition {
    pub result: RemoveVoiceDefinitionResult,
    /// What was deleted; `None` when nothing was.
    pub record: Option<VoiceDefinitionRecord>,
}

pub async fn get_voice_definition(
    state: &DesktopAppState,
    request: GetVoiceDefinitionRequest,
) -> Result<VoiceDefinitionRecord, VoiceError> {
    get_voice_definition_impl(state, request)
}

/// `loaded_id` is the definition the edited one was opened from, if any. Saving
/// under another id makes a new definition and leaves that one alone. A provider
/// in use is loaded again.
///
/// # Errors
/// Nothing was saved.
pub async fn save_voice_definition(
    app: &DesktopApp,
    request: SaveVoiceDefinitionRequest,
    loaded_id: Option<&str>,
) -> Result<SavedVoiceDefinition, VoiceError> {
    let record = save_voice_definition_impl(app, Some(app), request, loaded_id)?;
    let mut not_applied = Vec::new();
    if record.kind == VoiceDefinitionKind::Provider
        && !slots_using(&app.load_config().voice, &record.id).is_empty()
    {
        let _guard = app.voice_mutation_lock.lock().await;
        let slots = slots_using(&app.load_config().voice, &record.id);
        let binding = VoiceBinding::Profile {
            profile_id: record.id.clone(),
        };
        not_applied = rebind_live(app, Some(app), &slots, &binding).await;
    }
    Ok(SavedVoiceDefinition {
        record,
        not_applied,
    })
}

fn slots_using(voice: &VoiceConfig, provider_id: &str) -> Vec<(VoiceScope, VoiceSlot)> {
    bound_slots(voice)
        .into_iter()
        .filter(|(_, _, binding)| {
            matches!(binding, VoiceBinding::Profile { profile_id } if profile_id == provider_id)
        })
        .map(|(scope, slot, _)| (scope, slot))
        .collect()
}

/// Deletes a definition nothing uses. [`restore_voice_definition`] undoes it.
pub async fn remove_voice_definition(
    app: &DesktopApp,
    request: RemoveVoiceDefinitionRequest,
) -> Result<RemovedVoiceDefinition, VoiceError> {
    let record = get_voice_definition_impl(
        app,
        GetVoiceDefinitionRequest {
            kind: request.kind,
            id: request.id.clone(),
            revision: None,
        },
    )
    // One that cannot be read can still be deleted, only not brought back.
    .ok();
    let result = remove_voice_definition_impl(app, Some(app), request).await?;
    Ok(RemovedVoiceDefinition {
        record: record.filter(|_| result.removed),
        result,
    })
}

/// Puts a deleted definition back under its id.
///
/// # Errors
/// The id has been taken since.
pub async fn restore_voice_definition(
    app: &DesktopApp,
    record: VoiceDefinitionRecord,
) -> Result<VoiceDefinitionRecord, VoiceError> {
    let request = SaveVoiceDefinitionRequest {
        kind: record.kind,
        id: record.id,
        expected_revision: Some(0),
        provider: record.provider,
        source: record.source,
    };
    save_voice_definition_impl(app, Some(app), request, Some(""))
}
