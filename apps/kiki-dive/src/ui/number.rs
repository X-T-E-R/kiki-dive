use std::time::Duration;

use nsh_core::prelude::*;

use super::{on_arrows, on_leaving, toggle::checkbox};
use crate::theme;

const TYPING_RESTS: Duration = Duration::from_millis(700);

#[derive(Clone, PartialEq, Props)]
pub struct NumberFieldProps {
    #[prop(default)]
    pub value: Prop<f64>,
    #[prop(default)]
    pub min: Prop<f64>,
    pub max: Prop<Option<f64>>,
    /// What the arrow keys add.
    #[prop(default = 1.0)]
    pub step: f64,
    pub unit: Prop<Option<SharedString>>,
    /// What it is for, read out.
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// Set where 0 means none or automatic: the text of the checkbox that sets it.
    pub zero_label: Option<SharedString>,
    /// The value unticking that checkbox gives.
    #[prop(default = 1000.0)]
    pub restore: f64,
}

#[derive(Event)]
pub enum NumberFieldEvent {
    /// A value in range, once typing rests or ends.
    #[args(value)]
    Change(f64),
}

/// The number in `text`, brought into range. `None` while it is not one.
fn accepted(text: &str, min: f64, max: Option<f64>, zero: bool) -> Option<f64> {
    let value: f64 = text.trim().parse().ok().filter(|v: &f64| v.is_finite())?;
    if zero && value == 0.0 {
        return Some(0.0);
    }
    Some(value.max(min).min(max.unwrap_or(f64::INFINITY)))
}

fn shown(value: f64) -> SharedString {
    ((value * 1e6).round() / 1e6).to_string().into()
}

/// A number with its unit. A value being typed is taken once it is finished, so
/// "1" on the way to "120" changes nothing.
#[component]
pub fn NumberField(props: NumberFieldProps, cx: Scope<NumberFieldEvent>) -> impl IntoElement {
    let draft = signal(None::<SharedString>);
    let timer = stored(None::<Spawned<()>>);
    let zero = props.zero_label.is_some();
    let zero_label = props.zero_label.clone();
    let off = computed(move || zero && props.value.get() == 0.0);

    let take = move || {
        if let Some(waiting) = timer.replace(None) {
            waiting.cancel();
        }
        let Some(text) = draft.get_untracked() else {
            return;
        };
        let value = accepted(
            &text,
            props.min.get_untracked(),
            props.max.get_untracked(),
            zero,
        );
        if let Some(value) = value
            && value != props.value.get_untracked()
        {
            cx.emit(NumberFieldEvent::Change(value));
        }
    };
    let nudge = move |by: f64| {
        let from = draft
            .get_untracked()
            .and_then(|text| text.trim().parse::<f64>().ok())
            .unwrap_or_else(|| props.value.get_untracked());
        let next = (from + by)
            .max(props.min.get_untracked())
            .min(props.max.get_untracked().unwrap_or(f64::INFINITY));
        draft.set(Some(shown(next)));
        take();
    };

    let focused = signal(false);
    on_arrows(focused, move |by| nudge(f64::from(by) * props.step));
    on_leaving(focused, take);

    let field = nsh_base::input()
        .value(move || {
            draft
                .get()
                .unwrap_or_else(|| shown(props.value.get()))
                .to_string()
        })
        .on_change(move |text: &str| {
            let numeric = text
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.' || c == '-');
            if !numeric {
                draft.update(|_| {});
                return;
            }
            draft.set(Some(text.to_owned().into()));
            if let Some(waiting) = timer.replace(None) {
                waiting.cancel();
            }
            timer.replace(Some(spawn(async move {
                nsh_core::element::timer(TYPING_RESTS).await;
                timer.replace(None);
                take();
            })));
        })
        .on_focus(move || focused.set(true))
        .on_blur(move || {
            focused.set(false);
            take();
            draft.set(None);
        })
        .on_submit(move |_: &str| take())
        .keyboard_type(KeyboardType::Numeric)
        .disabled(move || props.disabled.get() || off.get())
        .label(props.label)
        .caret_color(|| color(theme::INK))
        .h(px(30.0))
        .w(px(84.0))
        .px(px(10.0))
        .text_right()
        .tabular_nums()
        .text_size(px(13.0))
        .text_color(theme::INK);

    view()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(12.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .rounded(px(7.0))
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::SURFACE)
                .focus_within(|s| s.border_color(theme::CONTROL))
                .style_when(move || props.disabled.get() || off.get(), |s| s.opacity(0.5))
                .child(field)
                .child(when(
                    move || props.unit.get().is_some(),
                    move || {
                        text(move || props.unit.get().unwrap_or_default())
                            .pr(px(10.0))
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY)
                    },
                )),
        )
        .child(zero_label.map(|label| {
            checkbox()
                .label(label)
                .on(off)
                .disabled(props.disabled)
                .on_change(move |none: &bool| {
                    draft.set(None);
                    let value = if *none { 0.0 } else { props.restore };
                    cx.emit(NumberFieldEvent::Change(value));
                })
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_brought_into_range() {
        assert_eq!(accepted("12", 0.0, Some(10.0), false), Some(10.0));
        assert_eq!(accepted("-3", 1.0, None, false), Some(1.0));
        assert_eq!(accepted("0", 5.0, None, true), Some(0.0));
        assert_eq!(accepted("0", 5.0, None, false), Some(5.0));
        assert_eq!(accepted("", 0.0, None, false), None);
        assert_eq!(accepted("-", 0.0, None, false), None);
    }

    #[test]
    fn a_number_shows_without_noise() {
        assert_eq!(shown(120.0).as_str(), "120");
        assert_eq!(shown(0.1 + 0.2).as_str(), "0.3");
    }
}
