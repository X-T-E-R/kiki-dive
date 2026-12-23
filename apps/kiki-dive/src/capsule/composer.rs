//! Where commands are typed.

use nsh_core::{keymap::When, prelude::*};

use super::{state::Capsule, status::Power};
use crate::theme::frame;

pub fn composer(on: Capsule) -> impl IntoElement {
    let focused = signal(false);
    for (key, earlier) in [("up", true), ("down", false)] {
        let options = KeyOptions {
            when: When::Always,
            repeat: true,
            pass_through: true,
            ..KeyOptions::default()
        };
        on_key_with(key, options, move |_| {
            if focused.get_untracked() && !on.composing.get_untracked() {
                on.recall(earlier);
            }
        });
    }
    // The field keeps its focus and its text while the assistant's state
    // changes around it.
    view()
        .flex_shrink_0()
        .min_h(px(52.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(11.0))
        .border_1()
        .border_color(frame::LINE)
        .focus_within(|s| s.border_color(frame::GHOST))
        .bg(frame::FIELD)
        .child(
            nsh_base::input()
                .element_ref(&on.input)
                .label("任务指令")
                .multiline(true)
                .submit_behavior(SubmitBehavior::Submit)
                .auto_focus(true)
                .value(move || on.draft.get())
                .placeholder(move || {
                    on.status.with(|s| match s.power {
                        Power::On => "想让我做什么？（Enter 发送，Shift+Enter 换行）",
                        Power::Unconfirmed => "正在核实助手状态，可以先写下来",
                        Power::Starting => "助手正在开启，可以先写下来",
                        Power::Stopping => "助手正在关闭，可以先写下来",
                        Power::Off if s.estop => "想让我做什么？写好后点「恢复并发送」",
                        Power::Off => "想让我做什么？写好后点「开启并发送」",
                    })
                })
                .placeholder_color(|| color(frame::GHOST))
                .caret_color(|| color(frame::HOT))
                .min_h(px(34.0))
                .max_h(px(120.0))
                .text_size(px(13.5))
                .line_height(px(22.0))
                .text_color(frame::INK)
                .on_change(move |text: &str| on.type_draft(text))
                .on_submit(move |_: &str| on.send_by_key())
                .on_composition_change(move |composition: &Composition| {
                    on.composing.set(composition.composing);
                    if !composition.composing && on.send_composed.replace(false) {
                        on.send();
                    }
                })
                .on_focus(move || focused.set(true))
                .on_blur(move || focused.set(false)),
        )
}
