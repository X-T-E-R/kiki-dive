//! The voice commands as this page calls them, with their errors in words.
//! Each runs on the backend's runtime: pass them to `Store::call`.

use std::{collections::HashMap, ops::Deref};

use kiki_dive_contract::voice_hub::{
    CancelVoiceDownloadRequest, CancelVoiceOperationRequest, CleanupVoiceModelsRequest, CleanupVoiceModelsResult,
    DeleteVoiceModelRequest, DeleteVoiceModelResult, DownloadJob, DownloadPlanResult, DownloadVoiceModelRequest,
    GetVoiceDefinitionRequest, GetVoiceOperationRequest, ImportLocalReceipt, ImportLocalVoiceModelRequest,
    ModelCatalogEntry, PackageRef, PlanVoiceDownloadRequest, RemoveVoiceDefinitionRequest, RemoveVoiceDefinitionResult,
    ResolveVoiceSourceRequest, ResolveVoiceSourceResult, SaveVoiceDefinitionRequest, SelectVoiceModelRequest,
    SelectVoiceStatus, SetVoiceResidencyRequest, SetVoiceResidencyResult, TestCustomVoiceProviderRequest,
    TestVoiceModelRequest, VoiceBinding, VoiceDefinitionRecord, VoiceError, VoiceInventory, VoiceOperation, VoiceScope,
    VoiceSlot,
};
use kiki_dive_runtime::config::{AppConfig, InvalidField};
use kiki_desktop_core::{
    DesktopApp, commands,
    voice_commands::{self as voice, SpeechInputSource, SpeechOutputSource},
};
use nsh_core::prelude::SharedString;

/// A change that was saved.
#[derive(Debug)]
pub struct Changed {
    pub text: &'static str,
    /// What the running service did not take of it.
    pub not_applied: Vec<String>,
    pub removed: Option<Removed>,
}

impl Changed {
    pub const fn new(text: &'static str, not_applied: Vec<String>) -> Self {
        Self {
            text,
            not_applied,
            removed: None,
        }
    }
}

pub fn worded(error: &VoiceError) -> String {
    let mut about = Vec::new();
    if !error.stage.is_empty() {
        about.push(format!("阶段 {}", error.stage));
    }
    if let Some(field) = &error.field {
        about.push(format!("字段 {field}"));
    }
    if !error.code.is_empty() {
        about.push(error.code.clone());
    }
    if about.is_empty() {
        error.message.clone()
    } else {
        format!("{}（{}）", error.message, about.join(" · "))
    }
}

/// A request's own name: asked twice under one, the backend answers with the first.
pub fn request_id() -> String {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros());
    format!("ui-{started:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

macro_rules! asks {
    ($($name:ident: $request:ty => $answer:ty;)*) => {$(
        pub async fn $name(app: DesktopApp, request: $request) -> Result<$answer, String> {
            voice::$name(&app, request).await.map_err(|e| worded(&e))
        }
    )*};
}

asks! {
    resolve_voice_source: ResolveVoiceSourceRequest => ResolveVoiceSourceResult;
    plan_voice_download: PlanVoiceDownloadRequest => DownloadPlanResult;
    download_voice_model: DownloadVoiceModelRequest => DownloadJob;
    pause_voice_model_download: String => DownloadJob;
    cancel_voice_model_download: CancelVoiceDownloadRequest => DownloadJob;
    import_local_voice_model: ImportLocalVoiceModelRequest => ImportLocalReceipt;
    delete_voice_model: DeleteVoiceModelRequest => DeleteVoiceModelResult;
    cleanup_voice_models: CleanupVoiceModelsRequest => CleanupVoiceModelsResult;
    set_voice_residency: SetVoiceResidencyRequest => SetVoiceResidencyResult;
    get_voice_definition: GetVoiceDefinitionRequest => VoiceDefinitionRecord;
    restore_voice_definition: VoiceDefinitionRecord => VoiceDefinitionRecord;
    test_custom_voice_provider: TestCustomVoiceProviderRequest => VoiceOperation;
    test_voice_model: TestVoiceModelRequest => VoiceOperation;
    get_voice_operation: GetVoiceOperationRequest => VoiceOperation;
    cancel_voice_operation: CancelVoiceOperationRequest => VoiceOperation;
}

/// The models there are, and which of them are of no use on this computer.
#[derive(Debug)]
pub struct Catalog {
    inventory: VoiceInventory,
    /// Why, by [`key_of`].
    unavailable: HashMap<String, String>,
}

impl Deref for Catalog {
    type Target = VoiceInventory;

    fn deref(&self) -> &VoiceInventory {
        &self.inventory
    }
}

impl Catalog {
    /// Why `entry` is of no use on this computer.
    pub fn unavailable(&self, entry: &ModelCatalogEntry) -> Option<&str> {
        self.unavailable.get(&key_of(entry)).map(String::as_str)
    }
}

pub fn key_of(entry: &ModelCatalogEntry) -> String {
    format!("{}@{}", entry.id, entry.revision)
}

pub async fn list_voice_models(app: DesktopApp) -> Result<Catalog, String> {
    let inventory = voice::list_voice_models(&app).await.map_err(|e| worded(&e))?;
    let reasons = voice::voice_model_unavailable_reasons(&app, &inventory.entries);
    let unavailable = inventory
        .entries
        .iter()
        .zip(reasons)
        .filter_map(|(entry, reason)| Some((key_of(entry), reason?)))
        .collect();
    Ok(Catalog { inventory, unavailable })
}

/// What has to go before `package` can, and where it is chosen.
pub async fn voice_model_users(app: DesktopApp, package: PackageRef) -> Result<voice::VoiceModelUsers, String> {
    Ok(voice::voice_model_users(&app, &package))
}

fn switched(done: Result<Vec<String>, VoiceError>) -> Result<Changed, String> {
    match done {
        Ok(not_applied) => Ok(Changed::new("已切换。", not_applied)),
        Err(error) => Err(worded(&error)),
    }
}

/// Has `source` read replies aloud, and nothing else.
///
/// # Errors
/// What did still does.
pub async fn speak_with(app: DesktopApp, source: SpeechOutputSource) -> Result<Changed, String> {
    switched(voice::set_speech_output_source(&app, source).await)
}

/// Has `source` hear the user, and nothing else.
///
/// # Errors
/// What did still does.
pub async fn listen_with(app: DesktopApp, source: SpeechInputSource) -> Result<Changed, String> {
    switched(voice::set_speech_input_source(&app, source).await)
}

/// Has `binding` go over what was recognized once more.
///
/// # Errors
/// What did still does.
pub async fn refine_with(app: DesktopApp, binding: VoiceBinding) -> Result<Changed, String> {
    let request = SelectVoiceModelRequest {
        request_id: request_id(),
        scope: VoiceScope::All,
        slot: VoiceSlot::Refiner,
        binding,
        expected_selection_revision: app.load_config().voice.selection_revision,
        mic_route: None,
    };
    let result = voice::select_voice_model(&app, request).await.map_err(|e| worded(&e))?;
    let told = result.error.map(|error| worded(&error));
    if result.status == SelectVoiceStatus::Reverted {
        return Err(told.unwrap_or_else(|| "没有切换成功，仍在使用原来的选择。".to_owned()));
    }
    switched(Ok(told.into_iter().collect()))
}

/// `loaded_id` is the definition the edited one was opened from; empty for a new
/// one, which then never replaces another.
pub async fn save_voice_definition(
    app: DesktopApp,
    request: SaveVoiceDefinitionRequest,
    loaded_id: String,
) -> Result<voice::SavedVoiceDefinition, String> {
    voice::save_voice_definition(&app, request, Some(&loaded_id))
        .await
        .map_err(|e| worded(&e))
}

/// What a deletion came to, and what puts it back.
pub async fn remove_voice_definition(
    app: DesktopApp,
    request: RemoveVoiceDefinitionRequest,
) -> Result<(RemoveVoiceDefinitionResult, Option<Removed>), String> {
    let removed = voice::remove_voice_definition(&app, request)
        .await
        .map_err(|e| worded(&e))?;
    Ok((removed.result, removed.record.map(|r| Removed::Definition(Box::new(r)))))
}

/// What the user deleted last, to put back.
#[derive(Clone, Debug, PartialEq)]
pub enum Removed {
    Service(voice::RemovedSpeechService),
    Definition(Box<VoiceDefinitionRecord>),
}

impl Removed {
    pub fn said(&self) -> SharedString {
        let name = match self {
            Removed::Service(service) => &service.id,
            Removed::Definition(record) => match (&record.provider, &record.source) {
                (Some(provider), _) => &provider.name,
                (_, Some(source)) => &source.name,
                _ => &record.id,
            },
        };
        format!("已删除「{name}」。").into()
    }

    pub fn note(&self) -> Option<SharedString> {
        match self {
            Removed::Service(service) if service.profile.key_ref.is_some() => {
                Some("它的密钥仍保留在这台电脑上。".into())
            }
            _ => None,
        }
    }

    /// The slot it was for; `None` for a place to get models from.
    pub fn slot(&self) -> Option<VoiceSlot> {
        match self {
            Removed::Service(_) => Some(VoiceSlot::Tts),
            Removed::Definition(record) => record.provider.as_ref().map(|p| p.slot),
        }
    }

    pub async fn restore(self, app: DesktopApp) -> Result<Changed, String> {
        const TEXT: &str = "已恢复。";
        match self {
            Removed::Service(service) => kept(TEXT, voice::restore_speech_service(&app, service).await),
            Removed::Definition(record) => {
                restore_voice_definition(app, *record).await?;
                Ok(Changed::new(TEXT, Vec::new()))
            }
        }
    }
}

/// Saves `edit`, which `text` tells of once it is done.
///
/// # Errors
/// Nothing was saved, or not all of it.
pub async fn change(
    app: &DesktopApp,
    text: &'static str,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String> + Send,
) -> Result<Changed, String> {
    kept(text, commands::change_config(app, edit).await)
}

/// What a command that saves settings came to.
///
/// # Errors
/// Nothing was saved, or not all of it.
pub fn kept(text: &'static str, done: Result<commands::ConfigChangeReceipt, String>) -> Result<Changed, String> {
    let receipt = done?;
    if !receipt.rejected.is_empty() {
        let refused: Vec<_> = receipt.rejected.iter().map(InvalidField::describe).collect();
        return Err(format!("部分设置未保存：{}", refused.join("；")));
    }
    Ok(Changed::new(text, receipt.not_applied))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_tells_where_it_happened() {
        let error = VoiceError::new("not_found", "select", "没有这个模型", false).with_field("binding");
        assert_eq!(worded(&error), "没有这个模型（阶段 select · 字段 binding · not_found）");
    }
}
