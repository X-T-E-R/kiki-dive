//! The keys the assistant presses and the text it types, as a pile of pills.

use std::time::Duration;

use divekit_contract::{FeedbackAnchor, KeystrokeAnimation};
use kiki_desktop_core::plugins::{KeyHint, KeyHints, PluginOverlay, follow_events, is_modifier_key, key_hint};
use nsh_core::prelude::*;

use super::from_top;
use crate::{store::Store, theme};

/// How long a pill takes to come in.
const ENTER_MS: f32 = 140.0;
/// A key whose release never arrives does not stay for ever.
const HELD_AT_MOST: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
enum Shown {
    Keys(Vec<String>),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
struct Pill {
    id: u64,
    shown: Shown,
    repeat: u32,
    held: bool,
    /// How long it stays, over the look's own.
    hold_ms: Option<u32>,
    /// Counts what happened to it: each time its stay starts over.
    turn: u32,
    leaving: bool,
}

/// The pills on screen, the newest last.
#[derive(Clone, Debug, Default, PartialEq)]
struct Pile {
    pills: Vec<Pill>,
    next: u64,
}

impl Pile {
    fn take(&mut self, hint: KeyHint, most: usize) {
        match hint {
            KeyHint::Released(key) => {
                for pill in &mut self.pills {
                    if let Shown::Keys(keys) = &pill.shown
                        && pill.held
                        && !pill.leaving
                        && keys.iter().any(|k| k.eq_ignore_ascii_case(&key))
                    {
                        pill.held = false;
                        pill.turn += 1;
                    }
                }
            }
            KeyHint::Keys {
                keys,
                repeat,
                held,
                hold_ms,
            } => {
                let shown = Shown::Keys(keys);
                let same = |p: &&mut Pill| p.held == held && !p.leaving && p.shown == shown;
                let same = if held {
                    // Others may have come since the key went down.
                    self.pills.iter_mut().rev().find(same)
                } else {
                    self.pills.last_mut().filter(same)
                };
                match same {
                    Some(pill) => {
                        pill.repeat = pill.repeat.saturating_add(repeat);
                        pill.hold_ms = hold_ms;
                        pill.turn += 1;
                    }
                    None => self.push(shown, repeat, held, hold_ms),
                }
            }
            KeyHint::Text(text) => self.push(Shown::Text(text), 1, false, None),
        }
        let over = self.pills.len().saturating_sub(most);
        self.pills.drain(..over);
    }

    fn push(&mut self, shown: Shown, repeat: u32, held: bool, hold_ms: Option<u32>) {
        self.pills.push(Pill {
            id: self.next,
            shown,
            repeat,
            held,
            hold_ms,
            turn: 0,
            leaving: false,
        });
        self.next += 1;
    }
}

/// The hints of `overlay`, from the running service, at `anchor` of their window.
pub fn key_hints(store: Store, overlay: Memo<Option<PluginOverlay>>, anchor: FeedbackAnchor) -> impl IntoElement {
    let pile = signal(Pile::default());
    let follows = computed(move || overlay.with(|o| o.as_ref().map(|o| (o.topics.clone(), o.draws.clone()))));
    // The built-in hints stay off only while these events are followed.
    effect(move || {
        let Some((topics, draws)) = follows.get() else { return };
        let mut events = follow_events(&store.app(), topics, draws);
        spawn(async move {
            while let Some(event) = events.recv().await {
                let hint = store
                    .snapshot
                    .with_untracked(|s| key_hint(&event, &s.config.ui.feedback));
                let most = overlay.with_untracked(|o| o.as_ref().map(|o| o.look.max_visible));
                if let (Some(hint), Some(most)) = (hint, most) {
                    pile.update(|p| p.take(hint, most as usize));
                }
            }
        });
    });
    // The last look stays while the plugin goes.
    let look = stored(None::<KeyHints>);
    let look = computed(move || {
        if let Some(now) = overlay.with(|o| o.as_ref().map(|o| o.look.clone())) {
            look.replace(Some(now));
        }
        look.with(|l| l.clone()).expect("an overlay opens with its look")
    });

    view()
        .flex_1()
        .p(px(12.0))
        .gap(px(8.0))
        .map(|v| {
            if from_top(anchor) {
                v.justify_start()
            } else {
                v.justify_end()
            }
        })
        .map(|v| match anchor {
            FeedbackAnchor::TopLeft | FeedbackAnchor::BottomLeft | FeedbackAnchor::Custom => v.items_start(),
            FeedbackAnchor::TopRight | FeedbackAnchor::BottomRight => v.items_end(),
            FeedbackAnchor::TopCenter | FeedbackAnchor::BottomCenter | FeedbackAnchor::FollowCursor => v.items_center(),
        })
        .child(each(
            move || pile.with(|p| p.pills.clone()),
            |pill| pill.id,
            move |pill, _| pill_view(pile, pill, look, store.still),
        ))
}

/// How far a pill starts from its place, and where it goes when it leaves: down
/// by points, and scaled.
fn travel(animation: KeystrokeAnimation) -> ((f32, f32), (f32, f32)) {
    match animation {
        KeystrokeAnimation::None | KeystrokeAnimation::Fade => ((0.0, 1.0), (0.0, 1.0)),
        KeystrokeAnimation::Float => ((10.0, 1.0), (-6.0, 1.0)),
        KeystrokeAnimation::Zoom => ((0.0, 0.88), (0.0, 0.94)),
        KeystrokeAnimation::Slide => ((18.0, 1.0), (0.0, 1.0)),
    }
}

/// `still` keeps a pill in its place: it only fades.
fn pill_view(pile: Signal<Pile>, pill: ReadSignal<Pill>, look: Memo<KeyHints>, still: Memo<bool>) -> impl IntoElement {
    let id = pill.with_untracked(|p| p.id);
    let (animation, unit) = look.with_untracked(|l| (l.animation, l.scale));
    let animation = match animation {
        KeystrokeAnimation::None => KeystrokeAnimation::None,
        _ if still.get_untracked() => KeystrokeAnimation::Fade,
        moving => moving,
    };
    let (from, _) = travel(animation);
    let at_once = animation == KeystrokeAnimation::None;
    let opacity = animated_value(if at_once { 1.0 } else { 0.0 });
    let down = animated_value(from.0 * unit);
    let scale = animated_value(from.1);
    if !at_once {
        opacity.timing(1.0, ENTER_MS, Easing::Linear);
        down.timing(0.0, ENTER_MS, Easing::EaseOut);
        scale.timing(1.0, ENTER_MS, Easing::EaseOut);
    }

    let stay = computed(move || pill.with(|p| (p.turn, p.held, p.hold_ms)));
    effect(move || {
        let (_, held, hold_ms) = stay.get();
        spawn(async move {
            let hold = if held {
                HELD_AT_MOST
            } else {
                let own = look.with_untracked(|l| l.hold_ms);
                Duration::from_millis(hold_ms.unwrap_or(own).into())
            };
            timer(hold).await;
            pile.update(|p| {
                if let Some(pill) = p.pills.iter_mut().find(|p| p.id == id) {
                    pill.leaving = true;
                }
            });
            let fade = look.with_untracked(|l| l.fade_ms) as f32;
            let (_, to) = travel(animation);
            down.timing(to.0 * unit, fade, Easing::EaseInOut);
            scale.timing(to.1, fade, Easing::EaseInOut);
            opacity.timing(0.0, fade, Easing::EaseInOut).await;
            pile.update(|p| p.pills.retain(|p| p.id != id));
        });
    });

    view()
        .max_w_full()
        .bind_opacity(&opacity)
        .bind_translate_y(&down)
        .bind_scale(&scale)
        .child(dynamic(move || {
            let look = look.get();
            pill.with(|p| face(p, &look))
        }))
}

/// A color the plugin names, else the app's own.
fn paint(named: Option<&String>, own: AdaptiveColor) -> AdaptiveColor {
    named.and_then(|name| name.parse::<Rgba>().ok()).map_or(own, Into::into)
}

fn face(pill: &Pill, look: &KeyHints) -> View {
    let u = |points: f32| px(points * look.scale);
    let ink = paint(look.text_color.as_ref(), theme::INK_SECONDARY);
    let words = |content: String| {
        text(content)
            .font_family(theme::TEXT)
            .number_of_lines(1)
            .text_size(u(12.0))
            .text_color(ink)
    };
    let cap = |key: &String| {
        let modifier = look.modifier_contrast && is_modifier_key(key);
        let (fill, label) = if modifier {
            (
                paint(look.modifier_color.as_ref(), theme::WASH_STRONG),
                paint(look.modifier_text_color.as_ref(), theme::INK_SECONDARY),
            )
        } else {
            (
                paint(look.key_color.as_ref(), theme::SURFACE_SUBTLE),
                paint(look.key_text_color.as_ref(), theme::INK),
            )
        };
        view()
            .items_center()
            .justify_center()
            .min_w(u(22.0))
            .px(u(7.0))
            .py(u(2.0))
            .rounded(u(6.0))
            .border_1()
            .border_color(paint(look.border_color.as_ref(), theme::LINE_STRONG))
            .bg(fill)
            .child(
                text(key.clone())
                    .number_of_lines(1)
                    .font_family(theme::MONO)
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(u(11.5))
                    .text_color(label),
            )
    };
    let mut row = view()
        .max_w_full()
        .flex_row()
        .items_center()
        .gap(u(6.0))
        .px(u(12.0))
        .py(u(7.0))
        .rounded_full()
        .border_1()
        .border_color(paint(look.border_color.as_ref(), theme::LINE_STRONG))
        .bg(paint(look.panel_color.as_ref(), theme::SURFACE))
        .shadow_md();
    if !look.caption.is_empty() {
        row = row.child(words(look.caption.clone()));
    }
    match &pill.shown {
        Shown::Keys(keys) => {
            for (at, key) in keys.iter().enumerate() {
                if at > 0 {
                    row = row.child(words("+".to_owned()));
                }
                row = row.child(cap(key));
            }
        }
        Shown::Text(typed) => row = row.child(words(typed.clone()).flex_shrink(1.0)),
    }
    if pill.repeat > 1 {
        row = row.child(words(format!("×{}", pill.repeat)));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(keys: &[&str], held: bool) -> KeyHint {
        KeyHint::Keys {
            keys: keys.iter().map(ToString::to_string).collect(),
            repeat: 1,
            held,
            hold_ms: None,
        }
    }

    fn on_screen(pile: &Pile) -> Vec<(String, u32, bool)> {
        let name = |shown: &Shown| match shown {
            Shown::Keys(keys) => keys.join("+"),
            Shown::Text(text) => text.clone(),
        };
        pile.pills.iter().map(|p| (name(&p.shown), p.repeat, p.held)).collect()
    }

    #[test]
    fn repeats_count_up_and_a_held_key_waits_for_its_release() {
        let mut pile = Pile::default();
        pile.take(keys(&["Ctrl", "S"], false), 3);
        pile.take(keys(&["Ctrl", "S"], false), 3);
        assert_eq!(on_screen(&pile), [("Ctrl+S".into(), 2, false)]);

        pile.take(keys(&["Down"], true), 3);
        pile.take(KeyHint::Text("你好".into()), 3);
        pile.take(keys(&["Down"], true), 3);
        assert_eq!(on_screen(&pile)[1], ("Down".into(), 2, true));
        pile.take(KeyHint::Released("DOWN".into()), 3);
        assert_eq!(on_screen(&pile)[1], ("Down".into(), 2, false));
    }

    #[test]
    fn the_oldest_goes_when_there_are_too_many_and_one_leaving_is_not_counted_up() {
        let mut pile = Pile::default();
        for key in ["A", "B", "C"] {
            pile.take(keys(&[key], false), 2);
        }
        assert_eq!(on_screen(&pile), [("B".into(), 1, false), ("C".into(), 1, false)]);
        pile.pills[1].leaving = true;
        pile.take(keys(&["C"], false), 2);
        assert_eq!(on_screen(&pile), [("C".into(), 1, false), ("C".into(), 1, false)]);
    }
}
