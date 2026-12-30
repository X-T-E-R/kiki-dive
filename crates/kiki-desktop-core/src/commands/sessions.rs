//! The running conversation of each engine, and the chat turns in flight.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kiki_dive_runtime::audio::AudioDuplexGate;
use tokio_util::sync::CancellationToken;

use crate::assistant_power::AssistantPowerController;

/// Live in-process handle to the currently running Chat or SkyDive engine session.
/// Carries the authentic engine `session_id` plus its real follow-up / HUD / audio
/// control channels (never a synthetic UUID routed to `IpcRequest::Prompt`).
#[derive(Clone)]
pub enum ActiveEngineChannel {
    Chat(tokio::sync::mpsc::UnboundedSender<kiki_dive_cli::brain_run::ChatFollowUpRequest>),
    Skydive {
        text_tx: tokio::sync::mpsc::UnboundedSender<cua_brain::skydive::UserTextFollowUp>,
        overlay: Option<Arc<dyn kiki_dive_runtime::overlay::Overlay>>,
        audio_gate: Option<Arc<AudioDuplexGate>>,
        audio_uplink: Option<kiki_dive_cli::skydive_audio::AudioUplinkController>,
    },
}

impl ActiveEngineChannel {
    /// Whether the engine still reads from it.
    pub(super) fn is_open(&self) -> bool {
        match self {
            Self::Chat(tx) => !tx.is_closed(),
            Self::Skydive { text_tx, .. } => !text_tx.is_closed(),
        }
    }
}

/// Active user task engine session tracked separately from the resident daemon's
/// control UUID so idle first-turn prompts never get misrouted as continuations,
/// and follow-up turns route straight into the live Chat or SkyDive engine.
#[derive(Clone)]
pub struct ActiveEngineSession {
    pub session_id: String,
    pub engine: String,
    pub session_epoch: u64,
    pub cancel: CancellationToken,
    pub channel: ActiveEngineChannel,
}

pub(super) struct ActiveSessionGuard {
    slot: Arc<Mutex<Option<ActiveEngineSession>>>,
    registered: Arc<Mutex<Option<(String, u64)>>>,
}

impl ActiveSessionGuard {
    pub(super) fn new(slot: &Arc<Mutex<Option<ActiveEngineSession>>>) -> Self {
        Self {
            slot: Arc::clone(slot),
            registered: Arc::new(Mutex::new(None)),
        }
    }

    /// Registers `session` only when its `session_epoch` matches the current authoritative
    /// power epoch so stale callbacks from a previous generation can never hijack or overwrite
    /// a newer generation's slot.
    pub(super) fn register_for_epoch(
        &self,
        power: &AssistantPowerController,
        session: ActiveEngineSession,
    ) -> bool {
        if power.current_epoch() != session.session_epoch {
            return false;
        }
        let key = (session.session_id.clone(), session.session_epoch);
        if let Ok(mut guard) = self.slot.lock() {
            if power.current_epoch() != key.1 {
                return false;
            }
            *guard = Some(session);
        } else {
            return false;
        }
        if let Ok(mut reg) = self.registered.lock() {
            *reg = Some(key);
        }
        true
    }
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        let mine = self.registered.lock().ok().and_then(|mut g| g.take());
        if let Some((session_id, session_epoch)) = mine {
            if let Ok(mut guard) = self.slot.lock() {
                if guard.as_ref().is_some_and(|active| {
                    active.session_id == session_id && active.session_epoch == session_epoch
                }) {
                    *guard = None;
                }
            }
        }
    }
}

/// Tracks active in-flight BYOK (`chat`) engine executions so `stop_assistant_session_impl`
/// genuinely awaits BYOK teardown and slot release instead of returning early with `confirmed=true`.
pub struct ByokTaskTracker {
    active_tx: tokio::sync::watch::Sender<usize>,
}

pub struct ByokTaskGuard {
    active_tx: tokio::sync::watch::Sender<usize>,
}

impl ByokTaskTracker {
    #[must_use]
    pub fn new() -> Self {
        let (active_tx, _) = tokio::sync::watch::channel(0usize);
        Self { active_tx }
    }

    pub fn enter(&self) -> ByokTaskGuard {
        self.active_tx.send_modify(|count| *count = count.saturating_add(1));
        ByokTaskGuard {
            active_tx: self.active_tx.clone(),
        }
    }

    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let mut rx = self.active_tx.subscribe();
        if *rx.borrow_and_update() == 0 {
            return true;
        }
        tokio::time::timeout(timeout, async {
            while rx.changed().await.is_ok() {
                if *rx.borrow() == 0 {
                    return true;
                }
            }
            *rx.borrow() == 0
        })
        .await
        .unwrap_or(false)
    }
}

impl Drop for ByokTaskGuard {
    fn drop(&mut self) {
        self.active_tx.send_modify(|count| *count = count.saturating_sub(1));
    }
}
