//! The microphones and speakers there are, trying them, and choosing one.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use kiki_desktop_core::{DesktopApp, commands};
use nsh_core::prelude::*;

use super::Voice;
use crate::{
    store::Store,
    theme,
    ui::{Choice, button, select},
};

const DEFAULT: &str = "default";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Microphone,
    Speaker,
    /// What a speaker plays, listened to.
    Playing,
}

#[derive(Clone, Debug, PartialEq)]
struct Device {
    id: String,
    label: String,
    kind: &'static str,
}

/// The audio devices, without the entry that stands for the system's default.
#[derive(Clone, Debug, PartialEq)]
pub struct Devices {
    all: Vec<Device>,
    default_input: Option<String>,
    default_output: Option<String>,
}

impl Kind {
    const fn id(self) -> &'static str {
        match self {
            Kind::Microphone => "input",
            Kind::Speaker => "output",
            Kind::Playing => "loopback",
        }
    }
}

pub fn load(store: Store) -> Resource<Devices, SharedString> {
    resource(
        || Some(()),
        move |(), _| {
            let load = store.call(|_| commands::list_audio_devices());
            async move {
                let found = load.await.map_err(SharedString::from)?;
                let all = found
                    .devices
                    .into_iter()
                    .filter(|d| d.id != DEFAULT)
                    .filter_map(|d| {
                        let kind = [Kind::Microphone, Kind::Speaker, Kind::Playing]
                            .into_iter()
                            .find(|kind| kind.id() == d.kind)?;
                        Some(Device {
                            id: d.id,
                            label: d.label,
                            kind: kind.id(),
                        })
                    })
                    .collect();
                Ok(Devices {
                    all,
                    default_input: found.default_input_device_name,
                    default_output: found.default_output_device_name,
                })
            }
        },
    )
}

/// The choices of a device select. One that is saved but not there stays, so
/// the select never shows another than the one in use.
fn choices(devices: Option<&Devices>, kind: Kind, saved: &str) -> Vec<Choice> {
    let default = devices.and_then(|d| match kind {
        Kind::Microphone => d.default_input.as_deref(),
        Kind::Speaker | Kind::Playing => d.default_output.as_deref(),
    });
    let mut choices = vec![Choice::new(
        DEFAULT,
        match (default, kind) {
            (Some(name), _) => format!("系统默认（{name}）"),
            (None, Kind::Microphone) => "系统默认麦克风".to_owned(),
            (None, _) => "系统默认扬声器".to_owned(),
        },
    )];
    if let Some(devices) = devices {
        choices.extend(
            devices
                .all
                .iter()
                .filter(|d| d.kind == kind.id())
                .map(|d| Choice::new(d.id.clone(), d.label.clone())),
        );
        if !choices.iter().any(|c| c.value == *saved) {
            // Saved by its name rather than its id, or unplugged.
            let named = devices.all.iter().any(|d| d.kind == kind.id() && d.label == saved);
            let label = if named {
                saved.to_owned()
            } else {
                format!("{saved}（未连接）")
            };
            choices.push(Choice::new(saved.to_owned(), label));
        }
    }
    choices
}

pub fn device_select(
    voice: Voice,
    label: &'static str,
    kind: Kind,
    saved: Memo<SharedString>,
    choose: impl Fn(SharedString) + 'static,
) -> impl IntoElement {
    let value = computed(move || {
        let saved = saved.get();
        if saved.is_empty() {
            SharedString::from(DEFAULT)
        } else {
            saved
        }
    });
    select()
        .label(label)
        .width(260.0)
        .options(move || voice.devices.with(|devices| choices(devices, kind, &value.get())))
        .value(value)
        .on_change(move |device: &SharedString| choose(device.clone()))
}

/// The microphone the test should be on: the backend is brought to it one
/// request after another, so the last one asked for wins.
#[derive(Default)]
struct Wanted {
    microphone: Mutex<Option<String>>,
    turn: tokio::sync::Mutex<()>,
}

impl Wanted {
    async fn reach(&self, app: &DesktopApp) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        let wanted = self.microphone.lock().map_err(|e| e.to_string())?.clone();
        let Some(device) = wanted else {
            commands::stop_mic_level_test(app).await;
            return Ok(());
        };
        let started = commands::start_mic_level_test(app, Some(device)).await;
        if started.ok {
            Ok(())
        } else {
            Err(started.error.unwrap_or_else(|| "无法打开所选麦克风。".to_owned()))
        }
    }
}

/// Trying the microphone and the speaker.
#[derive(Clone, Copy)]
pub struct Sound {
    store: Store,
    /// The page: its tabs come and go while an answer is awaited.
    owner: Owner,
    wanted: Stored<Arc<Wanted>>,
    /// The microphone is measured, or about to be.
    pub listening: Signal<bool>,
    pub mic_error: Signal<Option<SharedString>>,
    pub playing: Signal<bool>,
    stopped: Stored<Arc<AtomicBool>>,
    /// How the last try of the speaker went.
    pub played: Signal<Option<Result<SharedString, SharedString>>>,
}

impl Sound {
    pub fn new(store: Store) -> Self {
        let sound = Self {
            store,
            owner: Owner::current(),
            wanted: stored(Arc::default()),
            listening: signal(false),
            mic_error: signal(None),
            playing: signal(false),
            stopped: stored(Arc::default()),
            played: signal(None),
        };
        effect(move || {
            let failed = store
                .mic_level
                .with(|l| l.as_ref().filter(|l| !l.active).and_then(|l| l.error.clone()));
            if let Some(error) = failed
                && sound.listening.get_untracked()
            {
                sound.want(None);
                sound.mic_error.set(Some(error.into()));
            }
        });
        sound
    }

    fn spawn(&self, work: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(work);
        });
    }

    /// Asks for `microphone` to be measured, or for none.
    fn want(&self, microphone: Option<String>) {
        let sound = *self;
        self.listening.set(microphone.is_some());
        self.mic_error.set(None);
        let wanted = self.wanted.with(|w| Arc::clone(w));
        if let Ok(mut slot) = wanted.microphone.lock() {
            *slot = microphone;
        }
        let done = self.store.call(move |app| async move { wanted.reach(&app).await });
        self.spawn(async move {
            if let Err(message) = done.await
                && sound.listening.get_untracked()
            {
                sound.listening.set(false);
                sound.mic_error.set(Some(message.into()));
            }
        });
    }

    pub fn listen(&self, microphone: &SharedString) {
        self.want(Some(microphone.to_string()));
    }

    pub fn stop_listening(&self) {
        self.want(None);
    }

    /// Speaks a sentence through `speaker`, with what the settings have speak.
    pub fn play(&self, speaker: SharedString) {
        if self.playing.get_untracked() {
            return;
        }
        let sound = *self;
        self.playing.set(true);
        self.played.set(None);
        let stopped = Arc::new(AtomicBool::new(false));
        self.stopped.replace(stopped.clone());
        let stop = stopped.clone();
        let done = self.store.call_saved(move |app| async move {
            if stop.load(Ordering::SeqCst) {
                return Err("已停止试听。".to_owned());
            }
            let device = Some(speaker.to_string()).filter(|d| !d.is_empty());
            Ok(commands::preview_voice(&app, None, device).await)
        });
        self.spawn(async move {
            let done = done.await;
            sound.playing.set(false);
            sound.played.set(Some(match done {
                _ if stopped.load(Ordering::SeqCst) => Ok("已停止试听。".into()),
                Ok(receipt) if receipt.ok => Ok(receipt.detail.unwrap_or_else(|| "试听完成。".to_owned()).into()),
                Ok(receipt) => Err(receipt.detail.unwrap_or_else(|| "试听没有播放出来。".to_owned()).into()),
                Err(message) => Err(message.into()),
            }));
        });
    }

    pub fn stop_playing(&self) {
        self.stopped.with(|s| s.store(true, Ordering::SeqCst));
        self.store
            .run(|app| async move { Ok(commands::stop_voice_preview(&app)) });
    }

    /// Lets go of the microphone and the speaker, if this page has them.
    pub fn release(&self) {
        if self.listening.get_untracked() {
            self.stop_listening();
        }
        if self.playing.get_untracked() {
            self.stop_playing();
        }
    }
}

/// Starts and stops measuring the microphone in use.
pub fn listen_button(voice: Voice, microphone: Memo<SharedString>) -> impl IntoElement {
    let sound = voice.sound;
    // Another microphone chosen while one is measured.
    let measured = stored(microphone.get_untracked());
    effect(move || {
        let microphone = microphone.get();
        if measured.replace(microphone.clone()) != microphone && sound.listening.get_untracked() {
            sound.listen(&microphone);
        }
    });
    button()
        .label(move || {
            if sound.listening.get() {
                "停止试音"
            } else {
                "试音"
            }
        })
        .small(true)
        .on_press(move || {
            if sound.listening.get_untracked() {
                sound.stop_listening();
            } else {
                sound.listen(&microphone.get_untracked());
            }
        })
}

/// What the microphone hears, while it is measured.
pub fn level(voice: Voice) -> impl IntoElement {
    let sound = voice.sound;
    let heard = computed(move || {
        voice.store.mic_level.with(|l| {
            l.as_ref()
                .filter(|l| l.active)
                .map_or((0.0, 0.0), |l| (l.level.clamp(0.0, 1.0), l.peak.clamp(0.0, 1.0)))
        })
    });
    when(sound.listening, move || {
        view()
            .gap(px(6.0))
            .child(
                view()
                    .flex_row()
                    .justify_between()
                    .child(
                        text("麦克风实时输入电平")
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY),
                    )
                    .child(
                        text(move || {
                            let (level, peak) = heard.get();
                            format!("当前 {:.0}% · 峰值 {:.0}%", level * 100.0, peak * 100.0)
                        })
                        .text_size(px(12.0))
                        .text_color(theme::INK_SECONDARY),
                    ),
            )
            .child(
                view()
                    .h(px(6.0))
                    .rounded_full()
                    .overflow_hidden()
                    .bg(theme::WASH_STRONG)
                    .child(
                        view()
                            .absolute()
                            .left_0()
                            .top_0()
                            .h(px(6.0))
                            .w(move || relative(heard.get().0))
                            .rounded_full()
                            .bg(theme::OK),
                    )
                    .child(
                        view()
                            .absolute()
                            .top_0()
                            .left(move || relative(heard.get().1.min(0.99)))
                            .w(px(2.0))
                            .h(px(6.0))
                            .bg(theme::INK_SECONDARY),
                    ),
            )
    })
}

/// Tries the speaker with the voice in use, and stops it.
pub fn play_button(voice: Voice, speaker: Memo<SharedString>) -> impl IntoElement {
    let sound = voice.sound;
    button()
        .label(move || if sound.playing.get() { "停止试听" } else { "试听" })
        .small(true)
        .on_press(move || {
            if sound.playing.get_untracked() {
                sound.stop_playing();
            } else {
                sound.play(speaker.get_untracked());
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Devices {
        let device = |id: &str, label: &str, kind: Kind| Device {
            id: id.to_owned(),
            label: label.to_owned(),
            kind: kind.id(),
        };
        Devices {
            all: vec![
                device("m1", "内置麦克风", Kind::Microphone),
                device("s1", "耳机", Kind::Speaker),
            ],
            default_input: Some("内置麦克风".to_owned()),
            default_output: None,
        }
    }

    fn labels(choices: &[Choice]) -> Vec<&str> {
        choices.iter().map(|c| c.label.as_str()).collect()
    }

    #[test]
    fn a_device_select_offers_its_own_kind() {
        let found = devices();
        assert_eq!(
            labels(&choices(Some(&found), Kind::Microphone, "default")),
            ["系统默认（内置麦克风）", "内置麦克风"]
        );
        assert_eq!(
            labels(&choices(Some(&found), Kind::Speaker, "s1")),
            ["系统默认扬声器", "耳机"]
        );
    }

    #[test]
    fn a_saved_device_that_is_gone_still_shows() {
        let shown = choices(Some(&devices()), Kind::Microphone, "usb-mic");
        assert_eq!(labels(&shown)[2], "usb-mic（未连接）");
        // Not before the devices are known.
        assert_eq!(choices(None, Kind::Microphone, "usb-mic").len(), 1);
    }
}
