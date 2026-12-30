//! Scripts and web services of the user's own that hear or speak.

pub(super) mod draft;
pub(super) mod fields;
mod forms;

use kiki_dive_contract::voice_hub::{
    CustomProviderKind, GetVoiceDefinitionRequest, RemoveVoiceDefinitionRequest, SaveVoiceDefinitionRequest,
    TestCustomVoiceProviderRequest, VoiceBinding, VoiceDefinitionKind, VoiceSlot,
};
use nsh_core::prelude::*;

use self::{
    draft::Draft,
    fields::{line, words},
};
use super::{
    Voice,
    api::{self, Changed},
    labels,
    service::labelled,
    test_run,
};
use crate::{
    settings::bound::{name_of, value_named},
    theme,
    ui::{
        ButtonTone, Choice, Icon, Tone, badge, button, cell, icon_button, notice, segmented, select, settings_group,
        text_field,
    },
};

/// The provider the draft was begun from.
#[derive(Clone, Debug, PartialEq)]
struct Origin {
    /// `None`: a new one.
    id: Option<String>,
    revision: u64,
    draft: Draft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Saving {
    Only,
    AndUse,
}

/// The saved provider the draft would be left for, or a new one. It waits for a
/// yes: nothing brings the draft back.
#[derive(Clone, Debug, PartialEq)]
struct Leave(Option<String>);

/// The editor of one slot. Its draft stays while other tabs are shown.
#[derive(Clone, Copy)]
pub struct Editor {
    slot: VoiceSlot,
    draft: Signal<Draft>,
    origin: Signal<Origin>,
    reading: Signal<bool>,
    saving: Signal<Option<Saving>>,
    deleting: Signal<bool>,
    leaving: Signal<Option<Leave>>,
    said: Signal<Option<Result<SharedString, SharedString>>>,
    /// What a test says, or the file it listens to.
    sample: Signal<SharedString>,
}

impl Editor {
    pub fn new(slot: VoiceSlot) -> Self {
        let draft = Draft::new(slot, CustomProviderKind::Script);
        Self {
            slot,
            draft: signal(draft.clone()),
            origin: signal(Origin {
                id: None,
                revision: 0,
                draft,
            }),
            reading: signal(false),
            saving: signal(None),
            deleting: signal(false),
            leaving: signal(None),
            said: signal(None),
            sample: signal(if slot == VoiceSlot::Tts {
                test_run::SENTENCE.into()
            } else {
                SharedString::default()
            }),
        }
    }

    fn edit(&self, change: impl FnOnce(&mut Draft)) {
        self.said.set(None);
        self.draft.update(change);
    }

    fn dirty(&self) -> bool {
        self.draft
            .with(|draft| self.origin.with(|origin| !draft.same(&origin.draft)))
    }

    fn begin(&self, origin: Origin) {
        batch(|| {
            self.draft.set(origin.draft.clone());
            self.origin.set(origin);
            self.leaving.set(None);
            self.said.set(None);
        });
    }

    fn begin_new(&self, kind: CustomProviderKind) {
        self.begin(Origin {
            id: None,
            revision: 0,
            draft: Draft::new(self.slot, kind),
        });
    }

    /// Edits a provider of `kind`, unless there is a draft to lose.
    pub fn show_kind(&self, kind: CustomProviderKind) {
        let (shown, new) = untracked(|| (self.draft.with(|d| d.kind), self.origin.with(|o| o.id.is_none())));
        if shown == kind {
            return;
        }
        if !untracked(|| self.dirty()) {
            self.begin_new(kind);
        } else if new {
            self.draft.update(|d| d.kind = kind);
        }
    }

    /// Opens the saved provider `id`, unless a draft would be lost.
    pub fn show(&self, voice: Voice, id: String) {
        if !untracked(|| self.dirty()) {
            self.open(voice, id);
        }
    }

    /// Reads the saved provider `id` into the draft.
    fn open(&self, voice: Voice, id: String) {
        if self.reading.get_untracked() {
            return;
        }
        let editor = *self;
        self.reading.set(true);
        self.leaving.set(None);
        let read = voice.store.call(move |app| {
            api::get_voice_definition(
                app,
                GetVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id,
                    revision: None,
                },
            )
        });
        voice.spawn(async move {
            let read = read.await;
            editor.reading.set(false);
            match read {
                Ok(record) => match record.provider {
                    Some(provider) => editor.begin(Origin {
                        id: Some(record.id),
                        revision: record.revision,
                        draft: Draft::of(provider),
                    }),
                    None => editor.said.set(Some(Err("没有读到这项配置。".into()))),
                },
                Err(message) => editor.said.set(Some(Err(message.into()))),
            }
        });
    }

    /// Goes to another provider, a new one with `None`; asks first when there
    /// is something to lose.
    fn leave_for(&self, voice: Voice, id: Option<String>) {
        if untracked(|| self.dirty()) {
            self.leaving.set(Some(Leave(id)));
        } else {
            self.go(voice, id);
        }
    }

    fn go(&self, voice: Voice, id: Option<String>) {
        match id {
            Some(id) => self.open(voice, id),
            None => self.begin_new(self.draft.with_untracked(|d| d.kind)),
        }
    }

    fn save(&self, voice: Voice, saving: Saving) {
        if self.saving.get_untracked().is_some() {
            return;
        }
        let sent = self.draft.get_untracked();
        let origin = self.origin.get_untracked();
        let definition = match sent.definition() {
            Ok(definition) if definition.id.is_empty() => Err("请填写配置标识（ID）。".to_owned()),
            definition => definition,
        };
        let definition = match definition {
            Ok(definition) => definition,
            Err(message) => {
                self.said.set(Some(Err(message.into())));
                return;
            }
        };
        let editor = *self;
        let slot = self.slot;
        self.saving.set(Some(saving));
        self.said.set(None);
        let done = voice.store.call(move |app| {
            api::save_voice_definition(
                app,
                SaveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id: definition.id.clone(),
                    expected_revision: Some(origin.revision),
                    provider: Some(definition),
                    source: None,
                },
                origin.id.unwrap_or_default(),
            )
        });
        voice.store.task(async move {
            let done = match done.await {
                Ok(done) => done,
                Err(message) if voice.owner.is_live() => {
                    editor.saving.set(None);
                    editor.said.set(Some(Err(message.into())));
                    return;
                }
                Err(message) => return voice.store.fail(format!("语音配置没有保存：{message}")),
            };
            let kept = voice.saved(Changed::new("已保存配置并回读确认。", done.not_applied));
            let record = done.record;
            let id = record.id.clone();
            let used = saving == Saving::Only || untracked(|| editor.in_use(voice, &id));
            if !voice.owner.is_live() {
                if !used {
                    voice.select(slot, VoiceBinding::Profile { profile_id: id });
                }
                return;
            }
            let saved = record.provider.map_or_else(|| sent.clone(), Draft::of);
            batch(|| {
                // What was typed while it was saved is a draft of its own.
                if editor.draft.with_untracked(|d| d.same(&sent)) {
                    editor.draft.set(saved.clone());
                }
                editor.origin.set(Origin {
                    id: Some(record.id),
                    revision: record.revision,
                    draft: saved,
                });
            });
            voice.inventory.refetch();
            if used {
                editor.saving.set(None);
                editor.said.set(Some(Ok(kept)));
                return;
            }
            let started = voice.select_then(slot, VoiceBinding::Profile { profile_id: id }, move |worked| {
                editor.saving.set(None);
                editor.said.set(Some(if worked {
                    Ok("已保存配置并切换为当前使用。".into())
                } else {
                    Err("配置已保存，但没有切换成功。".into())
                }));
            });
            if !started {
                editor.saving.set(None);
                editor
                    .said
                    .set(Some(Ok("配置已保存。正在进行另一项切换，请稍后再选用。".into())));
            }
        });
    }

    fn in_use(&self, voice: Voice, id: &str) -> bool {
        matches!(
            voice.bound(self.slot),
            VoiceBinding::Profile { profile_id } if profile_id == id
        )
    }

    fn delete(&self, voice: Voice) {
        let Some(id) = self.origin.with_untracked(|o| o.id.clone()) else {
            return;
        };
        if self.deleting.get_untracked() {
            return;
        }
        let editor = *self;
        self.deleting.set(true);
        self.said.set(None);
        let done = voice.store.call(move |app| {
            api::remove_voice_definition(
                app,
                RemoveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id,
                },
            )
        });
        let done = async move {
            let done = done.await;
            voice.look_again();
            let (result, removed) = done?;
            if result.removed {
                return Ok(removed);
            }
            let by = voice.known(|i| {
                i.map(|i| labels::references(i, &result.referenced_by))
                    .unwrap_or_default()
            });
            Err(format!("配置正在使用，没有删除{by}。请先改用其他来源。"))
        };
        voice.store.finish(voice.owner, "语音配置没有删除", done, move |done| {
            editor.deleting.set(false);
            match done {
                Ok(removed) => {
                    voice.removed.set(removed);
                    let new = Origin {
                        id: None,
                        revision: 0,
                        draft: Draft::new(editor.slot, editor.draft.with_untracked(|d| d.kind)),
                    };
                    // Only what was saved can be put back.
                    if untracked(|| editor.dirty()) {
                        editor.origin.set(new);
                    } else {
                        editor.begin(new);
                    }
                }
                Err(message) => editor.said.set(Some(Err(message.into()))),
            }
        });
    }

    fn test(&self, voice: Voice) {
        let draft = match self.draft.with_untracked(Draft::definition) {
            Ok(draft) => draft,
            Err(message) => {
                self.said.set(Some(Err(message.into())));
                return;
            }
        };
        self.said.set(None);
        let slot = self.slot;
        let sample = Some(self.sample.get_untracked().trim().to_owned()).filter(|s| !s.is_empty());
        let speaks = slot == VoiceSlot::Tts;
        test_run::start(voice, self.test_key(), move |app| {
            api::test_custom_voice_provider(
                app,
                TestCustomVoiceProviderRequest {
                    request_id: api::request_id(),
                    slot,
                    draft: Some(draft),
                    profile_id: None,
                    sample_id: (!speaks && sample.is_none()).then(|| test_run::SAMPLE.to_owned()),
                    sample_path: sample.clone().filter(|_| !speaks),
                    text: speaks.then(|| sample.unwrap_or_else(|| test_run::SENTENCE.to_owned())),
                },
            )
        });
    }

    fn test_key(&self) -> SharedString {
        if self.slot == VoiceSlot::Tts {
            "editor:tts".into()
        } else {
            "editor:asr".into()
        }
    }
}

pub fn editor(voice: Voice, slot: VoiceSlot, id: &'static str) -> impl IntoElement {
    let editor = voice.editor(slot);
    let speaks = slot == VoiceSlot::Tts;
    // The provider in use is the one to see, unless another is being edited.
    effect(move || {
        let VoiceBinding::Profile { profile_id } = voice.bound(slot) else {
            return;
        };
        let elsewhere = untracked(|| editor.origin.with(|o| o.id.as_ref() != Some(&profile_id)) && !editor.dirty());
        if elsewhere {
            editor.open(voice, profile_id);
        }
    });
    let saved = computed(move || {
        voice.inventory.with(|i| {
            i.map(|i| {
                i.providers
                    .iter()
                    .filter(|p| p.slot == slot)
                    .map(|p| {
                        let kind = match p.kind {
                            CustomProviderKind::Script => "脚本",
                            CustomProviderKind::Http => "HTTP",
                        };
                        let choice = Choice::new(p.id.clone(), p.name.clone()).trailing(kind);
                        match &p.validation_error {
                            Some(error) => choice.note(error.clone()),
                            None => choice.note(p.id.clone()),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        })
    });
    let opened = computed(move || {
        editor
            .origin
            .with(|o| o.id.clone().map(SharedString::from).unwrap_or_default())
    });
    let kind = computed(move || editor.draft.with(|d| d.kind));
    let unable = computed(move || {
        voice.host.with(|h| {
            h.as_ref()
                .is_some_and(|h| h.capabilities.supported && !h.capabilities.supports_custom_providers)
        })
    });
    settings_group()
        .id(id)
        .title(if speaks {
            "自定义播报提供方"
        } else {
            "自定义识别提供方"
        })
        .child(when(unable, || {
            cell().child(
                notice()
                    .tone(Tone::Warn)
                    .title("当前运行宿主暂未开启自定义语音提供方能力")
                    .note(Some(SharedString::from(
                        "你仍可编辑与保存本机配置，切换回支持该能力的宿主后即可启用。",
                    ))),
            )
        }))
        .child(
            cell()
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            select()
                                .label("选择已保存配置")
                                .placeholder("选择已保存配置")
                                .width(240.0)
                                .options(saved)
                                .value(opened)
                                .disabled(move || saved.with(Vec::is_empty) || editor.reading.get())
                                .on_change(move |id: &SharedString| {
                                    editor.leave_for(voice, Some(id.to_string()));
                                }),
                        )
                        .child(
                            button()
                                .label("新建")
                                .icon(Icon::Plus)
                                .small(true)
                                .on_press(move || editor.leave_for(voice, None)),
                        )
                        .child(when(
                            move || !opened.with(|o| o.is_empty()),
                            move || {
                                icon_button()
                                    .icon(Icon::Trash2)
                                    .label("删除配置")
                                    .danger(true)
                                    .disabled(editor.deleting)
                                    .on_press(move || editor.delete(voice))
                            },
                        ))
                        .child(view().flex_1())
                        .child(when(
                            move || editor.dirty(),
                            || badge().label("未保存草稿").tone(Tone::Warn),
                        ))
                        .child(when(
                            move || opened.with(|id| editor.in_use(voice, id)),
                            || badge().label("当前使用").tone(Tone::Ok),
                        )),
                )
                .child(asked(voice, editor)),
        )
        .child(
            when(editor.reading, || {
                cell().child(
                    text("正在读取已保存配置…")
                        .text_size(px(12.5))
                        .text_color(theme::INK_SECONDARY),
                )
            })
            .otherwise(move || {
                cell()
                    .child(
                        view().items_start().child(
                            segmented()
                                .label("提供方类型")
                                .options(Choice::list(&[("script", "自定义脚本"), ("http", "自定义 HTTP API")]))
                                .value(move || kind.with(|k| name_of(k)))
                                .on_change(move |name: &SharedString| {
                                    if let Ok(kind) = value_named(name) {
                                        editor.edit(|d| d.kind = kind);
                                    }
                                }),
                        ),
                    )
                    .child(
                        line()
                            .child(words(editor, "配置名称", "", fields::part!(name)))
                            .child(words(
                                editor,
                                "配置标识（ID）",
                                if speaks { "my-tts-provider" } else { "my-asr-provider" },
                                fields::part!(id),
                            )),
                    )
                    .child(
                        when(
                            move || kind.get() == CustomProviderKind::Script,
                            move || forms::script(editor),
                        )
                        .otherwise(move || forms::http(editor)),
                    )
            }),
        )
        .child(self_test(voice, editor))
        .child(footer(voice, editor))
}

fn asked(voice: Voice, editor: Editor) -> impl IntoElement {
    dynamic(move || {
        editor.leaving.get().map(|Leave(id)| {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    text("当前草稿还没有保存。")
                        .flex_1()
                        .min_w(px(160.0))
                        .text_size(px(12.5))
                        .text_color(theme::INK),
                )
                .child(
                    button()
                        .label("取消")
                        .small(true)
                        .tone(ButtonTone::Quiet)
                        .on_press(move || editor.leaving.set(None)),
                )
                .child(
                    button()
                        .label("放弃修改")
                        .small(true)
                        .tone(ButtonTone::Danger)
                        .on_press(move || editor.go(voice, id.clone())),
                )
        })
    })
}

fn self_test(voice: Voice, editor: Editor) -> impl IntoElement {
    let speaks = editor.slot == VoiceSlot::Tts;
    let label = if speaks { "自检文本" } else { "自检音频" };
    cell()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(8.0))
                .child(labelled(
                    label,
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            view().flex_1().min_w(px(0.0)).child(
                                text_field()
                                    .label(label)
                                    .placeholder(if speaks {
                                        test_run::SENTENCE
                                    } else {
                                        "WAV 文件路径，留空使用内置样本"
                                    })
                                    .immediate(true)
                                    .value(editor.sample)
                                    .on_change(move |text: &SharedString| {
                                        editor.sample.set(text.clone());
                                    }),
                            ),
                        )
                        .child((!speaks).then(|| {
                            fields::browse("自检音频", false, move |path| {
                                editor.sample.set(path.into());
                            })
                        })),
                ))
                .child(test_run::test_button(
                    voice,
                    move || editor.test_key(),
                    false,
                    move || editor.test(voice),
                )),
        )
        .child(test_run::result(voice, move || editor.test_key()))
}

fn footer(voice: Voice, editor: Editor) -> impl IntoElement {
    let slot = editor.slot;
    let busy = computed(move || editor.saving.get().is_some());
    cell()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(
            button()
                .label(move || {
                    if editor.saving.get() == Some(Saving::Only) {
                        "保存中…"
                    } else {
                        "保存配置"
                    }
                })
                .small(true)
                .busy(busy)
                .disabled(editor.reading)
                .on_press(move || editor.save(voice, Saving::Only)),
        )
        .child(
            button()
                .label(move || match (editor.saving.get(), slot) {
                    (Some(Saving::AndUse), _) => "保存中…",
                    (_, VoiceSlot::Tts) => "保存并用于播报",
                    _ => "保存并用于识别",
                })
                .tone(ButtonTone::Primary)
                .small(true)
                .busy(busy)
                .disabled(move || editor.reading.get() || voice.switching.with(Option::is_some))
                .on_press(move || editor.save(voice, Saving::AndUse)),
        )
        .child(dynamic(move || {
            editor.said.get().map(|said| {
                let (words, ink) = match said {
                    Ok(words) => (words, theme::INK_SECONDARY),
                    Err(words) => (words, theme::DANGER),
                };
                text(words)
                    .role(AccessibilityRole::Status)
                    .flex_1()
                    .min_w(px(160.0))
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(ink)
            })
        }))
}
