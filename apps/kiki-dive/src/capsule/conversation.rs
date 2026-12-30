//! Commands typed into the card, what became of them, and what the assistant
//! said.

use std::collections::BTreeMap;

use kiki_dive_contract::UserMessageItem;
use kiki_desktop_core::{
    DesktopApp,
    assistant_power::{AssistantControlState, AssistantEngineKind, AssistantPowerState},
    commands::{self, CapsuleTaskOutcome, CapsuleTaskReceipt, DeliveryMessageItemDto},
};
use nsh_core::prelude::*;

use super::{
    state::{Action, Capsule, Problem, turn_on},
    status::Power,
};

/// Commands the arrows bring back.
const REMEMBERED: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Progress,
    Reply,
    Alert,
    /// A long text, read when asked for.
    Attachment,
    Hint,
}

/// Something the assistant said.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    /// The session it was said in: a conversation goes on over several.
    pub session: String,
    pub id: u64,
    pub kind: Kind,
    /// Of an attachment the title.
    pub text: SharedString,
}

impl Message {
    pub(crate) fn now(session: &str, item: &UserMessageItem) -> Self {
        let (kind, text) = match item {
            UserMessageItem::Progress { text, .. } => (Kind::Progress, text),
            UserMessageItem::Final { text, .. } => (Kind::Reply, text),
            UserMessageItem::Alert { text, .. } => (Kind::Alert, text),
            UserMessageItem::Artifact { title, .. } => (Kind::Attachment, title),
        };
        Self {
            session: session.to_owned(),
            id: item.numeric_id().unwrap_or(0),
            kind,
            text: text.trim().to_owned().into(),
        }
    }

    fn earlier(session: &str, item: &DeliveryMessageItemDto) -> Self {
        let kind = match item.kind.as_str() {
            "artifact" => Kind::Attachment,
            _ if item.severity == "alert" => Kind::Alert,
            "alert" => Kind::Alert,
            "progress" => Kind::Progress,
            "final" => Kind::Reply,
            _ => Kind::Hint,
        };
        let title = item.title.as_deref().unwrap_or_default().trim();
        let text = item.text.trim();
        let text = if kind == Kind::Attachment || text.is_empty() {
            title
        } else {
            text
        };
        Self {
            session: session.to_owned(),
            id: item.id,
            kind,
            text: text.to_owned().into(),
        }
    }
}

/// `known` with `more`, in the order they were said. `newer`: what `more` says
/// of a message both have is right.
fn merged(known: &[Message], more: Vec<Message>, newer: bool) -> Vec<Message> {
    let key = |m: &Message| (m.id, m.session.clone());
    let mut all: BTreeMap<_, _> = known.iter().map(|m| (key(m), m.clone())).collect();
    for message in more {
        if newer {
            all.insert(key(&message), message);
        } else {
            all.entry(key(&message)).or_insert(message);
        }
    }
    all.into_values().collect()
}

/// The commands sent, and which of them the input shows.
#[derive(Debug, Default)]
pub struct History {
    sent: Vec<String>,
    shown: Option<usize>,
    /// What was being typed before the first step back.
    draft: String,
}

impl History {
    fn remember(&mut self, text: &str) {
        self.shown = None;
        if self.sent.last().is_some_and(|last| last == text) {
            return;
        }
        self.sent.push(text.to_owned());
        if self.sent.len() > REMEMBERED {
            self.sent.remove(0);
        }
    }

    /// The command before the one shown.
    fn earlier(&mut self, typed: &str) -> Option<String> {
        let at = match self.shown {
            Some(at) => at.checked_sub(1)?,
            None => {
                let last = self.sent.len().checked_sub(1)?;
                typed.clone_into(&mut self.draft);
                last
            }
        };
        self.shown = Some(at);
        Some(self.sent[at].clone())
    }

    /// The command after the one shown; past the last, what was being typed.
    fn later(&mut self) -> Option<String> {
        let at = self.shown? + 1;
        if at < self.sent.len() {
            self.shown = Some(at);
            return Some(self.sent[at].clone());
        }
        self.shown = None;
        Some(std::mem::take(&mut self.draft))
    }

    /// The text shown is the user's own from here on.
    fn typed(&mut self) {
        self.shown = None;
    }
}

/// A command on its way.
struct Sent {
    text: String,
    conversation: u64,
}

impl Capsule {
    /// Forgets the conversation once another begins.
    pub(super) fn follow_conversation(self) {
        let begun = self.store.conversation;
        let shown = computed(move || self.status.with(|s| s.work_session.clone()));
        let known = stored(shown.get_untracked());
        let first = stored(true);
        effect(move || {
            let _ = begun.get();
            if first.replace(false) {
                return;
            }
            let now = self.store.app().assistant_power.active_work_session_id();
            let now = now.map(|id| id.to_string());
            // It is also counted when events were lost: a draft outlives that.
            if now.is_some() && known.with(|known| *known == now) {
                untracked(|| self.read_messages());
                return;
            }
            known.replace(now);
            self.conversation.with(|n| *n += 1);
            self.messages_read.with(|n| *n += 1);
            self.history.replace(History::default());
            self.draft.set(String::new());
            self.problem.set(None);
            self.messages.set(Vec::new());
            self.messages_error.set(None);
        });
        // After the effect above, which compares with the one before.
        effect(move || {
            if let Some(id) = shown.get() {
                known.replace(Some(id));
            }
        });
    }

    /// What was said before is read once a session; from then on the service
    /// tells what is new.
    pub(super) fn follow_messages(self) {
        let session = computed(move || {
            let running = self.status.with(|s| {
                (s.power == Power::On).then(|| (s.epoch, s.engine, s.work_session.clone()))
            });
            running.and_then(|(_, engine, work_session)| match engine {
                AssistantEngineKind::Chat => work_session,
                AssistantEngineKind::Skydive => {
                    self.store.app().active_session().map(|s| s.session_id)
                }
            })
        });
        effect(move || {
            if session.with(Option::is_some) {
                untracked(|| self.read_messages());
            }
        });
        let told = self.store.messages;
        effect(move || {
            // A session may be known only after its first message.
            let _ = session.get();
            told.with(|told| {
                let Some(frame) = told else {
                    return;
                };
                if !is_of_conversation(&self.store.app(), &frame.session_id) {
                    return;
                }
                let items = frame
                    .window
                    .items
                    .iter()
                    .map(|item| Message::now(&frame.session_id, item));
                let all = self
                    .messages
                    .with_untracked(|known| merged(known, items.collect(), true));
                self.messages.set(all);
            });
        });
    }

    /// The session whose messages there are.
    fn session(self) -> Option<String> {
        let app = self.store.app();
        app.active_session().map(|s| s.session_id).or_else(|| {
            self.status.with_untracked(|s| {
                (s.engine == AssistantEngineKind::Chat)
                    .then(|| s.work_session.clone())
                    .flatten()
            })
        })
    }

    /// What was typed changed by the user's hand.
    pub fn type_draft(self, text: &str) {
        if self.draft.with_untracked(|d| d == text) {
            return;
        }
        self.history.with(History::typed);
        self.draft.set(text.to_owned());
    }

    /// Whether a command can be sent as things are; off, it turns the
    /// assistant on first.
    pub fn can_send(self) -> bool {
        !self.draft.with(|d| d.trim().is_empty())
            && self
                .status
                .with(|s| matches!(s.power, Power::On | Power::Off))
            && !self.is_busy(Action::StartAndSend)
    }

    /// Return in the input. It never turns the assistant on: it moves to the
    /// button that does.
    pub fn send_by_key(self) {
        if self.composing.get_untracked() || !untracked(|| self.can_send()) {
            return;
        }
        if self.status.with_untracked(|s| s.power == Power::On) {
            self.send();
        } else {
            self.send_button.focus();
        }
    }

    pub fn send(self) {
        if self.composing.get_untracked() {
            self.send_composed.replace(true);
            self.input.commit_composition();
            return;
        }
        if !untracked(|| self.can_send()) {
            return;
        }
        let draft = self.draft.get_untracked();
        let text = draft.trim().to_owned();
        let (power, estop, epoch) = self.status.with_untracked(|s| (s.power, s.estop, s.epoch));
        let engine = self.engine.get_untracked();
        if power == Power::On {
            self.draft.set(String::new());
            self.submit(text, engine, epoch);
            return;
        }
        let conversation = self.conversation.get();
        self.act(
            Action::StartAndSend,
            move |app| async move { Ok(turn_on(&app, engine, estop).await) },
            move |started| {
                let snapshot = started.map_err(Problem::in_settings)?;
                let on = snapshot.power == AssistantPowerState::On
                    && snapshot.control != AssistantControlState::EstopLatched
                    && snapshot.error.is_none();
                // Not on: cancelled, or the assistant's state says why. The
                // command is still in the input.
                if on && self.conversation.get() == conversation {
                    if self.draft.with_untracked(|d| *d == draft) {
                        self.draft.set(String::new());
                    }
                    self.submit(text, snapshot.engine, snapshot.session_epoch);
                }
                Ok(())
            },
        );
    }

    fn submit(self, text: String, engine: AssistantEngineKind, epoch: u64) {
        self.history.with(|h| h.remember(&text));
        self.problem.set(None);
        let sent = Sent {
            text: text.clone(),
            conversation: self.conversation.get(),
        };
        let call = self.store.call(move |app| async move {
            let engine = Some(engine.as_str().to_owned());
            Ok(commands::submit_capsule_task(&app, text, engine, None, None, Some(epoch)).await)
        });
        self.task(async move {
            let result = call.await;
            batch(|| self.settle(&sent, result));
        });
    }

    /// The turn itself tells what became of the command. Left is the command
    /// nobody took, which goes back into the input.
    fn settle(self, sent: &Sent, result: Result<CapsuleTaskReceipt, String>) {
        // Of a conversation that is over: nothing of it shows.
        if self.conversation.get() != sent.conversation {
            return;
        }
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(message) => {
                self.problem.set(Some(Problem::new(message)));
                self.give_back(sent);
                return;
            }
        };
        let code = receipt.code.as_deref().unwrap_or_default();
        match receipt.outcome {
            CapsuleTaskOutcome::Superseded if code == "stale_session_epoch" => self.give_back(sent),
            CapsuleTaskOutcome::Failed => {
                let settings = matches!(
                    code,
                    "config_invalid" | "brain_config_invalid" | "invalid_engine"
                );
                let id = receipt.submission_id.unwrap_or_default();
                let turn = commands::current_turn(&self.store.app())
                    .filter(|turn| turn.has_input(&id))
                    .map(|turn| turn.id);
                match turn {
                    Some(turn) if settings => self.misconfigured.set(Some(turn)),
                    Some(_) => {}
                    // Refused before there was a turn.
                    None => self.problem.set(Some(Problem {
                        text: receipt
                            .error
                            .unwrap_or_else(|| "指令没有执行。".to_owned())
                            .into(),
                        settings,
                    })),
                }
                self.give_back(sent);
            }
            _ => {}
        }
    }

    /// Puts a command that did nothing back, unless another is being typed.
    fn give_back(self, sent: &Sent) {
        if self.draft.with_untracked(String::is_empty) {
            self.draft.set(sent.text.clone());
        }
    }

    pub fn recall(self, earlier: bool) {
        let text = self.draft.with_untracked(|draft| {
            if draft.contains('\n') {
                return None;
            }
            self.history
                .with(|h| if earlier { h.earlier(draft) } else { h.later() })
        });
        if let Some(text) = text {
            self.draft.set(text);
        }
    }

    /// Reads what the assistant said so far.
    pub fn read_messages(self) {
        let read = self.messages_read.with(|n| {
            *n += 1;
            *n
        });
        let Some(session) = self.session() else {
            return;
        };
        let asked = session.clone();
        let call = self.store.call(move |app| async move {
            Ok(commands::read_delivery_window(&app, Some(asked)).await)
        });
        self.task(async move {
            let result = call.await;
            if self.messages_read.get() != read {
                return;
            }
            let (items, error) = match result {
                Ok(window) => (window.items, window.error),
                Err(message) => (Vec::new(), Some(message)),
            };
            let items = items.iter().map(|item| Message::earlier(&session, item));
            let all = self
                .messages
                .with_untracked(|known| merged(known, items.collect(), false));
            batch(|| {
                self.messages.set(all);
                self.messages_error.set(error.map(Into::into));
            });
        });
    }
}

/// Whether what `session` says belongs to the conversation on the card.
fn is_of_conversation(app: &DesktopApp, session: &str) -> bool {
    app.active_session()
        .is_some_and(|s| s.session_id == session)
        || app
            .assistant_power
            .active_work_session_id()
            .is_some_and(|id| id.to_string() == session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrows_walk_the_commands_and_return_to_the_draft() {
        let mut history = History::default();
        assert_eq!(history.earlier("typing"), None);
        history.remember("one");
        history.remember("two");
        history.remember("two");
        assert_eq!(history.earlier("typing").as_deref(), Some("two"));
        assert_eq!(history.earlier("two").as_deref(), Some("one"));
        assert_eq!(history.earlier("one"), None);
        assert_eq!(history.later().as_deref(), Some("two"));
        assert_eq!(history.later().as_deref(), Some("typing"));
        assert_eq!(history.later(), None);
    }

    fn message(id: u64, text: &str) -> Message {
        Message {
            session: "one".to_owned(),
            id,
            kind: Kind::Reply,
            text: text.to_owned().into(),
        }
    }

    #[test]
    fn what_was_said_before_and_what_is_new_go_together_in_order() {
        let known = [message(2, "二"), message(10, "十")];
        let more = || vec![message(1, "一"), message(2, "二，改")];
        assert_eq!(
            merged(&known, more(), false),
            [message(1, "一"), message(2, "二"), message(10, "十")]
        );
        assert_eq!(
            merged(&known, more(), true),
            [message(1, "一"), message(2, "二，改"), message(10, "十")]
        );
    }

    #[test]
    fn only_the_last_commands_are_kept() {
        let mut history = History::default();
        for n in 0..REMEMBERED + 5 {
            history.remember(&n.to_string());
        }
        assert_eq!(history.sent.len(), REMEMBERED);
        assert_eq!(history.sent[0], "5");
    }
}
