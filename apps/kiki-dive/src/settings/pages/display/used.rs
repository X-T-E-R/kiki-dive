//! What an engine makes of a saved setting, told on the row that sets it.

use kiki_desktop_core::commands::{Applicability, SettingApplicability, SettingsEngine};
use nsh_core::prelude::*;
use serde_json::Value;

use crate::{store::Store, ui::badge};

#[derive(Clone, Copy)]
pub struct Used(Memo<Option<SettingApplicability>>);

/// What `engine` makes of the setting `key`, a dotted key of the file.
pub fn used(store: Store, key: &'static str, engine: SettingsEngine) -> Used {
    Used(store.applicability_of(key, engine))
}

impl Used {
    fn status(self) -> Applicability {
        self.0
            .with(|a| a.as_ref().map_or(Applicability::Applied, |a| a.status))
    }

    /// The engine does not read it, as things are set now.
    pub fn never(self) -> bool {
        self.status() == Applicability::NotApplicable
    }

    /// The value in use, whether it is the saved one or not.
    pub fn value(self) -> Option<Value> {
        self.0.with(|a| a.as_ref()?.effective.clone())
    }

    pub fn number(self) -> Option<u64> {
        self.value()?.as_u64()
    }

    /// Why it is not used as it is saved.
    pub fn reason(self) -> Option<SharedString> {
        self.0.with(|a| a.as_ref()?.reason.clone().map(Into::into))
    }

    /// 已调整 or 不适用, after `whose`; nothing while it is used as it is saved.
    pub fn badge(self, whose: &'static str) -> View {
        view().child(when(
            move || self.status() != Applicability::Applied,
            move || {
                badge().label(move || {
                    let what = if self.never() { "不适用" } else { "已调整" };
                    format!("{whose}{what}")
                })
            },
        ))
    }
}
