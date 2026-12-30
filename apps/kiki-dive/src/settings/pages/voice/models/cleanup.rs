//! 清理缓存: what is left over on the disk.

use std::collections::BTreeSet;

use kiki_dive_contract::voice_hub::{
    CleanupCandidateItem, CleanupItemKind, CleanupVoiceModelsRequest, CleanupVoiceModelsResult,
};
use nsh_core::prelude::*;

use super::super::{Voice, api, labels};
use crate::{
    settings::job::failure,
    theme,
    ui::{ButtonTone, Icon, button, cell, checkbox, icon_button, settings_group},
};

pub fn drawer(voice: Voice) -> impl IntoElement {
    let scan = resource(
        || Some(()),
        move |(), _| {
            let scan = voice.store.call(|app| {
                api::cleanup_voice_models(
                    app,
                    CleanupVoiceModelsRequest {
                        dry_run: true,
                        items: Vec::new(),
                    },
                )
            });
            async move { scan.await.map_err(SharedString::from) }
        },
    );
    let marked = signal(BTreeSet::<String>::new());
    let cleaning = signal(false);
    let here = Owner::current();
    let said = signal(None::<Result<SharedString, SharedString>>);
    let items = computed(move || scan.with(|s| s.map(|s| s.items.clone()).unwrap_or_default()));
    effect(move || {
        // A part to go on from is worth its space: it is not marked by itself.
        let all = items.with(|items| {
            items
                .iter()
                .filter(|i| i.kind != CleanupItemKind::ResumablePartial)
                .map(|i| i.item_id.clone())
                .collect()
        });
        marked.set(all);
    });
    let clean = move || {
        let chosen: Vec<String> = marked.get_untracked().into_iter().collect();
        if cleaning.get_untracked() || chosen.is_empty() {
            return;
        }
        cleaning.set(true);
        said.set(None);
        let done = voice.store.call(move |app| {
            api::cleanup_voice_models(
                app,
                CleanupVoiceModelsRequest {
                    dry_run: false,
                    items: chosen,
                },
            )
        });
        let done = async move {
            let done = done.await;
            voice.look_again();
            cleaned(&done.map_err(SharedString::from)?)
        };
        voice.store.finish(here, "缓存没有清理完", done, move |done| {
            cleaning.set(false);
            said.set(Some(done));
            scan.refetch();
        });
    };
    settings_group()
        .title("清理缓存")
        .action(
            icon_button()
                .icon(Icon::X)
                .label("关闭清理缓存")
                .on_press(move || voice.browser.drawer.set(None)),
        )
        .child(when(
            move || scan.with(|s| s.is_none()) && scan.error().is_none(),
            || cell().child(words("正在扫描…")),
        ))
        .child(when(
            move || scan.with(|s| s.is_some_and(|s| s.items.is_empty())),
            || cell().child(words("没有可清理的内容。")),
        ))
        .child(each(
            items,
            |item: &CleanupCandidateItem| item.item_id.clone(),
            move |item, _| {
                let id = item.with_untracked(|i| i.item_id.clone());
                let on = {
                    let id = id.clone();
                    move || marked.with(|m| m.contains(&id))
                };
                cell()
                    .flex_row()
                    .items_center()
                    .child(
                        checkbox()
                            .label(move || item.with(|i| format!("清理 {}", i.path)))
                            .on(on)
                            .on_change(move |on: &bool| {
                                marked.update(|m| {
                                    if *on {
                                        m.insert(id.clone());
                                    } else {
                                        m.remove(&id);
                                    }
                                });
                            }),
                    )
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(move || {
                                    item.with(|i| {
                                        format!("{} · {}", labels::cleanup(i.kind), labels::bytes(Some(i.bytes)))
                                    })
                                })
                                .text_size(px(12.5))
                                .text_color(theme::INK),
                            )
                            .child(words(move || item.with(|i| i.path.clone()))),
                    )
            },
        ))
        .child(
            cell()
                .flex_row()
                .flex_wrap()
                .items_center()
                .child(
                    button()
                        .label(move || format!("清理已选（{} 项）", marked.with(BTreeSet::len)))
                        .tone(ButtonTone::Danger)
                        .small(true)
                        .disabled(move || marked.with(BTreeSet::is_empty))
                        .busy(cleaning)
                        .on_press(clean),
                )
                .child(
                    button()
                        .label("重新扫描")
                        .small(true)
                        .busy(move || scan.loading())
                        .on_press(move || scan.refetch()),
                )
                .child(when(
                    move || said.with(|s| matches!(s, Some(Ok(_)))),
                    move || words(move || said.get().and_then(Result::ok).unwrap_or_default()),
                ))
                .child(failure(move || {
                    said.get().and_then(Result::err).or_else(|| scan.error())
                })),
        )
}

fn words(words: impl IntoReactive<SharedString>) -> impl IntoElement {
    text(words)
        .flex_shrink_1()
        .text_size(px(12.0))
        .line_height(px(17.0))
        .text_color(theme::INK_SECONDARY)
}

/// What came of it: what could not be removed is a failure.
fn cleaned(result: &CleanupVoiceModelsResult) -> Result<SharedString, SharedString> {
    let freed = labels::bytes(Some(result.reclaimed_bytes));
    let failed: Vec<&str> = result.items.iter().filter_map(|i| i.error.as_deref()).collect();
    match failed.first() {
        None => Ok(format!("已清理，释放 {freed}。").into()),
        Some(first) => Err(format!("释放 {freed}，{} 项没有清理：{first}", failed.len()).into()),
    }
}
