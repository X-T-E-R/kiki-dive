//! The task card: say what to do, see what is going on, take over.

use kiki_dive_runtime::config::CapsuleStyle;
use kiki_desktop_core::{
    assistant_power::AssistantEngineKind,
    capsule::{
        CapsuleStateEvent,
        layout::{
            CapsuleState, EXPANDED_VISIBLE_MAX_H, EXPANDED_VISIBLE_MIN_H, EXPANDED_VISIBLE_SIZE,
        },
    },
    commands,
};
use nsh_core::{Checked, keymap::When, prelude::*};

use super::{
    asking::question,
    composer::composer,
    controls::{hide_button, icon_button, microphone_button, paper, power_button, rule, tip},
    notices::notices,
    state::{Action, Capsule},
    status::{Power, engine_name},
};
use crate::{
    theme::frame,
    ui::{Icon, icon},
};

/// The card without its middle: the header, the toolbar, and the room around.
const AROUND: f64 = 96.0;
/// The middle never gets smaller, however small the screen.
const MIDDLE_MIN: f64 = 40.0;

/// The paper everything of this size is on. The window follows its height.
pub fn sheet(on: Capsule, name: &'static str) -> View {
    let natural = signal(None::<f64>);
    report_height(on, natural);
    let most = move || on.store.capsule.with(most_height);
    paper(on, 16.0)
        .role(AccessibilityRole::Group)
        .label(name)
        .w(px(EXPANDED_VISIBLE_SIZE.0 as f32))
        .flex_shrink_0()
        .min_h(move || px(EXPANDED_VISIBLE_MIN_H.min(most()) as f32))
        .max_h(move || px(most() as f32))
        .px(px(12.0))
        .py(px(10.0))
        .gap(px(8.0))
        .on_layout(move |bounds: &Bounds<Points>| {
            natural.set(Some(f64::from(bounds.size.height.0)));
        })
}

pub fn card(on: Capsule) -> impl IntoElement {
    let menu = signal(false);
    on_key_with(
        "escape",
        KeyOptions {
            when: When::Always,
            ..KeyOptions::default()
        },
        move |_| escape(on, menu),
    );
    let most = computed(move || on.store.capsule.with(most_height));
    sheet(on, "任务卡")
        .child(header(on))
        .child(when(move || on.asking.asks(), move || question(on)))
        .child(
            scroll()
                .flex_grow(1.0)
                .max_h(move || px((most.get() - AROUND).max(MIDDLE_MIN) as f32))
                .min_h(px(MIDDLE_MIN as f32))
                .child(
                    view()
                        .gap(px(6.0))
                        .child(composer(on))
                        .children(notices(on))
                        .child(when(menu, move || more(on, menu))),
                ),
        )
        .child(toolbar(on, menu))
}

/// Closes one thing at a time, the card last.
fn escape(on: Capsule, menu: Signal<bool>) {
    if on.composing.get_untracked() {
        return;
    }
    if menu.get_untracked() {
        menu.set(false);
    } else if !untracked(|| on.asking.asks()) {
        // What is typed stays. One press is enough: two in a row are the
        // emergency stop.
        on.fold();
    }
}

fn most_height(capsule: &CapsuleStateEvent) -> f64 {
    capsule
        .metrics
        .as_ref()
        .filter(|_| capsule.mode == CapsuleState::Expanded)
        .map(|m| m.max_visible_height_dip.floor())
        .filter(|most| *most > 0.0)
        .unwrap_or(EXPANDED_VISIBLE_MAX_H)
}

/// Tells the backend how high the content is, which sizes the window to it.
fn report_height(on: Capsule, natural: Signal<Option<f64>>) {
    let owner = Owner::current();
    let reporting = signal(false);
    // What was last answered: the height, and the layout it was for.
    let answered = stored(None::<(f64, Option<u64>)>);
    effect(move || {
        let Some(natural) = natural.get() else { return };
        let layout = on.store.capsule.with(|c| {
            let metrics = c.metrics.as_ref()?;
            (c.visible && c.mode == CapsuleState::Expanded).then_some((
                c.layout_revision,
                metrics.visible_height_dip,
                most_height(c),
            ))
        });
        let Some((revision, shown, most)) = layout else {
            return;
        };
        if reporting.get() {
            return;
        }
        let height = natural.ceil().clamp(EXPANDED_VISIBLE_MIN_H.min(most), most);
        if (height - shown).abs() < 0.5 {
            return;
        }
        // Taken before and still another height is shown: the screen has no
        // more room. Refused for this layout: the next one asks again.
        let settled = answered.with(|a| {
            a.is_some_and(|(asked, refused)| {
                asked == height && refused.is_none_or(|refused| refused == revision)
            })
        });
        if settled {
            return;
        }
        untracked(|| reporting.set(true));
        let call = on.store.call(move |app| async move {
            commands::report_capsule_height(&app, height, Some(revision)).await
        });
        owner.run(|| {
            spawn(async move {
                let refused = match call.await {
                    Ok(Some(_)) => None,
                    Ok(None) => Some(revision),
                    Err(error) => {
                        tracing::warn!("the card's height was not reported: {error}");
                        Some(revision)
                    }
                };
                answered.replace(Some((height, refused)));
                reporting.set(false);
            });
        });
    });
}

fn header(on: Capsule) -> impl IntoElement {
    let folds = move || {
        if on.compact.get() == CapsuleState::Orb {
            "点击收起为悬浮球"
        } else {
            "点击收起为悬浮条"
        }
    };
    let mark = nsh_base::button()
        .accessibility_label(move || Some(folds().into()))
        .size(px(32.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .hover(|s| s.bg(frame::SOFT))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
        .tooltip(tip(folds))
        .on_press(move || on.fold())
        .child(on.frame.mark(24.0));
    let starting_over = move || on.is_busy(Action::NewConversation);
    view()
        .h(px(32.0))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .window_drag(true)
        .child(mark)
        .child(
            text(move || on.status.with(|s| s.title.clone()))
                .flex_1()
                .min_w(px(0.0))
                .px(px(4.0))
                .number_of_lines(1)
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || {
                    on.status.with(|s| match s.power {
                        _ if s.estop => frame::STOP,
                        Power::On => frame::INK,
                        _ => frame::MUTED,
                    })
                })
                .tooltip(tip(move || on.details())),
        )
        .child(when(
            move || on.status.with(|s| s.power == Power::On),
            move || on.frame.meter(28.0, 14.0),
        ))
        .child(
            icon_button(
                32.0,
                Icon::Plus,
                "新会话",
                "新会话（保留旧会话记录，切换为全新对话）",
            )
            .disabled(move || {
                starting_over()
                    || on
                        .status
                        .with(|s| matches!(s.power, Power::Starting | Power::Stopping))
            })
            .busy(starting_over)
            .on_press(move || on.new_conversation()),
        )
        .child(power_button(on))
        .child(hide_button(on))
}

fn toolbar(on: Capsule, menu: Signal<bool>) -> impl IntoElement {
    let taken = computed(move || on.status.with(|s| s.takeover));
    let estop = computed(move || on.status.with(|s| s.estop));
    let on_now = move || on.status.with(|s| s.power == Power::On && !s.estop);
    let can_control = move || on.status.with(|s| s.power == Power::On || s.takeover || s.estop);
    let taking = move || on.is_busy(Action::Takeover);
    let takeover_name = move || {
        if estop.get() {
            "解除急停"
        } else if taken.get() {
            "交还控制"
        } else {
            "人工接管"
        }
    };
    view()
        .h(px(32.0))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(microphone_button(on, true))
        .child(
            icon_button(32.0, Icon::Hand, takeover_name, move || {
                if can_control() {
                    takeover_name()
                } else {
                    "助手未开启"
                }
            })
            .w(Length::Auto)
            .px(px(8.0))
            .flex_row()
            .gap(px(6.0))
            .bg(move || {
                if estop.get() || taken.get() {
                    frame::SOFT
                } else {
                    super::controls::BARE
                }
            })
            .text_color(move || {
                if estop.get() || taken.get() {
                    frame::HOT
                } else {
                    frame::INK
                }
            })
            .accessibility_state(move || AccessibilityState {
                pressed: Some(checked(taken.get() || estop.get())),
                ..AccessibilityState::default()
            })
            .disabled(move || !can_control() || taking())
            .busy(taking)
            .on_press(move || on.toggle_takeover())
            .child(
                text(move || {
                    if estop.get() {
                        "解除急停"
                    } else if taken.get() {
                        "交还控制"
                    } else {
                        "接管"
                    }
                })
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM),
            ),
        )
        .child(view().flex_1())
        .child(
            icon_button(32.0, Icon::Ellipsis, "更多操作", "更多操作")
                .expanded(move || Some(menu.get()))
                .bg(move || {
                    if menu.get() {
                        frame::SOFT
                    } else {
                        super::controls::BARE
                    }
                })
                .on_press(move || menu.update(|open| *open = !*open)),
        )
        .child(when(on_now, move || send_button(on)).otherwise(move || start_button(on)))
}

fn send_button(on: Capsule) -> impl IntoElement {
    let ready = computed(move || on.can_send());
    icon_button(32.0, Icon::ArrowUp, "发送指令", "发送指令（Enter）")
        .element_ref(&on.send_button)
        .disabled(move || !ready.get())
        .bg(move || if ready.get() { frame::INK } else { frame::SOFT })
        .text_color(move || {
            if ready.get() {
                frame::PAPER
            } else {
                frame::MUTED
            }
        })
        .hover(|s| s.opacity(0.85))
        .on_press(move || on.send())
}

/// Turns the assistant on and sends what is typed: two things, so a press of
/// its own.
fn start_button(on: Capsule) -> impl IntoElement {
    let ready = computed(move || on.can_send());
    let busy = move || on.is_busy(Action::StartAndSend);
    let name = move || {
        if on.status.with(|s| s.estop) {
            "恢复并发送"
        } else {
            "开启并发送"
        }
    };
    icon_button(32.0, Icon::ArrowUp, name, move || {
        if on.status.with(|s| s.estop) {
            "解除急停并开启会话发送草稿"
        } else {
            "开启助手并发送草稿"
        }
    })
    .element_ref(&on.send_button)
    .w(Length::Auto)
    .px(px(10.0))
    .flex_row()
    .gap(px(6.0))
    .disabled(move || !ready.get())
    .busy(busy)
    .bg(move || if ready.get() { frame::HOT } else { frame::SOFT })
    .text_color(move || {
        if ready.get() {
            frame::PAPER
        } else {
            frame::MUTED
        }
    })
    .hover(|s| s.opacity(0.85))
    .on_press(move || on.send())
    .child(
        text(name)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM),
    )
}

/// What is used less, in the card itself: nothing of it can fall outside the
/// window.
fn more(on: Capsule, menu: Signal<bool>) -> impl IntoElement {
    let muted = move || on.status.with(|s| s.muted);
    let connected = move || on.store.lifecycle.with(|l| l.connected);
    let moved = move || on.store.capsule.with(|c| c.position.is_some());
    let other = computed(move || match on.compact.get() {
        CapsuleState::Orb => CapsuleStyle::Bar,
        _ => CapsuleStyle::Orb,
    });
    view()
        .role(AccessibilityRole::Menu)
        .label("更多操作菜单")
        .gap(px(6.0))
        .child(rule())
        .child(
            text(move || on.details())
                .px(px(2.0))
                .text_size(px(11.0))
                .line_height(px(16.0))
                .text_color(frame::MUTED),
        )
        .child(engines(on))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .child(item(
                    move || {
                        if other.get() == CapsuleStyle::Orb {
                            Icon::CircleDot
                        } else {
                            Icon::PanelBottom
                        }
                    },
                    move || {
                        if other.get() == CapsuleStyle::Orb {
                            "切换为悬浮球"
                        } else {
                            "切换为悬浮条"
                        }
                    },
                    move || on.is_busy(Action::Mode),
                    move || on.fold_into(other.get_untracked()),
                ))
                .child(item(
                    move || {
                        if muted() {
                            Icon::VolumeX
                        } else {
                            Icon::Volume2
                        }
                    },
                    move || {
                        if muted() {
                            "取消播报静音"
                        } else {
                            "静音播报"
                        }
                    },
                    move || on.is_busy(Action::Mute),
                    move || on.toggle_mute(),
                ))
                .child(when(connected, move || {
                    item(
                        || Icon::Trash2,
                        || "清除屏幕标注",
                        move || on.is_busy(Action::ClearAnnotations),
                        move || on.clear_annotations(),
                    )
                }))
                .child(when(moved, move || {
                    item(
                        || Icon::RotateCcw,
                        || "复位位置",
                        move || on.is_busy(Action::Place),
                        move || on.reset_position(),
                    )
                }))
                .child(item(
                    || Icon::Settings,
                    || "打开设置",
                    move || on.is_busy(Action::Settings),
                    move || {
                        menu.set(false);
                        on.open_settings(None);
                    },
                )),
        )
}

fn item(
    glyph: impl Fn() -> Icon + 'static,
    name: impl Fn() -> &'static str + Copy + 'static,
    busy: impl Fn() -> bool + Copy + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    nsh_base::button()
        .role(Some(AccessibilityRole::Menuitem))
        .accessibility_label(move || Some(name().into()))
        .w(relative(0.5))
        .h(px(32.0))
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(8.0))
        .rounded(px(8.0))
        .text_color(frame::INK)
        .hover(|s| s.bg(frame::SOFT))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
        .disabled_style(|s| s.opacity(0.45))
        .disabled(busy)
        .busy(busy)
        .on_press(press)
        .child(icon(glyph, 14.0))
        .child(text(name).number_of_lines(1).text_size(px(12.0)))
}

const fn checked(on: bool) -> Checked {
    if on { Checked::True } else { Checked::False }
}

/// Which engine is used, now and next time.
fn engines(on: Capsule) -> impl IntoElement {
    let fixed = move || {
        on.is_busy(Action::Engine)
            || on.status.with(|s| {
                matches!(
                    s.power,
                    Power::Starting | Power::Stopping | Power::Unconfirmed
                )
            })
    };
    let choice = move |engine: AssistantEngineKind| {
        let chosen = move || on.engine.get() == engine;
        nsh_base::button()
            .role(Some(AccessibilityRole::Radio))
            .accessibility_label(Some(engine_name(engine).into()))
            .accessibility_state(move || AccessibilityState {
                checked: Some(checked(chosen())),
                ..AccessibilityState::default()
            })
            .flex_1()
            .h(px(26.0))
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .bg(move || {
                if chosen() {
                    frame::PAPER
                } else {
                    super::controls::BARE
                }
            })
            .text_color(move || if chosen() { frame::INK } else { frame::MUTED })
            .focus_visible(|s| s.outline(px(2.0)).outline_color(frame::INK))
            .disabled_style(|s| s.opacity(0.45))
            .disabled(fixed)
            .on_press(move || on.choose_engine(engine))
            .child(
                text(engine_name(engine))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM),
            )
    };
    view()
        .role(AccessibilityRole::Radiogroup)
        .label("引擎")
        .flex_row()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(8.0))
        .bg(frame::SOFT)
        .child(choice(AssistantEngineKind::Skydive))
        .child(choice(AssistantEngineKind::Chat))
}
