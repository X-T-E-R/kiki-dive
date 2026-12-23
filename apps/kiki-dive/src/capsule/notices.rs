//! What the card says between the input and the toolbar: what stands in the
//! way, what is going on, and what came of it.

use kiki_desktop_core::{
    assistant_power::{AssistantEngineKind, AssistantPhase},
    commands::{self, DaemonLifecycleState},
};
use nsh_core::{LiveRegion, prelude::*};

use super::{
    controls::{rule, strip, strip_text, tag, text_button},
    conversation::{Kind, Message},
    state::{Action, Capsule},
    status::{Power, PowerAction},
    turn::{remark, turn},
};
use crate::{
    theme::frame,
    ui::{Icon, icon},
};

/// Messages the card shows, the newest first.
const SHOWN_MESSAGES: usize = 20;

pub fn notices(on: Capsule) -> Vec<AnyElement> {
    let mut notices = vec![
        deaf(on).into_element(),
        recovery(on).into_element(),
        unconfirmed(on).into_element(),
    ];
    notices.extend(trouble(on));
    notices.extend([
        service(on).into_element(),
        missing(on).into_element(),
        differences(on),
        speaking(on).into_element(),
        turn(on).into_element(),
        messages(on).into_element(),
    ]);
    notices
}

/// No shortcut works, not even the emergency stop.
fn deaf(on: Capsule) -> impl IntoElement {
    let why = computed(move || on.deaf());
    when(
        move || why.with(Option::is_some),
        move || {
            strip(frame::STOP)
                .border_color(frame::STOP)
                .items_start()
                .accessibility_live_region(|| LiveRegion::Assertive)
                .child(view().pt(px(1.0)).child(icon(Icon::OctagonX, 15.0)))
                .child(
                    strip_text(move || why.get().unwrap_or_default())
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(when(
                    move || on.needs_leave(),
                    move || {
                        text_button("打开系统设置")
                            .disabled(move || on.is_busy(Action::Allow))
                            .on_press(move || on.ask_leave())
                    },
                ))
        },
    )
}

/// What works differently in this session than the settings say.
fn differences(on: Capsule) -> AnyElement {
    each(
        move || on.notices(),
        |notice: &SharedString| notice.clone(),
        |notice, _| remark(move || notice.get()),
    )
}

fn recovery(on: Capsule) -> impl IntoElement {
    when(
        move || on.status.with(|s| s.power_action() == PowerAction::Recover),
        move || {
            let busy = move || on.is_busy(Action::Recover);
            strip(frame::INK)
                .border_color(frame::STOP)
                .accessibility_live_region(|| LiveRegion::Assertive)
                .child(strip_text(move || {
                    on.status.with(|s| s.error.clone()).unwrap_or_default()
                }))
                .child(
                    text_button("恢复")
                        .bg(frame::HOT)
                        .border_color(frame::HOT)
                        .text_color(frame::PAPER)
                        .disabled(busy)
                        .busy(busy)
                        .on_press(move || on.recover()),
                )
        },
    )
}

fn unconfirmed(on: Capsule) -> impl IntoElement {
    when(
        move || on.status.with(|s| s.power == Power::Unconfirmed),
        move || {
            let busy = move || on.is_busy(Action::Power(PowerAction::Verify));
            strip(frame::INK)
                .border_color(move || {
                    if on.status.with(|s| s.estop) {
                        frame::STOP
                    } else {
                        frame::BORDER
                    }
                })
                .accessibility_live_region(|| LiveRegion::Polite)
                .child(strip_text(move || {
                    on.status
                        .with(|s| s.error.clone())
                        .unwrap_or_else(|| "还不能确认助手现在的状态".into())
                }))
                .child(
                    text_button("核实状态")
                        .disabled(busy)
                        .busy(busy)
                        .on_press(move || on.power()),
                )
        },
    )
}

/// What failed: the assistant itself, and the last thing asked.
fn trouble(on: Capsule) -> [AnyElement; 4] {
    // With a button of its own above, it is told there.
    let error = computed(move || {
        on.status.with(|s| {
            let above = matches!(s.power_action(), PowerAction::Recover | PowerAction::Verify);
            s.error.clone().filter(|_| !above)
        })
    });
    let problem = computed(move || {
        let problem = on.problem.get()?;
        (error.get().as_ref() != Some(&problem.text)).then_some(problem)
    });
    let engine_error = computed(move || {
        let error = on.engine_error()?;
        Some(SharedString::from(format!("默认引擎没有保存：{error}")))
    });
    [
        failure(
            move || error.get().unwrap_or_default(),
            move || {
                on.status.with(|s| s.power == Power::Off && !s.estop)
                    && on.missing.with(Option::is_none)
            },
            "去设置",
            move || on.open_settings(None),
        ),
        failure(
            move || problem.with(|p| p.as_ref().map(|p| p.text.clone()).unwrap_or_default()),
            move || problem.with(|p| p.as_ref().is_some_and(|p| p.settings)),
            "去设置",
            move || on.open_settings(None),
        ),
        failure(
            move || engine_error.get().unwrap_or_default(),
            || false,
            "",
            || {},
        ),
        failure(
            move || on.messages_error.get().unwrap_or_default(),
            || true,
            "重试",
            move || on.read_messages(),
        ),
    ]
}

/// One failure, while `message` is not empty, and what helps if `helps`.
fn failure(
    message: impl Fn() -> SharedString + 'static,
    helps: impl Fn() -> bool + 'static,
    name: &'static str,
    help: impl Fn() + Copy + 'static,
) -> AnyElement {
    let message = computed(message);
    let helps = computed(helps);
    when(
        move || message.with(|m| !m.is_empty()),
        move || {
            strip(frame::STOP)
                .accessibility_live_region(|| LiveRegion::Assertive)
                .child(strip_text(move || message.get()))
                .child(when(helps, move || text_button(name).on_press(help)))
        },
    )
    .into_element()
}

/// The local service is down when it should not be.
fn service(on: Capsule) -> impl IntoElement {
    let lifecycle = on.store.lifecycle;
    let down = computed(move || {
        let on_now = on.status.with(|s| s.power == Power::On);
        lifecycle.with(|l| match l.state {
            DaemonLifecycleState::Error => Some(l.detail.clone()),
            DaemonLifecycleState::Terminated if on_now => Some(l.detail.clone()),
            _ => None,
        })
    });
    when(
        move || down.with(Option::is_some) && on.status.with(|s| s.error.is_none()),
        move || {
            let busy = move || on.is_busy(Action::Reconnect);
            strip(frame::STOP)
                .accessibility_live_region(|| LiveRegion::Assertive)
                .child(strip_text(move || {
                    let detail = down.get().flatten().filter(|d| !d.trim().is_empty());
                    match detail {
                        Some(detail) => SharedString::from(format!("本机控制服务异常：{detail}")),
                        None => "本机控制服务连接异常".into(),
                    }
                }))
                .child(
                    text_button("重试连接")
                        .disabled(busy)
                        .busy(busy)
                        .on_press(move || on.reconnect()),
                )
        },
    )
}

/// What the engine needs before it can start.
fn missing(on: Capsule) -> impl IntoElement {
    when(
        move || {
            on.missing.with(Option::is_some)
                && on.status.with(|s| s.power == Power::Off && !s.estop)
        },
        move || {
            strip(frame::INK)
                .child(strip_text(move || {
                    let engine = match on.engine.get() {
                        AssistantEngineKind::Skydive => "SkyDive ",
                        AssistantEngineKind::Chat => "通用对话",
                    };
                    let text = on.missing.get().map_or("", |m| m.text);
                    SharedString::from(format!("{engine}{text}"))
                }))
                .child(text_button("去设置").on_press(move || {
                    let field = on.missing.get_untracked().map(|m| m.field);
                    on.open_settings(field);
                }))
        },
    )
}

fn speaking(on: Capsule) -> impl IntoElement {
    let speaks = move || {
        on.status
            .with(|s| s.power == Power::On && s.phase == AssistantPhase::Speaking)
    };
    when(speaks, move || {
        let busy = move || on.is_busy(Action::StopReading);
        strip(frame::MUTED).child(strip_text("正在播报")).child(
            text_button("停止朗读")
                .disabled(busy)
                .busy(busy)
                .on_press(move || on.stop_reading()),
        )
    })
}

/// What the assistant said, the newest first.
fn messages(on: Capsule) -> impl IntoElement {
    let shown = computed(move || {
        let answer = on.store.turn.with(|turn| {
            let turn = turn.as_ref();
            turn.map(|turn| turn.reply.trim().to_owned())
                .unwrap_or_default()
        });
        on.messages.with(|all| {
            // The turn tells its answer itself: the newest one that reads like it.
            let told = all
                .iter()
                .rposition(|m| m.kind == Kind::Reply && m.text.as_str() == answer);
            all.iter()
                .enumerate()
                .rev()
                .filter(|(at, _)| Some(*at) != told)
                .take(SHOWN_MESSAGES)
                .map(|(_, m)| m.clone())
                .collect::<Vec<_>>()
        })
    });
    when(
        move || shown.with(|m| !m.is_empty()),
        move || {
            view()
                .role(AccessibilityRole::Group)
                .label("消息回复")
                .gap(px(6.0))
                .child(rule())
                .child(each(
                    shown,
                    |m: &Message| (m.session.clone(), m.id),
                    move |message, _| {
                        if message.with_untracked(|m| m.kind == Kind::Attachment) {
                            attachment(on, message).into_element()
                        } else {
                            line(message).into_element()
                        }
                    },
                ))
        },
    )
}

fn line(message: ReadSignal<Message>) -> impl IntoElement {
    let kind = computed(move || message.with(|m| m.kind));
    view()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(2.0))
        .child(tag(
            move || match kind.get() {
                Kind::Alert => "告警",
                Kind::Progress => "进度",
                Kind::Reply => "回复",
                Kind::Attachment | Kind::Hint => "提示",
            },
            move || kind.get() == Kind::Alert,
        ))
        .child(
            strip_text(move || message.with(|m| m.text.clone()))
                .line_height(px(19.0))
                .text_color(frame::INK),
        )
}

/// A long answer: its title, and all of it when asked for.
fn attachment(on: Capsule, message: ReadSignal<Message>) -> impl IntoElement {
    let content = signal(None::<SharedString>);
    let open = signal(false);
    let reading = signal(false);
    let error = signal(None::<SharedString>);
    let read = move || {
        if content.with_untracked(Option::is_some) {
            open.update(|open| *open = !*open);
            return;
        }
        reading.set(true);
        error.set(None);
        let (session, id) = message.with_untracked(|m| (m.session.clone(), m.id));
        let call = on.store.call(move |app| async move {
            commands::read_delivery_artifact(&app, session, id).await
        });
        spawn(async move {
            let result = call.await;
            batch(|| {
                reading.set(false);
                match result {
                    Ok(record) => {
                        content.set(Some(record.content.into()));
                        open.set(true);
                    }
                    Err(why) => error.set(Some(why.into())),
                }
            });
        });
    };
    view()
        .gap(px(4.0))
        .px(px(2.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(tag("附件", || false))
                .child(
                    strip_text(move || message.with(|m| m.text.clone()))
                        .line_height(px(19.0))
                        .text_color(frame::INK),
                )
                .child(
                    text_button(move || if open.get() { "收起" } else { "查看全文" })
                        .disabled(reading)
                        .busy(reading)
                        .expanded(move || Some(open.get()))
                        .on_press(read),
                ),
        )
        .child(when(
            move || error.with(Option::is_some),
            move || {
                strip_text(move || error.get().unwrap_or_default())
                    .text_color(frame::STOP)
                    .accessibility_live_region(|| LiveRegion::Assertive)
            },
        ))
        .child(when(open, move || {
            view()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .bg(frame::FIELD)
                .child(
                    strip_text(move || content.get().unwrap_or_default())
                        .line_height(px(19.0))
                        .text_color(frame::INK),
                )
        }))
}
