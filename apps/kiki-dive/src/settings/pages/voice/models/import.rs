//! 导入本地: registering or copying a model that is on the disk already.

use std::collections::BTreeMap;

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, ImportLocalReceipt, ImportLocalVoiceModelRequest, LayoutEntry, LocalImportHandling,
    MappingSlotPrompt,
};
use nsh_core::prelude::*;

use super::super::{
    Voice, api,
    editor::fields::{browse, line},
    labels,
    service::labelled,
};
use crate::{
    settings::{
        bound::{name_of, value_named},
        job::failure,
    },
    theme,
    ui::{ButtonTone, Choice, Icon, button, cell, icon_button, segmented, select, settings_group, text_field},
};

/// The slot of a mapping that names the engine rather than a file.
const ENGINE: &str = "engine";

/// What is known of a model whose files have moved.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub engine: String,
    pub kind: CatalogEntryKind,
    pub handling: LocalImportHandling,
}

fn field(label: &'static str, placeholder: &'static str, value: Signal<SharedString>) -> impl IntoElement {
    text_field()
        .label(label)
        .placeholder(SharedString::from(placeholder))
        .immediate(true)
        .value(value)
        .on_change(move |text: &SharedString| value.set(text.clone()))
}

fn filled(value: &Signal<SharedString>) -> Option<String> {
    Some(value.get_untracked().trim().to_owned()).filter(|v| !v.is_empty())
}

pub fn drawer(voice: Voice) -> impl IntoElement {
    let known = voice.browser.relocating.get_untracked();
    let relocating = known.is_some();
    let path = signal(SharedString::default());
    let name = signal(known.as_ref().map(|k| k.name.clone()).unwrap_or_default().into());
    let engine = signal(SharedString::from(
        known.as_ref().map(|k| k.engine.clone()).unwrap_or_default(),
    ));
    let kind = signal(known.as_ref().map(|k| name_of(&k.kind)).unwrap_or_default());
    let handling = signal(known.map_or(LocalImportHandling::Link, |k| k.handling));
    let mapping = signal(BTreeMap::<String, SharedString>::new());
    let answer = signal(None::<ImportLocalReceipt>);
    let importing = signal(false);
    let form = Owner::current();
    let error = signal(None::<SharedString>);
    let missing = computed(move || {
        answer.with(|a| {
            a.as_ref()
                .filter(|a| a.needs_mapping)
                .map(|a| a.missing_slots.clone())
                .unwrap_or_default()
        })
    });
    // Another path is another model.
    effect(move || {
        path.with(|_| {});
        answer.set(None);
        mapping.set(BTreeMap::new());
        error.set(None);
    });

    let import = move || {
        let Some(from) = filled(&path) else {
            return;
        };
        if importing.get_untracked() {
            return;
        }
        let mut mapped = mapping.get_untracked();
        let engine = mapped
            .remove(ENGINE)
            .map(|e| e.to_string())
            .filter(|e| !e.is_empty())
            .or_else(|| filled(&engine));
        let layout: BTreeMap<String, LayoutEntry> = mapped
            .into_iter()
            .filter(|(_, file)| !file.trim().is_empty())
            .map(|(slot, file)| (slot, LayoutEntry::Single(file.trim().to_owned())))
            .collect();
        let request = ImportLocalVoiceModelRequest {
            request_id: api::request_id(),
            path: from,
            handling: handling.get_untracked(),
            engine,
            layout: (!layout.is_empty()).then_some(layout),
            role: value_named(&kind.get_untracked()).ok(),
            name: filled(&name),
        };
        importing.set(true);
        error.set(None);
        let done = voice.store.call(move |app| api::import_local_voice_model(app, request));
        voice.store.task(async move {
            let done = done.await;
            voice.look_again();
            let here = form.is_live();
            if here {
                importing.set(false);
            }
            match done {
                Ok(receipt) if receipt.needs_mapping && here => {
                    // A slot with one candidate has no choice to make.
                    mapping.update(|m| {
                        for slot in &receipt.missing_slots {
                            if let [only] = slot.candidates.as_slice() {
                                m.entry(slot.slot_key.clone()).or_insert_with(|| only.clone().into());
                            }
                        }
                    });
                    answer.set(Some(receipt));
                }
                Ok(receipt) if receipt.needs_mapping => {
                    voice.store.fail("模型没有导入：需要补充文件映射。");
                }
                Ok(receipt) => {
                    let name = receipt.receipt.map(|r| r.name).unwrap_or_default();
                    if voice.owner.is_live() {
                        voice.browser.said.set(Some(format!("已导入「{name}」。").into()));
                    }
                    if here {
                        voice.browser.drawer.set(None);
                    }
                }
                Err(message) if here => error.set(Some(message.into())),
                Err(message) => voice.store.fail(format!("模型没有导入：{message}")),
            }
        });
    };

    settings_group()
        .title(if relocating {
            "重新定位模型"
        } else {
            "导入本地模型"
        })
        .action(
            icon_button()
                .icon(Icon::X)
                .label("关闭导入本地")
                .on_press(move || voice.browser.drawer.set(None)),
        )
        .child(
            cell()
                .child(labelled(
                    "模型文件或目录",
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(view().flex_1().min_w(px(0.0)).child(field(
                            "模型文件或目录",
                            "D:\\models\\sense-voice",
                            path,
                        )))
                        .child(browse("模型目录", true, move |p| path.set(p.into())))
                        .child(browse("模型文件", false, move |p| path.set(p.into()))),
                ))
                .child(
                    line()
                        .child(labelled("显示名称", field("显示名称", "", name)))
                        .child(labelled(
                            "推理引擎",
                            select()
                                .label("推理引擎")
                                .options(engines("自动识别"))
                                .value(engine)
                                .on_change(move |e: &SharedString| engine.set(e.clone())),
                        ))
                        .child(labelled(
                            "用途",
                            select()
                                .label("用途")
                                .options(kinds())
                                .value(kind)
                                .on_change(move |k: &SharedString| kind.set(k.clone())),
                        )),
                )
                .child(labelled(
                    "导入方式",
                    view().items_start().child(
                        segmented()
                            .label("导入方式")
                            .options(Choice::list(&[("link", "原位引用"), ("copy", "复制到库")]))
                            .value(move || name_of(&handling.get()))
                            .on_change(move |h: &SharedString| {
                                if let Ok(h) = value_named(h) {
                                    handling.set(h);
                                }
                            }),
                    ),
                ))
                .child(when(
                    move || !missing.with(Vec::is_empty),
                    move || {
                        view()
                            .gap(px(10.0))
                            .child(
                                text(move || {
                                    answer.with(|a| {
                                        let a = a.as_ref();
                                        let engine = a
                                            .and_then(|a| a.detected_engine.as_deref())
                                            .map_or("待识别", labels::engine);
                                        let family = a
                                            .and_then(|a| a.detected_family.as_deref())
                                            .map(|f| format!(" · 家族 {f}"))
                                            .unwrap_or_default();
                                        format!("需要补充文件映射（引擎：{engine}{family}）")
                                    })
                                })
                                .text_size(px(12.5))
                                .text_color(theme::WARN),
                            )
                            .child(each(
                                missing,
                                |slot: &MappingSlotPrompt| slot.slot_key.clone(),
                                move |slot, _| mapped(slot, mapping),
                            ))
                    },
                ))
                .child(failure(error))
                .child(
                    view().items_start().child(
                        button()
                            .label(move || {
                                if importing.get() {
                                    "导入中…"
                                } else if missing.with(Vec::is_empty) {
                                    "确认导入"
                                } else {
                                    "补齐映射并重试导入"
                                }
                            })
                            .tone(ButtonTone::Primary)
                            .small(true)
                            .busy(importing)
                            .disabled(move || {
                                path.with(|p| p.trim().is_empty())
                                    || missing.with(|m| {
                                        mapping.with(|mapped| {
                                            m.iter().any(|slot| {
                                                slot.required
                                                    && mapped.get(&slot.slot_key).is_none_or(|v| v.trim().is_empty())
                                            })
                                        })
                                    })
                            })
                            .on_press(import),
                    ),
                ),
        )
}

pub fn engines(automatic: &'static str) -> Vec<Choice> {
    let mut choices = vec![Choice::new("", automatic)];
    choices.extend(["sherpa", "transcribe_cpp", "audio_cpp"].map(|id| Choice::new(id, labels::engine(id).to_owned())));
    choices
}

pub fn kinds() -> Vec<Choice> {
    let mut choices = vec![Choice::new("", "自动识别")];
    choices.extend(
        [
            CatalogEntryKind::Asr,
            CatalogEntryKind::Tts,
            CatalogEntryKind::Runtime,
            CatalogEntryKind::Asset,
        ]
        .map(|kind| Choice::new(name_of(&kind), labels::kind(kind))),
    );
    choices
}

/// Which file a slot of the model's layout is.
fn mapped(slot: ReadSignal<MappingSlotPrompt>, mapping: Signal<BTreeMap<String, SharedString>>) -> impl IntoElement {
    let key = slot.with_untracked(|s| s.slot_key.clone());
    let label = slot.with_untracked(|s| s.label.clone());
    let value = {
        let key = key.clone();
        computed(move || mapping.with(|m| m.get(&key).cloned().unwrap_or_default()))
    };
    let set = move |file: &SharedString| {
        mapping.update(|m| {
            m.insert(key.clone(), file.clone());
        });
    };
    let title = move || {
        slot.with(|s| {
            if s.required {
                format!("{}（必填）", s.label)
            } else {
                s.label.clone()
            }
        })
    };
    labelled(
        title,
        when(move || slot.with(|s| s.candidates.is_empty()), {
            let (label, set) = (label.clone(), set.clone());
            move || {
                let set = set.clone();
                text_field()
                    .label(label.clone())
                    .placeholder("相对路径")
                    .mono(true)
                    .immediate(true)
                    .value(value)
                    .on_change(move |file: &SharedString| set(file))
            }
        })
        .otherwise(move || {
            let set = set.clone();
            select()
                .label(label.clone())
                .width(320.0)
                .searchable(true)
                .placeholder("选择文件")
                .options(move || {
                    slot.with(|s| {
                        s.candidates
                            .iter()
                            .map(|c| {
                                let name = if s.slot_key == ENGINE { labels::engine(c) } else { c };
                                Choice::new(c.clone(), name.to_owned())
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .value(value)
                .on_change(move |file: &SharedString| set(file))
        }),
    )
}
