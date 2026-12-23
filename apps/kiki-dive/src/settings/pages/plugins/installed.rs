//! One installed plugin.

use kiki_desktop_core::{
    commands,
    plugins::{InstalledPlugin, PluginProblem},
};
use nsh_core::prelude::*;

use super::{Inventory, fields::field_row};
use crate::{
    settings::job::{Job, failure},
    store::Store,
    theme,
    ui::{ButtonTone, Icon, Tone, badge, button, cell, icon_button, notice, setting_row, toggle},
};

/// The built-in hints by the names the settings give them.
fn hint_name(key: &str) -> &str {
    match key {
        "keystrokes" => "按键提示",
        "text_input" => "文本输入提示",
        other => other,
    }
}

pub fn plugin(store: Store, plugin: ReadSignal<InstalledPlugin>, inventory: Inventory) -> impl IntoElement {
    let (id, name) = plugin.with_untracked(|p| (p.id.clone(), p.name.clone()));
    let row = SharedString::from(format!("plugin-{id}"));
    let runs = computed(move || plugin.with(|p| p.problem.is_none()));
    let enabled = {
        let id = id.clone();
        let asked = store.setting(move |c| c.ui.plugins.enabled_plugins.contains(&id));
        computed(move || asked.get() && runs.get())
    };
    let status = computed(move || {
        plugin.with(|p| match &p.problem {
            Some(PluginProblem::Unsupported { .. }) => ("此版本不支持", Tone::Warn),
            Some(PluginProblem::Broken(_)) => ("未能加载", Tone::Danger),
            None if enabled.get() => ("已启用", Tone::Ok),
            None => ("已停用", Tone::Neutral),
        })
    });
    let version = computed(move || plugin.with(|p| p.version.clone().map(SharedString::from)));
    let configurable = computed(move || runs.get() && plugin.with(|p| !p.fields.is_empty()));
    let open = signal(false);
    let asked = signal(false);
    let removal = Job::new(store, "卸载插件时出错");

    let toggled = {
        let (row, id) = (row.clone(), id.clone());
        move |on: &bool| {
            let (on, id) = (*on, id.clone());
            store.set(row.clone(), move |c| {
                let enabled = &mut c.ui.plugins.enabled_plugins;
                enabled.retain(|other| *other != id);
                if on {
                    enabled.push(id.clone());
                }
            });
        }
    };
    let question = SharedString::from(format!("卸载将删除插件「{name}」的文件及其已保存偏好。"));
    view()
        .child(
            setting_row()
                .id(row)
                .title(move || SharedString::from(plugin.with(|p| p.name.clone())))
                .note(move || plugin.with(|p| p.description.clone().map(SharedString::from)))
                .badge(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(when(
                            move || version.with(Option::is_some),
                            move || {
                                text(move || version.get().unwrap_or_default())
                                    .text_size(px(12.0))
                                    .text_color(theme::INK_FAINT)
                            },
                        ))
                        .child(badge().label(move || status.get().0).tone(move || status.get().1)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(when(configurable, move || {
                            button()
                                .label(move || if open.get() { "收起设置" } else { "插件设置" })
                                .icon(Icon::SlidersHorizontal)
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .on_press(move || open.update(|o| *o = !*o))
                        }))
                        .child(
                            toggle()
                                .label(format!("启用「{name}」"))
                                .on(enabled)
                                .disabled(move || !runs.get() || removal.busy.get())
                                .on_change(toggled),
                        )
                        .child(
                            icon_button()
                                .icon(Icon::Trash2)
                                .label(format!("卸载「{name}」"))
                                .danger(true)
                                .disabled(asked)
                                .on_press(move || asked.set(true)),
                        ),
                ),
        )
        .child(when(
            move || enabled.get() && plugin.with(|p| !p.replaces.is_empty()),
            move || {
                view().px(px(16.0)).pb(px(11.0)).child(
                    text(move || {
                        let names = plugin.with(|p| {
                            p.replaces
                                .iter()
                                .map(|key| hint_name(key))
                                .collect::<Vec<_>>()
                                .join("、")
                        });
                        SharedString::from(format!("已接管内置提示：{names}"))
                    })
                    .text_size(px(12.0))
                    .text_color(theme::INK_SECONDARY),
                )
            },
        ))
        .child(when(
            move || !runs.get(),
            move || {
                let problem = move || plugin.with(|p| p.problem.clone());
                view().px(px(16.0)).pb(px(12.0)).child(
                    notice()
                        .tone(move || match problem() {
                            Some(PluginProblem::Broken(_)) => Tone::Danger,
                            _ => Tone::Warn,
                        })
                        .title(move || match problem() {
                            Some(PluginProblem::Unsupported { what, .. }) => SharedString::from(what),
                            Some(PluginProblem::Broken(why)) => why.into(),
                            None => SharedString::default(),
                        })
                        .note(move || match problem() {
                            Some(PluginProblem::Unsupported { why, .. }) => Some(why.into()),
                            _ => None,
                        }),
                )
            },
        ))
        .child(when(asked, move || {
            let id = id.clone();
            let remove = move || {
                let id = id.clone();
                removal.run(
                    move |app| async move { commands::uninstall_plugin(&app, &id).await },
                    move |receipt| {
                        store.take_receipt(receipt);
                        Ok(())
                    },
                    // The files went after the settings did.
                    move |()| inventory.refetch(),
                );
            };
            cell()
                .child(
                    text(question.clone())
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .text_color(theme::INK),
                )
                .child(failure(removal.error))
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            button()
                                .label("删除插件")
                                .tone(ButtonTone::Danger)
                                .small(true)
                                .busy(removal.busy)
                                .on_press(remove),
                        )
                        .child(
                            button()
                                .label("取消")
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .disabled(removal.busy)
                                .on_press(move || {
                                    removal.error.set(None);
                                    asked.set(false);
                                }),
                        ),
                )
        }))
        .child(when(
            move || open.get() && configurable.get(),
            move || {
                view().bg(theme::SURFACE_SUBTLE).child(each(
                    move || plugin.with(|p| p.fields.clone()),
                    // A field changed by an update is another field.
                    |field| serde_json::to_string(field).unwrap_or_default(),
                    move |field, _| {
                        let id = plugin.with_untracked(|p| p.id.clone());
                        field_row(store, id, field.get_untracked())
                    },
                ))
            },
        ))
}
