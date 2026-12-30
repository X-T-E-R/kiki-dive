//! The form that adds a service, and the one that changes one.

use kiki_dive_runtime::config::ProviderConfig;
use kiki_desktop_core::{
    DesktopApp,
    commands::{self, ConfigChangeReceipt, ModelProbe},
};
use nsh_core::prelude::*;

use super::{
    Chat,
    probe::{Probe, now},
    service::{
        KINDS, Key, Kind, check_address, check_key, effort, endpoint, is_near, kind, kind_name,
        preset, set_effort, shown_name,
    },
    saved,
};
use crate::{
    settings::job::failure,
    ui::{
        ButtonTone, Choice, Icon, button, cell, effort_slider, icon_button, secret_field, select,
        setting_row, settings_group, text_field, toggle,
    },
};

const NO_MODEL: &str = "请选择或填写一个模型名称。";
const NO_KEY: &str = "云端服务需要提供密钥。";

/// The form that is open.
#[derive(Clone, Debug, PartialEq)]
pub enum Form {
    New(&'static Kind),
    /// Of the service with this id.
    Edit(String),
}

/// What is in the form.
#[derive(Clone, Debug, Default, PartialEq)]
struct Draft {
    name: SharedString,
    model: SharedString,
    address: SharedString,
    effort: SharedString,
    vision: bool,
}

impl Draft {
    fn new(kind: &Kind) -> Self {
        Self {
            model: kind.model.into(),
            address: kind.endpoint.into(),
            vision: true,
            ..Self::default()
        }
    }

    fn of(provider: &ProviderConfig) -> Self {
        Self {
            name: provider.display_name.clone().unwrap_or_default().into(),
            model: provider.model.clone().unwrap_or_default().into(),
            address: endpoint(provider).into(),
            effort: effort(provider),
            vision: provider.vision.unwrap_or(true),
        }
    }

    /// Puts what differs from `before` into `provider`, and only that: the rest
    /// may have been changed elsewhere meanwhile.
    fn apply(&self, before: &Self, address: &str, provider: &mut ProviderConfig) {
        if self.name != before.name {
            let name = self.name.trim();
            provider.display_name = (!name.is_empty()).then(|| name.to_owned());
        }
        if self.model != before.model {
            provider.model = Some(self.model.trim().to_owned());
        }
        if self.address != before.address {
            provider.endpoint = Some(address.to_owned());
        }
        if self.effort != before.effort {
            set_effort(provider, &self.effort);
        }
        if self.vision != before.vision {
            provider.vision = Some(self.vision);
        }
    }
}

/// What is wrong with the form, by field.
#[derive(Clone, Debug, Default, PartialEq)]
struct Wrong {
    model: Option<SharedString>,
    key: Option<SharedString>,
    address: Option<SharedString>,
    /// Why saving failed.
    saving: Option<SharedString>,
}

/// The fields both forms have.
#[derive(Clone, Copy)]
struct Fields {
    chat: Chat,
    form: Owner,
    draft: Signal<Draft>,
    wrong: Signal<Wrong>,
    saving: Signal<bool>,
    probe: Probe,
}

impl Fields {
    fn new(chat: Chat, draft: Draft) -> Self {
        Self {
            chat,
            form: Owner::current(),
            draft: signal(draft),
            wrong: signal(Wrong::default()),
            saving: signal(false),
            probe: Probe::new(chat.store),
        }
    }

    /// The address to ask for the models; says what is wrong with it otherwise.
    fn address(&self) -> Option<String> {
        match self.draft.with_untracked(|d| check_address(&d.address)) {
            Ok(address) => Some(address),
            Err(why) => {
                self.wrong.update(|w| w.address = Some(why.into()));
                None
            }
        }
    }

    /// Saves with `command` and closes the form with what it says was done. A form
    /// that is gone by then still has its failure told.
    fn save<F>(self, command: impl FnOnce(DesktopApp) -> F + Send + 'static)
    where
        F: Future<Output = Result<(ConfigChangeReceipt, &'static str), String>> + Send + 'static,
    {
        let Self { chat, form, wrong, saving, .. } = self;
        let store = chat.store;
        saving.set(true);
        let call = store.call(command);
        store.task(async move {
            let done = call.await;
            let shown = form.is_live();
            batch(|| match done {
                Ok((saved, said)) => {
                    store.take_receipt(saved);
                    if shown {
                        chat.said.set(Some(said.into()));
                        chat.form.set(None);
                    }
                }
                Err(message) if shown => {
                    saving.set(false);
                    wrong.update(|w| w.saving = Some(message.into()));
                }
                Err(message) => store.fail(format!("服务没有保存：{message}")),
            });
        });
    }
}

/// What was saved, unless part of it was refused.
fn whole(receipt: ConfigChangeReceipt) -> Result<ConfigChangeReceipt, String> {
    if receipt.rejected.is_empty() {
        return Ok(receipt);
    }
    let refused: Vec<String> = receipt.rejected.iter().map(|f| f.describe()).collect();
    Err(refused.join("；"))
}

/// Adds a service.
pub fn adding(chat: Chat) -> impl IntoElement {
    let store = chat.store;
    let first = chat.form.with_untracked(|f| match f {
        Some(Form::New(kind)) => *kind,
        _ => &KINDS[0],
    });
    let chosen = signal(first);
    let fields = Fields::new(chat, Draft::new(first));
    let Fields { draft, wrong, saving, probe, .. } = fields;
    let key = signal(SharedString::default());
    let key_shown = signal(false);
    let address_shown = signal(false);
    // The same one each time it is tried, so that trying again adds no second.
    let own_id = stored(None::<String>);

    let switch = move |id: &SharedString| {
        let Some(next) = kind(id) else { return };
        let before = chosen.get_untracked();
        probe.forget();
        batch(|| {
            draft.update(|d| {
                if d.model.as_str() == before.model {
                    d.model = next.model.into();
                }
                d.address = next.endpoint.into();
            });
            chosen.set(next);
            own_id.replace(None);
            wrong.set(Wrong::default());
            address_shown.set(false);
        });
    };
    let fetch = move || {
        let Some(address) = fields.address() else {
            address_shown.set(true);
            return;
        };
        let kind = chosen.get_untracked();
        let typed = key.get_untracked();
        let key = match kind.key {
            Key::None => None,
            Key::Optional if typed.trim().is_empty() => None,
            _ => match check_key(&typed) {
                Ok(key) => Some(key),
                Err(why) => {
                    wrong.update(|w| w.key = Some(why.into()));
                    return;
                }
            },
        };
        probe.run(ModelProbe {
            kind: Some(kind.id.to_owned()),
            endpoint: Some(address),
            key,
            ..ModelProbe::default()
        });
    };
    let save = move || {
        if saving.get_untracked() {
            return;
        }
        let kind = chosen.get_untracked();
        let form = draft.get_untracked();
        let address = check_address(&form.address);
        let typed = key.get_untracked();
        let key = if kind.key == Key::None {
            Ok(None)
        } else if !typed.trim().is_empty() {
            check_key(&typed).map(Some)
        } else if kind.key == Key::Needed && !address.as_deref().is_ok_and(is_near) {
            Err(NO_KEY)
        } else {
            Ok(None)
        };
        let no_model = form.model.trim().is_empty();
        batch(|| {
            address_shown.update(|shown| *shown |= address.is_err());
            wrong.set(Wrong {
                model: no_model.then(|| NO_MODEL.into()),
                key: key.as_ref().err().map(|why| SharedString::from(*why)),
                address: address.as_ref().err().map(|why| SharedString::from(*why)),
                saving: None,
            });
        });
        let (Ok(address), Ok(key), false) = (address, key, no_model) else {
            return;
        };
        let mut provider = preset(kind);
        // Nothing is saved of it yet: all of it differs.
        form.apply(&Draft::default(), &address, &mut provider);
        provider.vision = Some(form.vision);
        let id = own_id.with(|id| {
            id.get_or_insert_with(|| format!("{}-{:x}", kind.id, now())).clone()
        });
        fields.save(move |app| async move {
            let saved = commands::save_provider(&app, id, provider, key, true).await?;
            let said = if saved.takes_new_tasks {
                "已保存服务并自动设为新任务默认。"
            } else {
                "已保存服务配置。"
            };
            Ok((whole(saved.receipt)?, said))
        });
    };

    let own_address = computed(move || chosen.get().key == Key::Needed && !address_shown.get());
    let none_yet = store.setting(|c| c.providers.is_empty()).get_untracked();
    settings_group()
        // Links to the primary model land here while there is none.
        .id(if none_yet { "chat-primary-model" } else { "chat-new-service" })
        .title(move || SharedString::from(format!("添加服务 · {}", chosen.get().name)))
        .child(
            setting_row().title("类型").child(
                select()
                    .label("类型")
                    .width(240.0)
                    .options(KINDS.iter().map(|k| Choice::new(k.id, k.card).note(k.note)).collect::<Vec<_>>())
                    .value(move || SharedString::from(chosen.get().id))
                    .disabled(saving)
                    .on_change(switch),
            ),
        )
        .child(name_row(fields, move || SharedString::from(chosen.get().id), save))
        .child(model_row(
            fields,
            move || SharedString::from(chosen.get().model_hint),
            fetch,
            save,
        ))
        .child(when(move || chosen.get().key != Key::None, move || {
            setting_row()
                .title("服务密钥")
                .stacked(true)
                .error(move || wrong.with(|w| w.key.clone()))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            view().flex_1().min_w(px(0.0)).child(
                                text_field()
                                    .label("服务密钥")
                                    .placeholder(move || {
                                        if chosen.get().key == Key::Optional {
                                            "只粘贴密钥本身；服务不需要时留空"
                                        } else {
                                            "只粘贴密钥本身"
                                        }
                                    })
                                    .immediate(true)
                                    .mono(true)
                                    .masked(move || !key_shown.get())
                                    .disabled(saving)
                                    .value(key)
                                    .on_change(move |text: &SharedString| {
                                        key.set(text.clone());
                                        wrong.update(|w| w.key = None);
                                        probe.forget();
                                    })
                                    .on_submit(move |_: &SharedString| save()),
                            ),
                        )
                        .child(
                            icon_button()
                                .icon(move || if key_shown.get() { Icon::EyeOff } else { Icon::Eye })
                                .label(move || {
                                    if key_shown.get() {
                                        "隐藏密钥明文"
                                    } else {
                                        "查看密钥明文"
                                    }
                                })
                                .size(32.0)
                                .on_press(move || key_shown.update(|shown| *shown = !*shown)),
                        ),
                )
        }))
        .child(
            when(own_address, move || {
                cell().flex_row().py(px(6.0)).child(
                    button()
                        .label("修改默认服务地址（URL）")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .on_press(move || address_shown.set(true)),
                )
            })
            .otherwise(move || address_row(fields, save)),
        )
        .child(effort_row(fields))
        .child(vision_row(fields))
        .child(buttons(chat, fields, "保存", save))
}

/// Changes the service `id`.
pub fn editing(chat: Chat, id: String) -> impl IntoElement {
    let store = chat.store;
    let provider = store
        .snapshot
        .with_untracked(|s| s.config.providers.get(&id).cloned())
        .unwrap_or_default();
    let before = stored(Draft::of(&provider));
    let fields = Fields::new(chat, before.with(|d| d.clone()));
    let Fields { draft, wrong, saving, probe, .. } = fields;
    let preset = kind(&provider.kind);
    let takes_key = preset.is_none_or(|k| k.key != Key::None);
    let kind_id = stored(SharedString::from(provider.kind.clone()));
    let id = stored(id);

    let fetch = move || {
        let Some(address) = fields.address() else { return };
        probe.run(ModelProbe {
            provider_id: Some(id.with(|id| id.clone())),
            kind: Some(kind_id.with(|kind| kind.to_string())),
            endpoint: Some(address),
            ..ModelProbe::default()
        });
    };
    let save = move || {
        if saving.get_untracked() {
            return;
        }
        let form = draft.get_untracked();
        let before = before.with(|d| d.clone());
        // An address this page would not accept stays while it is not touched.
        let address = if form.address == before.address {
            Ok(form.address.to_string())
        } else {
            check_address(&form.address)
        };
        let no_model = form.model.trim().is_empty();
        wrong.set(Wrong {
            model: no_model.then(|| NO_MODEL.into()),
            address: address.as_ref().err().map(|why| SharedString::from(*why)),
            ..Wrong::default()
        });
        let (Ok(address), false) = (address, no_model) else {
            return;
        };
        let id = id.with(|id| id.clone());
        fields.save(move |app| async move {
            let mut provider = saved(&app, &id)?;
            form.apply(&before, &address, &mut provider);
            let saved = commands::save_provider(&app, id, provider, None, false).await?;
            Ok((whole(saved.receipt)?, "已更新服务配置。"))
        });
    };

    let title = format!("编辑服务 · {}", kind_name(&provider.kind));
    view()
        .child(cell().pb(px(4.0)).child(super::services::heading(title)))
        .child(name_row(fields, move || kind_id.with(|kind| kind.clone()), save))
        .child(model_row(
            fields,
            move || preset.map_or("输入模型 ID", |k| k.model_hint).into(),
            fetch,
            save,
        ))
        .child(takes_key.then(|| {
            setting_row().title("服务密钥").stacked(true).child(
                secret_field()
                    .label("服务密钥")
                    .target(id.with(|id| format!("provider:{id}")))
                    .placeholder("只粘贴密钥本身")
                    .on_saved(move || probe.forget()),
            )
        }))
        .child(address_row(fields, save))
        .child(effort_row(fields))
        .child(vision_row(fields))
        .child(buttons(chat, fields, "保存修改", save))
}

fn name_row(
    fields: Fields,
    kind: impl Fn() -> SharedString + 'static,
    save: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let Fields { draft, saving, .. } = fields;
    setting_row().title("显示名称").child(
        view().w(px(280.0)).max_w_full().child(
            text_field()
                .label("显示名称")
                .placeholder(move || shown_name(&kind(), "", &draft.with(|d| d.model.clone())))
                .immediate(true)
                .disabled(saving)
                .value(move || draft.with(|d| d.name.clone()))
                .on_change(move |text: &SharedString| draft.update(|d| d.name = text.clone()))
                .on_submit(move |_: &SharedString| save()),
        ),
    )
}

fn model_row(
    fields: Fields,
    hint: impl Fn() -> SharedString + 'static,
    fetch: impl Fn() + Copy + 'static,
    save: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let Fields { draft, wrong, saving, probe, .. } = fields;
    let set = move |model: &SharedString| {
        batch(|| {
            draft.update(|d| d.model = model.clone());
            wrong.update(|w| w.model = None);
        });
    };
    let models = computed(move || probe.models());
    setting_row()
        .title("模型名称")
        .stacked(true)
        .error(move || wrong.with(|w| w.model.clone()).or_else(|| probe.failure()))
        .child(
            view()
                .gap(px(8.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            view().flex_1().min_w(px(0.0)).child(
                                text_field()
                                    .label("模型名称")
                                    .placeholder(hint)
                                    .immediate(true)
                                    .mono(true)
                                    .disabled(saving)
                                    .value(move || draft.with(|d| d.model.clone()))
                                    .on_change(set)
                                    .on_submit(move |_: &SharedString| save()),
                            ),
                        )
                        .child(
                            button()
                                .label(move || if probe.busy.get() { "拉取中…" } else { "拉取模型" })
                                .busy(probe.busy)
                                .disabled(saving)
                                .on_press(fetch),
                        ),
                )
                .child(when(move || models.with(|m| !m.is_empty()), move || {
                    select()
                        .label("服务提供的模型")
                        .placeholder(move || format!("从 {} 个模型中选择", models.with(Vec::len)))
                        .searchable(true)
                        .width(320.0)
                        .options(move || {
                            models.with(|m| {
                                m.iter()
                                    .map(|id| Choice::new(id.clone(), id.clone()))
                                    .collect::<Vec<_>>()
                            })
                        })
                        .value(move || draft.with(|d| d.model.clone()))
                        .on_change(set)
                })),
        )
}

fn address_row(fields: Fields, save: impl Fn() + Copy + 'static) -> impl IntoElement {
    let Fields { draft, wrong, saving, probe, .. } = fields;
    setting_row()
        .title("服务地址")
        .stacked(true)
        .error(move || wrong.with(|w| w.address.clone()))
        .child(
            text_field()
                .label("服务地址")
                .placeholder("https://api.example.com/v1")
                .immediate(true)
                .mono(true)
                .disabled(saving)
                .value(move || draft.with(|d| d.address.clone()))
                .on_change(move |text: &SharedString| {
                    batch(|| {
                        draft.update(|d| d.address = text.clone());
                        wrong.update(|w| w.address = None);
                    });
                    probe.forget();
                })
                .on_submit(move |_: &SharedString| save()),
        )
}

fn effort_row(fields: Fields) -> impl IntoElement {
    let Fields { draft, saving, .. } = fields;
    setting_row().title("思考强度").stacked(true).child(
        effort_slider()
            .label("思考强度")
            .or_default(true)
            .disabled(saving)
            .value(move || draft.with(|d| d.effort.clone()))
            .on_change(move |effort: &SharedString| draft.update(|d| d.effort = effort.clone())),
    )
}

fn vision_row(fields: Fields) -> impl IntoElement {
    let Fields { draft, saving, .. } = fields;
    setting_row().title("支持看图").child(
        toggle()
            .label("支持看图")
            .disabled(saving)
            .on(move || draft.with(|d| d.vision))
            .on_change(move |on: &bool| {
                let on = *on;
                draft.update(|d| d.vision = on);
            }),
    )
}

fn buttons(
    chat: Chat,
    fields: Fields,
    label: &'static str,
    save: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let Fields { wrong, saving, .. } = fields;
    cell()
        .child(failure(move || wrong.with(|w| w.saving.clone())))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || if saving.get() { "保存中…" } else { label })
                        .tone(ButtonTone::Primary)
                        .busy(saving)
                        .on_press(save),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .disabled(saving)
                        .on_press(move || chat.form.set(None)),
                ),
        )
}
