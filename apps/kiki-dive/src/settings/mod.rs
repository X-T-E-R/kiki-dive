//! The settings window: a sidebar with the search and the pages, and the page.

mod banners;
pub mod bound;
mod job;
pub mod pages;
mod sidebar;

use std::rc::Rc;

use nsh_core::{
    desktop::{WindowAttributes, WindowKind, WindowPosition},
    element::desktop::{current_window, window},
    prelude::*,
};

use crate::{
    nav::{Page, VoiceTab},
    store::{Store, store},
    theme,
    ui::badge,
};

/// Events reach their listeners in the order they were sent: this one comes
/// behind what the fields of the page have told.
#[derive(Event)]
pub enum SettingsHostEvent {
    #[args(rounds)]
    Heard(u32),
}

/// The settings window, open while the store says so.
pub fn settings_window(store: Store) -> impl IntoElement {
    settings_host().on_heard(move |rounds: &u32| store.nav.heard(*rounds))
}

#[component]
fn SettingsHost(cx: Scope<SettingsHostEvent>) -> impl IntoElement {
    let store = store();
    let nav = store.nav;
    nav.queue.replace(Some(Rc::new(move |rounds| cx.emit(SettingsHostEvent::Heard(rounds)))));
    let mut attributes = WindowAttributes::default();
    attributes.min_size = Some(Some(size(px(720.0), px(500.0))));
    // Closed at once, it would take along what is still being typed.
    attributes.close_on_press = Some(false);
    window()
        .id("settings")
        .kind(WindowKind::Normal)
        .title("Kiki Dive 设置")
        .default_size(size(px(980.0), px(680.0)))
        .default_position(WindowPosition::Center)
        .restore_bounds(true)
        .attributes(attributes)
        .open(nav.open)
        .on_open_change(move |change| nav.open.set(change.open))
        .on_close_press(move |_| nav.leave(move || nav.open.set(false)))
        .content(move || {
            let window = current_window();
            let seen = stored(nav.asked.get_untracked());
            effect(move || {
                let asked = nav.asked.get();
                if seen.replace(asked) != asked {
                    window.focus();
                }
            });
            shell(store)
        })
}

/// What the window shows. The conversations take the whole of it.
pub fn shell(store: Store) -> impl IntoElement {
    let conversations = computed(move || store.nav.page.get() == Page::Sessions);
    view()
        .flex_1()
        .bg(theme::CANVAS)
        .font_family(theme::TEXT)
        .text_color(theme::INK)
        .child(
            when(conversations, move || {
                view()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(
                        view()
                            .flex_shrink_0()
                            .px(px(16.0))
                            .child(banners::banners(store)),
                    )
                    .child(pages::sessions::page())
            })
            .otherwise(move || {
                view()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex_row()
                    .child(sidebar::sidebar(store))
                    .child(content(store))
            }),
        )
}

fn content(store: Store) -> impl IntoElement {
    let nav = store.nav;
    // Each page starts at its top.
    dynamic(move || {
        let page = nav.page.get();
        untracked(move || {
            let wide = move || page == Page::Voice && nav.voice_tab.get() == VoiceTab::Models;
            scroll().flex_1().min_w(px(0.0)).key(page.id()).child(
                view().items_center().px(px(28.0)).pt(px(24.0)).pb(px(48.0)).child(
                    view()
                        .w_full()
                        .max_w(move || px(if wide() { 960.0 } else { 720.0 }))
                        .gap(px(18.0))
                        .child(banners::banners(store))
                        .child(match page {
                            Page::SkyDive => pages::skydive::page().into_element(),
                            Page::Chat => pages::chat::page().into_element(),
                            Page::Voice => pages::voice::page().into_element(),
                            Page::Execution => pages::execution::page().into_element(),
                            Page::Display => pages::display::page().into_element(),
                            Page::Devices => pages::devices::page().into_element(),
                            Page::Appearance => pages::appearance::page().into_element(),
                            Page::Plugins => pages::plugins::page().into_element(),
                            Page::Diagnostics => pages::diagnostics::page().into_element(),
                            Page::Sessions => view().into_element(),
                        }),
                ),
            )
        })
    })
}

/// A page's title, with what stands beside and across from it.
pub fn page_title<B: IntoElement, A: IntoElement>(
    title: &'static str,
    beside: Option<B>,
    action: Option<A>,
) -> impl IntoElement {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .min_h(px(32.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    text(title)
                        .role(AccessibilityRole::Header)
                        .text_size(px(19.0))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(beside),
        )
        .child(action)
}

/// A page's title by itself.
pub fn plain_title(title: &'static str) -> impl IntoElement {
    page_title(title, None::<View>, None::<View>)
}

/// Marks the page of the engine new tasks use.
pub fn default_engine_badge(shown: impl Fn() -> bool + 'static) -> impl IntoElement {
    when(shown, || badge().label("新任务默认使用"))
}
