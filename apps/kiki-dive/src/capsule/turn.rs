//! The user's latest request and what became of it, as the backend tells it.

use kiki_desktop_core::commands::{
    StepStatus, TurnInput, TurnOutcome, TurnProgress, TurnStage, TurnStep,
};
use nsh_core::{LiveRegion, prelude::*};

use super::{
    controls::{strip, strip_text, tag, text_button},
    state::Capsule,
};
use crate::{
    theme::frame,
    ui::{Icon, icon},
};

/// The latest steps; the rest shows when asked for.
const SHOWN_STEPS: usize = 5;

/// What the small forms say of a turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Brief {
    pub trouble: Option<SharedString>,
    pub done: Option<&'static str>,
}

impl Brief {
    fn of(turn: &TurnProgress) -> Self {
        let failed = match &turn.outcome {
            Some(TurnOutcome::Failed { message }) => Some(message),
            _ => turn.inputs.iter().rev().find_map(|i| i.error.as_ref()),
        };
        Self {
            trouble: failed.map(|why| why.clone().into()),
            done: match turn.outcome {
                Some(TurnOutcome::Answered) => Some("已完成"),
                Some(TurnOutcome::Cancelled) => Some("已停止"),
                _ => None,
            },
        }
    }
}

impl Capsule {
    /// What the small forms say of the latest turn, until the user has read it
    /// on the card.
    pub fn unread(self) -> Option<Brief> {
        self.store.turn.with(|turn| {
            let turn = turn.as_ref()?;
            let read = self
                .read
                .with(|read| read.as_ref().is_some_and(|id| *id == turn.id));
            (!read).then(|| Brief::of(turn))
        })
    }

    /// Follows what `read` finds in the latest turn.
    fn turn<T: PartialEq + Clone + Default + 'static>(
        self,
        read: impl Fn(&TurnProgress) -> T + 'static,
    ) -> Memo<T> {
        let turn = self.store.turn;
        computed(move || turn.with(|turn| turn.as_ref().map(&read).unwrap_or_default()))
    }
}

/// Where the turn is, or how it ended.
fn standing(turn: &TurnProgress) -> &'static str {
    match (&turn.outcome, turn.stage) {
        (Some(TurnOutcome::Answered), _) => "已完成",
        (Some(TurnOutcome::Delivered), _) => "已送达",
        (Some(TurnOutcome::Failed { .. }), _) => "没有完成",
        (Some(TurnOutcome::Cancelled), _) => "已停止",
        // Whether there is something to allow, only the question says.
        (None, TurnStage::Acting | TurnStage::AwaitingUser) => "操作中",
        (None, TurnStage::Replying) => "回答中",
        (None, TurnStage::Paused) => "你已接管",
        (None, TurnStage::Thinking | TurnStage::Ended) => "思考中",
    }
}

pub fn turn(on: Capsule) -> impl IntoElement {
    let warnings = on.turn(|turn| turn.warnings.clone());
    when(
        move || on.store.turn.with(Option::is_some),
        move || {
            view()
                .role(AccessibilityRole::Group)
                .label("这次请求")
                .gap(px(6.0))
                .child(each(
                    on.turn(|turn| turn.inputs.clone()),
                    |input: &TurnInput| input.id.clone(),
                    |input, _| said(input),
                ))
                .child(steps(on))
                .child(answer(on))
                .child(each(
                    warnings,
                    |warning: &String| warning.clone(),
                    |warning, _| remark(move || warning.get().into()),
                ))
        },
    )
}

/// Something beside what was asked: no failure, but worth knowing.
pub fn remark(message: impl Fn() -> SharedString + 'static) -> impl IntoElement {
    strip(frame::MUTED)
        .items_start()
        .accessibility_live_region(|| LiveRegion::Polite)
        .child(view().pt(px(1.0)).child(icon(Icon::Info, 14.0)))
        .child(strip_text(message))
}

/// What the user asked, and why the assistant did not take it if so.
fn said(input: ReadSignal<TurnInput>) -> impl IntoElement {
    let refused = computed(move || input.with(|i| i.error.clone().map(SharedString::from)));
    view()
        .px(px(2.0))
        .child(
            view()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .child(tag(
                    move || {
                        if input.with(|i| i.spoken) {
                            "你说"
                        } else {
                            "你"
                        }
                    },
                    || false,
                ))
                .child(
                    strip_text(move || input.with(|i| SharedString::from(i.text.clone())))
                        .number_of_lines(4)
                        .line_height(px(19.0))
                        .text_color(frame::INK),
                ),
        )
        .child(when(
            move || refused.with(Option::is_some),
            move || {
                strip_text(move || refused.get().unwrap_or_default())
                    .line_height(px(18.0))
                    .text_color(frame::STOP)
                    .accessibility_live_region(|| LiveRegion::Assertive)
            },
        ))
}

fn steps(on: Capsule) -> impl IntoElement {
    let whole = signal(false);
    let all = on.turn(|turn| turn.steps.clone());
    let count = computed(move || all.with(Vec::len));
    let shown = computed(move || {
        all.with(|steps| {
            let from = if whole.get() {
                0
            } else {
                steps.len().saturating_sub(SHOWN_STEPS)
            };
            steps[from..].to_vec()
        })
    });
    when(
        move || count.get() > 0,
        move || {
            view()
                .role(AccessibilityRole::List)
                .label("操作步骤")
                .gap(px(2.0))
                .px(px(2.0))
                .child(when(
                    move || count.get() > SHOWN_STEPS,
                    move || {
                        text_button(move || {
                            if whole.get() {
                                SharedString::from("只看最近几步")
                            } else {
                                format!("查看全部 {} 步", count.get()).into()
                            }
                        })
                        .self_start()
                        .on_press(move || whole.update(|whole| *whole = !*whole))
                    },
                ))
                .child(each(
                    shown,
                    |step: &TurnStep| step.id.clone(),
                    |step, _| done(step),
                ))
        },
    )
}

fn done(step: ReadSignal<TurnStep>) -> impl IntoElement {
    let status = computed(move || step.with(|s| s.status));
    let failed = computed(move || step.with(|s| s.error.clone().map(SharedString::from)));
    view()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .text_color(move || match status.get() {
            StepStatus::Running => frame::HOT,
            StepStatus::Failed => frame::STOP,
            StepStatus::Succeeded | StepStatus::Cancelled => frame::MUTED,
        })
        .child(view().pt(px(3.0)).child(icon(
            move || match status.get() {
                StepStatus::Running => Icon::CircleDot,
                StepStatus::Succeeded => Icon::Check,
                StepStatus::Failed => Icon::X,
                StepStatus::Cancelled => Icon::Minus,
            },
            12.0,
        )))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .child(
                    strip_text(move || step.with(told))
                        .line_height(px(18.0))
                        .text_color(move || {
                            if status.get() == StepStatus::Running {
                                frame::INK
                            } else {
                                frame::MUTED
                            }
                        }),
                )
                .child(when(
                    move || failed.with(Option::is_some),
                    move || {
                        strip_text(move || failed.get().unwrap_or_default())
                            .line_height(px(18.0))
                            .text_color(move || match status.get() {
                                StepStatus::Failed => frame::STOP,
                                _ => frame::MUTED,
                            })
                    },
                )),
        )
}

fn told(step: &TurnStep) -> SharedString {
    let label = &step.label;
    match (step.count, step.status) {
        (0 | 1, StepStatus::Cancelled) if step.error.is_none() => {
            format!("{label}（已停止）").into()
        }
        (0 | 1, _) => label.clone().into(),
        (count, _) => format!("{label} ×{count}").into(),
    }
}

/// How the turn stands, and the answer as far as it has come.
fn answer(on: Capsule) -> impl IntoElement {
    let standing = on.turn(standing);
    let failure = on.turn(|turn| match &turn.outcome {
        Some(TurnOutcome::Failed { message }) => Some(SharedString::from(message.clone())),
        _ => None,
    });
    let reply = on.turn(|turn| SharedString::from(turn.reply.trim().to_owned()));
    let id = on.turn(|turn| Some(turn.id.clone()));
    let settings = computed(move || {
        failure.with(Option::is_some)
            && on
                .misconfigured
                .with(|turn| turn.is_some() && id.with(|id| id == turn))
    });
    let paragraph = |words: Memo<SharedString>| {
        when(
            move || words.with(|w| !w.is_empty()),
            move || strip_text(words).line_height(px(19.0)),
        )
    };
    let why = computed(move || failure.get().unwrap_or_default());
    strip(frame::INK)
        .items_start()
        .accessibility_live_region(|| LiveRegion::Polite)
        .child(tag(
            move || standing.get(),
            move || failure.with(Option::is_some),
        ))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(4.0))
                .child(paragraph(why))
                .child(paragraph(reply)),
        )
        .child(when(settings, move || {
            text_button("去设置").on_press(move || on.open_settings(None))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(change: serde_json::Value) -> TurnProgress {
        let mut turn = serde_json::json!({
            "id": "one", "sessionEpoch": 1, "engine": "chat", "inputs": [], "stage": "thinking",
            "steps": [], "reply": "", "outcome": null, "warnings": [],
            "startedAtMs": 1, "endedAtMs": null,
        });
        for (key, value) in change.as_object().unwrap() {
            turn[key] = value.clone();
        }
        serde_json::from_value(turn).unwrap()
    }

    fn brief(change: serde_json::Value) -> (Option<String>, Option<&'static str>) {
        let brief = Brief::of(&turn(change));
        (brief.trouble.map(|t| t.to_string()), brief.done)
    }

    #[test]
    fn a_stopped_turn_is_neither_done_nor_failed() {
        let stopped = serde_json::json!({ "outcome": { "kind": "cancelled" } });
        assert_eq!(brief(stopped.clone()), (None, Some("已停止")));
        assert_eq!(standing(&turn(stopped)), "已停止");
    }

    #[test]
    fn a_warning_does_not_make_an_answer_a_failure() {
        let answered = serde_json::json!({
            "outcome": { "kind": "answered" }, "warnings": ["记忆没有写入"],
        });
        assert_eq!(brief(answered), (None, Some("已完成")));
    }

    #[test]
    fn what_was_not_taken_is_told_while_the_turn_goes_on() {
        let refused = serde_json::json!({ "inputs": [
            { "id": "one", "text": "整理邮件", "spoken": false, "error": null },
            { "id": "two", "text": "先别删", "spoken": true, "error": "会话已中断" },
        ] });
        assert_eq!(brief(refused), (Some("会话已中断".to_owned()), None));
    }
}
