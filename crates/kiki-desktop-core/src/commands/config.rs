//! Reading, changing and applying the unified `config.toml` (with lossless fallback from legacy `deskdive.toml`).

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use divekit_contract::InputFeedbackConfig;
use kiki_dive_runtime::{
    config::{
        AppConfig, DEFAULT_AUTO_COMPACT_TOKENS, InvalidField, LoadedConfig, PRIMARY_CONFIG_FILE_NAME, RoleRoute,
        load_app_config_lenient,
        persist::{
            read_chat_auto_compact_tokens_state, save_app_config_lenient,
            save_chat_auto_compact_tokens as persist_chat_auto_compact_tokens,
            write_clean_app_config,
        },
        resolve_readable_config_toml,
    },
    daemon::{
        ConfigApplyIssue, DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
    models::tts::WinRtTts,
};
use serde::{Deserialize, Serialize};

use super::{
    ActiveEngineChannel, CONTROL_IPC_TIMEOUT, ConfigNotSaved, DAEMON_PROBE_TIMEOUT, DesktopAppState,
    MaskedGatewayStatus, UnsavedChanges, emit_assistant_snapshot, masked_gateway_status_from_dir, unix_millis,
};
use crate::{
    host::{DesktopApp, DesktopEvent},
    plugins::PluginHost,
    skydive_oauth::known_service_access,
};

pub(super) const CONFIG_FILE_NAME: &str = PRIMARY_CONFIG_FILE_NAME;

/// Default token budget for `[chat].auto_compact_tokens` (`63A §2.5`: 250k default, `0` = disabled),
/// unified with the single source of truth `kiki_dive_runtime::config::DEFAULT_AUTO_COMPACT_TOKENS`.
pub const DEFAULT_CHAT_AUTO_COMPACT_TOKENS: u64 = DEFAULT_AUTO_COMPACT_TOKENS;

fn default_chat_auto_compact_tokens() -> u64 {
    DEFAULT_CHAT_AUTO_COMPACT_TOKENS
}

/// Loads configuration from `config_dir`: unified `config.toml` first, then a
/// read-only legacy fallback to `config_dir/deskdive.toml` or `~/.config/deskdive/{config,deskdive}.toml`.
///
/// Returns `(config, legacy_fallback_used, load_error_message)`. Only a file that
/// cannot be read or is not TOML is an error; an entry with a bad value counts as
/// its default.
pub(crate) fn load_config_from_dir(config_dir: &Path) -> (AppConfig, bool, Option<String>) {
    let (loaded, _source_path, legacy_fallback, error) = load_fields_from_dir(config_dir);
    (loaded.config, legacy_fallback, error)
}

/// [`load_config_from_dir`], also returning the actual readable source path and
/// naming the entries that count as their default.
fn load_fields_from_dir(config_dir: &Path) -> (LoadedConfig, Option<PathBuf>, bool, Option<String>) {
    let defaults = || LoadedConfig {
        config: AppConfig::default(),
        invalid_fields: Vec::new(),
    };
    let Some((path, legacy_fallback)) = resolve_readable_config_toml(config_dir) else {
        return (defaults(), None, false, None);
    };
    match load_app_config_lenient(&path) {
        Ok(loaded) => (loaded, Some(path), legacy_fallback, None),
        Err(err) => (defaults(), Some(path), legacy_fallback, Some(err.to_string())),
    }
}

/// Writes all of `cfg` to `config.toml` in `config_dir`, keeping comments and
/// unknown fields (seeding from legacy `deskdive.toml` verbatim on first write).
/// A bad entry on disk stays as it is unless `cfg` has another value for it.
/// Never writes or deletes the legacy `deskdive.toml`.
///
/// # Errors
/// The file is not TOML (it is left alone, see
/// [`reset_corrupt_config_with_backup_core`]) or could not be written; or some
/// values of `cfg` are not valid, and only the others were saved.
pub(crate) fn save_config_to_dir(config_dir: &Path, cfg: &AppConfig) -> Result<(), String> {
    let report = save_app_config_lenient(&config_dir.join(CONFIG_FILE_NAME), cfg, &[])
        .map_err(|err| friendly_write_error(&err))?;
    if report.rejected.is_empty() {
        Ok(())
    } else {
        Err(rejection(&report.rejected))
    }
}

pub(super) fn friendly_write_error(err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::InvalidData {
        format!(
            "现有配置文件存在格式错误（{err}），已阻止直接覆盖以防丢失配置；请修复文件或使用「备份并重置默认配置」。"
        )
    } else {
        format!("写入配置文件失败：{err}")
    }
}

/// What to tell when `rejected` was not saved.
pub(super) fn rejection(rejected: &[InvalidField]) -> String {
    let fields: Vec<String> = rejected.iter().map(InvalidField::describe).collect();
    format!("没有保存：{}", fields.join("；"))
}

/// Explicitly backs up an unreadable/corrupt `config.toml` (or corrupt legacy
/// fallback source when `config.toml` does not exist yet) as raw bytes to
/// `config.toml.corrupt-<unix_ms>.bak` and atomically writes a clean default
/// configuration without re-reading or decoding the backed-up file.
pub fn reset_corrupt_config_with_backup_core(
    state: &DesktopAppState,
) -> Result<(DesktopConfigSnapshot, Option<PathBuf>), String> {
    let target = state.config_path();
    let cfg = AppConfig::default();
    let source_to_backup = if target.exists() {
        Some(target.clone())
    } else {
        resolve_readable_config_toml(&state.config_dir)
            .filter(|(_, is_legacy)| *is_legacy)
            .map(|(path, _)| path)
    };
    let backup_path = if let Some(src) = source_to_backup {
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)
                .map_err(|err| format!("创建配置目录失败：{err}"))?;
        }
        let backup = state
            .config_dir
            .join(format!("{CONFIG_FILE_NAME}.corrupt-{}.bak", unix_millis()));
        fs::copy(&src, &backup)
            .map_err(|err| format!("备份配置文件 {} 失败：{err}", src.display()))?;
        Some(backup)
    } else {
        None
    };
    write_clean_app_config(&target, &cfg)
        .map_err(|err| format!("重置配置文件失败：{err}"))?;
    let snapshot = build_config_snapshot(state)?;
    state
        .chat_auto_compact_threshold_live
        .store(snapshot.chat_auto_compact_tokens, Ordering::Release);
    Ok((snapshot, backup_path))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopCapabilitiesDto {
    pub winrt_tts: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopConfigSnapshot {
    pub config: AppConfig,
    pub config_path: String,
    /// Actual readable source file on disk (for example legacy `deskdive.toml` before
    /// first write creates `config.toml`), or `None` when no file exists yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_source_path: Option<String>,
    pub skydive_status: MaskedGatewayStatus,
    pub effective_native_feedback: InputFeedbackConfig,
    pub detected_monitor_hz: u16,
    pub winrt_tts_supported: bool,
    pub legacy_config_fallback: bool,
    pub config_load_error: Option<String>,
    pub config_read_error: Option<String>,
    pub can_overwrite_config: bool,
    pub winrt_available: bool,
    pub capabilities: DesktopCapabilitiesDto,
    /// `[chat].auto_compact_tokens` from the unified single-source config (`250_000` default, `0` = off).
    #[serde(default = "default_chat_auto_compact_tokens")]
    pub chat_auto_compact_tokens: u64,
    /// Localized field error when `[chat].auto_compact_tokens` on disk is invalid (e.g. negative or wrong type),
    /// isolated to ChatPage so unrelated tabs can still save without clobbering the user's file (`C01`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_auto_compact_tokens_error: Option<String>,
    /// Entries of the file with a bad value: which, why, and the value without
    /// secrets. Each counts as its default and stays in the file until it is
    /// changed; [`change_config_fields`] with its path sets it to the default.
    #[serde(default)]
    pub invalid_fields: Vec<InvalidField>,
    /// Settings the user changed that could not be written yet. See
    /// [`retry_unsaved_changes`].
    #[serde(default)]
    pub unsaved: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAutoCompactReceipt {
    pub ok: bool,
    pub auto_compact_tokens: u64,
    pub persisted: bool,
    pub config_path: String,
    pub detail: Option<String>,
}

pub async fn get_config_snapshot(
    state: &DesktopAppState,
) -> Result<DesktopConfigSnapshot, String> {
    let config_dir = state.config_dir.clone();
    let config_path = state.config_path();
    let mut snapshot = tokio::task::spawn_blocking(move || build_config_snapshot_parts(&config_dir, &config_path))
        .await
        .map_err(|err| format!("读取配置快照任务异常：{err}"))??;
    add_what_only_runs(state, &mut snapshot);
    Ok(snapshot)
}

pub fn build_config_snapshot(state: &DesktopAppState) -> Result<DesktopConfigSnapshot, String> {
    let mut snapshot = build_config_snapshot_parts(&state.config_dir, &state.config_path())?;
    add_what_only_runs(state, &mut snapshot);
    Ok(snapshot)
}

/// What the files do not tell.
fn add_what_only_runs(state: &DesktopAppState, snapshot: &mut DesktopConfigSnapshot) {
    snapshot.unsaved = state.with_unsaved(|unsaved| unsaved.names());
    let status = &mut snapshot.skydive_status;
    status.oauth_service = known_service_access(state, status.oauth_service.take());
}

/// Reads `[chat].auto_compact_tokens` via the single-source `kiki_dive_runtime::config::persist` helper
/// and returns `(effective_value, optional_field_error)` so invalid disk values report locally
/// on ChatPage without poisoning unrelated tabs or overwriting disk values with defaults (`C01`).
pub fn read_chat_auto_compact_tokens_state_from_dir(config_dir: &Path) -> (u64, Option<String>) {
    let readable = resolve_readable_config_toml(config_dir);
    let Some((path, _)) = readable.filter(|(p, _)| p.exists()) else {
        return (DEFAULT_CHAT_AUTO_COMPACT_TOKENS, None);
    };
    read_chat_auto_compact_tokens_state(&path)
}

/// Reads `[chat].auto_compact_tokens` from the active `config.toml` (falling back to
/// `deskdive.toml` and defaulting to `DEFAULT_CHAT_AUTO_COMPACT_TOKENS = 250_000`; `0` = off).
#[must_use]
pub fn read_chat_auto_compact_tokens_from_dir(config_dir: &Path) -> u64 {
    read_chat_auto_compact_tokens_state_from_dir(config_dir).0
}

/// Losslessly writes `[chat].auto_compact_tokens` (`0` = disabled, any non-negative integer)
/// to `config.toml` via the shared `kiki_dive_runtime::config::persist::save_chat_auto_compact_tokens`
/// atomic primitive (file lock + `toml_edit::DocumentMut` + atomic replace), preserving comments,
/// inline tables, and all unrelated configuration tabs (seeding from legacy `deskdive.toml`
/// on first write), and refusing to clobber corrupt TOML (`C01`).
pub fn write_chat_auto_compact_tokens_in_dir(
    config_dir: &Path,
    tokens: u64,
) -> Result<u64, String> {
    let (existing_cfg, _, load_err) = load_config_from_dir(config_dir);
    if load_err.is_some() {
        return Err("配置文件无法读取或格式损坏，未覆盖原配置，请先修复或重置配置。".to_owned());
    }
    let target_path = config_dir.join(CONFIG_FILE_NAME);
    persist_chat_auto_compact_tokens(&target_path, tokens, Some(&existing_cfg))
}

fn build_config_snapshot_parts(config_dir: &Path, config_path: &Path) -> Result<DesktopConfigSnapshot, String> {
    let (LoadedConfig { config, invalid_fields }, config_source_path, legacy_config_fallback, config_load_error) =
        load_fields_from_dir(config_dir);
    let host = PluginHost::new(config_dir.to_path_buf());
    let effective_native_feedback =
        host.effective_native_hud_config(&config.ui.feedback, &config.ui.plugins);
    let skydive_status = masked_gateway_status_from_dir(config_dir, &config);
    let can_overwrite_config = config_load_error.is_none();
    let winrt_available = WinRtTts::is_supported_in_build();
    let (chat_auto_compact_tokens, chat_auto_compact_tokens_error) = if config_load_error.is_some()
    {
        (DEFAULT_CHAT_AUTO_COMPACT_TOKENS, None)
    } else {
        read_chat_auto_compact_tokens_state_from_dir(config_dir)
    };
    Ok(DesktopConfigSnapshot {
        config,
        config_path: config_path.display().to_string(),
        config_source_path: config_source_path.map(|path| path.display().to_string()),
        skydive_status,
        effective_native_feedback,
        detected_monitor_hz: cua_hud_overlay::detect_primary_monitor_hz(),
        winrt_tts_supported: kiki_dive_runtime::models::tts::WinRtTts::is_supported_in_build(),
        legacy_config_fallback,
        config_read_error: config_load_error.clone(),
        config_load_error,
        can_overwrite_config,
        winrt_available,
        capabilities: DesktopCapabilitiesDto {
            winrt_tts: winrt_available,
        },
        chat_auto_compact_tokens,
        chat_auto_compact_tokens_error,
        invalid_fields,
        unsaved: Vec::new(),
    })
}

pub fn save_chat_auto_compact_tokens_core(
    state: &DesktopAppState,
    auto_compact_tokens: u64,
) -> Result<ChatAutoCompactReceipt, String> {
    let persisted_value =
        write_chat_auto_compact_tokens_in_dir(&state.config_dir, auto_compact_tokens)?;
    state
        .chat_auto_compact_threshold_live
        .store(persisted_value, Ordering::Release);
    Ok(ChatAutoCompactReceipt {
        ok: true,
        auto_compact_tokens: persisted_value,
        persisted: true,
        config_path: state.config_path().display().to_string(),
        detail: Some(if persisted_value == 0 {
            "已关闭自动压缩（已写入 config.toml，在飞与新会话立即生效）。".to_owned()
        } else {
            format!("已保存自动压缩阈值 {persisted_value} tokens（已写入 config.toml，在飞与新会话立即生效）。")
        }),
    })
}

pub async fn save_chat_auto_compact_tokens(
    app: &DesktopApp,
    auto_compact_tokens: u64,
) -> Result<ChatAutoCompactReceipt, String> {
    let receipt = save_chat_auto_compact_tokens_core(app, auto_compact_tokens)?;
    announce_config(app);
    Ok(receipt)
}

/// Drops the model the conversation is pinned to when it no longer fits: the
/// service was switched but the old one's model came along, or the user chose
/// another model for the service itself.
fn release_stale_brain_model(previous: &AppConfig, next: &mut AppConfig) {
    let RoleRoute::WithModel { provider, model } = &next.routing.brain else {
        return;
    };
    let model_of = |config: &AppConfig, id: &str| config.providers.get(id).and_then(|p| p.model.clone());
    let own = model_of(next, provider);
    let before = previous.routing.brain.provider();
    let stale = if provider == before {
        // Pinning and changing the service in one go keeps the pin.
        next.routing.brain == previous.routing.brain && own != model_of(previous, provider)
    } else {
        let carried = match &previous.routing.brain {
            RoleRoute::WithModel { model, .. } => Some(model.clone()),
            RoleRoute::Named(_) => None,
        };
        let from_before = carried.as_ref() == Some(model) || model_of(previous, before).as_ref() == Some(model);
        from_before && own.as_ref() != Some(model)
    };
    if stale {
        next.routing.brain = RoleRoute::Named(provider.clone());
    }
}

/// Changes the saved configuration, then brings the assistant's preferences in
/// line with it.
///
/// # Errors
/// See [`DesktopAppState::update_config`].
pub fn change_config_core(
    state: &DesktopAppState,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<DesktopConfigSnapshot, String> {
    let changed = try_change_config(state, |cfg| edit(cfg).map(|()| Vec::new())).map_err(|failure| failure.message)?;
    if changed.rejected.is_empty() {
        Ok(changed.snapshot)
    } else {
        Err(rejection(&changed.rejected))
    }
}

struct ChangedConfig {
    snapshot: DesktopConfigSnapshot,
    rejected: Vec<InvalidField>,
    /// Dotted keys, see [`concerns`].
    changed: Vec<String>,
}

/// `edit` returns the keys it set on purpose even where the value is the default.
fn try_change_config(
    state: &DesktopAppState,
    edit: impl FnOnce(&mut AppConfig) -> Result<Vec<String>, String>,
) -> Result<ChangedConfig, ConfigNotSaved> {
    let mut ptt_binding_changed = false;
    let saved = state.try_update_config(|cfg| {
        let previous = cfg.clone();
        let edited = edit(cfg)?;
        release_stale_brain_model(&previous, cfg);
        let ptt = |cfg: &AppConfig| {
            cfg.resolve_audio_input(None, None, false)
                .ok()
                .and_then(|r| kiki_dive_runtime::control::normalize_hotkey_chord(&r.effective.ptt_shortcut))
        };
        ptt_binding_changed = ptt(&previous) != ptt(cfg);
        Ok(edited)
    })?;
    let _ = state
        .assistant_power
        .sync_preferences_from_config(&saved.config, ptt_binding_changed);
    let snapshot = build_config_snapshot(state)?;
    state
        .chat_auto_compact_threshold_live
        .store(snapshot.chat_auto_compact_tokens, Ordering::Release);
    Ok(ChangedConfig {
        snapshot,
        rejected: saved.rejected,
        changed: saved.changed,
    })
}

/// A saved configuration change, and what of it is missing.
#[derive(Clone, Debug)]
pub struct ConfigChangeReceipt {
    pub snapshot: DesktopConfigSnapshot,
    /// Values of the change that are not valid and were not saved. The rest was.
    pub rejected: Vec<InvalidField>,
    /// Why parts of the change have not reached the running service. The change
    /// itself is on disk.
    pub not_applied: Vec<String>,
    /// Explicit notice when the configuration was saved while the local service is
    /// offline and will take effect on next service startup.
    pub deferred_notice: Option<String>,
}

/// Changes the saved configuration and applies it to everything running: the
/// assistant, plugin overlays, every window and the local service.
///
/// The one way the UI changes settings. `edit` touches only the fields it is
/// about, so settings changed elsewhere in the meantime are kept.
///
/// # Errors
/// Nothing was saved. When only the writing failed, the change is kept for
/// [`retry_unsaved_changes`]. When some values are saved and others are not
/// valid, that is no error: see [`ConfigChangeReceipt::rejected`].
pub async fn change_config(
    app: &DesktopApp,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<ConfigChangeReceipt, String> {
    change_config_fields(app, &[], edit).await
}

/// [`change_config`] for fields the user set on purpose. A bad entry in the file
/// counts as its default, so choosing that default changes nothing; naming its
/// key here replaces the bad entry all the same.
///
/// `edited` are dotted TOML keys, such as `ui.theme`.
///
/// # Errors
/// As [`change_config`].
pub async fn change_config_fields(
    app: &DesktopApp,
    edited: &[&str],
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<ConfigChangeReceipt, String> {
    let edited = edited.iter().map(|&key| key.to_owned()).collect();
    change_config_naming(app, |cfg| edit(cfg).map(|()| edited)).await
}

/// [`change_config_fields`] where `edit` finds out the fields.
async fn change_config_naming(
    app: &DesktopApp,
    edit: impl FnOnce(&mut AppConfig) -> Result<Vec<String>, String>,
) -> Result<ConfigChangeReceipt, String> {
    match try_change_config(app, edit) {
        Ok(changed) => Ok(apply_config_change(app, Some(app), changed).await),
        Err(failure) => {
            if let Some(lost) = failure.lost {
                app.with_unsaved(|unsaved| unsaved.remember(&lost.0, &lost.1));
                announce_config(app);
            }
            Err(failure.message)
        }
    }
}

/// Saves the changes that could not be written before, then has everything
/// running load the configuration again, as after any change.
///
/// # Errors
/// They could still not be saved, and stay in [`DesktopConfigSnapshot::unsaved`].
pub async fn retry_unsaved_changes(app: &DesktopApp) -> Result<ConfigChangeReceipt, String> {
    let kept = app.with_unsaved(|unsaved| unsaved.clone());
    let mut changed = try_change_config(app, |cfg| {
        *cfg = kept.made_to(cfg)?;
        Ok(kept.names())
    })
    .map_err(|failure| failure.message)?;
    app.with_unsaved(|unsaved| unsaved.forget(&kept));
    changed.snapshot = build_config_snapshot(app)?;
    Ok(apply_config_change(app, Some(app), changed).await)
}

/// Gives up the changes that could not be written.
pub fn discard_unsaved_changes(app: &DesktopApp) {
    app.with_unsaved(|unsaved| *unsaved = UnsavedChanges::default());
    announce_config(app);
}

fn announce_config(app: &DesktopApp) {
    if let Ok(snapshot) = build_config_snapshot(app) {
        app.emit(DesktopEvent::ConfigChanged(Arc::new(snapshot)));
    }
}

/// [`change_config`] without a UI to tell when `app` is `None`.
pub async fn change_config_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<ConfigChangeReceipt, String> {
    let changed = try_change_config(state, |cfg| edit(cfg).map(|()| Vec::new())).map_err(|failure| failure.message)?;
    Ok(apply_config_change(state, app, changed).await)
}

async fn apply_config_change(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    ChangedConfig {
        snapshot,
        rejected,
        changed,
    }: ChangedConfig,
) -> ConfigChangeReceipt {
    let mut not_applied = Vec::new();
    if let Some(app) = app {
        emit_assistant_snapshot(app, state, &state.assistant_power.snapshot());
        app.emit(DesktopEvent::ConfigChanged(Arc::new(snapshot.clone())));
        if let Err(err) = PluginHost::new(state.config_dir.clone())
            .sync_overlay_windows(app, &snapshot.config.ui.plugins)
        {
            not_applied.push(format!("插件悬浮层：{err}"));
        }
    }
    // A SkyDive session draws on a HUD of its own and runs a live audio uplink
    // that may need hot-rebind of device/barge-in settings.
    if let Some(ActiveEngineChannel::Skydive {
        overlay,
        audio_uplink,
        ..
    }) = state.active_session().map(|session| session.channel)
    {
        if let Some(overlay) = overlay {
            let ui = &snapshot.config.ui;
            overlay.set_feedback_config(ui.feedback.clone());
            overlay.set_hud_anchor(ui.hud_anchor);
            overlay.set_hud_style(ui.hud_style);
        }
        let (_, _, audio_changed) = select_reload_sections(&changed);
        if audio_changed
            && let Some(uplink) = audio_uplink
            && let Ok(resolved) = snapshot.config.resolve_audio_input(None, None, false)
        {
            match uplink.apply_live_audio_config_sync(resolved.effective, None).await {
                Ok(Some(warn)) => not_applied.push(warn),
                Ok(None) => {}
                Err(err) => not_applied.push(err),
            }
        }
    }
    let (live_issues, deferred_notice) = notify_live_runtime_controls_for_keys(
        state.ipc_endpoint.clone(),
        snapshot.config.local_only,
        &changed,
    )
    .await;
    not_applied.extend(
        live_issues
            .iter()
            .filter(|issue| concerns(&issue.field, &changed))
            .map(ConfigApplyIssue::describe),
    );
    if state.assistant_power.is_powered_on() {
        let client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(DAEMON_PROBE_TIMEOUT);
        if let Ok(IpcResponse::AssistantPowerState {
            watcher_running,
            speech_listening,
            ..
        }) = client.request(IpcRequest::GetAssistantPower).await
            && let Some(updated) = state.assistant_power.sync_live_byok_capabilities(
                speech_listening,
                watcher_running,
                &snapshot.config,
            )
            && let Some(app) = app
        {
            emit_assistant_snapshot(app, state, &updated);
        }
    }
    for failure in &not_applied {
        tracing::warn!(error = %failure, "config_saved_but_not_applied");
    }
    ConfigChangeReceipt {
        snapshot,
        rejected,
        not_applied,
        deferred_notice,
    }
}

/// Maps changed dotted TOML keys to `(reload_control, reload_delivery, reload_audio)`
/// so saving an unrelated page (e.g., `ui.theme` or `chat.*`) never sends
/// `ControlApplyConfig` and drops a held PTT key.
pub(crate) fn select_reload_sections(changed: &[String]) -> (bool, bool, bool) {
    if changed.is_empty() || changed.iter().any(|k| k.is_empty()) {
        return (true, true, true);
    }
    let key_matches = |key: &str, prefix: &str| {
        key == prefix
            || key
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    let mut control = false;
    let mut delivery = false;
    let mut audio = false;
    for key in changed {
        if key_matches(key, "control")
            || key_matches(key, "watch")
            || key_matches(key, "devices")
            || key_matches(key, "local_only")
            || key_matches(key, "ui.hotkeys")
            || key_matches(key, "ui.feedback")
            || key_matches(key, "ui.skin")
            || key_matches(key, "ui.locale")
            || key_matches(key, "ui.hud_anchor")
            || key_matches(key, "ui.hud_style")
            || key_matches(key, "ui.hud_scale")
            || key_matches(key, "ui.plugins.active_ui_pack")
            || key_matches(key, "audio_input.ptt_shortcut")
            || key_matches(key, "skydive.android")
        {
            control = true;
        }
        if key_matches(key, "delivery")
            || key_matches(key, "tts_profiles")
            || key_matches(key, "providers")
            || key_matches(key, "routing")
            || key_matches(key, "local_only")
            || key_matches(key, "channels")
        {
            delivery = true;
        }
        if key_matches(key, "audio_input")
            || key_matches(key, "providers")
            || key_matches(key, "routing")
            || key_matches(key, "local_only")
            || key_matches(key, "channels")
            || key_matches(key, "stt")
            || key_matches(key, "voice")
        {
            audio = true;
        }
    }
    (control, delivery, audio)
}

/// A failure that says nothing about the next attempt. Loading the settings
/// twice does no harm.
fn is_passing(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionReset, Interrupted, TimedOut, UnexpectedEof, WouldBlock,
    };
    matches!(
        kind,
        BrokenPipe | ConnectionAborted | ConnectionReset | Interrupted | TimedOut | UnexpectedEof | WouldBlock
    )
}

#[cfg(test)]
pub(super) async fn notify_live_runtime_controls(
    ipc_endpoint: PathBuf,
    force_local_only: bool,
) -> Vec<ConfigApplyIssue> {
    notify_live_runtime_controls_for_keys(ipc_endpoint, force_local_only, &[])
        .await
        .0
}

async fn notify_live_runtime_controls_for_keys(
    ipc_endpoint: PathBuf,
    force_local_only: bool,
    changed: &[String],
) -> (Vec<ConfigApplyIssue>, Option<String>) {
    let (reload_control, reload_delivery, reload_audio) = select_reload_sections(changed);
    if !reload_control && !reload_delivery && !reload_audio {
        return (Vec::new(), None);
    }
    let client = LocalIpcClient::new(ipc_endpoint).with_timeout(CONTROL_IPC_TIMEOUT);
    let mut sections: Vec<(&'static str, IpcRequest)> = Vec::new();
    if reload_control {
        sections.push(("control", IpcRequest::ControlApplyConfig));
    }
    if reload_delivery {
        sections.push((
            "delivery",
            IpcRequest::DeliveryApplyConfig {
                channel: None,
                patch: None,
                force_local_only,
            },
        ));
    }
    if reload_audio {
        sections.push((
            "audio_input",
            IpcRequest::AudioApplyConfig {
                channel: None,
                patch: None,
                force_local_only,
            },
        ));
    }
    let mut issues = Vec::new();
    for (section, request) in sections {
        let mut answer = client.request(request.clone()).await;
        if answer.as_ref().is_err_and(|err| is_passing(err.kind())) {
            answer = client.request(request).await;
        }
        match answer {
            Ok(IpcResponse::Accepted) => {}
            Ok(IpcResponse::ConfigApplied(part)) => {
                issues.extend(part.failed);
                issues.extend(part.restart_required);
            }
            Ok(IpcResponse::DeliveryConfig(effective)) => {
                if effective.mode_downgrade_reason.as_deref() == Some("output_device_unavailable") {
                    issues.push(ConfigApplyIssue::new(
                        "delivery.tts.output_device",
                        "所选输出设备不可用，暂时只显示文字",
                    ));
                }
            }
            Ok(IpcResponse::Error { message, .. }) => {
                issues.push(ConfigApplyIssue::new(section, message));
            }
            Ok(other) => {
                issues.push(ConfigApplyIssue::new(
                    section,
                    format!("本地服务返回了意外响应：{other:?}"),
                ));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return (
                    Vec::new(),
                    Some("配置已保存到磁盘，待本地服务启动后生效。".to_owned()),
                );
            }
            Err(err) => {
                issues.push(ConfigApplyIssue::new(
                    section,
                    format!("无法通知运行中的服务（{err}）"),
                ));
            }
        }
    }
    (issues, None)
}

/// Whether what is not in force belongs to a change of the keys `changed`. The
/// service names all of it each time, such as a model service without a key
/// while the user picks another colour.
fn concerns(field: &str, changed: &[String]) -> bool {
    let parts: &[&str] = match field {
        // The service took nothing, or none of this part.
        "" | "control" | "delivery" | "audio_input" => return true,
        _ if field.starts_with("routing") => &["routing", "providers"],
        _ => std::slice::from_ref(&field),
    };
    changed
        .iter()
        .any(|key| parts.iter().any(|part| key.starts_with(*part) || part.starts_with(key.as_str())))
}

/// Backs up an unreadable configuration file and starts over with defaults.
pub async fn reset_corrupt_config_with_backup(
    app: &DesktopApp,
) -> Result<ConfigChangeReceipt, String> {
    let (snapshot, _backup) = reset_corrupt_config_with_backup_core(app)?;
    let _ = app.assistant_power.sync_preferences_from_config(&snapshot.config, true);
    let changed = ChangedConfig {
        snapshot,
        rejected: Vec::new(),
        // All of it.
        changed: vec![String::new()],
    };
    Ok(apply_config_change(app, Some(app), changed).await)
}

/// Puts the look of the hints back. How much moves stays: it is about the user,
/// not about the look.
pub async fn reset_feedback_defaults(app: &DesktopApp) -> Result<ConfigChangeReceipt, String> {
    change_config_fields(app, &["ui.feedback"], |cfg| {
        cfg.ui.feedback = InputFeedbackConfig {
            reduced_motion: cfg.ui.feedback.reduced_motion,
            ..InputFeedbackConfig::default()
        };
        Ok(())
    })
    .await
}

/// Puts every screenshot setting back, also the ones that outrank the shared
/// ones: `[media]` and the overrides of a channel.
pub async fn reset_media_transform_defaults(app: &DesktopApp) -> Result<ConfigChangeReceipt, String> {
    change_config_naming(app, |cfg| Ok(cfg.reset_media_defaults())).await
}

#[cfg(test)]
mod tests;
