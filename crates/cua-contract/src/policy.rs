// Ported from donors/DeskDive/src/control/mod.rs:40-66 (ExecutionMode, ActionPacing)
// CoexistencePolicy is the RustCUA WU-0.1 contract extension for user-first coexistence.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationMode {
    #[default]
    Preferred,
    BackgroundStrict,
    Foreground,
    Isolated,
}

/// Default mouse-motion deadband (px) when `auto_yield` is enabled.
/// Configurable freely, including `0` to disable deadband filtering.
pub const DEFAULT_DEADBAND_PX: u32 = 48;

/// User-first coexistence knobs. The user's hard preference is `preferred`
/// operation mode with `auto_yield` disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoexistencePolicy {
    pub operation_mode: OperationMode,
    pub auto_yield: bool,
    pub deadband_px: u32,
}

impl Default for CoexistencePolicy {
    fn default() -> Self {
        Self {
            operation_mode: OperationMode::Preferred,
            auto_yield: false,
            deadband_px: DEFAULT_DEADBAND_PX,
        }
    }
}

impl CoexistencePolicy {
    pub const fn is_background_strict(&self) -> bool {
        matches!(self.operation_mode, OperationMode::BackgroundStrict)
    }

    /// Physical pointer leakage only suspends work when `auto_yield` is enabled.
    pub const fn effective_deadband_px(&self) -> u32 {
        if self.auto_yield { self.deadband_px } else { 0 }
    }
}

/// Larger values are more cautious. Combining restrictions uses `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Standard,
    #[serde(alias = "step-confirm")]
    StepConfirm,
    #[serde(alias = "dry-run")]
    DryRun,
    Guide,
}

impl ExecutionMode {
    pub fn is_stricter_than(self, current: Self) -> bool {
        self > current
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPacing {
    Calm,
    #[default]
    Standard,
    Fast,
}
