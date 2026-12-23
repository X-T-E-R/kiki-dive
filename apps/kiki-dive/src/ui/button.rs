use nsh_core::{element::PropEnum, prelude::*};

use super::{Icon, icon};
use crate::theme;

/// What a button is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PropEnum)]
pub enum ButtonTone {
    /// The one main action of its place.
    Primary,
    #[default]
    Secondary,
    /// Without a border, among others.
    Quiet,
    /// Deletes, or cannot be undone.
    Danger,
}

nsh_core::static_reactive!(ButtonTone: ButtonTone);

#[derive(Clone, PartialEq, Props)]
pub struct ButtonProps {
    pub label: Prop<SharedString>,
    pub icon: Prop<Option<Icon>>,
    #[prop(default)]
    pub tone: ButtonTone,
    /// In a row of its like, or beside small text.
    #[prop(default)]
    pub small: Prop<bool>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// Working on it: takes no press.
    #[prop(default)]
    pub busy: Prop<bool>,
}

#[derive(Event)]
pub enum ButtonEvent {
    Press,
}

/// A button with a text, and an icon before it.
#[component]
pub fn Button(props: ButtonProps, cx: Scope<ButtonEvent>) -> impl IntoElement {
    let tone = props.tone;
    let (ground, ink, line, hover) = match tone {
        ButtonTone::Primary => (
            theme::CONTROL,
            theme::ON_CONTROL,
            theme::CONTROL,
            theme::CONTROL_HOVER,
        ),
        ButtonTone::Secondary => (
            theme::SURFACE,
            theme::INK,
            theme::LINE_STRONG,
            theme::SURFACE_SUBTLE,
        ),
        ButtonTone::Quiet => (
            theme::CLEAR,
            theme::INK_SECONDARY,
            theme::CLEAR,
            theme::WASH_STRONG,
        ),
        ButtonTone::Danger => (
            theme::DANGER_WASH,
            theme::DANGER,
            theme::DANGER_LINE,
            theme::DANGER_LINE,
        ),
    };
    nsh_base::button()
        .disabled(move || props.disabled.get() || props.busy.get())
        .accessibility_label(move || Some(props.label.get()))
        .on_press(move || cx.emit(ButtonEvent::Press))
        .h(move || px(if props.small.get() { 30.0 } else { 34.0 }))
        .px(move || px(if props.small.get() { 10.0 } else { 14.0 }))
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(line)
        .bg(ground)
        .text_color(ink)
        .hover(move |s| s.bg(hover))
        .active(|s| s.opacity(0.75))
        .focus_visible(|s| s.outline(px(2.0)).outline_offset(px(1.0)).outline_color(theme::CONTROL))
        .disabled_style(|s| s.opacity(0.45))
        .child(when(
            move || props.icon.get().is_some(),
            move || icon(move || props.icon.get().unwrap_or(Icon::Check), 14.0),
        ))
        .child(
            text(props.label)
                .number_of_lines(1)
                .font_weight(FontWeight::MEDIUM)
                .text_size(move || px(if props.small.get() { 12.0 } else { 13.0 })),
        )
}

#[derive(Clone, PartialEq, Props)]
pub struct IconButtonProps {
    pub icon: Prop<Icon>,
    /// What it does: read out, and shown when the pointer rests on it.
    pub label: Prop<SharedString>,
    /// Points; the icon is half of it.
    #[prop(default = 28.0)]
    pub size: f32,
    #[prop(default)]
    pub disabled: Prop<bool>,
    #[prop(default)]
    pub danger: bool,
}

#[derive(Event)]
pub enum IconButtonEvent {
    Press,
}

/// A button that is an icon.
#[component]
pub fn IconButton(props: IconButtonProps, cx: Scope<IconButtonEvent>) -> impl IntoElement {
    let ink = if props.danger { theme::DANGER } else { theme::INK };
    nsh_base::button()
        .disabled(props.disabled)
        .accessibility_label(move || Some(props.label.get()))
        .on_press(move || cx.emit(IconButtonEvent::Press))
        .size(px(props.size))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .text_color(theme::INK_SECONDARY)
        .hover(move |s| s.bg(theme::WASH_STRONG).text_color(ink))
        .active(|s| s.opacity(0.7))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .disabled_style(|s| s.opacity(0.4))
        .tooltip(hint(props.label))
        .child(icon(props.icon, (props.size * 0.54).round()))
}

/// The text shown when the pointer rests on a control.
pub fn hint(label: impl IntoReactive<SharedString>) -> nsh_base::TooltipElement {
    nsh_base::tooltip()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme::LINE_STRONG)
        .bg(theme::SURFACE)
        .px(px(8.0))
        .py(px(4.0))
        .max_w(px(320.0))
        .child(text(label).text_size(px(12.0)).text_color(theme::INK))
}

/// What a mark says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PropEnum)]
pub enum Tone {
    #[default]
    Neutral,
    Ok,
    Warn,
    Danger,
    Teal,
}

nsh_core::static_reactive!(Tone: Tone);

impl Tone {
    pub const fn color(self) -> AdaptiveColor {
        match self {
            Tone::Neutral => theme::INK_FAINT,
            Tone::Ok => theme::OK,
            Tone::Warn => theme::WARN,
            Tone::Danger => theme::DANGER,
            Tone::Teal => theme::TEAL,
        }
    }
}

#[derive(Clone, PartialEq, Props)]
pub struct BadgeProps {
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub tone: Prop<Tone>,
}

/// A short state beside a title: a dot in its color, except for a neutral one.
#[component]
pub fn Badge(props: BadgeProps) -> impl IntoElement {
    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(6.0))
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::SURFACE_SUBTLE)
        .child(when(
            move || props.tone.get() != Tone::Neutral,
            move || {
                view()
                    .size(px(6.0))
                    .rounded_full()
                    .bg(move || props.tone.get().color())
            },
        ))
        .child(
            text(props.label)
                .number_of_lines(1)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK_SECONDARY),
        )
}
