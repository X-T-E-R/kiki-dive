//! What becomes of a saved setting in each engine, on the setting's row.

use kiki_desktop_core::commands::{Applicability, SettingsEngine};
use nsh_core::prelude::*;

use crate::{
    store::Store,
    ui::{Tone, badge},
};

const ENGINES: [(SettingsEngine, &str); 2] =
    [(SettingsEngine::Chat, "通用对话"), (SettingsEngine::Skydive, "SkyDive")];

/// An engine that does not use the setting as it is saved.
#[derive(Clone, PartialEq)]
struct Exception {
    engine: &'static str,
    status: Applicability,
    reason: Option<String>,
}

fn all(store: Store, key: &'static str) -> Memo<Vec<Exception>> {
    let engines = ENGINES.map(|(engine, name)| (store.applicability_of(key, engine), name));
    computed(move || {
        engines
            .iter()
            .filter_map(|(found, name)| {
                let found = found.get().filter(|f| f.status != Applicability::Applied)?;
                Some(Exception {
                    engine: name,
                    status: found.status,
                    reason: found.reason,
                })
            })
            .collect()
    })
}

/// The engines that change the setting `key`, a dotted key of the file, or never
/// read it. For after the row's title.
pub fn exceptions(store: Store, key: &'static str) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .gap(px(4.0))
        .child(each(
            all(store, key),
            |e: &Exception| e.engine,
            |exception, _| {
                badge()
                    .label(move || {
                        exception.with(|e| {
                            let what = match e.status {
                                Applicability::Adjusted => "已调整",
                                _ => "不适用",
                            };
                            format!("{} {what}", e.engine)
                        })
                    })
                    .tone(move || {
                        exception.with(|e| match e.status {
                            Applicability::Adjusted => Tone::Warn,
                            _ => Tone::Neutral,
                        })
                    })
            },
        ))
}

/// Why, a line for each of them.
pub fn reasons(store: Store, key: &'static str) -> Memo<Option<SharedString>> {
    let all = all(store, key);
    computed(move || {
        let reasons = all.with(|all| all.iter().filter_map(|e| e.reason.clone()).collect::<Vec<_>>());
        (!reasons.is_empty()).then(|| reasons.join("\n").into())
    })
}
