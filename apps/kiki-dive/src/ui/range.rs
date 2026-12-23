use nsh_base::SliderValue;
use nsh_core::prelude::*;

use crate::theme;

#[derive(Clone, PartialEq, Props)]
pub struct RangeProps {
    #[prop(default)]
    pub value: Prop<f64>,
    #[prop(default)]
    pub min: f64,
    #[prop(default = 100.0)]
    pub max: f64,
    #[prop(default = 1.0)]
    pub step: f64,
    /// The value as text, after the rail.
    pub shown: Prop<SharedString>,
    /// What it is for, read out.
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
}

#[derive(Event)]
pub enum RangeEvent {
    /// The value it was left at.
    #[args(value)]
    Change(f64),
}

/// A value on a rail. The thumb follows the pointer; the change is reported
/// once, when it is let go.
#[component]
pub fn Range(props: RangeProps, cx: Scope<RangeEvent>) -> impl IntoElement {
    let dragged = signal(None::<f64>);
    view()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(
            rail(props.min, props.max, props.step, props.label, props.disabled)
                .value(move || {
                    Some(SliderValue::Single(
                        dragged.get().unwrap_or_else(|| props.value.get()),
                    ))
                })
                .on_change(move |v: &SliderValue| dragged.set(Some(v.end())))
                .on_change_end(move |v: &SliderValue| {
                    if v.end() != props.value.get_untracked() {
                        cx.emit(RangeEvent::Change(v.end()));
                    }
                    dragged.set(None);
                })
                .flex_1()
                .min_w(px(140.0)),
        )
        .child(
            text(props.shown)
                .min_w(px(52.0))
                .text_right()
                .tabular_nums()
                .text_size(px(12.5))
                .text_color(theme::INK_SECONDARY),
        )
}

fn rail(
    min: f64,
    max: f64,
    step: f64,
    label: Prop<SharedString>,
    disabled: Prop<bool>,
) -> nsh_base::SliderElement {
    nsh_base::slider()
        .min(min)
        .max(max)
        .step(step)
        .disabled(disabled)
        .accessibility_label(move || Some(label.get()))
        .h(px(24.0))
        .justify_center()
        .rounded(px(6.0))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .disabled_style(|s| s.opacity(0.45))
        .track_style(|s| {
            s.w_full()
                .h(px(24.0))
                .px(px(8.0))
                .justify_center()
        })
        .indicator_style(|s| s.w_full().h(px(4.0)).rounded_full().bg(theme::LINE_STRONG))
        .range_style(|s| s.h_full().rounded_full().bg(theme::CONTROL))
        .thumb_style(|s| {
            s.size(px(16.0))
                .rounded_full()
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::SURFACE)
                .shadow_sm()
        })
}

/// How hard a model thinks, from least to most: the value, its name.
pub const EFFORTS: [(&str, &str); 9] = [
    ("none", "关闭"),
    ("xlow", "极低"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("xhigh", "超高"),
    ("2xhigh", "2 倍高"),
    ("3xhigh", "3 倍高"),
    ("max", "最高"),
];

#[derive(Clone, PartialEq, Props)]
pub struct EffortSliderProps {
    /// One of [`EFFORTS`]; empty for the model's own default.
    pub value: Prop<SharedString>,
    /// Offers the model's own default, before the others.
    #[prop(default)]
    pub or_default: bool,
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
}

#[derive(Event)]
pub enum EffortSliderEvent {
    #[args(value)]
    Change(SharedString),
}

/// How hard a model thinks, on a rail of nine steps.
#[component]
pub fn EffortSlider(props: EffortSliderProps, cx: Scope<EffortSliderEvent>) -> impl IntoElement {
    let steps: Vec<(&'static str, &'static str)> = props
        .or_default
        .then_some(("", "默认"))
        .into_iter()
        .chain(EFFORTS)
        .collect();
    let steps = stored(steps);
    let last = steps.with(|s| s.len()) - 1;
    let dragged = signal(None::<usize>);
    let at = move || {
        dragged.get().unwrap_or_else(|| {
            let value = props.value.get();
            steps.with(|s| s.iter().position(|(v, _)| *v == value.as_str()).unwrap_or(0))
        })
    };
    let name = move || {
        let at = at().min(last);
        let (value, name) = steps.with(|s| s[at]);
        match value {
            "" => format!("{name} · 跟随模型"),
            _ => format!("{name} · {value}"),
        }
    };
    let anchor = |label: &'static str| {
        text(label)
            .text_size(px(11.0))
            .text_color(theme::INK_FAINT)
    };
    view()
        .w_full()
        .gap(px(4.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(
                    rail(0.0, last as f64, 1.0, props.label, props.disabled)
                        .value(move || Some(SliderValue::Single(at() as f64)))
                        .on_change(move |v: &SliderValue| dragged.set(Some(v.end() as usize)))
                        .on_change_end(move |v: &SliderValue| {
                            let value = steps.with(|s| s[(v.end() as usize).min(last)].0);
                            if value != props.value.get_untracked().as_str() {
                                cx.emit(EffortSliderEvent::Change(value.into()));
                            }
                            dragged.set(None);
                        })
                        .flex_1(),
                )
                .child(
                    text(name)
                        .w(px(104.0))
                        .text_right()
                        .text_size(px(12.5))
                        .text_color(theme::INK),
                ),
        )
        .child(
            view()
                .flex_row()
                .justify_between()
                .pl(px(6.0))
                .pr(px(120.0))
                .child(anchor(if props.or_default { "默认" } else { "关闭" }))
                .child(anchor("最高")),
        )
}
