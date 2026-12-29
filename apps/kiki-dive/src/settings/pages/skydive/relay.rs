//! A relay: its address and key, tried together before they are saved.

use std::time::Duration;

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::{
    access::Access,
    address::{relay_address, relay_key},
    failure, line,
};
use crate::{
    settings::bound::name_of,
    store::Problem,
    theme,
    ui::{ButtonTone, Icon, button, cell, icon_button, text_field},
};

const SECRET: &str = "skydive_relay";
/// How long 已复制 shows.
const COPIED: Duration = Duration::from_millis(1_800);

/// What is typed, until it is saved or given up.
#[derive(Clone, Copy)]
struct Draft {
    base: Signal<Option<SharedString>>,
    key: Signal<Option<SharedString>>,
    base_error: Signal<Option<SharedString>>,
    key_error: Signal<Option<SharedString>>,
    /// Counts the times it was given up: the fields start anew.
    round: Signal<u32>,
}

impl Draft {
    fn clear(self) {
        batch(|| {
            self.base.set(None);
            self.key.set(None);
            self.base_error.set(None);
            self.key_error.set(None);
            self.round.update(|r| *r += 1);
        });
    }
}

fn error_line(error: Signal<Option<SharedString>>) -> impl IntoElement {
    when(
        move || error.with(Option::is_some),
        move || failure(move || error.get().unwrap_or_default()),
    )
}

fn caption(words: &'static str) -> Text {
    text(words)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
}

pub fn relay(access: Access) -> impl IntoElement {
    let Access { store, checks, .. } = access;
    // The fields start anew once saved; what they started goes on.
    let owner = Owner::current();
    let saved_key = resource(
        || Some(()),
        move |(), _| {
            store.call(|app| async move { commands::reveal_secret(&app, SECRET.to_owned()).await })
        },
    );
    let draft = Draft {
        base: signal(None),
        key: signal(None),
        base_error: signal(None),
        key_error: signal(None),
        round: signal(0),
    };
    let trying = signal(false);
    let problem = signal(None::<SharedString>);
    let saved_base = store.setting(|c| c.ui.skydive_gateway.base_url.clone());
    let mode = store.setting(|c| name_of(&c.ui.skydive_gateway.media_mode));
    let source = computed(move || saved_key.get().map(|k| k.source).unwrap_or_default());
    let key_kept = move || -> SharedString {
        saved_key.get().and_then(|k| k.value).unwrap_or_default().into()
    };
    let stored_key = move || -> Option<SharedString> {
        saved_key
            .get()
            .and_then(|k| k.stored_value)
            .filter(|v| !v.is_empty())
            .map(SharedString::from)
    };
    let visible = signal(false);
    let copied_stored = signal(false);
    let copy_stored = move || {
        draft.key_error.set(None);
        let Some(key) = stored_key() else {
            draft
                .key_error
                .set(Some("当前没有本地已存密钥可复制。".into()));
            return;
        };
        spawn(async move {
            if set_clipboard_text(key.to_string()).await == ClipboardWrite::Failed {
                draft
                    .key_error
                    .set(Some("写入剪贴板失败，请手动查看并复制。".into()));
                return;
            }
            copied_stored.set(true);
            timer(COPIED).await;
            copied_stored.set(false);
        });
    };
    let base_shown = move || draft.base.get().unwrap_or_else(|| saved_base.get().into());
    let key_shown = move || draft.key.get().unwrap_or_else(key_kept);
    let changed = computed(move || {
        base_shown().as_str() != saved_base.get().as_str() || key_shown() != key_kept()
    });

    let save = move || {
        if trying.get_untracked() {
            return;
        }
        problem.set(None);
        draft.base_error.set(None);
        draft.key_error.set(None);
        let base = match relay_address(&base_shown()) {
            Ok(base) => base,
            Err(why) => return draft.base_error.set(Some(why.into())),
        };
        let typed = draft.key.get_untracked().filter(|key| !key.trim().is_empty());
        let moved = base != saved_base.get_untracked().trim().trim_end_matches('/');
        let key = match typed.as_deref().map(relay_key) {
            Some(Ok(key)) => Some(key),
            Some(Err(why)) => return draft.key_error.set(Some(why.into())),
            None if key_kept().is_empty() => {
                return draft.key_error.set(Some("请输入中转密钥。".into()));
            }
            None if moved => {
                return draft
                    .key_error
                    .set(Some("中转地址已更改，请重新输入并验证中转密钥。".into()));
            }
            None => None,
        };
        let mode = mode.get_untracked().to_string();
        trying.set(true);
        let call = store.call(move |app| async move {
            let receipt =
                commands::verify_skydive_relay(&app, Some(base), Some(mode), key, Some(true))
                    .await?;
            let saved = match receipt.ok {
                true => commands::get_config_snapshot(&app).await.ok(),
                false => None,
            };
            Ok((receipt, saved))
        });
        let done = async move {
            let (receipt, saved) = call.await?;
            if !receipt.ok {
                let why = receipt.message.unwrap_or_else(|| "中转服务验证未通过。".to_owned());
                return Err(match receipt.http_status {
                    Some(status) => format!("{why}（HTTP {status}）"),
                    None => why,
                });
            }
            // The page has it in the receipt's message.
            if !receipt.not_applied.is_empty() && !owner.is_live() {
                store.problem.set(Some(Problem::NotApplied(receipt.not_applied.clone())));
            }
            Ok((receipt, saved))
        };
        store.finish(owner, "中转设置没有保存", done, move |done| {
            trying.set(false);
            match done {
                Ok((receipt, saved)) => {
                    if let Some(saved) = saved {
                        checks.verified(receipt, &saved);
                    }
                    saved_key.refetch();
                    draft.clear();
                }
                Err(message) => problem.set(Some(message.into())),
            }
        });
    };
    let forget = move || {
        draft.key_error.set(None);
        let call =
            store.call(|app| async move { commands::remove_secret(&app, SECRET.to_owned()).await });
        let done = async move {
            call.await?;
            store.refresh();
            Ok::<_, String>(())
        };
        store.finish(owner, "中转密钥没有移除", done, move |done| match done {
            Ok(()) => {
                draft.key.set(None);
                draft.round.update(|r| *r += 1);
                saved_key.refetch();
            }
            Err(message) => draft.key_error.set(Some(message.into())),
        });
    };

    cell()
        .child(dynamic(move || {
            draft.round.get();
            untracked(|| {
                view()
                    .gap(px(12.0))
                    .child(
                        view()
                            .gap(px(6.0))
                            .child(caption("中转地址"))
                            .child(
                                text_field()
                                    .label("中转地址")
                                    .placeholder("https://relay.example.com")
                                    .mono(true)
                                    .immediate(true)
                                    .value(base_shown)
                                    .disabled(trying)
                                    .invalid(move || draft.base_error.with(Option::is_some))
                                    .on_change(move |base: &SharedString| {
                                        draft.base.set(Some(base.clone()));
                                        draft.base_error.set(None);
                                    })
                                    .on_submit(move |_: &SharedString| save()),
                            )
                            .child(error_line(draft.base_error)),
                    )
                    .child(
                        view()
                            .gap(px(6.0))
                            .child(caption("中转密钥"))
                            .child(key_field(draft, trying, visible, key_shown, save).child(when(
                                move || source.with(|s| s == "stored") || stored_key().is_some(),
                                move || {
                                    icon_button()
                                        .icon(Icon::Trash2)
                                        .label("清除已存密钥")
                                        .size(32.0)
                                        .danger(true)
                                        .disabled(trying)
                                        .on_press(forget)
                                },
                            )))
                            .child(when(
                                move || source.with(|s| s == "system_env"),
                                move || {
                                    view()
                                        .gap(px(4.0))
                                        .child(line(
                                            "来自系统环境变量，它优先于保存在这里的密钥。",
                                        ))
                                        .child(when(
                                            move || stored_key().is_some(),
                                            move || {
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(
                                                        text(move || {
                                                            let val =
                                                                stored_key().unwrap_or_default();
                                                            if visible.get() {
                                                                SharedString::from(format!(
                                                                    "本地已存：{val}"
                                                                ))
                                                            } else {
                                                                SharedString::from(
                                                                    "本地已存：••••••••（点上方眼睛查看明文）",
                                                                )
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
                                move || saved_key.error().is_some(),
                                || failure("未能读取已保存的密钥。"),
                            ))
                            .child(error_line(draft.key_error)),
                    )
            })
        }))
        .child(error_line(problem))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || if trying.get() { "正在验证..." } else { "验证并保存" })
                        .tone(ButtonTone::Primary)
                        .busy(trying)
                        .on_press(save),
                )
                .child(when(
                    move || changed.get() && !trying.get(),
                    move || {
                        button().label("取消").tone(ButtonTone::Quiet).on_press(move || {
                            problem.set(None);
                            draft.clear();
                        })
                    },
                )),
        )
}

/// The key, in the clear and copied on demand.
fn key_field(
    draft: Draft,
    trying: Signal<bool>,
    visible: Signal<bool>,
    shown: impl Fn() -> SharedString + Copy + 'static,
    save: impl Fn() + Copy + 'static,
) -> View {
    let copied = signal(false);
    let copy = move || {
        draft.key_error.set(None);
        let key = shown().to_string();
        spawn(async move {
            if set_clipboard_text(key).await == ClipboardWrite::Failed {
                draft
                    .key_error
                    .set(Some("写入剪贴板失败，请手动查看并复制。".into()));
                return;
            }
            copied.set(true);
            timer(COPIED).await;
            copied.set(false);
        });
    };
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .text_color(theme::INK)
        .child(
            view().flex_1().min_w(px(0.0)).child(
                text_field()
                    .label("中转密钥")
                    .placeholder("粘贴中转密钥，支持查看明文与一键复制")
                    .masked(move || !visible.get())
                    .mono(true)
                    .immediate(true)
                    .value(shown)
                    .disabled(trying)
                    .invalid(move || draft.key_error.with(Option::is_some))
                    .on_change(move |key: &SharedString| {
                        draft.key.set(Some(key.clone()));
                        draft.key_error.set(None);
                    })
                    .on_submit(move |_: &SharedString| save()),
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
                .disabled(move || shown().is_empty())
                .on_press(copy),
        )
}
