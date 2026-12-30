//! The capsule's buttons and strips, in its own colors.

use nsh_core::prelude::*;

use super::{
    state::{Action, Capsule},
    status::{Power, PowerAction, mic_name},
};
use crate::{
    theme::{self, frame},
    ui::{Icon, icon},
};

/// A square button with an icon. `name` is read out; `hint` shows when the
/// pointer rests on it.
pub fn icon_button(
    size: f32,
    glyph: impl IntoReactive<Icon>,
    name: impl IntoReactive<SharedString>,
    hint: impl IntoReactive<SharedString>,
) -> nsh_base::ButtonElement {
    let name = name.into_reactive();
    nsh_base::button()
        .accessibility_label(move || Some(name.get()))
        .size(px(size))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .text_color(frame::INK)
        .hover(|s| s.bg(frame::SOFT))
        .active(|s| s.opacity(0.7))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
        .disabled_style(|s| s.opacity(0.4))
        .tooltip(tip(hint))
        .child(icon(glyph, 15.0))
}

/// The text shown when the pointer rests on a control.
pub fn tip(label: impl IntoReactive<SharedString>) -> nsh_base::TooltipElement {
    nsh_base::tooltip()
        .rounded(px(6.0))
        .border_1()
        .border_color(frame::BORDER)
        .bg(frame::PAPER)
        .px(px(8.0))
        .py(px(4.0))
        .max_w(px(320.0))
        .child(text(label).text_size(px(12.0)).text_color(frame::INK))
}

/// A small button with a text.
pub fn text_button(label: impl IntoReactive<SharedString>) -> nsh_base::ButtonElement {
    nsh_base::button()
        .h(px(24.0))
        .px(px(8.0))
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .border_1()
        .border_color(frame::BORDER)
        .bg(frame::PAPER)
        .text_color(frame::INK)
        .hover(|s| s.border_color(frame::INK))
        .active(|s| s.opacity(0.7))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
        .disabled_style(|s| s.opacity(0.45))
        .child(
            text(label)
                .number_of_lines(1)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM),
        )
}

/// The power button.
pub fn power_button(on: Capsule) -> nsh_base::ButtonElement {
    let action = computed(move || on.status.with(|s| s.power_action()));
    let starts = move || matches!(action.get(), PowerAction::Start | PowerAction::Recover);
    let busy = move || on.is_busy(Action::Power(action.get()));
    icon_button(
        32.0,
        move || action.get().icon(),
        move || action.get().label(),
        move || action.get().label(),
    )
    .disabled(move || busy() || action.get() == PowerAction::Stopping)
    .busy(move || {
        busy()
            || on
                .status
                .with(|s| matches!(s.power, Power::Starting | Power::Stopping))
    })
    .bg(move || if starts() { frame::HOT } else { frame::SOFT })
    .text_color(move || if starts() { frame::PAPER } else { frame::INK })
    .hover(|s| s.opacity(0.85))
    .on_press(move || on.power())
}

/// The microphone's mode; a press goes to the next. With `named`, the mode
/// stands beside the icon.
pub fn microphone_button(on: Capsule, named: bool) -> nsh_base::ButtonElement {
    let mode = computed(move || on.status.with(|s| s.mic));
    icon_button(
        32.0,
        move || {
            if mode.get() == kiki_dive_contract::MicMode::Off {
                Icon::MicOff
            } else {
                Icon::Mic
            }
        },
        move || format!("切换语音输入模式，当前：{}", mic_name(mode.get())),
        move || {
            format!(
                "语音模式：{}（点击切换 按键 / 常开 / 闭麦）",
                mic_name(mode.get())
            )
        },
    )
    .map(|button| {
        if named {
            button.w(Length::Auto).px(px(8.0)).flex_row().gap(px(6.0))
        } else {
            button
        }
    })
    .disabled(move || on.is_busy(Action::Microphone))
    .busy(move || on.is_busy(Action::Microphone))
    .on_press(move || on.next_microphone())
    .child(when(
        move || named,
        move || {
            text(move || mic_name(mode.get()))
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
        },
    ))
    .child(when(
        move || on.status.with(|s| s.capturing),
        || {
            view()
                .absolute()
                .top(px(5.0))
                .right(px(5.0))
                .size(px(5.0))
                .rounded_full()
                .bg(frame::HOT)
        },
    ))
}

pub fn hide_button(on: Capsule) -> nsh_base::ButtonElement {
    icon_button(
        32.0,
        Icon::X,
        "隐藏悬浮块",
        "隐藏悬浮块（不中断助手，托盘或快捷键可恢复）",
    )
    .disabled(move || on.is_busy(Action::Hide))
    .on_press(move || on.hide())
}

/// The paper the capsule is on. Its border tells an emergency stop and a
/// failure apart from the rest at a glance.
pub fn paper(on: Capsule, radius: f32) -> View {
    view()
        .rounded(px(radius))
        .border_1()
        .border_color(move || {
            if on.status.with(|s| s.estop) {
                frame::STOP
            } else {
                frame::BORDER
            }
        })
        .bg(frame::PAPER)
        .shadow_md()
}

/// A line of the card about something, with what can be done about it.
pub fn strip(ink: AdaptiveColor) -> View {
    view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_h(px(34.0))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(frame::LINE)
        .bg(frame::SOFT)
        .text_color(ink)
}

pub fn strip_text(label: impl IntoReactive<SharedString>) -> Text {
    text(label)
        .flex_1()
        .min_w(px(0.0))
        .text_size(px(12.0))
        .selectable(true)
}

/// What the text beside it is.
pub fn tag(
    name: impl IntoReactive<SharedString>,
    alarming: impl Fn() -> bool + 'static,
) -> impl IntoElement {
    text(name)
        .flex_shrink_0()
        .text_size(px(12.0))
        .line_height(px(19.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(move || if alarming() { frame::STOP } else { frame::HOT })
}

/// A line between the parts of the card.
pub fn rule() -> View {
    view().h(px(1.0)).bg(frame::LINE)
}

/// Nothing behind a control.
pub const BARE: AdaptiveColor = theme::CLEAR;
