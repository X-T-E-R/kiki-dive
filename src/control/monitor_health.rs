//! Keeps the physical input listener alive. Every global hotkey, including the
//! emergency stop, depends on that one stream, so a failure must heal by itself
//! and stay visible until it does.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::desktop::{DesktopBackend, DesktopError};

const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
/// A replacement listener that survives this long without an error is healthy.
const PROBATION: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyMonitorState {
    #[default]
    Healthy,
    /// No global hotkey works, including the emergency stop. Retries continue.
    Recovering,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyMonitorFault {
    /// The OS denies input monitoring until the user grants it in settings.
    PermissionMissing,
    /// This desktop session has no way to watch physical input.
    Unsupported,
    /// The listener ended without an error.
    Disconnected,
    /// The listener reported an error.
    Backend,
}

/// Health of the listener behind every global hotkey.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyMonitorHealth {
    pub state: HotkeyMonitorState,
    pub fault: Option<HotkeyMonitorFault>,
    /// Backend message for diagnostics.
    pub detail: Option<String>,
    /// Consecutive failures since the listener last worked.
    pub failures: u32,
}

enum Step {
    Resubscribe,
    Prove,
}

#[derive(Default)]
pub(crate) struct MonitorSupervisor {
    health: HotkeyMonitorHealth,
    next: Option<(Instant, Step)>,
}

impl MonitorSupervisor {
    pub(crate) fn health(&self) -> &HotkeyMonitorHealth {
        &self.health
    }

    pub(crate) fn failed(&mut self, desktop: &dyn DesktopBackend, error: Option<&DesktopError>) {
        let failures = self.health.failures.saturating_add(1);
        let fault = match error {
            _ if desktop.input_monitoring_permission() == Some(false) => {
                HotkeyMonitorFault::PermissionMissing
            }
            Some(DesktopError::Unavailable(_))
                if !desktop.capabilities().physical_input_monitoring =>
            {
                HotkeyMonitorFault::Unsupported
            }
            Some(_) => HotkeyMonitorFault::Backend,
            None => HotkeyMonitorFault::Disconnected,
        };
        self.health = HotkeyMonitorHealth {
            state: HotkeyMonitorState::Recovering,
            fault: Some(fault),
            detail: error.map(|error| error.to_string()),
            failures,
        };
        let delay = FIRST_RETRY
            .saturating_mul(1 << (failures - 1).min(8))
            .min(MAX_RETRY);
        self.next = Some((Instant::now() + delay, Step::Resubscribe));
        // A missing permission can last for days. Log ever more rarely.
        if failures.is_power_of_two() {
            tracing::warn!(?fault, failures, detail = ?self.health.detail, "physical input listener failed");
        }
    }

    /// When the owner must call [`Self::due`] next.
    pub(crate) fn wakeup(&self) -> Option<Instant> {
        self.next.as_ref().map(|(at, _)| *at)
    }

    /// Returns true when the owner must open a new listener now.
    pub(crate) fn due(&mut self) -> bool {
        match self.next.take() {
            Some((_, Step::Resubscribe)) => true,
            Some((_, Step::Prove)) => {
                self.recovered();
                false
            }
            None => false,
        }
    }

    pub(crate) fn resubscribed(&mut self) {
        if self.health.state == HotkeyMonitorState::Recovering {
            self.next = Some((Instant::now() + PROBATION, Step::Prove));
        }
    }

    pub(crate) fn delivered(&mut self) {
        if self.next.is_some() {
            self.recovered();
        }
    }

    fn recovered(&mut self) {
        tracing::info!("physical input listener recovered");
        self.next = None;
        self.health = HotkeyMonitorHealth::default();
    }
}
