//! Read-only replay metadata, plans, and continuation guards.
//!
//! A recorded trace describes what a finished or paused turn tried to do. It is
//! display material only: replaying it never grants write authority, and
//! continuing a task afterwards always requires a fresh observation.

use std::io;

use serde::{Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::control::{ControlStatus, SessionState};

use super::JsonlLedger;
use super::history::{
    HistoryDisposition, HistoryStep, HistorySteps,
};

/// State of the turn that produced a replay trace when it was recorded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayPendingState {
    /// Nothing was left pending when the trace ended.
    #[default]
    None,
    /// A step was still waiting for confirmation.
    AwaitingConfirmation,
    /// A step was delivered without a confirmed effect.
    InFlightUnknown,
    /// The turn stopped before its planned steps completed.
    Interrupted,
}

impl ReplayPendingState {
    /// Project the live session state onto replay pending-state vocabulary.
    #[must_use]
    pub fn from_session_state(state: SessionState) -> Self {
        match state {
            SessionState::Ready | SessionState::Listening | SessionState::Paused => Self::None,
            SessionState::Reviewing => Self::AwaitingConfirmation,
            SessionState::Running | SessionState::Editing => Self::InFlightUnknown,
            SessionState::Terminated => Self::Interrupted,
        }
    }

    /// Derive pending state from the last step a recorded trace contains.
    #[must_use]
    pub fn from_steps(steps: &[HistoryStep]) -> Self {
        let Some(last) = steps.last() else {
            return Self::None;
        };
        match last.disposition {
            HistoryDisposition::Verified => Self::None,
            HistoryDisposition::Planned => Self::AwaitingConfirmation,
            HistoryDisposition::Executed | HistoryDisposition::AppliedUnverified => {
                Self::InFlightUnknown
            }
            HistoryDisposition::Blocked
            | HistoryDisposition::Cancelled
            | HistoryDisposition::Failed => Self::Interrupted,
        }
    }
}

/// Number of leading steps that were delivered to the desktop.
///
/// Dispositions that never reached the desktop stop the prefix even when later
/// steps in the record still carry a disposition of their own.
#[must_use]
pub fn delivered_prefix_for(steps: &[HistoryStep]) -> u32 {
    let prefix = steps
        .iter()
        .take_while(|step| {
            matches!(
                step.disposition,
                HistoryDisposition::Executed
                    | HistoryDisposition::Verified
                    | HistoryDisposition::AppliedUnverified
            )
        })
        .count();
    u32::try_from(prefix).unwrap_or(u32::MAX)
}

/// Enriched metadata for one recorded replay trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayTraceMetadata {
    pub session_id: Uuid,
    /// Frame the replayed trace was observed from, when known.
    pub frame_id: Option<u64>,
    /// Count of leading steps that were delivered before the trace ended.
    pub delivered_prefix: u32,
    pub pending_state: ReplayPendingState,
    pub steps: Vec<HistoryStep>,
}

impl ReplayTraceMetadata {
    /// Assemble metadata from explicit values.
    #[must_use]
    pub fn new(
        session_id: Uuid,
        frame_id: Option<u64>,
        delivered_prefix: u32,
        pending_state: ReplayPendingState,
        steps: Vec<HistoryStep>,
    ) -> Self {
        Self {
            session_id,
            frame_id,
            delivered_prefix,
            pending_state,
            steps,
        }
    }

    /// Assemble metadata, deriving the delivered prefix and pending state from
    /// the recorded steps.
    #[must_use]
    pub fn derive(session_id: Uuid, frame_id: Option<u64>, steps: Vec<HistoryStep>) -> Self {
        let delivered_prefix = delivered_prefix_for(&steps);
        let pending_state = ReplayPendingState::from_steps(&steps);
        Self {
            session_id,
            frame_id,
            delivered_prefix,
            pending_state,
            steps,
        }
    }

    /// Number of recorded steps.
    #[must_use]
    pub fn step_count(&self) -> usize {
        self.steps.len()
    }

    /// Rebuild the validated step handle expected by the overlay renderer.
    pub fn history_steps(&self) -> Result<HistorySteps, ReplayError> {
        HistorySteps::try_from(self.steps.clone())
            .map_err(|reason| ReplayError::InvalidTrace(reason.to_owned()))
    }
}

/// Errors returned by the read-only replay path and continuation guard.
#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("No recorded history was found for this session")]
    HistoryNotFound,
    #[error("The session is busy and cannot replay history")]
    SessionBusy { state: SessionState },
    #[error("Continuing after replay requires a fresh observation")]
    FreshObservationRequired {
        session_id: Uuid,
        replay_source_frame_id: Option<u64>,
        presented_observation_id: Option<u64>,
    },
    #[error("Replay trace is invalid: {0}")]
    InvalidTrace(String),
    #[error("Replay overlay unavailable: {0}")]
    OverlayUnavailable(String),
    #[error("Replay ledger failed: {0}")]
    Ledger(#[source] io::Error),
    #[error("B1 evidence storage failed: {0}")]
    Evidence(#[source] io::Error),
}

impl ReplayError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::HistoryNotFound => "history_not_found",
            Self::SessionBusy { .. } => "session_busy",
            Self::FreshObservationRequired { .. } => "fresh_observation_required",
            Self::InvalidTrace(_) => "invalid_trace",
            Self::OverlayUnavailable(_) => "replay_unavailable",
            Self::Ledger(_) => "history_unavailable",
            Self::Evidence(_) => "evidence_unavailable",
        }
    }
}

impl From<io::Error> for ReplayError {
    fn from(error: io::Error) -> Self {
        Self::Ledger(error)
    }
}

/// A replay plan is always read-only and always requires a fresh observation
/// before the task can continue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyReplayPlan {
    metadata: ReplayTraceMetadata,
    requires_fresh_observation_to_continue: bool,
    write_authority_granted: bool,
    replay_completed_at_ms: u64,
}

impl ReadOnlyReplayPlan {
    /// Build a plan from the ledger lookup plus caller-supplied trace context.
    ///
    /// The ledger record itself is authoritative for the recorded timestamp
    /// (and therefore the guard's completion baseline). A caller-supplied
    /// `frame_id` can only raise the source-frame floor; it never lowers the
    /// timestamp barrier or replaces the recorded trace identity.
    pub fn from_ledger(
        ledger: &JsonlLedger,
        session_id: Uuid,
        timestamp_ms: Option<u64>,
        frame_id: Option<u64>,
        delivered_prefix: Option<u32>,
        pending_state: Option<ReplayPendingState>,
    ) -> Result<Self, ReplayError> {
        let record = ledger
            .find_history_record_at(session_id, timestamp_ms)
            .map_err(ReplayError::Ledger)?
            .ok_or(ReplayError::HistoryNotFound)?;
        let recorded_at_ms = record.timestamp_ms;
        let steps = record.steps.steps().to_vec();
        let _ = (delivered_prefix, pending_state);
        let delivered_prefix = delivered_prefix_for(&steps);
        let pending_state = ReplayPendingState::from_steps(&steps);
        let replay_source_frame_id = frame_id.filter(|id| *id > 0);
        Ok(Self {
            metadata: ReplayTraceMetadata::new(
                record.session_id,
                replay_source_frame_id,
                delivered_prefix,
                pending_state,
                steps,
            ),
            requires_fresh_observation_to_continue: true,
            write_authority_granted: false,
            replay_completed_at_ms: recorded_at_ms,
        })
    }

    /// Wrap validated metadata. The read-only invariants are fixed here and
    /// cannot be supplied by callers.
    #[must_use]
    pub fn from_metadata(metadata: ReplayTraceMetadata) -> Self {
        Self {
            metadata,
            requires_fresh_observation_to_continue: true,
            write_authority_granted: false,
            replay_completed_at_ms: 0,
        }
    }

    /// Recorded baseline (wall-clock ms) that fresh observations must follow.
    #[must_use]
    pub fn replay_completed_at_ms(&self) -> u64 {
        self.replay_completed_at_ms
    }

    /// Raise the completion baseline when the visual replay finishes later.
    #[must_use]
    pub fn finish_at(mut self, completed_at_ms: u64) -> Self {
        self.replay_completed_at_ms = self.replay_completed_at_ms.max(completed_at_ms);
        self
    }

    #[must_use]
    pub fn metadata(&self) -> &ReplayTraceMetadata {
        &self.metadata
    }

    #[must_use]
    pub fn into_metadata(self) -> ReplayTraceMetadata {
        self.metadata
    }

    /// Always `true`: a replayed trace never authorizes continuing the task.
    #[must_use]
    pub fn requires_fresh_observation_to_continue(&self) -> bool {
        self.requires_fresh_observation_to_continue
    }

    /// Always `false`: replay never grants input or execution authority.
    #[must_use]
    pub fn write_authority_granted(&self) -> bool {
        self.write_authority_granted
    }

    /// The validated step handle for rendering.
    pub fn history_steps(&self) -> Result<HistorySteps, ReplayError> {
        self.metadata.history_steps()
    }

    /// Guard that enforces re-observation before the task may continue.
    #[must_use]
    pub fn continuation_guard(&self) -> ContinuationGuard {
        ContinuationGuard::new(self.metadata.session_id, self.metadata.frame_id)
            .finish_at(self.replay_completed_at_ms)
    }
}

impl Serialize for ReadOnlyReplayPlan {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct PlanView<'a> {
            session_id: Uuid,
            frame_id: Option<u64>,
            delivered_prefix: u32,
            pending_state: ReplayPendingState,
            step_count: usize,
            steps: &'a [HistoryStep],
            requires_fresh_observation_to_continue: bool,
            write_authority_granted: bool,
            replay_completed_at_ms: u64,
        }
        PlanView {
            session_id: self.metadata.session_id,
            frame_id: self.metadata.frame_id,
            delivered_prefix: self.metadata.delivered_prefix,
            pending_state: self.metadata.pending_state,
            step_count: self.metadata.steps.len(),
            steps: &self.metadata.steps,
            requires_fresh_observation_to_continue: self.requires_fresh_observation_to_continue,
            write_authority_granted: self.write_authority_granted,
            replay_completed_at_ms: self.replay_completed_at_ms,
        }
        .serialize(serializer)
    }
}

/// Observation proof accepted by a continuation guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct FreshObservation {
    pub session_id: Uuid,
    pub observation_id: u64,
    pub replay_source_frame_id: Option<u64>,
    /// Wall-clock milliseconds when the observation was captured.
    #[serde(default)]
    pub observed_at_ms: u64,
}

impl FreshObservation {
    /// Build an observation proof with its capture timestamp.
    #[must_use]
    pub fn new(
        session_id: Uuid,
        observation_id: u64,
        replay_source_frame_id: Option<u64>,
        observed_at_ms: u64,
    ) -> Self {
        Self {
            session_id,
            observation_id,
            replay_source_frame_id,
            observed_at_ms,
        }
    }

    /// Frame identifier carried by this observation proof.
    #[must_use]
    pub fn frame_id(&self) -> u64 {
        self.observation_id
    }
}

/// Enforces that continuing a task after replay presents a newer observation
/// from the same session captured after the replay finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationGuard {
    session_id: Uuid,
    replay_source_frame_id: Option<u64>,
    #[serde(default)]
    replay_completed_at_ms: u64,
}

impl ContinuationGuard {
    #[must_use]
    pub fn new(session_id: Uuid, replay_source_frame_id: Option<u64>) -> Self {
        Self {
            session_id,
            replay_source_frame_id,
            replay_completed_at_ms: 0,
        }
    }

    /// Record when replay finished; observations at or before this instant fail.
    #[must_use]
    pub fn finish_at(mut self, now_ms: u64) -> Self {
        self.replay_completed_at_ms = now_ms;
        self
    }

    #[must_use]
    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    #[must_use]
    pub fn replay_source_frame_id(&self) -> Option<u64> {
        self.replay_source_frame_id
    }

    #[must_use]
    pub fn replay_completed_at_ms(&self) -> u64 {
        self.replay_completed_at_ms
    }

    fn reject(&self, presented_observation_id: Option<u64>) -> ReplayError {
        ReplayError::FreshObservationRequired {
            session_id: self.session_id,
            replay_source_frame_id: self.replay_source_frame_id,
            presented_observation_id,
        }
    }

    /// Authorize continuation only with an observation from the same session
    /// whose frame id is positive (and newer than the replayed source frame
    /// when known) and whose capture time is strictly after replay completed.
    pub fn authorize_continuation(
        &self,
        observation: &FreshObservation,
    ) -> Result<FreshObservation, ReplayError> {
        if observation.session_id != self.session_id {
            return Err(self.reject(Some(observation.observation_id)));
        }
        if observation.frame_id() == 0
            || self
                .replay_source_frame_id
                .is_some_and(|source| observation.frame_id() <= source)
        {
            return Err(self.reject(Some(observation.observation_id)));
        }
        if observation.observed_at_ms <= self.replay_completed_at_ms {
            return Err(self.reject(Some(observation.observation_id)));
        }
        Ok(FreshObservation {
            session_id: self.session_id,
            observation_id: observation.observation_id,
            replay_source_frame_id: self.replay_source_frame_id,
            observed_at_ms: observation.observed_at_ms,
        })
    }

    /// Convenience wrapper over the live status observation id and timestamp.
    pub fn authorize_status(
        &self,
        status: &ControlStatus,
        observed_at_ms: u64,
    ) -> Result<FreshObservation, ReplayError> {
        let session_matches = Uuid::parse_str(&status.session_id)
            .is_ok_and(|session| session == self.session_id);
        if !session_matches {
            return Err(self.reject(status.observation_id));
        }
        let Some(observation_id) = status.observation_id else {
            return Err(self.reject(None));
        };
        self.authorize_continuation(&FreshObservation::new(
            self.session_id,
            observation_id,
            self.replay_source_frame_id,
            observed_at_ms,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ExecutionEpoch;
    use crate::telemetry::history::{HistoryAction, HistoryDescriptor, HistoryVersion};
    use crate::telemetry::{HistoryRecord, TelemetryEvent, TelemetrySink};

    fn step(disposition: HistoryDisposition) -> HistoryStep {
        HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::NonSpatial,
            display_ref: 0,
            offset_ms: 0,
            disposition,
            confirmed: false,
            dry_run: false,
        }
    }

    #[test]
    fn delivered_prefix_stops_at_first_undelivered_step() {
        let steps = vec![
            step(HistoryDisposition::Executed),
            step(HistoryDisposition::Verified),
            step(HistoryDisposition::Blocked),
            step(HistoryDisposition::Executed),
        ];
        assert_eq!(delivered_prefix_for(&steps), 2);
    }

    #[test]
    fn pending_state_derives_from_last_disposition() {
        assert_eq!(
            ReplayPendingState::from_steps(&[step(HistoryDisposition::Planned)]),
            ReplayPendingState::AwaitingConfirmation
        );
        assert_eq!(
            ReplayPendingState::from_steps(&[step(HistoryDisposition::Executed)]),
            ReplayPendingState::InFlightUnknown
        );
        assert_eq!(
            ReplayPendingState::from_steps(&[step(HistoryDisposition::Cancelled)]),
            ReplayPendingState::Interrupted
        );
        assert_eq!(
            ReplayPendingState::from_steps(&[step(HistoryDisposition::Verified)]),
            ReplayPendingState::None
        );
    }

    fn obs(session_id: Uuid, observation_id: u64, observed_at_ms: u64) -> FreshObservation {
        FreshObservation::new(session_id, observation_id, None, observed_at_ms)
    }

    #[test]
    fn continuation_requires_strictly_newer_observation() {
        let session = Uuid::from_u128(7);
        let guard = ContinuationGuard::new(session, Some(41)).finish_at(1_000);
        for id in [41, 40, 0] {
            assert!(matches!(
                guard.authorize_continuation(&obs(session, id, 2_000)),
                Err(ReplayError::FreshObservationRequired { .. })
            ));
        }
        for ts in [0, 999, 1_000] {
            assert!(matches!(
                guard.authorize_continuation(&obs(session, 42, ts)),
                Err(ReplayError::FreshObservationRequired { .. })
            ));
        }
        assert!(matches!(
            guard.authorize_continuation(&obs(Uuid::from_u128(8), 100, 5_000)),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        let fresh = guard
            .authorize_continuation(&obs(session, 42, 1_001))
            .expect("newer observation after replay is accepted");
        assert_eq!(fresh.observation_id, 42);
        assert_eq!(fresh.session_id, session);
        assert_eq!(fresh.replay_source_frame_id, Some(41));
        assert_eq!(fresh.observed_at_ms, 1_001);
    }

    #[test]
    fn continuation_without_source_frame_requires_post_replay_timestamp() {
        let session = Uuid::from_u128(9);
        let guard = ContinuationGuard::new(session, None).finish_at(2_000);
        for ts in [0, 1_999, 2_000] {
            assert!(matches!(
                guard.authorize_continuation(&obs(session, 1, ts)),
                Err(ReplayError::FreshObservationRequired { .. })
            ));
        }
        assert!(matches!(
            guard.authorize_continuation(&obs(Uuid::from_u128(10), 1, 2_001)),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        assert!(matches!(
            guard.authorize_continuation(&obs(session, 0, 2_001)),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        let fresh = guard
            .authorize_continuation(&obs(session, 1, 2_001))
            .expect("positive frame observed after replay is accepted");
        assert_eq!(fresh.replay_source_frame_id, None);
        assert_eq!(fresh.observation_id, 1);
    }

    #[test]
    fn status_authorization_requires_session_frame_and_timestamp() {
        let session = Uuid::from_u128(11);
        let guard = ContinuationGuard::new(session, Some(5)).finish_at(500);
        let status = |id: Option<u64>, session: Uuid| ControlStatus {
            state: SessionState::Listening,
            session_id: session.to_string(),
            generation_id: 1,
            scene_revision: 1,
            observation_id: id,
            next_seq: 1,
            review_id: None,
            execution_epoch: ExecutionEpoch(1),
            grant_owner: None,
        };
        assert!(guard.authorize_status(&status(Some(6), session), 501).is_ok());
        assert!(matches!(
            guard.authorize_status(&status(Some(6), session), 500),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        assert!(matches!(
            guard.authorize_status(&status(Some(5), session), 600),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        assert!(matches!(
            guard.authorize_status(&status(Some(6), Uuid::from_u128(12)), 600),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
        assert!(matches!(
            guard.authorize_status(&status(None, session), 600),
            Err(ReplayError::FreshObservationRequired { .. })
        ));
    }

    #[test]
    fn ledger_plan_derives_baseline_and_ignores_unverified_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = JsonlLedger::new(dir.path().join("telemetry")).expect("ledger");
        let session = Uuid::from_u128(21);
        let steps: HistorySteps = vec![step(HistoryDisposition::Executed)]
            .try_into()
            .expect("steps");
        ledger
            .record(TelemetryEvent::History(HistoryRecord {
                timestamp_ms: 9_000,
                session_id: session,
                generation_id: 3,
                turn_id: 4,
                state: SessionState::Ready,
                elapsed_ms: 12,
                steps,
            }))
            .expect("record history");
        let plan = ReadOnlyReplayPlan::from_ledger(
            &ledger,
            session,
            None,
            None,
            Some(99),
            Some(ReplayPendingState::Interrupted),
        )
        .expect("plan derives from ledger record");
        assert_eq!(plan.replay_completed_at_ms(), 9_000);
        assert_eq!(plan.metadata().delivered_prefix, 1);
        assert_eq!(plan.metadata().pending_state, ReplayPendingState::InFlightUnknown);
        assert_eq!(plan.metadata().frame_id, None);
        let guard = plan.continuation_guard();
        assert_eq!(guard.replay_completed_at_ms(), 9_000);
        assert_eq!(guard.replay_source_frame_id(), None);
        assert!(guard.authorize_continuation(&obs(session, 1, 9_000)).is_err());
        assert!(guard.authorize_continuation(&obs(session, 1, 9_001)).is_ok());

        let with_frame = ReadOnlyReplayPlan::from_ledger(
            &ledger,
            session,
            Some(9_000),
            Some(41),
            None,
            None,
        )
        .expect("plan with source frame");
        assert_eq!(with_frame.metadata().frame_id, Some(41));
        let guard = with_frame.continuation_guard();
        assert!(guard.authorize_continuation(&obs(session, 41, 9_001)).is_err());
        assert!(guard.authorize_continuation(&obs(session, 42, 9_000)).is_err());
        assert!(guard.authorize_continuation(&obs(session, 42, 9_001)).is_ok());
        let raised = with_frame.finish_at(10_000).continuation_guard();
        assert_eq!(raised.replay_completed_at_ms(), 10_000);
        assert!(raised.authorize_continuation(&obs(session, 42, 9_999)).is_err());
        assert!(raised.authorize_continuation(&obs(session, 42, 10_001)).is_ok());
    }

    #[test]
    fn plans_never_grant_write_authority() {
        let metadata = ReplayTraceMetadata::derive(Uuid::nil(), Some(7), vec![step(HistoryDisposition::Verified)]);
        let plan = ReadOnlyReplayPlan::from_metadata(metadata);
        assert!(plan.requires_fresh_observation_to_continue());
        assert!(!plan.write_authority_granted());
        let json = serde_json::to_value(&plan).expect("plan serializes");
        assert_eq!(json["write_authority_granted"], false);
        assert_eq!(json["requires_fresh_observation_to_continue"], true);
    }
}
