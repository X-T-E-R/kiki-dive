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
use kiki_dive_runtime::daemon::{
    CriterionWhen, OperatorTaskContract, SideFindCategory,
};
use futures::future::BoxFuture;
use serde::Deserialize;

use crate::operator::evidence::HostObservationSample;

/// Resolves the effective `max_text_bytes` budget for `send_user_message` (R4-20):
/// - `0` => unlimited (`usize::MAX`)
/// - any positive configured value => respected verbatim (no 4096/4097 discontinuity;
///   `EffectiveDelivery::default().max_text_bytes` is already a generous 256 KiB).
#[must_use]
pub fn effective_max_text_bytes(configured: usize) -> usize {
    if configured == 0 {
        usize::MAX
    } else {
        configured
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelFinding {
    pub criterion_id: String,
    pub observed: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelSideNote {
    pub category: SideFindCategory,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub anchor: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ModelBlocker {
    pub code: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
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
    #[serde(default)]
    pub findings: Vec<ModelFinding>,
    #[serde(default)]
    pub blocker: Option<ModelBlocker>,
    #[serde(default)]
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

    /// BYOK-only fallback: parse the committed final assistant text as an `OperatorReport` JSON object
    /// (automatically stripping surrounding markdown code fences when present).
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
        let candidate = strip_markdown_code_fence(raw_text);
        if !candidate.starts_with('{') || !candidate.ends_with('}') {
            return Err("final assistant text is not a JSON object".into());
        }
        let payload = parse_and_validate_report(
            candidate,
            self.current_rev(),
            &self.criteria_by_id,
        )?;
        let reusable_sample = pre_captured_sample.filter(|sample| {
            sample.tile.is_none() && !sample.target.trim().is_empty() && !sample.observation_id.id.trim().is_empty()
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
        // R4-14: Re-verify current_rev atomically under `inner` lock after awaiting host
        // observation I/O so a newer steer committed during capture is never closed by a stale final.
        let live_rev = self.current_rev();
        if payload.rev != live_rev {
            return Err(format!(
                "stale final report for rev {}; current task rev advanced to {live_rev}",
                payload.rev
            ));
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
            let max_bytes = effective_max_text_bytes(scope.delivery_config.max_text_bytes);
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
                            observed: finding.observed.clone(),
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
                (self.state.progress_cb)(payload.summary.trim().to_owned());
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
                    if scope.is_revoked() || scope.cancellation.is_cancelled() {
                        return Err(ToolError::Closed(
                            "session delivery revoked or cancelled while capturing final evidence"
                                .into(),
                        ));
                    }
                    // R4-14: Atomically re-check current_rev under the same `inner` lock that
                    // serializes `commit_accepted_steer`, so a stale rev-0 final report that
                    // finished waiting for a screenshot after rev-1 steer arrived NEVER closes the turn.
                    let live_rev = self.state.current_rev();
                    if payload.rev != live_rev {
                        inner.invalid_attempts += 1;
                        return Err(ToolError::InvalidArguments(format!(
                            "OperatorReport rev {} is stale (current task rev is {live_rev} after new steering arrived during final evidence capture); handle rev={live_rev} and resubmit",
                            payload.rev
                        )));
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
                (self.state.progress_cb)(payload.summary.trim().to_owned());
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

fn strip_markdown_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let body = if let Some(idx) = after_open.find('\n') {
        &after_open[idx + 1..]
    } else if let Some(brace) = after_open.find('{') {
        &after_open[brace..]
    } else {
        after_open
    };
    let body = body.trim();
    if let Some(inner) = body.strip_suffix("```") {
        inner.trim()
    } else {
        body
    }
}

fn parse_json_object(raw: &str) -> Result<serde_json::Value, String> {
    let candidate = strip_markdown_code_fence(raw);
    let val: serde_json::Value =
        serde_json::from_str(candidate).map_err(|e| format!("invalid Operator JSON: {e}"))?;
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
    let mut payload: ModelReportPayload = serde_json::from_value(val)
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
            let Some(blocker) = &mut payload.blocker else {
                return Err("non-completed OperatorReport must provide a blocker object".into());
            };
            if !is_non_blank(&blocker.code) {
                return Err("blocker.code must not be blank".into());
            }
            if !is_non_blank(&blocker.detail) {
                blocker.detail = payload.summary.clone();
            }
            if !is_non_blank(&blocker.next_step) {
                blocker.next_step =
                    "Inspect current state and retry or follow up as needed.".into();
            }
        }
    }
    for note in &payload.side_finds {
        if !is_non_blank(&note.title) {
            return Err("side_finds entries require a non-blank title".into());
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

#[cfg(test)]
mod tests {
    use super::*;
    use cua_brain::catalog::{DiveToolCatalog, ToolCapability, ToolChannel, ViewFilter};
    use divekit_contract::ExecutionEpoch;
    use kiki_dive_contract::EffectiveDelivery;
    use serde_json::json;
    use std::collections::BTreeSet;
    use tokio_util::sync::CancellationToken;

    fn minimal_contract() -> OperatorTaskContract {
        serde_json::from_value(json!({
            "schema_version": 2,
            "engine": "byok",
            "target": "local:desktop",
            "mode": "observe",
            "goal": "Inspect screen",
            "acceptance_criteria": []
        }))
        .expect("minimal contract")
    }

    fn make_scope(max_text_bytes: usize, call_key: &str) -> InvocationScope {
        let mut cfg = EffectiveDelivery::default();
        cfg.max_text_bytes = max_text_bytes;
        InvocationScope::new(
            "sess-1",
            "task-1",
            "seg-1",
            call_key,
            ToolChannel::Zenpi,
            ExecutionEpoch(1),
            true,
            BTreeSet::from([ToolCapability::HostDelivery]),
            cfg,
            CancellationToken::new(),
            None,
        )
    }

    #[tokio::test]
    async fn gate_purge_delivery_accepts_fenced_json_large_reports_free_blockers_and_blank_side_finds() {
        // 1. Markdown fenced JSON + arbitrary blocker code + missing detail/next_step + blank side_finds.
        let fenced_blocked = concat!(
            "```json\n",
            r#"{"rev":0,"status":"blocked","summary":"Captcha expired on login page","findings":[],"blocker":{"code":"captcha_expired"},"side_finds":[{"category":"status","title":"Retry banner","detail":"","anchor":""}]}"#,
            "\n```"
        );
        let parsed = parse_and_validate_report(fenced_blocked, 0, &HashMap::new())
            .expect("fenced JSON with custom blocker code and empty side_find fields must pass");
        assert_eq!(parsed.status, ModelReportStatus::Blocked);
        let blocker = parsed.blocker.expect("blocker");
        assert_eq!(blocker.code, "captcha_expired");
        assert_eq!(blocker.detail, "Captcha expired on login page");
        assert!(!blocker.next_step.is_empty());
        assert_eq!(parsed.side_finds.len(), 1);
        assert_eq!(parsed.side_finds[0].detail, "");
        assert_eq!(parsed.side_finds[0].anchor, "");

        // 2. BYOK fallback accepts fenced final text too.
        let state_byok = Arc::new(OperatorDeliveryState::new(
            minimal_contract(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(|_| {}),
        ));
        let fenced_ok = "```json\n{\"rev\":0,\"status\":\"completed\",\"summary\":\"Done\",\"findings\":[],\"blocker\":null,\"side_finds\":[]}\n```";
        state_byok
            .accept_byok_final_text(fenced_ok)
            .await
            .expect("BYOK fallback must strip markdown fences");
        assert!(state_byok.has_accepted_final());

        // 3. Large >4096 B report passes under EffectiveDelivery::default() (256 KiB) AND
        //    under max_text_bytes == 0 (unlimited), while explicit smaller limits (4096 / 4097)
        //    are respected monotonically without any 4096/4097 discontinuity (R4-20).
        let large_summary = "详尽结果".repeat(1_200);
        assert!(large_summary.len() > 4096);
        let large_json = json!({
            "rev": 0,
            "status": "completed",
            "summary": large_summary,
            "findings": [],
            "blocker": null,
            "side_finds": []
        })
        .to_string();

        assert_eq!(effective_max_text_bytes(0), usize::MAX);
        assert_eq!(effective_max_text_bytes(4096), 4096);
        assert_eq!(effective_max_text_bytes(4097), 4097);

        for configured_max in [0usize, EffectiveDelivery::default().max_text_bytes] {
            let state = Arc::new(OperatorDeliveryState::new(
                minimal_contract(),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(|_| {}),
            ));
            let port = Arc::new(OperatorDeliveryPort::new(Arc::clone(&state)));
            let scope = make_scope(configured_max, "call-direct-large");
            let accepted = port
                .submit_user_message(
                    &scope,
                    SendUserMessageArgs {
                        text: large_json.clone(),
                        continue_work: false,
                        severity: Default::default(),
                    },
                )
                .await
                .expect("large report must not be rejected by 4096B gate");
            assert!(accepted.wants_stop);
            assert!(state.has_accepted_final());

            // Real tool catalog entrypoint via HostInvocationConfig::scope -> SendUserMessageTool::invoke.
            let state_cat = Arc::new(OperatorDeliveryState::new(
                minimal_contract(),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(|_| {}),
            ));
            let port_cat: Arc<dyn DeliveryPort> =
                Arc::new(OperatorDeliveryPort::new(Arc::clone(&state_cat)));
            let mut catalog = DiveToolCatalog::new();
            crate::tool_wiring::register_builtin_delivery(&mut catalog).expect("register");
            let view = catalog.freeze_view(&ViewFilter {
                channel: ToolChannel::Zenpi,
                device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
                user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
                is_root_session: true,
            });
            let mut dcfg = EffectiveDelivery::default();
            dcfg.max_text_bytes = configured_max;
            let host_inv = crate::tool_wiring::HostInvocationConfig::new(
                "sess-cat",
                "task-cat",
                ExecutionEpoch(1),
            )
            .with_granted_capabilities(BTreeSet::from([ToolCapability::HostDelivery]))
            .with_delivery_config(dcfg)
            .with_delivery_port(port_cat);
            let cat_scope = host_inv.scope(
                ToolChannel::Zenpi,
                "seg-cat",
                "call-cat-large",
                true,
                CancellationToken::new(),
            );
            view.invoke(
                "send_user_message",
                &cat_scope,
                json!({
                    "text": format!("```json\n{large_json}\n```"),
                    "continue_work": false
                }),
            )
            .await
            .expect("real DiveToolCatalog send_user_message must accept fenced >4096B report");
            assert!(state_cat.has_accepted_final());
        }
    }

    #[tokio::test]
    async fn r4_14_new_steer_during_final_observation_blocks_stale_final_report() {
        let current_rev = Arc::new(AtomicU64::new(0));
        let ack_rev = Arc::new(AtomicU64::new(0));
        let state = Arc::new(OperatorDeliveryState::new(
            minimal_contract(),
            Arc::clone(&current_rev),
            Arc::clone(&ack_rev),
            Arc::new(|_| {}),
        ));

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

        state.set_final_observer(Arc::new(move |_| {
            let entered_tx = Arc::clone(&entered_tx);
            let release_rx = Arc::clone(&release_rx);
            Box::pin(async move {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().await.take() {
                    let _ = rx.await;
                }
                None
            })
        }));

        let port = Arc::new(OperatorDeliveryPort::new(Arc::clone(&state)));
        let stale_json = json!({
            "rev": 0,
            "status": "completed",
            "summary": "finished rev 0",
            "findings": [],
            "blocker": null,
            "side_finds": []
        })
        .to_string();

        let port_bg = Arc::clone(&port);
        let task = tokio::spawn(async move {
            let scope = make_scope(0, "call-stale-final-0");
            port_bg
                .submit_user_message(
                    &scope,
                    SendUserMessageArgs {
                        text: stale_json,
                        continue_work: false,
                        severity: Default::default(),
                    },
                )
                .await
        });

        // Wait until final observation capture is in flight, then commit a newer steer rev=1.
        entered_rx.await.expect("final observer started");
        current_rev.store(1, Ordering::Release);
        let _ = release_tx.send(());

        let stale_res = task.await.expect("join").expect_err(
            "R4-14: stale rev=0 final must be rejected when rev advanced to 1 during capture",
        );
        assert!(
            matches!(stale_res, ToolError::InvalidArguments(ref msg) if msg.contains("is stale")),
            "unexpected error: {stale_res:?}"
        );
        assert!(
            !state.has_accepted_final(),
            "stale final must never close the turn"
        );
        assert_eq!(state.acknowledged_rev(), 0);

        // Fresh rev=1 final report succeeds and closes the turn cleanly.
        let fresh_json = json!({
            "rev": 1,
            "status": "completed",
            "summary": "finished rev 1",
            "findings": [],
            "blocker": null,
            "side_finds": []
        })
        .to_string();
        let accepted = port
            .submit_user_message(
                &make_scope(0, "call-fresh-final-1"),
                SendUserMessageArgs {
                    text: fresh_json,
                    continue_work: false,
                    severity: Default::default(),
                },
            )
            .await
            .expect("rev=1 final must be accepted");
        assert!(accepted.wants_stop);
        assert!(state.has_accepted_final());
        assert_eq!(state.acknowledged_rev(), 1);
    }
}
