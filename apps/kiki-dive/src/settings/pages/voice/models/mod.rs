//! 模型下载: the models and runtimes there are, those installed, and getting
//! more.

mod cleanup;
mod detail;
mod import;
mod queue;
mod sources;
mod work;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, InstalledPackageReceipt, ModelCatalogEntry, PackageRef, VoiceBinding, VoiceInventory, VoiceSlot,
};
use nsh_core::prelude::*;

use self::work::{Asked, Next, Status, Used};
use super::{Voice, api, labels};
use crate::{
    nav::VoiceTab,
    settings::job,
    theme,
    ui::{
        ButtonTone, Choice, Icon, Tone, badge, button, cell, notice, segmented, select, setting_row, settings_group,
        text_field,
    },
};

/// How many models show before more are asked for.
const PAGE: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawer {
    Link,
    Import,
    Cleanup,
}

/// What the tab shows; it stays while other tabs are shown.
#[derive(Clone, Copy)]
pub struct Browser {
    query: Signal<SharedString>,
    show: Signal<SharedString>,
    language: Signal<SharedString>,
    engine: Signal<SharedString>,
    hardware: Signal<SharedString>,
    shown: Signal<usize>,
    /// The entry whose details are open.
    opened: Signal<Option<SharedString>>,
    /// The package picked of an entry with several, by the entry's key.
    packages: Signal<HashMap<SharedString, String>>,
    drawer: Signal<Option<Drawer>>,
    /// The slot a model is looked for, to go back to its tab.
    wanted: Signal<Option<VoiceSlot>>,
    asked: Signal<HashMap<PackageRef, Asked>>,
    /// The packages a request is under way for.
    working: Signal<HashSet<PackageRef>>,
    failures: Signal<HashMap<PackageRef, SharedString>>,
    said: Signal<Option<SharedString>>,
    /// What is to be found again, for the import.
    relocating: Signal<Option<import::Found>>,
}

impl Browser {
    pub fn new() -> Self {
        Self {
            query: signal(SharedString::default()),
            show: signal("all".into()),
            language: signal(SharedString::default()),
            engine: signal(SharedString::default()),
            hardware: signal(SharedString::default()),
            shown: signal(PAGE),
            opened: signal(None),
            packages: signal(HashMap::new()),
            drawer: signal(None),
            wanted: signal(None),
            asked: signal(HashMap::new()),
            working: signal(HashSet::new()),
            failures: signal(HashMap::new()),
            said: signal(None),
            relocating: signal(None),
        }
    }

    fn clear(&self) {
        batch(|| {
            self.query.set(SharedString::default());
            self.show.set("all".into());
            self.language.set(SharedString::default());
            self.engine.set(SharedString::default());
            self.hardware.set(SharedString::default());
            self.shown.set(PAGE);
        });
    }

    /// Shows what `slot` can use, with a way back.
    pub fn look_for(&self, slot: VoiceSlot) {
        batch(|| {
            self.clear();
            self.wanted.set(Some(slot));
            self.show.set(if slot == VoiceSlot::Tts { "tts" } else { "asr" }.into());
        });
    }

    fn toggle(&self, drawer: Drawer) {
        self.relocating.set(None);
        self.drawer
            .update(|d| *d = if *d == Some(drawer) { None } else { Some(drawer) });
    }
}

/// The kind of model `slot` takes.
const fn kind_of(slot: VoiceSlot) -> CatalogEntryKind {
    match slot {
        VoiceSlot::Tts => CatalogEntryKind::Tts,
        VoiceSlot::Asr | VoiceSlot::Refiner => CatalogEntryKind::Asr,
    }
}

/// The slot a model of `kind` is for.
const fn slot_of(kind: CatalogEntryKind) -> Option<VoiceSlot> {
    match kind {
        CatalogEntryKind::Asr => Some(VoiceSlot::Asr),
        CatalogEntryKind::Tts => Some(VoiceSlot::Tts),
        CatalogEntryKind::Runtime | CatalogEntryKind::Asset => None,
    }
}

/// The installed models `slot` can use, for a select. The one in use stays
/// even when it is gone.
pub fn installed_choices(voice: Voice, slot: VoiceSlot) -> Vec<Choice> {
    let used = match voice.bound(slot) {
        VoiceBinding::Package { package, .. } => Some(package),
        _ => None,
    };
    voice
        .inventory
        .with(|inventory| {
            let inventory = inventory?;
            let mut choices: Vec<Choice> = inventory
                .installed
                .iter()
                .filter(|r| r.kind == kind_of(slot) && !r.pending_cleanup && !r.needs_relocate)
                .map(|r| {
                    let choice = Choice::new(r.package.canonical_key(), labels::package_title(inventory, &r.package));
                    match voice.cannot_run(&r.engine).or_else(|| {
                        kiki_desktop_core::voice_commands::package_usability_error(r).map(Into::into)
                    }) {
                        Some(why) => choice.note(why).disabled(true),
                        None => choice.note(labels::engine(&r.engine).to_owned()),
                    }
                })
                .collect();
            if let Some(used) = used {
                let key = used.canonical_key();
                if !choices.iter().any(|c| c.value == *key.as_str()) {
                    let title = labels::package_title(inventory, &used);
                    choices.push(Choice::new(key, format!("{title}（未安装）")).disabled(true));
                }
            }
            Some(choices)
        })
        .unwrap_or_default()
}

fn key_of(entry: &ModelCatalogEntry) -> SharedString {
    api::key_of(entry).into()
}

/// The package of `entry` that is meant: the one picked, one that is here, or
/// the one its makers have as the default.
fn package_of(entry: &ModelCatalogEntry, inventory: &VoiceInventory, picked: Option<&String>) -> Option<PackageRef> {
    let spec = |key: &str| entry.packages.iter().find(|p| p.key == key);
    let spec = picked
        .and_then(|key| spec(key))
        .or_else(|| {
            entry
                .packages
                .iter()
                .find(|p| labels::receipt(inventory, &labels::package_of(entry, p)).is_some())
        })
        .or_else(|| spec(&entry.default_package))
        .or_else(|| entry.packages.first())?;
    Some(labels::package_of(entry, spec))
}

/// Whether every word of `query` is somewhere in what `entry` is known by.
fn matches(entry: &ModelCatalogEntry, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let mut known = format!(
        "{} {} {} {} {} {} {}",
        entry.name,
        entry.id,
        entry.family,
        entry.variant,
        entry.engine,
        labels::engine(&entry.engine),
        entry.description.as_deref().unwrap_or_default()
    );
    for code in &entry.languages {
        known.push(' ');
        known.push_str(code);
        known.push(' ');
        known.push_str(&labels::language(code));
    }
    let known = known.to_lowercase();
    query.split_whitespace().all(|word| known.contains(word))
}

/// A line of the list.
#[derive(Clone, PartialEq)]
struct Item {
    /// Over the first of a family with several.
    head: Option<SharedString>,
    entry: Arc<ModelCatalogEntry>,
}

fn items(voice: Voice) -> Vec<Item> {
    let browser = voice.browser;
    let show = browser.show.get();
    let (query, language) = (browser.query.get(), browser.language.get());
    let (engine, hardware) = (browser.engine.get(), browser.hardware.get());
    let of =
        |chosen: &SharedString, all: &[String]| chosen.is_empty() || all.iter().any(|one| *chosen == *one.as_str());
    let at_work: HashSet<String> = if *show == *"downloading" {
        voice.jobs.with(|jobs| {
            jobs.iter()
                .filter(|j| labels::queued(j))
                .map(|j| j.package.id.clone())
                .collect()
        })
    } else {
        HashSet::new()
    };
    voice
        .inventory
        .with(|inventory| {
            let inventory = inventory?;
            let kept = inventory.entries.iter().filter(|e| {
                let shown = match show.as_str() {
                    "asr" => e.kind == CatalogEntryKind::Asr,
                    "tts" => e.kind == CatalogEntryKind::Tts,
                    "runtime" => e.kind == CatalogEntryKind::Runtime,
                    "installed" => inventory
                        .installed
                        .iter()
                        .any(|r| r.package.id == e.id && r.package.revision == e.revision),
                    "downloading" => at_work.contains(&e.id),
                    _ => true,
                };
                shown
                    && (engine.is_empty() || engine == *e.engine.as_str())
                    && of(&language, &e.languages)
                    && of(&hardware, &e.hardware)
                    && matches(e, &query)
            });
            let mut items = Vec::new();
            for family in labels::families(kept.cloned()) {
                let several = family.entries.len() > 1;
                for (i, entry) in family.entries.into_iter().enumerate() {
                    items.push(Item {
                        head: (several && i == 0).then(|| {
                            format!(
                                "{} · {} · {}",
                                family.name,
                                labels::engine(&family.engine),
                                labels::kind(family.kind)
                            )
                            .into()
                        }),
                        entry: Arc::new(entry),
                    });
                }
            }
            Some(items)
        })
        .unwrap_or_default()
}

/// How the package meant of `entry` is.
fn status(voice: Voice, entry: &ModelCatalogEntry, package: &PackageRef) -> Status {
    let slot = slot_of(entry.kind);
    let setup = slot.and_then(|slot| voice.setup(slot, package));
    let runtime = setup.as_ref().and_then(|s| s.runtime.clone());
    let job = voice.jobs.with(|jobs| {
        work::job_of(jobs, package)
            .filter(|j| labels::queued(j))
            .or_else(|| {
                let runtime = runtime.as_ref()?;
                work::job_of(jobs, runtime).filter(|j| !j.phase.is_terminal())
            })
            .cloned()
    });
    let receipt = voice
        .inventory
        .with(|i| i.and_then(|i| labels::receipt(i, package).cloned()));
    Status {
        installed: receipt.is_some(),
        needs_runtime: receipt.is_some() && setup.is_some_and(|s| !s.runtime_ready),
        pending_cleanup: receipt.as_ref().is_some_and(|r| r.pending_cleanup),
        needs_relocate: receipt.as_ref().is_some_and(|r| r.needs_relocate),
        job,
        used: slot.and_then(|slot| work::used(&voice.bound(slot), voice.slot_state(slot).as_ref(), package)),
        unavailable: voice
            .inventory
            .with(|i| i.and_then(|i| i.unavailable(entry).map(|why| why.to_owned().into()))),
    }
}

pub fn tab(voice: Voice) -> impl IntoElement {
    let browser = voice.browser;
    // The way back is for this visit.
    effect(move || cleanup(move || browser.wanted.set(None)));
    let found = computed(move || items(voice));
    let own = computed(move || own(voice));
    view()
        .gap(px(14.0))
        .child(way_back(voice))
        .child(when(
            move || browser.said.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Ok)
                    .title(move || browser.said.get().unwrap_or_default())
                    .dismissable(true)
                    .on_dismiss(move || browser.said.set(None))
            },
        ))
        .child(toolbar(browser))
        .child(dynamic(move || {
            browser.drawer.get().map(|drawer| {
                untracked(|| match drawer {
                    Drawer::Link => sources::drawer(voice).into_element(),
                    Drawer::Import => import::drawer(voice).into_element(),
                    Drawer::Cleanup => cleanup::drawer(voice).into_element(),
                })
            })
        }))
        .child(queue::card(voice))
        .child(filters(voice))
        .child(on_their_own(voice, own))
        .child(
            when(
                move || voice.inventory.with(|i| i.is_none()),
                move || when(move || voice.inventory.loading(), || plain("正在读取模型清单…")),
            )
            .otherwise(move || list(voice, found, own)),
        )
}

fn plain(words: impl IntoReactive<SharedString>) -> impl IntoElement {
    view()
        .items_center()
        .py(px(28.0))
        .child(text(words).text_size(px(12.5)).text_color(theme::INK_SECONDARY))
}

fn way_back(voice: Voice) -> impl IntoElement {
    let wanted = voice.browser.wanted;
    when(
        move || wanted.with(Option::is_some),
        move || {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(10.0))
                .child(
                    button()
                        .label("返回原设置")
                        .icon(Icon::ArrowLeft)
                        .small(true)
                        .on_press(move || {
                            let tab = match wanted.get_untracked() {
                                Some(VoiceSlot::Tts) => VoiceTab::Tts,
                                _ => VoiceTab::Input,
                            };
                            voice.store.nav.voice_tab.set(tab);
                        }),
                )
                .child(
                    text(move || match wanted.get() {
                        Some(VoiceSlot::Tts) => "正在为「播报」选择模型",
                        Some(VoiceSlot::Refiner) => "正在为「二遍精修」选择模型",
                        _ => "正在为「识别」选择模型",
                    })
                    .text_size(px(12.5))
                    .text_color(theme::INK_SECONDARY),
                )
        },
    )
}

fn toolbar(browser: Browser) -> impl IntoElement {
    const SEARCH: &str = "voice-models-search";
    let open = move |label: &'static str, icon: Icon, drawer: Drawer| {
        button()
            .label(label)
            .icon(icon)
            .small(true)
            .on_press(move || browser.toggle(drawer))
    };
    settings_group().child(
        setting_row().id(SEARCH).title("搜索模型").stacked(true).child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    view().flex_1().min_w(px(240.0)).child(
                        text_field()
                            .label("搜索模型")
                            .placeholder("搜模型、家族、引擎或语言…")
                            .immediate(true)
                            .value(browser.query)
                            .on_change(move |query: &SharedString| {
                                batch(|| {
                                    browser.query.set(query.clone());
                                    browser.shown.set(PAGE);
                                });
                            }),
                    ),
                )
                .child(open("从链接添加", Icon::Link, Drawer::Link))
                .child(open("导入本地", Icon::FolderOpen, Drawer::Import))
                .child(open("清理缓存", Icon::Trash2, Drawer::Cleanup)),
        ),
    )
}

fn filters(voice: Voice) -> impl IntoElement {
    let browser = voice.browser;
    // Every value some entry has, those looked for most first.
    let choices = move |all: &'static str, of: fn(&ModelCatalogEntry) -> &[String], name: fn(&str) -> String| {
        computed(move || {
            let found: BTreeSet<String> = voice
                .inventory
                .with(|i| i.map(|i| i.entries.iter().flat_map(of).cloned().collect()))
                .unwrap_or_default();
            let mut choices = vec![Choice::new("", all)];
            let known = labels::LANGUAGES
                .iter()
                .map(|(code, _)| (*code).to_owned())
                .filter(|code| found.contains(code));
            let rest = found
                .iter()
                .filter(|code| !labels::LANGUAGES.iter().any(|(known, _)| known == code))
                .cloned();
            choices.extend(known.chain(rest).map(|code| {
                let name = name(&code);
                Choice::new(code, name)
            }));
            choices
        })
    };
    let filtered = computed(move || {
        !browser.query.with(|q| q.is_empty())
            || browser.show.with(|s| *s != *"all")
            || [browser.language, browser.engine, browser.hardware]
                .iter()
                .any(|f| f.with(|f| !f.is_empty()))
    });
    let pick = move |label: &'static str,
                     width: f32,
                     searchable: bool,
                     options: Memo<Vec<Choice>>,
                     value: Signal<SharedString>| {
        select()
            .label(label)
            .width(width)
            .searchable(searchable)
            .options(options)
            .value(value)
            .on_change(move |chosen: &SharedString| {
                batch(|| {
                    value.set(chosen.clone());
                    browser.shown.set(PAGE);
                });
            })
    };
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(
            segmented()
                .label("模型类别")
                .options(Choice::list(&[
                    ("all", "全部"),
                    ("asr", "识别"),
                    ("tts", "合成"),
                    ("runtime", "运行时"),
                    ("installed", "已安装"),
                    ("downloading", "下载中"),
                ]))
                .value(browser.show)
                .on_change(move |show: &SharedString| {
                    batch(|| {
                        browser.show.set(show.clone());
                        browser.shown.set(PAGE);
                    });
                }),
        )
        .child(pick(
            "语言",
            120.0,
            true,
            choices("全部语言", |e| &e.languages, labels::language),
            browser.language,
        ))
        .child(pick(
            "引擎",
            150.0,
            false,
            choices(
                "全部引擎",
                |e| std::slice::from_ref(&e.engine),
                |engine| labels::engine(engine).to_owned(),
            ),
            browser.engine,
        ))
        .child(pick(
            "硬件",
            120.0,
            false,
            choices("全部硬件", |e| &e.hardware, str::to_uppercase),
            browser.hardware,
        ))
        .child(when(filtered, move || {
            button()
                .label("清空筛选")
                .tone(ButtonTone::Quiet)
                .small(true)
                .on_press(move || browser.clear())
        }))
}

fn list(voice: Voice, found: Memo<Vec<Item>>, own: Memo<Vec<InstalledPackageReceipt>>) -> impl IntoElement {
    let browser = voice.browser;
    let count = computed(move || found.with(Vec::len));
    let shown = computed(move || {
        let limit = browser.shown.get();
        found.with(|f| f.iter().take(limit).cloned().collect::<Vec<_>>())
    });
    when(
        move || count.get() == 0,
        move || {
            when(
                move || own.with(Vec::is_empty),
                || plain("当前筛选条件下没有匹配的模型。"),
            )
        },
    )
    .otherwise(move || {
        view()
            .gap(px(8.0))
            .child(settings_group().child(each(
                shown,
                |item: &Item| key_of(&item.entry),
                move |item, _| row(voice, item),
            )))
            .child(when(
                move || count.get() > browser.shown.get(),
                move || {
                    view().items_center().child(
                        button()
                            .label(move || {
                                format!("显示更多（还有 {} 个）", {
                                    count.get().saturating_sub(browser.shown.get())
                                })
                            })
                            .tone(ButtonTone::Quiet)
                            .small(true)
                            .on_press(move || browser.shown.update(|n| *n += PAGE)),
                    )
                },
            ))
    })
}

fn row(voice: Voice, item: ReadSignal<Item>) -> impl IntoElement {
    let browser = voice.browser;
    // A line stands for one entry as long as it is there.
    let entry = computed(move || item.with(|i| i.entry.clone()));
    let key = entry.with_untracked(|e| key_of(e));
    let opened = {
        let key = key.clone();
        computed(move || browser.opened.with(|o| o.as_ref() == Some(&key)))
    };
    let package = {
        let key = key.clone();
        computed(move || {
            let picked = browser.packages.with(|p| p.get(&key).cloned());
            voice
                .inventory
                .with(|i| entry.with(|e| package_of(e, i?, picked.as_ref())))
        })
    };
    let status = computed(move || {
        package
            .get()
            .map(|package| entry.with(|e| status(voice, e, &package)))
            .unwrap_or_default()
    });
    let toggle = {
        let key = key.clone();
        move || {
            browser.opened.update(|o| {
                *o = if o.as_ref() == Some(&key) {
                    None
                } else {
                    Some(key.clone())
                };
            });
        }
    };
    let about = move || {
        entry.with(|e| {
            format!(
                "{} · {} · {}",
                labels::capabilities(e),
                labels::engine(&e.engine),
                labels::languages(&e.languages)
            )
        })
    };
    let size = move || {
        let status = status.get();
        if let Some(job) = &status.job {
            return format!("{} · {}", labels::job_state(job), labels::progress(job));
        }
        let Some(package) = package.get() else {
            return String::new();
        };
        entry.with(|e| {
            let bytes = e
                .packages
                .iter()
                .find(|p| p.key == package.package_key)
                .and_then(|p| labels::package_bytes(p, false));
            format!("{} · {}", package.package_key, labels::bytes(bytes))
        })
    };
    let failure = move || {
        let package = package.get()?;
        let failed = browser.failures.with(|f| f.get(&package).cloned());
        failed.or_else(|| status.with(|s| s.unavailable.clone())).or_else(|| {
            let told = opened.get() || status.with(|s| s.installed);
            told.then(|| entry.with(|e| voice.cannot_run(&e.engine))).flatten()
        })
    };
    view()
        .child(when(
            move || item.with(|i| i.head.is_some()),
            move || {
                view()
                    .border_t_1()
                    .border_color(theme::LINE)
                    .bg(theme::SURFACE_SUBTLE)
                    .px(px(16.0))
                    .py(px(6.0))
                    .child(
                        text(move || item.with(|i| i.head.clone().unwrap_or_default()))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::INK_SECONDARY),
                    )
            },
        ))
        .child(
            cell()
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_x(px(16.0))
                        .gap_y(px(8.0))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(240.0))
                                .gap(px(2.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text(move || entry.with(|e| e.name.clone()))
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::INK),
                                        )
                                        .child(badges(entry, status)),
                                )
                                .child(
                                    text(about)
                                        .text_size(px(12.0))
                                        .line_height(px(17.0))
                                        .text_color(theme::INK_SECONDARY),
                                )
                                .child(
                                    text(size)
                                        .text_size(px(12.0))
                                        .line_height(px(17.0))
                                        .text_color(theme::INK_FAINT),
                                )
                                .child(job::failure(failure)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(next(voice, entry, package, status, toggle.clone()))
                                .child(
                                    crate::ui::icon_button()
                                        .icon(move || {
                                            if opened.get() {
                                                Icon::ChevronUp
                                            } else {
                                                Icon::ChevronDown
                                            }
                                        })
                                        .label(move || {
                                            let name = entry.with(|e| e.name.clone());
                                            if opened.get() {
                                                format!("收起{name}的详情")
                                            } else {
                                                format!("{name}的详情")
                                            }
                                        })
                                        .on_press(toggle),
                                ),
                        ),
                )
                .child(when(
                    move || opened.get() && package.with(Option::is_some),
                    move || detail::detail(voice, entry, package, status),
                )),
        )
}

fn badges(entry: Memo<Arc<ModelCatalogEntry>>, status: Memo<Status>) -> impl IntoElement {
    dynamic(move || {
        let status = status.get();
        let mut badges = Vec::new();
        if entry.with(|e| e.recommended) {
            badges.push(("推荐", Tone::Teal));
        }
        match status.used {
            Some(Used::Now) => badges.push(("使用中", Tone::Ok)),
            Some(Used::Later) => badges.push(("下次使用", Tone::Neutral)),
            None if status.installed => badges.push(("已安装", Tone::Ok)),
            None => {}
        }
        if status.needs_runtime {
            badges.push(("缺运行时", Tone::Warn));
        }
        if status.pending_cleanup {
            badges.push(("待清理", Tone::Warn));
        }
        if status.needs_relocate {
            badges.push(("需重新定位", Tone::Warn));
        }
        badges
            .into_iter()
            .map(|(label, tone)| badge().label(label).tone(tone))
            .collect::<Vec<_>>()
    })
}

/// The button for what comes next.
fn next(
    voice: Voice,
    entry: Memo<Arc<ModelCatalogEntry>>,
    package: Memo<Option<PackageRef>>,
    status: Memo<Status>,
    details: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    let kind = computed(move || entry.with(|e| e.kind));
    let next = computed(move || status.with(|s| s.next(kind.get())));
    let working = computed(move || {
        let of = |p: &Option<PackageRef>| {
            p.as_ref()
                .is_some_and(|p| voice.browser.working.with(|w| w.contains(p)))
        };
        package.with(of) || status.with(|s| of(&s.job.as_ref().map(|j| j.package.clone())))
    });
    dynamic(move || {
        let details = details.clone();
        let next = next.get();
        let slot = slot_of(kind.get());
        let (label, icon, tone) = match next {
            Next::Pause => ("暂停", Some(Icon::Pause), ButtonTone::Secondary),
            Next::Wait => ("请稍候", None, ButtonTone::Secondary),
            Next::Resume => ("继续", Some(Icon::Play), ButtonTone::Primary),
            Next::Repair => ("补齐运行时", Some(Icon::Download), ButtonTone::Secondary),
            Next::Use if slot == Some(VoiceSlot::Tts) => ("用于播报", None, ButtonTone::Primary),
            Next::Use => ("用于识别", None, ButtonTone::Primary),
            Next::InUse(Used::Now) => ("使用中", None, ButtonTone::Secondary),
            Next::InUse(Used::Later) => ("下次使用", None, ButtonTone::Secondary),
            Next::Details => ("详情", None, ButtonTone::Secondary),
            Next::Download => ("下载", Some(Icon::Download), ButtonTone::Secondary),
        };
        button()
            .label(label)
            .icon(icon)
            .tone(tone)
            .small(true)
            .disabled(move || {
                let unavailable = status.with(|s| s.unavailable.is_some());
                match next {
                    Next::Wait | Next::InUse(_) => true,
                    Next::Download | Next::Repair | Next::Resume => unavailable,
                    Next::Use => {
                        unavailable
                            || voice.switching.with(Option::is_some)
                            || entry.with(|e| voice.cannot_run(&e.engine)).is_some()
                    }
                    Next::Pause | Next::Details => false,
                }
            })
            .busy(working)
            .on_press(move || {
                let Some(package) = package.get_untracked() else {
                    return;
                };
                let job = status.with_untracked(|s| s.job.clone());
                match (next, job) {
                    (Next::Pause, Some(job)) => work::pause(voice, &job),
                    (Next::Resume, Some(job)) => work::resume(voice, &job),
                    (Next::Download, _) => {
                        work::download(voice, package.clone(), asked(voice, slot, &package));
                    }
                    (Next::Repair, _) => repair(voice, slot, &package),
                    (Next::Use, _) => {
                        if let Some(slot) = slot {
                            use_package(voice, slot, package);
                        }
                    }
                    (Next::Details, _) => details(),
                    _ => {}
                }
            })
    })
}

/// What to download `package` with: the runtime picked for it, and from where.
fn asked(voice: Voice, slot: Option<VoiceSlot>, package: &PackageRef) -> Asked {
    untracked(|| Asked {
        runtime: slot.and_then(|slot| voice.setup(slot, package)).and_then(|s| s.runtime),
        source_ref: voice
            .browser
            .asked
            .with(|a| a.get(package).and_then(|a| a.source_ref.clone())),
    })
}

/// Gets the runtime an installed model lacks.
fn repair(voice: Voice, slot: Option<VoiceSlot>, package: &PackageRef) {
    match asked(voice, slot, package).runtime {
        Some(runtime) => work::download(voice, runtime, Asked::default()),
        None => work::failed(
            voice,
            package,
            Some("这个模型没有列出配套运行时，请通过「导入本地」登记运行时。".to_owned()),
        ),
    }
}

/// Puts `package` to use, and tells of it here.
fn use_package(voice: Voice, slot: VoiceSlot, package: PackageRef) {
    work::failed(voice, &package, None);
    let Some(setup) = untracked(|| voice.setup(slot, &package)) else {
        return;
    };
    let binding = VoiceBinding::Package {
        package: package.clone(),
        runtime: setup.runtime,
        options: setup.options,
    };
    voice.select_then(slot, binding, move |worked| {
        if worked {
            let name = voice
                .known(|i| i.map(|i| labels::package_name(i, &package)))
                .unwrap_or_default();
            let what = if slot == VoiceSlot::Tts { "播报" } else { "识别" };
            voice.browser.said.set(Some(format!("「{name}」已用于{what}。").into()));
        } else {
            let why = voice.failure(slot).map(|w| w.to_string());
            work::failed(voice, &package, why);
        }
    });
}

/// What is installed without being in the catalog, of what is looked for.
fn own(voice: Voice) -> Vec<InstalledPackageReceipt> {
    let browser = voice.browser;
    let show = browser.show.get();
    let query = browser.query.get().trim().to_lowercase();
    let engine = browser.engine.get();
    let anywhere = browser.language.with(|l| l.is_empty()) && browser.hardware.with(|h| h.is_empty());
    voice
        .inventory
        .with(|i| {
            let i = i?;
            let shown = |r: &&InstalledPackageReceipt| {
                let kind = match show.as_str() {
                    "asr" => r.kind == CatalogEntryKind::Asr,
                    "tts" => r.kind == CatalogEntryKind::Tts,
                    "runtime" => r.kind == CatalogEntryKind::Runtime,
                    "downloading" => false,
                    _ => true,
                };
                let known = format!("{} {} {}", r.name, r.package.id, labels::engine(&r.engine)).to_lowercase();
                // A receipt tells neither languages nor hardware.
                anywhere
                    && kind
                    && (engine.is_empty() || engine == *r.engine.as_str())
                    && query.split_whitespace().all(|word| known.contains(word))
                    && !i
                        .entries
                        .iter()
                        .any(|e| e.id == r.package.id && e.revision == r.package.revision)
            };
            Some(i.installed.iter().filter(shown).cloned().collect())
        })
        .unwrap_or_default()
}

fn on_their_own(voice: Voice, receipts: Memo<Vec<InstalledPackageReceipt>>) -> impl IntoElement {
    when(
        move || !receipts.with(Vec::is_empty),
        move || {
            settings_group().title("本地导入与独立收据").child(each(
                receipts,
                |r: &InstalledPackageReceipt| r.package.clone(),
                move |receipt, _| detail::imported(voice, receipt),
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, engine: &str, languages: &[&str]) -> ModelCatalogEntry {
        serde_json::from_value(serde_json::json!({
            "id": format!("{engine}:{name}"), "revision": "1", "name": name, "kind": "asr",
            "engine": engine, "family": name, "variant": "", "languages": languages,
            "hardware": ["cpu"], "targets": ["win-x64"], "recommended": false,
            "capabilities": {"input": "segment", "output": "none", "features": [], "requires": []},
            "defaultPackage": "q8", "packages": []
        }))
        .expect("an entry")
    }

    #[test]
    fn every_word_of_a_search_counts() {
        let entry = entry("SenseVoice Small", "sherpa", &["zh", "yue"]);
        assert!(matches(&entry, ""));
        assert!(matches(&entry, " sense 粤语 "));
        assert!(matches(&entry, "SHERPA zh"));
        assert!(!matches(&entry, "sense 日语"));
    }
}
