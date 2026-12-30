//! Settings the user changed that could not be written, kept until they can be.

use std::sync::PoisonError;

use kiki_dive_runtime::config::AppConfig;
use serde_json::{Map, Value};

use super::DesktopAppState;

/// In the order they were made. Each names one entry by its keys; no value
/// means the entry was removed.
#[derive(Clone, Debug, Default)]
pub(super) struct UnsavedChanges(Vec<(Vec<String>, Option<Value>)>);

impl UnsavedChanges {
    /// What turned `before` into `after`.
    pub(super) fn between(before: &AppConfig, after: &AppConfig) -> Self {
        let (Ok(Value::Object(before)), Ok(Value::Object(after))) =
            (serde_json::to_value(before), serde_json::to_value(after))
        else {
            tracing::warn!("a change of the settings cannot be told: they do not serialize");
            return Self::default();
        };
        let mut changes = Vec::new();
        differences(&before, &after, &mut Vec::new(), &mut changes);
        // The first save adds it, nobody chose it.
        changes.retain(|(at, _)| at != &["version"]);
        Self(changes)
    }

    /// Adds what turned `before` into `after`.
    pub(super) fn remember(&mut self, before: &AppConfig, after: &AppConfig) {
        let Self(changes) = Self::between(before, after);
        self.0
            .retain(|(at, _)| !changes.iter().any(|(new, _)| at.starts_with(new)));
        self.0.extend(changes);
    }

    /// Drops what is in `saved`, keeping what came after it was read.
    pub(super) fn forget(&mut self, saved: &Self) {
        self.0.retain(|change| !saved.0.contains(change));
    }

    /// `config` with the changes made to it.
    ///
    /// # Errors
    /// They do not fit it any more.
    pub(super) fn made_to(&self, config: &AppConfig) -> Result<AppConfig, String> {
        let mut whole = serde_json::to_value(config).map_err(|err| err.to_string())?;
        for (at, value) in &self.0 {
            let Some((last, parents)) = at.split_last() else {
                continue;
            };
            let mut table = &mut whole;
            for key in parents {
                table = table
                    .as_object_mut()
                    .ok_or_else(|| format!("{} 已经变了", at.join(".")))?
                    .entry(key)
                    .or_insert_with(|| Value::Object(Map::new()));
            }
            let table = table
                .as_object_mut()
                .ok_or_else(|| format!("{} 已经变了", at.join(".")))?;
            match value {
                Some(value) => table.insert(last.clone(), value.clone()),
                None => table.remove(last),
            };
        }
        serde_json::from_value(whole).map_err(|err| format!("没保存的修改已经不适用：{err}"))
    }

    pub(super) fn names(&self) -> Vec<String> {
        self.0.iter().map(|(at, _)| at.join(".")).collect()
    }
}

fn differences(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    at: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Option<Value>)>,
) {
    for (key, value) in after {
        at.push(key.clone());
        match (before.get(key), value) {
            (Some(Value::Object(before)), Value::Object(after)) => differences(before, after, at, out),
            (Some(before), after) if before == after => {}
            _ => out.push((at.clone(), Some(value.clone()))),
        }
        at.pop();
    }
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        at.push(key.clone());
        out.push((at.clone(), None));
        at.pop();
    }
}

impl DesktopAppState {
    pub(super) fn with_unsaved<T>(&self, f: impl FnOnce(&mut UnsavedChanges) -> T) -> T {
        f(&mut self.unsaved.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::config::{ProviderConfig, UiTheme};

    use super::*;

    #[test]
    fn kept_changes_leave_everything_else_as_it_is_now() {
        let mut saved = AppConfig::default();
        let old = ProviderConfig {
            kind: "deepseek".to_owned(),
            ..ProviderConfig::default()
        };
        saved.providers.insert("old".to_owned(), old);
        let mut wanted = saved.clone();
        wanted.ui.theme = UiTheme::Light;
        wanted.providers.clear();
        let mut kept = UnsavedChanges::default();
        kept.remember(&saved, &wanted);
        let mut later = wanted.clone();
        later.ui.theme = UiTheme::Dark;
        kept.remember(&wanted, &later);
        assert_eq!(kept.names(), ["providers.old", "ui.theme"]);

        // Somebody else changed the file in the meantime.
        saved.local_only = true;
        let merged = kept.made_to(&saved).expect("fits");

        assert!(merged.local_only);
        assert_eq!(merged.ui.theme, UiTheme::Dark);
        assert!(merged.providers.is_empty());
    }
}
