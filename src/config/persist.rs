//! Atomic non-destructive config persistence for runtime settings.
use super::{
    AppConfig, DEFAULT_AUTO_COMPACT_TOKENS, InvalidField, LoadedConfig, ModelEdit,
    RecordingSettings, RoleRoute, RoleRoutes, UncheckedAppConfig, credentials, lenient, load_app_config_lenient,
    load_app_config_lenient_str, looks_secret,
};
use crate::daemon::{RuntimeSettings, RuntimeSettingsPatch};
use crate::models::ModelError;
use std::{fs, io, path::Path};
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

pub use super::ModelEdit as ConfigModelEdit;

fn field(
    doc: &mut DocumentMut,
    section: &str,
    key: &str,
    value: impl serde::Serialize,
) -> io::Result<()> {
    let table = doc
        .entry(section)
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut new = match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Value::from(s),
        serde_json::Value::Bool(b) => Value::from(b),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *new.decor_mut() = old.decor().clone();
    }
    table.insert(key, Item::Value(new));
    Ok(())
}

/// Lock the read/modify/rename sequence using the same lock as config migration.
pub fn save_runtime_settings(path: &Path, s: &RuntimeSettings) -> io::Result<()> {
    let patch = RuntimeSettingsPatch {
        mode: Some(s.mode),
        pacing: Some(s.pacing),
        motion_trail: Some(s.motion_trail),
        skin: Some(s.skin.clone()),
        locale: Some(s.locale),
        hud_anchor: Some(s.hud_anchor),
        hud_style: Some(s.hud_style),
        muted: None,
    };
    save_runtime_settings_patch(path, &patch)
}

/// Persist only the fields explicitly changed in `patch` after normalizing legacy configs.
pub fn save_runtime_settings_patch(path: &Path, p: &RuntimeSettingsPatch) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        doc = super::migrate::migrate_document(&source, doc)
            .map_err(|_| io::ErrorKind::InvalidData)?;
    }
    let before = tolerate(&doc.to_string())?;
    if let Some(mode) = p.mode {
        field(&mut doc, "control", "execution_mode", mode)?;
    }
    if let Some(pacing) = p.pacing {
        field(&mut doc, "control", "pacing", pacing)?;
    }
    if let Some(locale) = p.locale {
        field(&mut doc, "ui", "locale", locale)?;
    }
    if let Some(skin) = &p.skin {
        field(&mut doc, "ui", "skin", skin)?;
    }
    if let Some(trail) = p.motion_trail {
        field(&mut doc, "ui", "motion_trail", trail)?;
        // H09: keep legacy `[ui].motion_trail` and canonical `[ui.feedback].pointer_trail`
        // synchronized across both standard and inline TOML tables.
        let ui_tbl = doc
            .entry("ui")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or(io::ErrorKind::InvalidData)?;
        if ui_tbl.get("feedback").is_none() {
            ui_tbl.insert("feedback", Item::Table(Table::new()));
        }
        let fb_tbl = ui_tbl
            .get_mut("feedback")
            .and_then(Item::as_table_like_mut)
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut next = Value::from(trail);
        if let Some(old) = fb_tbl.get("pointer_trail").and_then(Item::as_value) {
            *next.decor_mut() = old.decor().clone();
        }
        fb_tbl.insert("pointer_trail", Item::Value(next));
    }
    if let Some(anchor) = p.hud_anchor {
        field(&mut doc, "ui", "hud_anchor", anchor)?;
    }
    if let Some(style) = p.hud_style {
        field(&mut doc, "ui", "hud_style", style)?;
    }
    let output = doc.to_string();
    accept_edit(&before, &output)?;
    credentials::replace(path, output.as_bytes())
}

fn tolerate(source: &str) -> io::Result<LoadedConfig> {
    load_app_config_lenient_str(source)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Entries that were already broken may stay broken; an edit may not add any.
fn accept_edit(before: &LoadedConfig, output: &str) -> io::Result<AppConfig> {
    let after = tolerate(output)?;
    let introduced: Vec<InvalidField> = after
        .invalid_fields
        .into_iter()
        .filter(|field| !before.invalid_fields.contains(field))
        .collect();
    if introduced.is_empty() {
        Ok(after.config)
    } else {
        Err(invalid_input(&describe_all(&introduced)))
    }
}

fn describe_all(fields: &[InvalidField]) -> String {
    fields
        .iter()
        .map(InvalidField::describe)
        .collect::<Vec<_>>()
        .join("；")
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !matches!(name, "disabled" | "passthrough" | "local" | "direct" | "os")
        && !looks_secret(name)
}

/// Apply one provider or role-binding edit, whole or not at all.
pub fn save_model_edit(path: &Path, edit: ModelEdit) -> io::Result<AppConfig> {
    try_update_app_config(path, |doc, config| {
        if lenient::is_pre_v1(doc) {
            return Err(invalid_input(
                "Run `deskdive config migrate --preview` before editing legacy configuration",
            ));
        }
        apply_model_edit(doc, config, edit)
    })
}

fn invalid_input(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn apply_model_edit(doc: &DocumentMut, config: &mut AppConfig, edit: ModelEdit) -> io::Result<Vec<String>> {
    // A provider whose entry is broken is not loaded, yet it is still the one
    // the user wants to repair or delete.
    let exists = |name: &str| {
        doc.get("providers")
            .and_then(Item::as_table_like)
            .is_some_and(|providers| providers.contains_key(name))
    };
    let missing = || io::Error::new(io::ErrorKind::NotFound, "Provider does not exist");
    let key = |table: &str, name: &str| lenient::dotted(&[table, name]);
    match edit {
        ModelEdit::Add { name, provider } => {
            if !valid_provider_name(&name) {
                return Err(invalid_input("Invalid provider name"));
            }
            if exists(&name) {
                return Err(invalid_input("Provider already exists"));
            }
            let edited = vec![key("providers", &name)];
            config.providers.insert(name, provider);
            Ok(edited)
        }
        ModelEdit::Edit {
            original,
            name,
            provider,
        } => {
            if !exists(&original) {
                return Err(missing());
            }
            if !valid_provider_name(&name) || (original != name && exists(&name)) {
                return Err(invalid_input("Invalid or duplicate provider name"));
            }
            let mut edited = vec![key("providers", &original), key("providers", &name)];
            if original != name {
                config.providers.remove(&original);
                for role in ROLES {
                    let route = route_mut(&mut config.routing, role).expect("a known role");
                    if route.provider() == original {
                        *route = match route {
                            RoleRoute::Named(_) => RoleRoute::Named(name.clone()),
                            RoleRoute::WithModel { model, .. } => RoleRoute::WithModel {
                                provider: name.clone(),
                                model: model.clone(),
                            },
                        };
                        edited.push(key("routing", role));
                    }
                }
            }
            config.providers.insert(name, provider);
            Ok(edited)
        }
        ModelEdit::Remove { name } => {
            if !exists(&name) {
                return Err(missing());
            }
            if config.routing.iter().any(|(_, route)| route.provider() == name) {
                return Err(invalid_input("Provider is still bound to a role"));
            }
            config.providers.remove(&name);
            Ok(vec![key("providers", &name)])
        }
        ModelEdit::Bind { role, route } => {
            if let RoleRoute::WithModel { provider, model } = &route
                && (!valid_provider_name(provider) || model.trim().is_empty())
            {
                return Err(invalid_input("Invalid provider or model"));
            }
            *route_mut(&mut config.routing, &role).ok_or_else(|| invalid_input("Unknown role"))? = route;
            Ok(vec![key("routing", &role)])
        }
    }
}

const ROLES: [&str; 5] = ["speech", "brain", "decide", "motor", "verify"];

fn route_mut<'a>(routing: &'a mut RoleRoutes, role: &str) -> Option<&'a mut RoleRoute> {
    Some(match role {
        "speech" => &mut routing.speech,
        "brain" => &mut routing.brain,
        "decide" => &mut routing.decide,
        "motor" => &mut routing.motor,
        "verify" => &mut routing.verify,
        _ => return None,
    })
}

/// Persist operator recording settings without rewriting untouched sections or comments.
pub fn save_recording_settings(path: &Path, settings: &RecordingSettings) -> io::Result<AppConfig> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Run `deskdive config migrate --preview` before editing legacy configuration",
        ));
    }
    let before = tolerate(&source)?;
    let table = doc
        .entry("recording")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(io::ErrorKind::InvalidData)?;
    match settings.output_dir.as_deref() {
        Some(dir) => {
            let mut value = Value::from(dir);
            if let Some(old) = table.get("output_dir").and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert("output_dir", Item::Value(value));
        }
        None => {
            table.remove("output_dir");
        }
    }
    {
        let mut value = Value::from(settings.include_hud);
        if let Some(old) = table.get("include_hud").and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert("include_hud", Item::Value(value));
    }
    match settings.max_disk_mb {
        Some(limit) => {
            let mut value =
                Value::from(i64::try_from(limit).map_err(|_| io::ErrorKind::InvalidInput)?);
            if let Some(old) = table.get("max_disk_mb").and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert("max_disk_mb", Item::Value(value));
        }
        None => {
            table.remove("max_disk_mb");
        }
    }
    let output = doc.to_string();
    let updated = accept_edit(&before, &output)?;
    credentials::replace(path, output.as_bytes())?;
    Ok(updated)
}

fn values_semantically_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.value() == y.value(),
        (Value::Integer(x), Value::Integer(y)) => x.value() == y.value(),
        (Value::Float(x), Value::Float(y)) => x.value() == y.value(),
        (Value::Boolean(x), Value::Boolean(y)) => x.value() == y.value(),
        (Value::Datetime(x), Value::Datetime(y)) => x.value() == y.value(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(lx, ly)| values_semantically_equal(lx, ly))
        }
        (Value::InlineTable(x), Value::InlineTable(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|yv| values_semantically_equal(v, yv)))
        }
        _ => false,
    }
}

fn merge_tables_preserving_unknown(
    existing: &mut dyn TableLike,
    old_known: Option<&dyn TableLike>,
    next: &dyn TableLike,
) {
    if let Some(old_known_tbl) = old_known {
        let removed_known: Vec<String> = old_known_tbl
            .iter()
            .map(|(k, _)| k.to_owned())
            .filter(|k| !next.contains_key(k))
            .collect();
        for key in removed_known {
            existing.remove(&key);
        }
    }

    for (key, next_item) in next.iter() {
        let old_known_child = old_known.and_then(|t| t.get(key)).and_then(Item::as_table_like);
        match (existing.get_mut(key), next_item) {
            (Some(existing_item), Item::Table(next_tbl)) if existing_item.is_table_like() => {
                if let Some(existing_tbl) = existing_item.as_table_like_mut() {
                    merge_tables_preserving_unknown(existing_tbl, old_known_child, next_tbl);
                }
            }
            (Some(existing_item), Item::Value(next_val)) => {
                if let Some(existing_val) = existing_item.as_value() {
                    if values_semantically_equal(existing_val, next_val) {
                        continue;
                    }
                    let mut cloned = next_val.clone();
                    *cloned.decor_mut() = existing_val.decor().clone();
                    *existing_item = Item::Value(cloned);
                } else {
                    *existing_item = Item::Value(next_val.clone());
                }
            }
            _ => {
                existing.insert(key, next_item.clone());
            }
        }
    }
}

const AUTO_COMPACT_KEY: &str = "chat.auto_compact_tokens";

fn auto_compact_error(loaded: &LoadedConfig) -> Option<String> {
    loaded
        .invalid_fields
        .iter()
        .find(|field| field.path == AUTO_COMPACT_KEY || field.isolated_path == "chat")
        .map(|field| format!("配置项 {}，未自动覆盖原值。", field.describe()))
}

/// Reads `[chat].auto_compact_tokens` from a config file path and returns
/// `(effective_value, optional_field_error)` so invalid disk values report locally
/// without clobbering disk defaults or blocking unrelated tabs.
#[must_use]
pub fn read_chat_auto_compact_tokens_state(path: &Path) -> (u64, Option<String>) {
    if !path.exists() {
        return (DEFAULT_AUTO_COMPACT_TOKENS, None);
    }
    match load_app_config_lenient(path) {
        Ok(loaded) => {
            let error = auto_compact_error(&loaded);
            (loaded.config.chat.auto_compact_tokens, error)
        }
        Err(err) => (
            DEFAULT_AUTO_COMPACT_TOKENS,
            Some(format!("无法读取配置文件：{err}")),
        ),
    }
}

/// [`load_app_config_lenient_str`] for callers that can only report
/// `[chat].auto_compact_tokens`: any other broken entry is still an error.
pub fn load_app_config_isolating_chat_auto_compact_str(
    source: &str,
) -> Result<(AppConfig, Option<String>), ModelError> {
    let loaded = load_app_config_lenient_str(source)?;
    let others: Vec<String> = loaded
        .invalid_fields
        .iter()
        .filter(|field| field.path != AUTO_COMPACT_KEY)
        .map(InvalidField::describe)
        .collect();
    if !others.is_empty() {
        return Err(ModelError::Config(others.join("；")));
    }
    let error = auto_compact_error(&loaded);
    Ok((loaded.config, error))
}

/// File variant of [`load_app_config_isolating_chat_auto_compact_str`].
pub fn load_app_config_isolating_chat_auto_compact(
    path: &Path,
) -> Result<(AppConfig, Option<String>), ModelError> {
    let source = fs::read_to_string(path)
        .map_err(|e| ModelError::Config(format!("Cannot read configuration ({})", e.kind())))?;
    load_app_config_isolating_chat_auto_compact_str(&source)
}

fn upsert_chat_auto_compact_tokens_in_doc(
    raw: &str,
    tokens: u64,
) -> Result<String, String> {
    let tokens_i64 = i64::try_from(tokens)
        .map_err(|_| "自动压缩阈值超出 TOML 整数范围。".to_owned())?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|err| format!("配置文件 TOML 语法损坏，未覆盖原配置：{err}"))?;

    let next_val = Value::from(tokens_i64);
    if let Some(chat_item) = doc.get_mut("chat") {
        if let Some(inline) = chat_item.as_inline_table_mut() {
            if let Some(existing_val) = inline.get_mut("auto_compact_tokens") {
                let mut styled = next_val;
                *styled.decor_mut() = existing_val.decor().clone();
                *existing_val = styled;
            } else {
                inline.insert("auto_compact_tokens", next_val);
            }
        } else if let Some(table) = chat_item.as_table_like_mut() {
            if let Some(existing_item) = table.get_mut("auto_compact_tokens") {
                if let Some(existing_val) = existing_item.as_value() {
                    let mut styled = next_val;
                    *styled.decor_mut() = existing_val.decor().clone();
                    *existing_item = Item::Value(styled);
                } else {
                    *existing_item = toml_edit::value(tokens_i64);
                }
            } else {
                table.insert("auto_compact_tokens", toml_edit::value(tokens_i64));
            }
        } else {
            return Err("现有配置文件中 `chat` 字段不是表结构，未覆盖原配置。".to_owned());
        }
    } else {
        let mut chat_table = Table::new();
        chat_table.insert("auto_compact_tokens", toml_edit::value(tokens_i64));
        doc.insert("chat", Item::Table(chat_table));
    }

    let updated = doc.to_string();
    let reloaded = load_app_config_lenient_str(&updated)
        .map_err(|err| format!("写入自动压缩阈值后配置校验失败：{err}"))?;
    if auto_compact_error(&reloaded).is_some()
        || reloaded.config.chat.auto_compact_tokens != tokens
    {
        return Err("写入自动压缩阈值后回读校验不一致。".to_owned());
    }
    Ok(updated)
}

/// Atomically updates ONLY `[chat].auto_compact_tokens` (`0` = disabled, non-negative integer)
/// in `path` using the shared config file lock, `toml_edit::DocumentMut`, and atomic replace.
///
/// Preserves top-level and inline comments, `[ chat ]` formatting, inline tables (`chat = { ... }`),
/// and all unrelated configuration sections. Refuses to overwrite malformed/corrupt TOML files.
/// When `path` does not exist yet, initializes from `seed_if_missing` (or [`AppConfig::default`]).
pub fn save_chat_auto_compact_tokens(
    path: &Path,
    tokens: u64,
    seed_if_missing: Option<&AppConfig>,
) -> Result<u64, String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|err| format!("无法创建配置目录 {}：{err}", dir.display()))?;
    }
    let _guard = credentials::lock(path)
        .map_err(|err| format!("锁定配置文件失败（{}）", err.kind()))?;

    let current_raw = match fs::read_to_string(path) {
        Ok(raw) => {
            if load_app_config_lenient_str(&raw).is_err() {
                return Err(
                    "配置文件无法读取或格式损坏，未覆盖原配置，请先修复或重置配置。".to_owned(),
                );
            }
            raw
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let default_cfg = AppConfig::default();
            let seed = seed_if_missing.unwrap_or(&default_cfg);
            toml::to_string_pretty(seed)
                .map_err(|e| format!("初始化配置文件失败：{e}"))?
        }
        Err(err) => return Err(format!("读取配置文件失败：{err}")),
    };

    let updated_raw = upsert_chat_auto_compact_tokens_in_doc(&current_raw, tokens)?;
    credentials::replace(path, updated_raw.as_bytes())
        .map_err(|err| format!("保存配置文件失败（{}）", err.kind()))?;
    let (verified, verify_err) = read_chat_auto_compact_tokens_state(path);
    if let Some(err) = verify_err {
        return Err(err);
    }
    Ok(verified)
}

/// Result of a save that tolerates broken entries.
#[derive(Clone, Debug, PartialEq)]
pub struct SaveReport {
    /// The configuration now on disk, as the next load will see it.
    pub config: AppConfig,
    /// Entries of the request that broke a rule. They were not written; the
    /// file keeps whatever it held for them.
    pub rejected: Vec<InvalidField>,
    /// Broken entries still on disk, untouched.
    pub invalid_fields: Vec<InvalidField>,
}

/// Save `cfg` field by field, keeping comments and unknown keys.
///
/// A broken entry on disk stays verbatim unless `cfg` moved it off the default
/// it was loaded with, or its dotted key (or a parent) is listed in `edited`,
/// which is how a caller records "the user really chose the default". A broken
/// entry in `cfg` is reported in [`SaveReport::rejected`] while everything else
/// is saved. A file that is not TOML is refused and left alone.
pub fn save_app_config_lenient(
    path: &Path,
    cfg: &AppConfig,
    edited: &[String],
) -> io::Result<SaveReport> {
    let _guard = lock_config(path)?;
    let existing = read_or_empty(path)?;
    write_merged(path, &existing, cfg, edited)
}

/// Load, change and save under one lock, so an edit is applied to what is on
/// disk now rather than to a snapshot the caller took earlier. `change` returns
/// the dotted keys it set on purpose (see [`save_app_config_lenient`]).
pub fn update_app_config(
    path: &Path,
    change: impl FnOnce(&mut AppConfig) -> Vec<String>,
) -> io::Result<SaveReport> {
    let _guard = lock_config(path)?;
    let existing = read_or_empty(path)?;
    let mut config = tolerate(&existing)?.config;
    let edited = change(&mut config);
    write_merged(path, &existing, &config, &edited)
}

/// [`update_app_config`] for a change that is saved whole or refused: `change`
/// also sees the file itself and may fail, and an entry the change would break
/// keeps everything as it was.
fn try_update_app_config(
    path: &Path,
    change: impl FnOnce(&DocumentMut, &mut AppConfig) -> io::Result<Vec<String>>,
) -> io::Result<AppConfig> {
    let _guard = lock_config(path)?;
    let existing = read_or_empty(path)?;
    let doc = existing
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let before = tolerate(&existing)?;
    let mut config = before.config.clone();
    let edited = change(&doc, &mut config)?;
    let (output, rejected) = merge_config(&existing, &config, &edited)?;
    if !rejected.is_empty() {
        return Err(invalid_input(&describe_all(&rejected)));
    }
    let updated = accept_edit(&before, &output)?;
    credentials::replace(path, output.as_bytes())?;
    Ok(updated)
}

/// Restore the screenshot/media defaults on disk; see
/// [`AppConfig::reset_media_defaults`].
pub fn reset_media_defaults(path: &Path) -> io::Result<SaveReport> {
    update_app_config(path, AppConfig::reset_media_defaults)
}

fn lock_config(path: &Path) -> io::Result<fs::File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    credentials::lock(path)
}

fn read_or_empty(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

fn write_merged(
    path: &Path,
    existing: &str,
    cfg: &AppConfig,
    edited: &[String],
) -> io::Result<SaveReport> {
    let (output, rejected) = merge_config(existing, cfg, edited)?;
    let written = tolerate(&output)?;
    credentials::replace(path, output.as_bytes())?;
    Ok(SaveReport {
        config: written.config,
        rejected,
        invalid_fields: written.invalid_fields,
    })
}

fn merge_config(
    existing: &str,
    cfg: &AppConfig,
    edited: &[String],
) -> io::Result<(String, Vec<InvalidField>)> {
    let data_error =
        |e: ModelError| io::Error::new(io::ErrorKind::InvalidData, e.to_string());
    let mut doc = lenient::parse_document(existing).map_err(data_error)?;
    if !super::is_v1(&doc) && (doc.contains_key("profiles") || doc.contains_key("verify_roi")) {
        doc = super::migrate::migrate_document(existing, doc).map_err(data_error)?;
    }
    let (on_disk, broken) = lenient::isolate(&mut doc.clone()).map_err(data_error)?;
    let mut cfg = cfg.clone();
    let mut refused = refuse_unusable_mcp_ids(&on_disk, &mut cfg);
    let cfg = &cfg;
    let mut known = document_of(&on_disk, true)?;
    let mut next = document_of(cfg, true)?;
    // Compared in full: an omitted section and its defaults are the same value.
    let (loaded, requested) = (document_of(&on_disk, false)?, document_of(cfg, false)?);
    let (_, rejected) = lenient::isolate(&mut next.clone()).map_err(data_error)?;

    for entry in &broken {
        let path = &entry.segments;
        let isolated = &entry.field.isolated_path;
        let chosen = edited.iter().any(|key| {
            let inside = |inner: &str, outer: &str| {
                inner
                    .strip_prefix(outer)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            };
            inside(isolated, key) || inside(key, isolated)
        });
        let changed = !same_entry(
            lenient::entry(&requested, path),
            lenient::entry(&loaded, path),
        );
        if chosen || changed {
            // Rewriting an entry that was dropped whole must not leave its
            // broken keys behind; a plain field keeps its comments.
            if lenient::entry(&next, path).is_none() || entry.field.path != *isolated {
                lenient::remove(&mut doc, path);
            }
        } else {
            lenient::remove(&mut next, path);
            lenient::remove(&mut known, path);
        }
    }
    for entry in &rejected {
        lenient::remove(&mut next, &entry.segments);
        lenient::remove(&mut known, &entry.segments);
    }
    if edited.iter().any(|key| key == "ui.media_transform") {
        // Earlier versions wrote this limit and nothing reads it. Other saves
        // leave it alone, but restored defaults must not show an old number.
        let retired = ["ui", "media_transform", "thumbnail_max_edge_px"].map(str::to_owned);
        lenient::remove(&mut doc, &retired);
    }
    merge_tables_preserving_unknown(doc.as_table_mut(), Some(known.as_table()), next.as_table());
    refused.extend(rejected.into_iter().map(|entry| entry.field));
    Ok((doc.to_string(), refused))
}

/// Take MCP servers with an id that can never connect out of a request.
///
/// The id becomes part of every tool name, so the MCP client accepts only
/// these characters and this length. Ids already on disk are left to the
/// connection report: an unrelated save is not the place to complain about
/// them. A refused rename leaves the server under its old id.
fn refuse_unusable_mcp_ids(on_disk: &AppConfig, cfg: &mut AppConfig) -> Vec<InvalidField> {
    let saved = &on_disk.tools.mcp.servers;
    let usable = |id: &str| {
        (1..=32).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    let requested = &mut cfg.tools.mcp.servers;
    let refused: Vec<String> = requested
        .keys()
        .filter(|id| !usable(id) && !saved.contains_key(*id))
        .cloned()
        .collect();
    refused
        .into_iter()
        .map(|id| {
            let entry = requested.remove(&id);
            let renamed = saved
                .iter()
                .find(|(old, server)| !requested.contains_key(*old) && Some(*server) == entry.as_ref());
            if let Some((old, server)) = renamed {
                requested.insert(old.clone(), server.clone());
            }
            let path = lenient::dotted(&["tools", "mcp", "servers", &id]);
            InvalidField {
                isolated_path: path.clone(),
                path,
                reason: "服务标识只能用英文字母、数字、下划线和连字符，长度 1 到 32 个字符".into(),
                value: lenient::safe_value(&[], &toml_edit::value(id)),
            }
        })
        .collect()
}

fn document_of(config: &AppConfig, sparse: bool) -> io::Result<DocumentMut> {
    toml::to_string_pretty(&UncheckedAppConfig { config, sparse })
        .map_err(|e| e.to_string())
        .and_then(|text| text.parse::<DocumentMut>().map_err(|e| e.to_string()))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

fn same_entry(a: Option<&Item>, b: Option<&Item>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return a.is_none() && b.is_none();
    };
    match (a.as_table_like(), b.as_table_like()) {
        (Some(x), Some(y)) => {
            x.len() == y.len()
                && x.iter().all(|(key, item)| same_entry(Some(item), y.get(key)))
        }
        (None, None) => match (a.as_value(), b.as_value()) {
            (Some(x), Some(y)) => values_semantically_equal(x, y),
            _ => a.to_string() == b.to_string(),
        },
        _ => false,
    }
}

/// Save a fully valid [`AppConfig`], replacing a file that is not TOML after
/// backing it up to `<filename>.corrupt-<unix_ms>.bak` (returned as `Some`).
/// Broken entries on disk are kept as in [`save_app_config_lenient`], which is
/// what callers that can report per-field results should use.
pub fn save_app_config_preserving(
    path: &Path,
    cfg: &AppConfig,
) -> io::Result<Option<std::path::PathBuf>> {
    cfg.validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let _guard = lock_config(path)?;
    let mut existing = read_or_empty(path)?;
    let mut backup_path = None;
    let merged = merge_config(&existing, cfg, &[]);
    if let Ok((_, rejected)) = &merged
        && let Some(first) = rejected.first()
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, first.describe()));
    }
    if merged.is_err() {
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let backup = credentials::sibling(path, format!("corrupt-{ts_ms}.bak"));
        credentials::replace(&backup, existing.as_bytes())?;
        backup_path = Some(backup);
        existing.clear();
    }
    write_merged(path, &existing, cfg, &[])?;
    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderConfig;

    #[test]
    fn model_edits_preserve_comments_update_bindings_and_reject_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.toml");
        fs::write(
            &legacy,
            "[routing]\nbrain = 'fast'\n[profiles.fast]\nadapter = 'deepseek-chat'\n",
        )
        .unwrap();
        let err = save_model_edit(
            &legacy,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "disabled".into(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("deskdive config migrate --preview")
        );

        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "# keep top comment\nversion = 1\n[routing]\nbrain = \"disabled\"\n[control]\npacing = \"fast\" # keep control\n",
        )
        .unwrap();

        let p = ProviderConfig {
            kind: "openai-compat".into(),
            endpoint: Some("http://127.0.0.1:30000/v1".into()),
            model: Some("Qwen4".into()),
            credential_name: Some(crate::config::KeyRef::new("work").unwrap()),
            ..Default::default()
        };
        assert_eq!(
            save_model_edit(
                &path,
                ModelEdit::Add {
                    name: "local".into(),
                    provider: p.clone(),
                },
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        let cfg = save_model_edit(
            &path,
            ModelEdit::Add {
                name: "local_sgl".into(),
                provider: p.clone(),
            },
        )
        .unwrap();
        assert_eq!(cfg.providers["local_sgl"].model.as_deref(), Some("Qwen4"));

        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: RoleRoute::WithModel {
                    provider: "local_sgl".into(),
                    model: "Qwen4-fast".into(),
                },
            },
        )
        .unwrap();
        let err = save_model_edit(
            &path,
            ModelEdit::Remove {
                name: "local_sgl".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let edited = ProviderConfig {
            kind: "gemini".into(),
            endpoint: Some("https://generativelanguage.googleapis.com".into()),
            ..Default::default()
        };
        let renamed = save_model_edit(
            &path,
            ModelEdit::Edit {
                original: "local_sgl".into(),
                name: "cloud".into(),
                provider: edited,
            },
        )
        .unwrap();
        assert_eq!(
            renamed.routing.brain,
            RoleRoute::WithModel {
                provider: "cloud".into(),
                model: "Qwen4-fast".into(),
            }
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep top comment") && text.contains("# keep control"));

        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "disabled".into(),
            },
        )
        .unwrap();
        let removed = save_model_edit(
            &path,
            ModelEdit::Remove {
                name: "cloud".into(),
            },
        )
        .unwrap();
        assert!(!removed.providers.contains_key("cloud"));
    }

    #[test]
    fn runtime_patch_keeps_legacy_comments_and_table_routes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let legacy = "# about the brain\n[routing]\nspeech='disabled'\nbrain='ds' # route\nmotor='direct'\nverify='os'\n# paid\n[profiles.ds]\nadapter = 'deepseek-chat' # preset\nmodel = 'deepseek-chat' # keep\n";
        let v1 = "version=1\n[routing]\ndecide = { provider = 'ds', model = 'deepseek-chat' } # override\n[providers.ds]\nkind = 'deepseek-chat'\n";
        for source in [legacy, v1] {
            fs::write(&path, source).unwrap();
            let original = AppConfig::from_file(&path).unwrap();
            save_runtime_settings_patch(
                &path,
                &RuntimeSettingsPatch {
                    mode: Some(crate::control::ExecutionMode::Guide),
                    ..Default::default()
                },
            )
            .unwrap();
            let actual = AppConfig::from_file(&path).unwrap();
            assert_eq!(actual.routing, original.routing);
            assert_eq!(actual.providers, original.providers);
            assert_eq!(
                actual.control.execution_mode,
                crate::control::ExecutionMode::Guide
            );
            let saved = fs::read_to_string(&path).unwrap();
            for line in source.lines().filter(|s| s.contains('#')) {
                assert!(saved.contains(&line.replace("adapter", "kind")), "{saved}");
            }
        }
    }

    #[test]
    fn recording_settings_save_preserves_comments_and_removes_cleared_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "# top comment\nversion = 1\n[routing]\nbrain = 'disabled'\n# keep recording note\n[recording]\noutput_dir = '/tmp/old-rec' # path\ninclude_hud = true # overlay\nmax_disk_mb = 512 # cap\n";
        fs::write(&path, source).unwrap();
        let saved = save_recording_settings(
            &path,
            &RecordingSettings {
                output_dir: None,
                include_hud: false,
                max_disk_mb: None,
            },
        )
        .unwrap();
        assert_eq!(
            saved.recording,
            RecordingSettings {
                output_dir: None,
                include_hud: false,
                max_disk_mb: None,
            }
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# top comment"));
        assert!(text.contains("# keep recording note"));
        assert!(text.contains("# overlay"));
        assert!(!text.contains("output_dir"));
        assert!(!text.contains("max_disk_mb"));
    }

    #[test]
    fn save_app_config_preserving_keeps_comments_and_unknown_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        let original = r#"# User custom header comment
version = 1
custom_top_extension = "keep-me"

[routing]
brain = "disabled"

[ui]
# keep ui note
capsule_visible = true
custom_ui_flag = 42

[custom_section]
nested = "preserved"
"#;
        fs::write(&path, original).unwrap();

        let mut cfg = AppConfig::from_file(&path).unwrap();
        cfg.ui.capsule_visible = false;
        cfg.skydive.account_ref = Some("local-oauth".into());
        let backup = save_app_config_preserving(&path, &cfg).unwrap();
        assert!(backup.is_none(), "valid config must not create corrupt backup");

        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# User custom header comment"));
        assert!(saved.contains("custom_top_extension = \"keep-me\""));
        assert!(saved.contains("# keep ui note"));
        assert!(saved.contains("custom_ui_flag = 42"));
        assert!(saved.contains("[custom_section]"));
        assert!(saved.contains("nested = \"preserved\""));

        let reloaded = AppConfig::from_file(&path).unwrap();
        assert!(!reloaded.ui.capsule_visible);
        assert_eq!(reloaded.skydive.account_ref.as_deref(), Some("local-oauth"));

        // Clearing an Option field removes it while still keeping unknown fields.
        let mut cleared = reloaded;
        cleared.skydive.account_ref = None;
        save_app_config_preserving(&path, &cleared).unwrap();
        let after_clear = fs::read_to_string(&path).unwrap();
        assert!(!after_clear.contains("local-oauth"));
        assert!(after_clear.contains("custom_top_extension = \"keep-me\""));
    }

    #[test]
    fn save_app_config_preserving_backs_up_corrupt_original_before_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        let corrupt = "# user had a broken line\nversion = 1\n[providers.my_model\nbroken = true\n";
        fs::write(&path, corrupt).unwrap();

        let cfg = AppConfig::default();
        let backup = save_app_config_preserving(&path, &cfg)
            .unwrap()
            .expect("corrupt config must produce a recoverable backup");
        assert!(backup.exists(), "backup file must exist: {}", backup.display());
        assert_eq!(fs::read_to_string(&backup).unwrap(), corrupt);
        let reloaded = AppConfig::from_file(&path).unwrap();
        assert_eq!(reloaded.version, Some(1));
    }

    const BROKEN: &str = r#"# header
version = 1
[ui]
skin = "reef" # chosen
hud_scale = "huge" # fix me later
[chat]
# why this number
auto_compact_tokens = -1 # keep
system_prompt = "old"
[skydive.video]
width = 1281
strip_max_patches = 512
[targets]
default_id = "local"
[ui.feedback]
retired = true
"#;

    #[test]
    fn a_broken_entry_survives_unrelated_saves_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, BROKEN).unwrap();
        let mut cfg = load_app_config_lenient(&path).unwrap().config;
        cfg.chat.system_prompt = "new".into();
        cfg.skydive.video.fps = 30;
        let report = save_app_config_lenient(&path, &cfg, &[]).unwrap();
        assert!(report.rejected.is_empty());
        assert_eq!(report.invalid_fields.len(), 3);
        assert_eq!(report.config, cfg);
        let saved = fs::read_to_string(&path).unwrap();
        for kept in [
            "# header",
            "skin = \"reef\" # chosen",
            "hud_scale = \"huge\" # fix me later",
            "# why this number\nauto_compact_tokens = -1 # keep",
            "width = 1281",
            "strip_max_patches = 512",
            "default_id = \"local\"",
            "retired = true",
        ] {
            assert!(saved.contains(kept), "lost {kept}:\n{saved}");
        }
        assert!(saved.contains("system_prompt = \"new\"") && saved.contains("fps = 30"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().filter(|e| {
            e.as_ref().unwrap().file_name().to_string_lossy().contains("corrupt")
        }).count(), 0);
    }

    #[test]
    fn a_broken_local_only_is_written_only_when_the_user_decides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, "version = 1\nlocal_only = \"yes\"\n").unwrap();

        let report = update_app_config(&path, |c| {
            c.control.pacing = crate::control::ActionPacing::Calm;
            Vec::new()
        })
        .unwrap();
        assert!(report.config.local_only);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("local_only = \"yes\""), "{saved}");
        assert!(saved.contains("pacing = \"calm\""), "{saved}");

        for wanted in [true, false] {
            fs::write(&path, "version = 1\nlocal_only = \"yes\"\n").unwrap();
            let report = update_app_config(&path, |c| {
                c.local_only = wanted;
                vec!["local_only".to_owned()]
            })
            .unwrap();
            assert_eq!((report.config.local_only, report.invalid_fields.len()), (wanted, 0));
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.contains(&format!("local_only = {wanted}")), "{saved}");
        }
    }

    #[test]
    fn editing_a_broken_entry_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, BROKEN).unwrap();
        let mut cfg = load_app_config_lenient(&path).unwrap().config;
        cfg.ui.hud_scale = Some(1.5);
        // 1280 is the default the broken width already fell back to.
        let edited = ["skydive.video.width".to_owned()];
        let report = save_app_config_lenient(&path, &cfg, &edited).unwrap();
        let left: Vec<_> = report.invalid_fields.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(left, ["chat.auto_compact_tokens"]);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("hud_scale = 1.5 # fix me later"), "{saved}");
        assert!(!saved.contains("1281"), "{saved}");
        assert_eq!(report.config.skydive.video.width, 1280);
    }

    #[test]
    fn a_bad_request_field_does_not_block_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, "version = 1\n[chat]\nsystem_prompt = \"old\"\n").unwrap();
        let mut cfg = load_app_config_lenient(&path).unwrap().config;
        cfg.chat.system_prompt = "use sk-live-abcdef1234567890".into();
        cfg.ui.skin = "reef".parse().unwrap();
        cfg.control.wake_words = vec![" ".into()];
        let report = save_app_config_lenient(&path, &cfg, &[]).unwrap();
        let mut rejected: Vec<_> = report.rejected.iter().map(|f| f.path.as_str()).collect();
        rejected.sort_unstable();
        assert_eq!(rejected, ["chat.system_prompt", "control.wake_words"]);
        assert_eq!(report.config.chat.system_prompt, "old");
        assert_eq!(report.config.ui.skin.as_str(), "reef");
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("sk-live"), "{saved}");
        assert!(report.invalid_fields.is_empty());
    }

    #[test]
    fn an_mcp_server_that_could_never_connect_is_refused_when_it_is_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "version = 1\n[tools.mcp.servers.docs]\nname = \"Docs\"\ncommand = \"d\"\n[tools.mcp.servers.\"old one\"]\nname = \"Old\"\ncommand = \"o\"\n",
        )
        .unwrap();
        let loaded = load_app_config_lenient(&path).unwrap();
        assert!(loaded.invalid_fields.is_empty());
        let mut cfg = loaded.config;
        let servers = &mut cfg.tools.mcp.servers;
        let docs = servers.remove("docs").unwrap();
        servers.insert("my docs".into(), docs.clone());
        for id in ["文档", "a.b", "x".repeat(33).as_str()] {
            servers.insert(id.into(), crate::config::McpServerEntryConfig {
                name: "New".into(),
                ..docs.clone()
            });
        }
        servers.insert("a__b-1".into(), docs.clone());
        cfg.ui.skin = "reef".parse().unwrap();

        let refused = save_app_config_preserving(&path, &cfg).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(!fs::read_to_string(&path).unwrap().contains("reef"));

        let report = save_app_config_lenient(&path, &cfg, &[]).unwrap();
        let mut rejected: Vec<_> = report.rejected.iter().map(|f| f.path.clone()).collect();
        rejected.sort_unstable();
        assert_eq!(
            rejected,
            [
                "tools.mcp.servers.\"a.b\"".to_owned(),
                "tools.mcp.servers.\"my docs\"".to_owned(),
                "tools.mcp.servers.\"文档\"".to_owned(),
                format!("tools.mcp.servers.{}", "x".repeat(33)),
            ]
        );
        let kept: Vec<_> = report.config.tools.mcp.servers.keys().map(String::as_str).collect();
        assert_eq!(kept, ["a__b-1", "docs", "old one"]);
        assert_eq!(report.config.ui.skin.as_str(), "reef");

        let again = save_app_config_lenient(&path, &report.config, &[]).unwrap();
        assert!(again.rejected.is_empty(), "{:?}", again.rejected);
    }

    #[test]
    fn deleting_a_routed_provider_saves_and_flags_only_the_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "version = 1\n[routing]\ndecide = \"a\"\n[providers.a]\nkind = \"ollama\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let mut cfg = load_app_config_lenient(&path).unwrap().config;
        cfg.providers.remove("a");
        cfg.ui.skin = "reef".parse().unwrap();
        let report = save_app_config_lenient(&path, &cfg, &[]).unwrap();
        assert_eq!(report.rejected[0].path, "routing.decide");
        assert!(report.config.providers.is_empty());
        assert_eq!(report.config.ui.skin.as_str(), "reef");
        assert_eq!(report.config.routing.decide.provider(), "local");
        // The next, unrelated save is not held hostage either.
        let mut next = report.config;
        next.ui.skin = "default".parse().unwrap();
        let again = save_app_config_lenient(&path, &next, &[]).unwrap();
        assert!(again.rejected.is_empty());
        assert_eq!(again.config.ui.skin.as_str(), "default");
        assert_eq!(again.invalid_fields[0].path, "routing.decide");
    }

    #[test]
    fn a_dropped_connection_is_kept_until_the_user_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        let source = "version = 1\n[providers.a] # mine\nkind = \"openai-compat\"\nmodel = \"m\"\nendpoint = 5\n";
        fs::write(&path, source).unwrap();
        let cfg = load_app_config_lenient(&path).unwrap().config;
        assert!(cfg.providers.is_empty());
        save_app_config_lenient(&path, &cfg, &[]).unwrap();
        let kept = fs::read_to_string(&path).unwrap();
        assert!(kept.contains("[providers.a] # mine") && kept.contains("endpoint = 5"), "{kept}");

        let repaired = save_model_edit(
            &path,
            ModelEdit::Edit {
                original: "a".into(),
                name: "a".into(),
                provider: ProviderConfig {
                    kind: "openai-compat".into(),
                    model: Some("m".into()),
                    endpoint: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
        assert!(repaired.providers.contains_key("a"));
        assert!(load_app_config_lenient(&path).unwrap().invalid_fields.is_empty());
    }

    #[test]
    fn single_purpose_saves_work_next_to_broken_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, BROKEN).unwrap();
        save_runtime_settings_patch(
            &path,
            &RuntimeSettingsPatch {
                mode: Some(crate::control::ExecutionMode::Guide),
                ..Default::default()
            },
        )
        .unwrap();
        save_recording_settings(&path, &RecordingSettings::default()).unwrap();
        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "decide".into(),
                route: "disabled".into(),
            },
        )
        .unwrap();
        let refused = save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "ghost".into(),
            },
        )
        .unwrap_err();
        assert!(refused.to_string().contains("routing.brain"), "{refused}");
        assert_eq!(save_chat_auto_compact_tokens(&path, 9_000, None), Ok(9_000));
        let left = load_app_config_lenient(&path).unwrap();
        assert_eq!(left.config.control.execution_mode, crate::control::ExecutionMode::Guide);
        assert_eq!(left.invalid_fields.len(), 2);
    }

    #[test]
    fn unparsable_files_are_refused_and_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(&path, "version = 1\n[ui\n").unwrap();
        assert!(save_app_config_lenient(&path, &AppConfig::default(), &[]).is_err());
        assert!(update_app_config(&path, |_| Vec::new()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "version = 1\n[ui\n");
    }

    #[test]
    fn media_reset_clears_every_layer_that_would_win_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "version = 1\n[media]\nmax_edge = 700 # mine\nformat = \"png\"\njpeg_quality = 999\n[ui.media_transform]\nmax_edge_px = 800\n[ui.media_transform.channel_overrides.byok]\njpeg_quality = 11\n[channels.byok.media]\nmax_edge = 600\n[channels.byok.a11y]\nmax_depth = 3\n",
        )
        .unwrap();
        let report = reset_media_defaults(&path).unwrap();
        assert!(report.invalid_fields.is_empty(), "{:?}", report.invalid_fields);
        let fresh = AppConfig::default();
        for channel in [None, Some("byok"), Some("skydive")] {
            assert_eq!(
                report.config.resolve_media(channel, None, None),
                fresh.resolve_media(channel, None, None),
                "{channel:?}"
            );
        }
        assert_eq!(report.config.channels["byok"].a11y.max_depth, Some(3));
        // A later unrelated save must not freeze display defaults into overrides.
        let again = save_app_config_lenient(&path, &report.config, &[]).unwrap();
        assert_eq!(
            again.config.resolve_media(None, None, None),
            fresh.resolve_media(None, None, None)
        );
    }

    #[test]
    fn a_retired_screenshot_limit_is_ignored_and_stays_until_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "version = 1\n[ui.media_transform]\nmax_edge_px = 800\nthumbnail_max_edge_px = 99999 # old\n",
        )
        .unwrap();
        let report = update_app_config(&path, |cfg| {
            cfg.ui.media_transform.max_edge_px = 900;
            Vec::new()
        })
        .unwrap();
        assert!(report.invalid_fields.is_empty(), "{:?}", report.invalid_fields);
        assert_eq!(report.config.ui.media_transform.max_edge_px, 900);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("thumbnail_max_edge_px = 99999 # old"), "{saved}");

        reset_media_defaults(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("99999"), "{saved}");
    }

    /// Every sample in the template has to load once its `# ` is removed, under
    /// keys that exist: unknown ones are ignored rather than rejected.
    #[test]
    fn every_sample_in_the_example_file_is_a_real_setting() {
        fn check(at: &str, sample: &toml_edit::Item, known: Option<&toml_edit::Item>) {
            let known = known.unwrap_or_else(|| panic!("{at} is not a setting"));
            if let Some(table) = sample.as_table_like() {
                for (key, value) in table.iter() {
                    let known = known.as_table_like().and_then(|t| t.get(key));
                    check(&format!("{at}.{key}"), value, known);
                }
            }
        }

        let is_setting = |line: &str| {
            line.starts_with('[')
                || line.split_once(" = ").is_some_and(|(key, _)| {
                    key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
        };
        let source: String = include_str!("../../deskdive.example.toml")
            .lines()
            .map(|line| match line.strip_prefix("# ") {
                Some(sample) if is_setting(sample) => format!("{sample}\n"),
                _ => format!("{line}\n"),
            })
            .collect();
        let loaded = crate::config::load_app_config_lenient_str(&source).unwrap();
        assert_eq!(loaded.invalid_fields, []);
        let sample: DocumentMut = source.parse().unwrap();
        let known = document_of(&loaded.config, false).unwrap();
        for section in ["chat", "skydive", "voice", "delivery", "tools"] {
            assert!(sample.contains_key(section), "{section} has no sample");
        }
        check("", sample.as_item(), Some(known.as_item()));
    }
}
