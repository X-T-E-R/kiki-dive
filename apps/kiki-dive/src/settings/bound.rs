//! Rows bound to a saved setting: they show it, follow it and change it.
//!
//! ```ignore
//! toggle_row("appearance-trail", "移动轨迹", setting!(ui.feedback.pointer_trail))
//! ```

use kiki_dive_runtime::config::AppConfig;
use nsh_core::prelude::*;
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    store::{Store, store},
    ui::{
        Choice, NumberFieldElement, SettingRowElement, number_field, range, segmented, select,
        setting_row, text_field, toggle,
    },
};

/// A setting's place in the configuration. Made by [`setting!`](crate::setting).
pub struct Setting<T> {
    pub get: fn(&AppConfig) -> T,
    pub set: fn(&mut AppConfig, T),
}

impl<T> Clone for Setting<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Setting<T> {}

/// The [`Setting`] at a field path of the configuration.
#[macro_export]
macro_rules! setting {
    ($($field:ident).+) => {
        $crate::settings::bound::Setting {
            get: |config| config.$($field).+.clone(),
            set: |config, value| config.$($field).+ = value,
        }
    };
}

/// The name a value is saved under, of a type saved as a string.
pub fn name_of<T: Serialize>(value: &T) -> SharedString {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name.into(),
        _ => SharedString::default(),
    }
}

/// The value saved under `name`.
///
/// # Errors
/// The type has none of that name.
pub fn value_named<T: DeserializeOwned>(name: &str) -> Result<T, String> {
    serde_json::from_value(serde_json::Value::String(name.to_owned()))
        .map_err(|_| format!("不支持的选项「{name}」。"))
}

/// A setting on or off.
pub fn toggle_row(id: &'static str, title: &'static str, at: Setting<bool>) -> SettingRowElement {
    let store = store();
    setting_row().id(id).title(title).child(
        toggle()
            .label(title)
            .on(store.setting(at.get))
            .on_change(move |on: &bool| {
                let on = *on;
                store.set(id, move |c| (at.set)(c, on));
            }),
    )
}

fn choose<T: DeserializeOwned>(
    store: Store,
    id: &'static str,
    at: Setting<T>,
) -> impl Fn(&SharedString) + 'static
where
    T: 'static,
{
    move |name: &SharedString| {
        let name = name.clone();
        store.change(id, move |c| {
            (at.set)(c, value_named(&name)?);
            Ok(())
        });
    }
}

/// A setting of one from a list. `options` are saved names with their labels.
pub fn select_row<T>(
    id: &'static str,
    title: &'static str,
    at: Setting<T>,
    options: &[(&'static str, &'static str)],
) -> SettingRowElement
where
    T: Serialize + DeserializeOwned + 'static,
{
    let store = store();
    setting_row().id(id).title(title).child(
        select()
            .label(title)
            .options(Choice::list(options))
            .value(store.setting(move |c| name_of(&(at.get)(c))))
            .on_change(choose(store, id, at)),
    )
}

/// A setting of one from a few, all in view.
pub fn segmented_row<T>(
    id: &'static str,
    title: &'static str,
    at: Setting<T>,
    options: &[(&'static str, &'static str)],
) -> SettingRowElement
where
    T: Serialize + DeserializeOwned + 'static,
{
    let store = store();
    setting_row().id(id).title(title).child(
        segmented()
            .label(title)
            .options(Choice::list(options))
            .value(store.setting(move |c| name_of(&(at.get)(c))))
            .on_change(choose(store, id, at)),
    )
}

/// A number as the configuration holds it.
pub trait Number: Copy + Send + Sync + 'static {
    fn shown(self) -> f64;
    /// The nearest value of the type.
    fn taken(value: f64) -> Self;
}

macro_rules! numbers {
    ($($int:ty)*; $($float:ty)*) => {
        $(impl Number for $int {
            fn shown(self) -> f64 { self as f64 }
            fn taken(value: f64) -> Self { value.round() as $int }
        })*
        $(impl Number for $float {
            fn shown(self) -> f64 { f64::from(self) }
            fn taken(value: f64) -> Self { value as $float }
        })*
    };
}
numbers!(u8 u16 u32 u64 i32 usize; f32 f64);

/// A number field bound to `at`; `dress` gives it its unit and range.
pub fn number_setting<N: Number>(
    id: &'static str,
    label: &'static str,
    at: Setting<N>,
    dress: impl FnOnce(NumberFieldElement) -> NumberFieldElement,
) -> NumberFieldElement {
    let store = store();
    dress(number_field().label(label))
        .value(store.setting(move |c| (at.get)(c).shown()))
        .on_change(move |value: &f64| {
            let value = N::taken(*value);
            store.set(id, move |c| (at.set)(c, value));
        })
}

/// A setting that is a number; `dress` gives its field a unit and a range.
pub fn number_row<N: Number>(
    id: &'static str,
    title: &'static str,
    at: Setting<N>,
    dress: impl FnOnce(NumberFieldElement) -> NumberFieldElement,
) -> SettingRowElement {
    setting_row()
        .id(id)
        .title(title)
        .child(number_setting(id, title, at, dress))
}

/// The ends and step of a [`range_row`], and how its value reads.
#[derive(Clone, Copy)]
pub struct Scale {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub shown: fn(f64) -> String,
}

/// A setting on a rail.
pub fn range_row<N: Number>(
    id: &'static str,
    title: &'static str,
    at: Setting<N>,
    scale: Scale,
) -> SettingRowElement {
    let store = store();
    let value = store.setting(move |c| (at.get)(c).shown());
    setting_row().id(id).title(title).child(
        range()
            .label(title)
            .min(scale.min)
            .max(scale.max)
            .step(scale.step)
            .value(value)
            .shown(move || (scale.shown)(value.get()))
            .on_change(move |value: &f64| {
                let value = N::taken(*value);
                store.set(id, move |c| (at.set)(c, value));
            })
            .w(px(260.0)),
    )
}

/// A setting that is text, saved once typing rests.
pub fn text_row(
    id: &'static str,
    title: &'static str,
    at: Setting<String>,
    placeholder: &'static str,
) -> SettingRowElement {
    let store = store();
    setting_row().id(id).title(title).stacked(true).child(
        text_field()
            .label(title)
            .placeholder(SharedString::from(placeholder))
            .value(store.setting(move |c| SharedString::from((at.get)(c))))
            .on_change(move |value: &SharedString| {
                let value = value.to_string();
                store.set(id, move |c| (at.set)(c, value.clone()));
            }),
    )
}
