use std::time::Duration;

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::{Icon, button, field::text_field, icon_button};
use crate::{store::store, theme};

/// How long 已复制 shows.
const COPIED: Duration = Duration::from_millis(1_800);

#[derive(Clone, PartialEq, Props)]
pub struct SecretFieldProps {
    /// Whose key it is: `skydive_relay`, `provider:<id>`, `mcp:<id>`, `tts:<id>`.
    pub target: Prop<SharedString>,
    /// What it is for, read out.
    #[prop(default = SharedString::from("密钥"))]
    pub label: Prop<SharedString>,
    /// Shown while there is no key yet.
    #[prop(default = SharedString::from("输入密钥"))]
    pub placeholder: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
}

#[derive(Event)]
pub enum SecretFieldEvent {
    /// The key was saved or removed. Not told once the field is gone: what has to
    /// follow in any case is the backend's to do.
    Saved,
}

/// The user's own key: typed or pasted, saved when the field is left, shown in
/// the clear and copied on demand.
#[component]
pub fn SecretField(props: SecretFieldProps, cx: Scope<SecretFieldEvent>) -> impl IntoElement {
    let store = store();
    let saved = resource(
        move || Some(props.target.get()).filter(|t| !t.is_empty()),
        move |target: SharedString, _| {
            store.call(move |app| async move { commands::reveal_secret(&app, target.to_string()).await })
        },
    );
    let visible = signal(false);
    let copied = signal(false);
    let copied_stored = signal(false);
    let saving = signal(false);
    let error = signal(None::<SharedString>);
    let here = Owner::current();
    let key = move || -> SharedString {
        saved
            .get()
            .and_then(|s| s.value)
            .unwrap_or_default()
            .into()
    };
    let stored_key = move || -> Option<SharedString> {
        saved
            .get()
            .and_then(|s| s.stored_value)
            .filter(|v| !v.is_empty())
            .map(SharedString::from)
    };
    let source = computed(move || saved.get().map(|s| s.source).unwrap_or_default());

    let save = move |text: SharedString| {
        error.set(None);
        let target = props.target.get_untracked().to_string();
        let text = text.trim().to_owned();
        saving.set(true);
        let call = store.call(move |app| async move {
            if text.is_empty() {
                commands::remove_secret(&app, target).await.map(|()| None)
            } else {
                commands::save_secret(&app, target, text).await.map(|saved| saved.change)
            }
        });
        store.task(async move {
            let done = call.await;
            let shown = here.is_live();
            if shown {
                saving.set(false);
            }
            match done {
                Ok(change) => {
                    match change {
                        Some(receipt) => store.take_receipt(receipt),
                        None => store.refresh(),
                    }
                    if shown {
                        saved.refetch();
                        cx.emit(SecretFieldEvent::Saved);
                    }
                }
                Err(message) if shown => error.set(Some(message.into())),
                Err(message) => store.fail(message),
            }
        });
    };
    let copy = move || {
        error.set(None);
        let text = key();
        if text.is_empty() {
            error.set(Some("当前没有可复制的密钥。".into()));
            return;
        }
        spawn(async move {
            if set_clipboard_text(text.to_string()).await != ClipboardWrite::Failed {
                copied.set(true);
                timer(COPIED).await;
                copied.set(false);
            } else {
                error.set(Some("写入剪贴板失败，请手动查看并复制。".into()));
            }
        });
    };
    let copy_stored = move || {
        error.set(None);
        let Some(text) = stored_key() else {
            error.set(Some("当前没有本地已存密钥可复制。".into()));
            return;
        };
        spawn(async move {
            if set_clipboard_text(text.to_string()).await != ClipboardWrite::Failed {
                copied_stored.set(true);
                timer(COPIED).await;
                copied_stored.set(false);
            } else {
                error.set(Some("写入剪贴板失败，请手动查看并复制。".into()));
            }
        });
    };

    view()
        .w_full()
        .gap(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    view().flex_1().min_w(px(0.0)).child(
                        text_field()
                            .value(key)
                            .label(props.label)
                            .placeholder(props.placeholder)
                            .masked(move || !visible.get())
                            .mono(true)
                            .disabled(move || props.disabled.get() || saving.get())
                            .on_change(move |text: &SharedString| save(text.clone())),
                    ),
                )
                .child(
                    icon_button()
                        .icon(move || if visible.get() { Icon::EyeOff } else { Icon::Eye })
                        .label(move || {
                            if visible.get() {
                                "隐藏密钥明文"
                            } else {
                                "查看密钥明文"
                            }
                        })
                        .size(32.0)
                        .on_press(move || visible.update(|v| *v = !*v)),
                )
                .child(
                    button()
                        .icon(move || Some(if copied.get() { Icon::Check } else { Icon::Copy }))
                        .label(move || if copied.get() { "已复制" } else { "复制" })
                        .small(true)
                        .disabled(move || key().is_empty())
                        .on_press(copy),
                )
                .child(when(
                    move || source.with(|s| s == "stored") || stored_key().is_some(),
                    move || {
                        icon_button()
                            .icon(Icon::Trash2)
                            .label("清除已存密钥")
                            .size(32.0)
                            .danger(true)
                            .on_press(move || save(SharedString::default()))
                    },
                )),
        )
        .child(when(
            move || source.with(|s| s == "system_env"),
            move || {
                view()
                    .gap(px(4.0))
                    .child(
                        text("来自系统环境变量，它优先于保存在这里的密钥。")
                            .text_size(px(11.5))
                            .text_color(theme::INK_SECONDARY),
                    )
                    .child(when(
                        move || stored_key().is_some(),
                        move || {
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    text(move || {
                                        let val = stored_key().unwrap_or_default();
                                        if visible.get() {
                                            SharedString::from(format!("本地已存：{val}"))
                                        } else {
                                            SharedString::from("本地已存：••••••••（点上方眼睛查看明文）")
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .text_color(theme::INK_SECONDARY),
                                )
                                .child(
                                    button()
                                        .icon(move || {
                                            Some(if copied_stored.get() {
                                                Icon::Check
                                            } else {
                                                Icon::Copy
                                            })
                                        })
                                        .label(move || {
                                            if copied_stored.get() {
                                                "已复制本地"
                                            } else {
                                                "复制本地已存"
                                            }
                                        })
                                        .small(true)
                                        .on_press(copy_stored),
                                )
                        },
                    ))
            },
        ))
        .child(when(
            move || error.with(Option::is_some) || saved.error().is_some(),
            move || {
                text(move || {
                    error
                        .get()
                        .or_else(|| saved.error().map(SharedString::from))
                        .unwrap_or_default()
                })
                .role(AccessibilityRole::Alert)
                .text_size(px(11.5))
                .text_color(theme::DANGER)
            },
        ))
}
