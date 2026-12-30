//! 语音与辅助: what hears the user and what speaks to them, the models for it,
//! and what looks at pictures.

mod api;
mod devices;
mod editor;
mod input;
mod labels;
mod models;
mod service;
mod test_run;
mod tts;
mod vision;

use std::{collections::HashMap, sync::Arc};

use kiki_dive_contract::voice_hub::{
    CustomProviderKind, DownloadJob, MicRoute, PackageRef, SetVoiceResidencyRequest, VoiceBinding, VoiceInventory,
    VoiceResidencyAction, VoiceScope, VoiceSlot, VoiceSlotPhase, VoiceSlotState, VoiceState,
};
use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::{
    DesktopApp,
    voice_commands::{SpeechInputSource, SpeechOutputSource},
};
use nsh_core::prelude::*;

use self::{
    api::{Catalog, Changed, Removed},
    devices::{Devices, Sound},
    editor::Editor,
    labels::Picks,
    models::Browser,
    test_run::TestRun,
};
use super::super::page_title;
use crate::{
    nav::VoiceTab,
    store::{Problem, Store, store},
    theme,
    ui::{ButtonTone, Choice, Icon, Tone, badge, button, notice, number_field, segmented, setting_row},
};

/// Where speech is recognized, or where it is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(self) enum Source {
    /// A model on this computer.
    Model,
    Script,
    Http,
    /// The system's own voice.
    System,
    /// The conversation's engine hears the microphone itself.
    Native,
    /// A service that speaks OpenAI's protocol.
    Service,
    Off,
}

impl Source {
    const ALL: [Source; 7] = [
        Source::Model,
        Source::Script,
        Source::Http,
        Source::System,
        Source::Native,
        Source::Service,
        Source::Off,
    ];

    const fn id(self) -> &'static str {
        match self {
            Source::Model => "local_model",
            Source::Script => "custom_script",
            Source::Http => "custom_http",
            Source::System => "system_voice",
            Source::Native => "native_engine",
            Source::Service => "service",
            Source::Off => "disabled",
        }
    }

    fn named(id: &str) -> Option<Source> {
        Self::ALL.into_iter().find(|source| source.id() == id)
    }

    const fn custom(self) -> Option<CustomProviderKind> {
        match self {
            Source::Script => Some(CustomProviderKind::Script),
            Source::Http => Some(CustomProviderKind::Http),
            _ => None,
        }
    }

    /// What the settings use for `slot`.
    fn used(config: &AppConfig, inventory: Option<&VoiceInventory>, slot: VoiceSlot) -> Source {
        match bound(config, slot) {
            VoiceBinding::Package { .. } => Source::Model,
            VoiceBinding::Profile { profile_id } => {
                let http = inventory
                    .and_then(|i| i.providers.iter().find(|p| p.id == profile_id))
                    .is_some_and(|p| p.kind == CustomProviderKind::Http);
                if http { Source::Http } else { Source::Script }
            }
            VoiceBinding::SystemVoice { .. } => Source::System,
            VoiceBinding::NativeEngine => Source::Native,
            VoiceBinding::Disabled if service_of(config, slot).is_some() => Source::Service,
            VoiceBinding::Disabled => Source::Off,
        }
    }
}

/// What the settings have `slot` use, unless it is a service.
fn bound(config: &AppConfig, slot: VoiceSlot) -> VoiceBinding {
    match slot {
        VoiceSlot::Tts => match SpeechOutputSource::of(config) {
            SpeechOutputSource::VoiceHub { binding } => binding,
            SpeechOutputSource::SystemVoice { voice } => VoiceBinding::SystemVoice { voice },
            SpeechOutputSource::Off | SpeechOutputSource::Service { .. } => VoiceBinding::Disabled,
        },
        VoiceSlot::Asr => match SpeechInputSource::of(config) {
            SpeechInputSource::VoiceHub { binding, .. } => binding,
            SpeechInputSource::EngineAudio => VoiceBinding::NativeEngine,
            SpeechInputSource::Off | SpeechInputSource::Provider { .. } => VoiceBinding::Disabled,
        },
        VoiceSlot::Refiner => config.voice.desired_binding(VoiceScope::All, slot),
    }
}

/// The saved service `slot` uses.
fn service_of(config: &AppConfig, slot: VoiceSlot) -> Option<String> {
    match slot {
        VoiceSlot::Tts => match SpeechOutputSource::of(config) {
            SpeechOutputSource::Service { profile } => Some(profile),
            _ => None,
        },
        VoiceSlot::Asr => match SpeechInputSource::of(config) {
            SpeechInputSource::Provider { id } => Some(id),
            _ => None,
        },
        VoiceSlot::Refiner => None,
    }
}

/// How a slot's last change went.
#[derive(Clone, Debug, PartialEq)]
pub(self) struct Outcome {
    pub failed: bool,
    pub text: SharedString,
}

/// What the page's parts share. It outlives the tabs, so a draft and a running
/// change do too.
#[derive(Clone, Copy)]
pub(self) struct Voice {
    pub store: Store,
    owner: Owner,
    pub inventory: Resource<Arc<Catalog>, SharedString>,
    pub devices: Resource<Devices, SharedString>,
    pub sound: Sound,
    /// The voice runtime, as it last told or was asked.
    pub host: Signal<Option<Arc<VoiceState>>>,
    pub jobs: Signal<Vec<DownloadJob>>,
    /// The slot a change is under way for. One at a time: the backend makes
    /// them one after another, and each says what it changes from.
    pub switching: Signal<Option<VoiceSlot>>,
    pub outcomes: Signal<HashMap<VoiceSlot, Outcome>>,
    /// A source chosen that still needs a model or a provider before it is used.
    pub chosen: Signal<HashMap<VoiceSlot, Source>>,
    pub picks: Signal<HashMap<PackageRef, Picks>>,
    pub tests: Signal<HashMap<SharedString, TestRun>>,
    /// What was deleted last, to put back.
    pub removed: Signal<Option<Removed>>,
    restoring: Signal<bool>,
    pub tts: Editor,
    pub asr: Editor,
    pub browser: Browser,
}

impl Voice {
    fn new(store: Store) -> Self {
        let inventory = resource(
            move || Some(store.voice_inventory.get()),
            move |_, _| {
                let load = store.call(api::list_voice_models);
                async move { load.await.map(Arc::new).map_err(SharedString::from) }
            },
        );
        let voice = Self {
            store,
            owner: Owner::current(),
            inventory,
            devices: devices::load(store),
            sound: Sound::new(store),
            host: signal_with(None, SignalEquals::Never),
            jobs: signal(Vec::new()),
            switching: signal(None),
            outcomes: signal(HashMap::new()),
            chosen: signal(HashMap::new()),
            picks: signal(HashMap::new()),
            tests: signal(HashMap::new()),
            removed: signal(None),
            restoring: signal(false),
            tts: Editor::new(VoiceSlot::Tts),
            asr: Editor::new(VoiceSlot::Asr),
            browser: Browser::new(),
        };
        effect(move || {
            if let Some(inventory) = inventory.get() {
                voice.take_state(&inventory.state);
                for job in &inventory.jobs {
                    voice.take_job(job.clone());
                }
            }
        });
        effect(move || {
            if let Some(state) = store.voice_runtime.get() {
                voice.take_state(&state);
            }
        });
        effect(move || {
            if let Some(job) = store.voice_download.get() {
                voice.take_job(job);
            }
        });
        test_run::follow(voice);
        voice
    }

    /// Runs `work` for as long as the page is there, whichever tab is shown.
    pub fn spawn(&self, work: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(work);
        });
    }

    /// Takes `state` unless a newer one of the same runtime is known.
    fn take_state(&self, state: &VoiceState) {
        let stale = self.host.with_untracked(|known| {
            known
                .as_ref()
                .is_some_and(|k| k.host_id == state.host_id && k.revision > state.revision)
        });
        if !stale {
            self.host.set(Some(Arc::new(state.clone())));
        }
    }

    pub fn take_job(&self, job: DownloadJob) {
        self.jobs
            .update(|jobs| match jobs.iter_mut().find(|known| known.job_id == job.job_id) {
                Some(known) if known.seq > job.seq => {}
                Some(known) => *known = job,
                None => jobs.push(job),
            });
    }

    /// Reads the catalog again, if the page is still there to show it.
    pub fn look_again(&self) {
        if self.owner.is_live() {
            self.inventory.refetch();
        }
    }

    /// Reads the catalog as it is known now.
    pub fn known<R>(&self, f: impl FnOnce(Option<&VoiceInventory>) -> R) -> R {
        if !self.owner.is_live() {
            return f(None);
        }
        untracked(|| self.inventory.with(|i| f(i.map(|i| &***i))))
    }

    pub fn editor(&self, slot: VoiceSlot) -> Editor {
        if slot == VoiceSlot::Tts { self.tts } else { self.asr }
    }

    /// What the settings have `slot` use.
    pub fn bound(&self, slot: VoiceSlot) -> VoiceBinding {
        self.store.snapshot.with(|s| bound(&s.config, slot))
    }

    /// How the runtime is with what [`Self::bound`] tells.
    pub fn slot_state(&self, slot: VoiceSlot) -> Option<VoiceSlotState> {
        let bound = self.bound(slot);
        self.host.with(|host| {
            let mut states = host.as_ref()?.bindings.iter().filter(|b| b.slot == slot);
            // A choice made for one kind of task has its own.
            let own = states.clone().find(|b| b.desired == bound);
            own.or_else(|| states.find(|b| b.scope == VoiceScope::All)).cloned()
        })
    }

    pub fn used(&self, slot: VoiceSlot) -> Source {
        let inventory = self.inventory.get();
        self.store
            .snapshot
            .with(|s| Source::used(&s.config, inventory.as_deref().map(|i| &**i), slot))
    }

    /// What `slot` uses, or will once the choice begun is finished.
    pub fn source(&self, slot: VoiceSlot) -> Source {
        self.chosen
            .with(|c| c.get(&slot).copied())
            .unwrap_or_else(|| self.used(slot))
    }

    pub fn expect(&self, slot: VoiceSlot, source: Source) {
        self.outcomes.update(|o| {
            o.remove(&slot);
        });
        self.chosen.update(|c| {
            c.insert(slot, source);
        });
    }

    /// `slot` was changed by other means than [`Self::switch`].
    pub fn settled(&self, slot: VoiceSlot) {
        if !self.owner.is_live() {
            return;
        }
        self.chosen.update(|c| {
            c.remove(&slot);
        });
        self.outcomes.update(|o| {
            o.remove(&slot);
        });
    }

    /// Why the last change of `slot` failed, or why what it uses does not work.
    pub fn failure(&self, slot: VoiceSlot) -> Option<SharedString> {
        let change = self
            .outcomes
            .with(|o| o.get(&slot).filter(|o| o.failed).map(|o| o.text.clone()));
        change.or_else(|| {
            if self.bound(slot) == VoiceBinding::Disabled {
                return None;
            }
            let error = self.slot_state(slot)?.error?;
            Some(api::worded(&error).into())
        })
    }

    /// Why `engine` cannot run on this computer. Not for a missing runtime: the
    /// model says so itself, and offers it.
    pub fn cannot_run(&self, engine: &str) -> Option<SharedString> {
        self.host.with(|host| {
            host.as_ref()?
                .capabilities
                .engine_status
                .iter()
                .find(|s| s.engine == engine && !s.available && s.code.as_deref() != Some("runtime_missing"))
                .map(|s| s.reason.clone().unwrap_or_default().into())
        })
    }

    pub fn progress(&self, slot: VoiceSlot) -> Option<SharedString> {
        if self.switching.get() == Some(slot) {
            return Some("正在切换…".into());
        }
        self.outcomes
            .with(|o| o.get(&slot).filter(|o| !o.failed).map(|o| o.text.clone()))
    }

    /// Runs a change of what `slot` uses. Whatever comes of it, what shows
    /// afterwards is read from the settings.
    pub fn switch<C, F>(&self, slot: VoiceSlot, change: C)
    where
        C: FnOnce(DesktopApp) -> F + Send + 'static,
        F: Future<Output = Result<Changed, String>> + Send + 'static,
    {
        self.switch_then(slot, change, |_| {});
    }

    /// [`Self::switch`], then `ended` with whether it worked, if the page is still
    /// there. `false` if another change is under way, and this one was not begun.
    pub fn switch_then<C, F>(&self, slot: VoiceSlot, change: C, ended: impl FnOnce(bool) + 'static) -> bool
    where
        C: FnOnce(DesktopApp) -> F + Send + 'static,
        F: Future<Output = Result<Changed, String>> + Send + 'static,
    {
        let voice = *self;
        if self.owner.is_live() {
            if self.switching.with_untracked(Option::is_some) {
                return false;
            }
            self.switching.set(Some(slot));
            self.outcomes.update(|o| {
                o.remove(&slot);
            });
        }
        let done = self.store.call(change);
        let done = async move {
            let done = done.await;
            voice.store.refresh();
            done.map(|changed| voice.saved(changed))
        };
        self.store.finish(self.owner, "语音设置没有更改", done, move |done| {
            let worked = done.is_ok();
            voice.switching.set(None);
            voice.chosen.update(|c| {
                c.remove(&slot);
            });
            voice.outcomes.update(|o| {
                let outcome = Outcome {
                    failed: !worked,
                    text: done.unwrap_or_else(SharedString::from),
                };
                o.insert(slot, outcome);
            });
            ended(worked);
        });
        true
    }

    /// Says over the page what the running service did not take of `changed`.
    pub fn saved(&self, changed: Changed) -> SharedString {
        if !changed.not_applied.is_empty() {
            self.store.problem.set(Some(Problem::NotApplied(changed.not_applied)));
        }
        if changed.removed.is_some() && self.owner.is_live() {
            self.removed.set(changed.removed);
        }
        changed.text.into()
    }

    /// Puts back what was deleted last.
    fn restore(&self) {
        let Some(removed) = self.removed.get_untracked().filter(|_| !self.restoring.get_untracked()) else {
            return;
        };
        self.restoring.set(true);
        let voice = *self;
        let again = removed.clone();
        let done = self.store.call(move |app| again.restore(app));
        let done = async move {
            let done = done.await;
            voice.store.refresh();
            voice.look_again();
            done.map(|changed| voice.saved(changed))
        };
        self.store.finish(self.owner, "删除的配置没有恢复", done, move |done| {
            voice.restoring.set(false);
            match done {
                Ok(_) => {
                    // Another may have been deleted since.
                    voice.removed.update(|r| {
                        if *r == Some(removed.clone()) {
                            *r = None;
                        }
                    });
                    if let Removed::Definition(record) = removed
                        && let Some(slot) = record.provider.map(|p| p.slot)
                    {
                        voice.editor(slot).show(voice, record.id);
                    }
                }
                Err(message) => voice.store.fail(message),
            }
        });
    }

    pub fn select(&self, slot: VoiceSlot, binding: VoiceBinding) {
        self.select_then(slot, binding, |_| {});
    }

    /// [`Self::select`], then `ended`, as [`Self::switch_then`] has it.
    pub fn select_then(&self, slot: VoiceSlot, binding: VoiceBinding, ended: impl FnOnce(bool) + 'static) -> bool {
        // What the microphone sends besides stays as it is from one model to another.
        let mic_route = self
            .store
            .snapshot
            .with_untracked(|s| match SpeechInputSource::of(&s.config) {
                SpeechInputSource::VoiceHub { mic_route, .. } => mic_route,
                _ => MicRoute::SpeechText,
            });
        self.switch_then(
            slot,
            move |app| async move {
                match slot {
                    VoiceSlot::Tts => api::speak_with(app, SpeechOutputSource::VoiceHub { binding }).await,
                    VoiceSlot::Asr => api::listen_with(app, SpeechInputSource::VoiceHub { binding, mic_route }).await,
                    VoiceSlot::Refiner => api::refine_with(app, binding).await,
                }
            },
            ended,
        )
    }

    /// Puts an installed package to use, with the runtime and options picked for it.
    pub fn select_package(&self, slot: VoiceSlot, package: &PackageRef) {
        let Some(setup) = self.setup(slot, package) else {
            return;
        };
        self.select(
            slot,
            VoiceBinding::Package {
                package: package.clone(),
                runtime: setup.runtime,
                options: setup.options,
            },
        );
    }

    /// `None` until the catalog is read.
    pub fn setup(&self, slot: VoiceSlot, package: &PackageRef) -> Option<labels::Setup> {
        let inventory = self.inventory.get()?;
        let bound = self.bound(slot);
        Some(
            self.picks
                .with(|picks| labels::setup(&inventory, package, Some(&bound), picks.get(package))),
        )
    }

    /// Uses the first saved provider of `source`'s kind, or waits for one.
    fn choose_custom(&self, slot: VoiceSlot, source: Source) {
        let Some(kind) = source.custom() else {
            return;
        };
        self.editor(slot).show_kind(kind);
        let saved = self.inventory.with(|i| {
            i.and_then(|i| {
                i.providers
                    .iter()
                    .find(|p| p.slot == slot && p.kind == kind && p.validation_error.is_none())
                    .map(|p| p.id.clone())
            })
        });
        match saved {
            Some(profile_id) => self.select(slot, VoiceBinding::Profile { profile_id }),
            None => self.expect(slot, source),
        }
    }

    /// The user chose `source` for `slot`.
    pub fn choose(&self, slot: VoiceSlot, source: Source) {
        if source == self.used(slot) {
            self.chosen.update(|c| {
                c.remove(&slot);
            });
            return;
        }
        match source {
            Source::Model | Source::Service => self.expect(slot, source),
            Source::Script | Source::Http => self.choose_custom(slot, source),
            Source::System => self.switch(slot, |app| {
                api::speak_with(app, SpeechOutputSource::SystemVoice { voice: None })
            }),
            Source::Native => self.switch(slot, |app| api::listen_with(app, SpeechInputSource::EngineAudio)),
            Source::Off if slot == VoiceSlot::Tts => {
                self.switch(slot, |app| api::speak_with(app, SpeechOutputSource::Off));
            }
            Source::Off => self.switch(slot, |app| api::listen_with(app, SpeechInputSource::Off)),
        }
    }

    pub fn goes_to_models(&self, slot: VoiceSlot) {
        self.browser.look_for(slot);
        self.store.nav.voice_tab.set(VoiceTab::Models);
    }
}

/// Says what was deleted last, if it is `about` this part of the page, and puts
/// it back when asked.
pub(self) fn undo(voice: Voice, about: impl Fn(&Removed) -> bool + 'static) -> impl IntoElement {
    let said = computed(move || {
        voice
            .removed
            .with(|r| r.as_ref().filter(|r| about(r)).map(|r| (r.said(), r.note())))
    });
    when(
        move || said.with(Option::is_some),
        move || {
            notice()
                .title(move || said.get().map(|(title, _)| title).unwrap_or_default())
                .note(move || said.get().and_then(|(_, note)| note))
                .action(SharedString::from("撤销"))
                .busy(voice.restoring)
                .on_action(move || voice.restore())
                .dismissable(true)
                .on_dismiss(move || voice.removed.set(None))
        },
    )
}

/// The names of `sources` a select offers.
pub(self) fn offered(sources: &[(Source, &'static str)]) -> Vec<Choice> {
    sources
        .iter()
        .map(|(source, label)| Choice::new(source.id(), *label))
        .collect()
}

pub fn page() -> impl IntoElement {
    let store = store();
    let voice = Voice::new(store);
    // The microphone and the speaker are let go with the window, and with the tab.
    effect(move || {
        if !store.nav.open.get() {
            voice.sound.release();
        }
    });
    let tab = store.nav.voice_tab;
    view()
        .gap(px(18.0))
        .child(page_title(
            "语音与辅助",
            None::<View>,
            Some(
                button()
                    .label("刷新设备")
                    .icon(Icon::RefreshCw)
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .busy(move || voice.devices.loading())
                    .on_press(move || voice.devices.refetch()),
            ),
        ))
        .child(in_use(voice))
        .child(when(
            move || voice.inventory.error().is_some(),
            move || {
                notice()
                    .tone(Tone::Warn)
                    .title("本机语音服务没有回应")
                    .note(move || voice.inventory.error())
                    .action(SharedString::from("重试"))
                    .busy(move || voice.inventory.loading())
                    .on_action(move || voice.inventory.refetch())
            },
        ))
        .child(when(
            move || unsupported(voice).is_some(),
            move || {
                notice()
                    .tone(Tone::Warn)
                    .title("此版本不含本机语音功能")
                    .note(move || unsupported(voice))
            },
        ))
        .child(
            segmented()
                .label("语音与辅助工作面")
                .options(move || {
                    let working = voice
                        .jobs
                        .with(|jobs| jobs.iter().filter(|j| !j.phase.is_terminal()).count());
                    let models = if working > 0 {
                        format!("模型下载 ({working})")
                    } else {
                        "模型下载".to_owned()
                    };
                    vec![
                        Choice::new("tts", "播报"),
                        Choice::new("input", "输入与唤醒"),
                        Choice::new("models", models),
                        Choice::new("vision", "视觉识别"),
                    ]
                })
                .value(move || SharedString::from(tab_id(tab.get())))
                .on_change(move |id: &SharedString| {
                    tab.set(match id.as_str() {
                        "input" => VoiceTab::Input,
                        "models" => VoiceTab::Models,
                        "vision" => VoiceTab::Vision,
                        _ => VoiceTab::Tts,
                    });
                }),
        )
        .child(dynamic(move || {
            let tab = tab.get();
            // What a tab began ends with it. Inside of an effect, so it does while
            // the page's signals are still there.
            effect(move || {
                cleanup(move || {
                    test_run::stop_all(voice);
                    voice.sound.release();
                });
            });
            untracked(move || {
                view().key(tab_id(tab)).gap(px(18.0)).child(match tab {
                    VoiceTab::Tts => tts::tab(voice).into_element(),
                    VoiceTab::Input => input::tab(voice).into_element(),
                    VoiceTab::Models => models::tab(voice).into_element(),
                    VoiceTab::Vision => vision::tab(voice).into_element(),
                })
            })
        }))
}

const fn tab_id(tab: VoiceTab) -> &'static str {
    match tab {
        VoiceTab::Tts => "tts",
        VoiceTab::Input => "input",
        VoiceTab::Models => "models",
        VoiceTab::Vision => "vision",
    }
}

fn unsupported(voice: Voice) -> Option<SharedString> {
    voice.host.with(|host| {
        host.as_ref()
            .filter(|h| !h.capabilities.supported)
            .map(|h| h.capabilities.unsupported_reason.clone().unwrap_or_default().into())
    })
}

/// What recognizes and what speaks now.
fn in_use(voice: Voice) -> impl IntoElement {
    let part = move |title: &'static str, slot: VoiceSlot| {
        let name = computed(move || {
            let inventory = voice.inventory.get();
            if let Some(name) = labels::binding(inventory.as_deref().map(|i| &**i), &voice.bound(slot)) {
                return SharedString::from(name);
            }
            voice
                .store
                .snapshot
                .with(|s| match (service_of(&s.config, slot), slot) {
                    (None, _) => "未启用".into(),
                    (Some(id), VoiceSlot::Tts) if id.is_empty() => "未选择服务".into(),
                    (Some(id), VoiceSlot::Tts) => id.into(),
                    (Some(id), _) => service::shown_name(&s.config, &id),
                })
        });
        // Only what the runtime runs is loaded, and may fail to be.
        let state = computed(move || {
            matches!(
                voice.bound(slot),
                VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
            )
            .then(|| labels::slot_phase(voice.slot_state(slot).as_ref()))
        });
        view()
            .flex_1()
            .min_w(px(200.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                text(title)
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::INK_FAINT),
            )
            .child(
                text(name)
                    .flex_shrink_1()
                    .min_w(px(0.0))
                    .number_of_lines(1)
                    .text_size(px(12.5))
                    .text_color(theme::INK),
            )
            .child(when(
                move || state.with(Option::is_some),
                move || {
                    badge()
                        .label(move || {
                            state
                                .get()
                                .map_or_else(SharedString::default, |(label, _)| label.into())
                        })
                        .tone(move || state.get().map(|(_, t)| t).unwrap_or_default())
                },
            ))
    };
    view()
        .flex_row()
        .flex_wrap()
        .gap(px(12.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::SURFACE)
        .child(part("识别", VoiceSlot::Asr))
        .child(part("播报", VoiceSlot::Tts))
}

/// How long `slot`'s model stays loaded, and letting it go now.
pub(self) fn residency(voice: Voice, slot: VoiceSlot) -> impl IntoElement {
    let id = if slot == VoiceSlot::Tts {
        "voice-tts-residency"
    } else {
        "voice-asr-residency"
    };
    let resume = if slot == VoiceSlot::Tts {
        "恢复按需加载"
    } else {
        "恢复监听"
    };
    let store = voice.store;
    let busy = signal(false);
    let error = signal(None::<SharedString>);
    let here = Owner::current();
    let state = computed(move || voice.slot_state(slot));
    let secs = store.setting(move |c| c.voice.idle_unload_secs_for(VoiceScope::All, slot));
    let ask = move |action: VoiceResidencyAction, idle_unload_secs: Option<u64>| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let done = store.call(move |app| {
            api::set_voice_residency(
                app,
                SetVoiceResidencyRequest {
                    scope: VoiceScope::All,
                    slot,
                    action,
                    idle_unload_secs,
                },
            )
        });
        let done = async move {
            let done = done.await;
            store.refresh();
            let result = done?;
            match result.error {
                Some(e) => Err(api::worded(&e)),
                None if !result.confirmed => Err("语音服务没有确认这次更改。".to_owned()),
                None => Ok(()),
            }
        };
        store.finish(here, "驻留与闲置卸载没有更改", done, move |done| {
            busy.set(false);
            error.set(done.err().map(SharedString::from));
        });
    };
    setting_row().id(id).title("驻留与闲置卸载").error(error).child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                number_field()
                    .label("闲置卸载时间")
                    .unit("秒")
                    .step(60.0)
                    .max(86_400.0)
                    .zero_label(SharedString::from("开启期间不自动卸载"))
                    .restore(300.0)
                    .value(move || secs.get() as f64)
                    .on_change(move |value: &f64| {
                        ask(VoiceResidencyAction::SetTtl, Some(*value as u64));
                    }),
            )
            .child(when(
                move || state.with(|s| s.as_ref().is_some_and(|s| s.resident)),
                move || {
                    button()
                        .label("手动卸载")
                        .small(true)
                        .busy(busy)
                        .on_press(move || ask(VoiceResidencyAction::Unload, None))
                },
            ))
            .child(when(
                move || state.with(|s| s.as_ref().is_some_and(|s| s.phase == VoiceSlotPhase::Paused)),
                move || {
                    button()
                        .label(resume)
                        .small(true)
                        .busy(busy)
                        .on_press(move || ask(VoiceResidencyAction::Resume, None))
                },
            )),
    )
}

/// The installed models of `slot`'s kind, and where to get others.
pub(self) fn model_row(
    voice: Voice,
    id: &'static str,
    title: &'static str,
    placeholder: &'static str,
    slot: VoiceSlot,
) -> impl IntoElement {
    let models = computed(move || models::installed_choices(voice, slot));
    let none = computed(move || models.with(Vec::is_empty));
    setting_row()
        .id(id)
        .title(title)
        .note(move || {
            if none.get() && voice.inventory.get().is_some() {
                return Some("尚未安装可用的本地模型。".into());
            }
            let VoiceBinding::Package { package, .. } = voice.bound(slot) else {
                return None;
            };
            voice
                .setup(slot, &package)
                .filter(|s| !s.runtime_ready)
                .map(|_| "缺少配套运行时，请在模型下载中补齐。".into())
        })
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    crate::ui::select()
                        .label(title)
                        .width(260.0)
                        .placeholder(SharedString::from(placeholder))
                        .options(models)
                        .disabled(move || none.get() || voice.switching.with(Option::is_some))
                        .value(move || match voice.bound(slot) {
                            VoiceBinding::Package { package, .. } => package.canonical_key().into(),
                            _ => SharedString::default(),
                        })
                        .on_change(move |key: &SharedString| {
                            if let Some(package) = PackageRef::parse_canonical_key(key) {
                                voice.select_package(slot, &package);
                            }
                        }),
                )
                .child(
                    button()
                        .label(move || if none.get() { "前往模型下载" } else { "换模型" })
                        .small(true)
                        .on_press(move || voice.goes_to_models(slot)),
                ),
        )
}
