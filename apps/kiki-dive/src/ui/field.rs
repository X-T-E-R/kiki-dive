use std::time::Duration;

use nsh_core::prelude::*;

use super::on_leaving;
use crate::theme;

/// How long typing rests before it is taken.
const TYPING_RESTS: Duration = Duration::from_millis(500);

#[derive(Clone, PartialEq, Props)]
pub struct TextFieldProps {
    #[prop(default)]
    pub value: Prop<SharedString>,
    #[prop(default)]
    pub placeholder: Prop<SharedString>,
    /// What it is for, read out.
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    #[prop(default)]
    pub masked: Prop<bool>,
    /// For addresses, paths and code.
    #[prop(default)]
    pub mono: bool,
    /// Lines shown; more than one makes it a text area.
    #[prop(default = 1)]
    pub lines: u32,
    /// Reports every keystroke rather than waiting for typing to rest.
    #[prop(default)]
    pub immediate: bool,
    #[prop(default)]
    pub invalid: Prop<bool>,
}

#[derive(Event)]
pub enum TextFieldEvent {
    /// The text the user left there: once typing rests, and when the field loses
    /// the focus.
    #[args(text)]
    Change(SharedString),
    /// Return, in a single line.
    #[args(text)]
    Submit(SharedString),
    Focus,
    Blur,
}

/// A text field. It keeps what is being typed until it reports it, so a value
/// arriving from elsewhere never throws typing away.
#[component]
pub fn TextField(props: TextFieldProps, cx: Scope<TextFieldEvent>) -> impl IntoElement {
    let draft = signal(None::<SharedString>);
    let timer = stored(None::<Spawned<()>>);
    let focused = signal(false);
    let multiline = props.lines > 1;

    let report = move || {
        if let Some(waiting) = timer.replace(None) {
            waiting.cancel();
        }
        let Some(text) = draft.get_untracked() else {
            return;
        };
        if text != props.value.get_untracked() {
            cx.emit(TextFieldEvent::Change(text));
        }
        if !focused.get_untracked() {
            draft.set(None);
        }
    };
    on_leaving(focused, report);

    nsh_base::input()
        .value(move || {
            draft.get().unwrap_or_else(|| props.value.get()).to_string()
        })
        .on_change(move |text: &str| {
            let text = SharedString::from(text.to_owned());
            if props.immediate {
                // The value holds every keystroke, so clearing it clears the field.
                cx.emit(TextFieldEvent::Change(text));
                return;
            }
            draft.set(Some(text));
            if let Some(waiting) = timer.replace(None) {
                waiting.cancel();
            }
            timer.replace(Some(spawn(async move {
                nsh_core::element::timer(TYPING_RESTS).await;
                timer.replace(None);
                report();
            })));
        })
        .on_focus(move || {
            focused.set(true);
            cx.emit(TextFieldEvent::Focus);
        })
        .on_blur(move || {
            focused.set(false);
            report();
            draft.set(None);
            cx.emit(TextFieldEvent::Blur);
        })
        .on_submit(move |text: &str| {
            report();
            cx.emit(TextFieldEvent::Submit(text.to_owned().into()));
        })
        .placeholder(move || props.placeholder.get().to_string())
        .placeholder_color(|| color(theme::INK_FAINT))
        .caret_color(|| color(theme::INK))
        .masked(props.masked)
        .multiline(multiline)
        .disabled(props.disabled)
        .label(props.label)
        .w_full()
        .min_w(px(0.0))
        .map(move |field| {
            if multiline {
                field.h(px(props.lines as f32 * 19.0 + 18.0)).py(px(8.0))
            } else {
                field.h(px(34.0))
            }
        })
        .px(px(10.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(move || {
            if props.invalid.get() {
                theme::DANGER
            } else {
                theme::LINE_STRONG
            }
        })
        .bg(theme::SURFACE)
        .text_size(px(13.0))
        .when(multiline, |field| field.line_height(px(19.0)))
        .text_color(theme::INK)
        .when(props.mono, |field| field.font_family(theme::MONO))
        .focus(|s| s.border_color(theme::CONTROL))
        .style_when(props.disabled, |s| s.opacity(0.5))
}
