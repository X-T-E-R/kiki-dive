//! Asks a service, as it is in a form, which models it has.

use std::time::{SystemTime, UNIX_EPOCH};

use kiki_desktop_core::commands::{self, ModelProbe, ProbeError};
use nsh_core::prelude::*;

use crate::store::Store;

/// What asking found.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Models(Vec<String>),
    /// The service turned the key down.
    KeyRefused,
    Failed(SharedString),
}

/// The last answer of a service.
#[derive(Clone, Copy)]
pub struct Probe {
    store: Store,
    pub found: Signal<Option<Found>>,
    pub busy: Signal<bool>,
    running: Stored<Option<Spawned<()>>>,
}

impl Probe {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            found: signal(None),
            busy: signal(false),
            running: stored(None),
        }
    }

    /// Drops what was found, and a question still under way: the address or the
    /// key it is about is no longer the one there.
    pub fn forget(&self) {
        if let Some(running) = self.running.replace(None) {
            running.cancel();
        }
        self.busy.set(false);
        self.found.set(None);
    }

    pub fn run(&self, asked: ModelProbe) {
        self.forget();
        self.busy.set(true);
        let probe = *self;
        let call = self.store.call(move |app| async move {
            Ok(match commands::probe_provider_models(&app, asked).await {
                Ok(models) => Found::Models(models),
                Err(ProbeError::KeyRejected { .. }) => Found::KeyRefused,
                Err(ProbeError::Failed(message)) => Found::Failed(message.into()),
            })
        });
        let running = spawn(async move {
            let found = call
                .await
                .unwrap_or_else(|message| Found::Failed(message.into()));
            batch(|| {
                probe.busy.set(false);
                probe.found.set(Some(found));
            });
        });
        self.running.replace(Some(running));
    }

    pub fn models(&self) -> Vec<String> {
        self.found.with(|f| match f {
            Some(Found::Models(models)) => models.clone(),
            _ => Vec::new(),
        })
    }

    /// Why it did not say.
    pub fn failure(&self) -> Option<SharedString> {
        self.found.with(|f| match f {
            Some(Found::KeyRefused) => Some("服务拒绝了这个密钥。".into()),
            Some(Found::Failed(message)) => Some(message.clone()),
            _ => None,
        })
    }
}

/// Milliseconds, for ids.
pub fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_millis())
}
