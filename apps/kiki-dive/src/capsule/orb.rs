//! The ball: the mark alone. Under the pointer it splits into opening the card
//! and the power button.

use nsh_core::{platform::InputModality, prelude::*};

use super::{
    controls::{BARE, paper, tip},
    state::{Action, Capsule},
    status::{Power, PowerAction},
};
use crate::{
    theme::frame,
    ui::{Icon, icon},
};

const SIDE: f32 = 52.0;
/// The pointer has to move this far over the open halves before the power
/// half takes a press: the first press is one aimed at the ball.
const ARMS_AFTER: f32 = 2.0;

pub fn orb(on: Capsule) -> impl IntoElement {
    let over = signal(false);
    let focused = signal(false);
    let entered = stored(None::<Point<Points>>);
    let armed = stored(false);
    let halves = computed(move || {
        over.get() || (focused.get() && input_modality() == Some(InputModality::Keyboard))
    });
    let surface = element_ref();
    surface.on_focus_in(move || focused.set(true));
    surface.on_focus_out(move || focused.set(false));

    let action = computed(move || on.status.with(|s| s.power_action()));
    let failed = move || {
        on.problem.with(|p| p.is_some())
            || on.status.with(|s| s.estop || s.error.is_some())
            || on.unread().is_some_and(|turn| turn.trouble.is_some())
    };
    let dot = move || match () {
        () if failed() => frame::STOP,
        () if on
            .status
            .with(|s| matches!(s.power, Power::Off | Power::Unconfirmed)) =>
        {
            frame::MUTED
        }
        () => frame::HOT,
    };
    paper(on, 14.0)
        .element_ref(&surface)
        .size(px(SIDE))
        .items_center()
        .justify_center()
        .role(AccessibilityRole::Button)
        .label(move || {
            on.status.with(|s| {
                SharedString::from(format!("悬浮球（{}），点击展开任务卡，拖动移位", s.short))
            })
        })
        .tooltip(tip(move || on.hint()))
        .cursor_pointer()
        .window_drag(true)
        .on_press(move || on.expand())
        .on_context_menu(move |_: &ContextMenuEvent| on.reset_position())
        .on_mouse_enter(move |e: &MouseEvent| {
            entered.replace(Some(e.page_position));
            armed.replace(false);
            over.set(true);
        })
        .on_mouse_move(move |e: &MouseEvent| {
            let Some(from) = entered.get() else { return };
            let (dx, dy) = (e.page_position.x - from.x, e.page_position.y - from.y);
            if dx.0.hypot(dy.0) >= ARMS_AFTER {
                armed.replace(true);
            }
        })
        .on_mouse_leave(move |_: &MouseEvent| {
            entered.replace(None);
            armed.replace(false);
            over.set(false);
        })
        .child(
            view()
                .pointer_events(PointerEvents::None)
                .opacity(move || if halves.get() { 0.18_f32 } else { 1.0 })
                .child(on.frame.mark(34.0)),
        )
        .child(
            view()
                .absolute()
                .right(px(5.0))
                .bottom(px(5.0))
                .size(px(6.0))
                .rounded_full()
                .border_1()
                .border_color(dot)
                .bg(move || {
                    if on.status.with(|s| s.power == Power::Unconfirmed) {
                        BARE
                    } else {
                        dot()
                    }
                }),
        )
        .child(when(halves, move || {
            view()
                .absolute()
                .inset_0()
                .flex_row()
                .pointer_events(PointerEvents::BoxNone)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .pointer_events(PointerEvents::None)
                        .text_color(frame::INK)
                        .child(icon(Icon::Maximize2, 14.0)),
                )
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .border_l_1()
                        .border_color(frame::LINE)
                        .text_color(move || {
                            if matches!(action.get(), PowerAction::Start | PowerAction::Recover) {
                                frame::HOT
                            } else {
                                frame::INK
                            }
                        })
                        .role(AccessibilityRole::Button)
                        .label(move || action.get().label())
                        .accessibility_state(move || AccessibilityState {
                            busy: on.is_busy(Action::Power(action.get())),
                            ..AccessibilityState::default()
                        })
                        .cursor_pointer()
                        .window_drag(true)
                        .on_press(move |e: &PressEvent| {
                            // No clicks: pressed by a key or a screen reader.
                            if e.clicks == 0 || armed.get() {
                                on.power();
                            } else {
                                on.expand();
                            }
                        })
                        .child(icon(move || action.get().icon(), 14.0)),
                )
        }))
}
