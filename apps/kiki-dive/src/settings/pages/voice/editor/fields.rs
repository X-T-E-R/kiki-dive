//! The editor's controls, each over one part of the draft.

use nsh_core::prelude::*;
use serde::{Serialize, de::DeserializeOwned};

use super::{
    super::service::{hidden_field, labelled},
    Editor,
    draft::{Draft, Row, json},
};
use crate::{
    settings::{
        bound::{name_of, value_named},
        job::failure,
    },
    theme,
    ui::{ButtonTone, Choice, Icon, button, icon, icon_button, number_field, segmented, select, text_field, toggle},
};

/// A part of the draft, to read and to write.
pub type Part<T> = (fn(&Draft) -> &T, fn(&mut Draft) -> &mut T);

/// `part!(http.endpoint)`: that field of the draft.
macro_rules! part {
    ($($field:ident).+) => {
        (
            |d: &$crate::settings::pages::voice::editor::draft::Draft| &d.$($field).+,
            |d: &mut $crate::settings::pages::voice::editor::draft::Draft| &mut d.$($field).+,
        )
    };
}
pub(super) use part;

fn read<T: Clone + PartialEq + 'static>(editor: Editor, part: Part<T>) -> Memo<T> {
    computed(move || editor.draft.with(|d| part.0(d).clone()))
}

/// Fields side by side while there is room.
pub fn line() -> View {
    view().flex_row().flex_wrap().gap(px(10.0))
}

/// A text of the draft. Every key counts at once: saving takes what is seen.
pub fn words(editor: Editor, label: &'static str, placeholder: &'static str, part: Part<String>) -> impl IntoElement {
    let value = read(editor, part);
    labelled(
        label,
        text_field()
            .label(label)
            .placeholder(SharedString::from(placeholder))
            .immediate(true)
            .value(move || SharedString::from(value.get()))
            .on_change(move |text: &SharedString| {
                editor.edit(|d| *part.1(d) = text.to_string());
            }),
    )
}

/// A path, typed or picked.
pub fn path(
    editor: Editor,
    label: &'static str,
    placeholder: &'static str,
    folder: bool,
    part: Part<String>,
) -> impl IntoElement {
    let value = read(editor, part);
    labelled(
        label,
        view()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .child(
                view().flex_1().min_w(px(0.0)).child(
                    text_field()
                        .label(label)
                        .placeholder(SharedString::from(placeholder))
                        .immediate(true)
                        .value(move || SharedString::from(value.get()))
                        .on_change(move |text: &SharedString| {
                            editor.edit(|d| *part.1(d) = text.to_string());
                        }),
                ),
            )
            .child(browse(label, folder, move |path| {
                editor.edit(|d| *part.1(d) = path);
            })),
    )
}

/// Asks the system for a path.
pub fn browse(what: &'static str, folder: bool, picked: impl Fn(String) + Clone + 'static) -> impl IntoElement {
    icon_button()
        .icon(Icon::FolderOpen)
        .label(format!("浏览{what}"))
        .on_press(move || {
            let picked = picked.clone();
            spawn(async move {
                let dialog = file_dialog().title(what);
                let path = if folder {
                    dialog.open_folder().await
                } else {
                    dialog.open_file().await
                };
                if let Ok(Some(path)) = path {
                    picked(path.to_string_lossy().into_owned());
                }
            });
        })
}

/// A longer text; JSON tells what is wrong with it as it is typed.
pub fn block(
    editor: Editor,
    label: &'static str,
    placeholder: &'static str,
    lines: u32,
    is_json: bool,
    part: Part<String>,
) -> impl IntoElement {
    let value = read(editor, part);
    let wrong = computed(move || {
        is_json
            .then(|| value.with(|v| json(v).err()))
            .flatten()
            .map(SharedString::from)
    });
    labelled(
        label,
        view()
            .gap(px(4.0))
            .child(
                text_field()
                    .label(label)
                    .placeholder(SharedString::from(placeholder))
                    .mono(true)
                    .lines(lines)
                    .immediate(true)
                    .invalid(move || wrong.with(Option::is_some))
                    .value(move || SharedString::from(value.get()))
                    .on_change(move |text: &SharedString| {
                        editor.edit(|d| *part.1(d) = text.to_string());
                    }),
            )
            .child(failure(wrong)),
    )
}

/// One of a few, by the names they are saved under.
pub fn pick<T>(
    editor: Editor,
    label: &'static str,
    options: &'static [(&'static str, &'static str)],
    part: Part<T>,
) -> impl IntoElement
where
    T: Serialize + DeserializeOwned + Clone + PartialEq + 'static,
{
    let value = read(editor, part);
    let choose = move |name: &SharedString| {
        if let Ok(value) = value_named::<T>(name) {
            editor.edit(|d| *part.1(d) = value);
        }
    };
    let shown = move || value.with(|v| name_of(v));
    labelled(
        label,
        view().items_start().child(if options.len() > 3 {
            select()
                .label(label)
                .width(260.0)
                .options(Choice::list(options))
                .value(shown)
                .on_change(choose)
                .into_element()
        } else {
            segmented()
                .label(label)
                .options(Choice::list(options))
                .value(shown)
                .on_change(choose)
                .into_element()
        }),
    )
}

pub fn switch(editor: Editor, label: &'static str, part: Part<bool>) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .min_h(px(30.0))
        .child(text(label).text_size(px(12.5)).text_color(theme::INK_SECONDARY))
        .child(
            toggle()
                .label(label)
                .on(read(editor, part))
                .on_change(move |on: &bool| editor.edit(|d| *part.1(d) = *on)),
        )
}

/// A whole number; `zero` is what 0 means, when it means something of its own.
#[derive(Clone, Copy)]
pub struct Count {
    pub unit: &'static str,
    pub step: f64,
    pub max: f64,
    pub zero: Option<(&'static str, f64)>,
}

pub fn count(
    editor: Editor,
    label: &'static str,
    shape: Count,
    get: fn(&Draft) -> u64,
    set: fn(&mut Draft, u64),
) -> impl IntoElement {
    let value = computed(move || editor.draft.with(get));
    let field = number_field()
        .label(label)
        .unit(shape.unit)
        .step(shape.step)
        .max(shape.max)
        .value(move || value.get() as f64)
        .on_change(move |n: &f64| {
            let n = *n as u64;
            editor.edit(|d| set(d, n));
        });
    labelled(
        label,
        view().items_start().child(match shape.zero {
            Some((label, restore)) => field.zero_label(SharedString::from(label)).restore(restore),
            None => field.min(1.0),
        }),
    )
}

/// Whether what `name` holds should not be read over a shoulder.
fn secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.is_empty()
        || ["auth", "key", "token", "secret", "password", "cookie", "credential"]
            .iter()
            .any(|word| name.contains(word))
}

/// A table of the draft's.
pub fn table(editor: Editor, label: &'static str, add: &'static str, part: Part<Vec<Row>>) -> impl IntoElement {
    table_of(label, add, read(editor, part), move |change| {
        editor.edit(|d| change(part.1(d)));
    })
}

/// A table of names and values; `edit` applies a change to its lines.
pub fn table_of(
    label: &'static str,
    add: &'static str,
    rows: Memo<Vec<Row>>,
    edit: impl Fn(&dyn Fn(&mut Vec<Row>)) + Copy + 'static,
) -> impl IntoElement {
    let change = move |key: u64, change: &dyn Fn(&mut Row)| {
        edit(&|rows| {
            if let Some(row) = rows.iter_mut().find(|r| r.key == key) {
                change(row);
            }
        });
    };
    labelled(
        label,
        view()
            .gap(px(6.0))
            .child(each(
                rows,
                |row: &Row| row.key,
                move |row, index| {
                    let key = row.with_untracked(|r| r.key);
                    let hidden = computed(move || row.with(|r| secret(&r.name)));
                    let value = move || row.with(|r| SharedString::from(r.value.clone()));
                    let set = move |text: SharedString| {
                        change(key, &|r| r.value = text.to_string());
                    };
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            view().w(px(180.0)).child(
                                text_field()
                                    .label(move || format!("{label}名称 {}", index.get() + 1))
                                    .placeholder("名称")
                                    .immediate(true)
                                    .value(move || row.with(|r| SharedString::from(r.name.clone())))
                                    .on_change(move |text: &SharedString| {
                                        change(key, &|r| r.name = text.to_string());
                                    }),
                            ),
                        )
                        .child(
                            view().flex_1().min_w(px(0.0)).child(
                                when(hidden, move || {
                                    hidden_field(
                                        format!("{label}值 {}", index.get_untracked() + 1).into(),
                                        "值".into(),
                                        value,
                                        set,
                                    )
                                })
                                .otherwise(move || {
                                    text_field()
                                        .label(move || format!("{label}值 {}", index.get() + 1))
                                        .placeholder("值")
                                        .mono(true)
                                        .immediate(true)
                                        .value(value)
                                        .on_change(move |text: &SharedString| set(text.clone()))
                                }),
                            ),
                        )
                        .child(remove(label, index, move || {
                            edit(&|rows| rows.retain(|r| r.key != key));
                        }))
                },
            ))
            .child(add_button(add, move || {
                edit(&|rows| rows.push(Row::new("", "")));
            })),
    )
}

/// The arguments of a program, one by one. An empty one is passed as it is.
pub fn arguments(editor: Editor, label: &'static str, part: Part<Vec<Row>>) -> impl IntoElement {
    let rows = read(editor, part);
    labelled(
        label,
        view()
            .gap(px(6.0))
            .child(each(
                rows,
                |row: &Row| row.key,
                move |row, index| {
                    let key = row.with_untracked(|r| r.key);
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            view().flex_1().min_w(px(0.0)).child(
                                text_field()
                                    .label(move || format!("{label} {}", index.get() + 1))
                                    .placeholder("（可留空作为空串参数）")
                                    .mono(true)
                                    .immediate(true)
                                    .value(move || row.with(|r| SharedString::from(r.value.clone())))
                                    .on_change(move |text: &SharedString| {
                                        editor.edit(|d| {
                                            let row = part.1(d).iter_mut().find(|r| r.key == key);
                                            if let Some(row) = row {
                                                row.value = text.to_string();
                                            }
                                        });
                                    }),
                            ),
                        )
                        .child(remove(label, index, move || {
                            editor.edit(|d| part.1(d).retain(|r| r.key != key));
                        }))
                },
            ))
            .child(add_button("添加参数", move || {
                editor.edit(|d| part.1(d).push(Row::new("", "")));
            })),
    )
}

fn remove(label: &'static str, index: ReadSignal<usize>, remove: impl Fn() + 'static) -> impl IntoElement {
    icon_button()
        .icon(Icon::X)
        .label(move || format!("移除{label} {}", index.get() + 1))
        .danger(true)
        .on_press(remove)
}

fn add_button(label: &'static str, add: impl Fn() + 'static) -> impl IntoElement {
    view().items_start().child(
        button()
            .label(label)
            .icon(Icon::Plus)
            .tone(ButtonTone::Quiet)
            .small(true)
            .on_press(add),
    )
}

/// What few need, folded.
pub fn fold<E: IntoElement>(title: &'static str, children: impl Fn() -> E + 'static) -> impl IntoElement {
    let open = signal(false);
    view()
        .gap(px(10.0))
        .child(
            nsh_base::button()
                .accessibility_label(title)
                .accessibility_state(move || AccessibilityState {
                    expanded: Some(open.get()),
                    ..AccessibilityState::default()
                })
                .on_press(move || open.update(|o| *o = !*o))
                .flex_row()
                .items_center()
                .self_start()
                .gap(px(5.0))
                .h(px(26.0))
                .rounded(px(6.0))
                .text_color(theme::INK_SECONDARY)
                .hover(|s| s.text_color(theme::INK))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                .child(icon(
                    move || {
                        if open.get() {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        }
                    },
                    13.0,
                ))
                .child(text(title).text_size(px(12.5)).font_weight(FontWeight::MEDIUM)),
        )
        .child(when(open, children))
}

#[cfg(test)]
mod tests {
    use super::secret;

    #[test]
    fn names_of_secrets_are_known() {
        for name in ["Authorization", "X-Api-Key", "MY_TOKEN", "", "Cookie"] {
            assert!(secret(name), "{name}");
        }
        assert!(!secret("Content-Type"));
        assert!(!secret("LANG"));
    }
}
