use nsh_core::prelude::*;

use super::{Icon, icon_button};
use crate::theme;

#[derive(Clone, PartialEq, Props)]
pub struct ShortcutFieldProps {
    /// The shortcut as the settings spell it (`Ctrl+Shift+Space`); empty for none.
    #[prop(default)]
    pub value: Prop<SharedString>,
    /// What it does, read out.
    pub label: Prop<SharedString>,
    #[prop(default)]
    pub disabled: Prop<bool>,
    /// Offers to have none.
    #[prop(default)]
    pub clearable: bool,
}

#[derive(Event)]
pub enum ShortcutFieldEvent {
    #[args(shortcut)]
    Change(SharedString),
}

/// What a key pressed while recording means.
#[derive(Debug, PartialEq, Eq)]
enum Pressed {
    Shortcut(String),
    Cancel,
    /// A modifier: the key it goes with is still to come.
    Waiting,
    Refused(&'static str),
}

/// The key at the physical place `code`, as the settings spell it. By place, so
/// Ctrl+Shift+1 is not Ctrl+Shift+! and holds on every layout.
fn key_at(code: &str) -> Option<String> {
    let only = |rest: &str, ok: fn(char) -> bool| {
        let mut chars = rest.chars();
        chars.next().filter(|c| ok(*c) && chars.next().is_none())
    };
    if let Some(c) = code
        .strip_prefix("Key")
        .and_then(|rest| only(rest, |c| c.is_ascii_uppercase()))
        .or_else(|| {
            code.strip_prefix("Digit")
                .and_then(|rest| only(rest, |c| c.is_ascii_digit()))
        })
    {
        return Some(c.to_string());
    }
    if let Some(c) = code
        .strip_prefix("Numpad")
        .and_then(|rest| only(rest, |c| c.is_ascii_digit()))
    {
        return Some(format!("Num{c}"));
    }
    if is_function_key(code) {
        return Some(code.to_owned());
    }
    let name = match code {
        "Slash" => "/",
        "Backslash" => "\\",
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Semicolon" => ";",
        "Quote" => "'",
        "Backquote" => "`",
        "Comma" => ",",
        "Period" => ".",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        "Space" | "Enter" | "Tab" | "Backspace" | "Delete" | "Insert" | "Home" | "End"
        | "PageUp" | "PageDown" | "Pause" | "PrintScreen" => code,
        _ => return None,
    };
    Some(name.to_owned())
}

fn is_function_key(code: &str) -> bool {
    code.strip_prefix('F')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
}

/// Whether the key can be a shortcut by itself: it types nothing.
fn stands_alone(key: &str) -> bool {
    is_function_key(key)
        || matches!(
            key,
            "Pause" | "PrintScreen" | "Insert" | "Delete" | "Home" | "End" | "PageUp" | "PageDown"
        )
}

/// The key's physical place, or what it types where the source gives no place: a
/// remote desktop, an on-screen keyboard.
fn code_of(event: &KeyEvent) -> SharedString {
    let key = event.key.as_str();
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        _ if !event.code.is_empty() => event.code.clone(),
        (Some(' '), None) => "Space".into(),
        (Some(c), None) if c.is_ascii_alphabetic() => format!("Key{}", c.to_ascii_uppercase()).into(),
        (Some(c), None) if c.is_ascii_digit() => format!("Digit{c}").into(),
        _ => event.key.clone(),
    }
}

fn pressed(event: &KeyEvent) -> Pressed {
    let code = code_of(event);
    let code = code.as_str();
    let held = event.modifiers;
    if code == "Escape" {
        return Pressed::Cancel;
    }
    if ["Control", "Shift", "Alt", "Meta"]
        .iter()
        .any(|modifier| code.starts_with(modifier))
    {
        return Pressed::Waiting;
    }
    let Some(key) = key_at(code) else {
        return Pressed::Refused("无法识别该物理按键，请改用其他组合键。");
    };
    let modifiers: Vec<&str> = [
        (held.ctrl, "Ctrl"),
        (held.alt, "Alt"),
        (held.shift, "Shift"),
        (held.cmd, "Meta"),
    ]
    .into_iter()
    .filter_map(|(held, name)| held.then_some(name))
    .collect();
    if modifiers.is_empty() && !stands_alone(&key) {
        return Pressed::Refused(
            "普通字符键需搭配 Ctrl / Alt / Shift / Meta 修饰键，或使用 F1–F12 功能键。",
        );
    }
    let mut shortcut = modifiers.join("+");
    if !shortcut.is_empty() {
        shortcut.push('+');
    }
    shortcut.push_str(&key);
    Pressed::Shortcut(shortcut)
}

/// A shortcut, recorded by pressing it.
#[component]
pub fn ShortcutField(props: ShortcutFieldProps, cx: Scope<ShortcutFieldEvent>) -> impl IntoElement {
    let recording = signal(false);
    let refused = signal(None::<&'static str>);
    let stop = move || {
        batch(|| {
            recording.set(false);
            refused.set(None);
        });
    };
    let take = move |event: &KeyEvent| {
        if event.repeat {
            return;
        }
        match pressed(event) {
            Pressed::Shortcut(shortcut) => {
                stop();
                if props.value.get_untracked().as_str() != shortcut {
                    cx.emit(ShortcutFieldEvent::Change(shortcut.into()));
                }
            }
            Pressed::Cancel => stop(),
            Pressed::Waiting => {}
            Pressed::Refused(why) => refused.set(Some(why)),
        }
    };
    // A press on a button leaves the keyboard focus where it was, and keys go to
    // the focus: recording has a view of its own that takes it.
    let recorder = move || {
        let target = element_ref();
        let placed = stored(false);
        view()
            .element_ref(&target)
            // The ref reaches the view only once it is there.
            .on_layout(move |_: &Bounds<Points>| {
                if !placed.replace(true) {
                    target.focus();
                }
            })
            .focusable(true)
            .label("正在录制快捷键，按 Esc 取消")
            .capture_keys(KeyCapture::All)
            .on_key_down(take)
            .on_blur(stop)
            .h(px(32.0))
            .min_w(px(150.0))
            .px(px(12.0))
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .border_1()
            .border_color(theme::CONTROL)
            .bg(theme::SURFACE)
            .child(face("按下新的组合键…", theme::INK_SECONDARY))
    };
    let resting = move || {
        nsh_base::button()
            .disabled(props.disabled)
            .accessibility_label(move || Some(props.label.get()))
            .on_press(move || recording.set(true))
            .h(px(32.0))
            .min_w(px(150.0))
            .px(px(12.0))
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .border_1()
            .border_color(theme::LINE_STRONG)
            .bg(theme::SURFACE)
            .hover(|s| s.bg(theme::SURFACE_SUBTLE))
            .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
            .disabled_style(|s| s.opacity(0.45))
            .child(face(
                move || {
                    let value = props.value.get();
                    if value.is_empty() {
                        "未设置".into()
                    } else {
                        value
                    }
                },
                theme::INK,
            ))
    };
    view()
        .items_end()
        .gap(px(4.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(when(recording, recorder).otherwise(resting))
                .child(when(
                    move || props.clearable && !props.value.get().is_empty(),
                    move || {
                        icon_button()
                            .icon(Icon::X)
                            .label("清除快捷键")
                            .disabled(props.disabled)
                            .on_press(move || {
                                stop();
                                cx.emit(ShortcutFieldEvent::Change(SharedString::default()));
                            })
                    },
                )),
        )
        .child(dynamic(move || {
            refused.get().map(|why| {
                text(why)
                    .max_w(px(300.0))
                    .text_size(px(11.5))
                    .text_color(theme::DANGER)
            })
        }))
}

fn face(shown: impl IntoReactive<SharedString>, ink: AdaptiveColor) -> Text {
    text(shown)
        .number_of_lines(1)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_by_their_place_and_unknown_ones_are_refused() {
        for (code, key) in [
            ("KeyK", Some("K")),
            ("Digit1", Some("1")),
            ("Numpad7", Some("Num7")),
            ("F12", Some("F12")),
            ("F13", None),
            ("Slash", Some("/")),
            ("ArrowUp", Some("Up")),
            ("Space", Some("Space")),
            ("KeyKK", None),
            ("", None),
        ] {
            assert_eq!(key_at(code).as_deref(), key, "{code}");
        }
    }

    #[test]
    fn only_keys_that_type_nothing_stand_alone() {
        assert!(stands_alone("F5") && stands_alone("Pause"));
        assert!(!stands_alone("K") && !stands_alone("Space") && !stands_alone("Enter"));
    }
}
