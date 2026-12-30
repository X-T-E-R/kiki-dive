#[cfg(feature = "byok")]
pub mod ipc;
#[cfg(feature = "byok")]
pub mod local;
#[cfg(feature = "byok")]
pub mod observation;

#[cfg(feature = "byok")]
pub use ipc::IpcHost;
#[cfg(feature = "byok")]
pub use local::LocalHost;

pub use divekit_contract::{ExecutionReceipt, IPC_PROTOCOL_VERSION, Plan, Rejection, ReviewId};
#[cfg(feature = "byok")]
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(feature = "byok")]
use crate::control::{
    BlockOutcome, ControlError, ControlStatus, Envelope, GrantOwner, ResultMsg,
    SessionResetOutcome, SessionState, Update, blocked,
};
#[cfg(not(feature = "byok"))]
use crate::control::{CoreControlError, GrantOwner, SessionState};
use crate::desktop::{MonitorInfo, PointerState, Rect, WindowInfo};
#[cfg(feature = "byok")]
use crate::desktop::CaptureRequest;
#[cfg(feature = "byok")]
use crate::models::Verdict;
#[cfg(not(feature = "byok"))]
use divekit_contract::Verdict;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    NotRequested,
    Evidence(Verdict),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionOutcome {
    Rejected(Rejection),
    Reviewing(ReviewId),
    Planned(Plan),
    Applied {
        receipt: ExecutionReceipt,
        verification: Assessment,
    },
    #[cfg(feature = "byok")]
    Block(BlockOutcome),
}

#[cfg(feature = "byok")]
impl SubmissionOutcome {
    pub fn from_result(msg: ResultMsg, pending_review: Option<u64>, state: SessionState) -> Self {
        match msg {
            ResultMsg::Executed { receipt, timings } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: timings.queued.as_millis() as u64,
                    grounding_ms: timings.grounding.map(|d| d.as_millis() as u64),
                    execution_ms: timings.execution.as_millis() as u64,
                },
                verification: Assessment::NotRequested,
            },
            ResultMsg::Verified(ev) => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: ev.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: ev.elapsed.as_millis() as u64,
                },
                verification: Assessment::Evidence(ev.verdict),
            },
            ResultMsg::AppliedUnverified { receipt, reason } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: receipt
                        .completed_at
                        .saturating_duration_since(receipt.started_at)
                        .as_millis() as u64,
                },
                verification: Assessment::Unavailable(reason),
            },
            ResultMsg::Planned {
                observation_id,
                preview,
            } => Self::Planned(Plan {
                observation_id: Some(observation_id),
                planned_steps: None,
                label: preview.and_then(|p| p.label),
            }),
            ResultMsg::Block(outcome) => Self::Block(outcome),
            ResultMsg::Batch(receipt) => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.source_observation_id,
                    queued_ms: receipt
                        .items
                        .first()
                        .and_then(|item| item.receipt.as_ref())
                        .map_or(0, |r| r.queued_ms),
                    grounding_ms: None,
                    execution_ms: receipt
                        .items
                        .iter()
                        .filter_map(|item| item.receipt.as_ref().map(|r| r.execution_ms))
                        .fold(0u64, u64::saturating_add),
                },
                verification: Assessment::NotRequested,
            },
            ResultMsg::Failed(reason) => Self::Rejected(Rejection::Failed(reason)),
            ResultMsg::Nack {
                reason,
                current_generation,
                current_revision,
            } => {
                if let Some(id) = pending_review {
                    Self::Reviewing(ReviewId(id))
                } else if blocked(state) {
                    Self::Rejected(Rejection::Blocked(state))
                } else {
                    Self::Rejected(Rejection::Nack {
                        reason,
                        current_generation,
                        current_revision,
                    })
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostObservation {
    pub observation_id: u64,
    pub bounds: Rect,
    pub image: Vec<u8>,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    #[serde(default)]
    pub active_window: Option<WindowInfo>,
    #[serde(default)]
    pub pointer: Option<PointerState>,
}

/// Client-held pre-JPEG differential viewport comparison token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObserveToken {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<String>,
    pub bounds: Rect,
    pub topology_hash: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roi: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<PointerState>,
    pub raw_digest: u128,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ObserveResult {
    Full(HostObservation),
    Unchanged {
        observation_id: u64,
        bounds: Rect,
        monitors: Vec<MonitorInfo>,
        active_window: Option<WindowInfo>,
        pointer: Option<PointerState>,
        digest: u128,
    },
}

#[derive(Debug, Error)]
pub enum HostError {
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Action blocked by session state ({0:?})")]
    Blocked(SessionState),
    #[error("IPC protocol mismatch: {0}")]
    ProtocolMismatch(String),
    #[error("Invalid request: {0}")]
    Invalid(String),
    #[error("Host unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(feature = "byok")]
    #[error(transparent)]
    Control(#[from] ControlError),
    #[cfg(not(feature = "byok"))]
    #[error(transparent)]
    Control(#[from] CoreControlError),
}

#[cfg(feature = "byok")]
pub trait Host: Send + Sync {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>>;
    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>>;
    fn observe_since(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
        _since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move { self.observe(request, roi).await.map(ObserveResult::Full) })
    }
    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>>;
    /// Cancels an active in-flight command belonging to `owner` (and optional
    /// `command_id`) without stopping or terminating the session.
    fn cancel_command(
        &self,
        _owner: Option<GrantOwner>,
        _command_id: Option<String>,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>>;
}
