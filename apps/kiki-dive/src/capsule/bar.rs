//! The bar: the mark, a few characters of state, and the three controls used
//! most.

use kiki_desktop_core::capsule::layout::{CapsuleState, capsule_layout_metrics};
use nsh_core::prelude::*;

use super::{
    controls::{hide_button, microphone_button, paper, power_button, tip},
    state::Capsule,
    status::Power,
};
use crate::theme::frame;

pub fn bar(on: Capsule) -> impl IntoElement {
    let width = move || {
        px(on
            .store
            .capsule
            .with(|c| c.metrics.as_ref().map(|m| m.visible_width_dip))
            .unwrap_or_else(|| {
                capsule_layout_metrics(CapsuleState::Collapsed, 0.0, 0.0, 0.0).visible_width_dip
            }) as f32)
    };
    paper(on, 13.0)
        .w(width)
        .h(px(44.0))
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .px(px(6.0))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .h(px(34.0))
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(6.0))
                .rounded(px(9.0))
                .hover(|s| s.bg(frame::SOFT))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
                .role(AccessibilityRole::Button)
                .label(move || {
                    SharedString::from(format!(
                        "悬浮条（{}），点击展开任务卡，拖动移位",
                        line(on).0
                    ))
                })
                .tooltip(tip(move || on.hint()))
                .cursor_pointer()
                .window_drag(true)
                .on_press(move || on.expand())
                .on_context_menu(move |_: &ContextMenuEvent| on.reset_position())
                .child(on.frame.mark(22.0))
                .child(
                    text(move || line(on).0)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || match () {
                            () if line(on).1 => frame::STOP,
                            () if on.status.with(|s| s.power == Power::Off) => frame::MUTED,
                            () => frame::INK,
                        }),
                )
                .child(when(
                    move || on.status.with(|s| s.power == Power::On),
                    move || on.frame.meter(20.0, 12.0),
                )),
        )
        .child(microphone_button(on, false))
        .child(power_button(on))
        .child(hide_button(on))
}

/// What the bar says, and whether that is trouble.
fn line(on: Capsule) -> (SharedString, bool) {
    let turn = on.unread().unwrap_or_default();
    let trouble = on
        .problem
        .with(|p| p.as_ref().map(|p| p.text.clone()))
        .or_else(|| on.status.with(|s| s.error.clone()))
        .or(turn.trouble);
    if let Some(trouble) = trouble {
        return (trouble, true);
    }
    on.status.with(|s| match turn.done {
        Some(done) if s.resting() => (done.into(), false),
        _ => (s.short.clone(), s.estop),
    })
}
