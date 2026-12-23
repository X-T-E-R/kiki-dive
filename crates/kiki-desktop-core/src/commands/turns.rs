//! What the assistant is doing for the user's latest request, from the moment
//! it is sent until it is answered, fails or is stopped.

use cua_contract::{
    DragPhase, MouseButton, OverlaySessionState, PointerButtonPhase, RuntimeEvent, RuntimeEventPayload,
};
use rust_cua::{
    brain_run::{ChatToolOutcome, ChatTurnEvent},
    redact::redact_text,
};
use serde::{Deserialize, Serialize};

use super::{CapsuleTaskOutcome, CapsuleTaskReceipt, DesktopAppState, now_ms};
use crate::{
    assistant_power::{AssistantEngineKind, AssistantPowerState},
    host::{DesktopApp, DesktopEvent},
    session_trace::{ToolCallStatus, settle_tool_status, summarize_tool_call_zh, summarize_tool_output},
};

/// The service tells of every input this tool makes, in plain words and without what
/// goes into a password field, so the tool itself is only listed when it fails.
const DESKTOP_INPUT_TOOL: &str = "desktop_act";

/// Older steps of a long turn are let go.
const MAX_STEPS: usize = 200;

/// The user's latest request and what became of it. Every event carries all of
/// it, so the UI only ever draws the last one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnProgress {
    /// The submission that started the turn.
    pub id: String,
    pub session_epoch: u64,
    pub engine: AssistantEngineKind,
    /// The request, then what the user added while it was being worked on.
    pub inputs: Vec<TurnInput>,
    pub stage: TurnStage,
    /// What the assistant really did, oldest first.
    pub steps: Vec<TurnStep>,
    /// The answer as far as it has arrived.
    pub reply: String,
    /// `None` while the turn runs.
    pub outcome: Option<TurnOutcome>,
    /// What did not work beside the answer. The turn itself counts as `outcome` says.
    pub warnings: Vec<String>,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    /// How many unnamed actions there were, for their ids.
    #[serde(skip)]
    actions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnInput {
    pub id: String,
    pub text: String,
    pub spoken: bool,
    /// Why the assistant did not take this one.
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStage {
    Thinking,
    Acting,
    Replying,
    /// A step needs the user's permission.
    AwaitingUser,
    /// The user has taken over the mouse and keyboard.
    Paused,
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStep {
    /// Of the tool call, or made up for an action nobody named.
    pub id: String,
    pub label: String,
    /// How often in a row.
    pub count: u32,
    pub status: StepStatus,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum TurnOutcome {
    Answered,
    /// SkyDive took it into its live conversation and answers there.
    Delivered,
    Failed {
        message: String,
    },
    Cancelled,
}

/// One thing that happened in a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEvent {
    Thinking,
    Text {
        delta: String,
        /// What was said before is not the answer.
        begins: bool,
    },
    ToolStarted {
        id: String,
        label: String,
    },
    ToolFinished {
        id: String,
        status: StepStatus,
        error: Option<String>,
    },
    /// An input the service performed. `ongoing` ones last until the next.
    Action {
        label: String,
        ongoing: bool,
    },
    /// The last ongoing action is over.
    ActionOver,
    /// It did not come to its end.
    ActionCut,
    AwaitingUser,
    Paused,
}

impl TurnProgress {
    fn new(id: String, session_epoch: u64, engine: AssistantEngineKind, inputs: Vec<TurnInput>) -> Self {
        Self {
            id,
            session_epoch,
            engine,
            inputs,
            stage: TurnStage::Thinking,
            steps: Vec::new(),
            reply: String::new(),
            outcome: None,
            warnings: Vec::new(),
            started_at_ms: now_ms(),
            ended_at_ms: None,
            actions: 0,
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.outcome.is_none()
    }

    #[must_use]
    pub fn has_input(&self, id: &str) -> bool {
        self.inputs.iter().any(|input| input.id == id)
    }

    /// Records `event`. Returns whether anything changed.
    fn apply(&mut self, event: TurnEvent) -> bool {
        match event {
            TurnEvent::Thinking => self.stage = TurnStage::Thinking,
            TurnEvent::Text { delta, begins } => {
                if begins {
                    self.reply.clear();
                }
                self.reply.push_str(&delta);
                self.stage = TurnStage::Replying;
            }
            TurnEvent::ToolStarted { id, label } => {
                self.push_step(id, label, StepStatus::Running);
                self.stage = TurnStage::Acting;
            }
            TurnEvent::ToolFinished { id, status, error } => {
                let Some(step) = self.steps.iter_mut().rev().find(|step| step.id == id) else {
                    return false;
                };
                step.status = status;
                step.error = error;
                self.stage = TurnStage::Thinking;
            }
            TurnEvent::Action { label, ongoing } => {
                // A named tool call already says what these inputs are for.
                if self
                    .steps
                    .iter()
                    .any(|step| step.status == StepStatus::Running && !step.is_action())
                {
                    return false;
                }
                self.settle_running(StepStatus::Succeeded, None);
                self.stage = TurnStage::Acting;
                let status = if ongoing {
                    StepStatus::Running
                } else {
                    StepStatus::Succeeded
                };
                match self.steps.last_mut() {
                    Some(last) if last.is_action() && last.label == label => {
                        last.count += 1;
                        last.status = status;
                    }
                    _ => {
                        self.actions += 1;
                        self.push_step(format!("{ACTION_ID}{}", self.actions), label, status);
                    }
                }
            }
            TurnEvent::ActionOver | TurnEvent::ActionCut => {
                let Some(step) = self
                    .steps
                    .last_mut()
                    .filter(|step| step.is_action() && step.status == StepStatus::Running)
                else {
                    return false;
                };
                step.status = if event == TurnEvent::ActionCut {
                    StepStatus::Cancelled
                } else {
                    StepStatus::Succeeded
                };
            }
            TurnEvent::AwaitingUser => self.stage = TurnStage::AwaitingUser,
            TurnEvent::Paused => self.stage = TurnStage::Paused,
        }
        if !self.is_running() {
            // SkyDive goes on acting after it took the request.
            self.stage = TurnStage::Ended;
        }
        true
    }

    fn refuse_input(&mut self, id: &str, error: String) -> bool {
        let Some(input) = self.inputs.iter_mut().find(|input| input.id == id) else {
            return false;
        };
        input.error = Some(error);
        true
    }

    /// Returns whether any of `warnings` is new.
    fn warn(&mut self, warnings: &[String]) -> bool {
        let known = self.warnings.len();
        for warning in warnings {
            if !self.warnings.contains(warning) {
                self.warnings.push(warning.clone());
            }
        }
        self.warnings.len() > known
    }

    fn push_step(&mut self, id: String, label: String, status: StepStatus) {
        if self.steps.len() == MAX_STEPS {
            self.steps.remove(0);
        }
        self.steps.push(TurnStep {
            id,
            label,
            count: 1,
            status,
            error: None,
        });
    }

    fn settle_running(&mut self, status: StepStatus, error: Option<&str>) {
        for step in self.steps.iter_mut().filter(|step| step.status == StepStatus::Running) {
            step.status = status;
            step.error = error.map(ToOwned::to_owned);
        }
    }

    /// Ends the turn. No step stays in progress, and none that was cut off by a
    /// failure counts as done.
    fn end(&mut self, outcome: TurnOutcome, reply: Option<&str>) {
        let (status, error) = match &outcome {
            TurnOutcome::Answered | TurnOutcome::Delivered => (StepStatus::Succeeded, None),
            TurnOutcome::Failed { message } => (StepStatus::Failed, Some(message.as_str())),
            TurnOutcome::Cancelled => (StepStatus::Cancelled, None),
        };
        self.settle_running(status, error);
        if let Some(reply) = reply {
            reply.clone_into(&mut self.reply);
        }
        self.stage = TurnStage::Ended;
        self.outcome = Some(outcome);
        self.ended_at_ms = Some(now_ms());
    }
}

const ACTION_ID: &str = "action-";

impl TurnStep {
    fn is_action(&self) -> bool {
        self.id.starts_with(ACTION_ID)
    }
}

pub(super) fn click_words(button: MouseButton, count: u8) -> &'static str {
    match (button, count) {
        (MouseButton::Right, _) => "右键点击",
        (MouseButton::Middle, _) => "中键点击",
        (_, 2) => "双击",
        (_, 3) => "三击",
        _ => "点击",
    }
}

/// The user's words for what the service did.
fn action_of(payload: &RuntimeEventPayload) -> Option<TurnEvent> {
    let done = |label: String| Some(TurnEvent::Action { label, ongoing: false });
    let ongoing = |label: String| Some(TurnEvent::Action { label, ongoing: true });
    match payload {
        RuntimeEventPayload::PointerButton {
            phase: PointerButtonPhase::Up,
            ..
        }
        | RuntimeEventPayload::PointerMove { .. }
        | RuntimeEventPayload::KeyUp { .. }
        | RuntimeEventPayload::UserMessage(_)
        | RuntimeEventPayload::DeliveryAudio { .. } => None,
        RuntimeEventPayload::PointerButton { button, count, .. } => done(click_words(*button, *count).to_owned()),
        RuntimeEventPayload::PointerDrag { phase, .. } => match phase {
            DragPhase::Start => ongoing("拖动".to_owned()),
            DragPhase::Move => None,
            DragPhase::End => Some(TurnEvent::ActionOver),
        },
        RuntimeEventPayload::Scroll { .. } => done("滚动".to_owned()),
        RuntimeEventPayload::KeyDown { key, .. } => done(format!("按键 {key}")),
        RuntimeEventPayload::Hotkey { chord, .. } => done(format!("快捷键 {}", chord.join("+"))),
        RuntimeEventPayload::Text {
            preview, char_count, ..
        } => done(match preview {
            Some(preview) => format!("输入「{preview}」"),
            None => format!("输入 {char_count} 个字（内容已隐藏）"),
        }),
        RuntimeEventPayload::Wait {
            duration_ms,
            elapsed_ms,
            ..
        } => {
            if elapsed_ms >= duration_ms {
                Some(TurnEvent::ActionOver)
            } else {
                ongoing(format!("等待 {} 秒", duration_ms.div_ceil(1000)))
            }
        }
        RuntimeEventPayload::Observe { .. } => done("查看屏幕".to_owned()),
        RuntimeEventPayload::BrowserStep { op, summary } => done(if summary.is_empty() {
            format!("浏览器 {op}")
        } else {
            format!("浏览器 {op}：{summary}")
        }),
        RuntimeEventPayload::AnnotationDraw { command } => {
            if command.get("kind").and_then(|kind| kind.as_str()) == Some("clear_annotations") {
                None
            } else {
                done("在屏幕上标注".to_owned())
            }
        }
        RuntimeEventPayload::SessionState { state, .. } => match state {
            OverlaySessionState::Confirming => Some(TurnEvent::AwaitingUser),
            OverlaySessionState::Takeover => Some(TurnEvent::Paused),
            OverlaySessionState::Working => Some(TurnEvent::Thinking),
            OverlaySessionState::Idle | OverlaySessionState::Stopped => None,
        },
    }
}

/// The latest turn, running or over; `None` before the first and in a new
/// conversation.
#[must_use]
pub fn current_turn(state: &DesktopAppState) -> Option<TurnProgress> {
    state.turn.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

impl DesktopAppState {
    /// Changes the latest turn and tells the UI. `change` returns whether it did.
    fn change_turn(&self, app: Option<&DesktopApp>, change: impl FnOnce(&mut Option<TurnProgress>) -> bool) {
        let mut turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        if change(&mut turn)
            && let Some(app) = app
        {
            app.emit(DesktopEvent::Turn(turn.clone()));
        }
    }

    /// The user asked for something: starts a turn, or adds to the one running.
    pub(super) fn turn_requested(
        &self,
        app: Option<&DesktopApp>,
        id: &str,
        session_epoch: u64,
        engine: AssistantEngineKind,
        text: &str,
        spoken: bool,
    ) {
        let input = TurnInput {
            id: id.to_owned(),
            text: text.to_owned(),
            spoken,
            error: None,
        };
        self.change_turn(app, |turn| {
            match turn {
                Some(running) if running.is_running() && running.session_epoch == session_epoch => {
                    running.inputs.push(input);
                }
                _ => *turn = Some(TurnProgress::new(id.to_owned(), session_epoch, engine, vec![input])),
            }
            true
        });
    }

    pub(super) fn turn_event(&self, app: Option<&DesktopApp>, event: TurnEvent) {
        self.change_turn(app, |turn| {
            turn.as_mut().is_some_and(|turn| {
                let takes = turn.is_running() || turn.outcome == Some(TurnOutcome::Delivered);
                takes && turn.session_epoch == self.assistant_power.current_epoch() && turn.apply(event)
            })
        });
    }

    /// What the chat engine does in the turn it runs for `session_epoch`.
    pub(super) fn chat_event(&self, app: Option<&DesktopApp>, session_epoch: u64, event: ChatTurnEvent) {
        if self.assistant_power.current_epoch() != session_epoch {
            return;
        }
        let event = match event {
            ChatTurnEvent::Text { delta, begins } => TurnEvent::Text { delta, begins },
            ChatTurnEvent::ToolStarted { name, .. } if name == DESKTOP_INPUT_TOOL => return,
            ChatTurnEvent::ToolStarted { id, name, arguments } => TurnEvent::ToolStarted {
                id,
                label: redact_text(&summarize_tool_call_zh(&name, &arguments)),
            },
            ChatTurnEvent::ToolFinished {
                id,
                name,
                outcome,
                output,
            } => {
                let ended = match outcome {
                    ChatToolOutcome::Succeeded => ToolCallStatus::Succeeded,
                    ChatToolOutcome::Cancelled => ToolCallStatus::Stopped,
                    ChatToolOutcome::Failed => ToolCallStatus::Error,
                };
                let ended = settle_tool_status(&name, &output, ended);
                let undone = ended != ToolCallStatus::Succeeded && outcome != ChatToolOutcome::Cancelled;
                if undone && name == DESKTOP_INPUT_TOOL {
                    self.turn_event(app, TurnEvent::ActionCut);
                    let label = summarize_tool_call_zh(&name, &serde_json::Value::Null);
                    self.turn_event(app, TurnEvent::ToolStarted { id: id.clone(), label });
                }
                let error = undone.then(|| redact_text(&summarize_tool_output(&name, &output, ended)));
                let status = match ended {
                    ToolCallStatus::Succeeded => StepStatus::Succeeded,
                    ToolCallStatus::Stopped => StepStatus::Cancelled,
                    _ => StepStatus::Failed,
                };
                TurnEvent::ToolFinished { id, status, error }
            }
        };
        self.turn_event(app, event);
    }

    pub(super) fn turn_operation(&self, app: Option<&DesktopApp>, event: &RuntimeEvent) {
        let Some(event) = action_of(&event.payload) else {
            return;
        };
        let power = self.assistant_power.snapshot();
        if power.engine == AssistantEngineKind::Skydive && power.power == AssistantPowerState::On {
            // Spoken to live, SkyDive acts without a request of its own.
            self.change_turn(None, |turn| {
                if turn
                    .as_ref()
                    .is_none_or(|turn| turn.session_epoch != power.session_epoch)
                {
                    let id = format!("skydive-{}", power.session_epoch);
                    let live = turn.insert(TurnProgress::new(id, power.session_epoch, power.engine, Vec::new()));
                    live.end(TurnOutcome::Delivered, None);
                }
                false
            });
        }
        self.turn_event(app, event);
    }

    /// The submission `id` came back. The one that started the turn ends it; one
    /// added later can only fail by itself.
    pub(super) fn turn_answered(&self, app: Option<&DesktopApp>, id: &str, receipt: &CapsuleTaskReceipt) {
        self.change_turn(app, |turn| {
            let Some(turn) = turn.as_mut().filter(|turn| turn.is_running()) else {
                return false;
            };
            let warned = turn.has_input(id) && turn.warn(&receipt.warnings);
            let failure = || receipt.error.clone().unwrap_or_else(|| "没能完成这次请求。".to_owned());
            if turn.id != id {
                return (receipt.outcome == CapsuleTaskOutcome::Failed && turn.refuse_input(id, failure())) || warned;
            }
            match receipt.outcome {
                CapsuleTaskOutcome::Completed => turn.end(TurnOutcome::Answered, receipt.summary.as_deref()),
                CapsuleTaskOutcome::Accepted => turn.end(TurnOutcome::Delivered, None),
                CapsuleTaskOutcome::Cancelled | CapsuleTaskOutcome::Superseded => {
                    turn.end(TurnOutcome::Cancelled, None);
                }
                CapsuleTaskOutcome::Failed => turn.end(TurnOutcome::Failed { message: failure() }, None),
            }
            true
        });
    }

    /// An utterance given to the running turn was taken, or not.
    pub(super) fn turn_input_answered(&self, app: Option<&DesktopApp>, id: &str, error: Option<String>) {
        self.change_turn(app, |turn| {
            let Some(turn) = turn else { return false };
            match error {
                Some(error) if turn.id == id && turn.is_running() => {
                    turn.end(TurnOutcome::Failed { message: error }, None);
                    true
                }
                Some(error) => turn.refuse_input(id, error),
                // SkyDive has it and answers in its own conversation.
                None if turn.id == id && turn.is_running() => {
                    turn.end(TurnOutcome::Delivered, None);
                    true
                }
                None => false,
            }
        });
    }

    /// Whatever ran before `session_epoch` is over, also when nobody says so.
    pub(super) fn turn_epoch_ended(&self, app: Option<&DesktopApp>, session_epoch: u64) {
        self.change_turn(app, |turn| {
            let Some(turn) = turn
                .as_mut()
                .filter(|turn| turn.is_running() && turn.session_epoch < session_epoch)
            else {
                return false;
            };
            turn.end(TurnOutcome::Cancelled, None);
            true
        });
    }

    pub(super) fn forget_turn(&self, app: Option<&DesktopApp>) {
        self.change_turn(app, |turn| turn.take().is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn() -> TurnProgress {
        TurnProgress::new(
            "a".to_owned(),
            1,
            AssistantEngineKind::Chat,
            vec![TurnInput {
                id: "a".to_owned(),
                text: "打开设置".to_owned(),
                spoken: false,
                error: None,
            }],
        )
    }

    fn started(id: &str) -> TurnEvent {
        TurnEvent::ToolStarted {
            id: id.to_owned(),
            label: format!("工具 {id}"),
        }
    }

    fn statuses(turn: &TurnProgress) -> Vec<StepStatus> {
        turn.steps.iter().map(|step| step.status).collect()
    }

    #[test]
    fn a_failure_never_leaves_a_step_running_or_done() {
        let mut turn = turn();
        turn.apply(started("1"));
        turn.apply(TurnEvent::ToolFinished {
            id: "1".to_owned(),
            status: StepStatus::Succeeded,
            error: None,
        });
        turn.apply(started("2"));
        turn.end(
            TurnOutcome::Failed {
                message: "断网".to_owned(),
            },
            None,
        );
        assert_eq!(statuses(&turn), [StepStatus::Succeeded, StepStatus::Failed]);
        assert_eq!(turn.steps[1].error.as_deref(), Some("断网"));
        assert_eq!(turn.stage, TurnStage::Ended);
    }

    #[test]
    fn desktop_input_is_told_by_the_service_and_listed_only_when_it_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let (epoch, _, _) = state.assistant_power.begin_start(AssistantEngineKind::Chat);
        state.turn_requested(None, "a", epoch, AssistantEngineKind::Chat, "登录", false);
        let act = |id: &str, outcome, output| {
            let (id, name) = (id.to_owned(), "desktop_act".to_owned());
            let arguments = serde_json::json!({"steps": [{"op": "text", "text": "hunter2"}]});
            let started = ChatTurnEvent::ToolStarted {
                id: id.clone(),
                name: name.clone(),
                arguments,
            };
            state.chat_event(None, epoch, started);
            state.turn_event(
                None,
                TurnEvent::Action {
                    label: "输入 7 个字（内容已隐藏）".to_owned(),
                    ongoing: false,
                },
            );
            let finished = ChatTurnEvent::ToolFinished {
                id,
                name,
                outcome,
                output,
            };
            state.chat_event(None, epoch, finished);
        };

        act("1", ChatToolOutcome::Succeeded, serde_json::json!({"ok": true}));
        act("2", ChatToolOutcome::Failed, serde_json::json!({"error": "窗口已关闭"}));
        let refused = serde_json::json!({"output": {
            "execution_state": "not_injected",
            "receipt": {"items": [{"outcome": "failed", "code": "confirmation_cancelled"}]},
        }});
        act("3", ChatToolOutcome::Succeeded, refused);

        let turn = current_turn(&state).expect("turn");
        let seen: Vec<_> = turn
            .steps
            .iter()
            .map(|step| (step.label.as_str(), step.count, step.error.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                ("输入 7 个字（内容已隐藏）", 2, None),
                ("桌面操作", 1, Some("窗口已关闭")),
                ("输入 7 个字（内容已隐藏）", 1, None),
                ("桌面操作", 1, Some("没有执行 · 你没有允许")),
            ]
        );
        // The session it belonged to is over.
        state.assistant_power.begin_stop();
        let late = ChatTurnEvent::Text {
            delta: "好了".to_owned(),
            begins: true,
        };
        state.chat_event(None, epoch, late);
        assert_eq!(current_turn(&state).expect("turn").reply, "");
    }

    #[test]
    fn a_wait_the_user_cut_short_is_not_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let (epoch, _, _) = state.assistant_power.begin_start(AssistantEngineKind::Chat);
        state.turn_requested(None, "a", epoch, AssistantEngineKind::Chat, "等一下", false);
        let label = "等待 6 秒".to_owned();
        state.turn_event(None, TurnEvent::Action { label, ongoing: true });
        let finished = ChatTurnEvent::ToolFinished {
            id: "1".to_owned(),
            name: "desktop_act".to_owned(),
            outcome: ChatToolOutcome::Failed,
            output: serde_json::json!({"error": "desktop_act_failed: human_takeover_active: 用户接管了"}),
        };
        state.chat_event(None, epoch, finished);
        let turn = current_turn(&state).expect("turn");
        assert_eq!(statuses(&turn), [StepStatus::Cancelled, StepStatus::Cancelled]);
        assert_eq!(turn.steps[1].error.as_deref(), Some("你接管了键盘和鼠标，没有执行完"));
    }

    #[test]
    fn stopping_cancels_what_was_running() {
        let mut turn = turn();
        turn.apply(started("1"));
        turn.end(TurnOutcome::Cancelled, None);
        assert_eq!(statuses(&turn), [StepStatus::Cancelled]);
    }

    #[test]
    fn inputs_become_steps_in_the_users_words() {
        let mut turn = turn();
        let press = |key: &str| RuntimeEventPayload::KeyDown {
            key: key.to_owned(),
            repeat: 1,
            app_name: None,
        };
        let wait = |duration_ms| RuntimeEventPayload::Wait {
            duration_ms,
            elapsed_ms: 0,
            reason: None,
        };
        for payload in [
            press("a"),
            press("a"),
            RuntimeEventPayload::KeyUp { key: "a".to_owned() },
            RuntimeEventPayload::Text {
                preview: None,
                char_count: 8,
                masked: true,
                anchor_norm: None,
                app_name: None,
            },
            wait(1500),
        ] {
            if let Some(event) = action_of(&payload) {
                turn.apply(event);
            }
        }
        let seen: Vec<_> = turn
            .steps
            .iter()
            .map(|step| (step.label.as_str(), step.count, step.status))
            .collect();
        assert_eq!(
            seen,
            [
                ("按键 a", 2, StepStatus::Succeeded),
                ("输入 8 个字（内容已隐藏）", 1, StepStatus::Succeeded),
                ("等待 2 秒", 1, StepStatus::Running),
            ]
        );
        turn.apply(action_of(&wait(0)).expect("over"));
        assert_eq!(turn.steps[2].status, StepStatus::Succeeded);
    }

    #[test]
    fn inputs_inside_a_named_tool_call_are_not_listed_twice() {
        let mut turn = turn();
        turn.apply(started("1"));
        assert!(!turn.apply(TurnEvent::Action {
            label: "点击".to_owned(),
            ongoing: false,
        }));
        assert_eq!(turn.steps.len(), 1);
    }
}
