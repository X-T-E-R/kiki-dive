//! Operator delivery adapter over `cua_brain::catalog::DeliveryPort` (`send_user_message`).
//!
//! Parses model `Progress` (`continue_work: true`) and `OperatorReport` (`continue_work: false`)
//! JSON payloads without adding a new model tool, without playing TTS to humans, and without
//! ever accepting spoofed host-owned fields (`verified`, `artifacts`, `cost_micro_usd`, etc.).

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use cua_brain::catalog::{
    AcceptedDelivery, DeliveryPort, InvocationScope, SendArtifactArgs, SendUserMessageArgs,
    ToolError,
};
use deskdive::daemon::{
    CriterionWhen, OperatorTaskContract, SideFindCategory,
};
use futures::future::BoxFuture;
use serde::Deserialize;

use crate::{operator::evidence::HostObservationSample, redact::redact_text};

/// Allowed model-reported blocker codes (design §3).
pub const ALLOWED_MODEL_BLOCKER_CODES: [&str; 8] = [
    "authorization_required",
    "identity_check",
    "human_gate",
    "stalled",
    "target_unavailable",
    "evidence_missing",
    "contract_conflict",
    "delivery_unknown",
];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelFinding {
    pub criterion_id: String,
    pub observed: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelSideNote {
    pub category: SideFindCategory,
    pub title: String,
    pub detail: String,
    pub anchor: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelBlocker {
    pub code: String,
    pub detail: String,
    pub next_step: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelProgressPayload {
    pub rev: u64,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ModelFinding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelReportStatus {
    Completed,
    NeedsHuman,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelReportPayload {
    pub rev: u64,
    pub status: ModelReportStatus,
    pub summary: String,
    pub findings: Vec<ModelFinding>,
    pub blocker: Option<ModelBlocker>,
    pub side_finds: Vec<ModelSideNote>,
}

/// Host-saved intermediate checkpoint reading + observation sample, immune to progress ring eviction.
#[derive(Clone, Debug)]
pub struct CheckpointEvidenceRecord {
    pub rev: u64,
    pub criterion_id: String,
    pub observed: String,
    pub sample: Option<HostObservationSample>,
    pub recorded_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct AcceptedOperatorReport {
    pub report: ModelReportPayload,
    pub final_sample: Option<HostObservationSample>,
    pub accepted_at_ms: u64,
}

/// Callback that captures a fresh host observation at checkpoint or final delivery time.
pub type HostObserveHook =
    Arc<dyn Fn(Option<String>) -> BoxFuture<'static, Option<HostObservationSample>> + Send + Sync>;

struct InnerState {
    call_keys: HashMap<String, AcceptedDelivery>,
    checkpoints: HashMap<(u64, String), CheckpointEvidenceRecord>,
    final_report: Option<AcceptedOperatorReport>,
    latest_steer: Option<(u64, String)>,
    invalid_attempts: usize,
    next_id: u64,
}

/// Shared state for one Operator task's delivery port across BYOK or SkyDive execution.
pub struct OperatorDeliveryState {
    contract: OperatorTaskContract,
    criteria_by_id: HashMap<String, (CriterionWhen, Option<String>)>,
    task_rev: Arc<AtomicU64>,
    ack_rev: Arc<AtomicU64>,
    progress_cb: Arc<dyn Fn(String) + Send + Sync>,
    checkpoint_observer: Mutex<Option<HostObserveHook>>,
    final_observer: Mutex<Option<HostObserveHook>>,
    inner: Mutex<InnerState>,
}

impl OperatorDeliveryState {
    #[must_use]
    pub fn new(
        contract: OperatorTaskContract,
        task_rev: Arc<AtomicU64>,
        ack_rev: Arc<AtomicU64>,
        progress_cb: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let mut criteria_by_id = HashMap::new();
        for c in &contract.acceptance_criteria {
            criteria_by_id.insert(c.id.clone(), (c.when, c.tile.clone()));
        }
        Self {
            contract,
            criteria_by_id,
            task_rev,
            ack_rev,
            progress_cb,
            checkpoint_observer: Mutex::new(None),
            final_observer: Mutex::new(None),
            inner: Mutex::new(InnerState {
                call_keys: HashMap::new(),
                checkpoints: HashMap::new(),
                final_report: None,
                latest_steer: None,
                invalid_attempts: 0,
                next_id: 1,
            }),
        }
    }

    pub fn set_checkpoint_observer(&self, hook: HostObserveHook) {
        *self
            .checkpoint_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    pub fn set_final_observer(&self, hook: HostObserveHook) {
        *self
            .final_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    #[must_use]
    pub fn current_rev(&self) -> u64 {
        self.task_rev.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn acknowledged_rev(&self) -> u64 {
        self.ack_rev.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn has_pending_steer(&self) -> bool {
        self.current_rev() > self.acknowledged_rev()
    }

    #[must_use]
    pub fn has_accepted_final(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .final_report
            .is_some()
    }

    #[must_use]
    pub fn accepted_final(&self) -> Option<AcceptedOperatorReport> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .final_report
            .clone()
    }

    /// Atomically commit a steer revision and its latest instruction ONLY while the task
    /// has not yet accepted a terminal report. Returns `false` if a terminal report was
    /// already accepted, leaving `task_rev` untouched.
    pub fn commit_accepted_steer(&self, rev: u64, text: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.final_report.is_some() {
            return false;
        }
        self.task_rev.store(rev, Ordering::Release);
        inner.latest_steer = Some((rev, text));
        true
    }

    #[must_use]
    pub fn latest_steer(&self) -> Option<(u64, String)> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest_steer
            .clone()
    }

    #[must_use]
    pub fn checkpoints_for_rev(&self, rev: u64) -> HashMap<String, CheckpointEvidenceRecord> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .checkpoints
            .iter()
            .filter_map(|((r, id), rec)| (*r == rev).then(|| (id.clone(), rec.clone())))
            .collect()
    }

    #[must_use]
    pub fn contract(&self) -> &OperatorTaskContract {
        &self.contract
    }

    /// BYOK-only fallback: parse the committed final assistant text as a raw `OperatorReport` JSON object.
    /// Never strips markdown code fences or scans partial history.
    pub async fn accept_byok_final_text(&self, raw_text: &str) -> Result<(), String> {
        self.accept_byok_final_text_with_sample(raw_text, None).await
    }

    /// Same as [`Self::accept_byok_final_text`], reusing a fresh post-turn
    /// `pre_captured_sample` (same target, same `rev`, no intervening action or
    /// steer, whole-target `tile == None`) so valid BYOK terminal turns do not
    /// perform a duplicate full-screen observation & window enumeration.
    pub async fn accept_byok_final_text_with_sample(
        &self,
        raw_text: &str,
        pre_captured_sample: Option<HostObservationSample>,
    ) -> Result<(), String> {
        if self.has_accepted_final() {
            return Ok(());
        }
        let trimmed = raw_text.trim();
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return Err("final assistant text is not a bare JSON object".into());
        }
        let payload = parse_and_validate_report(
            trimmed,
            self.current_rev(),
            &self.criteria_by_id,
        )?;
        let reusable_sample = pre_captured_sample.filter(|sample| {
            sample.tile.is_none()
                && !sample.target.trim().is_empty()
                && !sample.observation_id.trim().is_empty()
        });
        let final_sample = if let Some(sample) = reusable_sample {
            Some(sample)
        } else {
            let final_hook = self
                .final_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hook) = final_hook {
                hook(None).await
            } else {
                None
            }
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.final_report.is_some() {
            return Ok(());
        }
        self.ack_rev.store(payload.rev, Ordering::Release);
        inner.final_report = Some(AcceptedOperatorReport {
            report: payload,
            final_sample,
            accepted_at_ms: now_ms(),
        });
        Ok(())
    }
}

/// `DeliveryPort` implementation mounted in BYOK and SkyDive Operator sessions.
#[derive(Clone)]
pub struct OperatorDeliveryPort {
    state: Arc<OperatorDeliveryState>,
}

impl OperatorDeliveryPort {
    #[must_use]
    pub fn new(state: Arc<OperatorDeliveryState>) -> Self {
        Self { state }
    }

    #[must_use]
    pub fn state(&self) -> Arc<OperatorDeliveryState> {
        Arc::clone(&self.state)
    }
}

impl DeliveryPort for OperatorDeliveryPort {
    fn submit_user_message<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendUserMessageArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
        Box::pin(async move {
            if !scope.is_root_session {
                return Err(ToolError::NotAuthorized(
                    "send_user_message is only permitted in root sessions".into(),
                ));
            }
            if scope.is_revoked() {
                return Err(ToolError::NotAuthorized("session delivery revoked".into()));
            }
            let max_bytes = scope.delivery_config.max_text_bytes;
            let actual_bytes = args.text.len();
            if actual_bytes > max_bytes {
                return Err(ToolError::InvalidArguments(format!(
                    "send_user_message.text exceeds max_text_bytes ({actual_bytes} > {max_bytes}); split findings across checkpoint progress messages instead of truncating JSON"
                )));
            }
            args.validate(max_bytes)?;

            // Idempotent call_key replay check.
            {
                let inner = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(prev) = inner.call_keys.get(&scope.call_key) {
                    return Ok(prev.clone());
                }
            }

            let trimmed = args.text.trim();
            let current_rev = self.state.current_rev();

            if args.continue_work {
                let payload = match parse_and_validate_progress(
                    trimmed,
                    current_rev,
                    &self.state.criteria_by_id,
                ) {
                    Ok(p) => p,
                    Err(msg) => {
                        self.state
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .invalid_attempts += 1;
                        return Err(ToolError::InvalidArguments(msg));
                    }
                };

                // Acknowledge steer revision immediately when progress matches current_rev.
                let was_pending = self.state.acknowledged_rev() < payload.rev;
                self.state.ack_rev.store(payload.rev, Ordering::Release);

                // Capture checkpoint observations for `when: checkpoint` findings.
                let checkpoint_hook = self
                    .state
                    .checkpoint_observer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let mut checkpoint_records = Vec::new();
                for finding in &payload.findings {
                    if let Some((CriterionWhen::Checkpoint, tile)) =
                        self.state.criteria_by_id.get(&finding.criterion_id)
                    {
                        let sample = if let Some(ref hook) = checkpoint_hook {
                            hook(tile.clone()).await
                        } else {
                            None
                        };
                        checkpoint_records.push(CheckpointEvidenceRecord {
                            rev: payload.rev,
                            criterion_id: finding.criterion_id.clone(),
                            observed: redact_text(&finding.observed),
                            sample,
                            recorded_at_ms: now_ms(),
                        });
                    }
                }

                let delivery = {
                    let mut inner = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    for rec in checkpoint_records {
                        inner
                            .checkpoints
                            .insert((rec.rev, rec.criterion_id.clone()), rec);
                    }
                    let id = format!("op-progress-{}", inner.next_id);
                    inner.next_id += 1;
                    let delivery = AcceptedDelivery {
                        id,
                        wants_stop: false,
                    };
                    inner
                        .call_keys
                        .insert(scope.call_key.clone(), delivery.clone());
                    delivery
                };

                if was_pending {
                    (self.state.progress_cb)(format!("steer:rev={}:acknowledged", payload.rev));
                }
                (self.state.progress_cb)(redact_text(payload.summary.trim()));
                Ok(delivery)
            } else {
                // Terminal OperatorReport candidate: accept strictly once.
                {
                    let inner = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if inner.final_report.is_some() {
                        return Err(ToolError::Closed(
                            "terminal OperatorReport already accepted for this task".into(),
                        ));
                    }
                }

                let payload = match parse_and_validate_report(
                    trimmed,
                    current_rev,
                    &self.state.criteria_by_id,
                ) {
                    Ok(p) => p,
                    Err(msg) => {
                        self.state
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .invalid_attempts += 1;
                        return Err(ToolError::InvalidArguments(msg));
                    }
                };

                // Capture fresh final host observation BEFORE lease release.
                let final_hook = self
                    .state
                    .final_observer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let final_sample = if let Some(hook) = final_hook {
                    hook(None).await
                } else {
                    None
                };

                let delivery = {
                    let mut inner = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if inner.final_report.is_some() {
                        return Err(ToolError::Closed(
                            "terminal OperatorReport already accepted for this task".into(),
                        ));
                    }
                    self.state.ack_rev.store(payload.rev, Ordering::Release);
                    inner.final_report = Some(AcceptedOperatorReport {
                        report: payload.clone(),
                        final_sample,
                        accepted_at_ms: now_ms(),
                    });
                    let id = format!("op-final-{}", inner.next_id);
                    inner.next_id += 1;
                    let delivery = AcceptedDelivery {
                        id,
                        wants_stop: true,
                    };
                    inner
                        .call_keys
                        .insert(scope.call_key.clone(), delivery.clone());
                    delivery
                };
                (self.state.progress_cb)(redact_text(payload.summary.trim()));
                Ok(delivery)
            }
        })
    }

    fn submit_artifact<'a>(
        &'a self,
        _scope: &'a InvocationScope,
        _args: SendArtifactArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
        Box::pin(async {
            Err(ToolError::NotAuthorized(
                "send_artifact is disabled in Operator mode; report structured JSON via send_user_message"
                    .into(),
            ))
        })
    }
}

fn is_non_blank(s: &str) -> bool {
    s.chars().any(|c| !c.is_whitespace())
}

fn parse_json_object(raw: &str) -> Result<serde_json::Value, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("```") {
        return Err("do not wrap Operator JSON in markdown code fences".into());
    }
    let val: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid Operator JSON: {e}"))?;
    if !val.is_object() {
        return Err("Operator payload must be a single JSON object".into());
    }
    Ok(val)
}

fn validate_findings(
    findings: &[ModelFinding],
    criteria: &HashMap<String, (CriterionWhen, Option<String>)>,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    for f in findings {
        if !is_non_blank(&f.criterion_id) {
            return Err("findings[].criterion_id must not be blank".into());
        }
        if !seen.insert(f.criterion_id.as_str()) {
            return Err(format!(
                "duplicate criterion_id '{}' in findings",
                f.criterion_id
            ));
        }
        if !criteria.contains_key(&f.criterion_id) {
            return Err(format!(
                "unknown criterion_id '{}' (must match contract acceptance_criteria)",
                f.criterion_id
            ));
        }
        if !is_non_blank(&f.observed) {
            return Err(format!(
                "finding '{}' observed text must not be blank",
                f.criterion_id
            ));
        }
    }
    Ok(())
}

pub fn parse_and_validate_progress(
    raw: &str,
    current_rev: u64,
    criteria: &HashMap<String, (CriterionWhen, Option<String>)>,
) -> Result<ModelProgressPayload, String> {
    let val = parse_json_object(raw)?;
    let payload: ModelProgressPayload =
        serde_json::from_value(val).map_err(|e| format!("invalid Progress JSON fields: {e}"))?;
    if payload.rev != current_rev {
        return Err(format!(
            "Progress rev {} does not match current task rev {current_rev}; resend using rev={current_rev}",
            payload.rev
        ));
    }
    if !is_non_blank(&payload.summary) {
        return Err("Progress.summary must not be blank".into());
    }
    validate_findings(&payload.findings, criteria)?;
    Ok(payload)
}

pub fn parse_and_validate_report(
    raw: &str,
    current_rev: u64,
    criteria: &HashMap<String, (CriterionWhen, Option<String>)>,
) -> Result<ModelReportPayload, String> {
    let val = parse_json_object(raw)?;
    let payload: ModelReportPayload = serde_json::from_value(val)
        .map_err(|e| format!("invalid OperatorReport JSON fields: {e}"))?;
    if payload.rev != current_rev {
        return Err(format!(
            "OperatorReport rev {} does not match current task rev {current_rev}; acknowledge latest steering and resubmit with rev={current_rev}",
            payload.rev
        ));
    }
    if !is_non_blank(&payload.summary) {
        return Err("OperatorReport.summary must not be blank".into());
    }
    validate_findings(&payload.findings, criteria)?;
    match payload.status {
        ModelReportStatus::Completed => {
            if payload.blocker.is_some() {
                return Err("completed OperatorReport must set blocker to null".into());
            }
        }
        ModelReportStatus::NeedsHuman | ModelReportStatus::Blocked => {
            let Some(blocker) = &payload.blocker else {
                return Err("non-completed OperatorReport must provide a blocker object".into());
            };
            if !ALLOWED_MODEL_BLOCKER_CODES.contains(&blocker.code.as_str()) {
                return Err(format!(
                    "unsupported blocker.code '{}' (expected one of: {})",
                    blocker.code,
                    ALLOWED_MODEL_BLOCKER_CODES.join(", ")
                ));
            }
            if !is_non_blank(&blocker.detail) || !is_non_blank(&blocker.next_step) {
                return Err("blocker.detail and blocker.next_step must not be blank".into());
            }
        }
    }
    for note in &payload.side_finds {
        if !is_non_blank(&note.title)
            || !is_non_blank(&note.detail)
            || !is_non_blank(&note.anchor)
        {
            return Err("side_finds entries require non-blank title, detail, and anchor".into());
        }
    }
    Ok(payload)
}

fn now_ms() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}
