//! Single host-owned Operator evidence verification and receipt settlement function.
//!
//! Shared identically by BYOK and SkyDive execution paths (design §3.6).
//! Model claims never set `verified: true`, never forge `observation_id`, and never
//! bypass fresh independent host readback or full-output secret redaction.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use cua_contract::{AxStatus, AxSummary, ObservationMeta, WindowInfo};
use deskdive::{
    control::ExecutionMode,
    daemon::{
        AcceptanceCriterion, ActionDeliveryRecord, BindingReport, CriterionCheck, CriterionWhen,
        OPERATOR_SCHEMA_VERSION, OperatorArtifact, OperatorBlocker, OperatorCancelReason,
        OperatorEngine, OperatorMode, OperatorReceipt, OperatorStatus, SideFind, TargetBinding,
        VerificationEvidence, VerificationKind, VerificationResult, WaitForSpec,
    },
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    operator::delivery::{
        AcceptedOperatorReport, CheckpointEvidenceRecord, ModelReportStatus,
    },
    redact::redact_text,
};

/// Default Win32 AX value text cap (`src/desktop/win32/a11y_host.rs`).
pub const DEFAULT_AX_TEXT_CAP_CHARS: usize = 200;

/// Retrieval IDs and producer sequence numbers are independent, including on RFB.
#[derive(Clone, Debug)]
pub struct ObservationId {
    pub id: String,
    pub source_seq: Option<u64>,
}

impl From<&str> for ObservationId {
    fn from(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            source_seq: None,
        }
    }
}

/// Fresh host observation snapshot bound to a concrete task target or surface tile.
#[derive(Clone, Debug)]
pub struct HostObservationSample {
    pub observation_id: ObservationId,
    pub at_ms: u64,
    pub target: String,
    pub tile: Option<String>,
    pub derived_from_source: bool,
    pub is_placeholder: bool,
    pub active_window: Option<WindowInfo>,
    pub accessibility: Option<AxSummary>,
    pub bound_monitor_id: Option<String>,
    pub observed_monitor_id: Option<String>,
    pub active_window_on_bound_monitor: Option<bool>,
    pub ax_text_cap_chars: Option<usize>,
    pub artifact_id: Option<String>,
    /// Complete enumerated visible window titles when available (`None` = incomplete/not enumerated).
    pub windows: Option<Vec<String>>,
    /// True only when the accessibility tree was traversed completely without truncation or error.
    pub ax_complete: bool,
    /// Optional non-AX text readback (e.g. from phone/remote/tool readback) for `text_contains`.
    pub observed_text: Option<String>,
}

impl HostObservationSample {
    /// Construct a host sample from a live `ObservationMeta` returned by `DesktopE1Runtime`.
    #[must_use]
    pub fn from_observation_meta(
        meta: &ObservationMeta,
        target: String,
        tile: Option<String>,
        bound_monitor_id: Option<&str>,
        ax_text_cap_chars: Option<usize>,
        artifact_id: Option<String>,
        windows: Option<Vec<String>>,
    ) -> Self {
        let active_window_on_bound_monitor = bound_monitor_id.map(|bound_id| {
            let monitor_matches = meta
                .monitor_id
                .as_deref()
                .is_none_or(|obs_id| obs_id.eq_ignore_ascii_case(bound_id));
            if !monitor_matches {
                return false;
            }
            let Some(mon) = meta
                .monitors
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(bound_id))
            else {
                return monitor_matches;
            };
            let Some(win_bounds) = meta.active_window.as_ref().and_then(|w| w.bounds) else {
                return true;
            };
            let cx = win_bounds.x + (win_bounds.width as i32) / 2;
            let cy = win_bounds.y + (win_bounds.height as i32) / 2;
            let mb = mon.bounds;
            cx >= mb.x
                && cx < mb.x + mb.width as i32
                && cy >= mb.y
                && cy < mb.y + mb.height as i32
        });

        let ax_complete = meta.accessibility.as_ref().is_some_and(|ax| {
            let detail_clean = ax.detail.as_deref().is_none_or(|d| {
                let lower = d.to_ascii_lowercase();
                !lower.contains("truncat")
                    && !lower.contains("limit")
                    && !lower.contains("partial")
                    && !lower.contains("incomplete")
                    && !lower.contains("cap")
                    && !lower.contains("overflow")
                    && !lower.contains("timeout")
            });
            // X-01: Treat a node list that hit the hard default/host cap as potentially
            // truncated when no explicit completion guarantee is present.
            let hit_node_cap = ax.nodes.len() >= cua_contract::DEFAULT_A11Y_MAX_NODES as usize;
            ax.status == AxStatus::Ok && detail_clean && !hit_node_cap
        });

        Self {
            observation_id: ObservationId {
                id: meta.observation_id.to_string(),
                source_seq: Some(meta.observation_id),
            },
            at_ms: now_ms(),
            target,
            tile,
            derived_from_source: meta.derived_from_source,
            is_placeholder: false,
            active_window: meta.active_window.clone(),
            accessibility: meta.accessibility.clone(),
            bound_monitor_id: bound_monitor_id.map(str::to_owned),
            observed_monitor_id: meta.monitor_id.clone(),
            active_window_on_bound_monitor,
            ax_text_cap_chars,
            artifact_id,
            windows,
            ax_complete,
            observed_text: None,
        }
    }

    /// Construct a host-anchored delivery sample for pure-software (`target: null`) tool contracts
    /// that bind zero physical displays/cameras (blueprint §二, §三).
    #[must_use]
    pub fn pure_tools(
        task_id: Uuid,
        target: String,
        tag: &str,
        observed_text: Option<String>,
    ) -> Self {
        Self {
            observation_id: ObservationId {
                id: format!("pure-tools:{}:{tag}", task_id.simple()),
                source_seq: None,
            },
            at_ms: now_ms(),
            target,
            tile: None,
            derived_from_source: false,
            is_placeholder: false,
            active_window: None,
            accessibility: None,
            bound_monitor_id: None,
            observed_monitor_id: None,
            active_window_on_bound_monitor: None,
            ax_text_cap_chars: None,
            artifact_id: None,
            windows: None,
            ax_complete: false,
            observed_text,
        }
    }

    #[must_use]
    pub fn is_valid_fresh_readback(&self, min_exclusive_obs_id: Option<u64>) -> bool {
        if self.observation_id.id.trim().is_empty() || self.derived_from_source || self.is_placeholder {
            return false;
        }
        if self.active_window_on_bound_monitor == Some(false) {
            return false;
        }
        min_exclusive_obs_id.is_none_or(|min| self.observation_id.source_seq.is_some_and(|seq| seq > min))
    }
}

/// Complete host input into [`settle_operator_receipt`].
pub struct SettlementInput {
    pub schema_version: u32,
    pub task_id: Uuid,
    pub session_id: Option<String>,
    pub engine: OperatorEngine,
    pub mode: OperatorMode,
    pub execution_mode: ExecutionMode,
    pub criteria: Vec<AcceptanceCriterion>,
    pub targets: Vec<TargetBinding>,
    pub rev: u64,
    pub has_pending_steer: bool,
    pub has_unknown_delivery: bool,
    pub binding: Option<BindingReport>,
    pub action_deliveries: Vec<ActionDeliveryRecord>,
    pub accepted_report: Option<AcceptedOperatorReport>,
    pub checkpoints: HashMap<String, CheckpointEvidenceRecord>,
    pub final_samples: Vec<HostObservationSample>,
    /// Numeric observation ID recorded before or at the last mutating action; final readback must be newer when actions ran.
    pub min_fresh_observation_id: Option<u64>,
    pub actions_planned: u64,
    pub actions_executed: u64,
    pub cost_micro_usd: Option<u64>,
    pub elapsed_ms: u64,
    pub artifacts: Vec<OperatorArtifact>,
    pub warnings: Vec<String>,
    pub cleanup_confirmed: bool,
    pub cancel_reason: Option<OperatorCancelReason>,
    pub host_blocker: Option<(OperatorStatus, OperatorBlocker)>,
}

/// Single authoritative settlement function projecting host facts + model findings into an [`OperatorReceipt`].
#[must_use]
pub fn settle_operator_receipt(input: SettlementInput) -> OperatorReceipt {
    settle_operator_receipt_with_wait_for(input, &HashMap::new())
}

/// Authoritative settlement function consuming both host observations and any host-run
/// [`evaluate_wait_for`] convergence outcomes (blueprint §五, §六).
#[must_use]
pub fn settle_operator_receipt_with_wait_for(
    input: SettlementInput,
    wait_for_outcomes: &HashMap<String, WaitForOutcome>,
) -> OperatorReceipt {
    settle_operator_receipt_with_wait_for_and_tile_freshness(
        input,
        wait_for_outcomes,
        &HashMap::new(),
    )
}

/// Authoritative settlement function additionally accepting per-tile pre-action frame
/// watermarks (`tile_id -> last_pre_action_seq`) so stale pre-action keepalives on one tile
/// are never accepted as post-action proof even when another tile refreshed (R4-10).
#[must_use]
pub fn settle_operator_receipt_with_wait_for_and_tile_freshness(
    input: SettlementInput,
    wait_for_outcomes: &HashMap<String, WaitForOutcome>,
    per_tile_min_fresh: &HashMap<String, u64>,
) -> OperatorReceipt {
    let default_target = input
        .targets
        .first()
        .map(|t| t.target.clone())
        .unwrap_or_else(|| "local:desktop".into());

    let mut warnings: Vec<String> = input
        .warnings
        .into_iter()
        .map(|w| redact_text(&w))
        .collect();

    // Build finding lookup from accepted model report (if any).
    let mut final_findings: HashMap<&str, &str> = HashMap::new();
    if let Some(ref accepted) = input.accepted_report {
        for f in &accepted.report.findings {
            final_findings.insert(f.criterion_id.as_str(), f.observed.as_str());
        }
    }

    // Evaluate every acceptance criterion independently from host samples.
    let mut evidence = Vec::with_capacity(input.criteria.len());
    for criterion in &input.criteria {
        let effective_tile = criterion.tile.as_deref().or_else(|| {
            if input.targets.len() == 1 {
                input.targets[0].tile.as_deref()
            } else {
                None
            }
        });
        let tile_min_fresh = if input.actions_executed > 0 {
            effective_tile
                .and_then(|tid| per_tile_min_fresh.get(tid).copied())
                .or(input.min_fresh_observation_id)
        } else {
            None
        };
        let ev = evaluate_criterion(
            criterion,
            &default_target,
            &input.targets,
            &final_findings,
            &input.checkpoints,
            &input.final_samples,
            input
                .accepted_report
                .as_ref()
                .and_then(|r| r.final_sample.as_ref()),
            tile_min_fresh,
            wait_for_outcomes.get(&criterion.id),
        );
        evidence.push(ev);
    }

    // Project all untrusted side_finds without silent truncation.
    let side_finds: Vec<SideFind> = input
        .accepted_report
        .as_ref()
        .map(|accepted| {
            accepted
                .report
                .side_finds
                .iter()
                .map(|n| SideFind {
                    category: n.category,
                    title: redact_text(&n.title),
                    detail: redact_text(&n.detail),
                    anchor: redact_text(&n.anchor),
                    trusted: false,
                })
                .collect()
        })
        .unwrap_or_default();

    if !input.cleanup_confirmed && !warnings.iter().any(|w| w == "cleanup_unconfirmed") {
        warnings.push("cleanup_unconfirmed".to_owned());
    }

    let (mut status, mut summary, mut blocker) = if let Some(reason) = input.cancel_reason {
        let code = reason.blocker_code();
        let detail: String = match reason {
            OperatorCancelReason::CallerCancelled => "Task cancelled by caller request.".into(),
            OperatorCancelReason::Timeout => "Task exceeded its monotonic budget timeout.".into(),
            OperatorCancelReason::HumanTakeover => {
                "Human takeover became active; automation stopped immediately.".into()
            }
            OperatorCancelReason::EmergencyStop => {
                "Emergency stop activated; held inputs released.".into()
            }
            OperatorCancelReason::SessionStopped => {
                "Host session stopped before task completion.".into()
            }
        };
        let next_step = match reason {
            OperatorCancelReason::HumanTakeover => {
                "Complete manual action, clear takeover, then submit a fresh contract.".into()
            }
            OperatorCancelReason::Timeout => {
                "Inspect partial evidence and issue a narrower follow-up contract.".into()
            }
            _ => "Inspect destination state before deciding whether to submit a new contract."
                .into(),
        };
        (
            reason.status(),
            detail.clone(),
            Some(OperatorBlocker {
                code: code.into(),
                detail,
                next_step,
                screenshot_path: None,
            }),
        )
    } else if let Some((host_status, host_blocker)) = input.host_blocker {
        let summary = if host_blocker.detail.trim().is_empty() {
            format!("Task stopped with {}.", host_blocker.code)
        } else {
            host_blocker.detail.clone()
        };
        (host_status, summary, Some(host_blocker))
    } else if let Some(ref accepted) = input.accepted_report {
        match accepted.report.status {
            ModelReportStatus::Completed => {
                (OperatorStatus::Completed, accepted.report.summary.clone(), None)
            }
            ModelReportStatus::NeedsHuman => {
                let b = accepted.report.blocker.as_ref().map(|b| OperatorBlocker {
                    code: b.code.clone(),
                    detail: b.detail.clone(),
                    next_step: b.next_step.clone(),
                    screenshot_path: first_screenshot_path(&input.artifacts),
                });
                (OperatorStatus::NeedsHuman, accepted.report.summary.clone(), b)
            }
            ModelReportStatus::Blocked => {
                let b = accepted.report.blocker.as_ref().map(|b| OperatorBlocker {
                    code: b.code.clone(),
                    detail: b.detail.clone(),
                    next_step: b.next_step.clone(),
                    screenshot_path: first_screenshot_path(&input.artifacts),
                });
                (OperatorStatus::Blocked, accepted.report.summary.clone(), b)
            }
        }
    } else if !input.cleanup_confirmed {
        (
            OperatorStatus::Failed,
            "Task stopped without a terminal report and input/session cleanup could not be confirmed."
                .to_owned(),
            Some(OperatorBlocker {
                code: "cleanup_unconfirmed".into(),
                detail: "Host could not confirm held input release or session cleanup.".into(),
                next_step: "Inspect local desktop input state and destination before retrying."
                    .into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            }),
        )
    } else {
        (
            OperatorStatus::Failed,
            "Model finished without delivering a valid OperatorReport JSON.".to_owned(),
            Some(OperatorBlocker {
                code: "invalid_report".into(),
                detail: "No valid terminal OperatorReport was delivered via send_user_message."
                    .into(),
                next_step: "Inspect destination state and retry with a fresh contract.".into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            }),
        )
    };

    // Host invariants override model completion claims for hard mismatches / DryRun / pending steer.
    if status == OperatorStatus::Completed {
        // Execute mode cannot claim completion on DryRun.
        if input.mode == OperatorMode::Execute && input.execution_mode == ExecutionMode::DryRun {
            status = OperatorStatus::Blocked;
            blocker = Some(OperatorBlocker {
                code: "mode_blocked".into(),
                detail: format!(
                    "DryRun mode only planned {} step(s) and executed 0; execute contract was not carried out.",
                    input.actions_planned
                ),
                next_step: "Switch execution mode out of DryRun and issue a fresh contract.".into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            });
        } else if evidence
            .iter()
            .any(|e| e.result == VerificationResult::Missing)
        {
            let missing_ids: Vec<&str> = evidence
                .iter()
                .filter(|e| e.result == VerificationResult::Missing)
                .map(|e| e.criterion_id.as_str())
                .collect();
            status = OperatorStatus::Blocked;
            blocker = Some(OperatorBlocker {
                code: "evidence_missing".into(),
                detail: format!(
                    "Missing fresh host observation or evidence for criterion(s): {}",
                    missing_ids.join(", ")
                ),
                next_step: "Re-observe the target and submit a follow-up contract.".into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            });
        } else if evidence
            .iter()
            .any(|e| e.result == VerificationResult::Mismatch)
        {
            let mismatch_ids: Vec<&str> = evidence
                .iter()
                .filter(|e| e.result == VerificationResult::Mismatch)
                .map(|e| e.criterion_id.as_str())
                .collect();
            status = OperatorStatus::Blocked;
            blocker = Some(OperatorBlocker {
                code: "verification_mismatch".into(),
                detail: format!(
                    "Independent host readback did not match expected check for criterion(s): {}",
                    mismatch_ids.join(", ")
                ),
                next_step: "Inspect observed values in verification_evidence and re-verify target state.".into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            });
        } else if evidence
            .iter()
            .any(|e| e.result == VerificationResult::Unknown)
        {
            let unknown_ids: Vec<&str> = evidence
                .iter()
                .filter(|e| e.result == VerificationResult::Unknown)
                .map(|e| e.criterion_id.as_str())
                .collect();
            status = OperatorStatus::Blocked;
            blocker = Some(OperatorBlocker {
                code: "verification_unknown".into(),
                detail: format!(
                    "Host could not prove criterion(s) due to incomplete/unavailable observation: {}",
                    unknown_ids.join(", ")
                ),
                next_step: "Capture a complete host observation and re-verify before assuming state."
                    .into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            });
        } else if input.has_pending_steer {
            status = OperatorStatus::Blocked;
            blocker = Some(OperatorBlocker {
                code: "evidence_missing".into(),
                detail: "Pending steering revision was not acknowledged before completion.".into(),
                next_step: "Inspect current state and submit a new contract if needed.".into(),
                screenshot_path: first_screenshot_path(&input.artifacts),
            });
        }
    }

    let effective_has_unknown_delivery = input.has_unknown_delivery
        || input
            .action_deliveries
            .iter()
            .any(|d| d.delivery.is_uncertain_or_unknown());
    if effective_has_unknown_delivery
        && !warnings.iter().any(|w| w.contains("delivery_uncertain"))
    {
        warnings.push(
            "delivery_uncertain: one or more write actions had uncertain delivery outcome; inspect action_deliveries."
                .to_owned(),
        );
    }

    let completed = status == OperatorStatus::Completed;
    // R4-12: Separate "state already satisfied" from "write in this turn verified".
    // Do NOT block `completed` when 0 actions ran (pre-existing state can validly satisfy the goal),
    // but an `Execute` contract cannot claim `verified: true` without actual delivered write evidence.
    let execute_zero_actions =
        completed && input.mode == OperatorMode::Execute && input.actions_executed == 0;
    if execute_zero_actions
        && !evidence.is_empty()
        && !warnings
            .iter()
            .any(|w| w.contains("state_already_satisfied_zero_actions"))
    {
        warnings.push(
            "state_already_satisfied_zero_actions: criteria matched with 0 executed actions; write not verified in this turn."
                .to_owned(),
        );
    }
    let verified = completed
        && !execute_zero_actions
        && !evidence.is_empty()
        && evidence.iter().all(|e| {
            e.result == VerificationResult::Matched
                && e.kind.is_machine_check()
                && e.observation_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
        })
        && !input.has_pending_steer
        && !effective_has_unknown_delivery
        && input.cleanup_confirmed;

    // Redact all text outputs.
    summary = redact_text(if summary.trim().is_empty() {
        "Operator task ended."
    } else {
        summary.trim()
    });
    if let Some(ref mut b) = blocker {
        b.detail = redact_text(&b.detail);
        b.next_step = redact_text(&b.next_step);
        if let Some(ref mut path) = b.screenshot_path {
            *path = redact_text(path);
        }
    }

    let receipt_schema_version = if input.schema_version == 0 {
        OPERATOR_SCHEMA_VERSION
    } else {
        input.schema_version
    };

    OperatorReceipt {
        schema_version: receipt_schema_version,
        task_id: input.task_id,
        session_id: input.session_id.map(|s| redact_text(&s)),
        engine: input.engine,
        targets: input.targets,
        rev: input.rev,
        status,
        completed,
        verified,
        summary,
        verification_evidence: evidence,
        blocker,
        artifacts: input.artifacts,
        side_finds,
        actions_planned: input.actions_planned,
        actions_executed: input.actions_executed,
        cost_micro_usd: input.cost_micro_usd,
        elapsed_ms: input.elapsed_ms,
        warnings,
        binding: input.binding,
        action_deliveries: input.action_deliveries,
        has_unknown_delivery: effective_has_unknown_delivery,
    }
}

fn verification_kind_for_check(check: &CriterionCheck) -> VerificationKind {
    match check {
        CriterionCheck::WindowTitleEq { .. } => VerificationKind::WindowTitleEq,
        CriterionCheck::AxValueEq { .. } => VerificationKind::AxValueEq,
        CriterionCheck::WindowPresent { .. } => VerificationKind::WindowPresent,
        CriterionCheck::AxPresent { .. } => VerificationKind::AxPresent,
        CriterionCheck::TextContains { .. } => VerificationKind::TextContains,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_criterion(
    criterion: &AcceptanceCriterion,
    default_target: &str,
    targets: &[TargetBinding],
    final_findings: &HashMap<&str, &str>,
    checkpoints: &HashMap<String, CheckpointEvidenceRecord>,
    final_samples: &[HostObservationSample],
    report_final_sample: Option<&HostObservationSample>,
    min_fresh_obs_id: Option<u64>,
    wait_for_outcome: Option<&WaitForOutcome>,
) -> VerificationEvidence {
    let resolved_target = criterion
        .tile
        .as_deref()
        .and_then(|tile_id| {
            targets
                .iter()
                .find(|t| t.tile.as_deref() == Some(tile_id))
                .map(|t| t.target.clone())
        })
        .unwrap_or_else(|| default_target.to_owned());

    // If the host ran `evaluate_wait_for` for this criterion, its convergence outcome and
    // settled sample are authoritative (OP2-RUST-1 / blueprint §五, §六).
    if let Some(wf) = criterion.wait_for.as_ref()
        && let Some(outcome) = wait_for_outcome
    {
        if outcome.result != VerificationResult::Matched {
            let sample = outcome.stable_sample.as_ref();
            return VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample
                    .map(|s| s.target.clone())
                    .unwrap_or_else(|| resolved_target.clone()),
                kind: verification_kind_for_check(&wf.check),
                result: outcome.result,
                observed: redact_text(&outcome.observed),
                observation_id: sample.map(|s| s.observation_id.id.clone()),
                at_ms: sample.map_or_else(now_ms, |s| s.at_ms),
                artifact_id: sample.and_then(|s| s.artifact_id.clone()),
            };
        }
        if criterion.check.is_none() {
            if let Some(sample) = outcome
                .stable_sample
                .as_ref()
                .filter(|s| s.is_valid_fresh_readback(min_fresh_obs_id))
            {
                return VerificationEvidence {
                    criterion_id: criterion.id.clone(),
                    target: sample.target.clone(),
                    kind: verification_kind_for_check(&wf.check),
                    result: VerificationResult::Matched,
                    observed: redact_text(&outcome.observed),
                    observation_id: Some(sample.observation_id.id.clone()),
                    at_ms: sample.at_ms,
                    artifact_id: sample.artifact_id.clone(),
                };
            }
            return missing_evidence(
                &criterion.id,
                resolved_target,
                verification_kind_for_check(&wf.check),
            );
        }
    }

    // Select the right host sample and model observation according to `when`.
    let (sample_opt, model_observed, enforce_min_obs) = match criterion.when {
        CriterionWhen::Checkpoint => {
            if let Some(cp) = checkpoints.get(&criterion.id) {
                (
                    cp.sample.as_ref().or_else(|| {
                        wait_for_outcome
                            .and_then(|o| o.stable_sample.as_ref())
                            .or_else(|| {
                                select_final_sample(
                                    criterion.tile.as_deref(),
                                    final_samples,
                                    report_final_sample,
                                )
                            })
                    }),
                    Some(cp.observed.as_str()),
                    None, // Checkpoint proved "appeared at checkpoint time"
                )
            } else {
                (
                    wait_for_outcome
                        .and_then(|o| o.stable_sample.as_ref())
                        .or_else(|| {
                            select_final_sample(
                                criterion.tile.as_deref(),
                                final_samples,
                                report_final_sample,
                            )
                        }),
                    final_findings.get(criterion.id.as_str()).copied(),
                    min_fresh_obs_id,
                )
            }
        }
        CriterionWhen::Final => (
            wait_for_outcome
                .and_then(|o| o.stable_sample.as_ref())
                .or_else(|| {
                    select_final_sample(
                        criterion.tile.as_deref(),
                        final_samples,
                        report_final_sample,
                    )
                }),
            final_findings.get(criterion.id.as_str()).copied(),
            min_fresh_obs_id,
        ),
    };

    let valid_sample = sample_opt.filter(|s| s.is_valid_fresh_readback(enforce_min_obs));
    let effective_check = criterion
        .check
        .as_ref()
        .or_else(|| criterion.wait_for.as_ref().map(|w| &w.check));

    match effective_check {
        Some(CriterionCheck::WindowTitleEq { title }) => {
            let Some(sample) = valid_sample else {
                return missing_evidence(
                    &criterion.id,
                    resolved_target,
                    VerificationKind::WindowTitleEq,
                );
            };
            let Some(win) = &sample.active_window else {
                return VerificationEvidence {
                    criterion_id: criterion.id.clone(),
                    target: sample.target.clone(),
                    kind: VerificationKind::WindowTitleEq,
                    result: VerificationResult::Missing,
                    observed: String::new(),
                    observation_id: Some(sample.observation_id.id.clone()),
                    at_ms: sample.at_ms,
                    artifact_id: sample.artifact_id.clone(),
                };
            };
            let matched = win.title == *title;
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::WindowTitleEq,
                result: if matched {
                    VerificationResult::Matched
                } else {
                    VerificationResult::Mismatch
                },
                observed: redact_text(&win.title),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
        Some(CriterionCheck::AxValueEq {
            window_title,
            role,
            label,
            value,
        }) => {
            let Some(sample) = valid_sample else {
                return missing_evidence(
                    &criterion.id,
                    resolved_target,
                    VerificationKind::AxValueEq,
                );
            };
            let (result, observed) =
                evaluate_ax_value_eq(sample, window_title, role, label, value);
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::AxValueEq,
                result,
                observed: redact_text(&observed),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
        Some(CriterionCheck::WindowPresent { title, exists }) => {
            let Some(sample) = valid_sample else {
                return if *exists {
                    missing_evidence(&criterion.id, resolved_target, VerificationKind::WindowPresent)
                } else {
                    unknown_evidence(
                        &criterion.id,
                        resolved_target,
                        VerificationKind::WindowPresent,
                        "no_valid_fresh_observation",
                    )
                };
            };
            let (result, observed) = evaluate_window_present(sample, title, *exists);
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::WindowPresent,
                result,
                observed: redact_text(&observed),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
        Some(CriterionCheck::AxPresent {
            window_title,
            role,
            label,
            exists,
        }) => {
            let Some(sample) = valid_sample else {
                return if *exists {
                    missing_evidence(&criterion.id, resolved_target, VerificationKind::AxPresent)
                } else {
                    unknown_evidence(
                        &criterion.id,
                        resolved_target,
                        VerificationKind::AxPresent,
                        "no_valid_fresh_observation",
                    )
                };
            };
            let (result, observed) =
                evaluate_ax_present(sample, window_title, role, label, *exists);
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::AxPresent,
                result,
                observed: redact_text(&observed),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
        Some(CriterionCheck::TextContains { text, window_title }) => {
            let Some(sample) = valid_sample else {
                return missing_evidence(
                    &criterion.id,
                    resolved_target,
                    VerificationKind::TextContains,
                );
            };
            let (result, observed) =
                evaluate_text_contains(sample, text, window_title.as_deref());
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::TextContains,
                result,
                observed: redact_text(&observed),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
        None => {
            let Some(sample) = valid_sample else {
                return missing_evidence(&criterion.id, resolved_target, VerificationKind::Visual);
            };
            let Some(obs_text) = model_observed.filter(|s| !s.trim().is_empty()) else {
                return VerificationEvidence {
                    criterion_id: criterion.id.clone(),
                    target: sample.target.clone(),
                    kind: VerificationKind::Visual,
                    result: VerificationResult::Missing,
                    observed: String::new(),
                    observation_id: Some(sample.observation_id.id.clone()),
                    at_ms: sample.at_ms,
                    artifact_id: sample.artifact_id.clone(),
                };
            };
            VerificationEvidence {
                criterion_id: criterion.id.clone(),
                target: sample.target.clone(),
                kind: VerificationKind::Visual,
                result: VerificationResult::Review,
                observed: redact_text(obs_text),
                observation_id: Some(sample.observation_id.id.clone()),
                at_ms: sample.at_ms,
                artifact_id: sample.artifact_id.clone(),
            }
        }
    }
}

fn select_final_sample<'a>(
    tile: Option<&str>,
    final_samples: &'a [HostObservationSample],
    report_final_sample: Option<&'a HostObservationSample>,
) -> Option<&'a HostObservationSample> {
    if let Some(tile_id) = tile {
        if let Some(found) = final_samples
            .iter()
            .rev()
            .find(|s| s.tile.as_deref() == Some(tile_id))
        {
            return Some(found);
        }
        if let Some(s) = report_final_sample
            && s.tile.as_deref() == Some(tile_id)
        {
            return Some(s);
        }
        return None;
    }
    final_samples.last().or(report_final_sample)
}

fn missing_evidence(
    criterion_id: &str,
    target: String,
    kind: VerificationKind,
) -> VerificationEvidence {
    VerificationEvidence {
        criterion_id: criterion_id.to_owned(),
        target,
        kind,
        result: VerificationResult::Missing,
        observed: String::new(),
        observation_id: None,
        at_ms: now_ms(),
        artifact_id: None,
    }
}

fn unknown_evidence(
    criterion_id: &str,
    target: String,
    kind: VerificationKind,
    reason: &str,
) -> VerificationEvidence {
    VerificationEvidence {
        criterion_id: criterion_id.to_owned(),
        target,
        kind,
        result: VerificationResult::Unknown,
        observed: redact_text(reason),
        observation_id: None,
        at_ms: now_ms(),
        artifact_id: None,
    }
}

/// Evaluate `window_present` with strict negative-check completeness rules (blueprint §六):
/// absence (`exists: false`) can ONLY be `Matched` when a complete visible-window list
/// (`sample.windows = Some(...)`) was observed; otherwise returns `Unknown`.
fn evaluate_window_present(
    sample: &HostObservationSample,
    expected_title: &str,
    exists: bool,
) -> (VerificationResult, String) {
    let active_matches = sample
        .active_window
        .as_ref()
        .is_some_and(|w| w.title == expected_title);
    if let Some(ref windows) = sample.windows {
        let found = active_matches || windows.iter().any(|t| t == expected_title);
        if exists {
            if found {
                (VerificationResult::Matched, expected_title.to_owned())
            } else {
                (
                    VerificationResult::Mismatch,
                    format!("window_absent:{expected_title}"),
                )
            }
        } else if found {
            (
                VerificationResult::Mismatch,
                format!("window_still_present:{expected_title}"),
            )
        } else {
            (
                VerificationResult::Matched,
                format!("window_absent_confirmed:{expected_title}"),
            )
        }
    } else if active_matches {
        if exists {
            (VerificationResult::Matched, expected_title.to_owned())
        } else {
            (
                VerificationResult::Mismatch,
                format!("window_still_present:{expected_title}"),
            )
        }
    } else {
        (
            VerificationResult::Unknown,
            "window_list_incomplete_or_unavailable".to_owned(),
        )
    }
}

/// Evaluate `ax_present` with strict completeness guarantees (blueprint §六):
/// missing/truncated/incomplete AX trees or non-matching foreground windows NEVER prove
/// disappearance (`exists: false`), returning `VerificationResult::Unknown` instead.
fn evaluate_ax_present(
    sample: &HostObservationSample,
    window_title: &str,
    role: &str,
    label: &str,
    exists: bool,
) -> (VerificationResult, String) {
    let Some(win) = &sample.active_window else {
        return (
            if exists {
                VerificationResult::Missing
            } else {
                VerificationResult::Unknown
            },
            "active_window_unavailable".to_owned(),
        );
    };
    if win.title != window_title {
        return (
            if exists {
                VerificationResult::Mismatch
            } else {
                VerificationResult::Unknown
            },
            format!("window_title={}", win.title),
        );
    }
    let Some(ax) = sample.accessibility.as_ref().filter(|ax| {
        ax.status == AxStatus::Ok && ax.window_id.as_deref() == Some(win.id.as_str())
    }) else {
        return (
            if exists {
                VerificationResult::Missing
            } else {
                VerificationResult::Unknown
            },
            "accessibility_unavailable_or_window_mismatch".to_owned(),
        );
    };

    let matched_count = ax
        .nodes
        .iter()
        .filter(|node| {
            !node.is_password
                && node.role == role
                && node.label.as_deref() == Some(label)
        })
        .count();

    if exists {
        if matched_count >= 1 {
            (
                VerificationResult::Matched,
                format!("ax_present:{role}:{label} (count={matched_count})"),
            )
        } else if sample.ax_complete {
            (
                VerificationResult::Mismatch,
                format!("ax_absent:{role}:{label}"),
            )
        } else {
            (
                VerificationResult::Unknown,
                format!("ax_tree_incomplete_zero_hits:{role}:{label}"),
            )
        }
    } else if matched_count >= 1 {
        (
            VerificationResult::Mismatch,
            format!("ax_still_present:{role}:{label} (count={matched_count})"),
        )
    } else if sample.ax_complete {
        (
            VerificationResult::Matched,
            format!("ax_absent_confirmed:{role}:{label}"),
        )
    } else {
        (
            VerificationResult::Unknown,
            format!("ax_tree_incomplete_cannot_prove_absent:{role}:{label}"),
        )
    }
}

/// Evaluate `text_contains` across non-password host text sources (window title, AX labels/values,
/// and non-AX readback text).
fn evaluate_text_contains(
    sample: &HostObservationSample,
    expected_text: &str,
    window_title: Option<&str>,
) -> (VerificationResult, String) {
    if let Some(expected_win) = window_title {
        let Some(win) = &sample.active_window else {
            return (VerificationResult::Missing, "active_window_unavailable".into());
        };
        if win.title != expected_win {
            return (
                VerificationResult::Mismatch,
                format!("window_title={}", win.title),
            );
        }
    }

    let mut inspected_any = false;
    if let Some(ref text) = sample.observed_text
        && !text.is_empty()
    {
        inspected_any = true;
        if text.contains(expected_text) {
            return (VerificationResult::Matched, expected_text.to_owned());
        }
    }
    if let Some(ref win) = sample.active_window
        && !win.title.is_empty()
    {
        inspected_any = true;
        if win.title.contains(expected_text) {
            return (VerificationResult::Matched, win.title.clone());
        }
    }
    if let Some(ref ax) = sample.accessibility
        && ax.status == AxStatus::Ok
    {
        for node in &ax.nodes {
            if node.is_password {
                continue;
            }
            if let Some(ref label) = node.label
                && !label.is_empty()
            {
                inspected_any = true;
                if label.contains(expected_text) {
                    return (VerificationResult::Matched, label.clone());
                }
            }
            if let Some(ref val) = node.value
                && !val.is_empty()
            {
                inspected_any = true;
                if val.contains(expected_text) {
                    return (VerificationResult::Matched, val.clone());
                }
            }
        }
    }
    if inspected_any {
        (
            VerificationResult::Mismatch,
            format!("text_not_found:{expected_text}"),
        )
    } else {
        (
            VerificationResult::Unknown,
            "no_host_text_source_available".to_owned(),
        )
    }
}

/// Evaluate one [`CriterionCheck`] directly against a single [`HostObservationSample`].
#[must_use]
pub fn evaluate_check_on_sample(
    check: &CriterionCheck,
    sample: &HostObservationSample,
) -> (VerificationResult, String) {
    if !sample.is_valid_fresh_readback(None) {
        return match check {
            CriterionCheck::WindowPresent { exists: false, .. }
            | CriterionCheck::AxPresent { exists: false, .. } => (
                VerificationResult::Unknown,
                "invalid_or_placeholder_sample".to_owned(),
            ),
            _ => (
                VerificationResult::Missing,
                "invalid_or_placeholder_sample".to_owned(),
            ),
        };
    }
    match check {
        CriterionCheck::WindowTitleEq { title } => match &sample.active_window {
            Some(win) if win.title == *title => (VerificationResult::Matched, win.title.clone()),
            Some(win) => (VerificationResult::Mismatch, win.title.clone()),
            None => (VerificationResult::Missing, String::new()),
        },
        CriterionCheck::AxValueEq {
            window_title,
            role,
            label,
            value,
        } => evaluate_ax_value_eq(sample, window_title, role, label, value),
        CriterionCheck::WindowPresent { title, exists } => {
            evaluate_window_present(sample, title, *exists)
        }
        CriterionCheck::AxPresent {
            window_title,
            role,
            label,
            exists,
        } => evaluate_ax_present(sample, window_title, role, label, *exists),
        CriterionCheck::TextContains { text, window_title } => {
            evaluate_text_contains(sample, text, window_title.as_deref())
        }
    }
}

/// Outcome of a host-side cancellable [`evaluate_wait_for`] polling cycle.
#[derive(Clone, Debug)]
pub struct WaitForOutcome {
    pub result: VerificationResult,
    pub observed: String,
    pub elapsed_ms: u64,
    pub samples_taken: u32,
    pub stable_sample: Option<HostObservationSample>,
}

/// Host-owned cancellable read-only polling loop for `AcceptanceCriterion.wait_for` (blueprint §六).
pub async fn evaluate_wait_for<F, Fut>(
    spec: &WaitForSpec,
    cancel: &CancellationToken,
    mut sample_fn: F,
) -> WaitForOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<HostObservationSample>>,
{
    let started = Instant::now();
    let timeout = Duration::from_millis(spec.timeout_ms.unwrap_or(5_000));
    let poll_interval = Duration::from_millis(spec.poll_interval_ms.unwrap_or(100).max(1));
    let required_stable = spec.stable_samples.unwrap_or(1).max(1);

    let mut consecutive_matches = 0u32;
    let mut samples_taken = 0u32;
    let mut last_result;
    let mut last_observed;
    let mut last_sample = None;

    loop {
        if cancel.is_cancelled() {
            return WaitForOutcome {
                result: VerificationResult::Unknown,
                observed: "wait_for_cancelled".to_owned(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                samples_taken,
                stable_sample: last_sample,
            };
        }

        samples_taken = samples_taken.saturating_add(1);
        if let Some(sample) = sample_fn().await {
            let (res, obs) = evaluate_check_on_sample(&spec.check, &sample);
            last_result = res;
            last_observed = obs;
            last_sample = Some(sample);
            if res == VerificationResult::Matched {
                consecutive_matches = consecutive_matches.saturating_add(1);
                if consecutive_matches >= required_stable {
                    return WaitForOutcome {
                        result: VerificationResult::Matched,
                        observed: last_observed,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        samples_taken,
                        stable_sample: last_sample,
                    };
                }
            } else {
                consecutive_matches = 0;
            }
        } else {
            consecutive_matches = 0;
            last_result = VerificationResult::Unknown;
            last_observed = "sample_unavailable".to_owned();
        }

        let elapsed = started.elapsed();
        if elapsed >= timeout {
            let (final_res, final_obs) = if last_result == VerificationResult::Matched {
                (
                    VerificationResult::Mismatch,
                    format!("wait_for_stability_timeout:{last_observed}"),
                )
            } else {
                (last_result, last_observed)
            };
            return WaitForOutcome {
                result: final_res,
                observed: final_obs,
                elapsed_ms: elapsed.as_millis() as u64,
                samples_taken,
                stable_sample: last_sample,
            };
        }

        let remaining = timeout.saturating_sub(elapsed);
        let sleep_dur = poll_interval.min(remaining);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return WaitForOutcome {
                    result: VerificationResult::Unknown,
                    observed: "wait_for_cancelled".to_owned(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    samples_taken,
                    stable_sample: last_sample,
                };
            }
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

/// Exact `ax_value_eq` matcher following design §3.2 and `tool_wiring.rs:3365-3388`:
/// - `active_window.title == window_title`
/// - `active_ax`: `ax.status == AxStatus::Ok && ax.window_id == active_window.id`
/// - Unique non-password node matching `role` + `label` (never pre-filtering by expected `value`)
/// - Rejects truncated values
fn evaluate_ax_value_eq(
    sample: &HostObservationSample,
    window_title: &str,
    role: &str,
    label: &str,
    expected_value: &str,
) -> (VerificationResult, String) {
    let Some(win) = &sample.active_window else {
        return (VerificationResult::Missing, String::new());
    };
    if win.title != window_title {
        return (
            VerificationResult::Mismatch,
            format!("window_title={}", win.title),
        );
    }
    let Some(ax) = sample.accessibility.as_ref().filter(|ax| {
        ax.status == AxStatus::Ok && ax.window_id.as_deref() == Some(win.id.as_str())
    }) else {
        return (
            VerificationResult::Missing,
            "accessibility_unavailable_or_window_mismatch".into(),
        );
    };

    let candidates: Vec<_> = ax
        .nodes
        .iter()
        .filter(|node| {
            !node.is_password
                && node.role == role
                && node.label.as_deref() == Some(label)
        })
        .collect();

    if candidates.is_empty() {
        return (
            VerificationResult::Missing,
            format!("no non-password {role} node labeled '{label}'"),
        );
    }
    if candidates.len() > 1 {
        return (
            VerificationResult::Mismatch,
            format!(
                "ambiguous_ax_nodes: {} candidates for role={role} label={label}",
                candidates.len()
            ),
        );
    }

    let node = candidates[0];
    let Some(actual) = node.value.as_deref() else {
        return (VerificationResult::Mismatch, String::new());
    };

    // X-01: Reject values that exceed the configured AX text cap or carry a truncation
    // sentinel not present in the expected string instead of falsely proving equality/mismatch.
    let cap = sample
        .ax_text_cap_chars
        .unwrap_or(DEFAULT_AX_TEXT_CAP_CHARS);
    if cap > 0
        && (expected_value.chars().count() > cap
            || (actual.ends_with('…') && !expected_value.ends_with('…')))
    {
        return (
            VerificationResult::Unknown,
            format!("ax_value_truncated_at_cap({cap}): {actual}"),
        );
    }

    if actual == expected_value {
        (VerificationResult::Matched, actual.to_owned())
    } else {
        (VerificationResult::Mismatch, actual.to_owned())
    }
}

fn first_screenshot_path(artifacts: &[OperatorArtifact]) -> Option<String> {
    artifacts
        .iter()
        .find(|a| a.kind == deskdive::daemon::ArtifactKind::Screenshot)
        .map(|a| a.path.clone())
}

fn now_ms() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::delivery::{ModelFinding, ModelReportPayload, ModelSideNote};
    use cua_contract::AxNodeSummary;
    use deskdive::daemon::{
        ActionDeliveryStatus, ActionRetrySafety, SideFindCategory,
    };

    fn sample_with_window(title: &str) -> HostObservationSample {
        HostObservationSample {
            observation_id: "100".into(),
            at_ms: 1_700_000_000_000,
            target: "local:desktop".into(),
            tile: None,
            derived_from_source: false,
            is_placeholder: false,
            active_window: Some(WindowInfo {
                id: "w1".into(),
                title: title.into(),
                app: Some("app.exe".into()),
                bounds: None,
                editable: Some(true),
            }),
            accessibility: None,
            bound_monitor_id: None,
            observed_monitor_id: None,
            active_window_on_bound_monitor: None,
            ax_text_cap_chars: Some(200),
            artifact_id: None,
            windows: Some(vec![title.into()]),
            ax_complete: true,
            observed_text: None,
        }
    }

    fn base_completed_input(
        criteria: Vec<AcceptanceCriterion>,
        findings: Vec<ModelFinding>,
        side_finds: Vec<ModelSideNote>,
    ) -> SettlementInput {
        let sample = sample_with_window("Dashboard");
        SettlementInput {
            schema_version: 2,
            task_id: Uuid::new_v4(),
            session_id: Some("sess-test".into()),
            engine: OperatorEngine::Byok,
            mode: OperatorMode::Execute,
            execution_mode: ExecutionMode::Standard,
            criteria,
            targets: vec![TargetBinding {
                tile: None,
                target: "local:desktop".into(),
            }],
            rev: 0,
            has_pending_steer: false,
            has_unknown_delivery: false,
            binding: None,
            action_deliveries: Vec::new(),
            accepted_report: Some(AcceptedOperatorReport {
                report: ModelReportPayload {
                    rev: 0,
                    status: ModelReportStatus::Completed,
                    summary: "Task done".into(),
                    findings,
                    blocker: None,
                    side_finds,
                },
                final_sample: Some(sample.clone()),
                accepted_at_ms: 1_700_000_000_001,
            }),
            checkpoints: HashMap::new(),
            final_samples: vec![sample],
            min_fresh_observation_id: None,
            actions_planned: 0,
            actions_executed: 0,
            cost_micro_usd: None,
            elapsed_ms: 25,
            artifacts: Vec::new(),
            warnings: Vec::new(),
            cleanup_confirmed: true,
            cancel_reason: None,
            host_blocker: None,
        }
    }

    #[test]
    fn gate_purge_completed_allows_empty_criteria_zero_actions_uncertain_history_and_unconfirmed_cleanup() {
        // 1. Empty criteria + Execute mode + 0 executed actions -> Completed (not Blocked).
        let empty_input = base_completed_input(Vec::new(), Vec::new(), Vec::new());
        let empty_receipt = settle_operator_receipt(empty_input);
        assert_eq!(empty_receipt.status, OperatorStatus::Completed);
        assert!(empty_receipt.completed);
        assert!(empty_receipt.blocker.is_none());

        // 2. DryRun mode in Execute still blocks with mode_blocked.
        let mut dry_input = base_completed_input(Vec::new(), Vec::new(), Vec::new());
        dry_input.execution_mode = ExecutionMode::DryRun;
        let dry_receipt = settle_operator_receipt(dry_input);
        assert_eq!(dry_receipt.status, OperatorStatus::Blocked);
        assert_eq!(
            dry_receipt.blocker.as_ref().map(|b| b.code.as_str()),
            Some("mode_blocked")
        );

        // 3. Historical DeliveryUncertain + !cleanup_confirmed -> Completed with warnings & full action_deliveries.
        let mut mixed_input = base_completed_input(
            vec![AcceptanceCriterion {
                id: "c1".into(),
                description: "Dashboard active".into(),
                tile: None,
                when: CriterionWhen::Final,
                check: Some(CriterionCheck::WindowTitleEq {
                    title: "Dashboard".into(),
                }),
                wait_for: None,
            }],
            vec![ModelFinding {
                criterion_id: "c1".into(),
                observed: "Dashboard".into(),
            }],
            (0..5)
                .map(|i| ModelSideNote {
                    category: SideFindCategory::Status,
                    title: format!("note-{i}"),
                    detail: String::new(),
                    anchor: String::new(),
                })
                .collect(),
        );
        mixed_input.cleanup_confirmed = false;
        mixed_input.has_unknown_delivery = true;
        mixed_input.action_deliveries = vec![
            ActionDeliveryRecord {
                call_id: "step-1".into(),
                action_index: 0,
                target: "local:desktop".into(),
                delivery: ActionDeliveryStatus::DeliveryUncertain,
                retry: ActionRetrySafety::Unsafe,
                next: Some("read_only_verify_before_retry".into()),
                detail: Some("paste_unacked".into()),
            },
            ActionDeliveryRecord {
                call_id: "step-2".into(),
                action_index: 0,
                target: "local:desktop".into(),
                delivery: ActionDeliveryStatus::DeliveredVerified,
                retry: ActionRetrySafety::Unsafe,
                next: None,
                detail: None,
            },
        ];
        let mixed_receipt = settle_operator_receipt(mixed_input);
        assert_eq!(mixed_receipt.status, OperatorStatus::Completed);
        assert!(mixed_receipt.completed);
        assert!(mixed_receipt.blocker.is_none());
        assert_eq!(mixed_receipt.action_deliveries.len(), 2);
        assert_eq!(
            mixed_receipt.side_finds.len(),
            5,
            "side_finds must not be silently truncated to 3"
        );
        assert!(
            mixed_receipt
                .warnings
                .iter()
                .any(|w| w.contains("delivery_uncertain")),
            "expected delivery_uncertain warning: {:?}",
            mixed_receipt.warnings
        );
        assert!(
            mixed_receipt.warnings.iter().any(|w| w == "cleanup_unconfirmed"),
            "expected cleanup_unconfirmed warning: {:?}",
            mixed_receipt.warnings
        );

        // 4. Symmetric negative: !cleanup_confirmed with NO accepted report/cancel still fails cleanly.
        let mut no_report_input = base_completed_input(Vec::new(), Vec::new(), Vec::new());
        no_report_input.accepted_report = None;
        no_report_input.cleanup_confirmed = false;
        let failed_receipt = settle_operator_receipt(no_report_input);
        assert_eq!(failed_receipt.status, OperatorStatus::Failed);
        assert_eq!(
            failed_receipt.blocker.as_ref().map(|b| b.code.as_str()),
            Some("cleanup_unconfirmed")
        );
    }

    #[test]
    fn gate_purge_ax_value_eq_does_not_falsely_reject_ellipsis_text() {
        let ellipsis_value = format!("{}...", "a".repeat(197));
        assert_eq!(ellipsis_value.chars().count(), 200);
        let mut sample = sample_with_window("Editor");
        sample.accessibility = Some(AxSummary {
            status: AxStatus::Ok,
            detail: None,
            window_id: Some("w1".into()),
            window_title: Some("Editor".into()),
            sampled_at_ms: 1_700_000_000_000,
            nodes: vec![AxNodeSummary {
                node_ref: "n1".into(),
                role: "TextField".into(),
                label: Some("Summary".into()),
                value: Some(ellipsis_value.clone()),
                states: vec![],
                bounds: None,
                is_password: false,
            }],
        });
        let (res, observed) = evaluate_ax_value_eq(
            &sample,
            "Editor",
            "TextField",
            "Summary",
            &ellipsis_value,
        );
        assert_eq!(res, VerificationResult::Matched);
        assert_eq!(observed, ellipsis_value);
    }

    #[test]
    fn r4_10_per_tile_min_fresh_rejects_pre_action_keepalive_even_when_sibling_tile_updates() {
        let criterion = AcceptanceCriterion {
            id: "c_phone".into(),
            description: "phone screen updated after tap".into(),
            tile: Some("P1".into()),
            when: CriterionWhen::Final,
            check: None,
            wait_for: None,
        };
        let make_phone_sample = |tile: &str, target: &str, seq: u64| HostObservationSample {
            observation_id: ObservationId {
                id: format!("{target}:{seq}"),
                source_seq: Some(seq),
            },
            at_ms: 1_700_000_000_000,
            target: target.into(),
            tile: Some(tile.into()),
            derived_from_source: false,
            is_placeholder: false,
            active_window: None,
            accessibility: None,
            bound_monitor_id: None,
            observed_monitor_id: None,
            active_window_on_bound_monitor: None,
            ax_text_cap_chars: None,
            artifact_id: None,
            windows: None,
            ax_complete: false,
            observed_text: None,
        };
        let mut watermarks = HashMap::new();
        watermarks.insert("P1".to_owned(), 5u64);

        // 1. P1 stays at pre-action frame 5 while sibling P2 advances to frame 99 -> P1 MUST be Missing!
        let stale_p1 = make_phone_sample("P1", "phone:A", 5);
        let fresh_p2 = make_phone_sample("P2", "phone:B", 99);
        let mut stale_input = base_completed_input(
            vec![criterion.clone()],
            vec![ModelFinding {
                criterion_id: "c_phone".into(),
                observed: "saw updated screen".into(),
            }],
            Vec::new(),
        );
        stale_input.final_samples = vec![stale_p1.clone(), fresh_p2.clone()];
        if let Some(ref mut rep) = stale_input.accepted_report {
            rep.final_sample = Some(stale_p1);
        }
        stale_input.targets = vec![
            TargetBinding { tile: Some("P1".into()), target: "phone:A".into() },
            TargetBinding { tile: Some("P2".into()), target: "phone:B".into() },
        ];
        stale_input.actions_executed = 1;
        let stale_receipt = settle_operator_receipt_with_wait_for_and_tile_freshness(
            stale_input,
            &HashMap::new(),
            &watermarks,
        );
        assert_eq!(
            stale_receipt.verification_evidence[0].result,
            VerificationResult::Missing
        );

        // 2. P1 advances to frame 6 (> 5) -> accepted as post-action proof!
        let fresh_p1 = make_phone_sample("P1", "phone:A", 6);
        let mut fresh_input = base_completed_input(
            vec![criterion],
            vec![ModelFinding {
                criterion_id: "c_phone".into(),
                observed: "saw updated screen".into(),
            }],
            Vec::new(),
        );
        fresh_input.final_samples = vec![fresh_p1.clone(), fresh_p2];
        if let Some(ref mut rep) = fresh_input.accepted_report {
            rep.final_sample = Some(fresh_p1);
        }
        fresh_input.targets = vec![
            TargetBinding { tile: Some("P1".into()), target: "phone:A".into() },
            TargetBinding { tile: Some("P2".into()), target: "phone:B".into() },
        ];
        fresh_input.actions_executed = 1;
        let fresh_receipt = settle_operator_receipt_with_wait_for_and_tile_freshness(
            fresh_input,
            &HashMap::new(),
            &watermarks,
        );
        assert_eq!(
            fresh_receipt.verification_evidence[0].result,
            VerificationResult::Review
        );
        assert_eq!(
            fresh_receipt.verification_evidence[0].observation_id.as_deref(),
            Some("phone:A:6")
        );
    }
}
