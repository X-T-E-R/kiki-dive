//! 已配置的服务: each service with its key, whether it answers, and its removal.

use kiki_desktop_core::commands::{
    self, KeyRemoval, ProviderConnection, ProviderKey, ProviderRemoval, ProviderRole, ProviderSummary,
    ProviderUse,
};
use nsh_core::prelude::*;

use super::{
    Chat, GONE, Removal,
    form::{self, Form},
    service::{self, Key, effort, kind, set_effort},
};
use crate::{
    settings::job::failure,
    theme,
    ui::{
        ButtonTone, Tone, badge, button, cell, checkbox, effort_slider, notice, secret_field, settings_group,
    },
};

pub fn services(chat: Chat) -> impl IntoElement {
    settings_group()
        .id("chat-services")
        .title("已配置的服务")
        .child(each(
            chat.store.providers,
            |s: &ProviderSummary| s.id.clone(),
            move |service, _| row(chat, service),
        ))
}

fn row(chat: Chat, service: ReadSignal<ProviderSummary>) -> impl IntoElement {
    let id = stored(service.with_untracked(|s| s.id.clone()));
    let editing = computed(move || {
        chat.form
            .with(|f| matches!(f, Some(Form::Edit(of)) if id.with(|id| id == of)))
    });
    view().child(
        when(editing, move || form::editing(chat, id.with(|id| id.clone())))
            .otherwise(move || summary(chat, service, id)),
    )
}

/// Whether the service can be used, in a word.
fn state(service: &ProviderSummary) -> (&'static str, Tone) {
    match (&service.connection, &service.key) {
        (ProviderConnection::Checking, _) => ("测试中…", Tone::Neutral),
        (_, ProviderKey::Missing) => ("缺少密钥", Tone::Warn),
        (ProviderConnection::KeyRejected { .. }, _) => ("密钥被拒", Tone::Danger),
        (ProviderConnection::Failed { .. }, _) => ("连接失败", Tone::Danger),
        _ if service.problem.is_some() => ("不能使用", Tone::Danger),
        (ProviderConnection::Connected { .. }, _) => ("已连通", Tone::Ok),
        (ProviderConnection::Untested, _) => ("未测试", Tone::Neutral),
    }
}

/// What a service is used for, each with the model asked for there.
fn uses(uses: &[ProviderUse]) -> String {
    let uses: Vec<String> = uses
        .iter()
        .map(|u| match &u.model {
            Some(model) => format!("{}（{model}）", u.role.label()),
            None => u.role.label().to_owned(),
        })
        .collect();
    uses.join("、")
}

fn summary(chat: Chat, service: ReadSignal<ProviderSummary>, id: Stored<String>) -> impl IntoElement {
    let store = chat.store;
    // A service without a name is called by its kind and model.
    let own_name = store.setting(move |c| id.with(|id| service::service(c, id)).map(|s| s.name));
    let name = computed(move || {
        own_name
            .get()
            .unwrap_or_else(|| service.with(|s| s.name.clone().into()))
    });
    let takes_key =
        computed(move || service.with(|s| kind(&s.kind).is_none_or(|k| k.key != Key::None)));
    let small = |line: Text| line.text_size(px(12.0)).line_height(px(17.0));
    cell()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(heading(name))
                .child(
                    badge()
                        .label(move || service.with(|s| state(s).0))
                        .tone(move || service.with(|s| state(s).1)),
                ),
        )
        .child(
            small(text(move || {
                service.with(|s| {
                    [&s.model, &s.endpoint]
                        .into_iter()
                        .flatten()
                        .map(String::as_str)
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
            }))
            .text_color(theme::INK_SECONDARY)
            .selectable(true),
        )
        .child(when(
            move || service.with(|s| !s.used_by.is_empty()),
            move || {
                small(text(move || service.with(|s| format!("用于：{}", uses(&s.used_by)))))
                    .text_color(theme::INK_SECONDARY)
            },
        ))
        .child(failure(move || service.with(|s| s.problem.clone().map(SharedString::from))))
        .child(when(
            move || {
                service.with(|s| {
                    matches!(s.connection, ProviderConnection::Connected { .. }) && !s.models.is_empty()
                })
            },
            move || {
                small(text(move || {
                    service.with(|s| format!("服务提供 {} 个模型。", s.models.len()))
                }))
                .text_color(theme::INK_SECONDARY)
            },
        ))
        .child(when(takes_key, move || {
            secret_field()
                .label(move || format!("{} 的密钥", name.get()))
                .placeholder(move || {
                    service.with(|s| match &s.key {
                        ProviderKey::Environment { masked } => {
                            format!("正在用系统环境变量里的密钥（{masked}）")
                        }
                        ProviderKey::NotNeeded => "这个服务不需要密钥，可以留空".to_owned(),
                        ProviderKey::Saved { .. } | ProviderKey::Missing => "还没有密钥".to_owned(),
                    })
                })
                .target(id.with(|id| format!("provider:{id}")))
        }))
        .child(
            view()
                .gap(px(4.0))
                .child(
                    text("思考强度")
                        .text_size(px(12.0))
                        .text_color(theme::INK_SECONDARY),
                )
                .child(
                    effort_slider()
                        .label(move || format!("{} 的思考强度", name.get()))
                        .or_default(true)
                        .value(store.setting(move |c| {
                            id.with(|id| c.providers.get(id).map(effort).unwrap_or_default())
                        }))
                        .on_change(move |effort: &SharedString| {
                            let effort = effort.clone();
                            let id = id.with(|id| id.clone());
                            store.change("", move |c| {
                                let provider = c.providers.get_mut(&id).ok_or(GONE)?;
                                set_effort(provider, &effort);
                                Ok(())
                            });
                        }),
                ),
        )
        .child(actions(chat, service, id, name))
}

/// The buttons of a service. Removing it is asked for twice, saying what it is
/// used for.
fn actions(
    chat: Chat,
    service: ReadSignal<ProviderSummary>,
    id: Stored<String>,
    name: Memo<SharedString>,
) -> impl IntoElement {
    let store = chat.store;
    let asked = computed(move || {
        chat.removal
            .with(|r| r.as_ref().filter(|r| id.with(|id| *id == r.id)).map(|r| r.uses.clone()))
    });
    let label = move |what: &'static str| move || format!("{what} {}", name.get());
    view().child(
        when(move || asked.with(Option::is_some), move || {
            confirmation(chat, service, asked)
        })
        .otherwise(move || {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .label("测试连接")
                        .small(true)
                        .busy(move || service.with(|s| s.connection == ProviderConnection::Checking))
                        .on_press(move || {
                            let id = id.with(|id| id.clone());
                            store.run_saved(move |app| async move { commands::check_provider(&app, id).await });
                        })
                        .accessibility_label(label("测试连接")),
                )
                .child(
                    button()
                        .label("编辑")
                        .small(true)
                        .disabled(move || chat.form.with(Option::is_some))
                        .on_press(move || {
                            chat.said.set(None);
                            chat.form.set(Some(Form::Edit(id.with(|id| id.clone()))));
                        })
                        .accessibility_label(label("编辑")),
                )
                .child(
                    button()
                        .label("删除")
                        .small(true)
                        .tone(ButtonTone::Quiet)
                        .disabled(chat.removing)
                        .on_press(move || {
                            chat.said.set(None);
                            chat.removal.set(Some(Removal {
                                id: id.with(|id| id.clone()),
                                uses: service.with_untracked(|s| s.used_by.clone()),
                                with_key: true,
                            }));
                        })
                        .accessibility_label(label("删除")),
                )
        }),
    )
}

/// What takes the place of a removed service.
fn aftermath(uses: &[ProviderUse]) -> String {
    let brain = uses.iter().any(|u| u.role == ProviderRole::Brain);
    let other = uses
        .iter()
        .any(|u| !matches!(u.role, ProviderRole::Brain | ProviderRole::BrainFallback));
    let mut lines = Vec::new();
    if brain {
        lines.push("删除后，通用对话改用备用顺序里的第一个；没有备用时要重新选首选模型。");
    }
    if other {
        lines.push(if brain { "其余用途恢复默认。" } else { "删除后，这些用途恢复默认。" });
    }
    lines.concat()
}

fn confirmation(
    chat: Chat,
    service: ReadSignal<ProviderSummary>,
    asked: Memo<Option<Vec<ProviderUse>>>,
) -> impl IntoElement {
    let used = computed(move || asked.get().unwrap_or_default());
    let in_use = computed(move || used.with(|u| !u.is_empty()));
    let has_key = computed(move || service.with(|s| matches!(s.key, ProviderKey::Saved { .. })));
    view()
        .gap(px(10.0))
        .child(when(in_use, move || {
            notice()
                .tone(Tone::Warn)
                .title(move || used.with(|u| format!("还在用于：{}", uses(u))))
                .note(move || {
                    Some(used.with(|u| aftermath(u)))
                        .filter(|text| !text.is_empty())
                        .map(SharedString::from)
                })
        }))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || match (chat.removing.get(), in_use.get()) {
                            (true, _) => "正在删除…",
                            (_, true) => "仍要删除",
                            (_, false) => "确认删除",
                        })
                        .tone(ButtonTone::Danger)
                        .small(true)
                        .busy(chat.removing)
                        .on_press(move || chat.remove()),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .disabled(chat.removing)
                        .on_press(move || chat.removal.set(None)),
                )
                .child(
                    when(has_key, move || {
                        checkbox()
                            .label("同时删除密钥")
                            .on(move || chat.removal.with(|r| r.as_ref().is_some_and(|r| r.with_key)))
                            .disabled(chat.removing)
                            .on_change(move |on: &bool| {
                                let on = *on;
                                chat.removal.update(|r| {
                                    if let Some(removal) = r {
                                        removal.with_key = on;
                                    }
                                });
                            })
                    })
                    .otherwise(|| {
                        text("服务配置会删除。")
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY)
                    }),
                ),
        )
}

/// What was done, with what became of the key.
fn removed(key: &KeyRemoval) -> &'static str {
    match key {
        KeyRemoval::Removed => "已移除该服务配置和密钥。",
        KeyRemoval::Kept => "已移除该服务配置，密钥留在本机。",
        KeyRemoval::InUse => "已移除该服务配置；密钥别处也在用，没有删除。",
        KeyRemoval::Absent | KeyRemoval::Failed { .. } => "已移除该服务配置。",
    }
}

impl Chat {
    /// Removes the service the user was asked about, whatever is shown by the time
    /// it is done.
    fn remove(self) {
        let Self { store, removal, removing, said, page, .. } = self;
        let Some(Removal { id, uses: agreed, with_key }) = removal.get_untracked() else { return };
        if removing.get_untracked() {
            return;
        }
        removing.set(true);
        let call = store.call(move |app| async move {
            match commands::remove_provider(&app, id.clone(), false, with_key).await? {
                // Only what the user was told of may end.
                ProviderRemoval::InUse(uses) if uses == agreed => {
                    commands::remove_provider(&app, id, true, with_key).await
                }
                other => Ok(other),
            }
        });
        store.task(async move {
            let done = call.await;
            let shown = page.is_live();
            batch(|| {
                if shown {
                    removing.set(false);
                }
                match done {
                    Ok(ProviderRemoval::InUse(uses)) if shown => removal.update(|r| {
                        if let Some(removal) = r {
                            removal.uses = uses;
                        }
                    }),
                    Ok(ProviderRemoval::InUse(_)) => store.fail("服务没有移除：它又有了别的用处。"),
                    Ok(ProviderRemoval::Removed { receipt, key }) => {
                        if shown {
                            removal.set(None);
                            said.set(Some(removed(&key).into()));
                        }
                        store.take_receipt(receipt);
                        if let KeyRemoval::Failed { message } = key {
                            store.fail(format!("服务已移除，但它的密钥还留在本机：{message}"));
                        }
                    }
                    Err(message) => store.fail(message),
                }
            });
        });
    }
}

/// A service's name over what is about it.
pub fn heading(name: impl IntoReactive<SharedString>) -> impl IntoElement {
    text(name)
        .text_size(px(13.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
}
