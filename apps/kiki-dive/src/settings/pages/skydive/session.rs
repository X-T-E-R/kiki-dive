//! 会话: the model, what it is always told, and what is kept of a task.

use nsh_core::prelude::*;

use super::failure;
use crate::{
    settings::bound::{Setting, number_setting, text_row},
    setting,
    store::Store,
    theme,
    ui::{ButtonTone, Choice, button, collapsible_section, segmented, select, setting_row, text_field},
};

/// The most the service takes, in UTF-8 bytes.
const INSTRUCTIONS_MAX: usize = 32_768;
const MODELS: [&str; 2] = ["sd-fast", "sd-pro"];

pub fn session(store: Store) -> impl IntoElement {
    collapsible_section()
        .id("skydive-session")
        .title("会话")
        .summary(store.setting(|c| {
            let kept = match c.skydive.history_retention_days {
                0 => "历史不限".to_owned(),
                days => format!("历史保留 {days} 天"),
            };
            Some(SharedString::from(format!("{} · {kept}", c.skydive.model)))
        }))
        .child(model(store))
        .child(instructions(store))
        .child(history(store))
        .child(text_row(
            "skydive-save-directory",
            "默认保存目录",
            Setting {
                get: |c| c.skydive.save_directory.clone().unwrap_or_default(),
                set: |c, folder| {
                    let folder = folder.trim();
                    c.skydive.save_directory = (!folder.is_empty()).then(|| folder.to_owned());
                },
            },
            "未指定",
        ))
}

fn model(store: Store) -> impl IntoElement {
    const ID: &str = "skydive-model";
    let chosen = store.setting(|c| SharedString::from(c.skydive.model.clone()));
    setting_row().id(ID).title("实时模型").child(
        select()
            .label("实时模型")
            .options(move || {
                let chosen = chosen.get();
                let own = (!MODELS.contains(&chosen.as_str()) && !chosen.is_empty())
                    .then(|| Choice::new(chosen.clone(), chosen));
                MODELS
                    .iter()
                    .map(|model| Choice::new(*model, *model))
                    .chain(own)
                    .collect::<Vec<_>>()
            })
            .value(chosen)
            .on_change(move |model: &SharedString| {
                let model = model.to_string();
                store.set(ID, move |c| c.skydive.model = model.clone());
            }),
    )
}

/// `n` with a comma every three digits.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn instructions(store: Store) -> impl IntoElement {
    const ID: &str = "skydive-instructions";
    let saved = store.setting(|c| SharedString::from(c.skydive.instructions.clone()));
    // Kept when it is saved: a save that fails gives it back.
    let draft = signal(None::<SharedString>);
    let round = signal(0_u32);
    let shown = move || draft.get().unwrap_or_else(|| saved.get());
    let size = computed(move || shown().len());
    let changed = computed(move || shown() != saved.get());
    let over = computed(move || size.get() > INSTRUCTIONS_MAX);
    setting_row().id(ID).title("任务说明").stacked(true).child(
        view()
            .gap(px(8.0))
            .child(dynamic(move || {
                round.get();
                untracked(|| {
                    text_field()
                        .label("任务说明")
                        .placeholder("例如：优先使用快捷键操作，保存文件前保持原文件名。")
                        .lines(3)
                        .immediate(true)
                        .value(shown)
                        .invalid(over)
                        .on_change(move |text: &SharedString| draft.set(Some(text.clone())))
                })
            }))
            .child(when(over, move || {
                failure(move || {
                    format!("任务说明超出 32,768 字节上限（当前 {} B）。", grouped(size.get()))
                })
            }))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .min_h(px(30.0))
                    .child(
                        text(move || format!("UTF-8 用量：{} / 32,768 B", grouped(size.get())))
                            .tabular_nums()
                            .text_size(px(11.5))
                            .text_color(theme::INK_FAINT),
                    )
                    .child(when(changed, move || {
                        view()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                button()
                                    .label("取消")
                                    .small(true)
                                    .tone(ButtonTone::Quiet)
                                    .on_press(move || {
                                        draft.set(None);
                                        round.update(|r| *r += 1);
                                    }),
                            )
                            .child(
                                button()
                                    .label("保存说明")
                                    .small(true)
                                    .tone(ButtonTone::Primary)
                                    .disabled(over)
                                    .on_press(move || {
                                        let text = untracked(shown).to_string();
                                        store.set(ID, move |c| {
                                            c.skydive.instructions = text.clone();
                                        });
                                    }),
                            )
                    })),
            ),
    )
}

fn history(store: Store) -> impl IntoElement {
    const ID: &str = "skydive-history";
    const OFFERED: [u16; 3] = [0, 14, 30];
    let days = store.setting(|c| c.skydive.history_retention_days);
    let own = signal(false);
    let custom = computed(move || own.get() || !OFFERED.contains(&days.get()));
    setting_row().id(ID).title("历史保留").child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                segmented()
                    .label("历史保留")
                    .options(Choice::list(&[
                        ("0", "不限"),
                        ("14", "14 天"),
                        ("30", "30 天"),
                        ("custom", "自定义"),
                    ]))
                    .value(move || {
                        if custom.get() {
                            SharedString::from("custom")
                        } else {
                            days.get().to_string().into()
                        }
                    })
                    .on_change(move |choice: &SharedString| {
                        let chosen = choice.parse::<u16>().ok();
                        own.set(chosen.is_none());
                        let days = chosen.unwrap_or(7);
                        store.set(ID, move |c| c.skydive.history_retention_days = days);
                    }),
            )
            .child(when(custom, || {
                number_setting(
                    ID,
                    "历史保留天数",
                    setting!(skydive.history_retention_days),
                    |f| f.unit("天").min(1.0).max(65_535.0),
                )
            })),
    )
}
