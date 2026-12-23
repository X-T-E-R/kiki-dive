use nsh_core::prelude::*;

use super::{Icon, icon};
use crate::{store::store, theme};

#[derive(Clone, PartialEq, Props)]
pub struct ToggleProps {
    #[prop(default)]
    pub on: Prop<bool>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// What it switches, read out.
    pub label: Prop<SharedString>,
}

#[derive(Event)]
pub enum ToggleEvent {
    #[args(on)]
    Change(bool),
}

/// An on / off switch.
#[component]
pub fn Toggle(props: ToggleProps, cx: Scope<ToggleEvent>) -> impl IntoElement {
    let still = store().still;
    nsh_base::switch()
        .checked(props.on)
        .disabled(props.disabled)
        .accessibility_label(move || Some(props.label.get()))
        .on_change(move |on: &bool| cx.emit(ToggleEvent::Change(*on)))
        .flex_shrink_0()
        .rounded_full()
        .focus_visible(|s| {
            s.outline(px(2.0))
                .outline_offset(px(1.0))
                .outline_color(theme::CONTROL)
        })
        .disabled_style(|s| s.opacity(0.45))
        .track_style(|s| {
            s.w(px(38.0))
                .h(px(22.0))
                .p(px(3.0))
                .rounded_full()
                .bg(theme::LINE_STRONG)
                .style_when(move || !still.get(), |s| s.transition_colors())
                .checked(|s| s.bg(theme::CONTROL))
        })
        .thumb_style(|s| {
            s.size(px(16.0))
                .rounded_full()
                .bg(theme::SURFACE)
                .style_when(move || !still.get(), |s| s.transition_transform())
                .checked(|s| s.translate_x(px(16.0)).bg(theme::ON_CONTROL))
        })
}

#[derive(Clone, PartialEq, Props)]
pub struct CheckboxProps {
    #[prop(default)]
    pub on: Prop<bool>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    pub label: Prop<SharedString>,
}

#[derive(Event)]
pub enum CheckboxEvent {
    #[args(on)]
    Change(bool),
}

/// A checkbox with its text, for one of several or a choice beside a field.
#[component]
pub fn Checkbox(props: CheckboxProps, cx: Scope<CheckboxEvent>) -> impl IntoElement {
    nsh_base::checkbox()
        .checked(props.on)
        .disabled(props.disabled)
        .accessibility_label(move || Some(props.label.get()))
        .on_change(move |on: &bool| cx.emit(CheckboxEvent::Change(*on)))
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .min_h(px(30.0))
        .disabled_style(|s| s.opacity(0.45))
        .indicator_style(|s| {
            s.size(px(15.0))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::SURFACE)
                .checked(|s| s.bg(theme::CONTROL).border_color(theme::CONTROL))
        })
        .indicator(
            view()
                .text_color(theme::ON_CONTROL)
                .child(when(props.on, || icon(Icon::Check, 11.0))),
        )
        .child(
            text(props.label)
                .text_size(px(12.5))
                .text_color(theme::INK_SECONDARY),
        )
}
