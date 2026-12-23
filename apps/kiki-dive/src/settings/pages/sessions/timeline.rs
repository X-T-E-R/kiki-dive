//! The conversation being read, on the right.

use std::time::Duration;

use kiki_desktop_core::{
    commands,
    session_trace::{NoticeLevel, SessionStatus, ToolCallStatus},
};
use nsh_base::{TextViewImageContext, text_view::Image as Pictured};
use nsh_core::prelude::*;

use super::{
    catalog::Entry,
    format,
    list::sure,
    records::Records,
    shots,
    trace::{CONTEXT, Context, Group, Line, Message, Notice, Reply, Shared, Step, StepKind, Tool, Trace, clip},
};
use crate::{
    theme,
    ui::{ButtonTone, Icon, Tone, badge, button, hint, icon, icon_button, notice},
};

/// Of the text, whatever the window's.
const MEASURE: f32 = 780.0;
/// The thumbnails of a closed group.
const THUMBNAILS: usize = 6;
const COPIED: Duration = Duration::from_millis(1500);

pub fn timeline(records: Records) -> impl IntoElement {
    view()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .bg(theme::CANVAS)
        // Each conversation starts at its top, with nothing of the one before.
        .child(dynamic(move || match records.selected.get() {
            Some(id) => untracked(|| conversation(records, id).into_element()),
            None => when(
                move || records.entries.with(Option::is_some),
                || message("选择一个会话查看完整轨迹"),
            )
            .into_element(),
        }))
}

fn message(title: &'static str) -> View {
    view()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .p(px(24.0))
        .child(
            text(title)
                .text_size(px(14.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK_SECONDARY),
        )
}

fn conversation(records: Records, id: SharedString) -> impl IntoElement {
    let of = id.clone();
    let trace = computed(move || {
        records.trace.with(|trace| {
            let (id, trace) = trace.as_ref()?;
            (*id == of).then(|| trace.clone())
        })
    });
    let failed = move || records.trace_problem.with(Option::is_some);
    let again = move || records.read_trace(id.clone());
    let retry = again.clone();
    let readable = computed(move || records.current.with(|e| e.as_ref().is_none_or(|e| e.is_readable())));
    let problem = move || records.current.with(|e| e.as_ref()?.problem.clone());
    let read = move || {
        let (again, retry) = (again.clone(), retry.clone());
        view()
            .flex_1()
            .min_h(px(0.0))
            .child(when(
                move || problem().is_some(),
                move || {
                    view()
                        .px(px(24.0))
                        .pt(px(12.0))
                        .child(notice().tone(Tone::Warn).title(move || problem().unwrap_or_default()))
                },
            ))
            .child(when(
                move || failed() && trace.with(Option::is_some),
                move || {
                    let again = again.clone();
                    view().px(px(24.0)).pt(px(12.0)).child(
                        notice()
                            .tone(Tone::Danger)
                            .title("无法读取该会话轨迹")
                            .note(move || records.trace_problem.get())
                            .action("重试")
                            .on_action(move || again()),
                    )
                },
            ))
            .child(
                when(move || trace.with(Option::is_some), move || lines(records, trace)).otherwise(move || {
                    let retry = retry.clone();
                    when(failed, move || {
                        let retry = retry.clone();
                        message("无法读取该会话轨迹")
                            .role(AccessibilityRole::Alert)
                            .child(
                                text(move || records.trace_problem.get().unwrap_or_default())
                                    .max_w(px(480.0))
                                    .selectable(true)
                                    .text_center()
                                    .text_size(px(12.5))
                                    .text_color(theme::DANGER),
                            )
                            .child(
                                button()
                                    .label("重试")
                                    .icon(Icon::RefreshCw)
                                    .small(true)
                                    .on_press(move || {
                                        records.trace_problem.set(None);
                                        retry();
                                    }),
                            )
                    })
                    .otherwise(|| message("正在加载会话轨迹…"))
                }),
            )
    };
    view()
        .flex_1()
        .min_h(px(0.0))
        .child(head(records, trace, readable))
        .child(when(readable, read).otherwise(move || unreadable(records)))
}

/// Why it cannot be read, and the one thing to do with it.
fn unreadable(records: Records) -> impl IntoElement {
    let entry = records.current;
    let asking = signal(false);
    let title = move || entry.with(|e| e.as_ref().map(|e| e.title.clone()).unwrap_or_default());
    let busy =
        computed(move || entry.with(|e| e.as_ref().is_some_and(|e| records.changing.with(|c| c.contains(&e.id)))));
    view()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(12.0))
        .p(px(24.0))
        .child(
            text(move || entry.with(|e| e.as_ref().and_then(|e| e.problem.clone()).unwrap_or_default()))
                .role(AccessibilityRole::Alert)
                .max_w(px(480.0))
                .selectable(true)
                .text_center()
                .text_size(px(13.0))
                .line_height(px(20.0))
                .text_color(theme::INK_SECONDARY),
        )
        .child(
            when(asking, move || {
                sure(
                    title,
                    move || {
                        asking.set(false);
                        if let Some(entry) = entry.get_untracked() {
                            records.delete(entry.id.clone());
                        }
                    },
                    move || asking.set(false),
                )
            })
            .otherwise(move || {
                button()
                    .label("永久删除")
                    .tone(ButtonTone::Danger)
                    .small(true)
                    .busy(busy)
                    .on_press(move || asking.set(true))
            }),
        )
}

fn head(records: Records, trace: Memo<Option<Shared<Trace>>>, readable: Memo<bool>) -> impl IntoElement {
    let entry = records.current;
    let of =
        move |read: fn(&Entry) -> SharedString| move || entry.with(|e| e.as_ref().map(|e| read(e)).unwrap_or_default());
    let is = move |read: fn(&Entry) -> bool| computed(move || entry.with(|e| e.as_ref().is_some_and(|e| read(e))));
    let (pinned, archived) = (is(|e| e.pinned), is(|e| e.archived));
    let busy =
        computed(move || entry.with(|e| e.as_ref().is_some_and(|e| records.changing.with(|c| c.contains(&e.id)))));
    let state = computed(move || {
        let status = entry.with(|e| e.as_ref().map(|e| e.status))?;
        let tone = match status {
            SessionStatus::Running => Tone::Ok,
            SessionStatus::Error | SessionStatus::Unreadable => Tone::Danger,
            SessionStatus::Interrupted => Tone::Warn,
            SessionStatus::Stopped => Tone::Neutral,
            SessionStatus::Completed => return None,
        };
        Some((status.label(), tone))
    });
    let groups = computed(move || {
        trace.with(|t| {
            t.as_ref()
                .map(|t| t.groups().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        })
    });
    let all_open = computed(move || {
        groups.with(|groups| {
            records
                .open
                .with(|open| !groups.is_empty() && groups.iter().all(|g| open.contains(g)))
        })
    });
    view()
        .flex_shrink_0()
        .gap(px(8.0))
        .px(px(24.0))
        .py(px(14.0))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            view()
                .flex_row()
                .items_start()
                .gap(px(12.0))
                .child(
                    text(of(|e| e.title.clone()))
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(2)
                        .role(AccessibilityRole::Header)
                        .text_size(px(15.0))
                        .line_height(px(21.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::INK),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_shrink_0()
                        .gap(px(4.0))
                        .child(when(
                            move || groups.with(|g| !g.is_empty()),
                            move || {
                                button()
                                    .label(move || if all_open.get() { "全部折叠" } else { "全部展开" })
                                    .tone(ButtonTone::Quiet)
                                    .small(true)
                                    .on_press(move || {
                                        let close = all_open.get_untracked();
                                        let groups = groups.get_untracked();
                                        records.open.update(|open| {
                                            if close {
                                                open.retain(|id| !groups.contains(id));
                                            } else {
                                                open.extend(groups);
                                            }
                                        });
                                    })
                            },
                        ))
                        .child(when(
                            move || readable.get() && !archived.get(),
                            move || {
                                button()
                                    .label(move || if pinned.get() { "取消置顶" } else { "置顶" })
                                    .icon(move || Some(if pinned.get() { Icon::PinOff } else { Icon::Pin }))
                                    .tone(ButtonTone::Quiet)
                                    .small(true)
                                    .busy(busy)
                                    .on_press(move || {
                                        if let Some(entry) = entry.get_untracked() {
                                            records.pin(&entry);
                                        }
                                    })
                            },
                        ))
                        .child(when(readable, move || {
                            button()
                                .label(move || if archived.get() { "取消归档" } else { "归档" })
                                .icon(Icon::Archive)
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .busy(busy)
                                .on_press(move || {
                                    if let Some(entry) = entry.get_untracked() {
                                        records.archive(&entry);
                                    }
                                })
                        })),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(when(
                    move || state.get().is_some(),
                    move || {
                        badge()
                            .label(move || state.get().map(|(label, _)| label).unwrap_or_default())
                            .tone(move || state.get().map(|(_, tone)| tone).unwrap_or_default())
                    },
                ))
                .child(badge().label(of(|e| e.engine().into())))
                .child(when(
                    move || entry.with(|e| e.as_ref().is_some_and(|e| e.model.is_some())),
                    move || badge().label(of(model)),
                ))
                .child(
                    text(of(facts))
                        .tabular_nums()
                        .text_size(px(11.5))
                        .text_color(theme::INK_FAINT),
                ),
        )
}

fn model(entry: &Entry) -> SharedString {
    let parts: Vec<_> = [&entry.model, &entry.effort]
        .into_iter()
        .flatten()
        .map(SharedString::as_str)
        .collect();
    parts.join(" · ").into()
}

fn facts(entry: &Entry) -> SharedString {
    if !entry.is_readable() {
        return format::bytes(entry.file_bytes).into();
    }
    let mut facts = vec![
        format!("耗时 {}", format::duration(entry.duration)),
        format!("{} 轮", entry.turns),
    ];
    if entry.tools > 0 {
        facts.push(format!("{} 步工具", entry.tools));
    }
    if entry.images > 0 {
        facts.push(format!("{} 张截图", entry.images));
    }
    if entry.input + entry.output > 0 {
        let cached = if entry.cached > 0 {
            format!("（缓存 {}）", format::count(entry.cached))
        } else {
            String::new()
        };
        facts.push(format!(
            "Token 入 {}{cached} / 出 {}",
            format::count(entry.input),
            format::count(entry.output)
        ));
    }
    facts.push(format::bytes(entry.file_bytes));
    facts.join(" · ").into()
}

fn lines(records: Records, trace: Memo<Option<Shared<Trace>>>) -> impl IntoElement {
    let lines = computed(move || {
        trace.with(|trace| {
            trace
                .as_ref()
                .map(|trace| records.open.with(|open| trace.lines(open)))
                .unwrap_or_default()
        })
    });
    list(
        move || lines.with(Vec::len),
        move |at| {
            let line = computed(move || lines.with(|l| l.get(at.index()).cloned()));
            view()
                .w_full()
                .items_center()
                .px(px(24.0))
                .child(view().w_full().max_w(px(MEASURE)).child(dynamic(move || {
                    let line = line.get();
                    untracked(|| match line {
                        Some(line) => shown(records, line),
                        None => view().into_element(),
                    })
                })))
        },
    )
    .keys(move || lines.with(|l| l.iter().map(Line::key).collect::<Vec<_>>()))
    .estimated_item_size(px(64.0))
    .content_padding_y(px(18.0))
    // While it runs its end stays in view, for a reader who is there.
    .follow_end(move || records.is_running().then_some(px(48.0)))
    .empty(
        text("这个会话还没有内容")
            .py(px(48.0))
            .text_center()
            .text_size(px(12.5))
            .text_color(theme::INK_FAINT),
    )
    .flex_1()
    .min_h(px(0.0))
    .test_id("sessions-timeline")
}

fn shown(records: Records, line: Line) -> AnyElement {
    match line {
        Line::Context(context) => initial(records, context).into_element(),
        Line::User(message) => said(records, message).into_element(),
        Line::Reply(reply) => answered(records, reply).into_element(),
        Line::Notice(notice) => told(notice).into_element(),
        Line::Group(group) => steps(records, group).into_element(),
        Line::Step(step) => view().pl(px(20.0)).child(self::step(records, step)).into_element(),
    }
}

fn copy(records: Records, content: SharedString) -> impl IntoElement {
    let copied = signal(false);
    icon_button()
        .icon(move || if copied.get() { Icon::Check } else { Icon::Copy })
        .label(move || if copied.get() { "已复制" } else { "复制" })
        .size(22.0)
        .on_press(move || {
            let content = content.to_string();
            spawn(async move {
                if set_clipboard_text(content).await == ClipboardWrite::Failed {
                    records.store.fail("写入剪贴板失败，请选中文字后手动复制。");
                    return;
                }
                copied.set(true);
                timer(COPIED).await;
                copied.set(false);
            });
        })
}

/// Shown while the pointer or the keyboard is on the message.
fn aside() -> View {
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(22.0))
        .opacity(0.0)
        .group_hover(|s| s.opacity(1.0))
        .group_focus_within(|s| s.opacity(1.0))
}

fn said(records: Records, message: Shared<Message>) -> impl IntoElement {
    let at = message.at;
    let words = message.text.clone();
    let empty = words.is_empty();
    view()
        .group()
        .items_end()
        .gap(px(4.0))
        .pt(px(14.0))
        .child(
            view()
                .max_w(relative(0.82))
                .px(px(13.0))
                .py(px(9.0))
                .rounded(px(13.0))
                .border_1()
                .border_color(theme::LINE)
                .bg(theme::SURFACE)
                .child(
                    text(if empty {
                        "（附带初始屏幕观察）".into()
                    } else {
                        words.clone()
                    })
                    .selectable(true)
                    .text_size(px(13.5))
                    .line_height(px(21.0))
                    .text_color(if empty { theme::INK_FAINT } else { theme::INK }),
                ),
        )
        .child(message.observation.clone().map(|seen| {
            text(seen)
                .max_w(relative(0.82))
                .text_size(px(11.5))
                .text_color(theme::INK_FAINT)
        }))
        .child((!message.shots.is_empty()).then(|| shots::thumbnails(records, &message.shots, THUMBNAILS)))
        .child(
            aside()
                .child(
                    text(move || format::ago(at, records.now.get()))
                        .tooltip(hint(format::date_time(at)))
                        .text_size(px(11.0))
                        .text_color(theme::INK_FAINT),
                )
                .child((!empty).then(|| copy(records, words))),
        )
}

fn answered(records: Records, reply: Shared<Reply>) -> impl IntoElement {
    let words = reply.text.clone();
    view()
        .group()
        .gap(px(4.0))
        .pt(px(8.0))
        .child(
            nsh_base::text_view()
                .markdown(Some(words.clone()))
                .selectable(true)
                // A reply may name any address: showing its pictures would
                // fetch them.
                .render_image(|image: &InContext<Pictured, TextViewImageContext>| {
                    text(format!("[图片] {}", image.0.alt)).text_color(theme::INK_FAINT)
                })
                .on_link_press(move |link: &nsh_base::TextViewLinkPressEvent| {
                    let url = link.url.to_string();
                    // A place in the reply itself.
                    if url.starts_with('#') {
                        return;
                    }
                    records.store.run(move |_| async move {
                        let opened = commands::open_external_url(&url);
                        match opened.error {
                            Some(why) if !opened.ok => Err(why),
                            _ => Ok(()),
                        }
                    });
                })
                .gap(px(8.0))
                .text_size(px(13.5))
                .line_height(px(22.0))
                .text_color(theme::INK),
        )
        .child(reply.note.clone().map(|why| {
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .text_color(theme::WARN)
                .child(icon(Icon::CircleAlert, 12.0))
                .child(text(why).text_size(px(11.5)))
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    text(reply.facts.clone())
                        .tabular_nums()
                        .text_size(px(11.0))
                        .text_color(theme::INK_FAINT),
                )
                .child(aside().child(copy(records, words))),
        )
}

fn told(notice: Shared<Notice>) -> impl IntoElement {
    let (sign, ink) = match notice.level {
        NoticeLevel::Info => (Icon::Clock, theme::INK_FAINT),
        NoticeLevel::Warning => (Icon::CircleAlert, theme::WARN),
        NoticeLevel::Error => (Icon::CircleAlert, theme::DANGER),
    };
    view()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .py(px(5.0))
        .text_color(ink)
        .child(view().h(px(18.0)).justify_center().child(icon(sign, 13.0)))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .child(
                    text(notice.title.clone())
                        .text_size(px(12.0))
                        .line_height(px(18.0))
                        .text_color(if notice.level == NoticeLevel::Info {
                            theme::INK_SECONDARY
                        } else {
                            ink
                        }),
                )
                .child(notice.detail.clone().map(|detail| {
                    text(detail)
                        .selectable(true)
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(theme::INK_FAINT)
                })),
        )
}

/// One step, or a group of them, on one line.
struct Act {
    id: SharedString,
    sign: Icon,
    title: SharedString,
    /// After the title, as far as there is room.
    note: Option<SharedString>,
    note_ink: AdaptiveColor,
    aside: Vec<SharedString>,
    status: ToolCallStatus,
    opens: bool,
}

fn act(records: Records, act: Act) -> impl IntoElement {
    let open = {
        let id = act.id.clone();
        computed(move || records.open.with(|open| open.contains(&id)))
    };
    let mut label = act.title.to_string();
    if let Some(note) = &act.note {
        label.push_str(" · ");
        label.push_str(note);
    }
    let (opens, id) = (act.opens, act.id.clone());
    nsh_base::button()
        .accessibility_label(label)
        .disabled(!opens)
        .expanded(move || opens.then(|| open.get()))
        .on_press(move || records.toggle(&id))
        .group()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_h(px(28.0))
        .px(px(6.0))
        .rounded(px(6.0))
        .when(opens, |s| s.hover(|s| s.bg(theme::WASH)))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .child(view().text_color(theme::INK_FAINT).child(icon(act.sign, 14.0)))
        .child(
            text(act.title)
                .flex_shrink(1.0)
                .number_of_lines(1)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK_SECONDARY),
        )
        .child(
            text(act.note.unwrap_or_default())
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(12.0))
                .text_color(act.note_ink),
        )
        .children(act.aside.into_iter().map(|fact| {
            text(fact)
                .flex_shrink_0()
                .tabular_nums()
                .text_size(px(11.0))
                .text_color(theme::INK_FAINT)
        }))
        .child(mark(act.status, records.store.still))
        .child(opens.then(|| {
            view()
                .text_color(theme::INK_FAINT)
                .opacity(0.35)
                .group_hover(|s| s.opacity(1.0))
                .child(icon(
                    move || {
                        if open.get() {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        }
                    },
                    12.0,
                ))
        }))
}

/// How a step ended, unless well.
fn mark(status: ToolCallStatus, still: Memo<bool>) -> Option<impl IntoElement> {
    let (sign, ink) = match status {
        ToolCallStatus::Running => (Icon::RefreshCw, theme::INK_SECONDARY),
        ToolCallStatus::Error => (Icon::X, theme::DANGER),
        ToolCallStatus::Interrupted => (Icon::CircleAlert, theme::WARN),
        ToolCallStatus::Stopped => (Icon::Minus, theme::INK_FAINT),
        ToolCallStatus::Succeeded => return None,
    };
    Some(
        view()
            .flex_shrink_0()
            .text_color(ink)
            .style_when(move || status == ToolCallStatus::Running && !still.get(), |s| s.animate_spin())
            .role(AccessibilityRole::Image)
            .label(status.label())
            .tooltip(hint(status.label()))
            .child(icon(sign, 12.0)),
    )
}

fn steps(records: Records, group: Shared<Group>) -> impl IntoElement {
    let id = group.id.clone();
    let closed = computed(move || records.open.with(|open| !open.contains(&id)));
    let pictures = group.clone();
    view()
        .pt(px(8.0))
        .gap(px(6.0))
        .child(act(
            records,
            Act {
                id: group.id.clone(),
                sign: Icon::Activity,
                title: group.summary.clone(),
                note: group.failed.clone(),
                note_ink: theme::DANGER,
                aside: [group.tokens.clone(), group.duration.clone()]
                    .into_iter()
                    .flatten()
                    .collect(),
                status: if group.running {
                    ToolCallStatus::Running
                } else {
                    ToolCallStatus::Succeeded
                },
                opens: true,
            },
        ))
        .child((!group.shots.is_empty()).then(move || {
            when(closed, move || {
                view()
                    .pl(px(28.0))
                    .child(shots::thumbnails(records, &pictures.shots, THUMBNAILS))
            })
        }))
}

fn step(records: Records, step: Shared<Step>) -> impl IntoElement {
    let id = step.id.clone();
    let open = {
        let id = id.clone();
        computed(move || records.open.with(|open| open.contains(&id)))
    };
    let flat = |sign, title: SharedString, note, aside: Vec<SharedString>, opens| Act {
        id: id.clone(),
        sign,
        title,
        note,
        note_ink: theme::INK_FAINT,
        aside,
        status: ToolCallStatus::Succeeded,
        opens,
    };
    let row = match &step.kind {
        StepKind::Thinking {
            summary,
            tokens,
            duration,
            ..
        } => flat(
            Icon::Brain,
            "思考".into(),
            Some(summary.clone()),
            [tokens.clone(), duration.clone()].into_iter().flatten().collect(),
            true,
        ),
        StepKind::Tool(tool) => Act {
            id: id.clone(),
            sign: tool_sign(&tool.name),
            title: tool.title.clone(),
            note: tool.result.clone(),
            note_ink: if tool.status == ToolCallStatus::Error {
                theme::DANGER
            } else {
                theme::INK_FAINT
            },
            aside: tool.duration.clone().into_iter().collect(),
            status: tool.status,
            opens: true,
        },
        StepKind::Frame(shot) => flat(Icon::Image, shot.name.clone(), None, Vec::new(), true),
        StepKind::Turn(facts) => flat(Icon::Cpu, "本轮计量".into(), Some(facts.clone()), Vec::new(), false),
        StepKind::Context {
            title,
            summary,
            truncated,
        } => flat(
            Icon::FileText,
            title.clone(),
            Some(summary.clone()),
            truncated.then(|| "内容已截断".into()).into_iter().collect(),
            false,
        ),
    };
    view().child(act(records, row)).child(when(open, move || {
        let body = view().pl(px(28.0)).pr(px(6.0)).pt(px(4.0)).pb(px(12.0)).gap(px(10.0));
        match &step.kind {
            StepKind::Thinking {
                text: thought,
                truncated,
                ..
            } => body.child(passage(records, thought, *truncated)),
            StepKind::Tool(tool) => body.children(tool_parts(records, tool)),
            StepKind::Frame(shot) => body.flex_row().child(shots::card(records, shot.clone())),
            StepKind::Turn(_) | StepKind::Context { .. } => body,
        }
    }))
}

fn tool_sign(name: &str) -> Icon {
    let name = name.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    if has(&["observe", "screenshot", "zoom", "frame"]) {
        Icon::Monitor
    } else if has(&["phone", "adb"]) {
        Icon::Smartphone
    } else if has(&["browser", "web", "http", "fetch"]) {
        Icon::Globe
    } else if has(&["desktop", "skydive", "click", "mouse"]) {
        Icon::MousePointer2
    } else if has(&["exec", "shell", "command", "terminal", "process"]) {
        Icon::Terminal
    } else if has(&["file", "read", "write", "edit", "list", "search"]) {
        Icon::FileText
    } else if has(&["message", "say", "ask"]) {
        Icon::MessageSquare
    } else {
        Icon::Wrench
    }
}

fn tool_parts(records: Records, tool: &Tool) -> Vec<AnyElement> {
    let mut parts = Vec::new();
    let failed = tool.status == ToolCallStatus::Error;
    let facts = [
        tool.turn.clone(),
        tool.decision.as_ref().map(|d| format!("授权：{d}").into()),
    ];
    let facts: Vec<_> = facts.iter().flatten().map(SharedString::as_str).collect();
    if !facts.is_empty() {
        parts.push(
            text(facts.join(" · "))
                .text_size(px(11.5))
                .text_color(theme::INK_FAINT)
                .into_element(),
        );
    }
    if !tool.shots.is_empty() {
        parts.push(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(12.0))
                .children(tool.shots.iter().map(|s| shots::card(records, s.clone())))
                .into_element(),
        );
    }
    if let Some(arguments) = &tool.arguments {
        parts.push(block(records, "调用入参", arguments, theme::INK_FAINT).into_element());
    }
    let title = if failed { "错误输出" } else { "返回结果" };
    let ink = if failed { theme::DANGER } else { theme::INK_FAINT };
    // A failure may have told no more than its reason.
    let output = tool.output.as_ref().or(tool.result.as_ref().filter(|_| failed));
    match output {
        Some(output) => parts.push(block(records, title, output, ink).into_element()),
        None if tool.status != ToolCallStatus::Running => parts.push(
            caption(title, ink)
                .child(text("（无输出内容）").text_size(px(11.5)).text_color(theme::INK_FAINT))
                .into_element(),
        ),
        None => {}
    }
    parts
}

fn caption(title: impl IntoReactive<SharedString>, ink: AdaptiveColor) -> View {
    view().flex_row().items_center().gap(px(8.0)).child(
        text(title)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink),
    )
}

/// A value as it was sent, in a frame of its own.
fn block(
    records: Records,
    title: impl IntoReactive<SharedString>,
    content: &SharedString,
    ink: AdaptiveColor,
) -> impl IntoElement {
    let (shown, cut) = clip(content);
    view()
        .gap(px(4.0))
        .child(
            caption(title, ink)
                .child(copy(records, content.clone()))
                .child(cut.then(|| only_the_start("复制包含全部"))),
        )
        .child(
            scroll()
                .max_h(px(320.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme::LINE)
                .bg(theme::SURFACE_SUBTLE)
                .child(
                    text(shown)
                        .selectable(true)
                        .px(px(11.0))
                        .py(px(8.0))
                        .font_family(theme::MONO)
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(theme::INK),
                ),
        )
}

fn only_the_start(rest: &'static str) -> impl IntoElement {
    text(format!("内容较长，仅显示开头；{rest}"))
        .text_size(px(11.0))
        .text_color(theme::WARN)
}

/// Prose the model wrote or was given.
fn passage(records: Records, content: &SharedString, truncated: bool) -> impl IntoElement {
    let (shown, cut) = clip(content);
    view()
        .gap(px(4.0))
        .child(
            text(shown)
                .selectable(true)
                .text_size(px(12.5))
                .line_height(px(20.0))
                .text_color(theme::INK_SECONDARY),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(copy(records, content.clone()))
                .child(cut.then(|| only_the_start("复制包含全部")))
                .child(truncated.then(|| text("内容已截断").text_size(px(11.0)).text_color(theme::WARN))),
        )
}

fn initial(records: Records, context: Shared<Context>) -> impl IntoElement {
    let open = computed(move || records.open.with(|open| open.contains(CONTEXT)));
    view()
        .pb(px(4.0))
        .child(act(
            records,
            Act {
                id: CONTEXT.into(),
                sign: Icon::FileText,
                title: "初始上下文注入".into(),
                note: Some(context.summary.clone()),
                note_ink: theme::INK_FAINT,
                aside: [
                    (!context.captured).then(|| "仅摘要".into()),
                    context.truncated.then(|| "内容已截断".into()),
                ]
                .into_iter()
                .flatten()
                .collect(),
                status: ToolCallStatus::Succeeded,
                opens: true,
            },
        ))
        .child(when(open, move || {
            let tools = context.tools.clone();
            view()
                .pl(px(28.0))
                .pr(px(6.0))
                .pt(px(4.0))
                .pb(px(12.0))
                .gap(px(12.0))
                .child((!context.captured).then(|| {
                    text("该早期会话未记录系统提示词正文，以下为已捕获的上下文摘要与工具清单。")
                        .text_size(px(12.0))
                        .text_color(theme::INK_SECONDARY)
                }))
                .child(
                    context
                        .prompt
                        .as_ref()
                        .map(|p| block(records, "系统提示词", p, theme::INK_FAINT)),
                )
                .child((!tools.is_empty()).then(|| {
                    view()
                        .gap(px(4.0))
                        .child(caption(format!("注入工具清单 ({})", tools.len()), theme::INK_FAINT))
                        .children(tools.into_iter().map(|tool| {
                            view()
                                .gap(px(1.0))
                                .py(px(3.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            text(tool.name)
                                                .font_family(theme::MONO)
                                                .text_size(px(11.5))
                                                .text_color(theme::INK),
                                        )
                                        .child((!tool.side_effect.is_empty()).then(|| {
                                            text(tool.side_effect).text_size(px(11.0)).text_color(theme::INK_FAINT)
                                        })),
                                )
                                .child(
                                    text(tool.description)
                                        .number_of_lines(3)
                                        .text_size(px(11.5))
                                        .line_height(px(17.0))
                                        .text_color(theme::INK_SECONDARY),
                                )
                        }))
                }))
                .child(
                    context
                        .observation
                        .as_ref()
                        .map(|o| block(records, "初始观察信息", o, theme::INK_FAINT)),
                )
        }))
}
