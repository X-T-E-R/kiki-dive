//! 播报: how a reply arrives, what speaks it, through which speaker.

use std::time::Duration;

use kiki_dive_contract::{
    DeliveryMode, DeliveryPatch, EffectiveDelivery,
    voice_hub::{VoiceBinding, VoiceSlot},
};
use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::{
    DesktopApp,
    voice_commands::{self, SpeechOutputSource},
};
use nsh_core::prelude::*;

use super::{
    Source, Voice,
    api::{self, Changed, Removed},
    devices::{self, Kind},
    editor, model_row, offered, residency,
    service::{self, ServiceKind},
    undo,
};
use crate::{
    nav::Page,
    settings::bound::{name_of, value_named},
    store::Store,
    ui::{
        ButtonTone, Choice, Icon, SettingRowElement, Tone, badge, button, collapsible_section, icon_button,
        number_field, secret_field, segmented, select, setting_row, settings_group, toggle,
    },
};

const SLOT: VoiceSlot = VoiceSlot::Tts;
const EDITOR: &str = "voice-custom-tts-editor";
/// The engine that is the system's own voice.
const SYSTEM: &str = "winrt";
/// Between two looks at whether a change is over.
const LOOKS_AGAIN: Duration = Duration::from_millis(50);

fn effective(config: &AppConfig, channel: Option<&str>) -> EffectiveDelivery {
    config
        .resolve_delivery(channel, None, false)
        .map(|resolved| resolved.effective)
        .unwrap_or_default()
}

pub fn tab(voice: Voice) -> impl IntoElement {
    let store = voice.store;
    let source = computed(move || voice.source(SLOT));
    // A link to the editor opens it whatever speaks now.
    let asked = computed(move || store.nav.target.with(|t| t.as_ref().is_some_and(|t| t.field == EDITOR)));
    let speaker = store.setting(|c| SharedString::from(effective(c, None).tts.output_device));
    let system = computed(move || store.snapshot.with(|s| s.winrt_available));
    view()
        .gap(px(18.0))
        .child(
            settings_group()
                .title("播报")
                .child(delivery_mode(voice))
                .child(
                    setting_row()
                        .id("voice-tts-source")
                        .title("播报来源")
                        .note(move || voice.progress(SLOT).or_else(|| waiting_for(source.get(), voice)))
                        .error(move || voice.failure(SLOT))
                        .child(
                            select()
                                .label("播报来源")
                                .width(220.0)
                                .disabled(move || voice.switching.with(Option::is_some))
                                .options(move || {
                                    let missing = voice.cannot_run(SYSTEM);
                                    offered(&[
                                        (Source::Model, "本地模型（下载中心）"),
                                        (Source::Script, "自定义脚本"),
                                        (Source::Http, "自定义 HTTP API"),
                                        (Source::System, "本机系统语音"),
                                        (Source::Service, "OpenAI 兼容接口"),
                                        (Source::Off, "关闭朗读"),
                                    ])
                                    .into_iter()
                                    .map(|choice| match &missing {
                                        Some(why) if choice.value == *Source::System.id() => {
                                            choice.note(why.clone()).disabled(true)
                                        }
                                        _ => choice,
                                    })
                                    .collect::<Vec<_>>()
                                })
                                .value(move || SharedString::from(source.get().id()))
                                .on_change(move |id: &SharedString| {
                                    if let Some(source) = Source::named(id) {
                                        choose(voice, source);
                                    }
                                }),
                        ),
                )
                .child(when(
                    move || source.get() == Source::Model,
                    move || {
                        view()
                            .child(model_row(
                                voice,
                                "voice-tts-model",
                                "当前本地播报模型",
                                "选择已安装播报模型",
                                SLOT,
                            ))
                            .child(when(
                                move || matches!(voice.bound(SLOT), VoiceBinding::Package { .. }),
                                move || rate(voice),
                            ))
                            .child(residency(voice, SLOT))
                    },
                ))
                .child(when(
                    move || system.get() && matches!(source.get(), Source::Model | Source::Service),
                    move || {
                        const ID: &str = "voice-tts-fallback";
                        setting_row().id(ID).title("合成失败时允许改用本机语音").child(
                            toggle()
                                .label("合成失败时允许改用本机语音")
                                .on(store.setting(|c| effective(c, None).tts.local_fallback))
                                .on_change(move |on: &bool| {
                                    let on = *on;
                                    store.set(ID, move |c| {
                                        c.delivery.tts.get_or_insert_default().local_fallback = Some(on);
                                    });
                                }),
                        )
                    },
                ))
                .child(speaker_row(voice, speaker)),
        )
        .child(undo(voice, |removed| removed.slot() == Some(SLOT)))
        .child(when(move || source.get() == Source::Service, move || services(voice)))
        .child(when(
            move || source.get().custom().is_some() || asked.get(),
            move || editor::editor(voice, SLOT, EDITOR),
        ))
        .child(timeouts(store))
        .child(queue(store))
}

/// How fast the model in use speaks. It is an option of the model's own.
fn rate(voice: Voice) -> impl IntoElement {
    const OPTION: &str = "speed";
    let rate = computed(move || match voice.bound(SLOT) {
        VoiceBinding::Package { options, .. } => options.get(OPTION).and_then(serde_json::Value::as_f64).unwrap_or(1.0),
        _ => 1.0,
    });
    setting_row().id("voice-tts-rate").title("语速").child(
        number_field()
            .label("语速")
            .unit("倍")
            .step(0.1)
            .min(0.5)
            .max(2.0)
            .disabled(move || voice.switching.with(Option::is_some))
            .value(rate)
            .on_change(move |rate: &f64| {
                let VoiceBinding::Package {
                    package,
                    runtime,
                    mut options,
                } = untracked(|| voice.bound(SLOT))
                else {
                    return;
                };
                let rate = (rate * 100.0).round() / 100.0;
                options.insert(OPTION.to_owned(), serde_json::json!(rate));
                voice.select(
                    SLOT,
                    VoiceBinding::Package {
                        package,
                        runtime,
                        options,
                    },
                );
            }),
    )
}

fn choose(voice: Voice, source: Source) {
    // One saved service is the one meant.
    if source == Source::Service && voice.used(SLOT) != source {
        let first = voice
            .store
            .snapshot
            .with_untracked(|s| profiles(&s.config).first().map(|(id, _)| id.clone()));
        if let Some(profile) = first {
            voice.switch(SLOT, move |app| {
                api::speak_with(app, SpeechOutputSource::Service { profile })
            });
            return;
        }
    }
    voice.choose(SLOT, source);
}

/// What is still to be done before the chosen source speaks.
fn waiting_for(source: Source, voice: Voice) -> Option<SharedString> {
    if voice.used(SLOT) == source {
        return None;
    }
    Some(
        match source {
            Source::Model => "选择一个模型后生效。",
            Source::Script | Source::Http => "填写并保存下方配置后生效。",
            Source::Service => "添加一个服务后生效。",
            _ => return None,
        }
        .into(),
    )
}

fn delivery_mode(voice: Voice) -> impl IntoElement {
    const ID: &str = "voice-delivery-mode";
    let store = voice.store;
    let mode = store.setting(|c| name_of(&effective(c, None).configured_mode));
    let silent = store.setting(|c| {
        let delivery = effective(c, None);
        delivery.configured_mode != DeliveryMode::TextOnly && delivery.mode == DeliveryMode::TextOnly
    });
    setting_row()
        .id(ID)
        .title("如何收到回复")
        .note(move || silent.get().then(|| "尚未选择可用声音，当前仅显示文字。".into()))
        .badge(view().child(when(silent, || badge().label("当前仅显示文字").tone(Tone::Warn))))
        .child(
            segmented()
                .label("如何收到回复")
                .options(Choice::list(&[
                    ("text_only", "只看文字"),
                    ("async_text_first", "先显示，随后朗读"),
                    ("sync_with_audio", "开口时显示"),
                    ("audio_only", "只朗读"),
                ]))
                .value(mode)
                .on_change(move |name: &SharedString| {
                    let speaks = *name != "text_only";
                    let name = name.clone();
                    store.change(ID, move |c| {
                        c.delivery.mode = Some(value_named(&name)?);
                        Ok(())
                    });
                    if speaks {
                        find_a_voice(voice);
                    }
                }),
        )
}

/// Has the system's voice or a saved service speak, if nothing does and the user
/// is not choosing what will. Goes on when the page is left.
fn find_a_voice(voice: Voice) {
    let store = voice.store;
    let system = voice.cannot_run(SYSTEM).is_none() && store.snapshot.with(|s| s.winrt_available);
    store.task(async move {
        // What is being put to use may be nothing: whether a voice is wanted shows
        // only after that.
        while voice.switching.try_get().flatten().is_some() {
            timer(LOOKS_AGAIN).await;
        }
        if voice.chosen.try_get().is_some_and(|c| c.contains_key(&SLOT)) {
            return;
        }
        let found = store.call_saved(move |app| async move { Ok(voice_wanted(&app, system).await) });
        if let Ok(Some(source)) = found.await {
            voice.switch(SLOT, move |app| api::speak_with(app, source));
        }
    });
}

/// What is to speak, by what was saved last; `None` if something does already, or
/// nothing is to.
async fn voice_wanted(app: &DesktopApp, system: bool) -> Option<SpeechOutputSource> {
    // With the page gone, what is being put to use shows only here.
    drop(app.voice_mutation_lock.lock().await);
    let config = app.load_config();
    if SpeechOutputSource::of(&config) != SpeechOutputSource::Off
        || effective(&config, None).configured_mode == DeliveryMode::TextOnly
    {
        return None;
    }
    if system {
        return Some(SpeechOutputSource::SystemVoice { voice: None });
    }
    let first = profiles(&config).into_iter().next();
    first.map(|(profile, _)| SpeechOutputSource::Service { profile })
}

fn speaker_row(voice: Voice, speaker: Memo<SharedString>) -> impl IntoElement {
    const ID: &str = "voice-output-device";
    let played = voice.sound.played;
    setting_row()
        .id(ID)
        .title("扬声器输出设备")
        .note(move || played.get().and_then(Result::ok))
        .error(move || played.get().and_then(Result::err).or_else(|| voice.devices.error()))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(devices::device_select(
                    voice,
                    "扬声器输出设备",
                    Kind::Speaker,
                    speaker,
                    move |device| {
                        voice.store.set(ID, move |c| {
                            c.delivery.tts.get_or_insert_default().output_device = Some(device.to_string());
                        });
                    },
                ))
                .child(devices::play_button(voice, speaker)),
        )
}

/// The saved services that speak, by name.
fn profiles(config: &AppConfig) -> Vec<(String, SharedString)> {
    config
        .tts_profiles
        .iter()
        .map(|(id, p)| {
            let about = [p.endpoint.as_deref(), p.model.as_deref(), p.voice.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            (id.clone(), about.into())
        })
        .collect()
}

fn services(voice: Voice) -> impl IntoElement {
    let store = voice.store;
    let saved = store.setting(profiles);
    let current = store.setting(|c| {
        c.delivery
            .tts
            .as_ref()
            .and_then(|t| t.profile.clone())
            .filter(|id| c.tts_profiles.contains_key(id))
            .map(SharedString::from)
            .unwrap_or_default()
    });
    let streams = store.setting(|c| {
        c.delivery
            .tts
            .as_ref()
            .and_then(|t| t.profile.as_ref())
            .and_then(|id| c.tts_profiles.get(id))
            .is_some_and(|p| p.verified_pcm_24k_stream)
    });
    let adding = signal(saved.with_untracked(Vec::is_empty));
    settings_group()
        .id("voice-tts-services")
        .title("OpenAI 兼容语音服务")
        .action(
            button()
                .label(move || {
                    if adding.get() {
                        "收起表单"
                    } else {
                        "添加兼容服务"
                    }
                })
                .icon(move || Some(if adding.get() { Icon::ChevronUp } else { Icon::Plus }))
                .tone(ButtonTone::Quiet)
                .small(true)
                .on_press(move || adding.update(|a| *a = !*a)),
        )
        .child(when(
            move || !saved.with(Vec::is_empty),
            move || {
                view()
                    .child(
                        setting_row()
                            .id("voice-tts-profile")
                            .title("当前使用的兼容语音")
                            .note(move || {
                                let current = current.get();
                                saved.with(|s| {
                                    s.iter()
                                        .find(|(id, _)| current == *id.as_str())
                                        .map(|(_, about)| about.clone())
                                })
                            })
                            .badge(view().child(when(
                                move || !current.get().is_empty(),
                                move || {
                                    badge()
                                        .label(move || {
                                            if streams.get() {
                                                "已验证 24 kHz PCM 流式"
                                            } else {
                                                "未验证流式 · 实际使用 WAV"
                                            }
                                        })
                                        .tone(move || if streams.get() { Tone::Ok } else { Tone::Neutral })
                                },
                            )))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        select()
                                            .label("当前使用的兼容语音")
                                            .width(220.0)
                                            .disabled(move || voice.switching.with(Option::is_some))
                                            .options(move || {
                                                saved.with(|s| {
                                                    s.iter()
                                                        .map(|(id, about)| {
                                                            Choice::new(id.clone(), id.clone()).note(about.clone())
                                                        })
                                                        .collect::<Vec<_>>()
                                                })
                                            })
                                            .value(current)
                                            .on_change(move |id: &SharedString| {
                                                let profile = id.to_string();
                                                voice.switch(SLOT, move |app| {
                                                    api::speak_with(app, SpeechOutputSource::Service { profile })
                                                });
                                            }),
                                    )
                                    .child(when(
                                        move || !current.get().is_empty(),
                                        move || {
                                            icon_button()
                                                .icon(Icon::Trash2)
                                                .label("删除这个兼容语音")
                                                .danger(true)
                                                .disabled(move || voice.switching.with(Option::is_some))
                                                .on_press(move || {
                                                    delete_profile(voice, current.get_untracked().to_string());
                                                })
                                        },
                                    )),
                            ),
                    )
                    .child(when(
                        move || !current.get().is_empty(),
                        move || {
                            setting_row().title("语音密钥").stacked(true).child(
                                secret_field()
                                    .target(move || SharedString::from(format!("tts:{}", current.get())))
                                    .label("语音密钥")
                                    .placeholder("输入语音服务 API 密钥"),
                            )
                        },
                    ))
            },
        ))
        .child(when(adding, move || {
            service::form(voice, ServiceKind::Speech, move || adding.set(false))
        }))
}

/// Deletes a service. Its key stays, for when it is put back.
fn delete_profile(voice: Voice, id: String) {
    voice.switch(SLOT, move |app| async move {
        let service = voice_commands::remove_speech_service(&app, id).await?;
        let text = if service.was_in_use {
            "已删除正在使用的服务，朗读已关闭。"
        } else {
            "已删除。"
        };
        Ok(Changed {
            removed: Some(Removed::Service(service)),
            ..Changed::new(text, Vec::new())
        })
    });
}

/// Where a waiting time counts.
const SCOPES: [(&str, &str); 3] = [("all", "所有任务"), ("skydive", "仅 SkyDive"), ("byok", "仅通用对话")];

fn channel(scope: &str) -> Option<&str> {
    (scope != "all").then_some(scope)
}

/// One of the waiting times, in the part of the settings `scope` names.
#[derive(Clone, Copy)]
struct Wait {
    id: &'static str,
    title: &'static str,
    restore: f64,
    get: fn(&EffectiveDelivery) -> u64,
    set: fn(&mut DeliveryPatch, Option<u64>),
    own: fn(&DeliveryPatch) -> Option<u64>,
}

const WAITS: [Wait; 4] = [
    Wait {
        id: "voice-first-pcm-timeout",
        title: "等待首段可播声音",
        restore: 15_000.0,
        get: |d| d.tts.first_pcm_timeout_ms,
        set: |p, ms| p.tts.get_or_insert_default().first_pcm_timeout_ms = ms,
        own: |p| p.tts.as_ref().and_then(|t| t.first_pcm_timeout_ms),
    },
    Wait {
        id: "voice-stream-idle-timeout",
        title: "等待下一段声音",
        restore: 10_000.0,
        get: |d| d.tts.stream_idle_timeout_ms,
        set: |p, ms| p.tts.get_or_insert_default().stream_idle_timeout_ms = ms,
        own: |p| p.tts.as_ref().and_then(|t| t.stream_idle_timeout_ms),
    },
    Wait {
        id: "voice-start-deadline",
        title: "排队到开播",
        restore: 60_000.0,
        get: |d| d.tts.start_deadline_ms,
        set: |p, ms| p.tts.get_or_insert_default().start_deadline_ms = ms,
        own: |p| p.tts.as_ref().and_then(|t| t.start_deadline_ms),
    },
    Wait {
        id: "voice-sync-hold-timeout",
        title: "音画同步等字",
        restore: 6_000.0,
        get: |d| d.sync_hold_timeout_ms,
        set: |p, ms| p.sync_hold_timeout_ms = ms,
        own: |p| p.sync_hold_timeout_ms,
    },
];

fn timeouts(store: Store) -> impl IntoElement {
    let scope = signal(SharedString::from("all"));
    let delivery = computed(move || {
        let scope = scope.get();
        store.snapshot.with(|s| effective(&s.config, channel(&scope)))
    });
    let own = computed(move || {
        let scope = scope.get();
        store.snapshot.with(|s| {
            s.config
                .channels
                .get(scope.as_str())
                .and_then(|c| c.delivery.as_ref())
                .is_some_and(|patch| WAITS.iter().any(|w| (w.own)(patch).is_some()))
        })
    });
    collapsible_section()
        .id("voice-tts-timeouts")
        .title("等待时间")
        .summary(store.setting(|c| {
            let tts = effective(c, None).tts;
            let ms = |ms: u64| {
                if ms == 0 {
                    "不限".to_owned()
                } else {
                    format!("{ms} ms")
                }
            };
            Some(
                format!(
                    "首段 {} · 续流 {} · 排队 {}",
                    ms(tts.first_pcm_timeout_ms),
                    ms(tts.stream_idle_timeout_ms),
                    ms(tts.start_deadline_ms)
                )
                .into(),
            )
        }))
        .child(
            setting_row().id("voice-tts-timeout-scope").title("作用范围").child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        segmented()
                            .label("作用范围")
                            .options(Choice::list(&SCOPES))
                            .value(scope)
                            .on_change(move |s: &SharedString| scope.set(s.clone())),
                    )
                    .child(when(own, move || {
                        button().label("沿用通用设置").small(true).on_press(move || {
                            let scope = scope.get_untracked();
                            store.set("voice-tts-timeout-scope", move |c| {
                                if let Some(own) = c.channels.get_mut(scope.as_str())
                                    && let Some(patch) = own.delivery.as_mut()
                                {
                                    for wait in WAITS {
                                        (wait.set)(patch, None);
                                    }
                                }
                            });
                        })
                    })),
            ),
        )
        .child(WAITS.map(|wait| wait_row(store, wait, scope, delivery)))
}

fn wait_row(
    store: Store,
    wait: Wait,
    scope: Signal<SharedString>,
    delivery: Memo<EffectiveDelivery>,
) -> SettingRowElement {
    setting_row().id(wait.id).title(wait.title).child(
        number_field()
            .label(wait.title)
            .unit("ms")
            .step(500.0)
            .max(3_600_000.0)
            .zero_label(SharedString::from("不限"))
            .restore(wait.restore)
            .value(move || delivery.with(|d| (wait.get)(d)) as f64)
            .on_change(move |ms: &f64| {
                let ms = *ms as u64;
                let scope = scope.get_untracked();
                store.change(wait.id, move |c| {
                    let patch = match channel(&scope) {
                        None => &mut c.delivery,
                        Some(channel) => c
                            .channels
                            .entry(channel.to_owned())
                            .or_default()
                            .delivery
                            .get_or_insert_default(),
                    };
                    (wait.set)(patch, Some(ms));
                    let set = c.resolve_delivery(channel(&scope), None, false).map(|r| r.effective);
                    match set {
                        Ok(_) => Ok(()),
                        Err(_) => Err("「音画同步等字」不能长于「排队到开播」。".to_owned()),
                    }
                });
            }),
    )
}

fn queue(store: Store) -> impl IntoElement {
    let delivery = store.setting(|c| effective(c, None));
    collapsible_section()
        .id("voice-tts-queue")
        .title("进度队列、缓冲与容量")
        .summary(move || {
            let tts = delivery.get().tts;
            Some(
                format!(
                    "并发 {} 路 · 预缓冲 {} ms · 每路缓冲 {} ms",
                    tts.synthesis_parallelism, tts.prebuffer_ms, tts.buffered_ms_per_job
                )
                .into(),
            )
        })
        .child(
            setting_row().id("voice-tts-backlog").title("待播普通进度处理").child(
                segmented()
                    .label("待播普通进度处理")
                    .options(Choice::list(&[
                        ("supersede_progress", "仅保留最新进度"),
                        ("queue", "按顺序播报"),
                    ]))
                    .value(move || delivery.with(|d| name_of(&d.backlog)))
                    .on_change(move |name: &SharedString| {
                        let name = name.clone();
                        store.change("voice-tts-backlog", move |c| {
                            c.delivery.backlog = Some(value_named(&name)?);
                            Ok(())
                        });
                    }),
            ),
        )
        .child(
            setting_row().id("voice-tts-label-readout").title("朗读标注标签").child(
                toggle()
                    .label("朗读标注标签")
                    .on(move || delivery.with(|d| d.label_readout))
                    .on_change(move |on: &bool| {
                        let on = *on;
                        store.set("voice-tts-label-readout", move |c| {
                            c.delivery.label_readout = Some(on);
                        });
                    }),
            ),
        )
        .child(
            setting_row().id("voice-tts-parallelism").title("合成并发路数").child(
                number_field()
                    .label("合成并发路数")
                    .unit("路")
                    .min(1.0)
                    .max(16.0)
                    .value(move || delivery.with(|d| d.tts.synthesis_parallelism) as f64)
                    .on_change(move |n: &f64| {
                        let n = *n as usize;
                        store.set("voice-tts-parallelism", move |c| {
                            c.delivery.tts.get_or_insert_default().synthesis_parallelism = Some(n);
                        });
                    }),
            ),
        )
        .child(
            setting_row().id("voice-tts-prebuffer").title("起播预缓冲").child(
                number_field()
                    .label("起播预缓冲")
                    .unit("ms")
                    .step(10.0)
                    .max(move || Some(delivery.with(|d| d.tts.buffered_ms_per_job) as f64))
                    .value(move || delivery.with(|d| d.tts.prebuffer_ms) as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.set("voice-tts-prebuffer", move |c| {
                            c.delivery.tts.get_or_insert_default().prebuffer_ms = Some(ms);
                        });
                    }),
            ),
        )
        .child(
            setting_row().id("voice-tts-buffer").title("每路缓冲").child(
                number_field()
                    .label("每路缓冲")
                    .unit("ms")
                    .step(20.0)
                    .min(move || delivery.with(|d| d.tts.prebuffer_ms).max(1) as f64)
                    .max(60_000.0)
                    .value(move || delivery.with(|d| d.tts.buffered_ms_per_job) as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.set("voice-tts-buffer", move |c| {
                            c.delivery.tts.get_or_insert_default().buffered_ms_per_job = Some(ms);
                        });
                    }),
            ),
        )
        .child(
            setting_row().id("voice-tts-privacy").title("消息隐私与脱敏").child(
                button()
                    .label("前往插件授权")
                    .small(true)
                    .on_press(move || store.nav.go(Page::Plugins)),
            ),
        )
}
