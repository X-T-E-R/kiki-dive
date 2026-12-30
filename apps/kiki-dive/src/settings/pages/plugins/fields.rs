//! The settings a plugin declares, by their type.

use std::sync::Arc;

use kiki_dive_contract::{PluginSettingField, PluginSettingType};
use kiki_desktop_core::plugins::{is_color, slider, value_of};
use nsh_base::{ColorChannel, ColorPickerEvent, color_area, color_picker, color_slider, popover};
use nsh_core::{element::StyleRefinement, prelude::*};
use serde_json::{Value, json};

use crate::{
    store::Store,
    theme,
    ui::{Choice, Icon, icon_button, range, select, setting_row, text_field, toggle},
};

/// A field of one plugin, as it is saved.
#[derive(Clone, Copy)]
struct Place {
    store: Store,
    of: Stored<Of>,
    value: Memo<Value>,
}

#[derive(Clone)]
struct Of {
    plugin: Arc<str>,
    key: Arc<str>,
    row: SharedString,
}

impl Place {
    /// Saves `value`; `None` goes back to the plugin's default.
    fn save(self, value: Option<Value>) {
        let Of { plugin, key, row } = self.of.with(|of| of.clone());
        self.store.set(row, move |c| {
            let saved = c.ui.plugins.plugin_configs.entry(plugin.to_string()).or_default();
            match &value {
                Some(value) => saved.insert(key.to_string(), value.clone()),
                None => saved.remove(&*key),
            };
        });
    }

    fn text(self) -> SharedString {
        self.value.with(|v| v.as_str().unwrap_or_default().to_owned().into())
    }
}

pub fn field_row(store: Store, plugin: String, field: PluginSettingField) -> impl IntoElement {
    let row = SharedString::from(format!("plugin-{plugin}-{}", field.key));
    let saved = {
        let (plugin, key) = (plugin.clone(), field.key.clone());
        store.setting(move |c| {
            c.ui.plugins
                .plugin_configs
                .get(&plugin)
                .and_then(|saved| saved.get(&key))
                .cloned()
        })
    };
    let value = {
        let field = field.clone();
        computed(move || saved.with(|saved| value_of(&field, saved.as_ref())))
    };
    let changed = {
        let default = field.default.clone();
        computed(move || value.with(|v| !same(v, &default)))
    };
    let place = Place {
        store,
        of: stored(Of {
            plugin: plugin.into(),
            key: field.key.as_str().into(),
            row: row.clone(),
        }),
        value,
    };
    let refused = signal(None::<SharedString>);
    let label = SharedString::from(field.label.clone());
    setting_row()
        .id(row)
        .title(label.clone())
        .note(field.description.clone().map(SharedString::from))
        .error(refused)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(when(changed, {
                    let label = label.clone();
                    move || {
                        icon_button()
                            .icon(Icon::RotateCcw)
                            .label(format!("恢复单项默认：{label}"))
                            .on_press(move || {
                                refused.set(None);
                                place.save(None);
                            })
                    }
                }))
                .child(control(place, &field, label, refused)),
        )
}

/// Whether two values are the same setting: a slider saves `2` and `2.0` alike.
fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

fn control(
    place: Place,
    field: &PluginSettingField,
    label: SharedString,
    refused: Signal<Option<SharedString>>,
) -> AnyElement {
    let value = place.value;
    match field.kind {
        PluginSettingType::Boolean => toggle()
            .label(label)
            .on(move || value.with(|v| v == true))
            .on_change(move |on: &bool| place.save(Some(json!(*on))))
            .into_element(),
        PluginSettingType::Slider => {
            let (min, max, step) = slider(field);
            let number = move || value.with(|v| v.as_f64().unwrap_or(min));
            range()
                .label(label)
                .min(min)
                .max(max)
                .step(step)
                .value(number)
                .shown(move || SharedString::from(tidy(number()).to_string()))
                .on_change(move |v: &f64| place.save(Some(tidy(*v))))
                .w(px(260.0))
                .into_element()
        }
        PluginSettingType::Select => {
            let options: Vec<_> = field
                .options
                .iter()
                .map(|option| Choice::new(option.clone(), option_name(&field.key, option)))
                .collect();
            select()
                .label(label)
                .options(options)
                .value(move || place.text())
                .on_change(move |v: &SharedString| place.save(Some(json!(v.as_str()))))
                .into_element()
        }
        PluginSettingType::Text => view()
            .w(px(260.0))
            .child(
                text_field()
                    .label(label)
                    .value(move || place.text())
                    .on_change(move |v: &SharedString| place.save(Some(json!(v.as_str())))),
            )
            .into_element(),
        PluginSettingType::Color => color(place, label, refused).into_element(),
    }
}

/// A slider's value without what floating point left behind, whole if it is.
fn tidy(value: f64) -> Value {
    let value = (value * 1e6).round() / 1e6;
    if value.fract() == 0.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The name of a choice the app itself knows; a plugin's own is its name.
fn option_name(key: &str, option: &str) -> String {
    match (key, option) {
        ("animation", "none") => "无动效",
        ("animation", "fade") => "渐隐",
        ("animation", "zoom") => "缩放",
        ("animation", "float") => "上浮",
        ("animation", "slide") => "滑动",
        _ => option,
    }
    .to_owned()
}

fn color(place: Place, label: SharedString, refused: Signal<Option<SharedString>>) -> impl IntoElement {
    // While a drag lasts, only here.
    let dragged = signal(None::<Hsla>);
    let now = computed(move || {
        dragged
            .get()
            .or_else(|| place.text().parse::<Hsla>().ok())
            .unwrap_or_default()
    });
    let rail = |channel: ColorChannel, name: &'static str| {
        color_slider()
            .channel(channel)
            .accessibility_label(SharedString::from(name))
            .fill_thumb(true)
            .checkerboard_color(theme::LINE_STRONG.light)
            .h(px(20.0))
            .justify_center()
            .track_style(|s| s.h(px(10.0)).rounded_full())
            .thumb_style(thumb)
    };
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            popover()
                .offset(px(6.0))
                .margin(px(8.0))
                .popup_style(|s| {
                    s.w(px(236.0))
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme::LINE_STRONG)
                        .bg(theme::SURFACE)
                        .shadow_lg()
                })
                .trigger(
                    view()
                        .role(AccessibilityRole::Button)
                        .label(format!("选取{label}"))
                        .size(px(28.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(theme::LINE_STRONG)
                        .bg(move || AdaptiveColor::from(now.get()))
                        .focus_visible(|s| s.outline(px(2.0)).outline_offset(px(1.0)).outline_color(theme::CONTROL)),
                )
                .child(
                    color_picker()
                        .value(move || Some(now.get()))
                        .on_change(move |event: &ColorPickerEvent| {
                            if let ColorPickerEvent::Change(color, _) = event {
                                dragged.set(Some(*color));
                            }
                        })
                        .on_change_end(move |event: &ColorPickerEvent| {
                            let ColorPickerEvent::ChangeEnd(_, written) = event else {
                                return;
                            };
                            batch(|| {
                                refused.set(None);
                                place.save(Some(json!(written.as_str())));
                                dragged.set(None);
                            });
                        })
                        .gap(px(10.0))
                        .child(
                            color_area()
                                .accessibility_label(SharedString::from("饱和度与亮度"))
                                .fill_thumb(true)
                                .h(px(130.0))
                                .panel_style(|s| s.rounded(px(7.0)))
                                .thumb_style(thumb),
                        )
                        .child(rail(ColorChannel::Hue, "色相"))
                        .child(rail(ColorChannel::Alpha, "不透明度")),
                ),
        )
        .child(
            view().w(px(112.0)).child(
                text_field()
                    .label(SharedString::from(format!("{label}的颜色值")))
                    .value(move || place.text())
                    .mono(true)
                    .invalid(move || refused.with(Option::is_some))
                    .on_change(move |typed: &SharedString| {
                        let typed = typed.trim().to_ascii_lowercase();
                        if is_color(&typed) {
                            refused.set(None);
                            place.save(Some(json!(typed)));
                        } else {
                            refused.set(Some(format!("「{typed}」不是 #rrggbb 或 #rrggbbaa 颜色。").into()));
                        }
                    }),
            ),
        )
}

fn thumb(s: StyleRefinement) -> StyleRefinement {
    s.size(px(16.0))
        .rounded_full()
        .border_2()
        .border_color(theme::ON_CONTROL.light)
        .shadow_sm()
}
