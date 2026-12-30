//! Shared narrow boundaries between `cua-brain`, `E1` control, overlays, and secret storage.

use divekit_contract::{BatchReceipt, ExecutionEpoch, StepOutcome, StepReceipt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Receipt returned by an `E1` control sink after validating `ExecutionEpoch` and permissions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct E1ActionReceipt {
    pub epoch: ExecutionEpoch,
    pub status: E1ActionStatus,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub output: Option<Value>,
    pub held_modifiers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum E1ActionStatus {
    Succeeded,
    Failed,
    Skipped,
    Interrupted,
}

impl E1ActionStatus {
    /// Projects a contract-level [`StepOutcome`] onto the E1 wire status.
    ///
    /// Only `Executed` is a verified success; `AppliedUnverified` and `Failed`
    /// map to `Failed`, `InFlightUnknown` and `Interrupted` map to
    /// `Interrupted`, and `Planned` and `Skipped` map to `Skipped`.
    #[must_use]
    pub const fn from_step_outcome(outcome: StepOutcome) -> Self {
        match outcome {
            StepOutcome::Executed => Self::Succeeded,
            StepOutcome::Failed | StepOutcome::AppliedUnverified => Self::Failed,
            StepOutcome::Interrupted | StepOutcome::InFlightUnknown => Self::Interrupted,
            StepOutcome::Planned | StepOutcome::Skipped => Self::Skipped,
        }
    }

    /// Default wire error code for a non-`Executed` step outcome.
    #[must_use]
    pub const fn default_code_for(outcome: StepOutcome) -> Option<&'static str> {
        match outcome {
            StepOutcome::Executed => None,
            StepOutcome::Failed => Some("execution_failed"),
            StepOutcome::AppliedUnverified => Some("applied_unverified"),
            StepOutcome::InFlightUnknown => Some("in_flight_unknown"),
            StepOutcome::Planned => Some("planned_not_executed"),
            StepOutcome::Interrupted => Some("interrupted"),
            StepOutcome::Skipped => Some("skipped"),
        }
    }
}

impl E1ActionReceipt {
    /// Projects one contract [`StepReceipt`] into an [`E1ActionReceipt`].
    ///
    /// The step's execution timing (when reported) becomes the JSON `output`
    /// carried on the Skydive result.
    #[must_use]
    pub fn from_step_receipt(epoch: ExecutionEpoch, step: &StepReceipt) -> Self {
        let status = E1ActionStatus::from_step_outcome(step.outcome);
        let code = step
            .code
            .clone()
            .or_else(|| E1ActionStatus::default_code_for(step.outcome).map(str::to_owned));
        let output = step.receipt.as_ref().map(|receipt| {
            let mut map = serde_json::Map::new();
            map.insert("observation_id".to_owned(), json!(receipt.observation_id));
            map.insert("queued_ms".to_owned(), json!(receipt.queued_ms));
            if let Some(grounding_ms) = receipt.grounding_ms {
                map.insert("grounding_ms".to_owned(), json!(grounding_ms));
            }
            map.insert("execution_ms".to_owned(), json!(receipt.execution_ms));
            Value::Object(map)
        });
        Self {
            epoch,
            status,
            code,
            detail: step.detail.clone(),
            output,
            held_modifiers: Vec::new(),
        }
    }

    /// Projects every step of a contract [`BatchReceipt`] into E1 receipts in
    /// `BatchReceipt.items` order.
    #[must_use]
    pub fn from_batch_receipt(epoch: ExecutionEpoch, batch: &BatchReceipt) -> Vec<Self> {
        batch
            .items
            .iter()
            .map(|step| Self::from_step_receipt(epoch, step))
            .collect()
    }
}
