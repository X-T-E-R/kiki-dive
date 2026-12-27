use super::operator_v2::LaunchTurnError;
use super::*;
use crate::{
    control::{
        CommandOutcome, DEFAULT_DOUBLE_ESCAPE_WINDOW, PhysicalInputAction, PhysicalInputTracker,
        monitor_health::MonitorSupervisor, should_pause_on_monitor_failure,
    },
    desktop::{DesktopError, InputEvent, Rect},
    overlay::{HudContext, OverlayEvent, PillState, Scene, TrustedPresentation},
};
use futures::stream::BoxStream;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::{Duration, Instant};
use uuid::Uuid;

pub(super) struct DomainGrantGuard {
    grant_id: Option<u64>,
    holder_id: String,
    write_domains: Vec<cua_contract::PhysicalDomainKey>,
    arbiter: Arc<dyn cua_contract::DomainArbiter>,
}

impl DomainGrantGuard {
    pub(super) fn new(
        grant_id: u64,
        holder_id: impl Into<String>,
        write_domains: Vec<cua_contract::PhysicalDomainKey>,
        arbiter: Arc<dyn cua_contract::DomainArbiter>,
    ) -> Self {
        Self {
            grant_id: Some(grant_id),
            holder_id: holder_id.into(),
            write_domains,
            arbiter,
        }
    }

    pub(super) fn touches_domains(
        &self,
        domains: &[cua_contract::PhysicalDomainKey],
        emergency_stop: bool,
    ) -> bool {
        emergency_stop || self.write_domains.iter().any(|d| domains.contains(d))
    }

    pub(super) fn into_quarantine(mut self) -> Option<DomainQuarantineGuard> {
        let id = self.grant_id.take()?;
        let qid = self.arbiter.quarantine(id).or_else(|| {
            if self.write_domains.is_empty() {
                None
            } else {
                self.arbiter
                    .quarantine_domains(&self.holder_id, &self.write_domains)
            }
        })?;
        Some(DomainQuarantineGuard {
            quarantine_id: Some(qid),
            arbiter: Arc::clone(&self.arbiter),
        })
    }
}

impl Drop for DomainGrantGuard {
    fn drop(&mut self) {
        if let Some(id) = self.grant_id.take() {
            self.arbiter.release(id);
        }
    }
}

pub(super) struct DomainQuarantineGuard {
    quarantine_id: Option<u64>,
    arbiter: Arc<dyn cua_contract::DomainArbiter>,
}

impl Drop for DomainQuarantineGuard {
    fn drop(&mut self) {
        if let Some(id) = self.quarantine_id.take() {
            self.arbiter.release_quarantine(id);
        }
    }
}

pub(super) struct UplinkJob {
    pub name: String,
    pub adapter: Arc<dyn UplinkAdaptor>,
    pub pending: Option<AgentPermissionRequest>,
    pub card: Option<TrustedPresentation>,
    pub _grant: GrantGuard,
    pub _domain_guard: DomainGrantGuard,
}

pub(super) struct ActiveOperatorJob {
    pub id: JobRef,
    pub session_id: Uuid,
    pub steer_sink: Arc<dyn OperatorSteerSink>,
    pub cancel: CancellationToken,
    pub cancel_reason: Arc<std::sync::Mutex<Option<OperatorCancelReason>>>,
    pub rev: u64,
    pub next_reserved_rev: u64,
    pub submissions: HashMap<Uuid, (String, u64, SteerDelivery)>,
    pub resources: Vec<ResourceReservation>,
    pub domain_guard: Option<DomainGrantGuard>,
    pub finished: CancellationToken,
    pub cancelling: bool,
}

impl ActiveOperatorJob {
    fn touches_resource(&self, target: &OperatorResourceKey) -> bool {
        self.resources.iter().any(|r| &r.key == target)
    }
}

/// Concurrent Operator task table (identity & session routing only).
/// Physical write exclusivity and unconfirmed-cleanup quarantine live solely
/// in the shared [`cua_contract::DomainArbiter`].
#[derive(Default)]
pub(super) struct OperatorJobs {
    pub active: HashMap<JobRef, ActiveOperatorJob>,
    /// Active turn per logical v2 session (`session_id -> active task_id`).
    pub session_active: HashMap<Uuid, JobRef>,
}

pub(super) enum JobKind {
    Uplink(UplinkJob),
}

pub(super) struct Job {
    pub id: JobRef,
    pub kind: JobKind,
    finished: CancellationToken,
    cancelling: bool,
}

impl Job {
    pub(super) fn has_pending_permission(&self) -> bool {
        matches!(&self.kind, JobKind::Uplink(u) if u.pending.is_some())
    }

    fn as_uplink(&self) -> Option<&UplinkJob> {
        match &self.kind {
            JobKind::Uplink(u) => Some(u),
        }
    }

    fn as_uplink_mut(&mut self) -> Option<&mut UplinkJob> {
        match &mut self.kind {
            JobKind::Uplink(u) => Some(u),
        }
    }
}

pub(super) const PROGRESS_CAPACITY: usize = 64;
pub(super) const RECENT_JOBS: usize = 8;
pub(super) const OPERATOR_CLEANUP_GRACE: Duration = Duration::from_secs(15);

pub(super) struct JobProgress {
    pub(super) id: JobRef,
    pub(super) session_id: Option<Uuid>,
    pub(super) is_operator: bool,
    pub(super) entries: VecDeque<UplinkProgressEntry>,
    pub(super) last_seq: u64,
    pub(super) finished: bool,
    pub(super) state: TaskState,
    pub(super) rev: u64,
    pub(super) receipt: Option<OperatorReceipt>,
    pub(super) resume_summary: Option<OperatorResumeSummary>,
    pub(super) binding: Option<BindingReport>,
    pub(super) resources: Vec<ResourceReservation>,
}

impl DaemonServer {
    pub(super) async fn steer(&self, job_ref: JobRef, text: String) -> Response {
        if text.trim().is_empty() {
            return Err(Failure::Invalid("empty_prompt"));
        }
        // Never hold the job lock across an agent write. Escape can cancel it.
        let adapter = self
            .0
            .job
            .lock()
            .await
            .as_ref()
            .filter(|job| job.id == job_ref && !job.cancelling)
            .and_then(|job| job.as_uplink().map(|u| u.adapter.clone()))
            .ok_or(Failure::Invalid("unknown_job"))?;
        if !matches!(
            self.control().status().await?.state,
            SessionState::Ready | SessionState::Listening
        ) {
            return Err(Failure::Invalid("session_busy"));
        }
        let delivery =
            match tokio::time::timeout(ipc::IPC_CLIENT_TIMEOUT, adapter.steer(job_ref, text)).await
            {
                Ok(Ok(delivery)) => delivery,
                Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Err(Failure::Invalid("steer_queue_full"));
                }
                Ok(Err(e)) if e.kind() != io::ErrorKind::TimedOut => return Err(e.into()),
                _ => return Ok(IpcResponse::Error {
                    code: "steer_timeout".into(),
                    message:
                        "Steering timed out. Delivery unknown. Check job progress before retrying."
                            .into(),
                }),
            };
        Ok(IpcResponse::Steered(SteerReceipt { job_ref, delivery }))
    }

    pub(super) fn progress(
        &self,
        job_ref: JobRef,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Response {
        let history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let job = history
            .iter()
            .find(|j| j.id == job_ref && !j.is_operator)
            .ok_or(Failure::Invalid("unknown_job"))?;
        let entries: Vec<_> = job
            .entries
            .iter()
            .filter(|entry| entry.seq > after_seq)
            .take(limit.unwrap_or(PROGRESS_CAPACITY))
            .cloned()
            .collect();
        let next_cursor = entries.last().map_or(after_seq, |entry| entry.seq);
        Ok(IpcResponse::UplinkProgress(UplinkProgressPage {
            job_ref,
            entries,
            next_cursor,
            finished: job.finished
                && job
                    .entries
                    .back()
                    .is_none_or(|entry| entry.seq <= next_cursor),
        }))
    }

    pub(super) fn latest_progress(&self) -> Option<String> {
        let history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let job = history.back().filter(|j| !j.finished)?;
        Some(job.entries.back()?.message.clone())
    }

    pub(super) fn record_progress(&self, id: JobRef, message: String) {
        let mut operator_event: Option<(Uuid, u64, String)> = None;
        {
            let mut history = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(job) = history
                .iter_mut()
                .rev()
                .find(|j| j.id == id && !j.finished)
            else {
                return;
            };
            let is_operator = job.is_operator;
            let seq = job.last_seq.saturating_add(1);
            job.last_seq = seq;
            if job.entries.len() == PROGRESS_CAPACITY {
                job.entries.pop_front();
            }
            job.entries.push_back(UplinkProgressEntry {
                seq,
                timestamp_ms: std::time::UNIX_EPOCH
                    .elapsed()
                    .unwrap_or_default()
                    .as_millis() as u64,
                message: message.clone(),
            });
            if is_operator {
                operator_event = job.session_id.map(|sid| (sid, job.rev, message));
            }
        }
        if let Some((session_id, rev, summary)) = operator_event {
            if let Ok(store) = self.operator_store() {
                let _ = store.append_event(
                    session_id,
                    &OperatorTraceEventInput {
                        task_id: id.0,
                        rev,
                        kind: "progress".into(),
                        summary,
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
            }
            self.notify_operator_update();
        }
        self.publish_panel(None);
    }

    pub(super) async fn uplink_list(&self) -> Vec<UplinkInfo> {
        let current = self.0.job.lock().await;
        self.0
            .routes
            .iter()
            .map(|(name, (kind, adapter))| {
                let job = current
                    .as_ref()
                    .filter(|j| j.as_uplink().is_some_and(|u| u.name == *name));
                UplinkInfo {
                    name: name.clone(),
                    kind: *kind,
                    capabilities: adapter.capabilities(),
                    active_job: job.map(|j| j.id),
                    permission_pending: job.is_some_and(Job::has_pending_permission),
                }
            })
            .collect()
    }

    pub(super) async fn start_job(&self, name: String, text: String) -> Response {
        let (_, adapter) = self
            .0
            .routes
            .get(&name)
            .ok_or(Failure::Invalid("unknown_uplink"))?;
        let grant = self.acquire_grant(GrantOwner::Uplink).await?;
        let mut current = self.0.job.lock().await;
        if current.is_some() {
            return Err(Failure::Busy(GrantOwner::Uplink));
        }
        let uplink_holder = format!("uplink:{name}");
        let domain_receipt = self
            .try_acquire_domain_with_reclaim(
                &uplink_holder,
                &[cua_contract::DomainReservation::write(
                    cua_contract::PhysicalDomainKey::Local,
                )],
            )
            .await
            .map_err(|_| Failure::Busy(GrantOwner::Cli))?;
        let domain_guard = DomainGrantGuard::new(
            domain_receipt.grant_id,
            uplink_holder,
            vec![cua_contract::PhysicalDomainKey::Local],
            Arc::clone(&self.0.domain_arbiter),
        );
        if !matches!(
            self.control().status().await?.state,
            SessionState::Ready | SessionState::Listening
        ) {
            return Err(Failure::Invalid("session_busy"));
        }
        // During an external job the desktop owner may be idle. Its state
        // stream then has no transition on the first Escape. Subscribe only
        // for the lifetime of the job, before the child can start work.
        let input = self
            .0
            .desktop
            .clone()
            .filter(|d| d.capabilities().physical_input_monitoring)
            .map(|d| (d.events(), d));
        let receipt = adapter.prompt(text).await?;
        let id = receipt.job_ref;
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
                id,
                session_id: None,
                is_operator: false,
                entries: VecDeque::new(),
                last_seq: 0,
                finished: false,
                state: TaskState::Running,
                rev: 0,
                receipt: None,
                resume_summary: None,
                binding: None,
                resources: Vec::new(),
            });
        }
        *current = Some(Job {
            id,
            kind: JobKind::Uplink(UplinkJob {
                name,
                adapter: adapter.clone(),
                pending: None,
                card: None,
                _grant: grant,
                _domain_guard: domain_guard,
            }),
            finished: CancellationToken::new(),
            cancelling: false,
        });
        drop(current);
        let server = self.clone();
        let adapter = adapter.clone();
        tokio::spawn(async move {
            let follow = server.follow(id, adapter);
            tokio::pin!(follow);
            if let Some((events, desktop)) = input {
                let action = tokio::select! {
                    biased;
                    _ = &mut follow => return,
                    action = server.intervention(desktop.as_ref(), events) => action,
                };
                let control = server.control();
                let yielded = if action == PhysicalInputAction::Stop {
                    control.stop().await
                } else {
                    control.pause().await
                };
                if let Err(error) = yielded {
                    tracing::error!(%error, ?action, "The session did not yield; cancelling the job itself");
                    let server = server.clone();
                    // Cancelling waits for `follow` to see the end of the job.
                    tokio::spawn(async move {
                        if let Err(error) = server.cancel_active(Some(id)).await {
                            tracing::error!(?error, "Failed to cancel active uplink");
                        }
                    });
                }
            }
            follow.await;
        });
        self.refresh_panel().await;
        Ok(IpcResponse::Prompted(receipt))
    }

    /// Waits until the user steps in, and tells how. A listener that fails is
    /// replaced for as long as this runs: without one, the emergency stop would
    /// not reach the job.
    async fn intervention(
        &self,
        desktop: &dyn DesktopBackend,
        mut events: BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) -> PhysicalInputAction {
        let mut tracker = {
            let in_force = self.in_force();
            let hotkeys = &in_force.ui.hotkeys;
            PhysicalInputTracker::with_estop_config(
                Some(hotkeys.estop.trim()).filter(|chord| !chord.is_empty()),
                if hotkeys.double_escape_estop {
                    DEFAULT_DOUBLE_ESCAPE_WINDOW
                } else {
                    std::time::Duration::ZERO
                },
            )
        };
        let mut supervisor = MonitorSupervisor::default();
        let mut listening = true;
        loop {
            let wakeup = supervisor.wakeup();
            let input = tokio::select! {
                biased;
                () = tokio::time::sleep_until(wakeup.unwrap_or_else(Instant::now)), if wakeup.is_some() => {
                    if supervisor.due() {
                        events = desktop.events();
                        supervisor.resubscribed();
                        listening = true;
                    }
                    continue;
                }
                input = events.next(), if listening => input,
            };
            let policy = self.control().coexistence_policy().await.unwrap_or_default();
            match input {
                Some(Ok(event)) => {
                    supervisor.delivered();
                    let action =
                        tracker.evaluate(&policy, &event, SessionState::Running, true, false, false);
                    if matches!(action, PhysicalInputAction::Pause | PhysicalInputAction::Stop) {
                        return action;
                    }
                }
                failure => {
                    listening = false;
                    supervisor.failed(desktop, failure.as_ref().and_then(|input| input.as_ref().err()));
                    tracker.reset_after_gap();
                    if should_pause_on_monitor_failure(&policy) {
                        return PhysicalInputAction::Pause;
                    }
                }
            }
        }
    }

    pub(super) async fn cancel_active(&self, id: Option<JobRef>) -> Result<(), Failure> {
        self.cancel_active_with_reason(id, OperatorCancelReason::CallerCancelled)
            .await
    }

    pub(super) async fn cancel_active_uplink(&self, id: JobRef) -> Result<(), Failure> {
        let mut current = self.0.job.lock().await;
        let Some(j) = current.as_mut().filter(|j| j.id == id) else {
            return Err(Failure::Invalid("unknown_job"));
        };
        if j.as_uplink().is_none() {
            return Err(Failure::Invalid("unknown_job"));
        }
        drop(current);
        self.cancel_active_with_reason(Some(id), OperatorCancelReason::CallerCancelled)
            .await
    }

    pub(super) async fn cancel_active_with_reason(
        &self,
        id: Option<JobRef>,
        reason: OperatorCancelReason,
    ) -> Result<(), Failure> {
        // Cancel Uplink if matched.
        let mut current = self.0.job.lock().await;
        let mut matched_uplink = false;
        if let Some(j) = current.as_mut()
            && id.is_none_or(|id| id == j.id)
        {
            matched_uplink = true;
            let JobKind::Uplink(u) = &mut j.kind;
            if !j.cancelling {
                match u.adapter.cancel_job(j.id).await {
                    // A terminal event may already be waiting in the event queue.
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => j.cancelling = true,
                }
            }
            self.dismiss_uplink(u).await;
            u.pending = None;
            let finished = j.finished.clone();
            drop(current);
            finished.cancelled().await;
        } else {
            drop(current);
        }

        if let Some(target_id) = id {
            if matched_uplink {
                return Ok(());
            }
            // Fall through to cancel a specific active Operator job by ID.
            let finished = {
                let mut ops = self.0.operators.lock().await;
                if let Some(op) = ops.active.get_mut(&target_id) {
                    if !op.cancelling {
                        {
                            let mut guard =
                                op.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.is_none() {
                                *guard = Some(reason);
                            }
                        }
                        op.cancelling = true;
                        self.set_operator_cancelling(op.id);
                        op.cancel.cancel();
                    }
                    Some(op.finished.clone())
                } else {
                    None
                }
            };
            if let Some(fin) = finished {
                fin.cancelled().await;
                return Ok(());
            }
            return Err(Failure::Invalid("unknown_job"));
        }

        Ok(())
    }

    /// Cancel Uplink plus ONLY active Operator tasks that touch `OperatorResourceKey::Local`.
    /// Parallel phone/remote tasks continue undisturbed.
    pub(super) async fn cancel_local_with_reason(
        &self,
        reason: OperatorCancelReason,
    ) -> Result<(), Failure> {
        self.cancel_active_with_reason(None, reason).await?;
        self.cancel_resource_with_reason(&OperatorResourceKey::Local, reason)
            .await
    }

    /// Cancel ONLY active Operator tasks that hold or observe a specific physical resource key
    /// (e.g. local takeover -> `Local`; remote takeover -> `Remote(id)`).
    pub(super) async fn cancel_resource_with_reason(
        &self,
        resource: &OperatorResourceKey,
        reason: OperatorCancelReason,
    ) -> Result<(), Failure> {
        let mut to_wait = Vec::new();
        {
            let mut ops = self.0.operators.lock().await;
            for op in ops.active.values_mut() {
                if !op.touches_resource(resource) {
                    continue;
                }
                if !op.cancelling {
                    {
                        let mut guard =
                            op.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(reason);
                        }
                    }
                    op.cancelling = true;
                    self.set_operator_cancelling(op.id);
                    op.cancel.cancel();
                }
                to_wait.push(op.finished.clone());
            }
        }
        for fin in to_wait {
            fin.cancelled().await;
        }
        Ok(())
    }

    /// Cancel Uplink and ALL active Operator tasks across every device (global emergency stop / shutdown).
    pub(super) async fn cancel_all_with_reason(
        &self,
        reason: OperatorCancelReason,
    ) -> Result<(), Failure> {
        self.cancel_active_with_reason(None, reason).await?;
        let mut to_wait = Vec::new();
        {
            let mut ops = self.0.operators.lock().await;
            for op in ops.active.values_mut() {
                if !op.cancelling {
                    {
                        let mut guard =
                            op.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(reason);
                        }
                    }
                    op.cancelling = true;
                    self.set_operator_cancelling(op.id);
                    op.cancel.cancel();
                }
                to_wait.push(op.finished.clone());
            }
        }
        for fin in to_wait {
            fin.cancelled().await;
        }
        Ok(())
    }

    /// Non-blocking domain revocation handler invoked when the shared
    /// [`cua_contract::DomainArbiter`] signals human takeover or emergency stop.
    ///
    /// Cancels all matching active Operator jobs, active Uplink jobs on Local,
    /// and matching Core IPC leases immediately without waiting for slow model exit.
    pub(super) async fn cancel_revoked_domains_nonblocking(
        &self,
        event: cua_contract::DomainRevocationEvent,
    ) {
        let reason = if event.emergency_stop {
            OperatorCancelReason::EmergencyStop
        } else {
            OperatorCancelReason::HumanTakeover
        };
        let affects_local = event.emergency_stop
            || event
                .domains
                .contains(&cua_contract::PhysicalDomainKey::Local);

        // 1. Revoke matching Core IPC domain guards immediately.
        {
            let mut core_guards = self
                .0
                .core_lease_domains
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            core_guards.retain(|_, guard| !guard.touches_domains(&event.domains, event.emergency_stop));
        }

        // 2. Cancel active Uplink job non-blockingly when Local/EmergencyStop is revoked.
        if affects_local {
            let mut current = self.0.job.lock().await;
            if let Some(j) = current.as_mut() {
                let JobKind::Uplink(u) = &mut j.kind;
                if !j.cancelling {
                    let adapter = Arc::clone(&u.adapter);
                    let job_id = j.id;
                    j.cancelling = true;
                    tokio::spawn(async move {
                        let _ = adapter.cancel_job(job_id).await;
                    });
                }
                self.dismiss_uplink(u).await;
                u.pending = None;
            }
        }

        // 3. Cancel all matching active Operator jobs non-blockingly.
        let mut ops = self.0.operators.lock().await;
        for op in ops.active.values_mut() {
            let matches = event.emergency_stop
                || op.resources.iter().any(|r| {
                    event.domains.contains(&r.key.to_physical_domain_key())
                });
            if !matches || op.cancelling {
                continue;
            }
            {
                let mut guard = op.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(reason);
                }
            }
            op.cancelling = true;
            self.set_operator_cancelling(op.id);
            op.cancel.cancel();
        }
    }

    pub(super) fn set_operator_cancelling(&self, id: JobRef) {
        let mut history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = history.iter_mut().find(|j| j.id == id && j.is_operator)
            && !entry.finished
        {
            entry.state = TaskState::Cancelling;
        }
        drop(history);
        if let Ok(store) = self.operator_store() {
            let _ = store.mark_turn_cancelling(id.0);
        }
        self.notify_operator_update();
    }

    pub(crate) fn operator_status_view(
        &self,
        task_id: JobRef,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<TaskView, (String, String)> {
        if let Some(0) = limit {
            return Err((
                "invalid_request".into(),
                "limit must be a positive integer".into(),
            ));
        }
        let in_mem = {
            let history = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            history
                .iter()
                .find(|j| j.id == task_id && j.is_operator)
                .map(|job| {
                    if after_seq > job.last_seq {
                        return Err((
                            "invalid_cursor".into(),
                            format!(
                                "after_seq {after_seq} exceeds last_seq {}",
                                job.last_seq
                            ),
                        ));
                    }
                    let earliest_kept = job.entries.front().map(|e| e.seq);
                    let gap = match earliest_kept {
                        Some(first) => first > after_seq.saturating_add(1),
                        None => job.last_seq > after_seq,
                    };
                    let events: Vec<TaskEvent> = job
                        .entries
                        .iter()
                        .filter(|entry| entry.seq > after_seq)
                        .take(limit.unwrap_or(PROGRESS_CAPACITY))
                        .map(|entry| TaskEvent {
                            seq: entry.seq,
                            timestamp_ms: entry.timestamp_ms,
                            message: entry.message.clone(),
                        })
                        .collect();
                    let next_cursor = events.last().map_or(after_seq, |entry| entry.seq);
                    Ok(TaskView {
                        task_id: job.id.0,
                        state: job.state,
                        rev: job.rev,
                        events,
                        next_cursor,
                        last_seq: job.last_seq,
                        gap,
                        receipt: if job.state == TaskState::Finished {
                            job.receipt.clone()
                        } else {
                            None
                        },
                        binding: job.binding.clone(),
                        resources: job.resources.clone(),
                    })
                })
        };
        if let Some(res) = in_mem {
            return res;
        }
        // Fallback to durable SQLite index when evicted from the 8-item memory ring
        // or queried after a daemon restart (blueprint §四 / §六).
        if let Ok(store) = self.operator_store() {
            match store.load_task_view(task_id.0, after_seq, limit) {
                Ok(Some(view)) => return Ok(view),
                Ok(None) => {}
                Err(err) => return Err((err.code.into(), err.message)),
            }
        }
        Err((
            "unknown_task".into(),
            format!("operator task {} not found", task_id.0),
        ))
    }

    pub(super) async fn operator_start(
        &self,
        task_id: JobRef,
        contract: OperatorTaskContract,
    ) -> Response {
        let session_id = Uuid::new_v4();
        match self
            .launch_operator_turn(
                session_id,
                task_id,
                None,
                contract,
                None,
                None,
                false,
                true,
            )
            .await
        {
            Ok(view) => Ok(IpcResponse::OperatorTask(view)),
            Err(LaunchTurnError::Failure(f)) => Err(f),
            Err(LaunchTurnError::Ipc { code, message }) => Ok(IpcResponse::Error { code, message }),
        }
    }

    pub(super) fn operator_current_rev(&self, task_id: JobRef) -> u64 {
        let history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        history
            .iter()
            .find(|e| e.id == task_id && e.is_operator)
            .map_or(0, |e| e.rev)
    }

    pub(super) async fn operator_control(&self, control: OperatorControl) -> Response {
        if let Err(err) = control.validate() {
            return Ok(IpcResponse::Error {
                code: err.code.into(),
                message: err.detail,
            });
        }
        match control {
            OperatorControl::Discover {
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
                    Ok(resp) => Ok(IpcResponse::OperatorDiscover(resp)),
                    Err(err) => Ok(IpcResponse::Error {
                        code: err.code.into(),
                        message: err.message,
                    }),
                }
            }
            OperatorControl::Status {
                task_id,
                after_seq,
                limit,
            } => match self.operator_status_view(JobRef(task_id), after_seq.unwrap_or(0), limit) {
                Ok(view) => Ok(IpcResponse::OperatorTask(view)),
                Err((code, message)) => Ok(IpcResponse::Error { code, message }),
            },
            OperatorControl::Steer {
                task_id,
                text,
                submission_id,
            } => self.operator_steer(JobRef(task_id), text, submission_id).await,
            OperatorControl::Cancel { task_id } => self.operator_cancel(JobRef(task_id)).await,
        }
    }

    async fn operator_steer(
        &self,
        task_id: JobRef,
        text: String,
        submission_id: Option<Uuid>,
    ) -> Response {
        let submission_id = submission_id.unwrap_or_else(Uuid::new_v4);
        let (sink, rev) = {
            let mut ops = self.0.operators.lock().await;
            let Some(op) = ops.active.get_mut(&task_id) else {
                // Distinguish finished vs unknown.
                drop(ops);
                let history = self
                    .0
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if history
                    .iter()
                    .any(|e| e.id == task_id && e.is_operator && e.finished)
                {
                    return Ok(IpcResponse::Error {
                        code: "task_finished".into(),
                        message: format!(
                            "operator task {} has already finished; start a new contract with resume_from",
                            task_id.0
                        ),
                    });
                }
                return Ok(IpcResponse::Error {
                    code: "unknown_task".into(),
                    message: format!("operator task {} not found", task_id.0),
                });
            };
            if op.cancelling {
                return Ok(IpcResponse::Error {
                    code: "task_cancelling".into(),
                    message: format!("operator task {} is cancelling", task_id.0),
                });
            }
            if let Some((prev_text, prev_rev, prev_delivery)) = op.submissions.get(&submission_id) {
                if *prev_text == text {
                    return Ok(IpcResponse::OperatorSteered(SteerAck {
                        task_id: task_id.0,
                        submission_id,
                        rev: *prev_rev,
                        delivery: *prev_delivery,
                    }));
                }
                return Ok(IpcResponse::Error {
                    code: "id_conflict".into(),
                    message: format!(
                        "submission_id {submission_id} was already used with different text"
                    ),
                });
            }
            // Reserve a unique monotonic rev inside the lock so concurrent steers never collide.
            let next_rev = op.next_reserved_rev.max(op.rev).saturating_add(1);
            op.next_reserved_rev = next_rev;
            (Arc::clone(&op.steer_sink), next_rev)
        };

        let cmd = OperatorSteerCommand {
            submission_id,
            rev,
            text: text.clone(),
        };
        let delivery = match tokio::time::timeout(ipc::IPC_CLIENT_TIMEOUT, sink.steer(cmd)).await {
            Ok(Ok(delivery)) => delivery,
            Ok(Err(err)) => {
                self.record_progress(task_id, format!("steer:{submission_id}:undelivered"));
                return Ok(IpcResponse::Error {
                    code: err.code.into(),
                    message: err.message,
                });
            }
            Err(_) => {
                self.record_progress(task_id, format!("steer:{submission_id}:undelivered"));
                return Ok(IpcResponse::Error {
                    code: "steer_timeout".into(),
                    message: format!(
                        "Steering timed out for task {} (submission {submission_id}). Check task status before retrying.",
                        task_id.0
                    ),
                });
            }
        };

        // Commit `rev` and idempotency record ONLY after confirmed delivery while task is still active.
        let committed_rev = {
            let mut ops = self.0.operators.lock().await;
            let Some(op) = ops.active.get_mut(&task_id) else {
                drop(ops);
                self.record_progress(task_id, format!("steer:{submission_id}:undelivered"));
                return Ok(IpcResponse::Error {
                    code: "task_finished".into(),
                    message: format!(
                        "operator task {} finished before steer could be committed",
                        task_id.0
                    ),
                });
            };
            let committed = op.rev.max(rev);
            op.rev = committed;
            op.submissions
                .insert(submission_id, (text, committed, delivery));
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
        let state_str = match delivery {
            SteerDelivery::Queued => "queued",
            SteerDelivery::Forwarded => "forwarded",
        };
        self.record_progress(task_id, format!("steer:{submission_id}:{state_str}"));
        Ok(IpcResponse::OperatorSteered(SteerAck {
            task_id: task_id.0,
            submission_id,
            rev: committed_rev,
            delivery,
        }))
    }

    async fn operator_cancel(&self, task_id: JobRef) -> Response {
        if let Ok(store) = self.operator_store()
            && let Ok(Some(_)) = store.cancel_queued_turn(task_id.0)
        {
            self.notify_operator_update();
            return match self.operator_status_view(task_id, 0, None) {
                Ok(view) => Ok(IpcResponse::OperatorTask(view)),
                Err((code, message)) => Ok(IpcResponse::Error { code, message }),
            };
        }
        let cancelled_session_id = {
            let mut ops = self.0.operators.lock().await;
            if let Some(op) = ops.active.get_mut(&task_id) {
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
                    self.set_operator_cancelling(task_id);
                    op.cancel.cancel();
                }
                Some(sid)
            } else {
                None
            }
        };
        if let Some(sid) = cancelled_session_id
            && let Ok(store) = self.operator_store()
        {
            let _ = store.freeze_queued_turns(sid);
        }
        // Return current TaskView (Cancelling if still winding down, or original Finished receipt).
        match self.operator_status_view(task_id, 0, None) {
            Ok(view) => Ok(IpcResponse::OperatorTask(view)),
            Err((code, message)) => Ok(IpcResponse::Error { code, message }),
        }
    }

    async fn follow(&self, id: JobRef, adapter: Arc<dyn UplinkAdaptor>) {
        let mut settings = self.settings();
        let outcome = loop {
            let event = tokio::select! {
                biased;
                event = adapter.next_event() => event,
                Ok(()) = settings.changed() => {
                    self.release_permission().await;
                    continue;
                }
            };
            match event {
                Ok(Some(UplinkEvent::Progress { job_ref, message })) if job_ref == id => {
                    self.record_progress(id, message);
                }
                Ok(Some(UplinkEvent::Permission(request))) if request.job_ref == id => {
                    self.permission_requested(request).await;
                }
                Ok(Some(UplinkEvent::Finished { job_ref, outcome })) if job_ref == id => {
                    break outcome;
                }
                Ok(Some(_)) => continue,
                _ => break CommandOutcome::Failed,
            }
        };
        let mut current = self.0.job.lock().await;
        if current.as_ref().is_some_and(|j| j.id == id)
            && let Some(mut job) = current.take()
        {
            if let Some(entry) = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .back_mut()
                .filter(|e| e.id == id)
            {
                entry.finished = true;
                entry.state = TaskState::Finished;
            }
            let JobKind::Uplink(ref mut u) = job.kind;
            self.dismiss_uplink(u).await;
            self.0.overlay.set_companion_outcome(outcome);
            let finished = job.finished.clone();
            drop(job);
            finished.cancel();
        }
        drop(current);
        self.refresh_panel().await;
    }

    fn scene(revision: u64, pill: PillState) -> Scene {
        Scene {
            revision,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            shapes: vec![],
            pill,
        }
    }

    fn asks_before_each_step(&self) -> bool {
        self.0.settings.borrow().mode == ExecutionMode::StepConfirm
    }

    /// The agent asks before one of its steps. Only the step-by-step mode passes
    /// the question on. Otherwise it is answered at once, whatever the HUD or the
    /// session are doing.
    async fn permission_requested(&self, request: AgentPermissionRequest) {
        let mut current = self.0.job.lock().await;
        let Some(job) = current
            .as_mut()
            .filter(|job| job.id == request.job_ref && !job.cancelling)
        else {
            return;
        };
        let Some(uplink) = job.as_uplink_mut() else {
            return;
        };
        if !self.asks_before_each_step() {
            let (adapter, agent) = (uplink.adapter.clone(), uplink.name.clone());
            drop(current);
            return self.allow(adapter.as_ref(), &agent, request).await;
        }
        let answerable = request.allow_once.is_some() || request.reject_once.is_some();
        if uplink.pending.is_some() || !answerable {
            let adapter = uplink.adapter.clone();
            let why = if answerable {
                "同时只能确认一步"
            } else {
                "它没有说清要确认什么"
            };
            drop(current);
            return self.refuse(adapter.as_ref(), request, why).await;
        }
        uplink.pending = Some(request);
        drop(current);
        if let Err(e) = self.show_permission().await
            && !matches!(e, Failure::Invalid("review_active"))
        {
            tracing::warn!(?e, "Uplink permission unavailable");
        }
        self.refresh_panel().await;
    }

    /// Once the user leaves the step-by-step mode, an open question no longer
    /// waits for them.
    async fn release_permission(&self) {
        if self.asks_before_each_step() {
            return;
        }
        let mut current = self.0.job.lock().await;
        let Some(job) = current.as_mut().filter(|job| !job.cancelling) else {
            return;
        };
        let Some(uplink) = job.as_uplink_mut() else {
            return;
        };
        let Some(request) = uplink.pending.take() else {
            return;
        };
        self.dismiss_uplink(uplink).await;
        let (adapter, agent) = (uplink.adapter.clone(), uplink.name.clone());
        drop(current);
        self.allow(adapter.as_ref(), &agent, request).await;
        self.refresh_panel().await;
    }

    /// Lets an agent's step happen without asking. The log line is how the user
    /// can see later what went through; the default log keeps only warnings.
    async fn allow(&self, adapter: &dyn UplinkAdaptor, agent: &str, request: AgentPermissionRequest) {
        let Some(option_id) = request.allow.clone() else {
            let why = "它不能由助手代为允许；需要时切换到「逐步确认」再试";
            return self.refuse(adapter, request, why).await;
        };
        let step = cua_contract::sanitize_preserving_whitespace(&request.title, true);
        tracing::warn!(agent, step, option = option_id, "Allowed a step of an agent without asking");
        settle(adapter, &request, AgentPermissionDecision::Allow { option_id }).await;
    }

    /// Leaves an agent's step undone, and says so in its job.
    async fn refuse(&self, adapter: &dyn UplinkAdaptor, request: AgentPermissionRequest, why: &str) {
        let step = match request.title.trim() {
            "" => "未说明的步骤",
            title => title,
        };
        let message = cua_contract::sanitize_preserving_whitespace(&format!("未执行「{step}」：{why}"), true);
        self.record_progress(request.job_ref, message);
        settle(adapter, &request, AgentPermissionDecision::Cancelled).await;
    }

    pub(super) async fn show_permission(&self) -> Response {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = self.0.job.lock().await;
        let job = current.as_mut().ok_or(Failure::Invalid("unknown_job"))?;
        let uplink = job.as_uplink_mut().ok_or(Failure::Invalid("no_permission"))?;
        let request = uplink
            .pending
            .clone()
            .ok_or(Failure::Invalid("no_permission"))?;
        if uplink.card.is_some() && self.0.overlay.active_trusted() == uplink.card {
            return Ok(IpcResponse::Accepted);
        }
        let status = self.control().status().await?;
        if status.state == SessionState::Reviewing {
            return Err(Failure::Invalid("review_active"));
        }
        let overlay = &self.0.overlay;
        let card = TrustedPresentation::AgentPermission {
            presentation_id: NEXT.fetch_add(1, Ordering::Relaxed),
            uplink_name: uplink.name.clone(),
            request: request.clone(),
        };
        let context = HudContext {
            generation_id: status.generation_id,
            ..Default::default()
        };
        if !overlay.supports_confirmation()
            || !matches!(status.state, SessionState::Ready | SessionState::Listening)
            || overlay
                .present_trusted(
                    Self::scene(status.scene_revision, PillState::Running),
                    context,
                    card.clone(),
                )
                .await
                .inspect_err(|e| tracing::warn!(%e, "Could not present uplink permission"))
                .is_err()
        {
            uplink.pending = None;
            let adapter = uplink.adapter.clone();
            drop(current);
            self.refuse(adapter.as_ref(), request, "现在无法显示确认卡片").await;
            return Err(Failure::Invalid("permission_unavailable"));
        }
        uplink.card = Some(card);
        Ok(IpcResponse::Accepted)
    }

    pub(super) async fn permission_event(&self, event: OverlayEvent) {
        if !matches!(event, OverlayEvent::AgentPermissionDecided { .. }) {
            return;
        }
        let mut current = self.0.job.lock().await;
        let Some(job) = current.as_mut() else { return };
        let job_id = job.id;
        let Some(uplink) = job.as_uplink_mut() else { return };
        let Some(card) = &uplink.card else { return };
        if self.0.overlay.active_trusted().as_ref() != Some(card) {
            return;
        }
        let Some(decision) = card.agent_decision(&event) else {
            return;
        };
        let Some(request) = &uplink.pending else { return };
        if !matches!(self.control().status().await, Ok(s) if matches!(s.state, SessionState::Ready | SessionState::Listening))
        {
            return;
        }
        match uplink
            .adapter
            .decide_permission(job_id, request.request_id.clone(), decision.clone())
            .await
        {
            Ok(()) => {
                self.dismiss_uplink(uplink).await;
                uplink.pending = None;
            }
            Err(e) => tracing::warn!(%e, "Failed to settle uplink permission"),
        }
        drop(current);
        self.refresh_panel().await;
    }

    async fn dismiss_uplink(&self, uplink: &mut UplinkJob) {
        if let Some(card) = uplink.card.take()
            && let Err(e) = self.0.overlay.clear_trusted(card.presentation_id()).await
        {
            tracing::warn!(%e, "Failed to clear uplink permission");
        }
    }
}

async fn settle(adapter: &dyn UplinkAdaptor, request: &AgentPermissionRequest, decision: AgentPermissionDecision) {
    if let Err(e) = adapter
        .decide_permission(request.job_ref, request.request_id.clone(), decision)
        .await
    {
        tracing::warn!(%e, "Failed to settle uplink permission");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{
            Capabilities, CaptureRequest, FakeDesktop, InputKind, InputSource, Observation, Primitive,
            Receipt,
        },
        overlay::{FakeOverlay, NoopOverlay},
    };
    use futures::{FutureExt, future::BoxFuture, stream};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// Its listener breaks once; the next one hears the user press `chord`.
    struct BrokenOnce {
        inner: FakeDesktop,
        chord: &'static [&'static str],
        opened: AtomicU64,
    }

    impl DesktopBackend for BrokenOnce {
        fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            DesktopBackend::observe(&self.inner, request)
        }
        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            DesktopBackend::apply(&self.inner, id, primitive, token)
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            if self.opened.fetch_add(1, Ordering::SeqCst) == 0 {
                return stream::once(async { Err(DesktopError::Backend("hook lost".into())) }).boxed();
            }
            let pressed = self.chord.iter().map(|key| {
                Ok(InputEvent {
                    source: InputSource::Physical,
                    at: Instant::now(),
                    server_time_ms: None,
                    kind: InputKind::Key {
                        key: (*key).into(),
                        pressed: true,
                    },
                })
            });
            stream::iter(pressed.collect::<Vec<_>>())
                .chain(stream::pending())
                .boxed()
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            DesktopBackend::release_all_inputs(&self.inner)
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                physical_input_monitoring: true,
                ..DesktopBackend::capabilities(&self.inner)
            }
        }
    }

    /// Works until it is cancelled, and asks what it is told to ask.
    struct Endless {
        job: JobRef,
        cancelled: CancellationToken,
        asks: Mutex<mpsc::UnboundedReceiver<AgentPermissionRequest>>,
        ask: mpsc::UnboundedSender<AgentPermissionRequest>,
        answers: mpsc::UnboundedSender<(String, AgentPermissionDecision)>,
        answered: Mutex<mpsc::UnboundedReceiver<(String, AgentPermissionDecision)>>,
    }

    impl Default for Endless {
        fn default() -> Self {
            let (ask, asks) = mpsc::unbounded_channel();
            let (answers, answered) = mpsc::unbounded_channel();
            Self {
                job: JobRef(uuid::Uuid::new_v4()),
                cancelled: CancellationToken::new(),
                asks: Mutex::new(asks),
                ask,
                answers,
                answered: Mutex::new(answered),
            }
        }
    }

    impl Endless {
        /// Asks about `step`, offering `once` and `always` to allow it.
        fn ask(&self, step: &str, once: Option<&str>, always: Option<&str>) {
            let request = AgentPermissionRequest {
                job_ref: self.job,
                request_id: step.into(),
                title: step.into(),
                allow: once.or(always).map(String::from),
                allow_once: once.map(String::from),
                reject_once: Some("no".into()),
            };
            self.ask.send(request).unwrap();
        }

        async fn answer(&self) -> (String, AgentPermissionDecision) {
            tokio::time::timeout(Duration::from_secs(3), async {
                self.answered.lock().await.recv().await.unwrap()
            })
            .await
            .expect("an answer")
        }
    }

    impl UplinkAdaptor for Endless {
        fn capabilities(&self) -> UplinkCapabilities {
            UplinkCapabilities::default()
        }
        fn prompt(&self, _text: String) -> BoxFuture<'_, io::Result<PromptReceipt>> {
            async { Ok(PromptReceipt { job_ref: self.job }) }.boxed()
        }
        fn next_event(&self) -> BoxFuture<'_, io::Result<Option<UplinkEvent>>> {
            async {
                let mut asks = self.asks.lock().await;
                Ok(Some(tokio::select! {
                    Some(request) = asks.recv() => UplinkEvent::Permission(request),
                    () = self.cancelled.cancelled() => UplinkEvent::Finished {
                        job_ref: self.job,
                        outcome: CommandOutcome::Cancelled,
                    },
                }))
            }
            .boxed()
        }
        fn steer(&self, _job: JobRef, _text: String) -> BoxFuture<'_, io::Result<SteerDelivery>> {
            async { Ok(SteerDelivery::Queued) }.boxed()
        }
        fn cancel_job(&self, _job: JobRef) -> BoxFuture<'_, io::Result<()>> {
            self.cancelled.cancel();
            async { Ok(()) }.boxed()
        }
        fn decide_permission(
            &self,
            _job: JobRef,
            request: String,
            decision: AgentPermissionDecision,
        ) -> BoxFuture<'_, io::Result<()>> {
            self.answers.send((request, decision)).unwrap();
            async { Ok(()) }.boxed()
        }
    }

    /// A daemon in which `agent` has just started a job.
    async fn working(
        app: &AppConfig,
        overlay: Arc<dyn Overlay>,
        desktop: Option<Arc<dyn DesktopBackend>>,
        agent: Arc<Endless>,
    ) -> (tempfile::TempDir, DaemonServer, tokio::task::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        // The session's own listener hears nothing: only the job's can react.
        let control = crate::control::start_control(
            crate::control::ControlConfig::from(app),
            Arc::new(FakeDesktop::new()),
            overlay.clone(),
            None,
            crate::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let mut server = DaemonServer::new_with_options(
            control,
            overlay,
            dir.path().join("config.toml"),
            app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            desktop,
        )
        .unwrap();
        Arc::get_mut(&mut server.0)
            .unwrap()
            .routes
            .insert("agent".into(), (UplinkKind::LocalStream, agent));
        let background = server.run_background();
        server.start_job("agent".into(), "go".into()).await.unwrap();
        (dir, server, background)
    }

    /// Whether a job ends when `chord` is pressed after the listener broke.
    async fn ends_on(chord: &'static [&'static str]) -> bool {
        let mut app = AppConfig::default();
        app.control.coexistence.auto_yield = false;
        app.ui.hotkeys.estop = "Ctrl+Alt+Q".into();
        let desktop = Arc::new(BrokenOnce {
            inner: FakeDesktop::new(),
            chord,
            opened: AtomicU64::new(0),
        });
        let agent = Arc::new(Endless::default());
        let overlay = Arc::new(NoopOverlay::new());
        let (_dir, server, background) =
            working(&app, overlay, Some(desktop.clone()), agent.clone()).await;

        let ended = tokio::time::timeout(Duration::from_secs(3), agent.cancelled.cancelled())
            .await
            .is_ok();
        assert_eq!(desktop.opened.load(Ordering::SeqCst), 2, "one replacement is enough");
        server.cancellation_token().cancel();
        background.await.unwrap();
        ended
    }

    #[tokio::test]
    async fn the_emergency_stop_reaches_a_job_whose_listener_broke() {
        assert!(ends_on(&["Ctrl", "Alt", "Q"]).await);
    }

    #[tokio::test]
    async fn only_the_configured_emergency_stop_ends_a_job() {
        assert!(!ends_on(&["Alt", "T"]).await);
    }
    fn allow(option: &str) -> AgentPermissionDecision {
        AgentPermissionDecision::Allow {
            option_id: option.into(),
        }
    }

    #[tokio::test]
    async fn an_agent_is_allowed_every_step_without_anyone_being_asked() {
        let agent = Arc::new(Endless::default());
        // Nothing here could show a card.
        let overlay = Arc::new(NoopOverlay::new());
        let (_dir, server, background) =
            working(&AppConfig::default(), overlay, None, agent.clone()).await;
        agent.ask("", Some("once"), Some("all"));
        agent.ask("Build", None, Some("all"));
        agent.ask("Test", None, None);
        assert_eq!(agent.answer().await, ("".into(), allow("once")));
        assert_eq!(agent.answer().await, ("Build".into(), allow("all")));
        assert_eq!(agent.answer().await, ("Test".into(), AgentPermissionDecision::Cancelled));
        assert!(!server.0.job.lock().await.as_ref().unwrap().has_pending_permission());
        let told = server.latest_progress().unwrap();
        assert!(told.contains("Test") && told.contains("逐步确认"), "{told}");
        server.cancel_active(None).await.unwrap();
        server.cancellation_token().cancel();
        background.await.unwrap();
    }

    #[tokio::test]
    async fn step_by_step_asks_until_the_user_leaves_that_mode() {
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::StepConfirm;
        let agent = Arc::new(Endless::default());
        let overlay = Arc::new(FakeOverlay::new());
        let (_dir, server, background) = working(&app, overlay.clone(), None, agent.clone()).await;
        let card = || async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(card) = overlay.active_trusted() {
                        return card.presentation_id();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("a card")
        };
        agent.ask("Build", Some("once"), None);
        let presentation_id = card().await;
        // One card at a time, as before.
        agent.ask("Test", Some("once"), None);
        assert_eq!(agent.answer().await, ("Test".into(), AgentPermissionDecision::Cancelled));
        assert!(server.latest_progress().unwrap().contains("Test"));
        let decision = AgentPermissionDecision::AllowOnce {
            option_id: "once".into(),
        };
        overlay.emit(OverlayEvent::AgentPermissionDecided {
            presentation_id,
            decision: decision.clone(),
        });
        assert_eq!(agent.answer().await, ("Build".into(), decision));

        while overlay.active_trusted().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        agent.ask("Deploy", Some("once"), None);
        card().await;
        server.panel_action(crate::overlay::PanelAction::SetMode(ExecutionMode::Standard)).await;
        assert_eq!(agent.answer().await, ("Deploy".into(), allow("once")));
        assert!(overlay.active_trusted().is_none());
        server.cancel_active(None).await.unwrap();
        server.cancellation_token().cancel();
        background.await.unwrap();
    }

    struct TestSteerSink {
        received: std::sync::Mutex<Vec<OperatorSteerCommand>>,
    }

    impl TestSteerSink {
        fn new() -> Self {
            Self {
                received: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl OperatorSteerSink for TestSteerSink {
        fn steer(
            &self,
            cmd: OperatorSteerCommand,
        ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
            self.received.lock().unwrap().push(cmd);
            Box::pin(async { Ok(SteerDelivery::Queued) })
        }
    }

    type RunnerHandler = Arc<
        dyn Fn(OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> + Send + Sync,
    >;

    struct FnOperatorRunner(RunnerHandler);

    impl OperatorRunner for FnOperatorRunner {
        fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
            (self.0)(ctx)
        }
    }

    fn completed_receipt(task_id: Uuid, rev: u64, summary: &str) -> OperatorReceipt {
        OperatorReceipt {
            schema_version: OPERATOR_SCHEMA_VERSION,
            task_id,
            session_id: Some("sess-1".into()),
            engine: OperatorEngine::Byok,
            targets: vec![TargetBinding {
                tile: None,
                target: "local:desktop".into(),
            }],
            rev,
            status: OperatorStatus::Completed,
            completed: true,
            verified: true,
            summary: summary.into(),
            verification_evidence: vec![VerificationEvidence {
                criterion_id: "c1".into(),
                target: "local:desktop".into(),
                kind: VerificationKind::WindowTitleEq,
                result: VerificationResult::Matched,
                observed: "Report".into(),
                observation_id: Some("10".into()),
                at_ms: 1_700_000_000_000,
                artifact_id: None,
            }],
            blocker: None,
            artifacts: Vec::new(),
            side_finds: Vec::new(),
            actions_planned: 0,
            actions_executed: 0,
            cost_micro_usd: None,
            elapsed_ms: 15,
            warnings: Vec::new(),
            binding: None,
            action_deliveries: Vec::new(),
            has_unknown_delivery: false,
        }
    }

    fn sample_contract(mode: OperatorMode) -> OperatorTaskContract {
        OperatorTaskContract {
            schema_version: 1,
            goal: "Inspect report window".into(),
            mode,
            acceptance_criteria: vec![AcceptanceCriterion {
                id: "c1".into(),
                description: "Title equals Report".into(),
                tile: None,
                when: CriterionWhen::Final,
                check: Some(CriterionCheck::WindowTitleEq {
                    title: "Report".into(),
                }),
                wait_for: None,
            }],
            allowed_side_effects: if mode == OperatorMode::Execute {
                vec!["Click Submit once".into()]
            } else {
                Vec::new()
            },
            forbidden_actions: Vec::new(),
            target: Some(Some("local:desktop".into())),
            surfaces: None,
            engine: OperatorEnginePreference::Byok,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_mode: None,
            tools: None,
            skills: Vec::new(),
            budget: None,
            caller_context: None,
            resume_from: None,
            evidence_mode: EvidenceMode::Metadata,
        }
    }

    async fn operator_test_server(
        runner: Option<Arc<dyn OperatorRunner>>,
    ) -> (tempfile::TempDir, DaemonServer) {
        let dir = tempfile::tempdir().unwrap();
        let app = AppConfig::default();
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let models = crate::models::routing::build_models_for_app(
            &app,
            &crate::config::EnvFileStore::new(dir.path()),
        )
        .unwrap();
        let control = crate::control::start_control(
            crate::control::ControlConfig::from(&app),
            desktop.clone(),
            overlay.clone(),
            None,
            models,
        )
        .await
        .unwrap();
        let mut server = DaemonServer::new_with_options(
            control,
            overlay,
            dir.path().join("deskdive.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("telemetry")).unwrap()),
            None,
            None,
            None,
            Some(desktop),
        )
        .unwrap();
        if let Some(runner) = runner {
            server = server.with_operator(runner);
        }
        (dir, server)
    }

    #[tokio::test]
    async fn operator_single_slot_duplicate_id_wrong_cancel_and_steer_idempotency() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_runner = Arc::clone(&gate);
        let steer_sink = Arc::new(TestSteerSink::new());
        let steer_sink_runner = Arc::clone(&steer_sink);
        let starts = Arc::new(AtomicU64::new(0));
        let starts_runner = Arc::clone(&starts);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            starts_runner.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&gate_runner);
            let sink = Arc::clone(&steer_sink_runner);
            let task_id = ctx.task_id.0;
            let cancel = ctx.cancel.clone();
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: sink,
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    tokio::select! {
                        _ = gate.notified() => completed_receipt(task_id, 1, "done"),
                        _ = cancel.cancelled() => OperatorReceipt {
                            schema_version: 1,
                            task_id,
                            session_id: None,
                            engine: OperatorEngine::Byok,
                            targets: Vec::new(),
                            rev: 0,
                            status: OperatorStatus::Cancelled,
                            completed: false,
                            verified: false,
                            summary: "cancelled".into(),
                            verification_evidence: Vec::new(),
                            blocker: Some(OperatorBlocker {
                                code: "caller_cancelled".into(),
                                detail: "cancelled".into(),
                                next_step: "restart if needed".into(),
                                screenshot_path: None,
                            }),
                            artifacts: Vec::new(),
                            side_finds: Vec::new(),
                            actions_planned: 0,
                            actions_executed: 0,
                            cost_micro_usd: None,
                            elapsed_ms: 1,
                            warnings: Vec::new(),
                            binding: None,
                            action_deliveries: Vec::new(),
                            has_unknown_delivery: false,
                        },
                    }
                }),
            })
        })));

        let (_dir, server) = operator_test_server(Some(runner)).await;
        // Advertises operator_version = Some(1).
        let status = server.status().await.unwrap();
        assert_eq!(status.operator_version, Some(OPERATOR_PROTOCOL_VERSION));

        let task_a = Uuid::new_v4();
        let resp = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(task_a),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(resp, IpcResponse::OperatorTask(v) if v.task_id == task_a && v.state == TaskState::Running));

        // Duplicate ID must not execute a second time.
        let dup = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(task_a),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(dup, IpcResponse::Error { code, .. } if code == "task_exists"));

        // Different task ID contends on the single active slot -> Busy.
        let task_b = Uuid::new_v4();
        let busy = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(task_b),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(busy, IpcResponse::Busy { .. }));
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // Wrong task ID cannot cancel task_a.
        let wrong_cancel = server
            .request(IpcRequest::OperatorControl(OperatorControl::Cancel {
                task_id: task_b,
            }))
            .await;
        assert!(matches!(wrong_cancel, IpcResponse::Error { code, .. } if code == "unknown_task"));

        // Steer idempotency and conflict check.
        let sub_id = Uuid::new_v4();
        let s1 = server
            .request(IpcRequest::OperatorControl(OperatorControl::Steer {
                task_id: task_a,
                text: "narrow to row 2".into(),
                submission_id: Some(sub_id),
            }))
            .await;
        let ack1 = match s1 {
            IpcResponse::OperatorSteered(ack) => ack,
            other => panic!("expected OperatorSteered, got {other:?}"),
        };
        assert_eq!(ack1.rev, 1);
        assert_eq!(ack1.submission_id, sub_id);

        let s1_repeat = server
            .request(IpcRequest::OperatorControl(OperatorControl::Steer {
                task_id: task_a,
                text: "narrow to row 2".into(),
                submission_id: Some(sub_id),
            }))
            .await;
        assert_eq!(s1_repeat, IpcResponse::OperatorSteered(ack1));

        let s1_conflict = server
            .request(IpcRequest::OperatorControl(OperatorControl::Steer {
                task_id: task_a,
                text: "different instruction".into(),
                submission_id: Some(sub_id),
            }))
            .await;
        assert!(matches!(s1_conflict, IpcResponse::Error { code, .. } if code == "id_conflict"));
        assert_eq!(steer_sink.received.lock().unwrap().len(), 1);

        // Finish task_a.
        gate.notify_one();
        let mut updates = server.subscribe_operator_updates();
        loop {
            let view = server.operator_status_view(JobRef(task_a), 0, None).unwrap();
            if view.state == TaskState::Finished {
                assert!(view.receipt.unwrap().verified);
                break;
            }
            updates.changed().await.unwrap();
        }

        // Duplicate ID after finish is still rejected with task_exists.
        let dup_after = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(task_a),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(dup_after, IpcResponse::Error { code, .. } if code == "task_exists"));
    }

    #[tokio::test]
    async fn operator_progress_overflow_gap_cursor_and_receipt_preservation() {
        let runner = Arc::new(FnOperatorRunner(Arc::new(|ctx| {
            let task_id = ctx.task_id.0;
            let progress = ctx.progress;
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    for i in 1..=70 {
                        (progress)(format!("event-{i}"));
                    }
                    completed_receipt(task_id, 0, "done after 70 events")
                }),
            })
        })));
        let (_dir, server) = operator_test_server(Some(runner)).await;
        let tid = Uuid::new_v4();
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(tid),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        let mut updates = server.subscribe_operator_updates();
        loop {
            let view = server.operator_status_view(JobRef(tid), 0, None).unwrap();
            if view.state == TaskState::Finished {
                assert_eq!(view.last_seq, 70);
                assert!(view.gap, "evicted seq 1..=6 must report gap=true from after_seq=0");
                assert_eq!(view.events.len(), PROGRESS_CAPACITY);
                assert_eq!(view.events.first().unwrap().seq, 7);
                assert_eq!(view.next_cursor, 70);
                assert!(view.receipt.is_some(), "receipt must survive progress eviction");
                break;
            }
            updates.changed().await.unwrap();
        }
        // Cursor ahead of last_seq -> invalid_cursor.
        let bad = server.operator_status_view(JobRef(tid), 71, None);
        assert_eq!(bad.unwrap_err().0, "invalid_cursor");
        // Cursor at boundary 6 -> no gap (next expected is 7).
        let exact = server.operator_status_view(JobRef(tid), 6, Some(5)).unwrap();
        assert!(!exact.gap);
        assert_eq!(exact.events.len(), 5);
        assert_eq!(exact.next_cursor, 11);
    }

    #[tokio::test(start_paused = true)]
    async fn operator_timeout_crosses_600s_and_honors_1200s_budget() {
        let runner = Arc::new(FnOperatorRunner(Arc::new(|ctx| {
            let task_id = ctx.task_id.0;
            let cancel = ctx.cancel;
            let reason = ctx.cancel_reason;
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    cancel.cancelled().await;
                    let r = reason.lock().unwrap().unwrap_or(OperatorCancelReason::Timeout);
                    OperatorReceipt {
                        schema_version: 1,
                        task_id,
                        session_id: None,
                        engine: OperatorEngine::Byok,
                        targets: Vec::new(),
                        rev: 0,
                        status: r.status(),
                        completed: false,
                        verified: false,
                        summary: "timed out".into(),
                        verification_evidence: Vec::new(),
                        blocker: Some(OperatorBlocker {
                            code: r.blocker_code().into(),
                            detail: "deadline exceeded".into(),
                            next_step: "split into smaller stages".into(),
                            screenshot_path: None,
                        }),
                        artifacts: Vec::new(),
                        side_finds: Vec::new(),
                        actions_planned: 0,
                        actions_executed: 0,
                        cost_micro_usd: None,
                        elapsed_ms: 1_200_000,
                        warnings: Vec::new(),
                        binding: None,
                        action_deliveries: Vec::new(),
                        has_unknown_delivery: false,
                    }
                }),
            })
        })));
        let (_dir, server) = operator_test_server(Some(runner)).await;
        let tid = Uuid::new_v4();
        let mut contract = sample_contract(OperatorMode::Observe);
        contract.budget = Some(OperatorBudget {
            timeout_ms: Some(1_200_000),
            max_cost_micro_usd: None,
        });
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(tid),
                contract,
            })
            .await;

        // Advance past old 600s cap (650s): task MUST still be running!
        tokio::time::advance(Duration::from_secs(650)).await;
        tokio::task::yield_now().await;
        let mid = server.operator_status_view(JobRef(tid), 0, None).unwrap();
        assert_eq!(mid.state, TaskState::Running);

        // Advance past 1200s budget: task times out cleanly.
        tokio::time::advance(Duration::from_secs(560)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let end = server.operator_status_view(JobRef(tid), 0, None).unwrap();
        assert_eq!(end.state, TaskState::Finished);
        let receipt = end.receipt.unwrap();
        assert_eq!(receipt.status, OperatorStatus::Blocked);
        assert_eq!(receipt.blocker.unwrap().code, "timeout");
    }

    #[tokio::test]
    async fn operator_resume_from_three_stage_chain_and_guards() {
        let seen_resumes = Arc::new(std::sync::Mutex::new(Vec::<Option<OperatorResumeSummary>>::new()));
        let seen_runner = Arc::clone(&seen_resumes);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            seen_runner.lock().unwrap().push(ctx.resume_summary.clone());
            let task_id = ctx.task_id.0;
            let mode = ctx.contract.mode;
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    completed_receipt(task_id, 0, &format!("stage-{mode:?}"))
                }),
            })
        })));
        let (_dir, server) = operator_test_server(Some(runner)).await;

        // Stage 1: observe
        let t1 = Uuid::new_v4();
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(t1),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        loop {
            if server.operator_status_view(JobRef(t1), 0, None).unwrap().state == TaskState::Finished {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Reject target mismatch on resume_from.
        let mut wrong_target = sample_contract(OperatorMode::Execute);
        wrong_target.resume_from = Some(t1);
        wrong_target.target = Some(Some("local:monitor-1".into()));
        let bad_resume = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract: wrong_target,
            })
            .await;
        assert!(matches!(bad_resume, IpcResponse::Error { code, .. } if code == "resume_unavailable"));

        // Stage 2: execute resuming from t1
        let t2 = Uuid::new_v4();
        let mut c2 = sample_contract(OperatorMode::Execute);
        c2.resume_from = Some(t1);
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(t2),
                contract: c2,
            })
            .await;
        loop {
            if server.operator_status_view(JobRef(t2), 0, None).unwrap().state == TaskState::Finished {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Stage 3: read_only resuming from t2
        let t3 = Uuid::new_v4();
        let mut c3 = sample_contract(OperatorMode::ReadOnly);
        c3.resume_from = Some(t2);
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(t3),
                contract: c3,
            })
            .await;
        loop {
            if server.operator_status_view(JobRef(t3), 0, None).unwrap().state == TaskState::Finished {
                break;
            }
            tokio::task::yield_now().await;
        }

        let resumes = seen_resumes.lock().unwrap();
        assert_eq!(resumes.len(), 3);
        assert!(resumes[0].is_none());
        assert_eq!(resumes[1].as_ref().unwrap().task_id, t1);
        assert_eq!(resumes[2].as_ref().unwrap().task_id, t2);
    }

    #[tokio::test]
    async fn operator_unmounted_daemon_reports_unavailable_and_omits_version() {
        let (_dir, server) = operator_test_server(None).await;
        let status = server.status().await.unwrap();
        assert_eq!(status.operator_version, None);
        let resp = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(resp, IpcResponse::Error { code, .. } if code == "operator_unavailable"));
    }

    #[tokio::test]
    async fn operator_late_failed_steer_does_not_advance_rev_and_success_writes_single_event() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let reject_next = Arc::new(AtomicBool::new(false));
        let reject_for_runner = Arc::clone(&reject_next);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_runner = Arc::clone(&release);

        struct ToggleSteerSink {
            reject_next: Arc<AtomicBool>,
        }
        impl OperatorSteerSink for ToggleSteerSink {
            fn steer(
                &self,
                _cmd: OperatorSteerCommand,
            ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
                let reject = self.reject_next.load(Ordering::Acquire);
                Box::pin(async move {
                    if reject {
                        Err(OperatorSteerError::new(
                            "task_finished",
                            "session already finalized",
                        ))
                    } else {
                        Ok(SteerDelivery::Queued)
                    }
                })
            }
        }

        let runner: Arc<dyn OperatorRunner> = Arc::new(FnOperatorRunner(Arc::new(move |ctx: OperatorRunContext| {
            let sink: Arc<dyn OperatorSteerSink> = Arc::new(ToggleSteerSink {
                reject_next: Arc::clone(&reject_for_runner),
            });
            let rel = Arc::clone(&release_for_runner);
            let tid = ctx.task_id.0;
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: sink,
                effective_timeout_ms: Some(0), // Verify 0 disables wall-clock cutoff too!
                run: Box::pin(async move {
                    rel.notified().await;
                    completed_receipt(tid, 1, "completed-after-rev-1")
                }),
            })
        })));

        let (_dir, server) = operator_test_server(Some(runner)).await;
        let tid = Uuid::new_v4();
        let started = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(tid),
                contract: sample_contract(OperatorMode::Observe),
            })
            .await;
        assert!(matches!(started, IpcResponse::OperatorTask(_)));

        // Sleep briefly to prove `effective_timeout_ms: Some(0)` does NOT immediately time out.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let still_running = server.operator_status_view(JobRef(tid), 0, None).unwrap();
        assert_eq!(still_running.state, TaskState::Running);

        // First steer succeeds: rev advances to 1 and writes EXACTLY ONE `steer:<sid>:queued` event.
        let sid1 = Uuid::new_v4();
        let ack1 = server
            .request(IpcRequest::OperatorControl(OperatorControl::Steer {
                task_id: tid,
                text: "narrow check".into(),
                submission_id: Some(sid1),
            }))
            .await;
        match ack1 {
            IpcResponse::OperatorSteered(ack) => {
                assert_eq!(ack.rev, 1);
                assert_eq!(ack.delivery, SteerDelivery::Queued);
            }
            other => panic!("expected OperatorSteered, got {other:?}"),
        }
        let view1 = server.operator_status_view(JobRef(tid), 0, None).unwrap();
        assert_eq!(view1.rev, 1);
        let queued_marker = format!("steer:{sid1}:queued");
        let queued_count = view1
            .events
            .iter()
            .filter(|ev| ev.message == queued_marker)
            .count();
        assert_eq!(
            queued_count, 1,
            "successful steer must write exactly one progress event, got {:?}",
            view1.events
        );

        // Second steer fails with `task_finished`: rev MUST stay at 1 (never bumped to 2).
        reject_next.store(true, Ordering::Release);
        let sid2 = Uuid::new_v4();
        let failed_steer = server
            .request(IpcRequest::OperatorControl(OperatorControl::Steer {
                task_id: tid,
                text: "too late".into(),
                submission_id: Some(sid2),
            }))
            .await;
        assert!(
            matches!(failed_steer, IpcResponse::Error { ref code, .. } if code == "task_finished"),
            "expected task_finished error, got {failed_steer:?}"
        );
        let view2 = server.operator_status_view(JobRef(tid), 0, None).unwrap();
        assert_eq!(
            view2.rev, 1,
            "rejected steer MUST NOT advance task rev"
        );

        release.notify_one();
        loop {
            let v = server.operator_status_view(JobRef(tid), 0, None).unwrap();
            if v.state == TaskState::Finished {
                assert_eq!(v.rev, 1);
                assert_eq!(v.receipt.unwrap().status, OperatorStatus::Completed);
                break;
            }
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn operator_timeout_config_supports_zero_unbounded_and_override_precedence() {
        let mut cfg = crate::config::ControlSettings::default();
        assert_eq!(
            cfg.effective_operator_timeout_ms(None, None),
            crate::config::DEFAULT_OPERATOR_TIMEOUT_MS
        );
        cfg.operator_timeout_ms = Some(0);
        assert_eq!(
            cfg.effective_operator_timeout_ms(None, None),
            0,
            "operator_timeout_ms=Some(0) must disable artificial wall-clock timeout"
        );
        assert_eq!(
            cfg.effective_operator_timeout_ms(Some(45_000), None),
            45_000,
            "explicit positive contract timeout must override config=0"
        );
        cfg.operator_timeout_ms = Some(180_000);
        assert_eq!(cfg.effective_operator_timeout_ms(None, None), 180_000);
        assert_eq!(cfg.effective_operator_timeout_ms(None, Some(60_000)), 60_000);
    }

    fn v2_contract_for_target(
        target: &str,
        mode: OperatorMode,
        engine: OperatorEnginePreference,
    ) -> OperatorTaskContract {
        OperatorTaskContract {
            schema_version: OPERATOR_SCHEMA_VERSION_V2,
            goal: format!("Work on {target}"),
            mode,
            acceptance_criteria: vec![AcceptanceCriterion {
                id: "c1".into(),
                description: "Observed expected result".into(),
                tile: None,
                when: CriterionWhen::Final,
                check: None,
                wait_for: None,
            }],
            allowed_side_effects: if mode == OperatorMode::Execute {
                vec!["Perform authorized tap".into()]
            } else {
                Vec::new()
            },
            forbidden_actions: Vec::new(),
            target: Some(Some(target.into())),
            surfaces: None,
            engine,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_mode: None,
            tools: None,
            skills: Vec::new(),
            budget: None,
            caller_context: None,
            resume_from: None,
            evidence_mode: EvidenceMode::Metadata,
        }
    }

    #[tokio::test]
    async fn operator_v2_barrier_concurrency_atomic_ab_exclusion_and_local_takeover_isolation() {
        use std::collections::BTreeMap;
        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let windows = Arc::new(std::sync::Mutex::new(BTreeMap::<Uuid, (Instant, Instant)>::new()));
        let gates = Arc::new(std::sync::Mutex::new(HashMap::<Uuid, Arc<tokio::sync::Notify>>::new()));

        let barrier_r = Arc::clone(&barrier);
        let windows_r = Arc::clone(&windows);
        let gates_r = Arc::clone(&gates);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let cancel = ctx.cancel.clone();
            let reason = Arc::clone(&ctx.cancel_reason);
            let b = Arc::clone(&barrier_r);
            let w = Arc::clone(&windows_r);
            let g = {
                let notify = Arc::new(tokio::sync::Notify::new());
                gates_r.lock().unwrap().insert(tid, Arc::clone(&notify));
                notify
            };
            let use_barrier = goal.starts_with("BARRIER:");
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    let start = Instant::now();
                    if use_barrier {
                        b.wait().await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let end = Instant::now();
                        w.lock().unwrap().insert(tid, (start, end));
                        return completed_receipt(tid, 0, "barrier-overlap-ok");
                    }
                    tokio::select! {
                        _ = g.notified() => completed_receipt(tid, 0, "released"),
                        _ = cancel.cancelled() => {
                            let r = reason.lock().unwrap().unwrap_or(OperatorCancelReason::CallerCancelled);
                            OperatorReceipt {
                                schema_version: OPERATOR_SCHEMA_VERSION_V2,
                                task_id: tid,
                                session_id: None,
                                engine: OperatorEngine::Byok,
                                targets: Vec::new(),
                                rev: 0,
                                status: r.status(),
                                completed: false,
                                verified: false,
                                summary: "cancelled".into(),
                                verification_evidence: Vec::new(),
                                blocker: Some(OperatorBlocker {
                                    code: r.blocker_code().into(),
                                    detail: "cancelled".into(),
                                    next_step: "inspect".into(),
                                    screenshot_path: None,
                                }),
                                artifacts: Vec::new(),
                                side_finds: Vec::new(),
                                actions_planned: 0,
                                actions_executed: 0,
                                cost_micro_usd: None,
                                elapsed_ms: 5,
                                warnings: Vec::new(),
                                binding: None,
                                action_deliveries: Vec::new(),
                                has_unknown_delivery: false,
                            }
                        }
                    }
                }),
            })
        })));

        let (_dir, server) = operator_test_server(Some(runner)).await;

        // 1. 4-way real barrier concurrency: Phone A (W) + Phone B (W) + Local (W) + Local Passive Observe (R)
        let mut c_phone_a = v2_contract_for_target("phone:A", OperatorMode::ReadOnly, OperatorEnginePreference::Byok);
        c_phone_a.goal = "BARRIER:phoneA".into();
        let mut c_phone_b = v2_contract_for_target("phone:B", OperatorMode::ReadOnly, OperatorEnginePreference::Byok);
        c_phone_b.goal = "BARRIER:phoneB".into();
        let mut c_local_w = v2_contract_for_target("local:desktop", OperatorMode::ReadOnly, OperatorEnginePreference::Byok);
        c_local_w.goal = "BARRIER:localW".into();
        let mut c_local_r = v2_contract_for_target("local:desktop", OperatorMode::Observe, OperatorEnginePreference::Byok);
        c_local_r.goal = "BARRIER:localR".into();

        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (id, c) in ids.into_iter().zip([c_phone_a, c_phone_b, c_local_w, c_local_r]) {
            let resp = server
                .request(IpcRequest::OperatorStart {
                    task_id: JobRef(id),
                    contract: c,
                })
                .await;
            assert!(
                matches!(resp, IpcResponse::OperatorTask(ref v) if v.state == TaskState::Running),
                "expected 4 concurrent tasks admitted, got {resp:?}"
            );
        }
        // Wait for all 4 to finish across the barrier.
        for id in ids {
            loop {
                if server.operator_status_view(JobRef(id), 0, None).unwrap().state == TaskState::Finished {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let recorded = windows.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        let max_start = recorded.values().map(|(s, _)| *s).max().unwrap();
        let min_end = recorded.values().map(|(_, e)| *e).min().unwrap();
        assert!(
            max_start < min_end,
            "all 4 tasks must genuinely overlap in wall clock (max_start < min_end)"
        );

        // 2. Atomic A+B exclusion: hold phone:A -> mosaic A+B fails with resource_busy & reserves 0 keys -> phone:B immediately succeeds!
        let hold_a = Uuid::new_v4();
        let r_a = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(hold_a),
                contract: v2_contract_for_target("phone:A", OperatorMode::ReadOnly, OperatorEnginePreference::Byok),
            })
            .await;
        assert!(matches!(r_a, IpcResponse::OperatorTask(_)));

        let mosaic_ab: OperatorTaskContract = serde_json::from_value(serde_json::json!({
            "schema_version": 2,
            "engine": "skydive",
            "mode": "read_only",
            "goal": "Mosaic A+B",
            "surfaces": {
                "layout": "split",
                "main": "P1",
                "tiles": [
                    {"id": "P1", "ref": "phone:A", "mode": "direct"},
                    {"id": "P2", "ref": "phone:B", "mode": "direct"}
                ]
            },
            "acceptance_criteria": [
                {"id": "c1", "tile": "P1", "description": "A"},
                {"id": "c2", "tile": "P2", "description": "B"}
            ]
        }))
        .unwrap();
        let r_ab = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract: mosaic_ab,
            })
            .await;
        assert!(
            matches!(r_ab, IpcResponse::Error { ref code, .. } if code == "resource_busy"),
            "A+B must fail atomically with resource_busy while A is held, got {r_ab:?}"
        );

        // Because A+B failed atomically without reserving B, a new task on phone:B MUST start immediately!
        let hold_b = Uuid::new_v4();
        let r_b = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(hold_b),
                contract: v2_contract_for_target("phone:B", OperatorMode::ReadOnly, OperatorEnginePreference::Byok),
            })
            .await;
        assert!(
            matches!(r_b, IpcResponse::OperatorTask(ref v) if v.state == TaskState::Running),
            "phone:B must be immediately reservable after rejected A+B, got {r_b:?}"
        );

        // 3. Local human takeover (`Pause`) cancels ONLY local task and leaves parallel phone:A & phone:B running!
        let hold_local = Uuid::new_v4();
        let r_local = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(hold_local),
                contract: v2_contract_for_target("local:desktop", OperatorMode::ReadOnly, OperatorEnginePreference::Byok),
            })
            .await;
        assert!(matches!(r_local, IpcResponse::OperatorTask(_)));

        let _ = server.request(IpcRequest::Pause).await;
        let local_view = server.operator_status_view(JobRef(hold_local), 0, None).unwrap();
        assert_eq!(local_view.state, TaskState::Finished);
        assert_eq!(
            local_view.receipt.unwrap().status,
            OperatorStatus::NeedsHuman,
            "local task must pause on human takeover"
        );
        // Phone A and Phone B MUST still be running!
        assert_eq!(
            server.operator_status_view(JobRef(hold_a), 0, None).unwrap().state,
            TaskState::Running,
            "local takeover must not kill parallel phone:A task"
        );
        assert_eq!(
            server.operator_status_view(JobRef(hold_b), 0, None).unwrap().state,
            TaskState::Running,
            "local takeover must not kill parallel phone:B task"
        );

        // Release remaining phone tasks cleanly.
        gates.lock().unwrap().get(&hold_a).unwrap().notify_one();
        gates.lock().unwrap().get(&hold_b).unwrap().notify_one();
        for id in [hold_a, hold_b] {
            loop {
                if server.operator_status_view(JobRef(id), 0, None).unwrap().state == TaskState::Finished {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn operator_v2_cleanup_grace_quarantine_blocks_conflicting_write_until_exit() {
        let unblock_hung = Arc::new(tokio::sync::Notify::new());
        let unblock_r = Arc::clone(&unblock_hung);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let unblock = Arc::clone(&unblock_r);
            let should_hang = ctx.contract.goal == "HANG_CLEANUP";
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: Some(1_000),
                run: Box::pin(async move {
                    if should_hang {
                        // Ignore cancel token until `unblock` fires so 15s cleanup grace expires.
                        unblock.notified().await;
                    }
                    completed_receipt(tid, 0, "done")
                }),
            })
        })));

        let (_dir, server) = operator_test_server(Some(runner)).await;
        let hung_id = Uuid::new_v4();
        let mut c1 = v2_contract_for_target("phone:Q1", OperatorMode::ReadOnly, OperatorEnginePreference::Byok);
        c1.goal = "HANG_CLEANUP".into();
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(hung_id),
                contract: c1,
            })
            .await;

        // Advance past 1s timeout so the 15s cleanup grace timer is armed, then advance past 15s grace.
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(16)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let v1 = server.operator_status_view(JobRef(hung_id), 0, None).unwrap();
        assert_eq!(v1.state, TaskState::Finished);
        assert_eq!(v1.receipt.unwrap().blocker.unwrap().code, "cleanup_unconfirmed");

        // While underlying future is still hung, phone:Q1 write key MUST stay quarantined!
        let r2 = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract: v2_contract_for_target("phone:Q1", OperatorMode::ReadOnly, OperatorEnginePreference::Byok),
            })
            .await;
        assert!(
            matches!(r2, IpcResponse::Error { ref code, .. } if code == "resource_busy"),
            "quarantined write key must block conflicting writer until real exit, got {r2:?}"
        );

        // Once the hung future actually exits, phone:Q1 immediately becomes available!
        unblock_hung.notify_one();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let r3 = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract: v2_contract_for_target("phone:Q1", OperatorMode::ReadOnly, OperatorEnginePreference::Byok),
            })
            .await;
        assert!(
            matches!(r3, IpcResponse::OperatorTask(_)),
            "phone:Q1 must release immediately once quarantined future exits, got {r3:?}"
        );
    }
}
