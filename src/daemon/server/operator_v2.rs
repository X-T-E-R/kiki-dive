use super::jobs::{
    ActiveOperatorJob, DomainGrantGuard, JobProgress, LaunchDomains, LaunchingOperatorJob,
    OPERATOR_CLEANUP_GRACE, RECENT_JOBS,
};
use super::*;
use crate::daemon::operator::{
    ActionDeliveryStatus, DeliverySnapshotSlot, OperatorDeliverySnapshot,
};
use crate::daemon::operator_store::{EnqueueOutcome, SubmissionReservation};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

pub(super) enum LaunchTurnError {
    Failure(Failure),
    Ipc { code: String, message: String },
    CancelledDuringLaunch(OperatorCancelReason),
}

/// Terminal outcome broadcast to concurrent duplicate callers sharing the same `submission_id`
/// while the owning submission is resolving targets before turn creation (R4-01).
#[derive(Clone)]
pub(super) enum InFlightSubmissionOutcome {
    Ack(OperatorRunAck),
    Error { code: String, message: String },
    Busy(GrantOwner),
    Invalid(&'static str),
}

impl InFlightSubmissionOutcome {
    fn from_response(res: &Response) -> Self {
        match res {
            Ok(IpcResponse::OperatorRunV2(ack)) => Self::Ack(ack.clone()),
            Ok(IpcResponse::Error { code, message }) => Self::Error {
                code: code.clone(),
                message: message.clone(),
            },
            Ok(_) => Self::Error {
                code: "internal_error".into(),
                message: "unexpected response variant from operator_run_v2".into(),
            },
            Err(Failure::Busy(owner)) => Self::Busy(*owner),
            Err(Failure::Invalid(code)) => Self::Invalid(code),
        }
    }

    fn into_response(self) -> Response {
        match self {
            Self::Ack(ack) => Ok(IpcResponse::OperatorRunV2(ack)),
            Self::Error { code, message } => Ok(IpcResponse::Error { code, message }),
            Self::Busy(owner) => Err(Failure::Busy(owner)),
            Self::Invalid(code) => Err(Failure::Invalid(code)),
        }
    }
}

pub(super) struct InFlightSubmissionEntry {
    pub fingerprint: String,
    pub outcome: watch::Sender<Option<InFlightSubmissionOutcome>>,
}

struct InFlightSubmissionGuard {
    server: DaemonServer,
    submission_id: Uuid,
    tx: watch::Sender<Option<InFlightSubmissionOutcome>>,
    finished: bool,
}

impl InFlightSubmissionGuard {
    fn finish(mut self, res: &Response) {
        self.finished = true;
        {
            let mut map = self
                .server
                .0
                .inflight_submissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&self.submission_id);
        }
        let _ = self
            .tx
            .send(Some(InFlightSubmissionOutcome::from_response(res)));
    }
}

impl Drop for InFlightSubmissionGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut map = self
                .server
                .0
                .inflight_submissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&self.submission_id);
        }
    }
}

/// In-memory authoritative overlay retained when both SQLite settlement paths fail (R4-02),
/// ensuring hot status, cold status, and `wait` agree immediately even if the database is unwritable.
#[derive(Clone)]
pub(super) struct FailedSettlementRecord {
    pub session_id: Uuid,
    pub receipt: OperatorReceipt,
    pub next_session_state: OperatorSessionState,
    pub pending_input: Option<PendingHumanInput>,
    pub resources: Vec<ResourceReservation>,
}

enum DequeueStepResult {
    Started,
    FailedContinue,
    AbortedStop,
}

fn is_uncertain_steer_error(code: &str) -> bool {
    matches!(
        code,
        "steer_timeout" | "timeout" | "timed_out" | "delivery_unknown" | "unknown"
    )
}

fn contract_fallback_targets(
    contract: &OperatorTaskContract,
    resources: &[ResourceReservation],
) -> Vec<TargetBinding> {
    if let Some(ref surfaces) = contract.surfaces {
        let out: Vec<TargetBinding> = surfaces
            .tiles
            .iter()
            .map(|t| TargetBinding {
                tile: Some(t.id.clone()),
                target: t.tile_ref.clone(),
            })
            .collect();
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(target) = contract
        .target
        .as_ref()
        .and_then(|inner| inner.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        return vec![TargetBinding {
            tile: None,
            target: target.to_owned(),
        }];
    }
    resources
        .iter()
        .map(|r| TargetBinding {
            tile: None,
            target: r.key.to_physical_domain_key().display_label(),
        })
        .collect()
}

fn apply_session_binding_defaults(
    contract: &mut OperatorTaskContract,
    sess: &StoredSessionRecord,
) {
    contract.engine = match sess.engine {
        OperatorEngine::Byok => OperatorEnginePreference::Byok,
        OperatorEngine::Skydive => OperatorEnginePreference::Skydive,
    };
    if contract.provider.is_none() {
        contract.provider = sess.provider.clone();
    }
    if contract.model.is_none() && !sess.model.is_empty() {
        contract.model = Some(sess.model.clone());
    }
    if contract.reasoning_effort.is_none() {
        contract.reasoning_effort = sess.reasoning_effort.clone();
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cleanup_unconfirmed_receipt(
    schema_version: u32,
    task_id: Uuid,
    session_id: Uuid,
    engine: OperatorEngine,
    targets: Vec<TargetBinding>,
    rev: u64,
    summary: String,
    detail: String,
    next_step: String,
    elapsed_ms: u64,
    warning: String,
    binding: Option<BindingReport>,
    delivery_snapshot: OperatorDeliverySnapshot,
) -> OperatorReceipt {
    let actions_planned = delivery_snapshot
        .actions_planned
        .max(delivery_snapshot.action_deliveries.len() as u64);
    let actions_executed = if delivery_snapshot.actions_executed > 0
        || delivery_snapshot.action_deliveries.is_empty()
    {
        delivery_snapshot.actions_executed
    } else {
        delivery_snapshot
            .action_deliveries
            .iter()
            .filter(|d| {
                matches!(
                    d.delivery,
                    ActionDeliveryStatus::DeliveredVerified
                        | ActionDeliveryStatus::DeliveredUnverified
                )
            })
            .count() as u64
    };
    OperatorReceipt {
        schema_version,
        task_id,
        session_id: Some(session_id.to_string()),
        engine,
        targets,
        rev,
        status: OperatorStatus::Failed,
        completed: false,
        verified: false,
        summary,
        verification_evidence: Vec::new(),
        blocker: Some(OperatorBlocker {
            code: "cleanup_unconfirmed".into(),
            detail,
            next_step,
            screenshot_path: None,
        }),
        artifacts: Vec::new(),
        side_finds: Vec::new(),
        actions_planned,
        actions_executed,
        cost_micro_usd: None,
        elapsed_ms,
        warnings: vec![warning],
        binding,
        action_deliveries: delivery_snapshot.action_deliveries,
        has_unknown_delivery: true,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn request_fingerprint(req: &OperatorRunRequest, managed: bool) -> String {
    let mut normalized = req.clone();
    normalized.submission_id = None;
    let payload = serde_json::to_vec(&normalized).unwrap_or_default();
    let mut hasher = Sha256::new();
    if managed {
        hasher.update(b"kiki_managed:");
    }
    hasher.update(payload);
    format!("{:x}", hasher.finalize())
}

fn infer_artifact_mime(kind: ArtifactKind, path: &Path) -> String {
    match kind {
        ArtifactKind::Screenshot => match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("jpg" | "jpeg") => "image/jpeg".to_owned(),
            Some("webp") => "image/webp".to_owned(),
            _ => "image/png".to_owned(),
        },
        ArtifactKind::File | ArtifactKind::Report => match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("json") => "application/json; charset=utf-8".to_owned(),
            Some("md") => "text/markdown; charset=utf-8".to_owned(),
            Some("png") => "image/png".to_owned(),
            Some("jpg" | "jpeg") => "image/jpeg".to_owned(),
            _ => "text/plain; charset=utf-8".to_owned(),
        },
    }
}

fn should_redact_artifact(kind: ArtifactKind, mime: &str) -> bool {
    kind != ArtifactKind::Screenshot && !mime.starts_with("image/")
}

fn build_handoff_summary(
    source_session: Option<&StoredSessionRecord>,
    source_turn: Option<&StoredTurnRecord>,
) -> String {
    let mut lines = Vec::new();
    if let Some(turn) = source_turn {
        lines.push(format!(
            "Handoff from task {} (session {}, state={:?}, rev={}):",
            turn.task_id, turn.session_id, turn.state, turn.rev
        ));
        lines.push(format!("Previous goal: {}", turn.contract.goal));
        if let Some(ref receipt) = turn.receipt {
            lines.push(format!(
                "Previous engine={:?}, status={:?}, completed={}, verified={}",
                receipt.engine, receipt.status, receipt.completed, receipt.verified
            ));
            lines.push(format!("Previous summary: {}", receipt.summary));
            if let Some(ref blocker) = receipt.blocker {
                lines.push(format!(
                    "Previous blocker [{}]: {} (next: {})",
                    blocker.code, blocker.detail, blocker.next_step
                ));
            }
            if receipt.has_unknown_delivery {
                lines.push(
                    "WARNING: Previous turn had uncertain/unknown action deliveries; verify target state before mutating."
                        .to_owned(),
                );
            }
        }
    } else if let Some(sess) = source_session {
        lines.push(format!(
            "Handoff from session {} (engine={:?}, model={}, target={}):",
            sess.session_id, sess.engine, sess.model, sess.target_summary
        ));
        if let Some(ref sum) = sess.last_summary {
            lines.push(format!("Last summary: {sum}"));
        }
    }
    let raw = lines.join("\n");
    kiki_dive_contract::sanitize_preserving_whitespace(&raw, true)
}

fn build_session_continuation_summary(sess: &StoredSessionRecord) -> Option<String> {
    let engine_label = match sess.engine {
        OperatorEngine::Byok => "BYOK",
        OperatorEngine::Skydive => "SkyDive",
    };
    let mut parts = Vec::new();
    parts.push(format!(
        "Continuing {engine_label} session {} on target {} (previous model: {}).",
        sess.session_id, sess.target_summary, sess.model
    ));
    if let Some(ref last) = sess.last_summary {
        parts.push(format!("Previous turn summary: {last}"));
    }
    if let Some(ref receipt) = sess.last_receipt {
        if let Some(ref b) = receipt.blocker {
            parts.push(format!("Previous blocker [{}]: {}", b.code, b.detail));
        }
        if !receipt.verification_evidence.is_empty() {
            let ev: Vec<String> = receipt
                .verification_evidence
                .iter()
                .take(4)
                .map(|e| format!("{:?}: {}", e.result, e.observed))
                .collect();
            parts.push(format!("Previous verification: {}", ev.join("; ")));
        }
        if receipt.has_unknown_delivery {
            parts.push(
                "WARNING: Previous turn had uncertain/unknown action deliveries; verify target state before mutating."
                    .to_owned(),
            );
        }
    }
    let raw = parts.join("\n");
    Some(kiki_dive_contract::sanitize_preserving_whitespace(&raw, true))
}

fn build_journal_resume(
    store: &OperatorStore,
    sess: &StoredSessionRecord,
    context_mode: OperatorContextMode,
) -> Option<OperatorJournalResume> {
    if sess.engine != OperatorEngine::Byok {
        return None;
    }
    let rel_path = sess.journal_rel_path.as_deref()?;
    let journal_session_id = sess.journal_session_id.clone()?;
    Some(OperatorJournalResume {
        path: store.resolve_journal_path(rel_path),
        journal_session_id,
        previous_provider: sess.provider.clone(),
        previous_model: sess.model.clone(),
        previous_reasoning_effort: sess.reasoning_effort.clone(),
        context_mode: Some(context_mode),
    })
}

fn build_followup_contract(
    sess: &StoredSessionRecord,
    message: String,
    inherit_session_binding: bool,
) -> OperatorTaskContract {
    let mut contract = sess.contract_template.clone();
    contract.schema_version = OPERATOR_SCHEMA_VERSION_V2;
    contract.goal = message.clone();
    // Security invariant (blueprint §三): lightweight message follow-ups NEVER inherit Execute write authority
    // and always reset evidence_mode to Metadata (never inheriting screenshot retention).
    contract.mode = match sess.contract_template.mode {
        OperatorMode::Observe => OperatorMode::Observe,
        OperatorMode::ReadOnly | OperatorMode::Execute => OperatorMode::ReadOnly,
    };
    contract.allowed_side_effects.clear();
    contract.evidence_mode = crate::daemon::EvidenceMode::Metadata;
    contract.engine = match sess.engine {
        OperatorEngine::Byok => OperatorEnginePreference::Byok,
        OperatorEngine::Skydive => OperatorEnginePreference::Skydive,
    };
    if inherit_session_binding {
        contract.provider = sess.provider.clone();
        contract.model = if sess.model.is_empty() {
            None
        } else {
            Some(sess.model.clone())
        };
        contract.reasoning_effort = sess.reasoning_effort.clone();
    } else {
        // R4-05: Keep omitted binding fields as `None` while queued so dequeue inherits the
        // latest settled session model/effort instead of drifting back to a stale binding.
        contract.provider = None;
        contract.model = None;
        contract.reasoning_effort = None;
    }
    contract.resume_from = None;
    contract.acceptance_criteria = if let Some(ref surfaces) = contract.surfaces
        && surfaces.tiles.len() > 1
    {
        surfaces
            .tiles
            .iter()
            .enumerate()
            .map(|(idx, tile)| crate::daemon::AcceptanceCriterion {
                id: format!("c{}", idx + 1),
                description: message.clone(),
                tile: Some(tile.id.clone()),
                when: crate::daemon::CriterionWhen::Final,
                check: None,
                wait_for: None,
            })
            .collect()
    } else {
        vec![crate::daemon::AcceptanceCriterion {
            id: "c1".into(),
            description: message,
            tile: None,
            when: crate::daemon::CriterionWhen::Final,
            check: None,
            wait_for: None,
        }]
    };
    contract.context_mode = Some(OperatorContextMode::Direct);
    contract
}

impl DaemonServer {
    /// Unified internal turn launcher shared by v1 `OperatorStart`, v2 `OperatorRunV2`,
    /// and FIFO queued turn auto-dequeue.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn launch_operator_turn<'a>(
        &'a self,
        session_id: Uuid,
        task_id: JobRef,
        parent_task_id: Option<Uuid>,
        contract: OperatorTaskContract,
        resume_journal: Option<OperatorJournalResume>,
        handoff_summary: Option<String>,
        preallocated_queued: bool,
        allow_legacy_v1_busy: bool,
    ) -> futures::future::BoxFuture<'a, Result<TaskView, LaunchTurnError>> {
        self.launch_operator_turn_with_cancel(
            session_id,
            task_id,
            parent_task_id,
            contract,
            resume_journal,
            handoff_summary,
            preallocated_queued,
            allow_legacy_v1_busy,
            None,
            0,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_operator_turn_with_cancel<'a>(
        &'a self,
        session_id: Uuid,
        task_id: JobRef,
        parent_task_id: Option<Uuid>,
        contract: OperatorTaskContract,
        resume_journal: Option<OperatorJournalResume>,
        handoff_summary: Option<String>,
        preallocated_queued: bool,
        allow_legacy_v1_busy: bool,
        pre_registered_cancel: Option<(
            CancellationToken,
            Arc<std::sync::Mutex<Option<OperatorCancelReason>>>,
        )>,
        queued_waited_ms: u64,
        submission: Option<(Uuid, String, DeliveryMode)>,
    ) -> futures::future::BoxFuture<'a, Result<TaskView, LaunchTurnError>> {
        Box::pin(async move {
            let (cancel, cancel_reason) = if let Some(pair) = pre_registered_cancel {
                pair
            } else {
                let cancel = CancellationToken::new();
                let cancel_reason = Arc::new(std::sync::Mutex::new(None));
                let mut ops = self.0.operators.lock().await;
                if ops.active.contains_key(&task_id) || ops.launching.contains_key(&task_id) {
                    return Err(LaunchTurnError::Ipc {
                        code: "task_exists".into(),
                        message: format!("operator task {} already exists", task_id.0),
                    });
                }
                ops.launching.insert(
                    task_id,
                    LaunchingOperatorJob {
                        id: task_id,
                        session_id,
                        cancel: cancel.clone(),
                        cancel_reason: Arc::clone(&cancel_reason),
                        domains: LaunchDomains::Resolving(HashMap::new()),
                        cancelling: false,
                    },
                );
                (cancel, cancel_reason)
            };

            let res = self
                .launch_operator_turn_inner(
                    session_id,
                    task_id,
                    parent_task_id,
                    contract,
                    resume_journal,
                    handoff_summary,
                    preallocated_queued,
                    allow_legacy_v1_busy,
                    cancel,
                    cancel_reason,
                    queued_waited_ms,
                    submission,
                )
                .await;
            if res.is_err() {
                let mut ops = self.0.operators.lock().await;
                ops.launching.remove(&task_id);
            }
            res
        })
    }

    fn check_operator_resources(
        &self,
        contract: &OperatorTaskContract,
        resources: &[ResourceReservation],
    ) -> Result<(), OperatorValidationError> {
        for resource in resources {
            match resource.key {
                OperatorResourceKey::EgoSpace(_) | OperatorResourceKey::EgoShared => {
                    if contract.forbid_standalone_ego {
                        return Err(OperatorValidationError::browser_owned_by_host());
                    }
                }
                _ if resource.access == ResourceAccess::Write && self.attached_device_owner() => {
                    return Err(OperatorValidationError::new(ATTACHED_WRITE, "Send physical writes to the authoritative Device IPC endpoint"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_operator_turn_inner(
        &self,
        session_id: Uuid,
        task_id: JobRef,
        parent_task_id: Option<Uuid>,
        contract: OperatorTaskContract,
        resume_journal: Option<OperatorJournalResume>,
        handoff_summary: Option<String>,
        preallocated_queued: bool,
        allow_legacy_v1_busy: bool,
        cancel: CancellationToken,
        cancel_reason: Arc<std::sync::Mutex<Option<OperatorCancelReason>>>,
        queued_waited_ms: u64,
        submission: Option<(Uuid, String, DeliveryMode)>,
    ) -> Result<TaskView, LaunchTurnError> {
        let started = Instant::now();
        let cancelled_err = || {
            let reason = cancel_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or(OperatorCancelReason::CallerCancelled);
            LaunchTurnError::CancelledDuringLaunch(reason)
        };
        if cancel.is_cancelled() {
            return Err(cancelled_err());
        }
        let Some(runner) = self.0.operator_runner.clone() else {
            return Err(LaunchTurnError::Ipc {
                code: "operator_unavailable".into(),
                message: "Operator runner is not mounted on this daemon instance".into(),
            });
        };
        let store = self
            .operator_store()
            .map_err(|(code, message)| LaunchTurnError::Ipc { code, message })?;

        // Cover preparation, settlement and the gap between consecutive queued turns.
        let turn_lease = self.keep_alive().map_err(|err| LaunchTurnError::Ipc {
            code: "service_unavailable".into(), message: err.to_string(),
        })?;
        let sqlite_resume_turn = contract.resume_from.map(|prev_id| store.load_turn(prev_id))
            .transpose().map_err(|err| LaunchTurnError::Ipc {
                code: err.code.into(), message: err.message,
            })?.flatten();
        let mut contract = contract;
        if let Some(previous) = &sqlite_resume_turn {
            contract.forbid_standalone_ego |= previous.contract.forbid_standalone_ego;
            previous.contract.check_browser_owner(contract.forbid_standalone_ego)
                .map_err(|err| LaunchTurnError::Ipc { code: err.code.into(), message: err.detail })?;
        }
        if let Err(err) = contract.validate() {
            return Err(LaunchTurnError::Ipc {
                code: err.code.into(),
                message: err.detail,
            });
        }

        let config_snapshot = self.in_force().clone();

        // 0. Resolve dynamic resource & tile aliases OUTSIDE daemon concurrency locks while
        // racing against the pre-registered launch cancellation token (R4-04 & R4-08 / D5).
        let resolved_targets = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_err()),
            res = runner.resolve_contract_targets(&contract, &config_snapshot) => {
                res.map_err(|err| LaunchTurnError::Ipc {
                    code: err.code.into(),
                    message: err.message,
                })?
            }
        };
        let resolved_resources = normalize_resource_reservations(resolved_targets.resources);
        self.check_operator_resources(&contract, &resolved_resources)
            .map_err(|err| LaunchTurnError::Ipc { code: err.code.into(), message: err.detail })?;
        let contract = resolved_targets.contract;
        let target_sig = contract.target_signature();
        if cancel.is_cancelled() {
            return Err(cancelled_err());
        }

        // Check SQLite duplicate task_id outside async locks (unless this turn was pre-allocated in queued_turns).
        if !preallocated_queued && store.load_turn(task_id.0).ok().flatten().is_some() {
            return Err(LaunchTurnError::Ipc {
                code: "task_exists".into(),
                message: format!("operator task {} already exists", task_id.0),
            });
        }

        // Fixed lock order: `job` (Uplink) -> `operators` (multi-slot Operator table).
        let uplink_guard = self.0.job.lock().await;
        let mut ops = self.0.operators.lock().await;

        if cancel.is_cancelled()
            || ops
                .launching
                .get(&task_id)
                .is_some_and(|launching| launching.cancelling)
        {
            return Err(cancelled_err());
        }

        // 1. Duplicate task_id check (active or retained memory ring).
        if ops.active.contains_key(&task_id)
            || uplink_guard.as_ref().is_some_and(|j| j.id == task_id)
        {
            return Err(LaunchTurnError::Ipc {
                code: "task_exists".into(),
                message: format!("operator task {} already exists", task_id.0),
            });
        }
        if !preallocated_queued {
            let history = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if history.iter().any(|j| j.id == task_id) {
                return Err(LaunchTurnError::Ipc {
                    code: "task_exists".into(),
                    message: format!("operator task {} already exists", task_id.0),
                });
            }
        }

        // 2. Single authoritative atomic all-or-nothing physical resource arbitration
        // through the shared `DomainArbiter` (covering Core, Uplink, Operators, and divekit-devices).
        let domain_reservations: Vec<divekit_contract::DomainReservation> = resolved_resources
            .iter()
            .map(ResourceReservation::to_domain_reservation)
            .collect();
        let holder_id = format!("operator:{}", task_id.0);
        let write_domains: Vec<divekit_contract::PhysicalDomainKey> = domain_reservations
            .iter()
            .filter(|r| r.access == divekit_contract::DomainAccess::Write)
            .map(|r| r.key.clone())
            .collect();
        // A directory key can still resolve to a different physical route on the second lookup.
        match &ops.launching[&task_id].domains {
            LaunchDomains::Resolving(revoked) => {
                if let Some(reason) = write_domains.iter().find_map(|key| revoked.get(key)) {
                    return Err(LaunchTurnError::CancelledDuringLaunch(*reason));
                }
            }
            LaunchDomains::Queued(epochs) => {
                if epochs.len() != write_domains.len()
                    || epochs.iter().any(|(key, epoch)| {
                        !write_domains.contains(key) || self.0.domain_arbiter.epoch_for(key) != *epoch
                    })
                {
                    return Err(LaunchTurnError::Ipc {
                        code: "write_domain_epoch_changed".into(),
                        message: "Queued write domain or control epoch changed during target resolution".into(),
                    });
                }
            }
        }
        let domain_receipt = self
            .try_acquire_domain_with_reclaim(&holder_id, &domain_reservations)
            .await
            .map_err(|domain_conflicts| {
                if allow_legacy_v1_busy && contract.schema_version == OPERATOR_SCHEMA_VERSION {
                    return LaunchTurnError::Failure(Failure::Busy(GrantOwner::Cli));
                }
                let detail_parts: Vec<String> = domain_conflicts
                    .iter()
                    .map(|c| {
                        format!(
                            "{} (held by {}, reason: {})",
                            c.key.display_label(),
                            c.holder_id,
                            c.reason
                        )
                    })
                    .collect();
                LaunchTurnError::Ipc {
                    code: "resource_busy".into(),
                    message: format!(
                        "conflicting write resources busy (reserved 0 keys): {}",
                        detail_parts.join(", ")
                    ),
                }
            })?;
        let domain_guard = DomainGrantGuard::new(
            domain_receipt.grant_id,
            holder_id,
            write_domains,
            Arc::clone(&self.0.domain_arbiter),
        );

        // 3. Validate `resume_from` if specified (in-memory ring first, then SQLite durable fallback).
        let resume_summary = if let Some(prev_id) = contract.resume_from {
            let prev_ref = JobRef(prev_id);
            if ops.active.contains_key(&prev_ref)
                || uplink_guard.as_ref().is_some_and(|j| j.id == prev_ref)
            {
                return Err(LaunchTurnError::Ipc {
                    code: "task_running".into(),
                    message: format!("cannot resume from still-running task {prev_id}"),
                });
            }
            let mem_summary = {
                let history = self
                    .0
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                history
                    .iter()
                    .find(|j| j.id == prev_ref && j.is_operator)
                    .map(|j| (j.finished, j.resume_summary.clone()))
            };
            let summary = if let Some((finished, summary)) = mem_summary {
                if !finished {
                    return Err(LaunchTurnError::Ipc {
                        code: "task_running".into(),
                        message: format!("previous operator task {prev_id} is still running"),
                    });
                }
                summary.ok_or_else(|| LaunchTurnError::Ipc {
                    code: "resume_unavailable".into(),
                    message: format!("previous operator task {prev_id} has no resume summary"),
                })?
            } else if let Some(turn) = sqlite_resume_turn {
                if turn.state != TaskState::Finished {
                    return Err(LaunchTurnError::Ipc {
                        code: "task_running".into(),
                        message: format!("previous operator task {prev_id} is still running"),
                    });
                }
                let receipt = turn.receipt.ok_or_else(|| LaunchTurnError::Ipc {
                    code: "resume_unavailable".into(),
                    message: format!("previous operator task {prev_id} has no persisted receipt"),
                })?;
                receipt.to_resume_summary(turn.contract.target_signature())
            } else {
                return Err(LaunchTurnError::Ipc {
                    code: "resume_unavailable".into(),
                    message: format!("previous operator task {prev_id} is unavailable"),
                });
            };
            if summary.target_signature != target_sig {
                return Err(LaunchTurnError::Ipc {
                    code: "resume_unavailable".into(),
                    message: format!(
                        "resume_from target mismatch: previous '{}', requested '{}'",
                        summary.target_signature, target_sig
                    ),
                });
            }
            Some(summary)
        } else {
            None
        };

        let run_timeout = Arc::new(std::sync::OnceLock::new());
        let (binding_snapshot, live_binding) = watch::channel(None);
        let fallback_targets = contract_fallback_targets(&contract, &resolved_resources);
        // R4-06 / D-03: Authoritative read-only delivery snapshot slot populated by the runner
        // (e.g. `OperatorActionDeliveryTracker` for both BYOK and SkyDive); zero trace-log inference.
        let delivery_snapshot = DeliverySnapshotSlot::new();
        let persist_warnings: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let server_for_progress = self.clone();
        let progress_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg: String| {
            server_for_progress.record_progress(task_id, msg);
        });

        let store_for_journal = Arc::clone(&store);
        let server_for_journal = self.clone();
        let persist_warnings_for_journal = Arc::clone(&persist_warnings);
        let on_journal_bound: Arc<dyn Fn(std::path::PathBuf, String) + Send + Sync> =
            Arc::new(move |path, jsid| {
                if let Err(err) = store_for_journal.record_journal_binding(session_id, &path, &jsid)
                {
                    tracing::error!(%session_id, %err, "failed to persist operator journal binding");
                    let msg = format!("journal_binding_persist_failed:{}:{}", err.code, err.message);
                    persist_warnings_for_journal
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(msg.clone());
                    server_for_journal.record_progress(task_id, msg);
                }
            });

        let store_for_trace = Arc::clone(&store);
        let server_for_trace = self.clone();
        let trace_sink: Arc<dyn Fn(OperatorTraceEventInput) + Send + Sync> =
            Arc::new(move |ev| {
                match store_for_trace.append_event(session_id, &ev) {
                    Ok(_) => server_for_trace.notify_operator_update(),
                    Err(err) => {
                        tracing::warn!(%session_id, task_id = %ev.task_id, %err, "failed to persist operator trace event");
                    }
                }
            });

        let store_for_art = Arc::clone(&store);
        let persist_warnings_for_art = Arc::clone(&persist_warnings);
        let artifact_sink: Arc<dyn Fn(OperatorArtifactRegistration) + Send + Sync> =
            Arc::new(move |reg| {
                if let Err(err) = store_for_art.register_artifact(&reg) {
                    tracing::warn!(task_id = %reg.task_id, artifact_id = %reg.artifact_id, %err, "failed to persist operator artifact");
                    persist_warnings_for_art
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(format!(
                            "artifact_registration_failed: artifact_id={} artifact_registered=false ({}: {})",
                            reg.artifact_id, err.code, err.message
                        ));
                }
            });

        let ctx = OperatorRunContext {
            task_id,
            session_id: Some(session_id),
            contract: contract.clone(),
            resume_summary,
            resume_journal,
            handoff_summary,
            resolved_resources: resolved_resources.clone(),
            ipc_endpoint: self.ipc_endpoint(),
            config_path: self.0.config.clone(),
            config: config_snapshot.clone(),
            timeout_ms: Arc::clone(&run_timeout),
            binding_snapshot,
            cancel: cancel.clone(),
            cancel_reason: Arc::clone(&cancel_reason),
            progress: progress_cb,
            on_journal_bound: Some(on_journal_bound),
            trace_sink: Some(trace_sink),
            artifact_sink: Some(artifact_sink),
            delivery_snapshot: delivery_snapshot.clone(),
        };

        let prepared = runner.prepare(ctx).map_err(|err| LaunchTurnError::Ipc {
            code: err.code.into(),
            message: err.message,
        })?;
        let base_timeout_ms = prepared.effective_timeout_ms.unwrap_or_else(|| {
            config_snapshot.effective_operator_timeout_ms_for_engine(
                prepared.engine,
                contract.budget.as_ref().and_then(|b| b.timeout_ms),
            )
        });
        let timeout_ms = if queued_waited_ms > 0 && base_timeout_ms > 0 {
            if queued_waited_ms >= base_timeout_ms {
                return Err(LaunchTurnError::Ipc {
                    code: "timeout".into(),
                    message: format!(
                        "Queued turn expired before start after waiting {queued_waited_ms}ms (timeout_ms={base_timeout_ms})."
                    ),
                });
            }
            base_timeout_ms - queued_waited_ms
        } else {
            base_timeout_ms
        };
        run_timeout.set(timeout_ms).expect("supervisor initializes the run timeout once");
        let bound_engine = prepared.engine;
        let binding_report = prepared.binding.clone();
        let schema_version = contract.schema_version;

        // Final check before handing off from `ops.launching` to `ops.active` under the SAME lock.
        if cancel.is_cancelled()
            || ops
                .launching
                .get(&task_id)
                .is_some_and(|launching| launching.cancelling)
        {
            return Err(cancelled_err());
        }

        // Reserve in-memory progress + atomic multi-resource slot.
        {
            let mut history = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if history.len() >= RECENT_JOBS
                && let Some(idx) = history.iter().position(|e| e.finished)
            {
                history.remove(idx);
            }
            history.push_back(JobProgress {
                id: task_id,
                session_id: Some(session_id),
                is_operator: true,
                entries: VecDeque::new(),
                last_seq: 0,
                finished: false,
                state: TaskState::Running,
                rev: 0,
                receipt: None,
                resume_summary: None,
                binding: binding_report.clone(),
                resources: resolved_resources.clone(),
            });
        }

        let finished_token = CancellationToken::new();
        ops.launching.remove(&task_id);
        ops.active.insert(
            task_id,
            ActiveOperatorJob {
                id: task_id,
                session_id,
                steer_sink: prepared.steer_sink,
                cancel: cancel.clone(),
                cancel_reason: Arc::clone(&cancel_reason),
                rev: 0,
                next_reserved_rev: 0,
                submissions: HashMap::new(),
                resources: resolved_resources.clone(),
                domain_guard: Some(domain_guard),
                finished: finished_token,
                cancelling: false,
            },
        );
        ops.session_active.insert(session_id, task_id);
        drop(ops);
        drop(uplink_guard);

        // Persist session + running turn into SQLite OUTSIDE async job locks before spawning supervisor.
        // R4-02: If persistence fails pre-spawn, roll back all in-memory reservations + domain grants
        // and return the real error instead of spawning an unrecoverable phantom run!
        let initial_provider = binding_report
            .as_ref()
            .and_then(|b| b.resolved.provider.as_deref())
            .or(contract.provider.as_deref());
        let initial_model = binding_report
            .as_ref()
            .map(|b| b.resolved.model.as_str())
            .filter(|m| !m.is_empty())
            .or(contract.model.as_deref())
            .unwrap_or("");
        let initial_effort = binding_report
            .as_ref()
            .and_then(|b| b.resolved.reasoning_effort.as_deref())
            .or(contract.reasoning_effort.as_deref());
        let submission_tuple = submission
            .as_ref()
            .map(|(sid, fp, dm)| (*sid, fp.as_str(), *dm));
        if let Err(err) = store.upsert_session_and_start_turn_with_submission(
            session_id,
            task_id.0,
            parent_task_id,
            bound_engine,
            initial_provider,
            initial_model,
            initial_effort,
            &target_sig,
            &contract,
            binding_report.as_ref(),
            &resolved_resources,
            submission_tuple,
        ) {
            tracing::error!(%session_id, task_id = %task_id.0, %err, "failed to persist turn start; rolling back memory reservation without spawning");
            {
                let mut ops = self.0.operators.lock().await;
                ops.active.remove(&task_id);
                if ops.session_active.get(&session_id) == Some(&task_id) {
                    ops.session_active.remove(&session_id);
                }
            }
            {
                let mut history = self
                    .0
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = history.iter().rposition(|e| e.id == task_id && e.is_operator) {
                    history.remove(pos);
                }
            }
            return Err(LaunchTurnError::Ipc {
                code: err.code.into(),
                message: err.message,
            });
        }
        if let Err(err) = store.append_event(
            session_id,
            &OperatorTraceEventInput {
                task_id: task_id.0,
                rev: 0,
                kind: "turn_started".into(),
                summary: format!("Turn started ({:?}): {}", contract.mode, contract.goal),
                tool: None,
                call_id: None,
                target: Some(target_sig.clone()),
                tile: None,
                observation_id: None,
                delivery: None,
                elapsed_ms: None,
                artifact_ids: Vec::new(),
            },
        ) {
            tracing::warn!(%session_id, task_id = %task_id.0, %err, "failed to append turn_started trace event");
        }
        self.notify_operator_update();

        let initial_view = self
            .operator_status_view(task_id, 0, None)
            .map_err(|(code, message)| LaunchTurnError::Ipc { code, message })?;

        let server = self.clone();
        tokio::spawn(async move {
            let _turn_lease = turn_lease;
            let mut run = prepared.run;
            let daemon_cancel = server.0.cancel.clone();
            let deadline = async {
                if timeout_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(deadline);

            let mut cleanup_unconfirmed_quarantine = false;
            let receipt = tokio::select! {
                biased;
                receipt = &mut run => receipt,
                () = &mut deadline => {
                    {
                        let mut guard = cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(OperatorCancelReason::Timeout);
                        }
                    }
                    server.set_operator_cancelling(task_id);
                    cancel.cancel();
                    match tokio::time::timeout(OPERATOR_CLEANUP_GRACE, &mut run).await {
                        Ok(receipt) => receipt,
                        Err(_) => {
                            cleanup_unconfirmed_quarantine = true;
                            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let snapshot = delivery_snapshot.snapshot().unwrap_or_default();
                            build_cleanup_unconfirmed_receipt(
                                schema_version,
                                task_id.0,
                                session_id,
                                bound_engine,
                                fallback_targets.clone(),
                                server.operator_current_rev(task_id),
                                "Operator task timed out and cleanup was not confirmed within grace period.".into(),
                                format!("task exceeded timeout_ms={timeout_ms} and did not confirm cleanup"),
                                "Inspect destination state and active input leases before retrying.".into(),
                                elapsed_ms,
                                "original_stop_reason:timeout".into(),
                                live_binding.borrow().clone().or_else(|| binding_report.clone()),
                                snapshot,
                            )
                        }
                    }
                }
                _ = daemon_cancel.cancelled() => {
                    {
                        let mut guard = cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(OperatorCancelReason::SessionStopped);
                        }
                    }
                    server.set_operator_cancelling(task_id);
                    cancel.cancel();
                    match tokio::time::timeout(OPERATOR_CLEANUP_GRACE, &mut run).await {
                        Ok(receipt) => receipt,
                        Err(_) => {
                            cleanup_unconfirmed_quarantine = true;
                            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let snapshot = delivery_snapshot.snapshot().unwrap_or_default();
                            build_cleanup_unconfirmed_receipt(
                                schema_version,
                                task_id.0,
                                session_id,
                                bound_engine,
                                fallback_targets.clone(),
                                server.operator_current_rev(task_id),
                                "Daemon shutting down before operator cleanup was confirmed.".into(),
                                "daemon shutdown interrupted operator cleanup".into(),
                                "Verify destination state after daemon restart.".into(),
                                elapsed_ms,
                                "original_stop_reason:session_stopped".into(),
                                live_binding.borrow().clone().or_else(|| binding_report.clone()),
                                snapshot,
                            )
                        }
                    }
                }
            };

            // Register any artifacts listed in `receipt.artifacts` OUTSIDE `_session_guard` and off
            // the Tokio worker thread (`spawn_blocking`) so disk I/O + hashing never block session locks.
            // R4-16: Strictly track actual SQLite registration outcomes so receipt.artifacts,
            // verification_evidence.artifact_id, and warnings never claim `artifact_registered=true`
            // or leave unfetchable IDs when registration fails.
            let mut normalized_receipt = receipt;
            let mut missing_artifact_failures: Vec<(String, String)> = Vec::new();
            let mut artifacts_to_reg: Vec<OperatorArtifactRegistration> = Vec::new();
            for (idx, art) in normalized_receipt.artifacts.iter_mut().enumerate() {
                if art.id.trim().is_empty() {
                    art.id = format!("art_{}", idx + 1);
                }
                let p = std::path::PathBuf::from(&art.path);
                if !p.is_file() {
                    missing_artifact_failures.push((
                        art.id.clone(),
                        format!("source file missing on disk: {}", art.path),
                    ));
                    continue;
                }
                let mime = infer_artifact_mime(art.kind, &p);
                let redact_text = should_redact_artifact(art.kind, &mime);
                artifacts_to_reg.push(OperatorArtifactRegistration {
                    artifact_id: art.id.clone(),
                    task_id: task_id.0,
                    session_id: Some(session_id),
                    kind: art.kind,
                    target: art.target.clone(),
                    source_path: p,
                    mime,
                    redact_text,
                    ttl_ms: None,
                });
            }
            let (registered_artifact_ids, mut failed_artifact_regs) = if artifacts_to_reg.is_empty()
            {
                (Vec::new(), Vec::new())
            } else {
                let store_for_reg = Arc::clone(&store);
                tokio::task::spawn_blocking(move || {
                    let mut ids = Vec::new();
                    let mut failures = Vec::new();
                    for reg in artifacts_to_reg {
                        match store_for_reg.register_artifact(&reg) {
                            Ok(()) => ids.push(reg.artifact_id),
                            Err(err) => failures.push((
                                reg.artifact_id,
                                format!("{}: {}", err.code, err.message),
                            )),
                        }
                    }
                    (ids, failures)
                })
                .await
                .unwrap_or_else(|e| {
                    (
                        Vec::new(),
                        vec![("*".to_owned(), format!("artifact registration join error: {e}"))],
                    )
                })
            };
            failed_artifact_regs.extend(missing_artifact_failures);
            let registered_set: HashSet<String> =
                registered_artifact_ids.iter().cloned().collect();
            if !failed_artifact_regs.is_empty() {
                normalized_receipt
                    .artifacts
                    .retain(|art| registered_set.contains(&art.id));
                for ev in &mut normalized_receipt.verification_evidence {
                    if let Some(ref aid) = ev.artifact_id
                        && !registered_set.contains(aid)
                    {
                        ev.artifact_id = None;
                    }
                }
                for warn in &mut normalized_receipt.warnings {
                    if warn.contains("artifact_registered=true") && registered_set.is_empty() {
                        *warn = warn.replace("artifact_registered=true", "artifact_registered=false");
                    }
                }
                for (aid, reason) in &failed_artifact_regs {
                    normalized_receipt.warnings.push(format!(
                        "artifact_registration_failed: artifact_id={aid} artifact_registered=false ({reason})"
                    ));
                }
            }

            // Session-level short critical section shared with steer / queue admission (blueprint §四).
            let session_lock = server.operator_session_lock(session_id);
            let _session_guard = session_lock.lock().await;

            let recorded_reason = *cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
            let mut final_receipt = normalized_receipt;
            {
                let extra_warnings = persist_warnings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                for w in extra_warnings {
                    if !final_receipt.warnings.contains(&w) {
                        final_receipt.warnings.push(w);
                    }
                }
            }
            if final_receipt.session_id.is_none() {
                final_receipt.session_id = Some(session_id.to_string());
            }
            if let Some(reason) = recorded_reason
                && final_receipt.status == OperatorStatus::Completed
            {
                final_receipt.status = reason.status();
                final_receipt.completed = false;
                final_receipt.verified = false;
                final_receipt.blocker = Some(OperatorBlocker {
                    code: reason.blocker_code().into(),
                    detail: format!(
                        "Task ended due to {} before final commit.",
                        reason.blocker_code()
                    ),
                    next_step: "Inspect destination state and issue a fresh contract if needed."
                        .into(),
                    screenshot_path: None,
                });
            }

            // H2: HumanTakeover transitions to `PausedHuman` WITHOUT fabricating a
            // `PendingHumanInput` token so ordinary soft takeover does not force `reply_to`.
            // Real `NeedsHuman` questions/prompts remain `AwaitingInput` with `PendingHumanInput`.
            let (next_session_state, pending_input, freeze_queued) =
                if recorded_reason == Some(OperatorCancelReason::HumanTakeover) {
                    (OperatorSessionState::PausedHuman, None, true)
                } else if final_receipt.status == OperatorStatus::NeedsHuman {
                    let blocker_code = final_receipt
                        .blocker
                        .as_ref()
                        .map(|b| b.code.clone())
                        .unwrap_or_else(|| "needs_human".into());
                    let is_takeover = blocker_code == "human_takeover";
                    if is_takeover {
                        (OperatorSessionState::PausedHuman, None, true)
                    } else {
                        let detail = final_receipt
                            .blocker
                            .as_ref()
                            .map(|b| b.detail.clone())
                            .unwrap_or_else(|| final_receipt.summary.clone());
                        let next_step = final_receipt
                            .blocker
                            .as_ref()
                            .map(|b| b.next_step.clone())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| {
                                "Respond with matching reply_to to continue this session.".into()
                            });
                        (
                            OperatorSessionState::AwaitingInput,
                            Some(PendingHumanInput {
                                pending_id: Uuid::new_v4().to_string(),
                                task_id: task_id.0,
                                kind: blocker_code,
                                detail,
                                next_step,
                                evidence_summary: Some(final_receipt.summary.clone()),
                                created_at_ms: now_ms(),
                            }),
                            true,
                        )
                    }
                } else if matches!(
                    recorded_reason,
                    Some(
                        OperatorCancelReason::CallerCancelled
                            | OperatorCancelReason::EmergencyStop
                            | OperatorCancelReason::SessionStopped
                    )
                ) || cleanup_unconfirmed_quarantine
                {
                    (OperatorSessionState::Idle, None, true)
                } else {
                    (OperatorSessionState::Idle, None, false)
                };

            let mut committed_rev = final_receipt.rev;
            {
                let ops = server.0.operators.lock().await;
                if let Some(job) = ops.active.get(&task_id) {
                    committed_rev = committed_rev.max(job.rev);
                }
            }
            final_receipt.task_id = task_id.0;
            final_receipt.rev = committed_rev;
            // Include target resolution, engine cleanup and artifact registration. The
            // durable receipt, hot view and completion event all use this same sample.
            final_receipt.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

            let can_drain_fifo = server.persist_operator_settlement(
                &store,
                session_id,
                &mut final_receipt,
                next_session_state,
                pending_input.as_ref(),
                freeze_queued,
                &resolved_resources,
            );

            let summary = final_receipt.to_resume_summary(target_sig.clone());
            let mut finished_to_cancel = None;
            let mut quarantined_domain_guard = None;
            {
                let mut ops = server.0.operators.lock().await;
                if let Some(mut job) = ops.active.remove(&task_id) {
                    if ops.session_active.get(&session_id) == Some(&task_id) {
                        ops.session_active.remove(&session_id);
                    }
                    if cleanup_unconfirmed_quarantine {
                        quarantined_domain_guard = job
                            .domain_guard
                            .take()
                            .and_then(DomainGrantGuard::into_quarantine);
                    }
                    let mut history = server
                        .0
                        .progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) =
                        history.iter_mut().find(|e| e.id == task_id && e.is_operator)
                    {
                        entry.finished = true;
                        entry.state = TaskState::Finished;
                        entry.rev = committed_rev.max(entry.rev);
                        // R4-09: Always update terminal hot binding from the real receipt so
                        // hot, cold, and post-restart views report identical wire/confirmed fields.
                        if let Some(ref final_binding) = final_receipt.binding {
                            entry.binding = Some(final_binding.clone());
                        }
                        entry.receipt = Some(final_receipt.clone());
                        entry.resume_summary = Some(summary);
                    }
                    drop(history);
                    finished_to_cancel = Some(job.finished.clone());
                }
            }

            let event_kind = if final_receipt
                .blocker
                .as_ref()
                .is_some_and(|b| b.code == "settlement_persist_failed")
            {
                "settlement_persist_failed"
            } else {
                match next_session_state {
                    OperatorSessionState::PausedHuman => "paused_human",
                    OperatorSessionState::AwaitingInput => "awaiting_input",
                    _ => "turn_finished",
                }
            };
            if let Err(err) = store.append_event(
                session_id,
                &OperatorTraceEventInput {
                    task_id: task_id.0,
                    rev: committed_rev,
                    kind: event_kind.into(),
                    summary: final_receipt.summary.clone(),
                    tool: None,
                    call_id: None,
                    target: Some(target_sig),
                    tile: None,
                    observation_id: None,
                    delivery: None,
                    elapsed_ms: Some(final_receipt.elapsed_ms),
                    artifact_ids: registered_artifact_ids,
                },
            ) {
                tracing::warn!(%session_id, task_id = %task_id.0, %err, "failed to append turn completion trace event");
            }
            if let Some(fin) = finished_to_cancel {
                fin.cancel();
            }

            if cleanup_unconfirmed_quarantine {
                let server_reap = server.clone();
                tokio::spawn(async move {
                    let _quarantine_guard = quarantined_domain_guard;
                    let _lease = _turn_lease;
                    let _ = run.await;
                    drop(_quarantine_guard);
                    server_reap.notify_operator_update();
                });
            }

            // Auto-dequeue FIFO queued turns in a loop if session settled cleanly to Idle
            // (R4-05: head failure continues to next item; R4-06: unknown delivery blocks queued writes).
            if can_drain_fifo
                && next_session_state == OperatorSessionState::Idle
                && !freeze_queued
                && !cleanup_unconfirmed_quarantine
                && !server.0.cancel.is_cancelled()
            {
                server
                    .drain_queued_turns_fifo(session_id, final_receipt.has_unknown_delivery)
                    .await;
            }

            drop(_session_guard);
            server.notify_operator_update();
            server.refresh_panel().await;
        });

        self.refresh_panel().await;
        Ok(initial_view)
    }

    /// Publish Finished only after the receipt is readable. Returns whether it is durable.
    #[allow(clippy::too_many_arguments)]
    fn persist_operator_settlement(
        &self,
        store: &OperatorStore,
        session_id: Uuid,
        receipt: &mut OperatorReceipt,
        next_session_state: OperatorSessionState,
        pending_input: Option<&PendingHumanInput>,
        freeze_queued: bool,
        resources: &[ResourceReservation],
    ) -> bool {
        let task_id = receipt.task_id;
        let Err(err) = store.settle_turn(
            session_id,
            task_id,
            receipt.rev,
            receipt,
            next_session_state,
            pending_input,
            freeze_queued,
        ) else {
            return true;
        };
        tracing::error!(%session_id, %task_id, %err, "primary turn settlement failed");
        receipt.warnings.push(format!("settlement_persist_failed:{}:{}", err.code, err.message));
        if receipt.status != OperatorStatus::Cancelled {
            receipt.status = OperatorStatus::Failed;
        }
        receipt.completed = false;
        receipt.verified = false;
        receipt.blocker.get_or_insert_with(|| OperatorBlocker {
            code: "settlement_persist_failed".into(),
            detail: format!(
                "Turn finished ({}) with actions_executed={} but persisting turns.receipt_json failed: {}",
                receipt.summary, receipt.actions_executed, err.message
            ),
            next_step: "Inspect storage health and preserved execution facts; do not blindly replay executed actions.".into(),
            screenshot_path: None,
        });
        let Err(err) = store.settle_turn_persistence_fallback(
            session_id,
            task_id,
            receipt.rev,
            receipt,
            next_session_state,
            pending_input,
            freeze_queued,
        ) else {
            return true;
        };
        tracing::error!(%session_id, %task_id, %err, "fallback settlement failed; serving via overlay");
        self.0.failed_settlements.lock().unwrap_or_else(|e| e.into_inner()).insert(
            task_id,
            FailedSettlementRecord {
                session_id,
                receipt: receipt.clone(),
                next_session_state,
                pending_input: pending_input.cloned(),
                resources: resources.to_vec(),
            },
        );
        false
    }

    /// Drain FIFO queued turns on `session_id` (already holding `session_lock`).
    /// - R4-04: Atomically pops from SQLite AND registers in `ops.launching` under `ops` lock so
    ///   there is zero cancellation gap between `queued_turns` and `active`.
    /// - R4-05: Loops past failed/expired/stale head items so runnable later items are never stranded.
    /// - R4-06: Aborts queued write turns when the predecessor settled with `has_unknown_delivery=true`.
    /// - H2: Aborts queued write turns whose bound write-domain control epoch changed while queued.
    async fn drain_queued_turns_fifo(
        &self,
        session_id: Uuid,
        prior_has_unknown_delivery: bool,
    ) {
        let Ok(store) = self.operator_store() else {
            return;
        };
        loop {
            if self.0.cancel.is_cancelled() {
                break;
            }
            let popped = {
                let mut ops = self.0.operators.lock().await;
                match store.pop_next_queued_turn(session_id) {
                    Ok(Some(queued)) => {
                        let cancel = CancellationToken::new();
                        let cancel_reason = Arc::new(std::sync::Mutex::new(None));
                        ops.launching.insert(
                            JobRef(queued.task_id),
                            LaunchingOperatorJob {
                                id: JobRef(queued.task_id),
                                session_id,
                                cancel: cancel.clone(),
                                cancel_reason: Arc::clone(&cancel_reason),
                                domains: LaunchDomains::Queued(queued.write_domain_epochs.clone()),
                                cancelling: false,
                            },
                        );
                        Some((queued, cancel, cancel_reason))
                    }
                    Ok(None) => None,
                    Err(err) => {
                        tracing::error!(%session_id, %err, "failed to pop next queued turn");
                        None
                    }
                }
            };
            let Some((queued, cancel, cancel_reason)) = popped else {
                break;
            };
            match self
                .start_dequeued_turn(
                    &store,
                    session_id,
                    queued,
                    cancel,
                    cancel_reason,
                    prior_has_unknown_delivery,
                )
                .await
            {
                DequeueStepResult::Started | DequeueStepResult::AbortedStop => break,
                DequeueStepResult::FailedContinue => continue,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn settle_unstarted_dequeued_turn(
        &self,
        store: &OperatorStore,
        session_id: Uuid,
        queued: &StoredQueuedTurn,
        engine: OperatorEngine,
        status: OperatorStatus,
        code: String,
        summary: String,
        detail: String,
        next_step: String,
        freeze_remaining: bool,
    ) {
        let mut receipt = OperatorReceipt {
            schema_version: OPERATOR_SCHEMA_VERSION_V2,
            task_id: queued.task_id,
            session_id: Some(session_id.to_string()),
            engine,
            targets: contract_fallback_targets(&queued.contract, &[]),
            rev: 0,
            status,
            completed: false,
            verified: false,
            summary,
            verification_evidence: Vec::new(),
            blocker: Some(OperatorBlocker {
                code,
                detail,
                next_step,
                screenshot_path: None,
            }),
            artifacts: Vec::new(),
            side_finds: Vec::new(),
            actions_planned: 0,
            actions_executed: 0,
            cost_micro_usd: None,
            elapsed_ms: 0,
            warnings: Vec::new(),
            binding: None,
            action_deliveries: Vec::new(),
            has_unknown_delivery: false,
        };
        if let Err(err) =
            store.update_submission_delivery(queued.submission_id, SubmissionDelivery::Rejected)
        {
            tracing::warn!(%session_id, submission_id = %queued.submission_id, %err, "failed to update rejected queued submission");
        }
        self.persist_operator_settlement(
            store,
            session_id,
            &mut receipt,
            OperatorSessionState::Idle,
            None,
            freeze_remaining,
            &[],
        );
        self.0.operators.lock().await.launching.remove(&JobRef(queued.task_id));
        self.notify_operator_update();
    }

    /// Launch a turn popped from `queued_turns` (already holding `session_lock` and registered in `ops.launching`).
    async fn start_dequeued_turn(
        &self,
        store: &OperatorStore,
        session_id: Uuid,
        queued: StoredQueuedTurn,
        cancel: CancellationToken,
        cancel_reason: Arc<std::sync::Mutex<Option<OperatorCancelReason>>>,
        prior_has_unknown_delivery: bool,
    ) -> DequeueStepResult {
        let Some(sess) = store.load_session(session_id).ok().flatten() else {
            let mut ops = self.0.operators.lock().await;
            ops.launching.remove(&JobRef(queued.task_id));
            return DequeueStepResult::AbortedStop;
        };

        // R4-06: Do not auto-dequeue queued mutating turns (physical writes OR `target: null`
        // MCP-only Execute turns) when the predecessor settled with `has_unknown_delivery == true`.
        // Pure read-only/observe turns stay allowed without introducing any global lock/wait.
        let has_write_intent = !queued.write_domain_epochs.is_empty()
            || queued.contract.mode == OperatorMode::Execute;
        if prior_has_unknown_delivery && has_write_intent {
            self.settle_unstarted_dequeued_turn(
                store,
                session_id,
                &queued,
                sess.engine,
                OperatorStatus::Cancelled,
                "unknown_prior_delivery".into(),
                "Queued write turn cancelled because predecessor turn had unknown delivery state."
                    .into(),
                "Previous turn ended with has_unknown_delivery=true; queued write was not auto-executed to avoid duplicate side effects.".into(),
                "Inspect destination state read-only and submit a fresh contract if still needed."
                    .into(),
                false,
            )
            .await;
            return DequeueStepResult::FailedContinue;
        }

        // H2: Validate write-domain control epochs bound at enqueue time. If any write domain
        // underwent takeover/release while queued, cancel instead of re-signing an old queued write.
        if let Some((stale_key, saved_epoch, current_epoch)) =
            queued.write_domain_epochs.iter().find_map(|(k, saved)| {
                let cur = self.0.domain_arbiter.epoch_for(k);
                (cur != *saved).then(|| (k.clone(), *saved, cur))
            })
        {
            self.settle_unstarted_dequeued_turn(
                store,
                session_id,
                &queued,
                sess.engine,
                OperatorStatus::Cancelled,
                "write_domain_epoch_changed".into(),
                format!(
                    "Queued write turn cancelled because {} changed control epoch while waiting ({saved_epoch} -> {current_epoch}).",
                    stale_key.display_label()
                ),
                format!(
                    "Write domain {} control epoch changed from {saved_epoch} to {current_epoch} while queued; old queued write was not re-signed.",
                    stale_key.display_label()
                ),
                "Verify current screen state and submit a fresh turn if still desired.".into(),
                false,
            )
            .await;
            return DequeueStepResult::FailedContinue;
        }

        // R4-05: Measure positive timeout from admission time (`queued.created_at_ms`) using the
        // EXACT same `contract > engine > global` precedence as direct launch (preserving effective
        // `0` as unlimited), WITHOUT writing the shrunken remaining time back into
        // `effective_contract.budget.timeout_ms` (which would corrupt the stored session template!).
        let mut effective_contract = queued.contract.clone();
        let config_snapshot = self.in_force().clone();
        let effective_timeout = config_snapshot.effective_operator_timeout_ms_for_engine(
            sess.engine,
            effective_contract.budget.as_ref().and_then(|b| b.timeout_ms),
        );
        let waited_ms = now_ms().saturating_sub(queued.created_at_ms);
        if effective_timeout > 0 && waited_ms >= effective_timeout {
            self.settle_unstarted_dequeued_turn(
                store,
                session_id,
                &queued,
                sess.engine,
                OperatorStatus::Failed,
                "timeout".into(),
                format!(
                    "Queued turn expired before start after waiting {waited_ms}ms (timeout_ms={effective_timeout})."
                ),
                format!(
                    "Turn waited {waited_ms}ms in queue, exhausting its timeout_ms={effective_timeout} budget before execution."
                ),
                "Submit a new turn with a larger budget if still needed.".into(),
                false,
            )
            .await;
            return DequeueStepResult::FailedContinue;
        }

        // R4-05: Fill omitted provider/model/reasoning_effort from the LATEST settled session
        // binding at dequeue time so an earlier queued turn never drifts back to an outdated model.
        effective_contract.forbid_standalone_ego |= sess.contract_template.forbid_standalone_ego;
        apply_session_binding_defaults(&mut effective_contract, &sess);

        let context_mode = effective_contract
            .context_mode
            .unwrap_or(OperatorContextMode::Direct);
        let resume_journal = build_journal_resume(store, &sess, context_mode);
        // R4-19: Provide stored prior-turn summary for BOTH SkyDive AND BYOK `context_mode: summary`.
        let handoff_summary = if sess.engine == OperatorEngine::Skydive
            || context_mode == OperatorContextMode::Summary
        {
            build_session_continuation_summary(&sess)
        } else {
            None
        };
        match Box::pin(self.launch_operator_turn_with_cancel(
            session_id,
            JobRef(queued.task_id),
            sess.head_task_id,
            effective_contract,
            resume_journal,
            handoff_summary,
            true,
            false,
            Some((cancel, cancel_reason)),
            waited_ms,
            None,
        ))
        .await
        {
            Ok(_) => {
                if let Err(err) = store
                    .update_submission_delivery(queued.submission_id, SubmissionDelivery::Applied)
                {
                    tracing::warn!(%session_id, submission_id = %queued.submission_id, %err, "failed to update dequeued submission to applied");
                }
                DequeueStepResult::Started
            }
            Err(LaunchTurnError::CancelledDuringLaunch(reason)) => {
                self.settle_unstarted_dequeued_turn(
                    store,
                    session_id,
                    &queued,
                    sess.engine,
                    OperatorStatus::Cancelled,
                    reason.blocker_code().into(),
                    "Queued turn cancelled during launch before execution.".into(),
                    format!(
                        "Turn was cancelled ({}) while resolving resources before starting.",
                        reason.blocker_code()
                    ),
                    "Submit a new turn when ready.".into(),
                    true,
                )
                .await;
                DequeueStepResult::AbortedStop
            }
            Err(err) => {
                let (code, detail) = match err {
                    LaunchTurnError::Failure(f) => ("launch_failed".to_owned(), f.to_string()),
                    LaunchTurnError::Ipc { code, message } => (code, message),
                    LaunchTurnError::CancelledDuringLaunch(_) => unreachable!(),
                };
                self.settle_unstarted_dequeued_turn(
                    store,
                    session_id,
                    &queued,
                    sess.engine,
                    if code == "write_domain_epoch_changed" {
                        OperatorStatus::Cancelled
                    } else {
                        OperatorStatus::Failed
                    },
                    code.clone(),
                    format!("Queued turn could not start ({code}): {detail}"),
                    detail,
                    "Resolve the conflict or issue a fresh turn.".into(),
                    false,
                )
                .await;
                DequeueStepResult::FailedContinue
            }
        }
    }

    fn build_submission_replay_ack(
        &self,
        store: &OperatorStore,
        rec: SubmissionRecordView,
    ) -> IpcResponse {
        let session = store
            .load_session_summary(rec.session_id)
            .ok()
            .flatten();
        let task_view = self
            .operator_status_view(JobRef(rec.task_id), 0, None)
            .ok();
        // R4-01: Never return a phantom `Started / Idle` with empty views if neither the session
        // nor turn has been committed yet.
        if rec.disposition == SubmissionDisposition::Started
            && session.is_none()
            && task_view.is_none()
        {
            return IpcResponse::Error {
                code: "submission_pending".into(),
                message: format!(
                    "submission {} is still resolving targets before turn creation",
                    rec.submission_id
                ),
            };
        }
        let queue_position = session.as_ref().and_then(|s| {
            s.queued
                .iter()
                .find(|q| q.task_id == rec.task_id)
                .map(|q| q.position)
        });
        let state = session
            .as_ref()
            .map(|s| s.state)
            .unwrap_or(OperatorSessionState::Idle);
        IpcResponse::OperatorRunV2(OperatorRunAck {
            session_id: rec.session_id,
            task_id: rec.task_id,
            submission_id: rec.submission_id,
            disposition: rec.disposition,
            delivery: rec.delivery,
            state,
            rev: rec.rev,
            queue_position,
            binding: task_view.as_ref().and_then(|v| v.binding.clone()),
            resources: task_view
                .as_ref()
                .map(|v| v.resources.clone())
                .unwrap_or_default(),
            task_view,
        })
    }

    /// Operator v2 unified run entrypoint (blueprint §三, §四, §七).
    pub(super) async fn operator_run_v2(&self, mut req: OperatorRunRequest, managed: bool) -> Response {
        if let Some(contract) = &mut req.contract {
            contract.forbid_standalone_ego |= managed;
        }
        if self.0.operator_runner.is_none() {
            return Ok(IpcResponse::Error {
                code: "operator_unavailable".into(),
                message: "Operator runner is not mounted on this daemon instance".into(),
            });
        }
        let store = match self.operator_store() {
            Ok(s) => s,
            Err((code, message)) => return Ok(IpcResponse::Error { code, message }),
        };
        if let Err(err) = req.validate() {
            return Ok(IpcResponse::Error {
                code: err.code.into(),
                message: err.detail,
            });
        }

        let submission_id = req.submission_id.unwrap_or_else(Uuid::new_v4);
        let fingerprint = request_fingerprint(&req, managed);

        // R4-01: Coalesce concurrent requests sharing `submission_id` before turn creation so a
        // duplicate retry arriving during slow `phone:auto` discovery never receives a phantom
        // `Started / Idle` — it waits for the owning request's real outcome (single committed Ack
        // or real error), while a different payload immediately gets `id_conflict`.
        let inflight_guard = loop {
            match store.check_submission(submission_id, &fingerprint) {
                Ok(SubmissionCheck::Conflict) => {
                    return Ok(IpcResponse::Error {
                        code: "id_conflict".into(),
                        message: format!(
                            "submission_id {submission_id} was already used with a different request payload"
                        ),
                    });
                }
                Ok(SubmissionCheck::Replay(rec)) => {
                    return Ok(self.build_submission_replay_ack(&store, rec));
                }
                Ok(SubmissionCheck::New) => {}
                Err(err) => {
                    return Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    });
                }
            }

            enum ClaimStep {
                Claimed(InFlightSubmissionGuard),
                Wait(watch::Receiver<Option<InFlightSubmissionOutcome>>),
                Conflict,
            }
            let step = {
                let mut map = self
                    .0
                    .inflight_submissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(&submission_id) {
                    if existing.fingerprint != fingerprint {
                        ClaimStep::Conflict
                    } else {
                        ClaimStep::Wait(existing.outcome.subscribe())
                    }
                } else {
                    let (tx, _rx) = watch::channel(None);
                    map.insert(
                        submission_id,
                        InFlightSubmissionEntry {
                            fingerprint: fingerprint.clone(),
                            outcome: tx.clone(),
                        },
                    );
                    ClaimStep::Claimed(InFlightSubmissionGuard {
                        server: self.clone(),
                        submission_id,
                        tx,
                        finished: false,
                    })
                }
            };

            match step {
                ClaimStep::Conflict => {
                    return Ok(IpcResponse::Error {
                        code: "id_conflict".into(),
                        message: format!(
                            "submission_id {submission_id} was already used with a different request payload"
                        ),
                    });
                }
                ClaimStep::Wait(mut rx) => {
                    let outcome = match rx.wait_for(Option::is_some).await {
                        Ok(guard) => guard.clone(),
                        Err(_) => None,
                    };
                    if let Some(res) = outcome {
                        return res.into_response();
                    }
                    continue;
                }
                ClaimStep::Claimed(guard) => {
                    match store.check_submission(submission_id, &fingerprint) {
                        Ok(SubmissionCheck::Conflict) => {
                            let res: Response = Ok(IpcResponse::Error {
                                code: "id_conflict".into(),
                                message: format!(
                                    "submission_id {submission_id} was already used with a different request payload"
                                ),
                            });
                            guard.finish(&res);
                            return res;
                        }
                        Ok(SubmissionCheck::Replay(rec)) => {
                            let res: Response = Ok(self.build_submission_replay_ack(&store, rec));
                            guard.finish(&res);
                            return res;
                        }
                        Ok(SubmissionCheck::New) => break guard,
                        Err(err) => {
                            let res: Response = Ok(IpcResponse::Error {
                                code: err.code.into(),
                                message: err.message,
                            });
                            guard.finish(&res);
                            return res;
                        }
                    }
                }
            }
        };

        let res = self
            .operator_run_v2_claimed(&store, req, submission_id, fingerprint, managed)
            .await;
        inflight_guard.finish(&res);
        res
    }

    async fn operator_run_v2_claimed(
        &self,
        store: &OperatorStore,
        req: OperatorRunRequest,
        submission_id: Uuid,
        fingerprint: String,
        managed: bool,
    ) -> Response {
        // Branch 1 & 2: New session (plain or explicit `handoff_from`).
        if req.session_id.is_none() {
            let mut contract = req.contract.expect("validated above");
            if contract.schema_version < OPERATOR_SCHEMA_VERSION_V2 {
                contract.schema_version = OPERATOR_SCHEMA_VERSION_V2;
            }
            let (parent_task_id, handoff_summary) = if let Some(source_id) = req.handoff_from {
                let turn = store.load_turn(source_id).ok().flatten();
                let sess = if let Some(ref t) = turn {
                    store.load_session(t.session_id).ok().flatten()
                } else {
                    store.load_session(source_id).ok().flatten()
                };
                if turn.is_none() && sess.is_none() {
                    return Ok(IpcResponse::Error {
                        code: "handoff_source_not_found".into(),
                        message: format!(
                            "handoff_from source '{source_id}' was not found as a task or session"
                        ),
                    });
                }
                for source in turn.iter().map(|t| &t.contract).chain(sess.iter().map(|s| &s.contract_template)) {
                    contract.forbid_standalone_ego |= source.forbid_standalone_ego;
                    if let Err(err) = source.check_browser_owner(contract.forbid_standalone_ego) {
                        return Ok(IpcResponse::Error { code: err.code.into(), message: err.detail });
                    }
                }
                let src_task = turn
                    .as_ref()
                    .map(|t| t.task_id)
                    .or_else(|| sess.as_ref().and_then(|s| s.head_task_id));
                let summary = build_handoff_summary(sess.as_ref(), turn.as_ref());
                (src_task, Some(summary))
            } else {
                (None, None)
            };

            let session_id = Uuid::new_v4();
            let task_id = JobRef(req.task_id.unwrap_or_else(Uuid::new_v4));
            let session_lock = self.operator_session_lock(session_id);
            let _session_guard = session_lock.lock().await;

            // R4-01 & R4-02: `submissions` is committed atomically inside the SAME SQLite
            // transaction as `sessions` + `turns` when launch reaches persistence (never creating
            // a phantom `Started` row before slow target resolution completes).
            match self
                .launch_operator_turn_with_cancel(
                    session_id,
                    task_id,
                    parent_task_id,
                    contract,
                    None,
                    handoff_summary,
                    false,
                    false,
                    None,
                    0,
                    Some((submission_id, fingerprint, req.delivery_mode)),
                )
                .await
            {
                Ok(view) => {
                    return Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
                        session_id,
                        task_id: task_id.0,
                        submission_id,
                        disposition: SubmissionDisposition::Started,
                        delivery: SubmissionDelivery::Applied,
                        state: OperatorSessionState::Running,
                        rev: Some(0),
                        queue_position: None,
                        binding: view.binding.clone(),
                        resources: view.resources.clone(),
                        task_view: Some(view),
                    }));
                }
                Err(LaunchTurnError::Failure(f)) => return Err(f),
                Err(LaunchTurnError::Ipc { code, message }) => {
                    return Ok(IpcResponse::Error { code, message });
                }
                Err(LaunchTurnError::CancelledDuringLaunch(reason)) => {
                    return Ok(IpcResponse::Error {
                        code: reason.blocker_code().into(),
                        message: format!("operator task {} cancelled before start", task_id.0),
                    });
                }
            }
        }

        // Branch 3 & 4: Existing session (`session_id` + `contract` OR `session_id` + `message`).
        let session_id = req.session_id.expect("checked above");
        let session_lock = self.operator_session_lock(session_id);
        let _session_guard = session_lock.lock().await;

        let Some(mut stored_session) = store
            .load_session(session_id)
            .map_err(|_| Failure::Invalid("store_unavailable"))?
        else {
            return Ok(IpcResponse::Error {
                code: "session_not_found".into(),
                message: format!("operator session {session_id} not found"),
            });
        };

        let template = &mut stored_session.contract_template;
        template.forbid_standalone_ego |= managed || req.contract.as_ref().is_some_and(|c| c.forbid_standalone_ego);
        if let Err(err) = template.check_browser_owner(false) {
            return Ok(IpcResponse::Error { code: err.code.into(), message: err.detail });
        }

        // R4-01: Re-check idempotency inside `session_lock` in case a concurrent duplicate
        // arrived while we waited for the lock.
        match store.check_submission(submission_id, &fingerprint) {
            Ok(SubmissionCheck::Conflict) => {
                return Ok(IpcResponse::Error {
                    code: "id_conflict".into(),
                    message: format!(
                        "submission_id {submission_id} was already used with a different request payload"
                    ),
                });
            }
            Ok(SubmissionCheck::Replay(rec)) => {
                return Ok(self.build_submission_replay_ack(store, rec));
            }
            Ok(SubmissionCheck::New) => {}
            Err(err) => {
                return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                });
            }
        }

        // H2: Enforce `reply_to` ONLY for real `AwaitingInput` (or any persisted `pending_input`).
        // Ordinary soft takeover (`PausedHuman` with `pending_input == None`) no longer demands
        // a fabricated `reply_to` token to resume.
        match stored_session.state {
            OperatorSessionState::AwaitingInput => {
                if let Some(ref pending) = stored_session.pending_input {
                    match req.reply_to.as_deref() {
                        None => {
                            return Ok(IpcResponse::Error {
                                code: "reply_to_required".into(),
                                message: format!(
                                    "session {session_id} is {:?} waiting for reply_to='{}': {}",
                                    stored_session.state, pending.pending_id, pending.next_step
                                ),
                            });
                        }
                        Some(reply_id) if reply_id != pending.pending_id => {
                            return Ok(IpcResponse::Error {
                                code: "stale_reply_to".into(),
                                message: format!(
                                    "reply_to '{reply_id}' does not match current pending_id '{}' on session {session_id}",
                                    pending.pending_id
                                ),
                            });
                        }
                        Some(_) => {}
                    }
                }
            }
            OperatorSessionState::PausedHuman => {
                if let Some(ref pending) = stored_session.pending_input {
                    // Compatibility: if a legacy DB row still stored a pending_input on PausedHuman,
                    // accept matching reply_to or omitted reply_to; only reject mismatched non-empty token.
                    if let Some(reply_id) = req.reply_to.as_deref()
                        && reply_id != pending.pending_id
                    {
                        return Ok(IpcResponse::Error {
                            code: "stale_reply_to".into(),
                            message: format!(
                                "reply_to '{reply_id}' does not match current pending_id '{}' on session {session_id}",
                                pending.pending_id
                            ),
                        });
                    }
                } else if let Some(ref reply_id) = req.reply_to {
                    return Ok(IpcResponse::Error {
                        code: "stale_reply_to".into(),
                        message: format!(
                            "reply_to '{reply_id}' is stale or not expected on paused_human session {session_id}"
                        ),
                    });
                }
            }
            _ => {
                if let Some(ref reply_id) = req.reply_to {
                    return Ok(IpcResponse::Error {
                        code: "stale_reply_to".into(),
                        message: format!(
                            "reply_to '{reply_id}' is stale or already consumed on session {session_id}"
                        ),
                    });
                }
            }
        }

        // Determine if this session currently has an active turn (inside session_lock critical section).
        let active_task = {
            let ops = self.0.operators.lock().await;
            ops.session_active.get(&session_id).copied()
        };

        // Case A: Explicit `delivery_mode == Steer` on a short `message`.
        if req.delivery_mode == DeliveryMode::Steer {
            let Some(msg) = req.message.clone() else {
                return Ok(IpcResponse::Error {
                    code: "invalid_request".into(),
                    message: "delivery_mode='steer' requires 'message' (use 'queue' for a full contract)".into(),
                });
            };
            if let Some(active_id) = active_task {
                if let Some(expected) = req.expected_task_id
                    && expected != active_id.0
                {
                    return Ok(IpcResponse::Error {
                        code: "turn_changed".into(),
                        message: format!(
                            "expected_task_id '{expected}' is no longer active; current active task is '{}'",
                            active_id.0
                        ),
                    });
                }
                return self
                    .deliver_v2_steer(
                        store,
                        session_id,
                        active_id,
                        submission_id,
                        &fingerprint,
                        msg,
                    )
                    .await;
            }
            if let Some(expected) = req.expected_task_id {
                return Ok(IpcResponse::Error {
                    code: "turn_changed".into(),
                    message: format!(
                        "expected_task_id '{expected}' has already settled on session {session_id}"
                    ),
                });
            }
            // No active turn and no expected_task_id -> fall through to start a lightweight follow-up turn.
        }

        // Build effective contract (validated same-engine contract OR read-only message follow-up).
        // R4-05: When queueing behind an active turn, preserve omitted provider/model/reasoning_effort
        // as `None` so dequeue resolves against the LATEST settled session binding instead of drifting
        // back to an earlier model.
        let will_queue = active_task.is_some();
        let next_contract = if let Some(mut contract) = req.contract.clone() {
            contract.forbid_standalone_ego |= stored_session.contract_template.forbid_standalone_ego;
            if let Err(err) = contract.check_browser_owner(false) {
                return Ok(IpcResponse::Error { code: err.code.into(), message: err.detail });
            }
            if contract.schema_version < OPERATOR_SCHEMA_VERSION_V2 {
                contract.schema_version = OPERATOR_SCHEMA_VERSION_V2;
            }
            // Same-engine & same-provider enforcement (blueprint §三).
            let requested_engine_mismatch = matches!(
                (stored_session.engine, contract.engine),
                (OperatorEngine::Byok, OperatorEnginePreference::Skydive)
                    | (OperatorEngine::Skydive, OperatorEnginePreference::Byok)
            );
            let source_hint = stored_session
                .head_task_id
                .unwrap_or(stored_session.session_id);
            if requested_engine_mismatch {
                return Ok(IpcResponse::Error {
                    code: "handoff_required".into(),
                    message: format!(
                        "Cannot switch engine within session {session_id} ({:?} -> {:?}). Start a new session with handoff_from=\"{source_hint}\".",
                        stored_session.engine, contract.engine
                    ),
                });
            }
            if stored_session.engine == OperatorEngine::Byok
                && let (Some(cur_prov), Some(req_prov)) = (
                    stored_session.provider.as_deref(),
                    contract.provider.as_deref(),
                )
                && !cur_prov.eq_ignore_ascii_case(req_prov)
            {
                return Ok(IpcResponse::Error {
                    code: "handoff_required".into(),
                    message: format!(
                        "Cannot switch BYOK provider within session {session_id} ('{cur_prov}' -> '{req_prov}'). Start a new session with handoff_from=\"{source_hint}\"."
                    ),
                });
            }
            if stored_session.engine == OperatorEngine::Skydive
                && let Some(req_prov) = contract.provider.as_deref()
                && !req_prov.eq_ignore_ascii_case("skydive")
            {
                return Ok(IpcResponse::Error {
                    code: "handoff_required".into(),
                    message: format!(
                        "Cannot switch provider within SkyDive session {session_id}. Start a new session with handoff_from=\"{source_hint}\"."
                    ),
                });
            }
            // Pin `Auto` to the session's settled engine. Fill omitted provider/model/effort only
            // when launching immediately; queued turns inherit latest binding at dequeue time (R4-05).
            contract.engine = match stored_session.engine {
                OperatorEngine::Byok => OperatorEnginePreference::Byok,
                OperatorEngine::Skydive => OperatorEnginePreference::Skydive,
            };
            if !will_queue {
                apply_session_binding_defaults(&mut contract, &stored_session);
            }
            contract
        } else {
            let msg = req.message.clone().expect("validated above");
            build_followup_contract(&stored_session, msg, !will_queue)
        };

        // If a turn is currently active on this session -> resolve dynamic hardware identities
        // BEFORE capturing write-domain epochs and queueing (R4-08 / D5 & H2) so `phone:auto` /
        // remote aliases bind to the real physical domain at enqueue time.
        if will_queue {
            if let Err(err) = next_contract.validate() {
                return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.detail,
                });
            }
            let Some(runner) = &self.0.operator_runner else {
                return Ok(IpcResponse::Error {
                    code: "operator_unavailable".into(),
                    message: "Operator runner is not mounted on this daemon instance".into(),
                });
            };
            let config_snapshot = self.in_force().clone();
            let resolved = match runner.resolve_contract_targets(&next_contract, &config_snapshot).await {
                Ok(r) => r,
                Err(err) => return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                }),
            };
            let next_contract = resolved.contract;
            let resolved_resources = normalize_resource_reservations(resolved.resources);
            if let Err(err) = self.check_operator_resources(&next_contract, &resolved_resources) {
                return Ok(IpcResponse::Error { code: err.code.into(), message: err.detail });
            }
            let queued_task_id = req.task_id.unwrap_or_else(Uuid::new_v4);
            let write_domain_epochs: Vec<(divekit_contract::PhysicalDomainKey, u64)> =
                resolved_resources
                    .iter()
                    .filter(|r| r.access == ResourceAccess::Write)
                    .map(|r| {
                        let key = r.key.to_physical_domain_key();
                        let epoch = self.0.domain_arbiter.epoch_for(&key);
                        (key, epoch)
                    })
                    .collect();
            let pos = match store.enqueue_turn_with_submission(
                session_id,
                queued_task_id,
                submission_id,
                &fingerprint,
                &next_contract,
                &resolved_resources,
                &write_domain_epochs,
            ) {
                Ok(EnqueueOutcome::Enqueued(p)) => p,
                Ok(EnqueueOutcome::Replay(rec)) => {
                    return Ok(self.build_submission_replay_ack(store, rec));
                }
                Ok(EnqueueOutcome::Conflict) => {
                    return Ok(IpcResponse::Error {
                        code: "id_conflict".into(),
                        message: format!(
                            "submission_id {submission_id} was already used with a different request payload"
                        ),
                    });
                }
                Err(err) => {
                    return Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    });
                }
            };
            if let Err(err) = store.append_event(
                session_id,
                &OperatorTraceEventInput {
                    task_id: queued_task_id,
                    rev: 0,
                    kind: "turn_queued".into(),
                    summary: format!(
                        "Queued turn at position {pos} ({:?}): {}",
                        next_contract.mode, next_contract.goal
                    ),
                    tool: None,
                    call_id: None,
                    target: Some(next_contract.target_signature()),
                    tile: None,
                    observation_id: None,
                    delivery: None,
                    elapsed_ms: None,
                    artifact_ids: Vec::new(),
                },
            ) {
                tracing::warn!(%session_id, task_id = %queued_task_id, %err, "failed to append turn_queued trace event");
            }
            self.notify_operator_update();
            return Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
                session_id,
                task_id: queued_task_id,
                submission_id,
                disposition: SubmissionDisposition::Queued,
                delivery: SubmissionDelivery::Stored,
                state: OperatorSessionState::Running,
                rev: None,
                queue_position: Some(pos),
                binding: None,
                resources: resolved_resources,
                task_view: None,
            }));
        }

        // Session is Idle (or PausedHuman, or AwaitingInput with valid reply_to) -> start immediately!
        let context_mode = next_contract
            .context_mode
            .unwrap_or(OperatorContextMode::Direct);
        let resume_journal = build_journal_resume(store, &stored_session, context_mode);
        // R4-19: Provide stored prior-turn summary for BOTH SkyDive AND BYOK `context_mode: summary`.
        let handoff_summary = if stored_session.engine == OperatorEngine::Skydive
            || context_mode == OperatorContextMode::Summary
        {
            build_session_continuation_summary(&stored_session)
        } else {
            None
        };
        let task_id = JobRef(req.task_id.unwrap_or_else(Uuid::new_v4));
        match self
            .launch_operator_turn_with_cancel(
                session_id,
                task_id,
                stored_session.head_task_id,
                next_contract,
                resume_journal,
                handoff_summary,
                false,
                false,
                None,
                0,
                Some((submission_id, fingerprint, req.delivery_mode)),
            )
            .await
        {
            Ok(view) => Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
                session_id,
                task_id: task_id.0,
                submission_id,
                disposition: SubmissionDisposition::Started,
                delivery: SubmissionDelivery::Applied,
                state: OperatorSessionState::Running,
                rev: Some(0),
                queue_position: None,
                binding: view.binding.clone(),
                resources: view.resources.clone(),
                task_view: Some(view),
            })),
            Err(LaunchTurnError::Failure(f)) => Err(f),
            Err(LaunchTurnError::Ipc { code, message }) => Ok(IpcResponse::Error { code, message }),
            Err(LaunchTurnError::CancelledDuringLaunch(reason)) => Ok(IpcResponse::Error {
                code: reason.blocker_code().into(),
                message: format!("operator task {} cancelled before start", task_id.0),
            }),
        }
    }

    /// Deliver an explicit v2 steer inside the session-level critical section so concurrent
    /// steers get strictly monotonic `rev` and never race with final settlement.
    async fn deliver_v2_steer(
        &self,
        store: &OperatorStore,
        session_id: Uuid,
        task_id: JobRef,
        submission_id: Uuid,
        fingerprint: &str,
        text: String,
    ) -> Response {
        let (sink, rev) = {
            let mut ops = self.0.operators.lock().await;
            let Some(op) = ops.active.get_mut(&task_id) else {
                return Ok(IpcResponse::Error {
                    code: "turn_changed".into(),
                    message: format!("operator task {} is no longer active", task_id.0),
                });
            };
            if op.cancelling {
                return Ok(IpcResponse::Error {
                    code: "task_cancelling".into(),
                    message: format!("operator task {} is cancelling", task_id.0),
                });
            }
            let next_rev = op.next_reserved_rev.max(op.rev).saturating_add(1);
            op.next_reserved_rev = next_rev;
            (Arc::clone(&op.steer_sink), next_rev)
        };

        // R4-01 & R4-02: Atomically reserve `submission_id` in SQLite BEFORE invoking `sink.steer`.
        match store.reserve_submission_atomic(
            submission_id,
            session_id,
            task_id.0,
            fingerprint,
            DeliveryMode::Steer,
            SubmissionDisposition::Steered,
            SubmissionDelivery::Stored,
            Some(rev),
        ) {
            Ok(SubmissionReservation::Reserved) => {}
            Ok(SubmissionReservation::Replay(rec)) => {
                return Ok(self.build_submission_replay_ack(store, rec));
            }
            Ok(SubmissionReservation::Conflict) => {
                return Ok(IpcResponse::Error {
                    code: "id_conflict".into(),
                    message: format!(
                        "submission_id {submission_id} was already used with a different request payload"
                    ),
                });
            }
            Err(err) => {
                return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                });
            }
        }

        let cmd = OperatorSteerCommand {
            submission_id,
            rev,
            text: text.clone(),
        };
        let steer_delivery =
            match tokio::time::timeout(ipc::IPC_CLIENT_TIMEOUT, sink.steer(cmd)).await {
                Ok(Ok(d)) => d,
                Ok(Err(err)) => {
                    // R4-03: Distinguish uncertain timeout/unknown errors (keep Steered + Unknown,
                    // NEVER overwrite as Rejected!) from explicit pre-delivery rejections.
                    let (disposition, delivery, progress_tag) =
                        if is_uncertain_steer_error(err.code) {
                            (
                                SubmissionDisposition::Steered,
                                SubmissionDelivery::Unknown,
                                "unknown",
                            )
                        } else {
                            (
                                SubmissionDisposition::Rejected,
                                SubmissionDelivery::Rejected,
                                "undelivered",
                            )
                        };
                    if let Err(db_err) = store.record_submission(
                        submission_id,
                        session_id,
                        task_id.0,
                        fingerprint,
                        DeliveryMode::Steer,
                        disposition,
                        delivery,
                        Some(rev),
                    ) {
                        tracing::error!(%session_id, %submission_id, %db_err, "failed to record steer failure outcome");
                    }
                    self.record_progress(task_id, format!("steer:{submission_id}:{progress_tag}"));
                    return Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    });
                }
                Err(_) => {
                    if let Err(db_err) = store.record_submission(
                        submission_id,
                        session_id,
                        task_id.0,
                        fingerprint,
                        DeliveryMode::Steer,
                        SubmissionDisposition::Steered,
                        SubmissionDelivery::Unknown,
                        Some(rev),
                    ) {
                        tracing::error!(%session_id, %submission_id, %db_err, "failed to record steer timeout outcome");
                    }
                    self.record_progress(task_id, format!("steer:{submission_id}:unknown"));
                    return Ok(IpcResponse::Error {
                        code: "steer_timeout".into(),
                        message: format!(
                            "Steering timed out for task {} (submission {submission_id}).",
                            task_id.0
                        ),
                    });
                }
            };

        // R4-03: Map transport delivery faithfully without inflating Queued->Forwarded or Forwarded->Applied.
        let sub_delivery = match steer_delivery {
            SteerDelivery::Queued => SubmissionDelivery::Stored,
            SteerDelivery::Forwarded => SubmissionDelivery::Forwarded,
        };

        let commit_res = {
            let mut ops = self.0.operators.lock().await;
            let Some(op) = ops.active.get_mut(&task_id) else {
                // Turn settled while steer was in flight: preserve actual delivery status, never claim Running.
                let _ = store.record_submission(
                    submission_id,
                    session_id,
                    task_id.0,
                    fingerprint,
                    DeliveryMode::Steer,
                    SubmissionDisposition::Steered,
                    sub_delivery,
                    Some(rev),
                );
                return Ok(IpcResponse::Error {
                    code: "turn_changed".into(),
                    message: format!(
                        "operator task {} finished before steer could be committed",
                        task_id.0
                    ),
                });
            };
            if op.cancelling {
                // R4-04: Cancel already marked this turn `Cancelling` while steer ACK was in flight.
                // Preserve actual delivery on the submission record, NEVER bump `op.rev`, and NEVER
                // overwrite `Cancelling` back to `Running`.
                let current_rev = op.rev;
                drop(ops);
                if let Err(db_err) = store.record_submission(
                    submission_id,
                    session_id,
                    task_id.0,
                    fingerprint,
                    DeliveryMode::Steer,
                    SubmissionDisposition::Steered,
                    sub_delivery,
                    Some(current_rev),
                ) {
                    tracing::error!(%session_id, %submission_id, %db_err, "failed to preserve late steer delivery on cancelling turn");
                }
                self.notify_operator_update();
                return Ok(IpcResponse::Error {
                    code: "task_cancelling".into(),
                    message: format!(
                        "operator task {} is cancelling; late steer ack preserved on submission {submission_id}",
                        task_id.0
                    ),
                });
            }
            let committed = op.rev.max(rev);
            op.rev = committed;
            op.submissions
                .insert(submission_id, (text.clone(), committed, steer_delivery));
            let mut history = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = history.iter_mut().find(|e| e.id == task_id && e.is_operator) {
                entry.rev = committed;
            }
            committed
        };
        let committed_rev = commit_res;

        // R4-02: Commit turn rev + submission delivery atomically and surface DB failures instead
        // of silently logging and returning a clean Ack.
        if let Err(err) = store.commit_steer_submission(
            submission_id,
            session_id,
            task_id.0,
            fingerprint,
            sub_delivery,
            committed_rev,
        ) {
            tracing::error!(%session_id, task_id = %task_id.0, %submission_id, %err, "failed to persist committed steer revision/submission");
            self.record_progress(
                task_id,
                format!("steer:{submission_id}:persist_failed:{committed_rev}"),
            );
            self.notify_operator_update();
            return Ok(IpcResponse::OperatorRunError(
                crate::daemon::RequestError::new(
                    "steer_persist_failed",
                    format!(
                        "steer rev={committed_rev} was delivered ({sub_delivery:?}) to task {} (submission {submission_id}) but persisting turn/submission state failed: {}",
                        task_id.0, err.message
                    ),
                )
                .with_admitted(true)
                .with_task_id(task_id.0)
                .with_submission_id(submission_id),
            ));
        }
        if let Err(err) = store.append_event(
            session_id,
            &OperatorTraceEventInput {
                task_id: task_id.0,
                rev: committed_rev,
                kind: "steer".into(),
                summary: format!("Steered (rev={committed_rev}): {text}"),
                tool: None,
                call_id: None,
                target: None,
                tile: None,
                observation_id: None,
                delivery: None,
                elapsed_ms: None,
                artifact_ids: Vec::new(),
            },
        ) {
            tracing::warn!(%session_id, task_id = %task_id.0, %err, "failed to append steer trace event");
        }
        self.notify_operator_update();

        let task_view = self.operator_status_view(task_id, 0, None).ok();
        Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
            session_id,
            task_id: task_id.0,
            submission_id,
            disposition: SubmissionDisposition::Steered,
            delivery: sub_delivery,
            state: OperatorSessionState::Running,
            rev: Some(committed_rev),
            queue_position: None,
            binding: task_view.as_ref().and_then(|v| v.binding.clone()),
            resources: task_view
                .as_ref()
                .map(|v| v.resources.clone())
                .unwrap_or_default(),
            task_view,
        }))
    }

    /// Operator v2 unified control entrypoint (`discover` / `list` / `status` / `inspect` /
    /// `artifact` / `wait` / `cancel`) (blueprint §六, §七).
    pub(super) async fn operator_control_v2(&self, control: OperatorControlV2) -> Response {
        if self.0.operator_runner.is_none() {
            return Ok(IpcResponse::Error {
                code: "operator_unavailable".into(),
                message: "Operator runner is not mounted on this daemon instance".into(),
            });
        }
        if let Err(err) = control.validate() {
            return Ok(IpcResponse::Error {
                code: err.code.into(),
                message: err.detail,
            });
        }
        let store = match self.operator_store() {
            Ok(s) => s,
            Err((code, message)) => return Ok(IpcResponse::Error { code, message }),
        };

        match control {
            OperatorControlV2::Discover {
                scope,
                topic,
                engine,
                provider,
                target,
                refresh,
                cursor,
                limit,
            } => {
                let Some(runner) = self.0.operator_runner.clone() else {
                    return Ok(IpcResponse::Error {
                        code: "operator_unavailable".into(),
                        message: "Operator runner is not mounted on this daemon instance".into(),
                    });
                };
                let req = DiscoverRequest {
                    scope,
                    topic,
                    engine,
                    provider,
                    target,
                    refresh,
                    cursor,
                    limit,
                };
                let config_snapshot = self.in_force().clone();
                let config_path = self.0.config.clone();
                let ipc_endpoint = self.ipc_endpoint();
                match runner
                    .discover(config_snapshot, config_path, ipc_endpoint, req)
                    .await
                {
                    Ok(resp) => Ok(IpcResponse::OperatorControlV2(
                        OperatorControlV2Response::Discover(resp),
                    )),
                    Err(err) => Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    }),
                }
            }
            OperatorControlV2::List {
                cursor,
                limit,
                active_only,
            } => match store.list_sessions(cursor.as_deref(), limit, active_only) {
                Ok(page) => Ok(IpcResponse::OperatorControlV2(
                    OperatorControlV2Response::List(page),
                )),
                Err(err) => Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                }),
            },
            OperatorControlV2::Status {
                session_id,
                task_id,
                submission_id,
                active,
                after_seq,
                limit,
            } => {
                if active
                    && session_id.is_none()
                    && task_id.is_none()
                    && submission_id.is_none()
                {
                    return match store.list_sessions(None, limit, true) {
                        Ok(page) => Ok(IpcResponse::OperatorControlV2(
                            OperatorControlV2Response::Status(OperatorStatusResponse {
                                session: None,
                                task: None,
                                submission: None,
                                active_sessions: page.sessions,
                            }),
                        )),
                        Err(err) => Ok(IpcResponse::Error {
                            code: err.code.into(),
                            message: err.message,
                        }),
                    };
                }

                let submission = if let Some(sub_id) = submission_id {
                    match store.lookup_submission(sub_id) {
                        Ok(Some(s)) => Some(s),
                        Ok(None) => {
                            let is_pending = self
                                .0
                                .inflight_submissions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .contains_key(&sub_id);
                            if is_pending {
                                return Ok(IpcResponse::Error {
                                    code: "submission_pending".into(),
                                    message: format!(
                                        "submission {sub_id} is still resolving targets before turn creation"
                                    ),
                                });
                            }
                            None
                        }
                        Err(err) => {
                            return Ok(IpcResponse::Error {
                                code: err.code.into(),
                                message: err.message,
                            });
                        }
                    }
                } else {
                    None
                };

                let mut resolved_task_id = task_id.or_else(|| submission.as_ref().map(|s| s.task_id));
                let mut resolved_session_id =
                    session_id.or_else(|| submission.as_ref().map(|s| s.session_id));

                if resolved_session_id.is_none()
                    && let Some(tid) = resolved_task_id
                    && let Ok(Some(turn)) = store.load_turn(tid)
                {
                    resolved_session_id = Some(turn.session_id);
                }

                let session = if let Some(sid) = resolved_session_id {
                    store.load_session_summary(sid).ok().flatten()
                } else {
                    None
                };

                if resolved_task_id.is_none()
                    && let Some(ref sess) = session
                {
                    resolved_task_id = sess.active_task_id.or(sess.head_task_id);
                }

                let task = if let Some(tid) = resolved_task_id {
                    match self.operator_status_view(JobRef(tid), after_seq.unwrap_or(0), limit) {
                        Ok(view) => Some(view),
                        Err((code, message)) => {
                            if code == "invalid_cursor" || code == "invalid_request" {
                                return Ok(IpcResponse::Error { code, message });
                            }
                            None
                        }
                    }
                } else {
                    None
                };

                let active_sessions = if active {
                    store
                        .list_sessions(None, limit, true)
                        .map(|p| p.sessions)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                if session.is_none() && task.is_none() && submission.is_none() && !active {
                    return Ok(IpcResponse::Error {
                        code: "unknown_task".into(),
                        message: "no matching operator session, task, or submission found".into(),
                    });
                }

                Ok(IpcResponse::OperatorControlV2(
                    OperatorControlV2Response::Status(OperatorStatusResponse {
                        session,
                        task,
                        submission,
                        active_sessions,
                    }),
                ))
            }
            OperatorControlV2::Inspect {
                session_id,
                task_id,
                cursor,
                limit,
            } => match store.inspect_events(session_id, task_id, cursor.as_deref(), limit) {
                Ok(page) => Ok(IpcResponse::OperatorControlV2(
                    OperatorControlV2Response::Inspect(page),
                )),
                Err(err) => Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                }),
            },
            OperatorControlV2::Artifact {
                task_id,
                artifact_id,
                offset,
                length,
            } => {
                let store_bg = Arc::clone(&store);
                let res = tokio::task::spawn_blocking(move || {
                    store_bg.read_artifact_chunk(task_id, &artifact_id, offset, length)
                })
                .await;
                match res {
                    Ok(Ok(chunk)) => Ok(IpcResponse::OperatorControlV2(
                        OperatorControlV2Response::Artifact(chunk),
                    )),
                    Ok(Err(err)) => Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    }),
                    Err(join_err) => Ok(IpcResponse::Error {
                        code: "artifact_unavailable".into(),
                        message: format!("artifact read task failed: {join_err}"),
                    }),
                }
            }
            OperatorControlV2::Wait { tasks, wait_ms } => {
                self.operator_wait_v2(&store, tasks, wait_ms).await
            }
            OperatorControlV2::Cancel { task_id } => {
                self.operator_cancel_v2(&store, task_id).await
            }
        }
    }

    async fn operator_wait_v2(
        &self,
        store: &OperatorStore,
        task_ids: Vec<Uuid>,
        wait_ms: u64,
    ) -> Response {
        if task_ids.is_empty() {
            return Ok(IpcResponse::Error {
                code: "invalid_request".into(),
                message: "wait requires at least one task_id".into(),
            });
        }

        let mut updates = self.subscribe_operator_updates();
        let wait_duration = Duration::from_millis(wait_ms);
        let deadline = Instant::now() + wait_duration;

        loop {
            // Snapshot watch version BEFORE querying SQLite so any concurrent commit makes
            // `updates.changed().await` return immediately with zero lost wakeups.
            let _ = updates.borrow_and_update();

            let (ready, pending) = match self.snapshot_wait_targets(store, &task_ids) {
                Ok(pair) => pair,
                Err((code, message)) => return Ok(IpcResponse::Error { code, message }),
            };

            if !ready.is_empty() || wait_duration.is_zero() || Instant::now() >= deadline {
                return Ok(IpcResponse::OperatorControlV2(
                    OperatorControlV2Response::Wait(OperatorWaitResponse {
                        timed_out: ready.is_empty(),
                        ready,
                        pending,
                    }),
                ));
            }

            tokio::select! {
                biased;
                changed = updates.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {}
                _ = self.0.cancel.cancelled() => break,
            }
        }

        let (ready, pending) = match self.snapshot_wait_targets(store, &task_ids) {
            Ok(pair) => pair,
            Err((code, message)) => return Ok(IpcResponse::Error { code, message }),
        };
        Ok(IpcResponse::OperatorControlV2(
            OperatorControlV2Response::Wait(OperatorWaitResponse {
                timed_out: ready.is_empty(),
                ready,
                pending,
            }),
        ))
    }

    fn snapshot_wait_targets(
        &self,
        store: &OperatorStore,
        task_ids: &[Uuid],
    ) -> Result<(Vec<WaitTaskState>, Vec<WaitTaskState>), (String, String)> {
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        for &tid in task_ids {
            let failed_overlay = self
                .0
                .failed_settlements
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&tid)
                .cloned();
            let turn_opt = store
                .load_turn(tid)
                .map_err(|e| (e.code.to_owned(), e.message))?;
            let Some(turn) = turn_opt else {
                if let Some(overlay) = failed_overlay {
                    ready.push(WaitTaskState {
                        task_id: tid,
                        session_id: Some(overlay.session_id),
                        state: TaskState::Finished,
                        session_state: Some(overlay.next_session_state),
                        pending_input: overlay.pending_input,
                        receipt: Some(overlay.receipt),
                    });
                    continue;
                }
                return Err((
                    "unknown_task".to_owned(),
                    format!("operator task {tid} not found"),
                ));
            };
            let is_queued = store.is_task_queued(tid).unwrap_or(false);
            let sess = store.load_session(turn.session_id).ok().flatten();
            let mut state = turn.state;
            let mut receipt = turn.receipt;
            let mut sess_state = sess.as_ref().map(|s| s.state);
            let mut pending_input = sess
                .as_ref()
                .filter(|s| s.head_task_id == Some(tid))
                .and_then(|s| s.pending_input.clone());

            if let Some(overlay) = failed_overlay
                && (state != TaskState::Finished || receipt.is_none())
            {
                state = TaskState::Finished;
                receipt = Some(overlay.receipt);
                sess_state = Some(overlay.next_session_state);
                pending_input = overlay.pending_input;
            }

            let is_ready = !is_queued && state == TaskState::Finished;
            let entry = WaitTaskState {
                task_id: tid,
                session_id: Some(turn.session_id),
                state,
                session_state: sess_state,
                pending_input,
                receipt: if is_ready { receipt } else { None },
            };
            if is_ready {
                ready.push(entry);
            } else {
                pending.push(entry);
            }
        }
        Ok((ready, pending))
    }

    async fn operator_cancel_v2(&self, store: &OperatorStore, tid: Uuid) -> Response {
        // Case 1: Cancel a queued turn before it starts.
        if let Ok(Some((sid, receipt))) = store.cancel_queued_turn(tid) {
            self.notify_operator_update();
            return Ok(IpcResponse::OperatorControlV2(
                OperatorControlV2Response::Cancel(OperatorCancelResponse {
                    task_id: tid,
                    session_id: Some(sid),
                    state: TaskState::Finished,
                    frozen_queued_tasks: Vec::new(),
                    receipt: Some(receipt),
                }),
            ));
        }

        // Case 2: Cancel a launching (dequeued / resolving resources, R4-04) OR active turn
        // + freeze all queued follow-ups on its session.
        let active_session_id = {
            let mut ops = self.0.operators.lock().await;
            if let Some(launching) = ops.launching.get_mut(&JobRef(tid)) {
                let sid = launching.session_id;
                if !launching.cancelling {
                    {
                        let mut guard = launching
                            .cancel_reason
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(OperatorCancelReason::CallerCancelled);
                        }
                    }
                    launching.cancelling = true;
                    self.set_operator_cancelling(JobRef(tid));
                    launching.cancel.cancel();
                }
                Some(sid)
            } else if let Some(op) = ops.active.get_mut(&JobRef(tid)) {
                let sid = op.session_id;
                if !op.cancelling {
                    {
                        let mut guard =
                            op.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(OperatorCancelReason::CallerCancelled);
                        }
                    }
                    op.cancelling = true;
                    self.set_operator_cancelling(JobRef(tid));
                    op.cancel.cancel();
                }
                Some(sid)
            } else {
                None
            }
        };

        let mut frozen_queued_tasks = Vec::new();
        if let Some(sid) = active_session_id {
            if let Ok(frozen) = store.freeze_queued_turns(sid) {
                frozen_queued_tasks = frozen;
            }
            self.notify_operator_update();
            let view = self.operator_status_view(JobRef(tid), 0, None).ok();
            return Ok(IpcResponse::OperatorControlV2(
                OperatorControlV2Response::Cancel(OperatorCancelResponse {
                    task_id: tid,
                    session_id: Some(sid),
                    state: view.as_ref().map_or(TaskState::Cancelling, |v| v.state),
                    frozen_queued_tasks,
                    receipt: view.and_then(|v| v.receipt),
                }),
            ));
        }

        // Case 3: Idempotent cancel on an already-finished task.
        if let Ok(Some(turn)) = store.load_turn(tid) {
            return Ok(IpcResponse::OperatorControlV2(
                OperatorControlV2Response::Cancel(OperatorCancelResponse {
                    task_id: tid,
                    session_id: Some(turn.session_id),
                    state: turn.state,
                    frozen_queued_tasks: Vec::new(),
                    receipt: turn.receipt,
                }),
            ));
        }

        Ok(IpcResponse::Error {
            code: "unknown_task".into(),
            message: format!("operator task {tid} not found"),
        })
    }
}
