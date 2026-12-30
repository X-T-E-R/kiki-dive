//! 输入与唤醒: what recognizes speech, the microphone, and the words that wake
//! the assistant.

use kiki_dive_contract::{
    DuplexMode, EffectiveAudioInput, MAX_OPUS_BITRATE_BPS, MIN_OPUS_BITRATE_BPS, MicMode,
    voice_hub::{MicRoute, PackageRef, VoiceBinding, VoiceSlot},
};
use kiki_dive_runtime::{config::AppConfig, models::CapabilityRole};
use kiki_desktop_core::voice_commands::{self, SpeechInputSource, SpeechTiming};
use nsh_core::prelude::*;

use super::{
    Source, Voice, api,
    devices::{self, Kind},
    editor, model_row, models, offered, residency,
    service::{self, ServiceKind},
    service_of, undo,
};
use crate::{
    setting,
    settings::bound::{name_of, number_row, value_named},
    store::Store,
    theme,
    ui::{
        ButtonTone, Choice, Icon, Tone, badge, button, cell, collapsible_section, icon, notice, number_field,
        secret_field, segmented, select, setting_row, settings_group, shortcut_field, text_field, toggle,
    },
};

const SLOT: VoiceSlot = VoiceSlot::Asr;

fn effective(config: &AppConfig) -> EffectiveAudioInput {
    config
        .resolve_audio_input(None, None, true)
        .map(|resolved| resolved.effective)
        .unwrap_or_default()
}

pub fn tab(voice: Voice) -> impl IntoElement {
    let source = computed(move || voice.source(SLOT));
    view()
        .gap(px(18.0))
        .child(recognition(voice, source))
        .child(when(
            move || source.get().custom().is_some(),
            move || editor::editor(voice, SLOT, "voice-custom-asr-editor"),
        ))
        .child(undo(voice, |removed| removed.slot() == Some(SLOT)))
        .child(microphone(voice))
        .child(wake(voice, source))
        .child(ends(voice.store))
        .child(half_duplex(voice.store))
}

fn recognition(voice: Voice, source: Memo<Source>) -> impl IntoElement {
    settings_group()
        .title("语音识别（ASR）")
        .child(
            setting_row()
                .id("voice-asr-source")
                .title("识别来源")
                .note(move || {
                    voice.progress(SLOT).or_else(|| {
                        let waits = match source.get() {
                            used if used == voice.used(SLOT) => return None,
                            Source::Model => "选择一个模型后生效。",
                            Source::Script | Source::Http => "填写并保存下方配置后生效。",
                            Source::Service => "选择或添加一个服务后生效。",
                            _ => return None,
                        };
                        Some(waits.into())
                    })
                })
                .error(move || voice.failure(SLOT))
                .child(
                    select()
                        .label("识别来源")
                        .width(220.0)
                        .disabled(move || voice.switching.with(Option::is_some))
                        .options(offered(&[
                            (Source::Model, "本地模型（下载中心）"),
                            (Source::Script, "自定义脚本"),
                            (Source::Http, "自定义 HTTP API"),
                            (Source::Native, "引擎原音（直通不转写）"),
                            (Source::Service, "兼容识别服务"),
                            (Source::Off, "关闭"),
                        ]))
                        .value(move || SharedString::from(source.get().id()))
                        .on_change(move |id: &SharedString| {
                            if let Some(source) = Source::named(id) {
                                voice.choose(SLOT, source);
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
                        "voice-asr-model",
                        "当前本地识别模型",
                        "选择已安装识别模型",
                        SLOT,
                    ))
                    .child(refiner(voice))
            },
        ))
        .child(when(
            move || {
                matches!(
                    voice.bound(SLOT),
                    VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
                )
            },
            move || view().child(mic_route(voice)).child(residency(voice, SLOT)),
        ))
        .child(when(move || source.get() == Source::Service, move || services(voice)))
}

fn refiner(voice: Voice) -> impl IntoElement {
    const REFINER: VoiceSlot = VoiceSlot::Refiner;
    setting_row()
        .id("voice-asr-refiner")
        .title("二遍精修模型（可选）")
        .note(move || voice.progress(REFINER))
        .error(move || voice.failure(REFINER))
        .child(
            select()
                .label("二遍精修模型")
                .width(260.0)
                .disabled(move || voice.switching.with(Option::is_some))
                .options(move || {
                    let mut choices = vec![Choice::new("", "不启用二遍精修")];
                    choices.extend(models::installed_choices(voice, REFINER));
                    choices
                })
                .value(move || match voice.bound(REFINER) {
                    VoiceBinding::Package { package, .. } => package.canonical_key().into(),
                    _ => SharedString::default(),
                })
                .on_change(move |key: &SharedString| match PackageRef::parse_canonical_key(key) {
                    Some(package) => voice.select_package(REFINER, &package),
                    None => voice.select(REFINER, VoiceBinding::Disabled),
                }),
        )
}

fn mic_route(voice: Voice) -> impl IntoElement {
    let route = voice.store.setting(|c| match SpeechInputSource::of(c) {
        SpeechInputSource::VoiceHub { mic_route, .. } => name_of(&mic_route),
        _ => SharedString::default(),
    });
    setting_row().id("voice-mic-route").title("麦克风上行路由").child(
        segmented()
            .label("麦克风上行路由")
            .disabled(move || voice.switching.with(Option::is_some))
            .options(Choice::list(&[
                ("speechText", "识别转写文字"),
                ("engineAudio", "引擎原音上行"),
            ]))
            .value(route)
            .on_change(move |route: &SharedString| {
                let mic_route = if *route == "engineAudio" {
                    MicRoute::EngineAudio
                } else {
                    MicRoute::SpeechText
                };
                let binding = untracked(|| voice.bound(SLOT));
                voice.switch(SLOT, move |app| {
                    api::listen_with(app, SpeechInputSource::VoiceHub { binding, mic_route })
                });
            }),
    )
}

fn services(voice: Voice) -> impl IntoElement {
    let store = voice.store;
    let known = store.setting(|c| service::providers(c, CapabilityRole::Speech));
    let current = store.setting(|c| {
        service_of(c, SLOT)
            .filter(|id| c.providers.contains_key(id))
            .map(SharedString::from)
            .unwrap_or_default()
    });
    let adding = signal(known.with_untracked(Vec::is_empty));
    view()
        .child(when(
            move || !known.with(Vec::is_empty),
            move || {
                view()
                    .child(
                        setting_row().id("voice-asr-service").title("兼容识别服务").child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    select()
                                        .label("兼容识别服务")
                                        .width(260.0)
                                        .placeholder("选择识别服务")
                                        .disabled(move || voice.switching.with(Option::is_some))
                                        .options(known)
                                        .value(current)
                                        .on_change(move |id: &SharedString| {
                                            let id = id.to_string();
                                            voice.switch(SLOT, move |app| {
                                                api::listen_with(app, SpeechInputSource::Provider { id })
                                            });
                                        }),
                                )
                                .child(when(
                                    move || !adding.get(),
                                    move || {
                                        button()
                                            .label("添加识别服务")
                                            .icon(Icon::Plus)
                                            .small(true)
                                            .on_press(move || adding.set(true))
                                    },
                                )),
                        ),
                    )
                    .child(when(
                        move || !current.with(|c| c.is_empty()),
                        move || {
                            setting_row().title("服务密钥").stacked(true).child(
                                secret_field()
                                    .target(move || SharedString::from(format!("provider:{}", current.get())))
                                    .label("识别服务密钥"),
                            )
                        },
                    ))
            },
        ))
        .child(when(adding, move || {
            service::form(voice, ServiceKind::Recognition, move || adding.set(false))
        }))
}

/// The keys of a shortcut, whatever order and case they are written in.
fn keys(shortcut: &str) -> Vec<String> {
    let mut keys: Vec<String> = shortcut
        .split('+')
        .map(|key| key.trim().to_lowercase())
        .filter(|key| !key.is_empty())
        .collect();
    keys.sort();
    keys
}

/// The shortcut of the assistant's own that `shortcut` is, if any.
fn taken(config: &AppConfig, shortcut: &str) -> Option<&'static str> {
    let hotkeys = &config.ui.hotkeys;
    let wanted = keys(shortcut);
    [
        ("唤起助手", &hotkeys.summon),
        ("人工接管", &hotkeys.takeover),
        ("急停", &hotkeys.estop),
    ]
    .into_iter()
    .find(|(_, other)| !wanted.is_empty() && keys(other) == wanted)
    .map(|(name, _)| name)
}

fn microphone(voice: Voice) -> impl IntoElement {
    const DEVICE: &str = "voice-mic-device";
    const MODE: &str = "voice-mic-mode";
    const SHORTCUT: &str = "voice-ptt-shortcut";
    const DUPLEX: &str = "voice-duplex";
    const BARGE_IN: &str = "voice-barge-in";
    const SHARED: &str = "voice-system-audio";
    const PLAYING: &str = "voice-system-device";
    let store = voice.store;
    let input = store.setting(effective);
    let microphone = computed(move || input.with(|i| SharedString::from(i.mic_device.clone())));
    let playing = computed(move || input.with(|i| SharedString::from(i.system_device.clone())));
    let mode = computed(move || input.with(|i| i.mic_mode));
    let full = computed(move || input.with(|i| i.duplex.mode == DuplexMode::AecDuplex));
    let shares = computed(move || input.with(|i| i.system_audio));
    settings_group()
        .title("麦克风")
        .child(
            setting_row()
                .id(DEVICE)
                .title("麦克风")
                .note(move || {
                    voice.sound.listening.get().then(|| {
                        let name = store
                            .mic_level
                            .with(|l| l.as_ref().and_then(|l| l.device_name.clone()))
                            .unwrap_or_else(|| "系统默认麦克风".to_owned());
                        format!("正在采集 {name}").into()
                    })
                })
                .error(move || voice.sound.mic_error.get().or_else(|| voice.devices.error()))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(devices::device_select(
                            voice,
                            "麦克风",
                            Kind::Microphone,
                            microphone,
                            move |device| {
                                store.set(DEVICE, move |c| {
                                    c.audio_input.mic_device = Some(device.to_string());
                                });
                            },
                        ))
                        .child(devices::listen_button(voice, microphone)),
                ),
        )
        .child(when(voice.sound.listening, move || cell().child(devices::level(voice))))
        .child(
            setting_row()
                .id(MODE)
                .title("麦克风输入方式")
                .badge(view().child(when(
                    move || mode.get() == MicMode::Off && shares.get(),
                    || badge().label("仅共享系统声音").tone(Tone::Teal),
                )))
                .child(
                    segmented()
                        .label("麦克风输入方式")
                        .options(Choice::list(&[
                            ("off", "关闭"),
                            ("ptt", "按住说话"),
                            ("continuous", "持续开启"),
                        ]))
                        .value(move || name_of(&mode.get()))
                        .on_change(move |name: &SharedString| {
                            let name = name.clone();
                            store.change(MODE, move |c| {
                                c.audio_input.mic_mode = Some(value_named(&name)?);
                                Ok(())
                            });
                        }),
                ),
        )
        .child(when(
            move || mode.get() == MicMode::Ptt,
            move || {
                setting_row()
                    .id(SHORTCUT)
                    .title("按住说话快捷键")
                    .note(move || {
                        input
                            .with(|i| i.ptt_shortcut.trim().is_empty())
                            .then(|| "录入组合键后才能按住说话。".into())
                    })
                    .child(
                        shortcut_field()
                            .label("按住说话快捷键")
                            .clearable(true)
                            .value(move || input.with(|i| SharedString::from(i.ptt_shortcut.clone())))
                            .on_change(move |shortcut: &SharedString| {
                                let shortcut = shortcut.to_string();
                                store.change(SHORTCUT, move |c| match taken(c, &shortcut) {
                                    Some(name) => Err(format!("与「{name}」快捷键冲突，请改用其他组合键。")),
                                    None => {
                                        c.audio_input.ptt_shortcut = Some(shortcut.clone());
                                        Ok(())
                                    }
                                });
                            }),
                    )
            },
        ))
        .child(
            setting_row()
                .id(DUPLEX)
                .title("AI 说话期间保持麦克风常开（全双工）")
                .note(Some(SharedString::from("外放有回声或啸叫时，可关闭改为半双工。")))
                .badge(
                    badge()
                        .label(move || {
                            if full.get() {
                                "全双工直通"
                            } else {
                                "半双工封麦"
                            }
                        })
                        .tone(move || if full.get() { Tone::Ok } else { Tone::Warn }),
                )
                .child(
                    toggle()
                        .label("AI 说话期间保持麦克风常开（全双工）")
                        .on(full)
                        .on_change(move |on: &bool| {
                            let mode = if *on { DuplexMode::AecDuplex } else { DuplexMode::Gate };
                            store.set(DUPLEX, move |c| {
                                c.audio_input.duplex.get_or_insert_default().mode = Some(mode);
                            });
                        }),
                ),
        )
        .child(
            setting_row().id(BARGE_IN).title("随时开口打断").child(
                toggle()
                    .label("随时开口打断")
                    .on(move || input.with(|i| i.duplex.barge_in))
                    .on_change(move |on: &bool| {
                        let on = *on;
                        store.set(BARGE_IN, move |c| {
                            c.audio_input.duplex.get_or_insert_default().barge_in = Some(on);
                        });
                    }),
            ),
        )
        .child(setting_row().id(SHARED).title("共享系统声音").child(
            toggle().label("共享系统声音").on(shares).on_change(move |on: &bool| {
                let on = *on;
                store.set(SHARED, move |c| c.audio_input.system_audio = Some(on));
            }),
        ))
        .child(when(shares, move || {
            setting_row()
                .id(PLAYING)
                .title("系统声音来源")
                .child(devices::device_select(
                    voice,
                    "系统声音来源",
                    Kind::Playing,
                    playing,
                    move |device| {
                        store.set(PLAYING, move |c| {
                            c.audio_input.system_device = Some(device.to_string());
                        });
                    },
                ))
        }))
}

/// Whether what recognizes speech runs on this computer, which waking needs.
fn recognized_here(voice: Voice, source: Source) -> bool {
    match source {
        Source::Model | Source::Script => true,
        // The runtime knows where the requests go.
        Source::Http => voice
            .slot_state(SLOT)
            .and_then(|s| s.error)
            .is_none_or(|e| e.code != "wake_requires_local_asr"),
        Source::Service => voice.store.snapshot.with(|s| {
            service_of(&s.config, SLOT)
                .and_then(|id| s.config.providers.get(&id)?.endpoint.as_deref())
                .is_some_and(service::is_local)
        }),
        _ => false,
    }
}

fn wake(voice: Voice, source: Memo<Source>) -> impl IntoElement {
    const ENABLED: &str = "voice-wake-enabled";
    const WORDS: &str = "voice-wake-words";
    let store = voice.store;
    let on = store.setting(|c| c.control.wake_enabled);
    let words = store.setting(|c| c.control.wake_words.clone());
    let deaf = computed(move || on.get() && !recognized_here(voice, source.get()));
    // What it is being switched to.
    let wanted = signal(None::<bool>);
    let error = signal(None::<SharedString>);
    let switch = move |enabled: bool| {
        if wanted.with_untracked(Option::is_some) {
            return;
        }
        wanted.set(Some(enabled));
        error.set(None);
        let words = words.get_untracked();
        let done = store.call(move |app| async move { voice_commands::set_wake_words(&app, enabled, words).await });
        // What was pressed may be gone before the answer is here, and so may the page.
        store.task(async move {
            let done = done.await;
            let gone = wanted.try_get().is_none();
            match done {
                Ok(receipt) => store.take_receipt(receipt),
                Err(message) if gone => store.fail(message),
                Err(message) => error.set(Some(message.into())),
            }
            if !gone {
                wanted.set(None);
            }
        });
    };
    let typed = signal(SharedString::default());
    let add = move || {
        let word = typed.get_untracked().trim().to_owned();
        typed.set(SharedString::default());
        if !word.is_empty() {
            error.set(None);
            store.set(WORDS, move |c| {
                if !c.control.wake_words.contains(&word) {
                    c.control.wake_words.push(word.clone());
                }
            });
        }
    };
    settings_group()
        .title("唤醒词")
        .child(
            setting_row().id(ENABLED).title("启用唤醒词").error(error).child(
                toggle()
                    .label("启用唤醒词")
                    .on(move || wanted.get().unwrap_or_else(|| on.get()))
                    .disabled(move || wanted.with(Option::is_some))
                    .on_change(move |on: &bool| switch(*on)),
            ),
        )
        .child(when(deaf, move || {
            cell()
                .child(
                    notice()
                        .tone(Tone::Warn)
                        .title("唤醒词需要本地识别")
                        .note(Some(SharedString::from(
                            "当前的识别来源不在本机运行，开启唤醒词后麦克风不会响应。",
                        ))),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(
                            button()
                                .label("换成本地识别")
                                .small(true)
                                .busy(move || voice.switching.get() == Some(SLOT))
                                .on_press(move || {
                                    let installed = untracked(|| models::installed_choices(voice, SLOT));
                                    match installed
                                        .iter()
                                        .find(|c| !c.disabled)
                                        .and_then(|c| PackageRef::parse_canonical_key(&c.value))
                                    {
                                        Some(package) => voice.select_package(SLOT, &package),
                                        None => voice.goes_to_models(SLOT),
                                    }
                                }),
                        )
                        .child(
                            button()
                                .label("关闭唤醒词")
                                .small(true)
                                .busy(move || wanted.with(Option::is_some))
                                .on_press(move || switch(false)),
                        ),
                )
        }))
        .child(
            setting_row()
                .id(WORDS)
                .title("唤醒词列表")
                .stacked(true)
                .note(move || words.with(Vec::is_empty).then(|| "添加唤醒词后才能启用。".into()))
                .child(
                    view()
                        .gap(px(8.0))
                        .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
                            words,
                            |word: &String| word.clone(),
                            move |word, _| {
                                let word = word.get_untracked();
                                let gone = word.clone();
                                nsh_base::button()
                                    .accessibility_label(format!("移除 {word}"))
                                    .on_press(move || {
                                        let gone = gone.clone();
                                        store.set(WORDS, move |c| {
                                            c.control.wake_words.retain(|w| *w != gone);
                                            // Without one there is nothing to wake by.
                                            c.control.wake_enabled &= !c.control.wake_words.is_empty();
                                        });
                                    })
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .h(px(26.0))
                                    .px(px(9.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme::LINE_STRONG)
                                    .bg(theme::SURFACE_SUBTLE)
                                    .text_color(theme::INK_SECONDARY)
                                    .hover(|s| s.text_color(theme::DANGER))
                                    .child(text(word).text_size(px(12.0)))
                                    .child(icon(Icon::X, 11.0))
                            },
                        )))
                        .child(
                            view()
                                .flex_row()
                                .gap(px(8.0))
                                .child(
                                    view().flex_1().child(
                                        text_field()
                                            .label("新增唤醒词")
                                            .placeholder("输入唤醒词后回车")
                                            .immediate(true)
                                            .value(typed)
                                            .on_change(move |word: &SharedString| {
                                                typed.set(word.clone());
                                            })
                                            .on_submit(move |_: &SharedString| add()),
                                    ),
                                )
                                .child(
                                    button()
                                        .label("添加")
                                        .icon(Icon::Plus)
                                        .tone(ButtonTone::Secondary)
                                        .on_press(add),
                                ),
                        ),
                ),
        )
}

fn ends(store: Store) -> impl IntoElement {
    const EARLY: &str = "voice-early-asr";
    const SILENCE: &str = "voice-min-silence";
    const BITRATE: &str = "voice-opus-bitrate";
    let bitrate = store.setting(|c| effective(c).opus_bitrate_bps);
    let early = store.setting(|c| c.control.early_asr_ms);
    let silence = store.setting(|c| c.control.min_silence_ms);
    collapsible_section()
        .id("voice-endpointing")
        .title("说完判断与音频编码")
        .summary(move || {
            Some(
                format!(
                    "提前识别 {} ms · 最短静默 {} ms · 码率 {} bit/s",
                    early.get(),
                    silence.get(),
                    bitrate.get()
                )
                .into(),
            )
        })
        .child(
            setting_row().id(EARLY).title("提前识别起点").child(
                number_field()
                    .label("提前识别起点")
                    .unit("ms")
                    .step(10.0)
                    .max(60_000.0)
                    .value(move || early.get() as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.change(EARLY, move |c| {
                            c.control.early_asr_ms = ms;
                            SpeechTiming::of(c).check()
                        });
                    }),
            ),
        )
        .child(
            setting_row().id(SILENCE).title("最短静默时间").child(
                number_field()
                    .label("最短静默时间")
                    .unit("ms")
                    .step(50.0)
                    .max(60_000.0)
                    .value(move || silence.get() as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.change(SILENCE, move |c| {
                            c.control.min_silence_ms = ms;
                            SpeechTiming::of(c).check()
                        });
                    }),
            ),
        )
        .child(number_row(
            "voice-min-speech",
            "最短发声时间",
            setting!(control.min_speech_ms),
            |f| f.unit("ms").step(10.0).min(1.0).max(60_000.0),
        ))
        .child(
            setting_row().id(BITRATE).title("音频编码码率").child(
                number_field()
                    .label("音频编码码率")
                    .unit("bit/s")
                    .step(2_000.0)
                    .min(f64::from(MIN_OPUS_BITRATE_BPS))
                    .max(f64::from(MAX_OPUS_BITRATE_BPS))
                    .value(move || f64::from(bitrate.get()))
                    .on_change(move |bps: &f64| {
                        let bps = *bps as u32;
                        store.set(BITRATE, move |c| {
                            c.audio_input.opus_bitrate_bps = Some(bps);
                        });
                    }),
            ),
        )
}

fn half_duplex(store: Store) -> impl IntoElement {
    const TAIL: &str = "voice-echo-tail";
    const GATE: &str = "voice-gate-timeout";
    let duplex = store.setting(|c| effective(c).duplex);
    let full = computed(move || duplex.with(|d| d.mode == DuplexMode::AecDuplex));
    collapsible_section()
        .id("voice-half-duplex")
        .title("半双工外放防啸叫参数")
        .summary(move || {
            Some(if full.get() {
                "当前为全双工模式".into()
            } else {
                duplex.with(|d| format!("回声尾窗 {} ms · 封麦等待 {} ms", d.echo_tail_ms, d.gate_timeout_ms).into())
            })
        })
        .child(
            setting_row().id(TAIL).title("外放回声尾窗").disabled(full).child(
                number_field()
                    .label("外放回声尾窗")
                    .unit("ms")
                    .step(20.0)
                    .max(10_000.0)
                    .disabled(full)
                    .value(move || duplex.with(|d| d.echo_tail_ms) as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.set(TAIL, move |c| {
                            c.audio_input.duplex.get_or_insert_default().echo_tail_ms = Some(ms);
                        });
                    }),
            ),
        )
        .child(
            setting_row().id(GATE).title("外放封麦确认等待").disabled(full).child(
                number_field()
                    .label("外放封麦确认等待")
                    .unit("ms")
                    .step(100.0)
                    .max(60_000.0)
                    .disabled(full)
                    .value(move || duplex.with(|d| d.gate_timeout_ms) as f64)
                    .on_change(move |ms: &f64| {
                        let ms = *ms as u64;
                        store.set(GATE, move |c| {
                            c.audio_input.duplex.get_or_insert_default().gate_timeout_ms = Some(ms);
                        });
                    }),
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_is_the_same_in_any_order() {
        let config = AppConfig::default();
        assert_eq!(taken(&config, "shift + CTRL+space"), Some("唤起助手"));
        assert_eq!(taken(&config, "Alt+T"), Some("人工接管"));
        assert_eq!(taken(&config, "Ctrl+Space"), None);
        assert_eq!(taken(&config, ""), None);
    }
}
