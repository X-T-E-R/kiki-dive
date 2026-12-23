use std::{f32::consts::FRAC_PI_2, time::Duration};

use nsh_core::prelude::*;

use super::{Icon, Tone, button, icon, icon_button};
use crate::{nav::Target, store::store, theme};

/// How long after a page shows its layout is settled enough to scroll to a row.
const SETTLED: Duration = Duration::from_millis(60);

/// Whether the settings were asked to show `id`; the returned handle goes on the
/// element that is it.
fn revealed(id: SharedString) -> (ElementRef, Memo<bool>) {
    let nav = store().nav;
    let element = element_ref();
    if !id.is_empty() {
        let id = id.clone();
        let asked = computed(move || {
            nav.target
                .get()
                .filter(|t: &Target| t.field == id)
                .map(|t| t.request)
        });
        effect(move || {
            if asked.get().is_some() {
                set_timeout(SETTLED, move || {
                    element.reveal(RevealOptions::default().vertical(ScrollAlignment::Center));
                });
            }
        });
    }
    let marked = computed(move || !id.is_empty() && nav.marked.get().as_ref() == Some(&id));
    (element, marked)
}

#[derive(Clone, PartialEq, Props)]
pub struct SettingRowProps {
    /// Its name in links, searches and errors.
    #[prop(default)]
    pub id: SharedString,
    pub title: Prop<SharedString>,
    pub note: Prop<Option<SharedString>>,
    /// After the title.
    pub badge: Prop<Option<Slot>>,
    /// The control goes under the title, as wide as the row.
    #[prop(default)]
    pub stacked: bool,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// Over the error of saving it, which shows by itself.
    pub error: Prop<Option<SharedString>>,
    pub children: Prop<Children>,
}

/// One setting: what it is, and its control.
#[component]
pub fn SettingRow(props: SettingRowProps) -> impl IntoElement {
    let store = store();
    let (element, marked) = revealed(props.id.clone());
    let unsaved = store.error_of(props.id.clone());
    let error = computed(move || props.error.get().or_else(|| unsaved.get()));
    let stacked = props.stacked;
    let words = view()
        .flex_1()
        .min_w(px(180.0))
        .gap(px(2.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    text(props.title)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::INK),
                )
                .child(props.badge.place(|s| s)),
        )
        .child(when(
            move || props.note.with(Option::is_some),
            move || {
                text(move || props.note.get().unwrap_or_default())
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme::INK_SECONDARY)
            },
        ))
        .child(when(
            move || error.with(Option::is_some),
            move || {
                text(move || error.get().unwrap_or_default())
                    .role(AccessibilityRole::Alert)
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme::DANGER)
            },
        ));
    view()
        .element_ref(&element)
        .when(!props.id.is_empty(), |row| row.test_id(props.id.as_str()))
        .border_t_1()
        .border_color(theme::LINE)
        .min_h(px(52.0))
        .px(px(16.0))
        .py(px(11.0))
        .map(|row| {
            if stacked {
                row.gap(px(10.0))
            } else {
                row.flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x(px(20.0))
                    .gap_y(px(10.0))
            }
        })
        .style_when(marked, |s| s.bg(theme::ACCENT_WASH))
        .style_when(props.disabled, |s| s.opacity(0.5))
        .child(words)
        .child(
            view()
                .max_w_full()
                .when(stacked, |v| v.w_full())
                .when(!stacked, |v| v.flex_shrink_0())
                .child(props.children),
        )
}

/// A part of a card that is not a setting: a list, a form.
pub fn cell() -> View {
    view()
        .border_t_1()
        .border_color(theme::LINE)
        .px(px(16.0))
        .py(px(12.0))
        .gap(px(10.0))
}

/// Each row draws the hairline above it; a card has none above its first.
fn rows() -> View {
    view().mt(px(-1.0))
}

#[derive(Clone, PartialEq, Props)]
pub struct SettingsGroupProps {
    #[prop(default)]
    pub id: SharedString,
    pub title: Prop<Option<SharedString>>,
    pub note: Prop<Option<SharedString>>,
    /// At the end of the title's line.
    pub action: Prop<Option<Slot>>,
    /// Its rows, a hairline between them.
    pub children: Prop<Children>,
}

/// A card of settings that belong together.
#[component]
pub fn SettingsGroup(props: SettingsGroupProps) -> impl IntoElement {
    let (element, _) = revealed(props.id.clone());
    let headed = props.title.with_untracked(Option::is_some);
    view()
        .element_ref(&element)
        .gap(px(8.0))
        .when(headed, |v| {
            v.child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(2.0))
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(move || props.title.get().unwrap_or_default())
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::INK_SECONDARY),
                            )
                            .child(when(
                                move || props.note.with(Option::is_some),
                                move || {
                                    text(move || props.note.get().unwrap_or_default())
                                        .text_size(px(12.0))
                                        .line_height(px(17.0))
                                        .text_color(theme::INK_SECONDARY)
                                },
                            )),
                    )
                    .child(props.action.place(|s| s)),
            )
        })
        .child(
            view()
                .rounded(px(12.0))
                .border_1()
                .border_color(theme::LINE)
                .bg(theme::SURFACE)
                .overflow_hidden()
                .child(rows().child(props.children)),
        )
}

#[derive(Clone, PartialEq, Props)]
pub struct CollapsibleSectionProps {
    #[prop(default)]
    pub id: SharedString,
    pub title: Prop<SharedString>,
    /// What is set inside, while it is folded.
    pub summary: Prop<Option<SharedString>>,
    pub badge: Prop<Option<Slot>>,
    #[prop(default)]
    pub default_open: bool,
    #[prop(lazy)]
    pub children: Prop<Children>,
}

/// A card of settings few need, folded until opened, searched for or linked to.
#[component]
pub fn CollapsibleSection(props: CollapsibleSectionProps) -> impl IntoElement {
    let nav = store().nav;
    let still = store().still;
    let open = signal(props.default_open);
    let (element, _) = revealed(props.id.clone());
    let id = props.id.clone();
    effect(move || {
        let asked = nav
            .target
            .with(|t| t.as_ref().is_some_and(|t| t.section.as_ref() == Some(&id) || t.field == id));
        if asked {
            open.set(true);
        }
    });
    view()
        .element_ref(&element)
        .rounded(px(12.0))
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::SURFACE)
        .overflow_hidden()
        .child(
            nsh_base::button()
                .on_press(move || open.update(|o| *o = !*o))
                .accessibility_label(move || Some(props.title.get()))
                .accessibility_state(move || AccessibilityState {
                    expanded: Some(open.get()),
                    ..AccessibilityState::default()
                })
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .min_h(px(48.0))
                .px(px(16.0))
                .py(px(10.0))
                .hover(|s| s.bg(theme::WASH))
                .focus_visible(|s| s.outline(px(2.0)).outline_offset(px(-2.0)).outline_color(theme::CONTROL))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    text(props.title)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::INK),
                                )
                                .child(props.badge.place(|s| s)),
                        )
                        .child(when(
                            move || !open.get() && props.summary.with(Option::is_some),
                            move || {
                                text(move || props.summary.get().unwrap_or_default())
                                    .number_of_lines(1)
                                    .text_size(px(12.0))
                                    .text_color(theme::INK_SECONDARY)
                            },
                        )),
                )
                .child(
                    view()
                        .text_color(theme::INK_FAINT)
                        .rotate(move || Radians(if open.get() { FRAC_PI_2 } else { 0.0 }))
                        .style_when(move || !still.get(), |s| s.transition_transform())
                        .child(icon(Icon::ChevronRight, 15.0)),
                ),
        )
        .child(when(open, move || {
            view().child(props.children)
        }))
}

#[derive(Clone, PartialEq, Props)]
pub struct NoticeProps {
    #[prop(default)]
    pub tone: Prop<Tone>,
    pub title: Prop<SharedString>,
    pub note: Prop<Option<SharedString>>,
    /// The text of the button that deals with it.
    pub action: Prop<Option<SharedString>>,
    #[prop(default)]
    pub busy: Prop<bool>,
    #[prop(default)]
    pub dismissable: bool,
}

#[derive(Event)]
pub enum NoticeEvent {
    Action,
    Dismiss,
}

/// Something the user should know, over what it is about.
#[component]
pub fn Notice(props: NoticeProps, cx: Scope<NoticeEvent>) -> impl IntoElement {
    let ground = move || match props.tone.get() {
        Tone::Danger => theme::DANGER_WASH,
        Tone::Warn => theme::WARN_WASH,
        _ => theme::SURFACE_SUBTLE,
    };
    let line = move || match props.tone.get() {
        Tone::Danger => theme::DANGER_LINE,
        _ => theme::LINE_STRONG,
    };
    view()
        .role(AccessibilityRole::Alert)
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(line)
        .bg(ground)
        .child(
            view()
                .text_color(move || match props.tone.get() {
                    Tone::Neutral => theme::INK_SECONDARY,
                    tone => tone.color(),
                })
                .child(icon(
                    move || match props.tone.get() {
                        Tone::Danger | Tone::Warn => Icon::CircleAlert,
                        _ => Icon::Info,
                    },
                    15.0,
                )),
        )
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(2.0))
                .child(
                    text(props.title)
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::INK)
                        .selectable(true),
                )
                .child(when(
                    move || props.note.with(Option::is_some),
                    move || {
                        text(move || props.note.get().unwrap_or_default())
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(theme::INK_SECONDARY)
                            .selectable(true)
                    },
                )),
        )
        .child(when(
            move || props.action.with(Option::is_some),
            move || {
                button()
                    .label(move || props.action.get().unwrap_or_default())
                    .small(true)
                    .busy(props.busy)
                    .on_press(move || cx.emit(NoticeEvent::Action))
            },
        ))
        .child(props.dismissable.then(|| {
            icon_button()
                .icon(Icon::X)
                .label("关闭提示")
                .on_press(move || cx.emit(NoticeEvent::Dismiss))
        }))
}
