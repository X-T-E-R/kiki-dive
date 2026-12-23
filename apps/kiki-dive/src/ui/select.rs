use nsh_base::{SelectEntry, SelectItem};
use nsh_core::{element::JsObject, prelude::*};

use super::{Icon, icon};
use crate::theme;

/// One of the things a [`Select`] or a [`Segmented`] offers.
#[derive(Clone, Debug, Default, PartialEq, JsObject)]
pub struct Choice {
    pub value: SharedString,
    pub label: SharedString,
    /// A second line, in a list.
    pub note: Option<SharedString>,
    /// Quiet text at the row's end, in a list.
    pub trailing: Option<SharedString>,
    pub disabled: bool,
}

impl Choice {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            ..Self::default()
        }
    }

    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn trailing(mut self, trailing: impl Into<SharedString>) -> Self {
        self.trailing = Some(trailing.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Of `(value, label)` pairs.
    pub fn list(pairs: &[(&'static str, &'static str)]) -> Vec<Choice> {
        pairs
            .iter()
            .map(|(value, label)| Choice::new(*value, *label))
            .collect()
    }
}

#[derive(Clone, PartialEq, Props)]
pub struct SelectProps {
    pub options: Prop<Vec<Choice>>,
    #[prop(default)]
    pub value: Prop<SharedString>,
    /// Shown while nothing, or something not offered, is chosen.
    #[prop(default = SharedString::from("请选择"))]
    pub placeholder: Prop<SharedString>,
    /// What it chooses, read out.
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// Offers a search field: for long lists.
    #[prop(default)]
    pub searchable: bool,
    #[prop(default = 180.0)]
    pub width: f32,
}

#[derive(Event)]
pub enum SelectEvent {
    #[args(value)]
    Change(SharedString),
}

/// A choice of one from a list.
#[component]
pub fn Select(props: SelectProps, cx: Scope<SelectEvent>) -> impl IntoElement {
    let find = move |value: &str| {
        props
            .options
            .with(|o| o.iter().find(|c| c.value.as_str() == value).cloned())
    };
    let shown = computed(move || find(&props.value.get()).map(|c| c.label));
    nsh_base::select()
        .items(move || {
            props.options.with(|options| {
                options
                    .iter()
                    .map(|c| {
                        SelectItem::new(c.value.clone(), c.label.clone()).disabled(c.disabled)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .value(move || shown.get().map(|_| props.value.get()))
        .on_change(move |next: &Option<SharedString>| {
            if let Some(next) = next {
                cx.emit(SelectEvent::Change(next.clone()));
            }
        })
        .searchable(props.searchable)
        .search_placeholder("搜索")
        .disabled(props.disabled)
        .accessibility_label(move || Some(props.label.get()))
        .cover(false)
        .offset(px(4.0))
        .margin(px(8.0))
        .align(Align::End)
        .popup_style(|s| {
            s.p(px(4.0))
                .max_w(px(420.0))
                .max_h(px(320.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::SURFACE)
                .text_color(theme::INK)
                .shadow_lg()
        })
        .search_style(|s| {
            s.h(px(30.0))
                .px(px(8.0))
                .mb(px(4.0))
                .rounded(px(6.0))
                .bg(theme::SURFACE_SUBTLE)
                .text_size(px(12.5))
                .text_color(theme::INK)
        })
        // The highlighted row is `focus:`, which only classes can style.
        .item_class(
            "rounded-[6px] focus:bg-black/8 dark:focus:bg-white/10 disabled:opacity-45",
        )
        .empty(
            text("没有匹配的选项")
                .p(px(10.0))
                .text_size(px(12.5))
                .text_color(theme::INK_SECONDARY),
        )
        .render_item(move |item: &SelectEntry| {
            let choice = untracked(|| find(&item.value)).unwrap_or_default();
            let value = choice.value.clone();
            view()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(10.0))
                .py(px(7.0))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(1.0))
                        .child(text(choice.label).text_size(px(12.5)))
                        .child(choice.note.map(|note| {
                            text(note)
                                .text_size(px(11.5))
                                .text_color(theme::INK_SECONDARY)
                        })),
                )
                .child(choice.trailing.map(|trailing| {
                    text(trailing)
                        .text_size(px(11.5))
                        .text_color(theme::INK_SECONDARY)
                }))
                .child(when(
                    move || props.value.get() == value,
                    || icon(Icon::Check, 13.0),
                ))
        })
        .w(px(props.width))
        .trigger(
            view()
                .w(px(props.width))
                .h(px(32.0))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pl(px(10.0))
                .pr(px(8.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::SURFACE)
                .hover(|s| s.bg(theme::SURFACE_SUBTLE))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                .style_when(props.disabled, |s| s.opacity(0.5))
                .child(
                    text(move || shown.get().unwrap_or_else(|| props.placeholder.get()))
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if shown.get().is_some() {
                                theme::INK
                            } else {
                                theme::INK_FAINT
                            }
                        }),
                )
                .child(
                    view()
                        .text_color(theme::INK_FAINT)
                        .child(icon(Icon::ChevronDown, 13.0)),
                ),
        )
}

#[derive(Clone, PartialEq, Props)]
pub struct SegmentedProps {
    pub options: Prop<Vec<Choice>>,
    #[prop(default)]
    pub value: Prop<SharedString>,
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
}

#[derive(Event)]
pub enum SegmentedEvent {
    #[args(value)]
    Change(SharedString),
}

/// A choice of one from a few, all in view.
#[component]
pub fn Segmented(props: SegmentedProps, cx: Scope<SegmentedEvent>) -> impl IntoElement {
    nsh_base::tabs()
        .accessibility_label(move || Some(props.label.get()))
        .flex_row()
        .flex_wrap()
        .flex_shrink_0()
        .self_start()
        .p(px(2.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::SURFACE_SUBTLE)
        .style_when(props.disabled, |s| s.opacity(0.5))
        .child(each(
            props.options,
            |choice: &Choice| choice.value.clone(),
            move |choice, _| {
                let value = choice.with_untracked(|c| c.value.clone());
                let pressed = value.clone();
                let selected = computed(move || props.value.get() == value);
                nsh_base::tab()
                    .selected(selected)
                    .disabled(move || props.disabled.get() || choice.with(|c| c.disabled))
                    .on_press(move |_: &()| {
                        if !selected.get_untracked() {
                            cx.emit(SegmentedEvent::Change(pressed.clone()));
                        }
                    })
                    .h(px(28.0))
                    .px(px(12.0))
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme::CLEAR)
                    .hover(|s| s.bg(theme::WASH))
                    .selected_style(|s| s.bg(theme::SURFACE).border_color(theme::LINE_STRONG))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                    .disabled_style(|s| s.opacity(0.45))
                    .child(
                        text(move || choice.with(|c| c.label.clone()))
                            .number_of_lines(1)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(move || {
                                if selected.get() {
                                    theme::INK
                                } else {
                                    theme::INK_SECONDARY
                                }
                            }),
                    )
            },
        ))
}
