//! A model in full: its packages, options and runtime, what downloading it
//! takes, what is installed, trying it and deleting it.

use std::sync::Arc;

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, DownloadPlanResult, InstalledPackageReceipt, LocalImportHandling, ModelCatalogEntry,
    ModelPackageSpec, Origin, PackageOwnership, PackageRef, PlanVoiceDownloadRequest, TestVoiceModelRequest,
    VerificationLevel, VoiceSlot,
};
use kiki_dive_runtime::config::VoiceConfig;
use nsh_core::prelude::*;
use serde_json::Value;

use super::{
    super::{
        Voice, api,
        editor::fields::fold,
        labels, residency,
        service::{copy_button, labelled},
        test_run,
    },
    Drawer, asked, import, key_of, slot_of,
    work::{self, Instead, Status},
};
use crate::{
    settings::job::failure,
    theme,
    ui::{ButtonTone, Choice, Icon, Tone, badge, button, cell, icon, segmented, select, text_field},
};

/// A fact and its name.
fn fact(name: &'static str, value: impl IntoReactive<SharedString>) -> impl IntoElement {
    view()
        .min_w(px(150.0))
        .flex_1()
        .gap(px(1.0))
        .child(text(name).text_size(px(11.5)).text_color(theme::INK_FAINT))
        .child(
            text(value)
                .selectable(true)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme::INK),
        )
}

fn facts() -> View {
    view().flex_row().flex_wrap().gap_x(px(16.0)).gap_y(px(8.0))
}

fn small(words: impl IntoReactive<SharedString>) -> Text {
    text(words)
        .text_size(px(12.0))
        .line_height(px(17.0))
        .text_color(theme::INK_SECONDARY)
}

pub fn detail(
    voice: Voice,
    entry: Memo<Arc<ModelCatalogEntry>>,
    package: Memo<Option<PackageRef>>,
    status: Memo<Status>,
) -> impl IntoElement {
    // Made only while there is a package.
    let package = computed(move || package.get().unwrap_or_else(|| none(entry)));
    let spec = computed(move || {
        let key = package.with(|p| p.package_key.clone());
        entry.with(|e| e.packages.iter().find(|p| p.key == key).cloned())
    });
    let receipt = computed(move || {
        voice
            .inventory
            .with(|i| package.with(|p| labels::receipt(i?, p).cloned()))
    });
    let kind = entry.with_untracked(|e| e.kind);
    let slot = slot_of(kind);
    view()
        .gap(px(12.0))
        .pt(px(4.0))
        .child(when(
            move || entry.with(|e| e.description.is_some()),
            move || small(move || entry.with(|e| e.description.clone().unwrap_or_default())),
        ))
        .child(packages(voice, entry, package))
        .child(
            facts()
                .child(fact("修订版本", move || package.with(|p| p.revision.clone())))
                .child(fact("下载 / 展开体积", move || {
                    spec.with(|s| {
                        let of = |expanded| labels::bytes(s.as_ref().and_then(|s| labels::package_bytes(s, expanded)));
                        format!("{} / {}", of(false), of(true))
                    })
                }))
                .child(fact("支持语言", move || {
                    entry.with(|e| {
                        if e.languages.is_empty() {
                            "通用".to_owned()
                        } else {
                            let names: Vec<String> = e.languages.iter().map(|l| labels::language(l)).collect();
                            names.join("、")
                        }
                    })
                }))
                .child(fact("硬件后端", move || {
                    entry.with(|e| {
                        if e.hardware.is_empty() {
                            "未知".to_owned()
                        } else {
                            e.hardware.join(" / ")
                        }
                    })
                }))
                .child(fact("许可", move || {
                    entry.with(|e| e.license.clone().unwrap_or_else(|| "未注明".to_owned()))
                })),
        )
        .child(slot.map(|slot| options(voice, slot, entry, package)))
        .child(slot.map(|slot| runtime(voice, slot, package, spec)))
        .child(
            when(move || receipt.with(Option::is_some), move || installed(receipt)).otherwise(move || {
                when(
                    move || status.with(|s| s.unavailable.is_none()),
                    move || plan(voice, slot, package, spec),
                )
            }),
        )
        .child(slot.map(|slot| {
            when(
                move || status.with(|s| s.used.is_some()),
                move || {
                    view()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme::LINE)
                        .overflow_hidden()
                        .child(residency(voice, slot))
                },
            )
        }))
        .child(when(
            move || receipt.with(Option::is_some),
            move || view().gap(px(8.0)).child(actions(voice, slot, kind, package)),
        ))
}

fn none(entry: Memo<Arc<ModelCatalogEntry>>) -> PackageRef {
    entry.with(|e| PackageRef {
        id: e.id.clone(),
        revision: e.revision.clone(),
        package_key: String::new(),
        target: String::new(),
    })
}

fn packages(voice: Voice, entry: Memo<Arc<ModelCatalogEntry>>, package: Memo<PackageRef>) -> impl IntoElement {
    when(
        move || entry.with(|e| e.packages.len() > 1),
        move || {
            labelled(
                "量化与包规格",
                select()
                    .label("量化与包规格")
                    .width(320.0)
                    .options(move || {
                        entry.with(|e| {
                            voice.inventory.with(|i| {
                                e.packages
                                    .iter()
                                    .map(|p| {
                                        let label = match &p.quant {
                                            Some(quant) if *quant != p.key => {
                                                format!("{quant}（{}）", p.key)
                                            }
                                            _ => p.key.clone(),
                                        };
                                        let bytes = labels::bytes(labels::package_bytes(p, false));
                                        let choice = Choice::new(p.key.clone(), label)
                                            .note(format!("{} · 下载 {bytes}", p.format));
                                        let here =
                                            i.is_some_and(|i| labels::receipt(i, &labels::package_of(e, p)).is_some());
                                        if here { choice.trailing("已装") } else { choice }
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                    })
                    .value(move || package.with(|p| SharedString::from(p.package_key.clone())))
                    .on_change(move |key: &SharedString| {
                        let entry = entry.with_untracked(|e| key_of(e));
                        voice.browser.packages.update(|p| {
                            p.insert(entry.clone(), key.to_string());
                        });
                    }),
            )
        },
    )
}

/// A value as it was typed: a number, a switch and JSON as what they are.
fn typed(source: &str) -> Value {
    let source = source.trim();
    serde_json::from_str(source).unwrap_or_else(|_| Value::String(source.to_owned()))
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn pick(voice: Voice, package: &PackageRef, name: String, value: Option<Value>) {
    voice.picks.update(|picks| {
        picks.entry(package.clone()).or_default().options.insert(name, value);
    });
}

/// The voice and the options of a model. They count when it is put to use.
fn options(
    voice: Voice,
    slot: VoiceSlot,
    entry: Memo<Arc<ModelCatalogEntry>>,
    package: Memo<PackageRef>,
) -> impl IntoElement {
    let voices = computed(move || {
        let probed = voice
            .inventory
            .with(|i| package.with(|p| labels::receipt(i?, p)?.probed_capabilities.as_ref()?.voices.clone()));
        probed
            .or_else(|| entry.with(|e| e.capabilities.voices.clone()))
            .unwrap_or_default()
    });
    let set = computed(move || {
        package
            .with(|p| voice.setup(slot, p))
            .map(|s| s.options.into_iter().collect::<Vec<_>>())
            .unwrap_or_default()
    });
    // One in use takes changes up when it is put to use again.
    let changed = computed(move || {
        package.with(|p| {
            voice.picks.with(|picks| picks.contains_key(p))
                && matches!(
                    voice.bound(slot),
                    kiki_dive_contract::voice_hub::VoiceBinding::Package { package, .. } if package == *p
                )
        })
    });
    let name = signal(SharedString::default());
    let value = signal(SharedString::default());
    let add = move || {
        let key = name.get_untracked().trim().to_owned();
        if key.is_empty() {
            return;
        }
        let value_typed = typed(&value.get_untracked());
        pick(voice, &package.get_untracked(), key, Some(value_typed));
        name.set(SharedString::default());
        value.set(SharedString::default());
    };
    labelled(
        "模型参数与音色",
        view()
            .gap(px(8.0))
            .child(when(
                move || !voices.with(Vec::is_empty),
                move || {
                    select()
                        .label("内置音色")
                        .width(240.0)
                        .placeholder("选择音色")
                        .searchable(true)
                        .options(move || {
                            voices.with(|v| v.iter().map(|v| Choice::new(v.clone(), v.clone())).collect::<Vec<_>>())
                        })
                        .value(move || {
                            set.with(|s| {
                                s.iter()
                                    .find(|(name, _)| name == "voice")
                                    .map(|(_, v)| SharedString::from(shown(v)))
                                    .unwrap_or_default()
                            })
                        })
                        .on_change(move |chosen: &SharedString| {
                            pick(
                                voice,
                                &package.get_untracked(),
                                "voice".to_owned(),
                                Some(Value::String(chosen.to_string())),
                            );
                        })
                },
            ))
            .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
                set,
                |(name, _): &(String, Value)| name.clone(),
                move |option, _| {
                    let name = option.with_untracked(|(name, _)| name.clone());
                    nsh_base::button()
                        .accessibility_label(format!("移除参数 {name}"))
                        .on_press(move || {
                            pick(voice, &package.get_untracked(), name.clone(), None);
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
                        .child(
                            text(move || option.with(|(name, value)| format!("{name} = {}", shown(value))))
                                .text_size(px(12.0)),
                        )
                        .child(icon(Icon::X, 11.0))
                },
            )))
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        view().flex_1().min_w(px(0.0)).child(
                            text_field()
                                .label("参数名")
                                .placeholder("参数名（如 speed）")
                                .mono(true)
                                .immediate(true)
                                .value(name)
                                .on_change(move |text: &SharedString| name.set(text.clone())),
                        ),
                    )
                    .child(
                        view().flex_1().min_w(px(0.0)).child(
                            text_field()
                                .label("参数值")
                                .placeholder("参数值")
                                .mono(true)
                                .immediate(true)
                                .value(value)
                                .on_change(move |text: &SharedString| value.set(text.clone()))
                                .on_submit(move |_: &SharedString| add()),
                        ),
                    )
                    .child(
                        button()
                            .label("写入")
                            .small(true)
                            .disabled(move || name.with(|n| n.trim().is_empty()))
                            .on_press(add),
                    ),
            )
            .child(when(changed, move || {
                view().items_start().child(
                    button()
                        .label("应用到当前使用")
                        .tone(ButtonTone::Primary)
                        .small(true)
                        .busy(move || voice.switching.get() == Some(slot))
                        .on_press(move || {
                            let package = package.get_untracked();
                            let kept = package.clone();
                            let Some(setup) = untracked(|| voice.setup(slot, &package)) else {
                                return;
                            };
                            voice.select_then(
                                slot,
                                kiki_dive_contract::voice_hub::VoiceBinding::Package {
                                    package,
                                    runtime: setup.runtime,
                                    options: setup.options,
                                },
                                move |worked| {
                                    if worked {
                                        voice.picks.update(|p| {
                                            p.remove(&kept);
                                        });
                                    } else {
                                        let why = voice.failure(slot).map(|w| w.to_string());
                                        work::failed(voice, &kept, why);
                                    }
                                },
                            );
                        }),
                )
            })),
    )
}

/// The runtime a model runs on, where it needs one of its own.
fn runtime(
    voice: Voice,
    slot: VoiceSlot,
    package: Memo<PackageRef>,
    spec: Memo<Option<ModelPackageSpec>>,
) -> impl IntoElement {
    let offered = computed(move || spec.with(|s| s.as_ref().map(|s| s.runtime_choices.clone()).unwrap_or_default()));
    let chosen = computed(move || package.with(|p| voice.setup(slot, p)).and_then(|s| s.runtime));
    let ready = computed(move || {
        chosen.with(|c| {
            voice
                .inventory
                .with(|i| i.is_some_and(|i| c.as_ref().is_some_and(|c| labels::receipt(i, c).is_some())))
        })
    });
    when(
        move || !offered.with(Vec::is_empty),
        move || {
            labelled(
                "配套运行时",
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        select()
                            .label("配套运行时")
                            .width(320.0)
                            .options(move || {
                                voice.inventory.with(|i| {
                                    offered.with(|offered| {
                                        offered
                                            .iter()
                                            .filter_map(|raw| {
                                                let runtime = PackageRef::parse_canonical_key(raw)?;
                                                let title = labels::package_title(i?, &runtime);
                                                let choice = Choice::new(raw.clone(), title);
                                                Some(if labels::receipt(i?, &runtime).is_some() {
                                                    choice.trailing("已装")
                                                } else {
                                                    choice
                                                })
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                })
                            })
                            .value(move || {
                                chosen.with(|c| {
                                    c.as_ref()
                                        .map(|c| SharedString::from(c.canonical_key()))
                                        .unwrap_or_default()
                                })
                            })
                            .on_change(move |key: &SharedString| {
                                let runtime = PackageRef::parse_canonical_key(key);
                                voice.picks.update(|picks| {
                                    picks
                                        .entry(package.get_untracked())
                                        .or_default()
                                        .runtime
                                        .clone_from(&runtime);
                                });
                            }),
                    )
                    .child(
                        when(ready, || badge().label("运行时已安装").tone(Tone::Ok)).otherwise(move || {
                            button()
                                .label("下载所选运行时")
                                .icon(Icon::Download)
                                .small(true)
                                .busy(move || {
                                    chosen.with(|c| {
                                        c.as_ref().is_some_and(|c| {
                                            voice.browser.working.with(|w| w.contains(c))
                                                || voice.jobs.with(|jobs| {
                                                    work::job_of(jobs, c).is_some_and(|j| !j.phase.is_terminal())
                                                })
                                        })
                                    })
                                })
                                .on_press(move || {
                                    if let Some(runtime) = chosen.get_untracked() {
                                        work::download(voice, runtime, work::Asked::default());
                                    }
                                })
                        }),
                    )
                    .child(failure(move || {
                        let runtime = chosen.get()?;
                        voice.browser.failures.with(|f| f.get(&runtime).cloned())
                    })),
            )
        },
    )
}

/// What downloading takes, and where it comes from.
fn plan(
    voice: Voice,
    slot: Option<VoiceSlot>,
    package: Memo<PackageRef>,
    spec: Memo<Option<ModelPackageSpec>>,
) -> impl IntoElement {
    let source = computed(move || {
        package.with(|p| {
            voice
                .browser
                .asked
                .with(|a| a.get(p).and_then(|a| a.source_ref.clone()).unwrap_or_default())
        })
    });
    let request = computed(move || {
        // Installing another changes what is still to be downloaded.
        voice.inventory.with(|i| i.map(|i| i.installed.len()));
        let package = package.get();
        let asked = asked_live(voice, slot, &package);
        (package, asked)
    });
    let plan = resource(
        move || Some(request.get()),
        move |(package, asked), _| {
            let plan = voice.store.call(move |app| {
                api::plan_voice_download(
                    app,
                    PlanVoiceDownloadRequest {
                        package,
                        runtime: asked.runtime,
                        source_ref: asked.source_ref,
                    },
                )
            });
            async move { plan.await.map_err(SharedString::from) }
        },
    );
    let sources = computed(move || {
        voice
            .inventory
            .with(|i| {
                i.map(|i| {
                    i.sources
                        .iter()
                        .map(|s| Choice::new(s.id.clone(), s.name.clone()))
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default()
    });
    view()
        .gap(px(10.0))
        .child(when(
            move || !sources.with(Vec::is_empty),
            move || {
                labelled(
                    "下载来源",
                    select()
                        .label("下载来源")
                        .width(240.0)
                        .options(move || {
                            let mut choices = vec![Choice::new("", "模型自带的来源")];
                            choices.extend(sources.get());
                            choices
                        })
                        .value(move || SharedString::from(source.get()))
                        .on_change(move |id: &SharedString| {
                            let id = Some(id.to_string()).filter(|id| !id.is_empty());
                            voice.browser.asked.update(|a| {
                                a.entry(package.get_untracked()).or_default().source_ref = id.clone();
                            });
                        }),
                )
            },
        ))
        .child(when(
            move || plan.with(|p| p.is_some()),
            move || {
                let of = move |of: fn(&DownloadPlanResult) -> Option<u64>| {
                    move || labels::bytes(plan.with(|p| p.and_then(of)))
                };
                facts()
                    .child(fact("本次合计下载", of(|p| p.new_download_bytes)))
                    .child(fact("解包后总占用", of(|p| p.expanded_bytes)))
                    .child(fact("峰值临时空间", of(|p| p.peak_temp_bytes)))
                    .child(fact("磁盘可用空间", move || {
                        plan.with(|p| p.map(|p| free_space(p)).unwrap_or_default())
                    }))
            },
        ))
        .child(failure(move || plan.error()))
        .child(fold("来源与校验和", move || {
            view().gap(px(6.0)).children(
                spec.with(|s| s.as_ref().map(|s| s.sources.clone()).unwrap_or_default())
                    .into_iter()
                    .map(|artifact| {
                        let sum = artifact.sha256.map_or_else(|| "未提供 SHA-256".to_owned(), |sum| sum);
                        file(
                            format!(
                                "{} · {} · {}",
                                artifact.install_as,
                                labels::bytes(artifact.bytes),
                                origin(&artifact.source)
                            ),
                            sum,
                        )
                    }),
            )
        }))
}

fn free_space(plan: &DownloadPlanResult) -> String {
    let free = labels::bytes(plan.available_disk_bytes);
    match (plan.available_disk_bytes, plan.peak_temp_bytes) {
        (Some(free_bytes), Some(needed)) if free_bytes < needed => format!("{free}（空间不足）"),
        _ => free,
    }
}

fn asked_live(voice: Voice, slot: Option<VoiceSlot>, package: &PackageRef) -> work::Asked {
    // Tracks what `asked` reads without it.
    if let Some(slot) = slot {
        voice.setup(slot, package);
    }
    voice.browser.asked.with(|_| {});
    asked(voice, slot, package)
}

fn origin(origin: &Origin) -> String {
    match origin {
        Origin::Hf { repo, path, .. } => format!("{repo}/{path}"),
        Origin::Release { repo, tag, asset, .. } => format!("{repo} {tag} {asset}"),
        Origin::Url { source_ref, path } => match path {
            Some(path) => format!("{source_ref}/{path}"),
            None => source_ref.clone(),
        },
        Origin::Local { source_ref, .. } => source_ref.clone(),
    }
}

/// A file, and its checksum under it.
fn file(about: String, sum: String) -> impl IntoElement {
    view().gap(px(1.0)).child(small(about).selectable(true)).child(
        text(sum)
            .selectable(true)
            .text_size(px(11.0))
            .font_family(theme::MONO)
            .text_color(theme::INK_FAINT),
    )
}

/// What a receipt says.
fn installed(receipt: Memo<Option<InstalledPackageReceipt>>) -> impl IntoElement {
    let path = computed(move || {
        receipt.with(|r| {
            r.as_ref()
                .map(|r| SharedString::from(r.root_path.clone()))
                .unwrap_or_default()
        })
    });
    let of = move |of: fn(&InstalledPackageReceipt) -> String| {
        move || receipt.with(|r| r.as_ref().map(of).unwrap_or_default())
    };
    view()
        .gap(px(10.0))
        .child(
            facts()
                .child(fact(
                    "校验",
                    of(|r| {
                        match r.verification_level {
                            VerificationLevel::UpstreamDigest => "与上游摘要一致",
                            VerificationLevel::LocalFingerprint => "已记录本机指纹",
                            VerificationLevel::Unverified => "未校验",
                        }
                        .to_owned()
                    }),
                ))
                .child(fact(
                    "归属",
                    of(|r| {
                        match r.ownership {
                            PackageOwnership::Managed => "受管包",
                            PackageOwnership::External => "外部引用",
                        }
                        .to_owned()
                    }),
                ))
                .child(fact("占用空间", of(|r| labels::bytes(Some(r.expanded_bytes))))),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_shrink_1()
                        .min_w(px(0.0))
                        .child(small(path).selectable(true)),
                )
                .child(copy_button("复制安装目录路径".into(), path)),
        )
        .child(fold("文件清单与校验和", move || {
            view().gap(px(6.0)).children(
                receipt
                    .with(|r| r.as_ref().map(|r| r.files.clone()).unwrap_or_default())
                    .into_iter()
                    .map(|f| {
                        file(
                            format!("{} · {}", f.relative_path, labels::bytes(Some(f.bytes))),
                            f.sha256,
                        )
                    }),
            )
        }))
}

/// Trying an installed package, and deleting it.
fn actions(
    voice: Voice,
    slot: Option<VoiceSlot>,
    kind: CatalogEntryKind,
    package: Memo<PackageRef>,
) -> impl IntoElement {
    let deleting = signal(false);
    let external = computed(move || {
        voice.inventory.with(|i| {
            package.with(|p| {
                i.and_then(|i| labels::receipt(i, p))
                    .is_some_and(|r| r.ownership == PackageOwnership::External)
            })
        })
    });
    let working = computed(move || package.with(|p| voice.browser.working.with(|w| w.contains(p))));
    let delete = move || {
        if !external.get_untracked() {
            deleting.set(true);
            return;
        }
        // Its files are the user's own and stay: there is nothing to ask, unless
        // something uses it.
        let package = package.get_untracked();
        work::delete(voice, slot, package.clone(), Instead::Nothing, move |kept| {
            if kept && deleting.try_get().is_some() {
                work::failed(voice, &package, None);
                deleting.set(true);
            }
        });
    };
    let key = move || SharedString::from(format!("package:{}", package.with(|p| p.canonical_key())));
    view()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(slot.map(|slot| {
                    test_run::test_button(
                        voice,
                        key,
                        move || package.with(|p| voice.setup(slot, p)).is_none_or(|s| !s.runtime_ready),
                        move || test(voice, slot, package.get_untracked()),
                    )
                }))
                .child(
                    button()
                        .label(move || {
                            if external.get() {
                                "解除登记"
                            } else {
                                "删除模型包"
                            }
                        })
                        .icon(Icon::Trash2)
                        .tone(ButtonTone::Danger)
                        .small(true)
                        .busy(working)
                        .disabled(deleting)
                        .on_press(delete),
                ),
        )
        .child(test_run::result(voice, key))
        .child(when(deleting, move || {
            deletion(voice, slot, kind, package, move || {
                // It may end after another tab was opened.
                if deleting.try_get().is_some() {
                    deleting.set(false);
                }
            })
        }))
}

fn test(voice: Voice, slot: VoiceSlot, package: PackageRef) {
    let Some(setup) = untracked(|| voice.setup(slot, &package)) else {
        return;
    };
    let speaks = slot == VoiceSlot::Tts;
    let key = format!("package:{}", package.canonical_key()).into();
    test_run::start(voice, key, move |app| {
        api::test_voice_model(
            app,
            TestVoiceModelRequest {
                request_id: api::request_id(),
                slot,
                package,
                runtime: setup.runtime,
                options: setup.options,
                sample_id: (!speaks).then(|| test_run::SAMPLE.to_owned()),
                sample_path: None,
                text: speaks.then(|| test_run::SENTENCE.to_owned()),
            },
        )
    });
}

/// Asks what is to become of what uses the package, and for a yes.
fn deletion(
    voice: Voice,
    slot: Option<VoiceSlot>,
    kind: CatalogEntryKind,
    package: Memo<PackageRef>,
    close: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    let revision = voice.store.setting(|c| c.voice.selection_revision);
    let users = resource(
        move || Some((package.get(), revision.get())),
        move |(package, _), _| {
            let read = voice.store.call(move |app| api::voice_model_users(app, package));
            async move { read.await.map_err(SharedString::from) }
        },
    );
    // The names of what has to be deleted before.
    let needed_by = computed(move || {
        let packages = users.with(|u| u.map(|u| u.packages.clone()).unwrap_or_default());
        voice.inventory.with(|i| {
            packages
                .iter()
                .map(|p| i.map_or_else(|| p.id.clone(), |i| labels::package_name(i, p)))
                .collect::<Vec<_>>()
        })
    });
    let used_by = computed(move || {
        users.with(|u| {
            u.map(|u| {
                u.slots
                    .iter()
                    .filter_map(|(scope, slot)| labels::slot_name(&VoiceConfig::slot_key(*scope, *slot)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        })
    });
    let others = computed(move || {
        voice
            .inventory
            .with(|i| package.with(|p| i.map(|i| work::others(i, kind, p))))
            .unwrap_or_default()
    });
    let ready = computed(move || users.with(|u| u.is_some()) && needed_by.with(Vec::is_empty));
    let replace = signal(false);
    let other = signal(None::<PackageRef>);
    let working = computed(move || package.with(|p| voice.browser.working.with(|w| w.contains(p))));
    let replacing = computed(move || replace.get() && !others.with(Vec::is_empty));
    let chosen = computed(move || {
        other
            .get()
            .filter(|o| others.with(|all| all.contains(o)))
            .or_else(|| others.with(|all| all.first().cloned()))
    });
    let done = close.clone();
    view()
        .gap(px(10.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::DANGER_LINE)
        .bg(theme::DANGER_WASH)
        .child(
            text(move || {
                if users.with(|u| u.is_none()) {
                    return users.error().unwrap_or_else(|| "正在读取使用情况…".into());
                }
                let (needed_by, used_by) = (needed_by.get(), used_by.get());
                if !needed_by.is_empty() {
                    format!("{}还需要它，请先删除。", needed_by.join("、")).into()
                } else if !used_by.is_empty() {
                    format!("{}正在使用这个包。", used_by.join("、")).into()
                } else {
                    "删除这个模型包？再次使用需要重新下载。".into()
                }
            })
            .text_size(px(12.5))
            .text_color(theme::INK),
        )
        .child(when(
            move || ready.get() && !used_by.with(Vec::is_empty) && slot.is_some() && !others.with(Vec::is_empty),
            move || {
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        segmented()
                            .label("移除后")
                            .options(Choice::list(&[
                                ("disable", "停用对应槽位"),
                                ("replace", "切换到其他模型"),
                            ]))
                            .value(move || SharedString::from(if replace.get() { "replace" } else { "disable" }))
                            .on_change(move |v: &SharedString| replace.set(*v == "replace")),
                    )
                    .child(when(replacing, move || {
                        select()
                            .label("改用的模型")
                            .width(240.0)
                            .options(move || {
                                voice.inventory.with(|i| {
                                    others.with(|all| {
                                        all.iter()
                                            .filter_map(|p| {
                                                Some(Choice::new(p.canonical_key(), labels::package_title(i?, p)))
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                })
                            })
                            .value(move || {
                                chosen.with(|c| {
                                    c.as_ref()
                                        .map(|c| SharedString::from(c.canonical_key()))
                                        .unwrap_or_default()
                                })
                            })
                            .on_change(move |key: &SharedString| {
                                other.set(PackageRef::parse_canonical_key(key));
                            })
                    }))
            },
        ))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .disabled(working)
                        .on_press(close),
                )
                .child(when(ready, move || {
                    let done = done.clone();
                    button()
                        .label(move || {
                            if used_by.with(Vec::is_empty) {
                                "确认删除"
                            } else if replacing.get() {
                                "切换并移除"
                            } else {
                                "停用并移除"
                            }
                        })
                        .tone(ButtonTone::Danger)
                        .small(true)
                        .busy(working)
                        .on_press(move || {
                            let instead = if used_by.with_untracked(Vec::is_empty) {
                                Instead::Nothing
                            } else if replacing.get_untracked() {
                                chosen.get_untracked().map_or(Instead::Disable, Instead::Replace)
                            } else {
                                Instead::Disable
                            };
                            let done = done.clone();
                            let package = package.get_untracked();
                            work::delete(voice, slot, package, instead, move |kept| {
                                if !kept {
                                    done();
                                }
                            });
                        })
                })),
        )
}

/// A package that is installed without an entry in the catalog.
pub fn imported(voice: Voice, receipt: ReadSignal<InstalledPackageReceipt>) -> impl IntoElement {
    let package = computed(move || receipt.with(|r| r.package.clone()));
    let kind = receipt.with_untracked(|r| r.kind);
    let slot = slot_of(kind);
    let open = signal(false);
    let some = computed(move || Some(receipt.get()));
    let lost = computed(move || receipt.with(|r| r.needs_relocate));
    let incompatible = computed(move || {
        receipt.with(|r| kiki_desktop_core::voice_commands::package_usability_error(r))
    });
    let used = computed(move || {
        if incompatible.with(Option::is_some) {
            return None;
        }
        slot.and_then(|slot| package.with(|p| work::used(&voice.bound(slot), voice.slot_state(slot).as_ref(), p)))
    });
    let ready = computed(move || {
        incompatible.with(Option::is_none)
            && slot
                .and_then(|slot| package.with(|p| voice.setup(slot, p)))
                .is_none_or(|s| s.runtime_ready)
    });
    cell()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(220.0))
                        .gap(px(2.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    text(move || receipt.with(|r| r.name.clone()))
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::INK),
                                )
                                .child(when(lost, || badge().label("需重新定位").tone(Tone::Warn)))
                                .child(when(
                                    move || incompatible.with(Option::is_some),
                                    || badge().label("需迁移").tone(Tone::Warn),
                                ))
                                .child(when(
                                    move || !ready.get() && incompatible.with(Option::is_none),
                                    || badge().label("缺运行时").tone(Tone::Warn),
                                ))
                                .child(when(
                                    move || used.get().is_some(),
                                    move || {
                                        badge().label(move || match used.get() {
                                            Some(work::Used::Now) => "使用中",
                                            _ => "下次使用",
                                        })
                                    },
                                )),
                        )
                        .child(small(move || {
                            receipt.with(|r| {
                                format!(
                                    "{} · {} · {}",
                                    labels::kind(r.kind),
                                    labels::engine(&r.engine),
                                    labels::bytes(Some(r.expanded_bytes))
                                )
                            })
                        }))
                        .child(failure(move || {
                            package
                                .with(|p| voice.browser.failures.with(|f| f.get(p).cloned()))
                                .or_else(|| receipt.with(|r| voice.cannot_run(&r.engine)))
                                .or_else(|| incompatible.get().map(Into::into))
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(when(lost, move || {
                            button().label("重新定位").small(true).on_press(move || {
                                voice
                                    .browser
                                    .relocating
                                    .set(Some(receipt.with_untracked(|r| import::Found {
                                        name: r.name.clone(),
                                        engine: r.engine.clone(),
                                        kind: r.kind,
                                        handling: LocalImportHandling::Link,
                                    })));
                                voice.browser.drawer.set(Some(Drawer::Import));
                            })
                        }))
                        .child(slot.map(|slot| {
                            when(
                                move || !lost.get() && used.get().is_none(),
                                move || {
                                    button()
                                        .label(if slot == VoiceSlot::Tts {
                                            "用于播报"
                                        } else {
                                            "用于识别"
                                        })
                                        .tone(ButtonTone::Primary)
                                        .small(true)
                                        .disabled(move || !ready.get() || voice.switching.with(Option::is_some))
                                        .on_press(move || {
                                            super::use_package(voice, slot, package.get_untracked());
                                        })
                                },
                            )
                        }))
                        .child(
                            button()
                                .label(move || if open.get() { "收起" } else { "详情" })
                                .small(true)
                                .on_press(move || open.update(|o| *o = !*o)),
                        ),
                ),
        )
        .child(when(open, move || {
            view()
                .gap(px(12.0))
                .child(installed(some))
                .child(actions(voice, slot, kind, package))
        }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_typed_value_keeps_its_kind() {
        assert_eq!(typed("1.25"), json!(1.25));
        assert_eq!(typed(" true "), json!(true));
        assert_eq!(typed("zf_001"), json!("zf_001"));
        assert_eq!(typed(""), json!(""));
        assert_eq!(shown(&json!("a")), "a");
        assert_eq!(shown(&json!([1])), "[1]");
    }

    #[test]
    fn too_little_space_is_told() {
        let plan = DownloadPlanResult {
            target_dir: String::new(),
            missing: Vec::new(),
            reused: Vec::new(),
            new_download_bytes: Some(10),
            expanded_bytes: Some(20),
            peak_temp_bytes: Some(30),
            available_disk_bytes: Some(29),
            missing_runtime_choices: Vec::new(),
        };
        assert!(free_space(&plan).ends_with("（空间不足）"));
        let plan = DownloadPlanResult {
            available_disk_bytes: Some(30),
            ..plan
        };
        assert_eq!(free_space(&plan), "30 B");
    }
}
