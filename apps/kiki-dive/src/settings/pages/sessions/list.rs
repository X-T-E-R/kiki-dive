//! The conversations, on the left.

use kiki_desktop_core::session_trace::SessionStatus;
use nsh_base::{context_menu, menu, menu_item, menu_separator};
use nsh_core::{element::StyleRefinement, prelude::*};

use super::{
    catalog::{Engine, Entry, Group, Head, Row, Shelf, rows},
    format,
    records::Records,
    trace::Shared,
};
use crate::{
    theme,
    ui::{ButtonTone, Choice, Icon, Tone, button, hint, icon, icon_button, notice, segmented},
};

const ROW: f32 = 48.0;

pub fn sidebar(records: Records, rules: Signal<bool>) -> impl IntoElement {
    view()
        .w(px(268.0))
        .flex_shrink_0()
        .min_h(px(0.0))
        .bg(theme::SIDEBAR)
        .border_r_1()
        .border_color(theme::LINE)
        .child(head(records))
        .child(when(
            move || records.problem.with(Option::is_some),
            move || {
                view().px(px(10.0)).pb(px(8.0)).child(
                    notice()
                        .tone(Tone::Danger)
                        .title(move || records.problem.get().unwrap_or_default())
                        .dismissable(true)
                        .on_dismiss(move || records.problem.set(None)),
                )
            },
        ))
        .child(conversations(records))
        .child(
            nsh_base::button()
                .accessibility_label("本地清理规则")
                .on_press(move || rules.set(true))
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.0))
                .h(px(42.0))
                .px(px(16.0))
                .border_t_1()
                .border_color(theme::LINE)
                .text_color(theme::INK_SECONDARY)
                .hover(|s| s.bg(theme::WASH).text_color(theme::INK))
                .focus_visible(|s| {
                    s.outline(px(2.0))
                        .outline_offset(px(-2.0))
                        .outline_color(theme::CONTROL)
                })
                .child(icon(Icon::SlidersHorizontal, 14.0))
                .child(text("本地清理规则").text_size(px(12.5)).font_weight(FontWeight::MEDIUM)),
        )
}

fn head(records: Records) -> impl IntoElement {
    let nav = records.store.nav;
    let counts = computed(move || {
        records.entries.with(|entries| {
            let entries = entries.as_deref().unwrap_or_default();
            let archived = entries.iter().filter(|e| e.archived).count();
            (entries.len() - archived, archived, entries.len())
        })
    });
    let shelf = records.shelf;
    view()
        .flex_shrink_0()
        .gap(px(10.0))
        .p(px(10.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    button()
                        .label("返回设置")
                        .icon(Icon::ArrowLeft)
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .on_press(move || nav.go(nav.back.get_untracked())),
                )
                .child(refresh(records)),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(4.0))
                .child(
                    text("会话记录")
                        .role(AccessibilityRole::Header)
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(when(
                    move || records.entries.with(Option::is_some),
                    move || {
                        text(move || counts.get().2.to_string())
                            .tabular_nums()
                            .text_size(px(12.0))
                            .text_color(theme::INK_FAINT)
                    },
                )),
        )
        .child(search(records))
        .child(
            segmented()
                .label("会话范围")
                .options(move || {
                    let (active, archived, all) = counts.get();
                    vec![
                        Choice::new("active", format!("活跃 {active}")),
                        Choice::new("archived", format!("归档 {archived}")),
                        Choice::new("all", format!("全部 {all}")),
                    ]
                })
                .value(move || {
                    SharedString::from(match shelf.get() {
                        Shelf::Active => "active",
                        Shelf::Archived => "archived",
                        Shelf::All => "all",
                    })
                })
                .on_change(move |value: &SharedString| {
                    shelf.set(match value.as_str() {
                        "archived" => Shelf::Archived,
                        "all" => Shelf::All,
                        _ => Shelf::Active,
                    });
                }),
        )
        .child(
            view().flex_row().gap(px(6.0)).children(
                [
                    (Engine::All, "全部"),
                    (Engine::Chat, "通用对话"),
                    (Engine::SkyDive, "SkyDive"),
                ]
                .map(|(engine, label)| chip(records.engine, engine, label)),
            ),
        )
}

fn chip(chosen: Signal<Engine>, engine: Engine, label: &'static str) -> impl IntoElement {
    let here = computed(move || chosen.get() == engine);
    nsh_base::button()
        .accessibility_label(match engine {
            Engine::All => "全部引擎",
            _ => label,
        })
        .selected(here)
        .on_press(move || chosen.set(engine))
        .h(px(24.0))
        .px(px(10.0))
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(theme::LINE)
        .text_color(theme::INK_SECONDARY)
        .hover(|s| s.bg(theme::WASH).text_color(theme::INK))
        .style_when(here, |s| {
            s.bg(theme::WASH_STRONG)
                .border_color(theme::LINE_STRONG)
                .text_color(theme::INK)
        })
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .child(text(label).text_size(px(11.5)).font_weight(FontWeight::MEDIUM))
}

fn refresh(records: Records) -> impl IntoElement {
    let waiting = records.waiting;
    let still = records.store.still;
    nsh_base::button()
        .accessibility_label("刷新会话")
        .disabled(waiting)
        .on_press(move || {
            waiting.set(true);
            records.refresh();
        })
        .size(px(28.0))
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .text_color(theme::INK_SECONDARY)
        .hover(|s| s.bg(theme::WASH_STRONG).text_color(theme::INK))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .child(
            view()
                .style_when(move || waiting.get() && !still.get(), |s| s.animate_spin())
                .child(icon(Icon::RefreshCw, 14.0)),
        )
}

fn search(records: Records) -> impl IntoElement {
    let query = records.query;
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(32.0))
        .pl(px(9.0))
        .pr(px(4.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::LINE_STRONG)
        .bg(theme::SURFACE)
        .focus_within(|s| s.border_color(theme::CONTROL))
        .child(view().text_color(theme::INK_FAINT).child(icon(Icon::Search, 14.0)))
        .child(
            nsh_base::input()
                .value(move || query.get())
                .on_change(move |text: &str| query.set(text.to_owned()))
                .on_key_press(move |key: &str| {
                    if key == "Escape" {
                        query.set(String::new());
                    }
                })
                .submit_behavior(SubmitBehavior::Submit)
                .placeholder("搜索会话标题、模型…")
                .placeholder_color(|| color(theme::INK_FAINT))
                .caret_color(|| color(theme::INK))
                .label("搜索会话")
                .flex_1()
                .min_w(px(0.0))
                .h(px(28.0))
                .text_size(px(12.5))
                .text_color(theme::INK),
        )
        .child(when(
            move || query.with(|q| !q.is_empty()),
            move || {
                icon_button()
                    .icon(Icon::X)
                    .label("清除搜索")
                    .size(24.0)
                    .on_press(move || query.set(String::new()))
            },
        ))
}

fn conversations(records: Records) -> impl IntoElement {
    let searching = computed(move || records.query.with(|q| !q.trim().is_empty()));
    let rows = computed(move || {
        let fold_old = !searching.get() && records.shelf.get() != Shelf::Archived;
        records.shown.with(|shown| {
            records.folds.with(|folds| {
                records
                    .selected
                    .with(|selected| rows(shown, folds, fold_old, selected.as_deref(), records.now.get()))
            })
        })
    });
    list(
        move || rows.with(Vec::len),
        move |at| cell(records, computed(move || rows.with(|r| r.get(at.index()).cloned()))),
    )
    .keys(move || rows.with(|r| r.iter().map(Row::key).collect::<Vec<_>>()))
    .estimated_item_size(px(ROW))
    .content_padding_bottom(px(10.0))
    .empty(nothing(records, searching))
    .flex_1()
    .min_h(px(0.0))
    .test_id("sessions-list")
}

fn nothing(records: Records, searching: Memo<bool>) -> impl IntoElement {
    text(move || {
        let read = records.entries.with(Option::is_some);
        if !read {
            if records.waiting.get() {
                "正在读取本地会话…"
            } else {
                "无法读取本地会话"
            }
        } else if searching.get() || records.engine.get() != Engine::All {
            "没有匹配的会话记录"
        } else if records.shelf.get() == Shelf::Archived {
            "暂无已归档会话"
        } else {
            "暂无本地会话记录"
        }
    })
    .px(px(16.0))
    .py(px(36.0))
    .text_center()
    .text_size(px(12.5))
    .text_color(theme::INK_FAINT)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Head,
    Entry,
    Rest,
}

fn cell(records: Records, row: Memo<Option<Row>>) -> impl IntoElement {
    let kind = computed(move || {
        row.with(|row| {
            row.as_ref().map(|row| match row {
                Row::Head(_) => Kind::Head,
                Row::Entry(..) => Kind::Entry,
                Row::Rest { .. } => Kind::Rest,
            })
        })
    });
    // What a row is stays while what it tells changes, so a menu or a title
    // being typed outlives a refresh.
    view().px(px(8.0)).child(dynamic(move || match kind.get() {
        Some(Kind::Head) => group(records, row).into_element(),
        Some(Kind::Entry) => conversation(records, row).into_element(),
        Some(Kind::Rest) => rest(records, row).into_element(),
        None => view().into_element(),
    }))
}

fn fold_row() -> nsh_base::ButtonElement {
    nsh_base::button()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(28.0))
        .mt(px(6.0))
        .px(px(6.0))
        .rounded(px(6.0))
        .text_color(theme::INK_FAINT)
        .hover(|s| s.text_color(theme::INK_SECONDARY))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
}

fn chevron(open: impl Fn() -> bool + 'static) -> impl IntoElement {
    icon(
        move || {
            if open() { Icon::ChevronDown } else { Icon::ChevronRight }
        },
        12.0,
    )
}

fn group(records: Records, row: Memo<Option<Row>>) -> impl IntoElement {
    let head = computed(move || match row.get() {
        Some(Row::Head(head)) => head,
        _ => Head {
            group: Group::Older,
            count: 0,
            open: true,
            updated: 0,
            status: SessionStatus::Completed,
            holds_selected: false,
        },
    });
    let fold = move |open: bool| {
        let group = head.with_untracked(|h| h.group);
        records.folds.update(|folds| {
            if open {
                folds.closed.remove(&group);
            } else {
                folds.closed.insert(group);
            }
        });
    };
    let row = fold_row()
        .accessibility_label(move || head.with(|h| Some(format!("{} {}", h.group.label(), h.count).into())))
        .expanded(move || Some(head.with(|h| h.open)))
        .on_press(move || fold(!head.with_untracked(|h| h.open)))
        .style_when(
            move || head.with(|h| !h.open && h.holds_selected),
            |s| s.bg(theme::WASH_STRONG).text_color(theme::INK_SECONDARY),
        )
        .child(chevron(move || head.with(|h| h.open)))
        .child(
            text(move || head.with(|h| h.group.label()))
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM),
        )
        .child(
            text(move || head.with(|h| h.count.to_string()))
                .tabular_nums()
                .text_size(px(11.0)),
        )
        .child(view().flex_1())
        .child(when(
            move || head.with(|h| !h.open),
            move || {
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(dot(records.store.still, move || head.with(|h| h.status)))
                    .child(text(move || format::ago(head.with(|h| h.updated), records.now.get())).text_size(px(11.0)))
            },
        ));
    view()
        .on_key_down(move |key: &KeyEvent| match key.key.as_str() {
            "ArrowRight" => fold(true),
            "ArrowLeft" => fold(false),
            _ => {}
        })
        .child(row)
}

fn rest(records: Records, row: Memo<Option<Row>>) -> impl IntoElement {
    let folded = computed(move || match row.get() {
        Some(Row::Rest { count, open }) => (count, open),
        _ => (0, false),
    });
    let label = move || SharedString::from(format!("更早 · {}", folded.get().0));
    fold_row()
        .accessibility_label(move || Some(label()))
        .expanded(move || Some(folded.get().1))
        .on_press(move || records.folds.update(|f| f.rest_open = !f.rest_open))
        .child(chevron(move || folded.get().1))
        .child(text(label).text_size(px(11.5)).font_weight(FontWeight::MEDIUM))
}

/// How it ended, unless well.
fn dot(still: Memo<bool>, status: impl Fn() -> SessionStatus + Copy + 'static) -> impl IntoElement {
    dynamic(move || {
        let status = status();
        let ink = match status {
            SessionStatus::Running => theme::INK_SECONDARY,
            SessionStatus::Error | SessionStatus::Unreadable => theme::DANGER,
            SessionStatus::Interrupted => theme::WARN,
            SessionStatus::Stopped => theme::INK_FAINT,
            SessionStatus::Completed => return view().size(px(6.0)).into_element(),
        };
        view()
            .size(px(6.0))
            .rounded_full()
            .bg(ink)
            .style_when(move || status == SessionStatus::Running && !still.get(), |s| s.animate_pulse())
            .role(AccessibilityRole::Image)
            .label(status.label())
            .tooltip(hint(status.label()))
            .into_element()
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Plain,
    Renaming,
    Deleting,
}

fn conversation(records: Records, row: Memo<Option<Row>>) -> impl IntoElement {
    let entry = computed(move || match row.get() {
        Some(Row::Entry(entry, _)) => Some(entry),
        _ => None,
    });
    let id = computed(move || entry.with(|e| e.as_ref().map(|e| e.id.clone())));
    let is = move |which: Signal<Option<SharedString>>| id.with(|id| id.is_some() && which.with(|w| w == id));
    let mode = computed(move || {
        if is(records.renaming) {
            Mode::Renaming
        } else if is(records.deleting) {
            Mode::Deleting
        } else {
            Mode::Plain
        }
    });
    dynamic(move || match mode.get() {
        Mode::Plain => plain(records, row, entry).into_element(),
        Mode::Renaming => rename(records, entry).into_element(),
        Mode::Deleting => confirm(records, entry).into_element(),
    })
}

fn plain(records: Records, row: Memo<Option<Row>>, entry: Memo<Option<Shared<Entry>>>) -> impl IntoElement {
    // The menu acts on the row it was opened on, whatever the list does
    // under it.
    let asked = stored(None::<Shared<Entry>>);
    let ask = move || {
        asked.replace(entry.get_untracked());
    };
    let here = computed(move || {
        entry.with(|e| {
            e.as_ref()
                .is_some_and(|e| records.selected.with(|s| s.as_ref() == Some(&e.id)))
        })
    });
    let busy =
        computed(move || entry.with(|e| e.as_ref().is_some_and(|e| records.changing.with(|c| c.contains(&e.id)))));
    let of =
        move |read: fn(&Entry) -> SharedString| move || entry.with(|e| e.as_ref().map(|e| read(e)).unwrap_or_default());
    let pinned = computed(move || entry.with(|e| e.as_ref().is_some_and(|e| e.pinned)));
    let archived = computed(move || entry.with(|e| e.as_ref().is_some_and(|e| e.archived)));
    // Under its own heading every row is pinned.
    let marked = computed(move || pinned.get() && row.with(|r| matches!(r, Some(Row::Entry(_, false)))));
    let updated = computed(move || entry.with(|e| e.as_ref().map_or(0, |e| e.updated)));
    let readable = computed(move || entry.with(|e| e.as_ref().is_some_and(|e| e.is_readable())));
    let damaged = computed(move || entry.with(|e| e.as_ref().is_some_and(|e| e.problem.is_some())));

    let words = nsh_base::button()
        .accessibility_label(move || Some(of(|e| e.title.clone())()))
        .selected(here)
        .on_press(move || {
            let id = entry.with_untracked(|e| e.as_ref().map(|e| e.id.clone()));
            if id.is_some() {
                records.select(id);
            }
        })
        .w_full()
        .h(px(ROW))
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(8.0))
        .rounded(px(8.0))
        .hover(|s| s.bg(theme::WASH))
        .style_when(here, |s| s.bg(theme::WASH_STRONG))
        .style_when(busy, |s| s.opacity(0.55))
        .focus_visible(|s| {
            s.outline(px(2.0))
                .outline_offset(px(-2.0))
                .outline_color(theme::CONTROL)
        })
        .child(dot(records.store.still, move || {
            entry.with(|e| e.as_ref().map_or(SessionStatus::Completed, |e| e.status))
        }))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(when(marked, || {
                            view().text_color(theme::INK_FAINT).child(icon(Icon::Pin, 11.0))
                        }))
                        .child(
                            text(of(|e| e.title.clone()))
                                .flex_1()
                                .min_w(px(0.0))
                                .number_of_lines(1)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::INK),
                        )
                        .child(
                            text(move || format::ago(updated.get(), records.now.get()))
                                .tooltip(hint(move || format::date_time(updated.get())))
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .text_color(theme::INK_FAINT)
                                .group_hover(|s| s.opacity(0.0))
                                .group_focus_within(|s| s.opacity(0.0)),
                        ),
                )
                .child(
                    text(of(Entry::facts))
                        .number_of_lines(1)
                        .text_size(px(11.0))
                        .text_color(move || {
                            if !readable.get() {
                                theme::DANGER
                            } else if damaged.get() {
                                theme::WARN
                            } else {
                                theme::INK_FAINT
                            }
                        }),
                ),
        );

    let tools = view()
        .absolute()
        .top(px(3.0))
        .right(px(4.0))
        .flex_row()
        .rounded(px(7.0))
        .bg(theme::SIDEBAR)
        .opacity(0.0)
        .group_hover(|s| s.opacity(1.0))
        .group_focus_within(|s| s.opacity(1.0))
        .child(when(
            move || readable.get() && !archived.get(),
            move || {
                icon_button()
                    .icon(move || if pinned.get() { Icon::PinOff } else { Icon::Pin })
                    .label(move || if pinned.get() { "取消置顶" } else { "置顶" })
                    .size(24.0)
                    .disabled(busy)
                    .on_press(move || {
                        if let Some(entry) = entry.get_untracked() {
                            records.pin(&entry);
                        }
                    })
            },
        ))
        .child(
            menu()
                .offset(px(4.0))
                .margin(px(8.0))
                .align(Align::End)
                .popup_style(popup)
                .on_open(ask)
                .trigger(
                    view()
                        .size(px(24.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(7.0))
                        .text_color(theme::INK_SECONDARY)
                        .hover(|s| s.bg(theme::WASH_STRONG).text_color(theme::INK))
                        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                        .role(AccessibilityRole::Button)
                        .label(move || format!("更多：{}", of(|e| e.title.clone())()))
                        .child(icon(Icon::Ellipsis, 13.0)),
                )
                .children(choices(records, entry, asked)),
        );

    context_menu()
        .margin(px(8.0))
        .popup_style(popup)
        .on_open(ask)
        .trigger(view().relative().group().py(px(1.0)).child(words).child(tools))
        .children(choices(records, entry, asked))
}

fn popup(s: StyleRefinement) -> StyleRefinement {
    s.w(px(160.0))
        .p(px(4.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(theme::LINE_STRONG)
        .bg(theme::SURFACE)
        .text_color(theme::INK)
        .shadow_lg()
}

fn choices(
    records: Records,
    entry: Memo<Option<Shared<Entry>>>,
    asked: Stored<Option<Shared<Entry>>>,
) -> Vec<AnyElement> {
    let is = move |read: fn(&Entry) -> bool| move || entry.with(|e| e.as_ref().is_some_and(|e| read(e)));
    let busy = move || entry.with(|e| e.as_ref().is_some_and(|e| records.changing.with(|c| c.contains(&e.id))));
    let item = move |label: Reactive<SharedString>, act: fn(Records, &Entry)| {
        menu_item()
            .disabled(busy)
            .on_select(move || {
                if let Some(entry) = asked.get() {
                    act(records, &entry);
                }
            })
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .hover(|s| s.bg(theme::WASH_STRONG))
            .focus(|s| s.bg(theme::WASH_STRONG))
            .disabled_style(|s| s.opacity(0.45))
            .child(text(label).text_size(px(12.5)))
    };
    let (pinned, archived) = (is(|e| e.pinned), is(|e| e.archived));
    let edits = move || {
        view()
            .child(item("重命名".into_reactive(), |r, e| {
                r.deleting.set(None);
                r.renaming.set(Some(e.id.clone()));
            }))
            .child(when(is(|e| e.renamed), move || {
                item("恢复自动标题".into_reactive(), Records::restore_title)
            }))
            .child(item(
                (move || SharedString::from(if pinned() { "取消置顶" } else { "置顶" })).into_reactive(),
                Records::pin,
            ))
            .child(item(
                (move || SharedString::from(if archived() { "取消归档" } else { "归档" })).into_reactive(),
                Records::archive,
            ))
            .child(menu_separator().h(px(1.0)).my(px(4.0)).bg(theme::LINE))
    };
    vec![
        when(is(Entry::is_readable), edits).into_element(),
        item("永久删除".into_reactive(), |r, e| {
            r.renaming.set(None);
            r.deleting.set(Some(e.id.clone()));
        })
        .disabled(move || busy() || is(|e| e.status == SessionStatus::Running)())
        .text_color(theme::DANGER)
        .into_element(),
    ]
}

fn rename(records: Records, entry: Memo<Option<Shared<Entry>>>) -> impl IntoElement {
    let draft = signal(
        entry
            .with_untracked(|e| e.as_ref().map(|e| e.title.to_string()))
            .unwrap_or_default(),
    );
    let of = entry.get_untracked();
    let done = move |keep: bool| {
        let open = of
            .as_ref()
            .is_some_and(|e| records.renaming.with_untracked(|r| r.as_ref() == Some(&e.id)));
        // Leaving the field after Return or Escape is not a second answer.
        if let Some(entry) = of.as_ref().filter(|_| open) {
            records.renaming.set(None);
            if keep {
                records.rename(entry, &draft.get_untracked());
            }
        }
    };
    let (submit, blur) = (done.clone(), done.clone());
    view().py(px(1.0)).h(px(ROW + 2.0)).justify_center().child(
        nsh_base::input()
            .value(move || draft.get())
            .on_change(move |text: &str| draft.set(text.to_owned()))
            .on_submit(move |_: &str| submit(true))
            .on_blur(move || blur(true))
            .on_key_press(move |key: &str| {
                if key == "Escape" {
                    done(false);
                }
            })
            .submit_behavior(SubmitBehavior::Submit)
            .auto_focus(true)
            .placeholder("留空恢复自动标题")
            .placeholder_color(|| color(theme::INK_FAINT))
            .caret_color(|| color(theme::INK))
            .label("重命名会话标题")
            .h(px(32.0))
            .px(px(9.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme::CONTROL)
            .bg(theme::SURFACE)
            .text_size(px(12.5))
            .text_color(theme::INK),
    )
}

fn confirm(records: Records, entry: Memo<Option<Shared<Entry>>>) -> impl IntoElement {
    let of = entry.get_untracked();
    sure(
        move || entry.with(|e| e.as_ref().map(|e| e.title.clone()).unwrap_or_default()),
        move || {
            if let Some(entry) = &of {
                records.delete(entry.id.clone());
            }
        },
        move || records.deleting.set(None),
    )
    .my(px(1.0))
}

/// Asks before a conversation is gone for good.
pub fn sure(
    title: impl Fn() -> SharedString + 'static,
    delete: impl Fn() + 'static,
    keep: impl Fn() + 'static,
) -> View {
    view()
        .p(px(8.0))
        .gap(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::DANGER_LINE)
        .bg(theme::DANGER_WASH)
        .child(
            text(move || SharedString::from(format!("永久删除「{}」及其截图？", title())))
                .number_of_lines(2)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme::INK),
        )
        .child(
            view()
                .flex_row()
                .gap(px(6.0))
                .child(
                    button()
                        .label("确认删除")
                        .tone(ButtonTone::Danger)
                        .small(true)
                        .on_press(delete),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .on_press(keep),
                ),
        )
}
