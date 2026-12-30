//! 从链接添加: finding a model behind an address, and the places to look in.

use std::collections::BTreeSet;

use kiki_dive_contract::voice_hub::{
    GetVoiceDefinitionRequest, HttpHeader, ModelCatalogEntry, PackageRef, RemoveVoiceDefinitionRequest,
    ResolveVoiceSourceRequest, ResolveVoiceSourceResult, ResolvedSourceFile, SaveVoiceDefinitionRequest,
    VoiceDefinitionKind, VoiceSourceDefinition, VoiceSourceKind,
};
use nsh_core::prelude::*;

use super::{
    super::{
        Voice, api,
        editor::{
            draft::Row,
            fields::{fold, line, table_of},
        },
        labels,
        service::labelled,
        undo,
    },
    import::{engines, kinds},
    work::{self, Asked},
};
use crate::{
    settings::{
        bound::{name_of, value_named},
        job::failure,
    },
    theme,
    ui::{
        ButtonTone, Choice, Icon, button, cell, checkbox, icon_button, number_field, select, settings_group,
        text_field, toggle,
    },
};

/// A place to look in, as typed.
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    id: String,
    name: String,
    kind: VoiceSourceKind,
    base_url: String,
    repo: String,
    revision: String,
    headers: Vec<Row>,
    proxy: String,
    priority: i32,
    mirrors_first: bool,
    auth_ref: Option<String>,
    /// The id and revision of the saved one it was read from.
    read_as: Option<(String, u64)>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "自定义模型源".to_owned(),
            kind: VoiceSourceKind::Hf,
            base_url: String::new(),
            repo: String::new(),
            revision: String::new(),
            headers: Vec::new(),
            proxy: String::new(),
            priority: 10,
            mirrors_first: false,
            auth_ref: None,
            read_as: None,
        }
    }
}

fn text_of(value: &str) -> Option<String> {
    Some(value.trim().to_owned()).filter(|v| !v.is_empty())
}

impl Draft {
    fn of(source: VoiceSourceDefinition, revision: u64) -> Self {
        Self {
            read_as: Some((source.id.clone(), revision)),
            id: source.id,
            name: source.name,
            kind: source.kind,
            base_url: source.base_url.unwrap_or_default(),
            repo: source.repo.unwrap_or_default(),
            revision: source.revision.unwrap_or_default(),
            headers: source.headers.iter().map(|h| Row::new(&h.name, &h.value)).collect(),
            proxy: source.proxy.unwrap_or_default(),
            priority: source.priority,
            mirrors_first: source.mirrors_first,
            auth_ref: source.auth_ref,
        }
    }

    fn definition(&self) -> Result<VoiceSourceDefinition, String> {
        let base_url = text_of(&self.base_url);
        if base_url.is_none() && self.kind != VoiceSourceKind::Hf {
            return Err("请填写 Base URL。".to_owned());
        }
        Ok(VoiceSourceDefinition {
            id: text_of(&self.id).ok_or("请填写来源标识（ID）。")?,
            name: text_of(&self.name).ok_or("请填写来源名称。")?,
            kind: self.kind,
            base_url,
            repo: text_of(&self.repo),
            revision: text_of(&self.revision),
            headers: self
                .headers
                .iter()
                .filter(|h| !h.name.trim().is_empty() || !h.value.is_empty())
                .map(|h| match text_of(&h.name) {
                    Some(name) => Ok(HttpHeader {
                        name,
                        value: h.value.clone(),
                    }),
                    None => Err("请求头里有一项没有名称。".to_owned()),
                })
                .collect::<Result<_, _>>()?,
            proxy: text_of(&self.proxy),
            priority: self.priority,
            mirrors_first: self.mirrors_first,
            auth_ref: self.auth_ref.clone(),
        })
    }
}

type Said = Signal<Option<Result<SharedString, SharedString>>>;

pub fn drawer(voice: Voice) -> impl IntoElement {
    // The saved source looked in, and its editor.
    let source = signal(SharedString::default());
    let draft = signal(None::<Draft>);
    let said: Said = signal(None);
    let busy = signal(false);
    let here = Owner::current();
    let edit = move |id: String| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        said.set(None);
        let read = voice.store.call(move |app| {
            api::get_voice_definition(
                app,
                GetVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Source,
                    id,
                    revision: None,
                },
            )
        });
        voice.spawn(async move {
            let read = read.await;
            if busy.try_get().is_none() {
                return;
            }
            busy.set(false);
            match read {
                Ok(record) => match record.source {
                    Some(source) => draft.set(Some(Draft::of(source, record.revision))),
                    None => said.set(Some(Err("没有读到这个来源。".into()))),
                },
                Err(message) => said.set(Some(Err(message.into()))),
            }
        });
    };
    let remove = move || {
        let id = source.get_untracked().to_string();
        if id.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        said.set(None);
        let gone = id.clone();
        let done = voice.store.call(move |app| {
            api::remove_voice_definition(
                app,
                RemoveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Source,
                    id,
                },
            )
        });
        let done = async move {
            let done = done.await;
            voice.look_again();
            let (result, removed) = done?;
            if removed.is_some() && voice.owner.is_live() {
                voice.removed.set(removed);
            }
            if result.removed {
                Ok(())
            } else {
                Err("来源正在使用，没有删除。".to_owned())
            }
        };
        voice.store.finish(here, "没能删除来源", done, move |done| {
            busy.set(false);
            match done {
                Ok(()) => {
                    if source.with_untracked(|s| *s == *gone.as_str()) {
                        source.set(SharedString::default());
                        draft.set(None);
                    }
                }
                Err(message) => said.set(Some(Err(message.into()))),
            }
        });
    };
    settings_group()
        .title("从链接添加")
        .action(
            icon_button()
                .icon(Icon::X)
                .label("关闭从链接添加")
                .on_press(move || voice.browser.drawer.set(None)),
        )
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
                                .label("已存来源")
                                .width(260.0)
                                .options(move || {
                                    let mut choices = vec![Choice::new("", "不使用已存来源（直接访问）")];
                                    voice.inventory.with(|i| {
                                        if let Some(i) = i {
                                            choices.extend(i.sources.iter().map(|s| {
                                                Choice::new(s.id.clone(), s.name.clone()).note(s.summary.clone())
                                            }));
                                        }
                                    });
                                    choices
                                })
                                .value(source)
                                .on_change(move |id: &SharedString| {
                                    source.set(id.clone());
                                    draft.set(None);
                                    said.set(None);
                                }),
                        )
                        .child(when(
                            move || source.with(|s| s.is_empty()),
                            move || {
                                button()
                                    .label("新建来源")
                                    .icon(Icon::Plus)
                                    .small(true)
                                    .on_press(move || draft.set(Some(Draft::default())))
                            },
                        ))
                        .child(when(
                            move || !source.with(|s| s.is_empty()),
                            move || {
                                view()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(button().label("编辑来源").small(true).busy(busy).on_press(move || {
                                        edit(source.get_untracked().to_string());
                                    }))
                                    .child(
                                        button()
                                            .label("删除来源")
                                            .tone(ButtonTone::Danger)
                                            .small(true)
                                            .busy(busy)
                                            .on_press(remove),
                                    )
                            },
                        )),
                )
                .child(when(
                    move || said.with(|s| matches!(s, Some(Ok(_)))),
                    move || {
                        text(move || said.get().and_then(Result::ok).unwrap_or_default())
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY)
                    },
                ))
                .child(failure(move || said.get().and_then(Result::err))),
        )
        .child(undo(voice, |removed| removed.slot().is_none()))
        .child(when(
            move || draft.with(Option::is_some),
            move || source_form(voice, draft, source, said),
        ))
        .child(resolver(voice, source))
}

fn source_form(
    voice: Voice,
    draft: Signal<Option<Draft>>,
    source: Signal<SharedString>,
    said: Said,
) -> impl IntoElement {
    let saving = signal(false);
    let form = Owner::current();
    let edit = move |change: &dyn Fn(&mut Draft)| {
        draft.update(|d| {
            if let Some(d) = d {
                change(d);
            }
        });
    };
    let field = move |label: &'static str,
                      placeholder: &'static str,
                      get: fn(&Draft) -> &String,
                      set: fn(&mut Draft) -> &mut String| {
        labelled(
            label,
            text_field()
                .label(label)
                .placeholder(SharedString::from(placeholder))
                .immediate(true)
                .value(move || {
                    draft.with(|d| {
                        d.as_ref()
                            .map(|d| SharedString::from(get(d).clone()))
                            .unwrap_or_default()
                    })
                })
                .on_change(move |text: &SharedString| {
                    edit(&|d| *set(d) = text.to_string());
                }),
        )
    };
    let save = move || {
        let Some(sent) = draft.get_untracked() else {
            return;
        };
        if saving.get_untracked() {
            return;
        }
        let definition = match sent.definition() {
            Ok(definition) => definition,
            Err(message) => {
                said.set(Some(Err(message.into())));
                return;
            }
        };
        let (loaded, expected) = sent.read_as.unwrap_or_default();
        saving.set(true);
        said.set(None);
        let done = voice.store.call(move |app| {
            api::save_voice_definition(
                app,
                SaveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Source,
                    id: definition.id.clone(),
                    expected_revision: Some(expected),
                    provider: None,
                    source: Some(definition),
                },
                loaded,
            )
        });
        let done = async move {
            let done = done.await;
            voice.look_again();
            done
        };
        voice.store.finish(form, "来源没有保存", done, move |done| {
            saving.set(false);
            match done {
                Ok(saved) => {
                    source.set(saved.record.id.into());
                    said.set(Some(Ok("已保存来源。".into())));
                    draft.set(None);
                }
                Err(message) => said.set(Some(Err(message.into()))),
            }
        });
    };
    cell()
        .bg(theme::SURFACE_SUBTLE)
        .child(
            line()
                .child(field("来源名称", "", |d| &d.name, |d| &mut d.name))
                .child(field("来源标识（ID）", "my-mirror", |d| &d.id, |d| &mut d.id)),
        )
        .child(
            line()
                .child(labelled(
                    "类型",
                    select()
                        .label("来源类型")
                        .width(240.0)
                        .options(Choice::list(&[
                            ("hf", "Hugging Face / 兼容镜像"),
                            ("url", "直链地址"),
                            ("mirror", "自定义镜像源"),
                        ]))
                        .value(move || draft.with(|d| d.as_ref().map(|d| name_of(&d.kind)).unwrap_or_default()))
                        .on_change(move |kind: &SharedString| {
                            if let Ok(kind) = value_named::<VoiceSourceKind>(kind) {
                                edit(&|d| d.kind = kind);
                            }
                        }),
                ))
                .child(field(
                    "Base URL",
                    "https://huggingface.co",
                    |d| &d.base_url,
                    |d| &mut d.base_url,
                )),
        )
        .child(
            line()
                .child(field("默认仓库", "owner/repo", |d| &d.repo, |d| &mut d.repo))
                .child(field("默认修订", "main", |d| &d.revision, |d| &mut d.revision))
                .child(field(
                    "代理地址",
                    "http://127.0.0.1:7890",
                    |d| &d.proxy,
                    |d| &mut d.proxy,
                )),
        )
        .child(fold("高级参数", move || {
            view()
                .gap(px(10.0))
                .child(labelled(
                    "优先级",
                    view().items_start().child(
                        number_field()
                            .label("优先级")
                            .min(-1_000.0)
                            .max(1_000.0)
                            .value(move || draft.with(|d| f64::from(d.as_ref().map_or(0, |d| d.priority))))
                            .on_change(move |n: &f64| {
                                let n = *n as i32;
                                edit(&|d| d.priority = n);
                            }),
                    ),
                ))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            text("优先使用镜像")
                                .text_size(px(12.5))
                                .text_color(theme::INK_SECONDARY),
                        )
                        .child(
                            toggle()
                                .label("优先使用镜像")
                                .on(move || draft.with(|d| d.as_ref().is_some_and(|d| d.mirrors_first)))
                                .on_change(move |on: &bool| {
                                    let on = *on;
                                    edit(&|d| d.mirrors_first = on);
                                }),
                        ),
                )
                .child(table_of(
                    "请求头",
                    "添加请求头",
                    computed(move || draft.with(|d| d.as_ref().map(|d| d.headers.clone()).unwrap_or_default())),
                    move |change| edit(&|d| change(&mut d.headers)),
                ))
        }))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || if saving.get() { "保存中…" } else { "保存来源" })
                        .tone(ButtonTone::Primary)
                        .small(true)
                        .busy(saving)
                        .on_press(save),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .disabled(saving)
                        .on_press(move || draft.set(None)),
                ),
        )
}

fn plain_field(label: &'static str, placeholder: &'static str, value: Signal<SharedString>) -> impl IntoElement {
    labelled(
        label,
        text_field()
            .label(label)
            .placeholder(SharedString::from(placeholder))
            .immediate(true)
            .value(value)
            .on_change(move |text: &SharedString| value.set(text.clone())),
    )
}

/// The paths in a list written with commas, spaces or lines between.
fn paths(list: &str) -> Vec<String> {
    list.split([',', '，', '\n', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

fn resolver(voice: Voice, source: Signal<SharedString>) -> impl IntoElement {
    let address = signal(SharedString::default());
    let revision = signal(SharedString::default());
    let engine = signal(SharedString::default());
    let kind = signal(SharedString::default());
    let filter = signal(SharedString::default());
    let found = signal(None::<ResolveVoiceSourceResult>);
    let marked = signal(BTreeSet::<String>::new());
    let resolving = signal(false);
    let error = signal(None::<SharedString>);
    let asked = signal(0_u64);
    let form = Owner::current();
    // What was found, or is still looked for, is about what was asked.
    effect(move || {
        for part in [address, revision, engine, kind, source] {
            part.with(|_| {});
        }
        asked.update(|n| *n += 1);
        resolving.set(false);
        found.set(None);
        error.set(None);
    });
    let resolve = move |only: Vec<String>| {
        if resolving.get_untracked() {
            return;
        }
        let trimmed = |value: Signal<SharedString>| text_of(&value.get_untracked());
        let address = trimmed(address);
        let source_ref = trimmed(source);
        if address.is_none() && source_ref.is_none() {
            error.set(Some("请填写模型地址，或选择已存来源。".into()));
            return;
        }
        let narrowed = !only.is_empty();
        // `owner/repo` names a repository rather than an address.
        let (url, repo) = match address {
            Some(address) if address.contains("://") => (Some(address), None),
            other => (None, other),
        };
        let request = ResolveVoiceSourceRequest {
            source_ref,
            url,
            repo,
            revision: trimmed(revision),
            paths: if narrowed { only } else { paths(&filter.get_untracked()) },
            engine_hint: trimmed(engine),
            kind_hint: value_named(&kind.get_untracked()).ok(),
        };
        resolving.set(true);
        error.set(None);
        let answer = voice.store.call(move |app| api::resolve_voice_source(app, request));
        let of = asked.get_untracked();
        let done = async move {
            let answer = answer.await;
            if asked.get_untracked() != of {
                return;
            }
            resolving.set(false);
            match answer {
                Ok(result) => {
                    if !narrowed {
                        marked.set(result.files.iter().map(|f| f.path.clone()).collect());
                    }
                    found.set(Some(result));
                }
                Err(message) => {
                    found.set(None);
                    error.set(Some(message.into()));
                }
            }
        };
        // The button may go with the files it is under.
        form.run(|| spawn(done));
    };
    cell()
        .child(
            line()
                .child(plain_field(
                    "模型地址或仓库",
                    "https://huggingface.co/owner/repo 或 owner/repo",
                    address,
                ))
                .child(plain_field("修订或分支", "main", revision)),
        )
        .child(
            line()
                .child(labelled(
                    "引擎提示",
                    select()
                        .label("引擎提示")
                        .options(engines("自动识别"))
                        .value(engine)
                        .on_change(move |e: &SharedString| engine.set(e.clone())),
                ))
                .child(labelled(
                    "类型提示",
                    select()
                        .label("类型提示")
                        .options(kinds())
                        .value(kind)
                        .on_change(move |k: &SharedString| kind.set(k.clone())),
                ))
                .child(plain_field("文件路径过滤", "model.onnx, tokens.txt", filter)),
        )
        .child(failure(error))
        .child(
            view().items_start().child(
                button()
                    .label(move || {
                        if resolving.get() {
                            "正在解析…"
                        } else {
                            "解析远端清单"
                        }
                    })
                    .tone(ButtonTone::Primary)
                    .small(true)
                    .busy(resolving)
                    .on_press(move || resolve(Vec::new())),
            ),
        )
        .child(when(
            move || found.with(Option::is_some),
            move || {
                results(voice, source, found, marked, resolving, move || {
                    resolve(marked.get_untracked().into_iter().collect());
                })
            },
        ))
}

fn results(
    voice: Voice,
    source: Signal<SharedString>,
    found: Signal<Option<ResolveVoiceSourceResult>>,
    marked: Signal<BTreeSet<String>>,
    resolving: Signal<bool>,
    again: impl Fn() + 'static,
) -> impl IntoElement {
    let files = computed(move || found.with(|f| f.as_ref().map(|f| f.files.clone()).unwrap_or_default()));
    let candidates = computed(move || found.with(|f| f.as_ref().map(|f| f.candidates.clone()).unwrap_or_default()));
    view()
        .gap(px(10.0))
        .child(
            text(move || {
                found.with(|f| {
                    let revision = f.as_ref().map(|f| f.resolved_revision.clone());
                    format!(
                        "固定修订 {} · {} 个文件",
                        revision.unwrap_or_default(),
                        files.with(Vec::len)
                    )
                })
            })
            .selectable(true)
            .text_size(px(12.5))
            .text_color(theme::INK),
        )
        .child(each(
            files,
            |file: &ResolvedSourceFile| file.path.clone(),
            move |file, _| {
                let path = file.with_untracked(|f| f.path.clone());
                let on = {
                    let path = path.clone();
                    move || marked.with(|m| m.contains(&path))
                };
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(checkbox().label(path.clone()).on(on).on_change(move |on: &bool| {
                        marked.update(|m| {
                            if *on {
                                m.insert(path.clone());
                            } else {
                                m.remove(&path);
                            }
                        });
                    }))
                    .child(
                        text(move || file.with(|f| format!("{} · {}", f.path, labels::bytes(f.bytes))))
                            .flex_shrink_1()
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY),
                    )
            },
        ))
        .child(when(move || files.with(Vec::len) > 1, {
            let again = std::rc::Rc::new(again);
            move || {
                let again = again.clone();
                view().items_start().child(
                    button()
                        .label("按所选文件重新解析")
                        .small(true)
                        .busy(resolving)
                        .disabled(move || marked.with(BTreeSet::is_empty))
                        .on_press(move || again()),
                )
            }
        }))
        .child(when(
            move || candidates.with(Vec::is_empty),
            || {
                text("没有从这些文件里认出可用的模型。")
                    .text_size(px(12.0))
                    .text_color(theme::WARN)
            },
        ))
        .child(each(
            candidates,
            |c: &ModelCatalogEntry| format!("{}@{}", c.id, c.revision),
            move |candidate, _| found_model(voice, source, candidate),
        ))
}

fn found_model(
    voice: Voice,
    source: Signal<SharedString>,
    candidate: ReadSignal<ModelCatalogEntry>,
) -> impl IntoElement {
    let package = computed(move || {
        candidate.with(|c| {
            c.packages
                .iter()
                .find(|p| p.key == c.default_package)
                .or(c.packages.first())
                .map(|p| labels::package_of(c, p))
        })
    });
    let job = computed(move || {
        package.with(|p: &Option<PackageRef>| voice.jobs.with(|jobs| work::job_of(jobs, p.as_ref()?).cloned()))
    });
    let busy = computed(move || {
        let at_work = job.with(|j| j.as_ref().is_some_and(|j| !j.phase.is_terminal()));
        at_work
            || package.with(|p| {
                p.as_ref()
                    .is_some_and(|p| voice.browser.working.with(|w| w.contains(p)))
            })
    });
    let installed = computed(move || {
        package.with(|p| {
            voice
                .inventory
                .with(|i| i.is_some_and(|i| p.as_ref().is_some_and(|p| labels::receipt(i, p).is_some())))
        })
    });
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
                    text(move || candidate.with(|c| c.name.clone()))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::INK),
                )
                .child(
                    text(move || {
                        if let Some(job) = job.get().filter(labels::queued) {
                            return format!("{} · {}", labels::job_state(&job), labels::progress(&job));
                        }
                        candidate.with(|c| {
                            let bytes = c.packages.first().and_then(|p| labels::package_bytes(p, false));
                            format!(
                                "{} · {} · 下载 {}",
                                labels::kind(c.kind),
                                labels::engine(&c.engine),
                                labels::bytes(bytes)
                            )
                        })
                    })
                    .text_size(px(12.0))
                    .text_color(theme::INK_SECONDARY),
                )
                .child(failure(move || {
                    package.with(|p| voice.browser.failures.with(|f| f.get(p.as_ref()?).cloned()))
                })),
        )
        .child(
            button()
                .label(move || if installed.get() { "已安装" } else { "开始下载" })
                .icon(Some(Icon::Download))
                .small(true)
                .busy(busy)
                .disabled(installed)
                .on_press(move || {
                    let Some(package) = package.get_untracked() else {
                        return;
                    };
                    let asked = Asked {
                        runtime: None,
                        source_ref: text_of(&source.get_untracked()),
                    };
                    work::download(voice, package, asked);
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_source_comes_back_as_it_was() {
        let source = VoiceSourceDefinition {
            id: "m".to_owned(),
            name: "镜像".to_owned(),
            kind: VoiceSourceKind::Mirror,
            base_url: Some("http://127.0.0.1:9".to_owned()),
            repo: None,
            revision: Some("v1".to_owned()),
            headers: vec![HttpHeader {
                name: "Authorization".to_owned(),
                value: "Bearer k".to_owned(),
            }],
            proxy: None,
            priority: -3,
            mirrors_first: true,
            auth_ref: Some("ref".to_owned()),
        };
        assert_eq!(Draft::of(source.clone(), 2).definition(), Ok(source));
    }

    #[test]
    fn paths_are_listed_as_people_write_them() {
        assert_eq!(paths("a.onnx, b/c.txt\n d，e"), ["a.onnx", "b/c.txt", "d", "e"]);
        assert!(paths(" ").is_empty());
    }
}
