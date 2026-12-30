//! Atomic non-destructive config persistence for runtime settings.
use super::{
    AppConfig, DEFAULT_AUTO_COMPACT_TOKENS, InvalidField, LoadedConfig, ModelEdit,
    RecordingSettings, RoleRoute, RoleRoutes, UncheckedAppConfig, credentials, lenient,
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
    let existing = read_existing_or_legacy_seed(path)?;
    let source = if existing.is_empty() {
        "version = 1\n[routing]\n".to_owned()
    } else {
        existing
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
                "Legacy v0.3 configuration must be migrated to version = 1 before applying this edit",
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
    let existing = read_existing_or_legacy_seed(path)?;
    let source = if existing.is_empty() {
        "version = 1\n[routing]\n".to_owned()
    } else {
        existing
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Legacy v0.3 configuration must be migrated to version = 1 before applying this edit",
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

fn decor_has_comment(decor: &toml_edit::Decor) -> bool {
    decor
        .prefix()
        .and_then(|raw| raw.as_str())
        .is_some_and(|s| s.contains('#'))
        || decor
            .suffix()
            .and_then(|raw| raw.as_str())
            .is_some_and(|s| s.contains('#'))
}

fn comment_lines_from_prefix(prefix: &str) -> String {
    let mut out = String::new();
    for line in prefix.split_inclusive('\n') {
        if line.trim_start().starts_with('#') {
            out.push_str(line);
        }
    }
    out
}

fn inline_comment_from_suffix(suffix: &str) -> String {
    let Some(idx) = suffix.find('#') else {
        return String::new();
    };
    let trimmed = suffix[idx..].trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

fn prepend_prefix(decor: &mut toml_edit::Decor, comments: &str) {
    if comments.is_empty() {
        return;
    }
    let current = decor.prefix().and_then(|raw| raw.as_str()).unwrap_or("");
    let mut combined = String::with_capacity(comments.len() + current.len());
    combined.push_str(comments);
    combined.push_str(current);
    decor.set_prefix(combined);
}

fn remove_key_preserving_comments(existing: &mut dyn TableLike, key: &str) -> String {
    let mut carried = existing
        .key(key)
        .and_then(|k| k.leaf_decor().prefix())
        .and_then(|raw| raw.as_str())
        .map(comment_lines_from_prefix)
        .unwrap_or_default();
    if let Some(trailing) = existing
        .get(key)
        .and_then(Item::as_value)
        .and_then(|v| v.decor().suffix())
        .and_then(|raw| raw.as_str())
        .map(inline_comment_from_suffix)
    {
        carried.push_str(&trailing);
    }
    let next_sibling = existing
        .iter()
        .skip_while(|(k, _)| *k != key)
        .nth(1)
        .map(|(k, _)| k.to_owned());
    existing.remove(key);
    if !carried.is_empty()
        && let Some(next_key) = next_sibling
        && let Some(mut next_key_mut) = existing.key_mut(&next_key)
    {
        prepend_prefix(next_key_mut.leaf_decor_mut(), &carried);
        return String::new();
    }
    carried
}

/// Map-container paths in [`AppConfig`] whose children are user-named entries.
/// Even when the last valid entry is removed (causing `skip_serializing_if` to
/// omit the empty container from the non-sparse `full` document), the container
/// itself must only prune entries present in `old_known` so isolated/broken or
/// device-store-only sibling records are never wiped.
fn is_collection_container(path: &[&str]) -> bool {
    matches!(
        path,
        ["providers"]
            | ["uplinks"]
            | ["tts_profiles"]
            | ["channels"]
            | ["targets", "devices"]
            | ["tools", "mcp", "servers"]
            | ["tools", "mcp", "servers", _, "env_refs"]
            | ["tools", "permissions"]
            | ["tools", "permissions", _]
            | ["voice", "profiles"]
            | ["voice", "by_engine"]
            | ["voice", "mic_routes"]
            | ["voice", "desired_bindings"]
            | ["voice", "slot_idle_unload_secs"]
            | ["ui", "feedback", "scene_overrides"]
            | ["ui", "media_transform", "channel_overrides"]
            | ["ui", "plugins", "plugin_configs"]
    )
}

/// Merge `next` (sparse serialization) into `existing`, using `full` (non-sparse
/// serialization) and `path` to distinguish:
/// 1. Map containers (`is_collection_container`) and fixed schema tables present
///    in `full`: recurse and prune only children in `old_known`, preserving
///    unknown/isolated siblings and prefix/inline comments, dropping the header
///    only if empty with no comments.
/// 2. Explicitly removed named map entries (not a container and absent in `full`):
///    remove the whole table cleanly so deleted devices, providers, or MCP
///    servers never leave behind stale keys (such as `address`) or empty headers.
fn merge_tables_preserving_unknown(
    existing: &mut dyn TableLike,
    old_known: Option<&dyn TableLike>,
    next: &dyn TableLike,
    full: Option<&dyn TableLike>,
    path: &[&str],
) -> String {
    let mut carried_out = String::new();
    if let Some(old_known_tbl) = old_known {
        let removed_known: Vec<String> = old_known_tbl
            .iter()
            .map(|(k, _)| k.to_owned())
            .filter(|k| !next.contains_key(k))
            .collect();
        let empty = Table::new();
        for key in removed_known {
            let mut child_path = Vec::with_capacity(path.len() + 1);
            child_path.extend_from_slice(path);
            child_path.push(key.as_str());
            if let Some(old_known_child) =
                old_known_tbl.get(&key).and_then(Item::as_table_like)
                && let Some(existing_child) =
                    existing.get_mut(&key).and_then(Item::as_table_like_mut)
            {
                let full_child = full.and_then(|f| f.get(&key)).and_then(Item::as_table_like);
                let container = is_collection_container(&child_path);
                if full_child.is_some() || container {
                    let child_full = full_child.unwrap_or(&empty);
                    let child_leftover = merge_tables_preserving_unknown(
                        existing_child,
                        Some(old_known_child),
                        &empty,
                        Some(child_full),
                        &child_path,
                    );
                    if !child_leftover.is_empty() {
                        if let Some(tbl) = existing.get_mut(&key).and_then(Item::as_table_mut) {
                            let suffix = tbl
                                .decor()
                                .suffix()
                                .and_then(|raw| raw.as_str())
                                .unwrap_or("");
                            let mut combined = String::from(suffix);
                            if !combined.ends_with('\n') {
                                combined.push('\n');
                            }
                            combined.push_str(child_leftover.trim_end_matches('\n'));
                            tbl.decor_mut().set_suffix(combined);
                        } else {
                            carried_out.push_str(&child_leftover);
                        }
                    }
                    let child_empty = existing
                        .get(&key)
                        .and_then(Item::as_table_like)
                        .is_some_and(|t| t.is_empty());
                    let child_has_comment = existing
                        .key(&key)
                        .is_some_and(|k| decor_has_comment(k.leaf_decor()))
                        || existing
                            .get(&key)
                            .and_then(Item::as_table)
                            .is_some_and(|t| decor_has_comment(t.decor()));
                    if child_empty && !child_has_comment {
                        let leftover = remove_key_preserving_comments(existing, &key);
                        carried_out.push_str(&leftover);
                    }
                } else {
                    // Explicitly removed named map entry or cleared optional section: delete whole.
                    existing.remove(&key);
                }
            } else {
                let leftover = remove_key_preserving_comments(existing, &key);
                carried_out.push_str(&leftover);
            }
        }
        if !carried_out.is_empty() {
            let first_remaining = existing.iter().next().map(|(k, _)| k.to_owned());
            if let Some(first_remaining) = first_remaining
                && let Some(mut key_mut) = existing.key_mut(&first_remaining)
            {
                prepend_prefix(key_mut.leaf_decor_mut(), &carried_out);
                carried_out.clear();
            }
        }
    }

    for (key, next_item) in next.iter() {
        let old_known_child = old_known.and_then(|t| t.get(key)).and_then(Item::as_table_like);
        let full_child = full.and_then(|t| t.get(key)).and_then(Item::as_table_like);
        match (existing.get_mut(key), next_item) {
            (Some(existing_item), Item::Table(next_tbl)) if existing_item.is_table_like() => {
                if let Some(existing_tbl) = existing_item.as_table_like_mut() {
                    let mut child_path = Vec::with_capacity(path.len() + 1);
                    child_path.extend_from_slice(path);
                    child_path.push(key);
                    let _ = merge_tables_preserving_unknown(
                        existing_tbl,
                        old_known_child,
                        next_tbl,
                        full_child,
                        &child_path,
                    );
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
    carried_out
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
    match super::load_readable_config_from_path(path) {
        Ok(None) => (DEFAULT_AUTO_COMPACT_TOKENS, None),
        Ok(Some((loaded, _, _))) => {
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
            if let Some((legacy_path, true)) = super::resolve_readable_config_path(path) {
                let raw = fs::read_to_string(&legacy_path)
                    .map_err(|read_err| format!("读取旧配置文件失败：{read_err}"))?;
                if load_app_config_lenient_str(&raw).is_err() {
                    return Err(
                        "配置文件无法读取或格式损坏，未覆盖原配置，请先修复或重置配置。".to_owned(),
                    );
                }
                raw
            } else {
                let default_cfg = AppConfig::default();
                let seed = seed_if_missing.unwrap_or(&default_cfg);
                toml::to_string_pretty(seed)
                    .map_err(|e| format!("初始化配置文件失败：{e}"))?
            }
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
    let existing = read_existing_or_legacy_seed(path)?;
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
    let existing = read_existing_or_legacy_seed(path)?;
    let mut config = tolerate(&existing)?.config;
    let edited = change(&mut config);
    write_merged(path, &existing, &config, &edited)
}

fn key_overlaps_edited(path: &str, isolated_path: &str, edited: &[String]) -> bool {
    let overlaps = |a: &str, b: &str| {
        a.strip_prefix(b)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            || b.strip_prefix(a)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    edited
        .iter()
        .any(|key| overlaps(path, key) || overlaps(isolated_path, key))
}

/// [`update_app_config`] for a change that is saved whole or refused: `change`
/// also sees the file itself and may fail, and an entry the change itself would
/// break keeps everything as it was without letting unrelated pre-existing
/// warnings block valid edits.
fn try_update_app_config(
    path: &Path,
    change: impl FnOnce(&DocumentMut, &mut AppConfig) -> io::Result<Vec<String>>,
) -> io::Result<AppConfig> {
    let _guard = lock_config(path)?;
    let existing = read_existing_or_legacy_seed(path)?;
    let doc = existing
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let before = tolerate(&existing)?;
    let mut config = before.config.clone();
    let edited = change(&doc, &mut config)?;
    let (output, rejected) = merge_config(&existing, &config, &edited)?;
    let relevant_rejected: Vec<InvalidField> = if edited.is_empty() {
        rejected
    } else {
        rejected
            .into_iter()
            .filter(|field| key_overlaps_edited(&field.path, &field.isolated_path, &edited))
            .collect()
    };
    if !relevant_rejected.is_empty() {
        return Err(invalid_input(&describe_all(&relevant_rejected)));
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

/// Reads `path` if it exists; otherwise, when writing the primary `config.toml`
/// for the first time while a readable legacy fallback (such as `deskdive.toml`)
/// exists, seeds the merge from the legacy file verbatim (read-only) so comments
/// and unknown custom fields migrate losslessly into `config.toml` without ever
/// modifying or deleting the legacy file.
fn read_existing_or_legacy_seed(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(raw),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some((legacy_path, true)) = super::resolve_readable_config_path(path) {
                fs::read_to_string(&legacy_path)
            } else {
                Ok(String::new())
            }
        }
        Err(e) => Err(e),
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
    let mut newly_rejected = Vec::new();
    for entry in rejected {
        let already_broken = broken.iter().any(|b| b.segments == entry.segments);
        let unchanged_on_disk = already_broken
            && !key_overlaps_edited(&entry.field.path, &entry.field.isolated_path, edited)
            && same_entry(
                lenient::entry(&doc, &entry.segments),
                lenient::entry(&next, &entry.segments),
            );
        lenient::remove(&mut next, &entry.segments);
        lenient::remove(&mut known, &entry.segments);
        if !unchanged_on_disk {
            newly_rejected.push(entry.field);
        }
    }
    if edited.iter().any(|key| key == "ui.media_transform") {
        // Earlier versions wrote this limit and nothing reads it. Other saves
        // leave it alone, but restored defaults must not show an old number.
        let retired = ["ui", "media_transform", "thumbnail_max_edge_px"].map(str::to_owned);
        lenient::remove(&mut doc, &retired);
    }
    let _ = merge_tables_preserving_unknown(
        doc.as_table_mut(),
        Some(known.as_table()),
        next.as_table(),
        Some(requested.as_table()),
        &[],
    );
    refused.extend(newly_rejected);
    Ok((doc.to_string(), refused))
}

/// Take MCP servers with blank or control-character ids out of a request.
///
/// Ids already on disk are left alone: an unrelated save is not the place to
/// complain about them. A refused rename leaves the server under its old id.
fn refuse_unusable_mcp_ids(on_disk: &AppConfig, cfg: &mut AppConfig) -> Vec<InvalidField> {
    let saved = &on_disk.tools.mcp.servers;
    let usable = |id: &str| !id.trim().is_empty() && !id.chars().any(char::is_control);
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
                reason: "服务标识不能为空，也不能包含控制字符".into(),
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

/// Atomically writes a clean validated [`AppConfig`] to `path` under the shared
/// config file lock without reading `path` or seeding from legacy fallback files.
/// Used by explicit corrupt-config recovery after the caller has already backed up
/// the raw bytes of any unreadable primary or legacy file.
pub fn write_clean_app_config(path: &Path, cfg: &AppConfig) -> io::Result<()> {
    cfg.validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let output = document_of(cfg, true)?.to_string();
    let _guard = lock_config(path)?;
    credentials::replace(path, output.as_bytes())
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
    let mut existing = read_existing_or_legacy_seed(path)?;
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
    use crate::config::{ProviderConfig, load_app_config_lenient};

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
                .contains("Legacy v0.3 configuration must be migrated to version = 1")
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
        assert!(!report.config.local_only);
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
    fn mcp_server_ids_allow_unicode_dots_and_long_names_while_refusing_blank_or_control_chars() {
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
        let long_id = "x".repeat(48);
        for id in ["my docs", "文档", "a.b", long_id.as_str(), "a__b-1"] {
            servers.insert(
                id.into(),
                crate::config::McpServerEntryConfig {
                    name: "New".into(),
                    ..docs.clone()
                },
            );
        }
        servers.insert("   ".into(), docs.clone());
        servers.insert("bad\nid".into(), docs.clone());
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
                "tools.mcp.servers.\"   \"".to_owned(),
                "tools.mcp.servers.\"bad\\nid\"".to_owned(),
            ]
        );
        for allowed in ["my docs", "文档", "a.b", long_id.as_str(), "a__b-1", "old one"] {
            assert!(
                report.config.tools.mcp.servers.contains_key(allowed),
                "expected {allowed:?} to be kept"
            );
        }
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
        assert_eq!(report.config.channels["byok"].device.a11y.max_depth, Some(3));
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
        let source: String = include_str!("../../config.example.toml")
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

    #[test]
    fn first_save_to_config_toml_losslessly_migrates_legacy_deskdive_toml_and_guards_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy_path = dir.path().join(crate::config::LEGACY_CONFIG_FILE_NAME);
        let primary_path = dir.path().join(crate::config::PRIMARY_CONFIG_FILE_NAME);
        let legacy_raw = concat!(
            "# top-level personal note\n",
            "version = 1\n",
            "custom_extra_key = \"keep-verbatim\"\n",
            "\n",
            "[control.coexistence]\n",
            "# deadband note\n",
            "deadband_px = 18\n",
            "\n",
            "[custom_table]\n",
            "answer = 42\n",
        );
        fs::write(&legacy_path, legacy_raw).expect("seed deskdive.toml");

        // 1. Cold read & runtime re-read through primary_path resolve legacy deskdive.toml.
        let (loaded, source, is_legacy) =
            crate::config::load_readable_config_from_path(&primary_path)
                .expect("read legacy")
                .expect("some config");
        assert!(is_legacy);
        assert_eq!(source, legacy_path);
        assert_eq!(loaded.config.control.coexistence.deadband_px, 18);

        // First save to config.toml merges over legacy_raw without touching deskdive.toml.
        let mut updated = loaded.config.clone();
        updated.local_only = true;
        let report = save_app_config_lenient(&primary_path, &updated, &[]).expect("migrate save");
        assert!(report.rejected.is_empty());
        assert!(primary_path.exists());
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("legacy untouched"),
            legacy_raw
        );
        let migrated = fs::read_to_string(&primary_path).expect("read config.toml");
        assert!(migrated.contains("# top-level personal note"), "{migrated}");
        assert!(migrated.contains("custom_extra_key = \"keep-verbatim\""), "{migrated}");
        assert!(migrated.contains("# deadband note"), "{migrated}");
        assert!(migrated.contains("[custom_table]") && migrated.contains("answer = 42"), "{migrated}");
        assert!(migrated.contains("local_only = true"), "{migrated}");

        // 2. Both files present -> config.toml wins on reload.
        let (reloaded, source2, is_legacy2) =
            crate::config::load_readable_config_from_path(&primary_path)
                .expect("reload")
                .expect("some");
        assert!(!is_legacy2);
        assert_eq!(source2, primary_path);
        assert_eq!(reloaded.config.control.coexistence.deadband_px, 18);
        assert!(reloaded.config.local_only);

        // 3. Corrupt config.toml errors and refuses default overwrite.
        let broken = "version = 1\n[control\nbroken = true\n";
        fs::write(&primary_path, broken).expect("seed corrupt config.toml");
        assert!(crate::config::load_readable_config_from_path(&primary_path).is_err());
        let err = save_app_config_lenient(&primary_path, &AppConfig::default(), &[])
            .expect_err("corrupt config.toml must not be overwritten");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&primary_path).expect("corrupt intact"), broken);
    }

    #[test]
    fn save_runtime_settings_patch_and_recording_losslessly_seed_legacy_deskdive_toml() {
        let legacy_raw = concat!(
            "# top-level legacy note\n",
            "version = 1\n",
            "custom_top = \"keep-me\"\n",
            "\n",
            "[control.coexistence]\n",
            "# deadband comment\n",
            "deadband_px = 18\n",
            "\n",
            "[skydive]\n",
            "# skydive comment\n",
            "history_retention_days = 14\n",
            "custom_nested = \"keep-nested\"\n",
        );

        // 1. save_runtime_settings_patch seeds from legacy deskdive.toml.
        let dir1 = tempfile::tempdir().expect("tempdir1");
        let legacy1 = dir1.path().join(crate::config::LEGACY_CONFIG_FILE_NAME);
        let primary1 = dir1.path().join(crate::config::PRIMARY_CONFIG_FILE_NAME);
        fs::write(&legacy1, legacy_raw).expect("seed deskdive.toml");
        save_runtime_settings_patch(
            &primary1,
            &RuntimeSettingsPatch {
                motion_trail: Some(false),
                ..Default::default()
            },
        )
        .expect("patch save");
        assert!(primary1.exists());
        assert_eq!(fs::read_to_string(&legacy1).expect("legacy intact"), legacy_raw);
        let saved1 = fs::read_to_string(&primary1).expect("read config.toml");
        assert!(saved1.contains("# top-level legacy note"), "{saved1}");
        assert!(saved1.contains("custom_top = \"keep-me\""), "{saved1}");
        assert!(saved1.contains("# deadband comment"), "{saved1}");
        assert!(saved1.contains("# skydive comment"), "{saved1}");
        assert!(saved1.contains("custom_nested = \"keep-nested\""), "{saved1}");
        let loaded1 = crate::config::load_app_config_lenient(&primary1).expect("reload1");
        assert!(loaded1.invalid_fields.is_empty(), "{:?}", loaded1.invalid_fields);
        assert_eq!(loaded1.config.control.coexistence.deadband_px, 18);
        assert_eq!(loaded1.config.skydive.history_retention_days, 14);
        assert!(!loaded1.config.ui.motion_trail);
        assert!(!loaded1.config.ui.feedback.pointer_trail);

        // 2. save_recording_settings seeds from legacy deskdive.toml.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let legacy2 = dir2.path().join(crate::config::LEGACY_CONFIG_FILE_NAME);
        let primary2 = dir2.path().join(crate::config::PRIMARY_CONFIG_FILE_NAME);
        fs::write(&legacy2, legacy_raw).expect("seed deskdive.toml");
        let updated2 = save_recording_settings(
            &primary2,
            &RecordingSettings {
                output_dir: Some("recordings".into()),
                include_hud: false,
                max_disk_mb: Some(256),
            },
        )
        .expect("recording save");
        assert_eq!(updated2.control.coexistence.deadband_px, 18);
        assert_eq!(updated2.skydive.history_retention_days, 14);
        assert_eq!(updated2.recording.output_dir.as_deref(), Some("recordings"));
        assert!(!updated2.recording.include_hud);
        assert_eq!(updated2.recording.max_disk_mb, Some(256));
        assert_eq!(fs::read_to_string(&legacy2).expect("legacy2 intact"), legacy_raw);
        let saved2 = fs::read_to_string(&primary2).expect("read config2");
        assert!(saved2.contains("custom_top = \"keep-me\""), "{saved2}");
        assert!(saved2.contains("custom_nested = \"keep-nested\""), "{saved2}");

        // 3. Corrupt legacy deskdive.toml must error and never create a shadowing config.toml.
        let dir3 = tempfile::tempdir().expect("tempdir3");
        let legacy3 = dir3.path().join(crate::config::LEGACY_CONFIG_FILE_NAME);
        let primary3 = dir3.path().join(crate::config::PRIMARY_CONFIG_FILE_NAME);
        fs::write(&legacy3, "version = 1\n[control\nbroken = true\n").expect("seed corrupt");
        assert!(
            save_runtime_settings_patch(
                &primary3,
                &RuntimeSettingsPatch {
                    motion_trail: Some(false),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            save_recording_settings(&primary3, &RecordingSettings::default()).is_err()
        );
        assert!(!primary3.exists(), "corrupt legacy seed must not create config.toml");
    }

    #[test]
    fn resetting_sparse_table_field_to_default_preserves_unknown_keys_and_comments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            concat!(
                "# top comment\n",
                "version = 1\n",
                "\n",
                "[skydive]\n",
                "# nested comment\n",
                "history_retention_days = 14\n",
                "custom_foo = \"unrelated\"\n",
            ),
        )
        .expect("seed config.toml");

        let report = update_app_config(&path, |cfg| {
            cfg.skydive.history_retention_days = 0;
            vec!["skydive.history_retention_days".into()]
        })
        .expect("reset history_retention_days");
        assert!(report.rejected.is_empty());
        assert_eq!(report.config.skydive.history_retention_days, 0);

        let saved = fs::read_to_string(&path).expect("read config.toml");
        assert!(saved.contains("# top comment"), "{saved}");
        assert!(saved.contains("# nested comment"), "{saved}");
        assert!(saved.contains("custom_foo = \"unrelated\""), "{saved}");
        assert!(!saved.contains("history_retention_days = 14"), "{saved}");

        let reloaded = crate::config::load_app_config_lenient(&path).expect("reload");
        assert!(reloaded.invalid_fields.is_empty(), "{:?}", reloaded.invalid_fields);
        assert_eq!(reloaded.config.skydive.history_retention_days, 0);

        // Also preserve a standalone comment when the table has no unknown sibling keys.
        let path2 = dir.path().join("config_comment_only.toml");
        fs::write(
            &path2,
            "version = 1\n[skydive]\n# keep this note\nhistory_retention_days = 14\n",
        )
        .expect("seed comment-only");
        update_app_config(&path2, |cfg| {
            cfg.skydive.history_retention_days = 0;
            vec!["skydive.history_retention_days".into()]
        })
        .expect("reset comment-only");
        let saved2 = fs::read_to_string(&path2).expect("read comment-only");
        assert!(saved2.contains("# keep this note"), "{saved2}");
        let reloaded2 = crate::config::load_app_config_lenient(&path2).expect("reload2");
        assert!(reloaded2.invalid_fields.is_empty(), "{:?}", reloaded2.invalid_fields);
        assert_eq!(reloaded2.config.skydive.history_retention_days, 0);

        // Preserve trailing inline `# keep-after` across all 3 table arrangements.
        for (name, raw) in [
            (
                "inline_before_unknown.toml",
                "version = 1\n[skydive]\nhistory_retention_days = 14 # keep-after\ncustom_foo = \"unrelated\"\n",
            ),
            (
                "inline_at_end.toml",
                "version = 1\n[skydive]\ncustom_foo = \"unrelated\"\nhistory_retention_days = 14 # keep-after\n",
            ),
            (
                "inline_sole_field.toml",
                "version = 1\n[skydive]\nhistory_retention_days = 14 # keep-after\n",
            ),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, raw).expect("seed inline");
            update_app_config(&p, |cfg| {
                cfg.skydive.history_retention_days = 0;
                vec!["skydive.history_retention_days".into()]
            })
            .expect("reset inline");
            let saved = fs::read_to_string(&p).expect("read inline");
            assert!(saved.contains("# keep-after"), "{name}: {saved}");
            assert!(!saved.contains("history_retention_days = 14"), "{name}: {saved}");
            if raw.contains("custom_foo") {
                assert!(saved.contains("custom_foo = \"unrelated\""), "{name}: {saved}");
            }
            let reloaded = crate::config::load_app_config_lenient(&p).expect("reload inline");
            assert!(reloaded.invalid_fields.is_empty(), "{name}: {:?}", reloaded.invalid_fields);
            assert_eq!(reloaded.config.skydive.history_retention_days, 0, "{name}");
        }
    }

    #[test]
    fn removing_named_collection_entries_drops_header_comments_and_extra_fields_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            concat!(
                "# keep global note\n",
                "version = 1\n",
                "\n",
                "[providers.fast] # fast header note\n",
                "kind = \"ollama\"\n",
                "model = \"qwen\"\n",
                "\n",
                "[tools.mcp.servers.docs] # docs header note\n",
                "name = \"Docs\"\n",
                "transport = \"stdio\"\n",
                "command = \"docs-mcp\"\n",
                "enabled = true\n",
                "\n",
                "[targets.devices.phone_r1] # phone note\n",
                "kind = \"android\"\n",
                "label = \"Phone R1\"\n",
                "serial = \"PHONE_R1\"\n",
                "resource_id = \"phone:PHONE_R1\"\n",
                "address = \"adb:PHONE_R1\"\n",
            ),
        )
        .expect("seed named entries");

        let report = update_app_config(&path, |cfg| {
            cfg.providers.remove("fast");
            cfg.tools.mcp.servers.remove("docs");
            cfg.targets.devices.remove("phone_r1");
            vec![
                "providers.fast".into(),
                "tools.mcp.servers.docs".into(),
                "targets.devices.phone_r1".into(),
            ]
        })
        .expect("remove named entries");
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert!(report.invalid_fields.is_empty(), "{:?}", report.invalid_fields);

        let saved = fs::read_to_string(&path).expect("read saved");
        assert!(saved.contains("# keep global note"), "{saved}");
        assert!(!saved.contains("providers.fast"), "{saved}");
        assert!(!saved.contains("tools.mcp.servers.docs"), "{saved}");
        assert!(!saved.contains("targets.devices.phone_r1"), "{saved}");
        assert!(!saved.contains("adb:PHONE_R1"), "{saved}");

        let reloaded = crate::config::load_app_config_lenient(&path).expect("reload");
        assert!(reloaded.invalid_fields.is_empty(), "{:?}", reloaded.invalid_fields);
        assert!(reloaded.config.providers.is_empty());
        assert!(reloaded.config.tools.mcp.servers.is_empty());
        assert!(reloaded.config.targets.devices.is_empty());
    }

    #[test]
    fn deleting_last_valid_mcp_server_preserves_isolated_broken_sibling_verbatim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            concat!(
                "version = 1\n",
                "\n",
                "[tools.mcp.servers.docs]\n",
                "name = \"Docs\"\n",
                "transport = \"stdio\"\n",
                "command = \"docs-mcp\"\n",
                "enabled = true\n",
                "\n",
                "[tools.mcp.servers.spare]\n",
                "# keep spare comment\n",
                "name = \"Spare\"\n",
                "transport = \"stdio\"\n",
                "command = 3\n",
                "args = [\"preserve-me\"]\n",
                "enabled = true\n",
            ),
        )
        .expect("seed mcp servers");

        let before = load_app_config_lenient(&path).expect("load before");
        assert!(before.config.tools.mcp.servers.contains_key("docs"));
        assert!(!before.config.tools.mcp.servers.contains_key("spare"));
        assert!(
            before
                .invalid_fields
                .iter()
                .any(|f| f.path.starts_with("tools.mcp.servers.spare")),
            "{:?}",
            before.invalid_fields
        );

        let report = update_app_config(&path, |cfg| {
            cfg.tools.mcp.servers.remove("docs");
            vec!["tools.mcp.servers.docs".into()]
        })
        .expect("delete only docs");
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert!(
            report
                .invalid_fields
                .iter()
                .any(|f| f.path.starts_with("tools.mcp.servers.spare")),
            "spare error must survive deleting docs: {:?}",
            report.invalid_fields
        );

        let saved = fs::read_to_string(&path).expect("read saved");
        assert!(!saved.contains("tools.mcp.servers.docs"), "{saved}");
        assert!(!saved.contains("docs-mcp"), "{saved}");
        assert!(saved.contains("[tools.mcp.servers.spare]"), "{saved}");
        assert!(saved.contains("# keep spare comment"), "{saved}");
        assert!(saved.contains("command = 3"), "{saved}");
        assert!(saved.contains("args = [\"preserve-me\"]"), "{saved}");

        let reloaded = load_app_config_lenient(&path).expect("reload");
        assert!(reloaded.config.tools.mcp.servers.is_empty());
        assert!(
            reloaded
                .invalid_fields
                .iter()
                .any(|f| f.path.starts_with("tools.mcp.servers.spare")),
            "{:?}",
            reloaded.invalid_fields
        );
    }
}
