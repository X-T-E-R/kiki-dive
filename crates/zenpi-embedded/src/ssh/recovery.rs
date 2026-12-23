//! Deterministic SSH disconnect and local-restart scene recovery engine.
//!
//! Given a validated [`SessionRecoverySnapshot`] (or [`SceneCheckpoint`]),
//! generates idempotent reattach plans that:
//! - Restore L1/L2 workspace identity, active CWD, and `BentoLayoutSpec` v1 mode.
//! - Reattach live remote durable PTY sessions with bounded `512 KiB` ring tail
//!   replay without spawning duplicate shells.
//! - Emit `{"type":"resume","from_sequence":N}` commands for every headless
//!   `zenpi` worker cursor while enforcing strict replay deduplication via
//!   [`SeenSequenceTracker`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::synergy::SessionRecoverySnapshot;
use crate::synergy::bento::{BentoError, BentoLayoutSpec, PageViewMode};
use crate::synergy::durable::{
    HeadlessEventSeq, MAX_RING_BYTES, SceneCheckpoint, is_retired_goal_cursor_key,
};

use super::MAX_PATH_BYTES;

/// Hard upper bound on replayed PTY scrollback tail (`512 KiB`).
pub const MAX_RING_TAIL_BYTES: usize = MAX_RING_BYTES;
/// Maximum PTY sessions accepted in a single recovery plan.
pub const MAX_RECOVERY_PTYS: usize = 256;
/// Maximum headless agent streams accepted in a single recovery plan.
pub const MAX_RECOVERY_AGENTS: usize = 256;
/// Maximum active CWD byte length accepted in a recovery snapshot.
pub const MAX_CWD_BYTES: usize = MAX_PATH_BYTES;

/// Errors returned when validating recovery inputs or generating plans.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RecoveryError {
    #[error("invalid recovery snapshot: {0}")]
    InvalidSnapshot(String),
    #[error(transparent)]
    InvalidLayout(#[from] BentoError),
    #[error("invalid identifier for `{field}`: {reason}")]
    InvalidIdentifier { field: &'static str, reason: String },
    #[error("invalid cwd: {0}")]
    InvalidCwd(String),
    #[error("recovery snapshot exceeds limit: {0}")]
    LimitExceeded(String),
    #[error("JSON serialization error: {0}")]
    Json(String),
}

/// Strict contiguous advancement decision returned by
/// [`SeenSequenceTracker::accept_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceDecision {
    /// Event matches the exact next expected sequence (`last_applied + 1`, or
    /// the initial expected start sequence); watermark was advanced.
    Apply,
    /// Event was already applied (`seq <= last_applied`); ignore safely without
    /// re-running any tool or modifying the watermark.
    Duplicate,
    /// Non-contiguous jump detected (`seq > expected`). Watermark is NOT
    /// advanced past missing events; caller must request the missing suffix
    /// starting at `expected` (or an authoritative snapshot).
    Gap { expected: u64, observed: u64 },
}

impl SequenceDecision {
    pub const fn should_apply(self) -> bool {
        matches!(self, Self::Apply)
    }

    pub const fn is_duplicate(self) -> bool {
        matches!(self, Self::Duplicate)
    }

    pub const fn is_gap(self) -> bool {
        matches!(self, Self::Gap { .. })
    }
}

/// Strict contiguous per-agent sequence guard enforcing:
/// - `seq <= last_applied` -> [`SequenceDecision::Duplicate`]
/// - `seq == last_applied + 1` (or initial expected start) -> [`SequenceDecision::Apply`]
/// - `seq > expected` -> [`SequenceDecision::Gap`] without advancing watermark.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenSequenceTracker {
    last_applied: BTreeMap<String, u64>,
    expected_start: BTreeMap<String, u64>,
}

impl SeenSequenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_watermarks(watermarks: &BTreeMap<String, u64>) -> Self {
        Self {
            last_applied: watermarks.clone(),
            expected_start: BTreeMap::new(),
        }
    }

    /// Configure the expected initial sequence for an unseen stream (default `0`).
    pub fn set_expected_start(&mut self, agent_id: impl Into<String>, start_seq: u64) {
        self.expected_start.insert(agent_id.into(), start_seq);
    }

    /// Monotonically seed an agent's last applied sequence watermark.
    /// Never regresses an existing higher watermark.
    pub fn seed_watermark(&mut self, agent_id: impl Into<String>, last_applied_seq: u64) {
        self.last_applied
            .entry(agent_id.into())
            .and_modify(|current| *current = (*current).max(last_applied_seq))
            .or_insert(last_applied_seq);
    }

    /// Advance the watermark monotonically after applying an authoritative
    /// full-state snapshot covering up through `snapshot_seq`.
    pub fn apply_authoritative_snapshot(&mut self, agent_id: impl Into<String>, snapshot_seq: u64) {
        self.seed_watermark(agent_id, snapshot_seq);
    }

    pub fn last_applied(&self, agent_id: &str) -> Option<u64> {
        self.last_applied.get(agent_id).copied()
    }

    /// Return the exact next expected sequence (`last_applied + 1`), or `None`
    /// if `last_applied == u64::MAX`.
    pub fn checked_next_from_sequence(&self, agent_id: &str) -> Option<u64> {
        match self.last_applied.get(agent_id) {
            Some(&last) => last.checked_add(1),
            None => Some(self.expected_start.get(agent_id).copied().unwrap_or(0)),
        }
    }

    /// Return the first unseen sequence cursor (`last_applied + 1`, or initial
    /// expected start sequence `0` if unseen).
    pub fn next_from_sequence(&self, agent_id: &str) -> u64 {
        match self.last_applied.get(agent_id) {
            Some(&last) => last.saturating_add(1),
            None => self.expected_start.get(agent_id).copied().unwrap_or(0),
        }
    }

    /// Enforce strict contiguous sequence advancement:
    /// - `seq <= last_applied` => [`SequenceDecision::Duplicate`]
    /// - `seq == expected` => [`SequenceDecision::Apply`] (watermark advances)
    /// - `seq > expected` => [`SequenceDecision::Gap`] (watermark unchanged)
    pub fn accept_event(&mut self, agent_id: &str, seq: u64) -> SequenceDecision {
        if let Some(last) = self.last_applied.get_mut(agent_id) {
            if seq <= *last {
                return SequenceDecision::Duplicate;
            }
            match last.checked_add(1) {
                Some(expected) if seq == expected => {
                    *last = seq;
                    SequenceDecision::Apply
                }
                Some(expected) => SequenceDecision::Gap {
                    expected,
                    observed: seq,
                },
                None => SequenceDecision::Duplicate,
            }
        } else {
            let expected = self.expected_start.get(agent_id).copied().unwrap_or(0);
            if seq < expected {
                SequenceDecision::Duplicate
            } else if seq == expected {
                self.last_applied.insert(agent_id.to_owned(), seq);
                SequenceDecision::Apply
            } else {
                SequenceDecision::Gap {
                    expected,
                    observed: seq,
                }
            }
        }
    }

    pub fn watermarks(&self) -> &BTreeMap<String, u64> {
        &self.last_applied
    }
}

/// Wire command matching `zenpi`'s headless JSONL resume contract:
/// `{"type":"resume","from_sequence":N}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadlessResumeCommand {
    #[serde(rename = "type")]
    pub kind: String,
    pub from_sequence: u64,
}

impl HeadlessResumeCommand {
    pub fn new(from_sequence: u64) -> Self {
        Self {
            kind: "resume".to_owned(),
            from_sequence,
        }
    }

    pub fn to_json(&self) -> Result<String, RecoveryError> {
        serde_json::to_string(self).map_err(|err| RecoveryError::Json(err.to_string()))
    }
}

/// Planned workspace/page/layout restoration step.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceRestore {
    pub workspace_id: String,
    pub page_id: String,
    pub host_id: Option<String>,
    pub cwd: String,
    pub mode: PageViewMode,
    pub layout: BentoLayoutSpec,
}

/// Planned PTY reattach (or respawn if dead) with bounded `512 KiB` ring tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyReattachAction {
    pub pty_id: String,
    /// `false` when the remote durable PTY is alive (reattach, no duplicate shell).
    pub spawn_new_shell: bool,
    pub ring_tail: Vec<u8>,
    pub truncated: bool,
    pub dropped_bytes: usize,
}

/// Planned headless agent stream resumption command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResumeAction {
    pub agent_id: String,
    pub last_applied_seq: u64,
    pub from_sequence: u64,
    pub command: HeadlessResumeCommand,
    pub command_json: String,
}

/// Complete deterministic recovery plan derived from a snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryPlan {
    pub workspace: WorkspaceRestore,
    pub pty_actions: Vec<PtyReattachAction>,
    pub agent_resumes: Vec<AgentResumeAction>,
    pub updated_ms: u64,
}

/// Transport-agnostic execution port applying a [`RecoveryPlan`].
pub trait RecoveryExecutor: Send {
    fn restore_workspace(&mut self, workspace: &WorkspaceRestore) -> Result<(), String>;
    fn reattach_pty(&mut self, pty_id: &str, replay_tail: &[u8]) -> Result<(), String>;
    fn spawn_pty(&mut self, pty_id: &str, cwd: &str, replay_tail: &[u8]) -> Result<(), String>;
    fn send_headless_resume(&mut self, agent_id: &str, command_json: &str) -> Result<(), String>;
}

/// Outcome report emitted by [`SceneRestorer::execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub workspace_restored: bool,
    pub reattached_ptys: Vec<String>,
    pub spawned_ptys: Vec<String>,
    pub resumed_agents: Vec<(String, u64)>,
    pub truncated_tails: Vec<String>,
    pub dedup_watermarks: BTreeMap<String, u64>,
    pub errors: Vec<String>,
}

impl RecoveryOutcome {
    pub fn is_clean(&self) -> bool {
        self.workspace_restored && self.errors.is_empty()
    }
}

/// Deterministic scene recovery planner/executor with replay deduplication.
#[derive(Debug, Clone, Default)]
pub struct SceneRestorer {
    tracker: SeenSequenceTracker,
}

impl SceneRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_tracker(tracker: SeenSequenceTracker) -> Self {
        Self { tracker }
    }

    pub fn tracker(&self) -> &SeenSequenceTracker {
        &self.tracker
    }

    pub fn tracker_mut(&mut self) -> &mut SeenSequenceTracker {
        &mut self.tracker
    }

    /// Classify a replayed headless event against the strict contiguous sequence
    /// watermark (`Apply`, `Duplicate`, or `Gap { expected, observed }`).
    pub fn filter_replayed_event(&mut self, agent_id: &str, seq: u64) -> SequenceDecision {
        self.tracker.accept_event(agent_id, seq)
    }

    /// Build a canonical `{"type":"resume","from_sequence":expected}` command
    /// to recover the missing suffix reported by [`SequenceDecision::Gap`].
    pub fn resume_command_for_gap(
        expected: u64,
    ) -> Result<(HeadlessResumeCommand, String), RecoveryError> {
        let command = HeadlessResumeCommand::new(expected);
        let json = command.to_json()?;
        Ok((command, json))
    }

    /// Validate `snapshot` fail-closed and generate an idempotent [`RecoveryPlan`].
    pub fn plan(
        &self,
        snapshot: &SessionRecoverySnapshot,
        alive_ptys: &BTreeSet<String>,
    ) -> Result<RecoveryPlan, RecoveryError> {
        snapshot.validate()?;
        validate_identifier(&snapshot.workspace_id, "workspace_id")?;
        validate_identifier(&snapshot.page_id, "page_id")?;
        if let Some(host_id) = &snapshot.host_id {
            validate_identifier(host_id, "host_id")?;
        }
        validate_cwd(&snapshot.cwd)?;

        if snapshot.pty_ids.len() > MAX_RECOVERY_PTYS {
            return Err(RecoveryError::LimitExceeded(format!(
                "pty count {} exceeds maximum {MAX_RECOVERY_PTYS}",
                snapshot.pty_ids.len()
            )));
        }
        if snapshot.headless_sequences.len() > MAX_RECOVERY_AGENTS {
            return Err(RecoveryError::LimitExceeded(format!(
                "headless agent count {} exceeds maximum {MAX_RECOVERY_AGENTS}",
                snapshot.headless_sequences.len()
            )));
        }

        let mut seen_ptys = BTreeSet::new();
        let mut pty_actions = Vec::with_capacity(snapshot.pty_ids.len());
        for pty_id in &snapshot.pty_ids {
            validate_identifier(pty_id, "pty_id")?;
            if !seen_ptys.insert(pty_id.as_str()) {
                return Err(RecoveryError::InvalidSnapshot(format!(
                    "duplicate pty_id `{pty_id}`"
                )));
            }
            let (ring_tail, dropped_bytes) = match snapshot.scrollback_tail.get(pty_id) {
                Some(tail) => truncate_utf8_tail(tail, MAX_RING_TAIL_BYTES),
                None => (Vec::new(), 0),
            };
            pty_actions.push(PtyReattachAction {
                pty_id: pty_id.clone(),
                spawn_new_shell: !alive_ptys.contains(pty_id),
                ring_tail,
                truncated: dropped_bytes > 0,
                dropped_bytes,
            });
        }

        let mut agent_resumes = Vec::with_capacity(snapshot.headless_sequences.len());
        for (agent_id, &snapshot_last_seq) in &snapshot.headless_sequences {
            if is_retired_goal_cursor_key(agent_id) {
                continue;
            }
            validate_identifier(agent_id, "agent_id")?;
            let last_applied_seq = self
                .tracker
                .last_applied(agent_id)
                .map_or(snapshot_last_seq, |current| current.max(snapshot_last_seq));
            let from_sequence = HeadlessEventSeq::new(last_applied_seq)
                .next_from_sequence()
                .ok_or_else(|| {
                    RecoveryError::InvalidSnapshot(format!(
                        "sequence cursor overflow for agent `{agent_id}`"
                    ))
                })?;
            let command = HeadlessResumeCommand::new(from_sequence);
            let command_json = command.to_json()?;
            agent_resumes.push(AgentResumeAction {
                agent_id: agent_id.clone(),
                last_applied_seq,
                from_sequence,
                command,
                command_json,
            });
        }

        Ok(RecoveryPlan {
            workspace: WorkspaceRestore {
                workspace_id: snapshot.workspace_id.clone(),
                page_id: snapshot.page_id.clone(),
                host_id: snapshot.host_id.clone(),
                cwd: snapshot.cwd.clone(),
                mode: snapshot.layout.mode,
                layout: snapshot.layout.clone(),
            },
            pty_actions,
            agent_resumes,
            updated_ms: snapshot.updated_ms,
        })
    }

    /// Build a [`RecoveryPlan`] directly from a durable [`SceneCheckpoint`],
    /// projecting ONLY [`SceneCheckpoint::live_headless_cursors`] so retired
    /// `goal:<target>` keys never produce agent resume actions.
    pub fn plan_from_checkpoint(
        &self,
        checkpoint: &SceneCheckpoint,
        host_id: Option<String>,
        scrollback_tail: &BTreeMap<String, String>,
        alive_ptys: &BTreeSet<String>,
    ) -> Result<RecoveryPlan, RecoveryError> {
        checkpoint
            .validate()
            .map_err(|err| RecoveryError::InvalidSnapshot(err.to_string()))?;
        let mut snapshot = checkpoint.to_recovery_snapshot().ok_or_else(|| {
            RecoveryError::InvalidSnapshot("checkpoint missing active workspace or page".to_owned())
        })?;
        snapshot.host_id = host_id;
        snapshot.scrollback_tail = scrollback_tail.clone();
        snapshot.headless_sequences = checkpoint
            .live_headless_cursors()
            .into_iter()
            .map(|(agent_id, seq)| (agent_id, seq.as_u64()))
            .collect();
        self.plan(&snapshot, alive_ptys)
    }

    /// Apply `plan` through `executor` and monotonically seed dedup watermarks.
    pub fn execute(
        &mut self,
        plan: &RecoveryPlan,
        executor: &mut dyn RecoveryExecutor,
    ) -> RecoveryOutcome {
        let mut errors = Vec::new();
        let workspace_restored = match executor.restore_workspace(&plan.workspace) {
            Ok(()) => true,
            Err(err) => {
                errors.push(format!("workspace restore failed: {err}"));
                false
            }
        };

        let mut reattached_ptys = Vec::new();
        let mut spawned_ptys = Vec::new();
        let mut truncated_tails = Vec::new();
        for pty in &plan.pty_actions {
            if pty.truncated {
                truncated_tails.push(pty.pty_id.clone());
            }
            if !pty.spawn_new_shell {
                match executor.reattach_pty(&pty.pty_id, &pty.ring_tail) {
                    Ok(()) => reattached_ptys.push(pty.pty_id.clone()),
                    Err(err) => errors.push(format!("pty reattach `{}` failed: {err}", pty.pty_id)),
                }
            } else {
                match executor.spawn_pty(&pty.pty_id, &plan.workspace.cwd, &pty.ring_tail) {
                    Ok(()) => spawned_ptys.push(pty.pty_id.clone()),
                    Err(err) => errors.push(format!("pty spawn `{}` failed: {err}", pty.pty_id)),
                }
            }
        }

        let mut resumed_agents = Vec::new();
        for agent in &plan.agent_resumes {
            self.tracker
                .seed_watermark(agent.agent_id.clone(), agent.last_applied_seq);
            match executor.send_headless_resume(&agent.agent_id, &agent.command_json) {
                Ok(()) => resumed_agents.push((agent.agent_id.clone(), agent.from_sequence)),
                Err(err) => {
                    errors.push(format!("agent resume `{}` failed: {err}", agent.agent_id));
                }
            }
        }

        RecoveryOutcome {
            workspace_restored,
            reattached_ptys,
            spawned_ptys,
            resumed_agents,
            truncated_tails,
            dedup_watermarks: self.tracker.watermarks().clone(),
            errors,
        }
    }
}

/// Retain at most the newest `cap` bytes of `text` aligned on a UTF-8 boundary.
pub fn truncate_utf8_tail(text: &str, cap: usize) -> (Vec<u8>, usize) {
    let bytes = text.as_bytes();
    if bytes.len() <= cap {
        return (bytes.to_vec(), 0);
    }
    let mut start = bytes.len() - cap;
    while start < bytes.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (bytes[start..].to_vec(), start)
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), RecoveryError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(RecoveryError::InvalidIdentifier {
            field,
            reason: "must be non-empty and free of control characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_cwd(cwd: &str) -> Result<(), RecoveryError> {
    if cwd.is_empty() || cwd.len() > MAX_CWD_BYTES || cwd.chars().any(char::is_control) {
        return Err(RecoveryError::InvalidCwd(
            "cwd must be non-empty, <= 4096 bytes, and free of control characters".to_owned(),
        ));
    }
    Ok(())
}
