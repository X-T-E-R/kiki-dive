//! The input hints on screen: what the settings ask for, minus what connected
//! overlays draw instead.

use super::*;
use divekit_contract::InputFeedbackConfig;
use kiki_dive_contract::{REPLACEABLE_NATIVE_FEEDBACK_KEYS, effective_native_feedback};

pub(super) struct Hints {
    wanted: InputFeedbackConfig,
    /// How many connections draw each hint.
    drawn: BTreeMap<&'static str, usize>,
}

impl Hints {
    pub(super) fn new(wanted: InputFeedbackConfig) -> Self {
        Self {
            wanted,
            drawn: BTreeMap::new(),
        }
    }
}

/// While it is held, the built-in hints it names are not drawn.
pub(in crate::daemon) struct DrawnHints {
    server: DaemonServer,
    names: BTreeSet<&'static str>,
    runtime: tokio::runtime::Handle,
}

impl Drop for DrawnHints {
    fn drop(&mut self) {
        let server = self.server.clone();
        let names = std::mem::take(&mut self.names);
        self.runtime.spawn(async move {
            let mut hints = server.0.hints.lock().await;
            for name in names {
                if let Some(count) = hints.drawn.get_mut(name) {
                    *count -= 1;
                    if *count == 0 {
                        hints.drawn.remove(name);
                    }
                }
            }
            if let Err(error) = server.draw(&hints).await {
                tracing::warn!(%error, "Built-in input hints could not be restored");
            }
        });
    }
}

impl DaemonServer {
    /// Puts the hints the settings ask for on screen, except those a connected
    /// overlay draws.
    pub(super) async fn show_feedback(&self, wanted: InputFeedbackConfig) -> Result<(), ControlError> {
        let mut hints = self.0.hints.lock().await;
        hints.wanted = wanted;
        self.draw(&hints).await
    }

    /// Stops drawing the hints in `names` until the result is dropped.
    pub(in crate::daemon) async fn leave_hints_to(&self, names: Vec<String>) -> Option<DrawnHints> {
        let mut known = BTreeSet::new();
        for name in names {
            match REPLACEABLE_NATIVE_FEEDBACK_KEYS.iter().find(|key| **key == name) {
                Some(key) => {
                    known.insert(*key);
                }
                None => tracing::warn!(name, "Ignoring an unknown input hint an overlay says it draws"),
            }
        }
        if known.is_empty() {
            return None;
        }
        let mut hints = self.0.hints.lock().await;
        for name in &known {
            *hints.drawn.entry(name).or_default() += 1;
        }
        let claim = DrawnHints {
            server: self.clone(),
            names: known,
            runtime: tokio::runtime::Handle::current(),
        };
        if let Err(error) = self.draw(&hints).await {
            tracing::warn!(%error, "Built-in input hints stay on next to an overlay's own");
        }
        Some(claim)
    }

    /// The caller holds the lock, so that the last change is the one that shows.
    async fn draw(&self, hints: &Hints) -> Result<(), ControlError> {
        let left = effective_native_feedback(&hints.wanted, hints.drawn.keys().copied());
        self.control().set_motion_trail(left.pointer_trail).await?;
        self.0.overlay.set_feedback_config(left);
        Ok(())
    }
}
