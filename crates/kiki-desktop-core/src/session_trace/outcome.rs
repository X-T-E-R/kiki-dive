//! How the latest turn of a session ended.

use std::collections::HashSet;

use super::SessionStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    Succeeded,
    Failed,
    Stopped,
    Interrupted,
}

impl Ending {
    pub(super) fn parse(outcome: &str) -> Self {
        match outcome {
            "succeeded" => Self::Succeeded,
            "cancelled" | "canceled" => Self::Stopped,
            "failed" | "denied" | "unknown_outcome" => Self::Failed,
            // Whatever it was, nothing says that it worked.
            _ => Self::Interrupted,
        }
    }
}

/// Follows the operations of a chat journal. A user message starts over: what
/// went wrong before it says nothing about the turn it opens.
#[derive(Default)]
pub(super) struct TurnOutcome {
    open: HashSet<String>,
    model: Option<Ending>,
    stopped: bool,
    failed: bool,
    interrupted: bool,
}

impl TurnOutcome {
    pub(super) fn started(&mut self, operation_id: &str) {
        self.open.insert(operation_id.to_owned());
    }

    pub(super) fn finished(&mut self, operation_id: &str, ending: Ending, is_model_request: bool) {
        self.open.remove(operation_id);
        if is_model_request {
            self.model = Some(ending);
        }
        match ending {
            // The model answered, so it got past whatever happened before.
            Ending::Succeeded if is_model_request => {
                self.stopped = false;
                self.failed = false;
                self.interrupted = false;
            }
            Ending::Succeeded => {}
            Ending::Failed => self.failed = true,
            Ending::Stopped => self.stopped = true,
            Ending::Interrupted => self.interrupted = true,
        }
    }

    pub(super) fn was_stopped(&self) -> bool {
        self.status() == SessionStatus::Stopped
    }

    pub(super) fn status(&self) -> SessionStatus {
        match self.model {
            Some(Ending::Failed) => SessionStatus::Error,
            Some(Ending::Stopped) => SessionStatus::Stopped,
            Some(Ending::Interrupted) => SessionStatus::Interrupted,
            _ if self.stopped => SessionStatus::Stopped,
            _ if self.failed => SessionStatus::Error,
            _ if self.interrupted || !self.open.is_empty() => SessionStatus::Interrupted,
            _ => SessionStatus::Completed,
        }
    }
}
