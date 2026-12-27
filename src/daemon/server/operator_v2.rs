use super::jobs::{
    ActiveOperatorJob, DomainGrantGuard, JobProgress, OPERATOR_CLEANUP_GRACE, RECENT_JOBS,
};
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

pub(super) enum LaunchTurnError {
    Failure(Failure),
    Ipc { code: String, message: String },
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn request_fingerprint(req: &OperatorRunRequest) -> String {
    let mut normalized = req.clone();
    normalized.submission_id = None;
    let payload = serde_json::to_vec(&normalized).unwrap_or_default();
    let mut hasher = Sha256::new();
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
    cua_contract::sanitize_preserving_whitespace(&raw, true)
}

fn build_skydive_continuation_summary(sess: &StoredSessionRecord) -> Option<String> {
    let mut parts = Vec::new();
    parts.push(format!(
        "Continuing SkyDive session {} on target {} (previous model: {}).",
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
    }
    let raw = parts.join("\n");
    Some(cua_contract::sanitize_preserving_whitespace(&raw, true))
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

fn build_followup_contract(sess: &StoredSessionRecord, message: String) -> OperatorTaskContract {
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
    contract.provider = sess.provider.clone();
    contract.model = if sess.model.is_empty() {
        None
    } else {
        Some(sess.model.clone())
    };
    contract.reasoning_effort = sess.reasoning_effort.clone();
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
        Box::pin(async move {
        let Some(runner) = self.0.operator_runner.clone() else {
            return Err(LaunchTurnError::Ipc {
                code: "operator_unavailable".into(),
                message: "Operator runner is not mounted on this daemon instance".into(),
            });
        };
        let store = self
            .operator_store()
            .map_err(|(code, message)| LaunchTurnError::Ipc { code, message })?;

        if let Err(err) = contract.validate() {
            return Err(LaunchTurnError::Ipc {
                code: err.code.into(),
                message: err.detail,
            });
        }

        let target_sig = contract.target_signature();
        let config_snapshot = self.in_force().clone();

        // 0. Resolve dynamic resource aliases OUTSIDE daemon concurrency locks.
        let resolved_resources = runner
            .resolve_resources(&contract, &config_snapshot)
            .await
            .map(normalize_resource_reservations)
            .map_err(|err| LaunchTurnError::Ipc {
                code: err.code.into(),
                message: err.message,
            })?;

        // Check SQLite duplicate task_id outside async locks (unless this turn was pre-allocated in queued_turns).
        if !preallocated_queued && store.load_turn(task_id.0).ok().flatten().is_some() {
            return Err(LaunchTurnError::Ipc {
                code: "task_exists".into(),
                message: format!("operator task {} already exists", task_id.0),
            });
        }

        // Resolve legacy `resume_from` outside async locks if already persisted in SQLite.
        let sqlite_resume_turn = if let Some(prev_id) = contract.resume_from {
            store.load_turn(prev_id).ok().flatten()
        } else {
            None
        };

        // Fixed lock order: `job` (Uplink) -> `operators` (multi-slot Operator table).
        let uplink_guard = self.0.job.lock().await;
        let mut ops = self.0.operators.lock().await;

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
        // through the shared `DomainArbiter` (covering Core, Uplink, Operators, and cua-devices).
        let domain_reservations: Vec<cua_contract::DomainReservation> = resolved_resources
            .iter()
            .map(ResourceReservation::to_domain_reservation)
            .collect();
        let holder_id = format!("operator:{}", task_id.0);
        let write_domains: Vec<cua_contract::PhysicalDomainKey> = domain_reservations
            .iter()
            .filter(|r| r.access == cua_contract::DomainAccess::Write)
            .map(|r| r.key.clone())
            .collect();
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

        let default_timeout_ms = config_snapshot.control.effective_operator_timeout_ms(
            contract.budget.as_ref().and_then(|b| b.timeout_ms),
            None,
        );
        let cancel = CancellationToken::new();
        let cancel_reason = Arc::new(std::sync::Mutex::new(None));
        let server_for_progress = self.clone();
        let progress_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg: String| {
            server_for_progress.record_progress(task_id, msg);
        });

        let store_for_journal = Arc::clone(&store);
        let on_journal_bound: Arc<dyn Fn(std::path::PathBuf, String) + Send + Sync> =
            Arc::new(move |path, jsid| {
                let _ = store_for_journal.record_journal_binding(session_id, &path, &jsid);
            });

        let store_for_trace = Arc::clone(&store);
        let server_for_trace = self.clone();
        let trace_sink: Arc<dyn Fn(OperatorTraceEventInput) + Send + Sync> =
            Arc::new(move |ev| {
                if store_for_trace.append_event(session_id, &ev).is_ok() {
                    server_for_trace.notify_operator_update();
                }
            });

        let store_for_art = Arc::clone(&store);
        let artifact_sink: Arc<dyn Fn(OperatorArtifactRegistration) + Send + Sync> =
            Arc::new(move |reg| {
                let _ = store_for_art.register_artifact(&reg);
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
            config: config_snapshot,
            timeout_ms: default_timeout_ms,
            cancel: cancel.clone(),
            cancel_reason: Arc::clone(&cancel_reason),
            progress: progress_cb,
            on_journal_bound: Some(on_journal_bound),
            trace_sink: Some(trace_sink),
            artifact_sink: Some(artifact_sink),
        };

        let prepared = runner.prepare(ctx).map_err(|err| LaunchTurnError::Ipc {
            code: err.code.into(),
            message: err.message,
        })?;
        let timeout_ms = prepared.effective_timeout_ms.unwrap_or(default_timeout_ms);
        let bound_engine = prepared.engine;
        let binding_report = prepared.binding.clone();
        let schema_version = contract.schema_version;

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
        let _ = store.upsert_session_and_start_turn(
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
        );
        let _ = store.append_event(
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
        );
        self.notify_operator_update();

        let initial_view = self
            .operator_status_view(task_id, 0, None)
            .map_err(|(code, message)| LaunchTurnError::Ipc { code, message })?;

        // Spawn supervisor task AFTER releasing locks and persisting initial state.
        let server = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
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
                            OperatorReceipt {
                                schema_version,
                                task_id: task_id.0,
                                session_id: Some(session_id.to_string()),
                                engine: bound_engine,
                                targets: Vec::new(),
                                rev: server.operator_current_rev(task_id),
                                status: OperatorStatus::Failed,
                                completed: false,
                                verified: false,
                                summary: "Operator task timed out and cleanup was not confirmed within grace period.".into(),
                                verification_evidence: Vec::new(),
                                blocker: Some(OperatorBlocker {
                                    code: "cleanup_unconfirmed".into(),
                                    detail: format!("task exceeded timeout_ms={timeout_ms} and did not confirm cleanup"),
                                    next_step: "Inspect destination state and active input leases before retrying.".into(),
                                    screenshot_path: None,
                                }),
                                artifacts: Vec::new(),
                                side_finds: Vec::new(),
                                actions_planned: 0,
                                actions_executed: 0,
                                cost_micro_usd: None,
                                elapsed_ms,
                                warnings: vec!["original_stop_reason:timeout".into()],
                                binding: None,
                                action_deliveries: Vec::new(),
                                has_unknown_delivery: false,
                            }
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
                            OperatorReceipt {
                                schema_version,
                                task_id: task_id.0,
                                session_id: Some(session_id.to_string()),
                                engine: bound_engine,
                                targets: Vec::new(),
                                rev: server.operator_current_rev(task_id),
                                status: OperatorStatus::Failed,
                                completed: false,
                                verified: false,
                                summary: "Daemon shutting down before operator cleanup was confirmed.".into(),
                                verification_evidence: Vec::new(),
                                blocker: Some(OperatorBlocker {
                                    code: "cleanup_unconfirmed".into(),
                                    detail: "daemon shutdown interrupted operator cleanup".into(),
                                    next_step: "Verify destination state after daemon restart.".into(),
                                    screenshot_path: None,
                                }),
                                artifacts: Vec::new(),
                                side_finds: Vec::new(),
                                actions_planned: 0,
                                actions_executed: 0,
                                cost_micro_usd: None,
                                elapsed_ms,
                                warnings: vec!["original_stop_reason:session_stopped".into()],
                                binding: None,
                                action_deliveries: Vec::new(),
                                has_unknown_delivery: false,
                            }
                        }
                    }
                }
            };

            // Register any artifacts listed in `receipt.artifacts` OUTSIDE `_session_guard` and off
            // the Tokio worker thread (`spawn_blocking`) so disk I/O + hashing never block session locks.
            let artifacts_to_reg: Vec<OperatorArtifactRegistration> = receipt
                .artifacts
                .iter()
                .enumerate()
                .filter_map(|(idx, art)| {
                    let p = std::path::PathBuf::from(&art.path);
                    if !p.is_file() {
                        return None;
                    }
                    let art_id = if art.id.trim().is_empty() {
                        format!("art_{}", idx + 1)
                    } else {
                        art.id.clone()
                    };
                    let mime = infer_artifact_mime(art.kind, &p);
                    let redact_text = should_redact_artifact(art.kind, &mime);
                    Some(OperatorArtifactRegistration {
                        artifact_id: art_id,
                        task_id: task_id.0,
                        session_id: Some(session_id),
                        kind: art.kind,
                        target: art.target.clone(),
                        source_path: p,
                        mime,
                        redact_text,
                        ttl_ms: None,
                    })
                })
                .collect();
            let registered_artifact_ids = if artifacts_to_reg.is_empty() {
                Vec::new()
            } else {
                let store_for_reg = Arc::clone(&store);
                tokio::task::spawn_blocking(move || {
                    let mut ids = Vec::new();
                    for reg in artifacts_to_reg {
                        if store_for_reg.register_artifact(&reg).is_ok() {
                            ids.push(reg.artifact_id);
                        }
                    }
                    ids
                })
                .await
                .unwrap_or_default()
            };

            // Session-level short critical section shared with steer / queue admission (blueprint §四).
            let session_lock = server.operator_session_lock(session_id);
            let _session_guard = session_lock.lock().await;

            let recorded_reason = *cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
            let mut final_receipt = receipt;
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

            let (next_session_state, pending_input, freeze_queued) =
                if recorded_reason == Some(OperatorCancelReason::HumanTakeover) {
                    (
                        OperatorSessionState::PausedHuman,
                        Some(PendingHumanInput {
                            pending_id: Uuid::new_v4().to_string(),
                            task_id: task_id.0,
                            kind: "human_takeover".into(),
                            detail: "Human takeover paused this session.".into(),
                            next_step: "Resume desktop control and reply with matching reply_to to continue.".into(),
                            evidence_summary: Some(final_receipt.summary.clone()),
                            created_at_ms: now_ms(),
                        }),
                        true,
                    )
                } else if final_receipt.status == OperatorStatus::NeedsHuman {
                    let blocker_code = final_receipt
                        .blocker
                        .as_ref()
                        .map(|b| b.code.clone())
                        .unwrap_or_else(|| "needs_human".into());
                    let is_takeover = blocker_code == "human_takeover";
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
                        if is_takeover {
                            OperatorSessionState::PausedHuman
                        } else {
                            OperatorSessionState::AwaitingInput
                        },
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
                } else if matches!(
                    recorded_reason,
                    Some(
                        OperatorCancelReason::CallerCancelled
                            | OperatorCancelReason::EmergencyStop
                            | OperatorCancelReason::SessionStopped
                    )
                ) {
                    (OperatorSessionState::Idle, None, true)
                } else {
                    (OperatorSessionState::Idle, None, false)
                };

            let summary = final_receipt.to_resume_summary(target_sig.clone());
            let mut committed_rev = final_receipt.rev;
            let mut finished_to_cancel = None;
            let mut quarantined_domain_guard = None;
            {
                let mut ops = server.0.operators.lock().await;
                if let Some(mut job) = ops.active.remove(&task_id) {
                    if ops.session_active.get(&session_id) == Some(&task_id) {
                        ops.session_active.remove(&session_id);
                    }
                    committed_rev = committed_rev.max(job.rev);
                    final_receipt.rev = committed_rev;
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
                        if entry.binding.is_none() {
                            entry.binding = final_receipt.binding.clone();
                        }
                        entry.receipt = Some(final_receipt.clone());
                        entry.resume_summary = Some(summary);
                    }
                    drop(history);
                    finished_to_cancel = Some(job.finished.clone());
                }
            }

            let event_kind = match next_session_state {
                OperatorSessionState::PausedHuman => "paused_human",
                OperatorSessionState::AwaitingInput => "awaiting_input",
                _ => "turn_finished",
            };
            let _ = store.append_event(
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
            );
            let _ = store.settle_turn(
                session_id,
                task_id.0,
                committed_rev,
                &final_receipt,
                next_session_state,
                pending_input.as_ref(),
                freeze_queued,
            );
            if let Some(fin) = finished_to_cancel {
                fin.cancel();
            }

            if cleanup_unconfirmed_quarantine {
                let server_reap = server.clone();
                tokio::spawn(async move {
                    let _quarantine_guard = quarantined_domain_guard;
                    let _ = run.await;
                    drop(_quarantine_guard);
                    server_reap.notify_operator_update();
                });
            }

            // Auto-dequeue next non-frozen FIFO queued turn if session settled cleanly to Idle.
            if next_session_state == OperatorSessionState::Idle
                && !freeze_queued
                && !cleanup_unconfirmed_quarantine
                && !server.0.cancel.is_cancelled()
                && let Ok(Some(queued)) = store.pop_next_queued_turn(session_id)
            {
                server.start_dequeued_turn(session_id, queued).await;
            }

            drop(_session_guard);
            server.notify_operator_update();
            server.refresh_panel().await;
        });

        self.refresh_panel().await;
        Ok(initial_view)
        })
    }

    /// Launch a turn popped from `queued_turns` (already holding `session_lock`).
    async fn start_dequeued_turn(&self, session_id: Uuid, queued: StoredQueuedTurn) {
        let Ok(store) = self.operator_store() else {
            return;
        };
        let Some(sess) = store.load_session(session_id).ok().flatten() else {
            return;
        };
        let context_mode = queued
            .contract
            .context_mode
            .unwrap_or(OperatorContextMode::Direct);
        let resume_journal = build_journal_resume(&store, &sess, context_mode);
        let handoff_summary = if sess.engine == OperatorEngine::Skydive {
            build_skydive_continuation_summary(&sess)
        } else {
            None
        };
        match Box::pin(self.launch_operator_turn(
            session_id,
            JobRef(queued.task_id),
            sess.head_task_id,
            queued.contract.clone(),
            resume_journal,
            handoff_summary,
            true,
            false,
        ))
        .await
        {
            Ok(_) => {
                let _ = store
                    .update_submission_delivery(queued.submission_id, SubmissionDelivery::Applied);
            }
            Err(err) => {
                let (code, detail) = match err {
                    LaunchTurnError::Failure(f) => ("launch_failed".to_owned(), f.to_string()),
                    LaunchTurnError::Ipc { code, message } => (code, message),
                };
                let receipt = OperatorReceipt {
                    schema_version: OPERATOR_SCHEMA_VERSION_V2,
                    task_id: queued.task_id,
                    session_id: Some(session_id.to_string()),
                    engine: sess.engine,
                    targets: Vec::new(),
                    rev: 0,
                    status: OperatorStatus::Failed,
                    completed: false,
                    verified: false,
                    summary: format!("Queued turn could not start ({code}): {detail}"),
                    verification_evidence: Vec::new(),
                    blocker: Some(OperatorBlocker {
                        code,
                        detail,
                        next_step: "Resolve the conflict or issue a fresh turn.".into(),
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
                let _ = store.update_submission_delivery(
                    queued.submission_id,
                    SubmissionDelivery::Rejected,
                );
                let _ = store.settle_turn(
                    session_id,
                    queued.task_id,
                    0,
                    &receipt,
                    OperatorSessionState::Idle,
                    None,
                    false,
                );
                self.notify_operator_update();
            }
        }
    }

    /// Operator v2 unified run entrypoint (blueprint §三, §四, §七).
    pub(super) async fn operator_run_v2(&self, req: OperatorRunRequest) -> Response {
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
        let fingerprint = request_fingerprint(&req);

        // Idempotency / conflict check before mutating any state.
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
                let session = store
                    .load_session_summary(rec.session_id)
                    .ok()
                    .flatten();
                let task_view = self
                    .operator_status_view(JobRef(rec.task_id), 0, None)
                    .ok();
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
                return Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
                    session_id: rec.session_id,
                    task_id: rec.task_id,
                    submission_id,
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
                }));
            }
            Ok(SubmissionCheck::New) => {}
            Err(err) => {
                return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                });
            }
        }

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

            match self
                .launch_operator_turn(
                    session_id,
                    task_id,
                    parent_task_id,
                    contract,
                    None,
                    handoff_summary,
                    false,
                    false,
                )
                .await
            {
                Ok(view) => {
                    let _ = store.record_submission(
                        submission_id,
                        session_id,
                        task_id.0,
                        &fingerprint,
                        req.delivery_mode,
                        SubmissionDisposition::Started,
                        SubmissionDelivery::Applied,
                        Some(0),
                    );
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
            }
        }

        // Branch 3 & 4: Existing session (`session_id` + `contract` OR `session_id` + `message`).
        let session_id = req.session_id.expect("checked above");
        let session_lock = self.operator_session_lock(session_id);
        let _session_guard = session_lock.lock().await;

        let Some(stored_session) = store
            .load_session(session_id)
            .map_err(|_| Failure::Invalid("store_unavailable"))?
        else {
            return Ok(IpcResponse::Error {
                code: "session_not_found".into(),
                message: format!("operator session {session_id} not found"),
            });
        };

        // Enforce `reply_to` matching for `paused_human` / `awaiting_input` and reject stale tokens.
        match stored_session.state {
            OperatorSessionState::PausedHuman | OperatorSessionState::AwaitingInput => {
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
                        &store,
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
        let next_contract = if let Some(mut contract) = req.contract.clone() {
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
            // Pin `Auto` to the session's settled engine and preserve unspecified provider/model/effort.
            contract.engine = match stored_session.engine {
                OperatorEngine::Byok => OperatorEnginePreference::Byok,
                OperatorEngine::Skydive => OperatorEnginePreference::Skydive,
            };
            if contract.provider.is_none() {
                contract.provider = stored_session.provider.clone();
            }
            if contract.model.is_none() && !stored_session.model.is_empty() {
                contract.model = Some(stored_session.model.clone());
            }
            if contract.reasoning_effort.is_none() {
                contract.reasoning_effort = stored_session.reasoning_effort.clone();
            }
            contract
        } else {
            let msg = req.message.clone().expect("validated above");
            build_followup_contract(&stored_session, msg)
        };

        // If a turn is currently active on this session -> Queue (FIFO) with pre-allocated task_id.
        if active_task.is_some() {
            let queued_task_id = req.task_id.unwrap_or_else(Uuid::new_v4);
            let pos = match store.enqueue_turn(
                session_id,
                queued_task_id,
                submission_id,
                &next_contract,
            ) {
                Ok(p) => p,
                Err(err) => {
                    return Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    });
                }
            };
            let _ = store.record_submission(
                submission_id,
                session_id,
                queued_task_id,
                &fingerprint,
                DeliveryMode::Queue,
                SubmissionDisposition::Queued,
                SubmissionDelivery::Stored,
                None,
            );
            let _ = store.append_event(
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
            );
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
                resources: Vec::new(),
                task_view: None,
            }));
        }

        // Session is Idle (or PausedHuman/AwaitingInput with valid reply_to) -> start immediately!
        let context_mode = next_contract
            .context_mode
            .unwrap_or(OperatorContextMode::Direct);
        let resume_journal = build_journal_resume(&store, &stored_session, context_mode);
        let handoff_summary = if stored_session.engine == OperatorEngine::Skydive {
            build_skydive_continuation_summary(&stored_session)
        } else {
            None
        };
        let task_id = JobRef(req.task_id.unwrap_or_else(Uuid::new_v4));
        match self
            .launch_operator_turn(
                session_id,
                task_id,
                stored_session.head_task_id,
                next_contract,
                resume_journal,
                handoff_summary,
                false,
                false,
            )
            .await
        {
            Ok(view) => {
                let _ = store.record_submission(
                    submission_id,
                    session_id,
                    task_id.0,
                    &fingerprint,
                    req.delivery_mode,
                    SubmissionDisposition::Started,
                    SubmissionDelivery::Applied,
                    Some(0),
                );
                Ok(IpcResponse::OperatorRunV2(OperatorRunAck {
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
                }))
            }
            Err(LaunchTurnError::Failure(f)) => Err(f),
            Err(LaunchTurnError::Ipc { code, message }) => {
                Ok(IpcResponse::Error { code, message })
            }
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

        let _ = store.record_submission(
            submission_id,
            session_id,
            task_id.0,
            fingerprint,
            DeliveryMode::Steer,
            SubmissionDisposition::Steered,
            SubmissionDelivery::Stored,
            Some(rev),
        );

        let cmd = OperatorSteerCommand {
            submission_id,
            rev,
            text: text.clone(),
        };
        let steer_delivery =
            match tokio::time::timeout(ipc::IPC_CLIENT_TIMEOUT, sink.steer(cmd)).await {
                Ok(Ok(d)) => d,
                Ok(Err(err)) => {
                    let _ = store.record_submission(
                        submission_id,
                        session_id,
                        task_id.0,
                        fingerprint,
                        DeliveryMode::Steer,
                        SubmissionDisposition::Rejected,
                        SubmissionDelivery::Rejected,
                        Some(rev),
                    );
                    self.record_progress(task_id, format!("steer:{submission_id}:undelivered"));
                    return Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    });
                }
                Err(_) => {
                    let _ = store.record_submission(
                        submission_id,
                        session_id,
                        task_id.0,
                        fingerprint,
                        DeliveryMode::Steer,
                        SubmissionDisposition::Steered,
                        SubmissionDelivery::Unknown,
                        Some(rev),
                    );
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

        let committed_rev = {
            let mut ops = self.0.operators.lock().await;
            let Some(op) = ops.active.get_mut(&task_id) else {
                let _ = store
                    .update_submission_delivery(submission_id, SubmissionDelivery::Unknown);
                return Ok(IpcResponse::Error {
                    code: "turn_changed".into(),
                    message: format!(
                        "operator task {} finished before steer could be committed",
                        task_id.0
                    ),
                });
            };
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

        let sub_delivery = match steer_delivery {
            SteerDelivery::Queued => SubmissionDelivery::Forwarded,
            SteerDelivery::Forwarded => SubmissionDelivery::Applied,
        };
        let _ = store.update_turn_rev(task_id.0, committed_rev);
        let _ = store.record_submission(
            submission_id,
            session_id,
            task_id.0,
            fingerprint,
            DeliveryMode::Steer,
            SubmissionDisposition::Steered,
            sub_delivery,
            Some(committed_rev),
        );
        let _ = store.append_event(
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
        );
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
                        Ok(s) => s,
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
            let turn = store
                .load_turn(tid)
                .map_err(|e| (e.code.to_owned(), e.message))?
                .ok_or_else(|| {
                    (
                        "unknown_task".to_owned(),
                        format!("operator task {tid} not found"),
                    )
                })?;
            let is_queued = store.is_task_queued(tid).unwrap_or(false);
            let sess = store.load_session(turn.session_id).ok().flatten();
            let sess_state = sess.as_ref().map(|s| s.state);
            let pending_input = sess
                .as_ref()
                .filter(|s| s.head_task_id == Some(tid))
                .and_then(|s| s.pending_input.clone());

            let is_ready = !is_queued && turn.state == TaskState::Finished;
            let entry = WaitTaskState {
                task_id: tid,
                session_id: Some(turn.session_id),
                state: turn.state,
                session_state: sess_state,
                pending_input,
                receipt: if is_ready { turn.receipt } else { None },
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

        // Case 2: Cancel an active turn + freeze all queued follow-ups on its session.
        let active_session_id = {
            let mut ops = self.0.operators.lock().await;
            if let Some(op) = ops.active.get_mut(&JobRef(tid)) {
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
