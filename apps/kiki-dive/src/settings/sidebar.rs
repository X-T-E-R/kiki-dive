use kiki_dive_runtime::config::DefaultEngine;
use kiki_desktop_core::{
    assistant_power::{AssistantEngineKind, default_engine_from_config},
    capsule::layout::CapsuleState,
    commands,
};
use nsh_core::prelude::*;

use crate::{
    engines::{Missing, missing},
    nav::{GROUPS, Nav, Page, SearchEntry, search},
    store::Store,
    theme,
    ui::{Choice, Icon, button, icon, icon_button, on_arrows, select},
};

pub fn sidebar(store: Store) -> impl IntoElement {
    view()
        .w(px(224.0))
        .flex_shrink_0()
        .bg(theme::SIDEBAR)
        .border_r_1()
        .border_color(theme::LINE)
        .child(
            view()
                .p(px(10.0))
                .gap(px(10.0))
                .z_index(1)
                .border_b_1()
                .border_color(theme::LINE)
                .child(search_box(store.nav))
                .child(engine(store)),
        )
        .child(
            scroll().flex_1().child(
                view()
                    .px(px(10.0))
                    .py(px(12.0))
                    .gap(px(14.0))
                    .role(AccessibilityRole::Navigation)
                    .label("设置导航")
                    .children(GROUPS.iter().map(|(label, pages)| {
                        view()
                            .gap(px(2.0))
                            .child(caption(label).px(px(8.0)).pb(px(2.0)))
                            .children(pages.iter().map(|page| link_to(store.nav, *page)))
                    })),
            ),
        )
        .child(capsule_controls(store))
}

fn caption(label: &'static str) -> Text {
    text(label)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK_FAINT)
}

fn link_to(nav: Nav, page: Page) -> impl IntoElement {
    let here = computed(move || nav.page.get() == page);
    nsh_base::button()
        .selected(here)
        .accessibility_label(page.label())
        .on_press(move || nav.go(page))
        .h(px(33.0))
        .flex_row()
        .items_center()
        .gap(px(9.0))
        .px(px(9.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::CLEAR)
        .text_color(theme::INK_SECONDARY)
        .hover(|s| s.bg(theme::WASH).text_color(theme::INK))
        .style_when(here, |s| {
            s.bg(theme::SURFACE)
                .border_color(theme::LINE)
                .text_color(theme::INK)
        })
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .child(icon(page.icon(), 16.0))
        .child(
            text(page.label())
                .number_of_lines(1)
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM),
        )
}

fn search_box(nav: Nav) -> impl IntoElement {
    let query = signal(String::new());
    let open = signal(false);
    let at = signal(0_usize);
    let found = computed(move || query.with(|q| search(q)));
    let clear = move || {
        batch(|| {
            query.set(String::new());
            open.set(false);
            at.set(0);
        });
    };
    let choose = move |entry: &'static SearchEntry| {
        clear();
        nav.open_entry(entry);
    };
    let step = move |by: isize| {
        let count = found.with_untracked(Vec::len);
        if count > 0 {
            open.set(true);
            at.update(|at| *at = at.saturating_add_signed(by + count as isize) % count);
        }
    };
    let focused = signal(false);
    on_arrows(focused, move |by| step(-isize::from(by)));
    let results = move || {
        scroll()
            .max_h(px(300.0))
            .child(view().p(px(4.0)).child(when(
                move || found.with(Vec::is_empty),
                || {
                    text("未找到匹配的设置项")
                        .p(px(8.0))
                        .text_size(px(12.0))
                        .text_color(theme::INK_SECONDARY)
                },
            )))
            .child(view().px(px(4.0)).pb(px(4.0)).child(each(
                found,
                |entry: &&'static SearchEntry| (entry.field, entry.label),
                move |entry, index| {
                    let entry = entry.get_untracked();
                    nsh_base::button()
                        .role(Some(AccessibilityRole::Option))
                        .accessibility_label(entry.label)
                        .on_press(move || choose(entry))
                        .px(px(9.0))
                        .py(px(6.0))
                        .gap(px(1.0))
                        .rounded(px(6.0))
                        .hover(|s| s.bg(theme::WASH_STRONG))
                        .style_when(move || at.get() == index.get(), |s| s.bg(theme::WASH_STRONG))
                        .child(
                            text(entry.label)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::INK),
                        )
                        .child(
                            text(entry.page.label())
                                .text_size(px(11.5))
                                .text_color(theme::INK_SECONDARY),
                        )
                },
            )))
    };
    view()
        // What it finds lies over what is below.
        .z_index(1)
        .child(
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
                        .on_change(move |text: &str| {
                            batch(|| {
                                query.set(text.to_owned());
                                at.set(0);
                                open.set(true);
                            });
                        })
                        .on_focus(move || {
                            focused.set(true);
                            open.set(true);
                        })
                        .on_blur(move || focused.set(false))
                        .on_submit(move |_: &str| {
                            if let Some(entry) =
                                found.with_untracked(|f| f.get(at.get_untracked()).copied())
                            {
                                choose(entry);
                            }
                        })
                        .on_key_press(move |key: &str| {
                            if key == "Escape" {
                                clear();
                            }
                        })
                        .submit_behavior(SubmitBehavior::Submit)
                        .placeholder("搜索设置…")
                        .placeholder_color(|| color(theme::INK_FAINT))
                        .caret_color(|| color(theme::INK))
                        .label("搜索设置")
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
                            .on_press(clear)
                    },
                )),
        )
        .child(when(
            move || open.get() && query.with(|q| !q.trim().is_empty()),
            move || {
                view()
                    .absolute()
                    .top(px(36.0))
                    .left_0()
                    .right_0()
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(theme::LINE_STRONG)
                    .bg(theme::SURFACE)
                    .shadow_lg()
                    .overflow_hidden()
                    .child(results())
            },
        ))
}

/// Which engine new tasks use, and whether each is set up.
fn engine(store: Store) -> impl IntoElement {
    let skydive = computed(move || missing(store, AssistantEngineKind::Skydive));
    let chat = computed(move || missing(store, AssistantEngineKind::Chat));
    let chosen = store.setting(|c| {
        SharedString::from(match default_engine_from_config(c) {
            AssistantEngineKind::Skydive => "skydive",
            AssistantEngineKind::Chat => "chat",
        })
    });
    let option = |value: &'static str, label: &'static str, ready: &'static str, missing: Option<Missing>| {
        let choice = Choice::new(value, label);
        match missing {
            Some(missing) => choice.note(missing.text).trailing("去设置"),
            None => choice.note(ready),
        }
    };
    view()
        .gap(px(5.0))
        .child(caption("新任务默认使用").px(px(2.0)))
        .child(
            select()
                .label("新任务默认使用")
                .width(203.0)
                .value(chosen)
                .options(move || {
                    vec![
                        option("skydive", "SkyDive", "实时音画与桌面操作", skydive.get()),
                        option("chat", "通用对话", "已配置通用对话模型", chat.get()),
                    ]
                })
                .on_change(move |value: &SharedString| {
                    let (engine, page, missing) = if value == "chat" {
                        (DefaultEngine::Chat, Page::Chat, chat)
                    } else {
                        (DefaultEngine::Skydive, Page::SkyDive, skydive)
                    };
                    match missing.get_untracked() {
                        Some(missing) => store.nav.go_to_field(page, None, missing.field),
                        None => store.set("", move |c| c.control.default_engine = Some(engine)),
                    }
                }),
        )
}

fn capsule_controls(store: Store) -> impl IntoElement {
    let orb = computed(move || store.capsule.with(|c| c.mode == CapsuleState::Orb));
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .p(px(10.0))
        .border_t_1()
        .border_color(theme::LINE)
        .child(
            button()
                .label(move || {
                    if store.capsule.with(|c| c.visible) {
                        "唤起悬浮助手"
                    } else {
                        "开启悬浮助手"
                    }
                })
                .small(true)
                .on_press(move || {
                    store.run(|app| async move { commands::summon_capsule(&app).await });
                })
                .flex_1(),
        )
        .child(
            icon_button()
                .icon(move || if orb.get() { Icon::PanelBottom } else { Icon::CircleDot })
                .label(move || {
                    if orb.get() {
                        "切换为底部悬浮条"
                    } else {
                        "切换为顶部悬浮球"
                    }
                })
                .size(30.0)
                .on_press(move || {
                    let mode = if orb.get_untracked() {
                        CapsuleState::Collapsed
                    } else {
                        CapsuleState::Orb
                    };
                    store.set_capsule_mode(mode);
                }),
        )
}
