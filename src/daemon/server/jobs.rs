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

pub(super) enum CoreLeaseDomain {
    Owned(DomainGrantGuard),
    // The Operator owns the RAII guard; Core only observes its lifetime.
    Operator(divekit_contract::ArbiterCancelToken),
}

impl CoreLeaseDomain {
    pub(super) fn valid_for_peer(&self, peer_pid: Option<u32>) -> bool {
        match self {
            Self::Owned(_) => true,
            Self::Operator(token) => peer_pid == Some(std::process::id()) && !token.is_cancelled(),
        }
    }
}

pub(super) struct DomainGrantGuard {
    grant_id: Option<u64>,
    holder_id: String,
    write_domains: Vec<divekit_contract::PhysicalDomainKey>,
    arbiter: Arc<divekit_contract::UnifiedDomainArbiter>,
}

impl DomainGrantGuard {
    pub(super) fn new(
        grant_id: u64,
        holder_id: impl Into<String>,
        write_domains: Vec<divekit_contract::PhysicalDomainKey>,
        arbiter: Arc<divekit_contract::UnifiedDomainArbiter>,
    ) -> Self {
        Self {
            grant_id: Some(grant_id),
            holder_id: holder_id.into(),
            write_domains,
            arbiter,
        }
    }

    pub(super) fn borrow_for_operator(
        &self,
        owner: &str,
        domains: &[divekit_contract::PhysicalDomainKey],
    ) -> Option<divekit_contract::ArbiterCancelToken> {
        if self.holder_id != owner {
            return None;
        }
        let (id, _, cancel) = self.arbiter.active_grant_for_owner(owner, domains).ok()??;
        (Some(id) == self.grant_id).then_some(cancel)
    }

    pub(super) fn touches_domains(
        &self,
        domains: &[divekit_contract::PhysicalDomainKey],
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
    arbiter: Arc<divekit_contract::UnifiedDomainArbiter>,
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
    fn writes_resource(&self, target: &OperatorResourceKey) -> bool {
        self.resources
            .iter()
            .any(|r| r.access == ResourceAccess::Write && &r.key == target)
    }
}

/// In-flight launching Operator turn (registered before `resolve_resources` so
/// cancellation during dequeue/discovery is always addressable with zero gap, R4-04).
pub(super) struct LaunchingOperatorJob {
    pub id: JobRef,
    pub session_id: Uuid,
    pub cancel: CancellationToken,
    pub cancel_reason: Arc<std::sync::Mutex<Option<OperatorCancelReason>>>,
    pub domains: LaunchDomains,
    pub cancelling: bool,
}

pub(super) enum LaunchDomains {
    /// First resolution has no physical identity yet. Match intervening revocations once known.
    Resolving(HashMap<divekit_contract::PhysicalDomainKey, OperatorCancelReason>),
    Queued(Vec<(divekit_contract::PhysicalDomainKey, u64)>),
}

impl LaunchDomains {
    fn revoke(&mut self, domains: &[divekit_contract::PhysicalDomainKey], reason: OperatorCancelReason) -> bool {
        match self {
            Self::Queued(epochs) => epochs.iter().any(|(key, _)| domains.contains(key)),
            Self::Resolving(revoked) => {
                for key in domains {
                    revoked.entry(key.clone()).or_insert(reason);
                }
                false
            }
        }
    }
}

/// Concurrent Operator task table (identity & session routing only).
/// Physical write exclusivity and unconfirmed-cleanup quarantine live solely
/// in the shared [`divekit_contract::DomainArbiter`].
#[derive(Default)]
pub(super) struct OperatorJobs {
    pub active: HashMap<JobRef, ActiveOperatorJob>,
    /// Pre-active turns currently resolving resources / preparing (R4-04).
    pub launching: HashMap<JobRef, LaunchingOperatorJob>,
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
        if self.attached_device_owner() {
            return Err(Failure::Invalid(super::ATTACHED_WRITE));
        }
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
                &[divekit_contract::DomainReservation::write(
                    divekit_contract::PhysicalDomainKey::Local,
                )],
            )
            .await
            .map_err(|_| Failure::Busy(GrantOwner::Cli))?;
        let domain_guard = DomainGrantGuard::new(
            domain_receipt.grant_id,
            uplink_holder,
            vec![divekit_contract::PhysicalDomainKey::Local],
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
            // Fall through to cancel a specific active or launching Operator job by ID.
            let (matched_launching, finished) = {
                let mut ops = self.0.operators.lock().await;
                if let Some(launching) = ops.launching.get_mut(&target_id) {
                    if !launching.cancelling {
                        {
                            let mut guard = launching
                                .cancel_reason
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if guard.is_none() {
                                *guard = Some(reason);
                            }
                        }
                        launching.cancelling = true;
                        self.set_operator_cancelling(launching.id);
                        launching.cancel.cancel();
                    }
                    (true, None)
                } else if let Some(op) = ops.active.get_mut(&target_id) {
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
                    (false, Some(op.finished.clone()))
                } else {
                    (false, None)
                }
            };
            if matched_launching {
                return Ok(());
            }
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

    /// Cancel ONLY active Operator tasks that hold **write** authority on a specific
    /// physical resource key (H6: taking over a passive/read-only tile never interrupts
    /// an independent write domain).
    pub(super) async fn cancel_resource_with_reason(
        &self,
        resource: &OperatorResourceKey,
        reason: OperatorCancelReason,
    ) -> Result<(), Failure> {
        let mut to_wait = Vec::new();
        let target_domain = resource.to_physical_domain_key();
        {
            let mut ops = self.0.operators.lock().await;
            for launching in ops.launching.values_mut() {
                if launching.cancelling
                    || !launching.domains.revoke(std::slice::from_ref(&target_domain), reason)
                {
                    continue;
                }
                {
                    let mut guard = launching
                        .cancel_reason
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if guard.is_none() {
                        *guard = Some(reason);
                    }
                }
                launching.cancelling = true;
                self.set_operator_cancelling(launching.id);
                launching.cancel.cancel();
            }
            for op in ops.active.values_mut() {
                if !op.writes_resource(resource) {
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
            for launching in ops.launching.values_mut() {
                if !launching.cancelling {
                    {
                        let mut guard = launching
                            .cancel_reason
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if guard.is_none() {
                            *guard = Some(reason);
                        }
                    }
                    launching.cancelling = true;
                    self.set_operator_cancelling(launching.id);
                    launching.cancel.cancel();
                }
            }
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
    /// [`divekit_contract::DomainArbiter`] signals human takeover or emergency stop.
    ///
    /// Cancels all matching active Operator jobs, active Uplink jobs on Local,
    /// and matching Core IPC leases immediately without waiting for slow model exit.
    pub(super) async fn cancel_revoked_domains_nonblocking(
        &self,
        event: divekit_contract::DomainRevocationEvent,
    ) {
        let reason = if event.emergency_stop {
            OperatorCancelReason::EmergencyStop
        } else {
            OperatorCancelReason::HumanTakeover
        };
        let affects_local = event.emergency_stop
            || event
                .domains
                .contains(&divekit_contract::PhysicalDomainKey::Local);

        // 1. Revoke matching Core IPC domain guards immediately.
        {
            let mut core_guards = self
                .0
                .core_lease_domains
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            core_guards.retain(|_, domain| match domain {
                CoreLeaseDomain::Owned(guard) => {
                    !guard.touches_domains(&event.domains, event.emergency_stop)
                }
                // The exact grant's on_cancel callback also releases the inner Core lease.
                CoreLeaseDomain::Operator(_) => true,
            });
        }

        // 2. Cancel active Uplink job and any in-flight local desktop command (D1)
        // non-blockingly when Local/EmergencyStop is revoked.
        if affects_local {
            let control = self.control().clone();
            tokio::spawn(async move {
                let _ = control.cancel_active_command(None, None).await;
            });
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

        // 3. Cancel all matching launching and active Operator jobs non-blockingly.
        // H6: Match strictly against WRITE domains so taking over a read-only tile
        // never interrupts an independent write domain (EmergencyStop still halts all).
        let mut ops = self.0.operators.lock().await;
        for launching in ops.launching.values_mut() {
            let matches = event.emergency_stop || launching.domains.revoke(&event.domains, reason);
            if !matches || launching.cancelling {
                continue;
            }
            {
                let mut guard = launching
                    .cancel_reason
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(reason);
                }
            }
            launching.cancelling = true;
            self.set_operator_cancelling(launching.id);
            launching.cancel.cancel();
        }
        for op in ops.active.values_mut() {
            let matches = event.emergency_stop
                || op.resources.iter().any(|r| {
                    r.access == ResourceAccess::Write
                        && event.domains.contains(&r.key.to_physical_domain_key())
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
                    let terminal_receipt = if job.state == TaskState::Finished {
                        job.receipt.clone()
                    } else {
                        None
                    };
                    let binding = terminal_receipt
                        .as_ref()
                        .and_then(|r| r.binding.clone())
                        .or_else(|| job.binding.clone());
                    Ok(TaskView {
                        task_id: job.id.0,
                        state: job.state,
                        rev: job.rev,
                        events,
                        next_cursor,
                        last_seq: job.last_seq,
                        gap,
                        receipt: terminal_receipt,
                        binding,
                        resources: job.resources.clone(),
                    })
                })
        };
        if let Some(res) = in_mem {
            return res;
        }
        // Fallback to durable SQLite index when evicted from the 8-item memory ring
        // or queried after a daemon restart (blueprint §四 / §六).
        let failed_overlay = self
            .0
            .failed_settlements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&task_id.0)
            .cloned();
        if let Ok(store) = self.operator_store() {
            match store.load_task_view(task_id.0, after_seq, limit) {
                Ok(Some(mut view)) => {
                    if let Some(overlay) = failed_overlay
                        && (view.state != TaskState::Finished || view.receipt.is_none())
                    {
                        view.state = TaskState::Finished;
                        view.rev = view.rev.max(overlay.receipt.rev);
                        if let Some(ref b) = overlay.receipt.binding {
                            view.binding = Some(b.clone());
                        }
                        view.receipt = Some(overlay.receipt);
                    }
                    return Ok(view);
                }
                Ok(None) => {}
                Err(err) => return Err((err.code.into(), err.message)),
            }
        }
        if let Some(overlay) = failed_overlay {
            if after_seq > 0 {
                return Err((
                    "invalid_cursor".into(),
                    format!("after_seq {after_seq} exceeds last_seq 0"),
                ));
            }
            return Ok(TaskView {
                task_id: task_id.0,
                state: TaskState::Finished,
                rev: overlay.receipt.rev,
                events: Vec::new(),
                next_cursor: 0,
                last_seq: 0,
                gap: false,
                binding: overlay.receipt.binding.clone(),
                receipt: Some(overlay.receipt),
                resources: overlay.resources,
            });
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
            Err(LaunchTurnError::CancelledDuringLaunch(reason)) => Ok(IpcResponse::Error {
                code: reason.blocker_code().into(),
                message: format!("operator task {} cancelled before start", task_id.0),
            }),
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
        let step = kiki_dive_contract::sanitize_preserving_whitespace(&request.title, true);
        tracing::warn!(agent, step, option = option_id, "Allowed a step of an agent without asking");
        settle(adapter, &request, AgentPermissionDecision::Allow { option_id }).await;
    }

    /// Leaves an agent's step undone, and says so in its job.
    async fn refuse(&self, adapter: &dyn UplinkAdaptor, request: AgentPermissionRequest, why: &str) {
        let step = match request.title.trim() {
            "" => "未说明的步骤",
            title => title,
        };
        let message = kiki_dive_contract::sanitize_preserving_whitespace(&format!("未执行「{step}」：{why}"), true);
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
            forbid_standalone_ego: false,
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
            forbid_standalone_ego: false,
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

    async fn operator_test_server_with_arbiter_and_desktop(
        runner: Option<Arc<dyn OperatorRunner>>,
    ) -> (
        tempfile::TempDir,
        Arc<divekit_contract::UnifiedDomainArbiter>,
        Arc<FakeDesktop>,
        DaemonServer,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let app = AppConfig::default();
        let fake_desktop = Arc::new(FakeDesktop::new());
        let desktop: Arc<dyn DesktopBackend> = fake_desktop.clone();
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
        let arbiter = Arc::new(divekit_contract::UnifiedDomainArbiter::new());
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
        .unwrap()
        .with_domain_arbiter(Arc::clone(&arbiter));
        if let Some(runner) = runner {
            server = server.with_operator(runner);
        }
        server.install_domain_revocation_hook();
        (dir, arbiter, fake_desktop, server)
    }

    async fn operator_test_server_with_arbiter(
        runner: Option<Arc<dyn OperatorRunner>>,
    ) -> (
        tempfile::TempDir,
        Arc<divekit_contract::UnifiedDomainArbiter>,
        DaemonServer,
    ) {
        let (dir, arbiter, _desktop, server) =
            operator_test_server_with_arbiter_and_desktop(runner).await;
        (dir, arbiter, server)
    }

    async fn wait_task_finished(server: &DaemonServer, tid: Uuid) -> TaskView {
        for _ in 0..200 {
            if let Ok(view) = server.operator_status_view(JobRef(tid), 0, None)
                && view.state == TaskState::Finished
            {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        server
            .operator_status_view(JobRef(tid), 0, None)
            .expect("task should exist")
    }

    #[tokio::test]
    async fn h5_session_stop_cancels_only_local_without_killing_phone_and_estop_cancels_all() {
        let phone_gate = Arc::new(tokio::sync::Notify::new());
        let local_gate = Arc::new(tokio::sync::Notify::new());
        let phone_gate_r = Arc::clone(&phone_gate);
        let local_gate_r = Arc::clone(&local_gate);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let cancel = ctx.cancel.clone();
            let reason = ctx.cancel_reason.clone();
            let is_local = ctx
                .contract
                .target
                .as_ref()
                .and_then(|o| o.as_deref())
                .is_some_and(|t| t.starts_with("local:"));
            let gate = if is_local {
                Arc::clone(&local_gate_r)
            } else {
                Arc::clone(&phone_gate_r)
            };
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    tokio::select! {
                        _ = gate.notified() => completed_receipt(tid, 0, "done"),
                        _ = cancel.cancelled() => {
                            let r = reason
                                .lock()
                                .unwrap()
                                .unwrap_or(OperatorCancelReason::SessionStopped);
                            let mut rec = completed_receipt(tid, 0, "cancelled");
                            rec.status = r.status();
                            rec.completed = false;
                            rec.verified = false;
                            rec.blocker = Some(OperatorBlocker {
                                code: r.blocker_code().into(),
                                detail: "cancelled".into(),
                                next_step: "none".into(),
                                screenshot_path: None,
                            });
                            rec
                        }
                    }
                }),
            })
        })));

        let (_dir, arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let local_tid = Uuid::new_v4();
        let phone_tid = Uuid::new_v4();
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(local_tid),
                contract: v2_contract_for_target(
                    "local:desktop",
                    OperatorMode::Execute,
                    OperatorEnginePreference::Byok,
                ),
            })
            .await;
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(phone_tid),
                contract: v2_contract_for_target(
                    "phone:H5A",
                    OperatorMode::Execute,
                    OperatorEnginePreference::Byok,
                ),
            })
            .await;

        // Soft `IpcRequest::Stop` (MCP `session_stop`) MUST cancel Local ONLY, leaving phone:H5A running!
        let _ = server.request(IpcRequest::Stop).await;
        assert!(!server.control().last_stop_was_physical_estop());
        let local_view = wait_task_finished(&server, local_tid).await;
        assert_eq!(local_view.state, TaskState::Finished);
        assert_eq!(
            server
                .operator_status_view(JobRef(phone_tid), 0, None)
                .unwrap()
                .state,
            TaskState::Running,
            "H5: soft session_stop must NOT kill parallel phone task"
        );

        // True EmergencyStop on the shared arbiter MUST halt phone:H5A immediately!
        arbiter.engage_emergency_stop("physical_estop".into());
        let phone_view = wait_task_finished(&server, phone_tid).await;
        assert_eq!(phone_view.state, TaskState::Finished);
        assert_eq!(
            phone_view.receipt.unwrap().blocker.unwrap().code,
            "emergency_stop"
        );
    }

    #[tokio::test]
    async fn h6_readonly_tile_takeover_does_not_interrupt_independent_write_domain() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_r = Arc::clone(&gate);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let cancel = ctx.cancel.clone();
            let reason = ctx.cancel_reason.clone();
            let g = Arc::clone(&gate_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    tokio::select! {
                        _ = g.notified() => completed_receipt(tid, 0, "done"),
                        _ = cancel.cancelled() => {
                            let r = reason
                                .lock()
                                .unwrap()
                                .unwrap_or(OperatorCancelReason::HumanTakeover);
                            let mut rec = completed_receipt(tid, 0, "takeover");
                            rec.status = r.status();
                            rec.completed = false;
                            rec.verified = false;
                            rec.blocker = Some(OperatorBlocker {
                                code: r.blocker_code().into(),
                                detail: "takeover".into(),
                                next_step: "none".into(),
                                screenshot_path: None,
                            });
                            rec
                        }
                    }
                }),
            })
        })));

        let (_dir, arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let tid = Uuid::new_v4();
        let mut contract = v2_contract_for_target(
            "phone:W1",
            OperatorMode::Execute,
            OperatorEnginePreference::Skydive,
        );
        contract.target = None;
        contract.acceptance_criteria[0].tile = Some("phone_write".into());
        contract.surfaces = Some(crate::daemon::OperatorSurfaces {
            layout: crate::daemon::operator::SurfaceLayoutPreference::Auto,
            main: Some("phone_write".into()),
            tiles: vec![
                crate::daemon::OperatorSurfaceTile {
                    id: "local_watch".into(),
                    tile_ref: "display:primary".into(),
                    mode: crate::daemon::operator::SurfaceTileMode::Observe,
                },
                crate::daemon::OperatorSurfaceTile {
                    id: "phone_write".into(),
                    tile_ref: "phone:W1".into(),
                    mode: crate::daemon::operator::SurfaceTileMode::Direct,
                },
            ],
        });
        let started = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(tid),
                contract,
            })
            .await;
        assert!(matches!(started, IpcResponse::OperatorTask(_)), "{started:?}");

        // Human takeover on Local (which is ONLY an Observe/read tile) MUST NOT cancel the task!
        let _ = arbiter.engage_takeover(
            &[divekit_contract::PhysicalDomainKey::Local],
            divekit_contract::ActorOrigin::Human,
            divekit_contract::ControlKind::ManualLock,
            "human",
            Some("using desktop".into()),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            server.operator_status_view(JobRef(tid), 0, None).unwrap().state,
            TaskState::Running,
            "H6: taking over a read-only tile must NOT interrupt independent write domain phone:W1"
        );

        // Taking over the actual WRITE domain (phone:W1) MUST cancel the task!
        let _ = arbiter.engage_takeover(
            &[divekit_contract::PhysicalDomainKey::Phone("W1".into())],
            divekit_contract::ActorOrigin::Human,
            divekit_contract::ControlKind::ManualLock,
            "human",
            Some("touching phone".into()),
        );
        let finished = wait_task_finished(&server, tid).await;
        assert_eq!(finished.state, TaskState::Finished);
        assert_eq!(
            finished.receipt.unwrap().blocker.unwrap().code,
            "human_takeover_active"
        );
    }

    #[tokio::test]
    async fn f5_background_strict_accepts_wait_only_and_denies_foreground_input() {
        use divekit_contract::{
            ClientIdentity, CoexistencePolicy, CoreAction, CoreIpcRequest, CoreIpcResponse,
            Envelope, InputDomain, IpcErrorCode, MouseButton, NormPoint, OperationMode, StepOutcome, Target,
        };
        let (_dir, _, desktop, server) = operator_test_server_with_arbiter_and_desktop(None).await;
        assert_eq!(server.in_force().control.execution_mode, ExecutionMode::Standard);
        assert!(!desktop.supports_background_input());
        let policy = CoexistencePolicy { operation_mode: OperationMode::BackgroundStrict, ..Default::default() };
        assert!(matches!(server.core_request(CoreIpcRequest::UpdateCoexistence(policy)).await, CoreIpcResponse::Accepted));
        let CoreIpcResponse::LeaseGranted(lease) = server.core_request(CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("strict", GrantOwner::Cli, Some(std::process::id())),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        }).await else { panic!("local lease required") };
        let submit = async |action, observation_id| {
            let status = server.control().status().await.unwrap();
            server.core_request(CoreIpcRequest::Submit {
                lease: lease.clone(),
                envelope: Envelope {
                    session_id: status.session_id,
                    generation_id: status.generation_id,
                    scene_revision: status.scene_revision,
                    command_id: Uuid::new_v4().to_string(),
                    seq: status.next_seq,
                    observation_id,
                },
                action,
            }).await
        };
        let single = submit(CoreAction::WaitMs(2), None).await;
        assert!(matches!(single, CoreIpcResponse::Submitted { .. }), "{single:?}");
        for count in [1, 2] {
            let started = Instant::now();
            let batch = submit(CoreAction::Batch { steps: vec![CoreAction::WaitMs(5); count] }, None).await;
            let CoreIpcResponse::BatchSubmitted { receipt } = batch else { panic!("{batch:?}") };
            assert_eq!(receipt.items.len(), count);
            assert!(receipt.items.iter().all(|item| item.outcome == StepOutcome::Executed));
            assert!(started.elapsed() >= Duration::from_millis(5 * count as u64));
        }
        let obs = server.control().observe(CaptureRequest::default()).await.unwrap();
        let key = CoreAction::Key { chord: vec!["a".into()] };
        let click = CoreAction::Click {
            target: Target::Point(NormPoint { x: 0.2, y: 0.3 }), button: MouseButton::Left, count: 1,
        };
        for action in [
            key.clone(),
            CoreAction::Batch { steps: vec![CoreAction::WaitMs(1), key.clone()] },
            CoreAction::Batch { steps: vec![click, CoreAction::WaitMs(1)] },
        ] {
            let denied = submit(action, Some(obs.observation_id)).await;
            assert!(matches!(denied, CoreIpcResponse::Error { code: IpcErrorCode::BackgroundStrictDenied, .. }), "{denied:?}");
        }
        assert!(desktop.recorded().is_empty());
        server.core_request(CoreIpcRequest::UpdateCoexistence(CoexistencePolicy::default())).await;
        let allowed = submit(CoreAction::Batch { steps: vec![key] }, Some(obs.observation_id)).await;
        assert!(matches!(allowed, CoreIpcResponse::BatchSubmitted { .. }), "{allowed:?}");
        assert_eq!(desktop.recorded(), [Primitive::Key { chord: vec!["a".into()] }]);
    }

    #[tokio::test]
    async fn r7_01_local_resume_keeps_global_emergency_latched_until_explicit_clear() {
        use divekit_contract::{
            ActorOrigin, ControlHolder, ControlKind, CoreIpcRequest, CoreIpcResponse, DomainArbiter,
            DomainReservation, PhysicalDomainKey,
        };
        let (_dir, arbiter, server) = operator_test_server_with_arbiter(None).await;
        let host = arbiter.clone();
        server.set_on_host_resume(Arc::new(move || {
            host.release_takeover(&[PhysicalDomainKey::Local], ActorOrigin::Human, None).unwrap();
        }));
        let lock_local = || {
            arbiter.engage_takeover(
                &[PhysicalDomainKey::Local],
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "Alt+T",
                None,
            ).unwrap();
        };
        let local = || arbiter.control_state(&PhysicalDomainKey::Local);
        let remote = [DomainReservation::write(PhysicalDomainKey::Remote("vnc:work".into()))];
        for core in [true, false] {
            lock_local();
            let (epoch, _) = arbiter.engage_emergency_stop("hotkey".into());
            assert_eq!(local().holder, ControlHolder::Human);
            assert_eq!(local().kind, ControlKind::ManualLock);
            assert!(matches!(server.request(IpcRequest::Pause).await, IpcResponse::Accepted));
            if core {
                assert!(matches!(server.core_request(CoreIpcRequest::Resume).await, CoreIpcResponse::Accepted));
            } else {
                assert!(matches!(server.request(IpcRequest::Resume).await, IpcResponse::Accepted));
            }
            assert_ne!(server.control().status().await.unwrap().state, SessionState::Paused);
            assert_eq!(local().holder, ControlHolder::Free);
            assert!(arbiter.is_emergency_latched());
            assert_eq!(arbiter.emergency_epoch(), epoch);
            assert!(arbiter.try_acquire("remote", &remote).is_err());
            arbiter.clear_emergency_stop(ActorOrigin::System).unwrap();
            assert!(!arbiter.is_emergency_latched());
        }
        let grant = arbiter.try_acquire("remote", &remote).unwrap();
        arbiter.release(grant.grant_id);
        lock_local();
        assert!(matches!(server.request(IpcRequest::Resume).await, IpcResponse::Accepted));
        assert_eq!(local().holder, ControlHolder::Free);
    }

    #[tokio::test]
    async fn d1_manual_lock_and_estop_and_busy_write_block_ipc_submit() {
        use divekit_contract::DomainArbiter as _;
        let (_dir, arbiter, fake_desktop, server) =
            operator_test_server_with_arbiter_and_desktop(None).await;
        let obs = server
            .control()
            .observe(CaptureRequest::default())
            .await
            .expect("observe succeeds");
        let status = server.control().status().await.unwrap();
        let real_key_action = || {
            crate::control::Update::Ready(crate::control::Action::Key {
                chord: vec!["a".into()],
            })
        };
        let mk_submit = |seq: u64| IpcRequest::Submit {
            owner: None,
            envelope: crate::control::Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                command_id: format!("d1-cmd-{seq}"),
                seq,
                scene_revision: status.scene_revision,
                observation_id: Some(obs.observation_id),
            },
            update: real_key_action(),
        };

        // 1. Human ManualLock on Local in DomainArbiter -> IpcRequest::Submit MUST be rejected Blocked(Paused) with 0 actions!
        arbiter
            .engage_takeover(
                &[divekit_contract::PhysicalDomainKey::Local],
                divekit_contract::ActorOrigin::Human,
                divekit_contract::ControlKind::ManualLock,
                "human",
                Some("manual lock".into()),
            )
            .unwrap();
        let locked_resp = server.request(mk_submit(1)).await;
        assert!(
            matches!(
                locked_resp,
                IpcResponse::Submitted(crate::host::SubmissionOutcome::Rejected(
                    crate::host::Rejection::Blocked(SessionState::Paused)
                ))
            ),
            "D1: Local ManualLock must block IpcRequest::Submit as Blocked(Paused), got {locked_resp:?}"
        );
        assert_eq!(
            fake_desktop.recorded().len(),
            0,
            "D1: ManualLock must deliver 0 primitives to FakeDesktop"
        );

        // 2. Release ManualLock, engage EmergencyStop -> MUST be rejected Blocked(Terminated) with 0 actions!
        arbiter
            .release_takeover(
                &[divekit_contract::PhysicalDomainKey::Local],
                divekit_contract::ActorOrigin::Human,
                None,
            )
            .unwrap();
        arbiter.engage_emergency_stop("estop".into());
        let estop_resp = server.request(mk_submit(2)).await;
        assert!(
            matches!(
                estop_resp,
                IpcResponse::Submitted(crate::host::SubmissionOutcome::Rejected(
                    crate::host::Rejection::Blocked(SessionState::Terminated)
                ))
            ),
            "D1: EmergencyStop must block IpcRequest::Submit as Blocked(Terminated), got {estop_resp:?}"
        );
        assert_eq!(
            fake_desktop.recorded().len(),
            0,
            "D1: EmergencyStop must deliver 0 primitives to FakeDesktop"
        );
        arbiter
            .clear_emergency_stop(divekit_contract::ActorOrigin::Human)
            .unwrap();

        // 3. Another active write holder on Local -> MUST return Busy with 0 actions!
        let grant = arbiter
            .try_acquire(
                "other:writer",
                &[divekit_contract::DomainReservation::write(
                    divekit_contract::PhysicalDomainKey::Local,
                )],
            )
            .unwrap();
        let busy_resp = server.request(mk_submit(3)).await;
        assert!(
            matches!(busy_resp, IpcResponse::Busy { .. }),
            "D1: active Local write grant must block IpcRequest::Submit as Busy, got {busy_resp:?}"
        );
        assert_eq!(
            fake_desktop.recorded().len(),
            0,
            "D1: Busy Local domain must deliver 0 primitives to FakeDesktop"
        );
        arbiter.release(grant.grant_id);
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 4. Positive control: once free, Submit executes the real Action::Key and FakeDesktop counts 1 delivery!
        let fresh_obs = server
            .control()
            .observe(CaptureRequest::default())
            .await
            .expect("fresh observe");
        let fresh_status = server.control().status().await.unwrap();
        let ok_resp = server
            .request(IpcRequest::Submit {
                owner: None,
                envelope: crate::control::Envelope {
                    session_id: fresh_status.session_id,
                    generation_id: fresh_status.generation_id,
                    command_id: "d1-cmd-ok".into(),
                    seq: fresh_status.next_seq,
                    scene_revision: fresh_status.scene_revision,
                    observation_id: Some(fresh_obs.observation_id),
                },
                update: real_key_action(),
            })
            .await;
        assert!(
            matches!(
                ok_resp,
                IpcResponse::Submitted(crate::host::SubmissionOutcome::Applied { .. })
            ),
            "D1 positive control: unblocked Submit must succeed, got {ok_resp:?}"
        );
        assert_eq!(
            fake_desktop.recorded().len(),
            1,
            "D1 positive control: unblocked Submit must execute exactly 1 real action on FakeDesktop, got {:?}",
            fake_desktop.recorded()
        );
    }

    #[tokio::test]
    async fn managed_operator_rejects_ego_on_resume_queue_steer_and_handoff() {
        use serde_json::json;
        let starts = Arc::new(AtomicU64::new(0));
        let started = starts.clone();
        let gate = Arc::new(tokio::sync::Notify::new());
        let wait = gate.clone();
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            started.fetch_add(1, Ordering::SeqCst);
            let gate = wait.clone();
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    gate.notified().await;
                    completed_receipt(ctx.task_id.0, 0, "done")
                }),
            })
        })));
        let (_dir, server) = operator_test_server(Some(runner)).await;
        server.enable_managed_lifetime(Duration::from_millis(80));
        server.start_managed_watchdog();
        let client = server.attach_client().unwrap();
        let run = async |payload| {
            let input: OperatorRunInput = serde_json::from_value(payload).unwrap();
            server.request(input.into_ipc()).await
        };
        let mut contract = v2_contract_for_target("local:desktop", OperatorMode::Observe, OperatorEnginePreference::Byok);
        let denied = |reply: IpcResponse| {
            assert!(matches!(&reply, IpcResponse::Error { code, message }
                if code == "browser_owned_by_kiki_host" && message.contains("BrowserConnections")), "{reply:?}");
        };
        for alias in ["browser", " Ego ", "ego_browser", "ego:1", "ego_run", "ego:x__y", "mcp__srv__ego_run"] {
            contract.tools = Some(vec![alias.into()]);
            denied(run(json!({"forbid_standalone_ego": true, "contract": contract})).await);
        }
        contract.tools = None;
        contract.target = Some(Some("ego:1".into()));
        denied(run(json!({"forbid_standalone_ego": true, "contract": contract})).await);
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        contract.target = Some(Some("local:desktop".into()));
        let IpcResponse::OperatorRunV2(first) = run(json!({"forbid_standalone_ego": true, "contract": contract})).await else { panic!() };
        assert!(server.operator_store().unwrap().load_session(first.session_id).unwrap().unwrap().contract_template.forbid_standalone_ego);
        contract.tools = Some(vec!["browser".into()]);
        denied(run(json!({"session_id": first.session_id, "contract": contract})).await);
        denied(run(json!({"handoff_from": first.task_id, "contract": contract})).await);
        contract.resume_from = Some(first.task_id);
        denied(run(json!({"contract": contract})).await);
        contract.resume_from = None;
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let IpcResponse::OperatorRunV2(other) = run(json!({"contract": contract})).await else { panic!() };
        for mode in ["queue", "steer"] {
            denied(run(json!({"session_id": other.session_id, "message":"continue", "delivery_mode":mode, "forbid_standalone_ego": true})).await);
        }
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        drop(client);
        let cancel = server.cancellation_token();
        assert!(tokio::time::timeout(Duration::from_millis(160), cancel.cancelled()).await.is_err());
        gate.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled()).await.unwrap();
        let store = server.operator_store().unwrap();
        for id in [first.task_id, other.task_id] {
            assert_eq!(store.load_turn(id).unwrap().unwrap().state, TaskState::Finished);
        }
    }

    #[tokio::test]
    async fn r4_01_concurrent_same_submission_id_enqueues_once_and_conflicting_payload_fails() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_r = Arc::clone(&gate);
        let starts = Arc::new(AtomicU64::new(0));
        let starts_r = Arc::clone(&starts);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let n = starts_r.fetch_add(1, Ordering::SeqCst);
            let g = Arc::clone(&gate_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if n == 0 {
                        g.notified().await;
                    }
                    completed_receipt(tid, 0, "done")
                }),
            })
        })));

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // 1. Concurrent new-session requests sharing the SAME submission_id -> only 1 session/task!
        let sub_new = Uuid::new_v4();
        let make_new_req = || OperatorRunRequest {
            session_id: None,
            task_id: None,
            submission_id: Some(sub_new),
            contract: Some(v2_contract_for_target(
                "phone:R401",
                OperatorMode::ReadOnly,
                OperatorEnginePreference::Byok,
            )),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
        };
        let (r1, r2) = tokio::join!(
            server.request(IpcRequest::OperatorRunV2(make_new_req())),
            server.request(IpcRequest::OperatorRunV2(make_new_req())),
        );
        let ack1 = match r1 {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected ack1, got {other:?}"),
        };
        let ack2 = match r2 {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected ack2, got {other:?}"),
        };
        assert_eq!(ack1.session_id, ack2.session_id);
        assert_eq!(ack1.task_id, ack2.task_id);
        assert_eq!(starts.load(Ordering::SeqCst), 1, "must start only once");

        // 2. Concurrent queue requests with SAME submission_id & SAME payload -> only 1 queued turn!
        let sub_q = Uuid::new_v4();
        let make_q_req = |msg: &str| OperatorRunRequest {
            session_id: Some(ack1.session_id),
            task_id: None,
            submission_id: Some(sub_q),
            contract: None,
            message: Some(msg.to_owned()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
        };
        let (q1, q2) = tokio::join!(
            server.request(IpcRequest::OperatorRunV2(make_q_req("check status"))),
            server.request(IpcRequest::OperatorRunV2(make_q_req("check status"))),
        );
        let qa1 = match q1 {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected qa1, got {other:?}"),
        };
        let qa2 = match q2 {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected qa2, got {other:?}"),
        };
        assert_eq!(qa1.task_id, qa2.task_id, "same submission_id must return same queued task_id");
        let sess_summary = server
            .operator_store()
            .unwrap()
            .load_session_summary(ack1.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(sess_summary.queued.len(), 1, "R4-01: duplicate concurrent submission must enqueue only once");

        // 3. Same submission_id with DIFFERENT payload -> id_conflict!
        let conflict = server
            .request(IpcRequest::OperatorRunV2(make_q_req("DIFFERENT payload")))
            .await;
        assert!(
            matches!(conflict, IpcResponse::Error { ref code, .. } if code == "id_conflict"),
            "R4-01: different payload with same submission_id must return id_conflict, got {conflict:?}"
        );

        gate.notify_one();
        let _ = wait_task_finished(&server, qa1.task_id).await;
    }

    #[tokio::test]
    async fn r4_02_persist_failure_rolls_back_memory_and_never_spawns() {
        let executed = Arc::new(AtomicU64::new(0));
        let executed_r = Arc::clone(&executed);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let ex = Arc::clone(&executed_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    ex.fetch_add(1, Ordering::SeqCst);
                    completed_receipt(tid, 0, "done")
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        // Initialize store, then install a deterministic SQLite trigger simulating disk-full on turns INSERT.
        let _ = server.operator_store().unwrap();
        let db_path = dir.path().join("run").join("operator").join("index.sqlite3");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_turns_insert BEFORE INSERT ON turns BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
            )
            .unwrap();
        }

        let failed = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(v2_contract_for_target(
                    "phone:R402",
                    OperatorMode::Execute,
                    OperatorEnginePreference::Byok,
                )),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        assert!(
            matches!(failed, IpcResponse::Error { ref code, .. } if code == "store_unavailable"),
            "R4-02: persistence failure must return real store_unavailable error, got {failed:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            executed.load(Ordering::SeqCst),
            0,
            "R4-02: failed pre-spawn persistence must NEVER spawn runner"
        );

        // Drop the simulated disk-full trigger: because memory + DomainArbiter grant rolled back,
        // the next launch on phone:R402 must succeed immediately with zero resource_busy leak!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER fail_turns_insert;").unwrap();
        }
        let ok = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(v2_contract_for_target(
                    "phone:R402",
                    OperatorMode::Execute,
                    OperatorEnginePreference::Byok,
                )),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        let ack = match ok {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected clean launch after rollback, got {other:?}"),
        };
        let _ = wait_task_finished(&server, ack.task_id).await;
        assert_eq!(executed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn r4_03_steer_delivery_mapping_and_inner_timeout_records_unknown_not_rejected() {
        struct ConfigurableSteerSink {
            mode: std::sync::Mutex<Result<SteerDelivery, OperatorSteerError>>,
        }
        impl OperatorSteerSink for ConfigurableSteerSink {
            fn steer(
                &self,
                _cmd: OperatorSteerCommand,
            ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
                let res = self.mode.lock().unwrap().clone();
                Box::pin(async move { res })
            }
        }

        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_r = Arc::clone(&gate);
        let sink = Arc::new(ConfigurableSteerSink {
            mode: std::sync::Mutex::new(Ok(SteerDelivery::Queued)),
        });
        let sink_r = Arc::clone(&sink);
        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let g = Arc::clone(&gate_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::clone(&sink_r) as Arc<dyn OperatorSteerSink>,
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    g.notified().await;
                    completed_receipt(tid, 2, "done")
                }),
            })
        })));

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let started = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(v2_contract_for_target(
                    "phone:R403",
                    OperatorMode::ReadOnly,
                    OperatorEnginePreference::Byok,
                )),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // 1. SteerDelivery::Queued -> SubmissionDelivery::Stored (NOT Forwarded!).
        let s1 = Uuid::new_v4();
        let r1 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(started.session_id),
                task_id: None,
                submission_id: Some(s1),
                contract: None,
                message: Some("steer queued".into()),
                delivery_mode: DeliveryMode::Steer,
                expected_task_id: Some(started.task_id),
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        assert_eq!(r1.delivery, SubmissionDelivery::Stored);

        // 2. SteerDelivery::Forwarded -> SubmissionDelivery::Forwarded (NOT Applied!).
        *sink.mode.lock().unwrap() = Ok(SteerDelivery::Forwarded);
        let s2 = Uuid::new_v4();
        let r2 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(started.session_id),
                task_id: None,
                submission_id: Some(s2),
                contract: None,
                message: Some("steer forwarded".into()),
                delivery_mode: DeliveryMode::Steer,
                expected_task_id: Some(started.task_id),
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        assert_eq!(r2.delivery, SubmissionDelivery::Forwarded);

        // 3. Inner 5s `steer_timeout` error -> MUST record Steered + Unknown (NEVER Rejected!).
        *sink.mode.lock().unwrap() = Err(OperatorSteerError::new("steer_timeout", "inner 5s timeout"));
        let s3 = Uuid::new_v4();
        let r3 = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(started.session_id),
                task_id: None,
                submission_id: Some(s3),
                contract: None,
                message: Some("steer timeout".into()),
                delivery_mode: DeliveryMode::Steer,
                expected_task_id: Some(started.task_id),
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        assert!(matches!(r3, IpcResponse::Error { ref code, .. } if code == "steer_timeout"));
        let rec3 = server
            .operator_store()
            .unwrap()
            .lookup_submission(s3)
            .unwrap()
            .unwrap();
        assert_eq!(rec3.disposition, SubmissionDisposition::Steered);
        assert_eq!(
            rec3.delivery,
            SubmissionDelivery::Unknown,
            "R4-03: inner steer_timeout must persist Unknown, NEVER Rejected"
        );

        // 4. Explicit pre-delivery rejection (`steer_queue_full`) -> Rejected + Rejected.
        *sink.mode.lock().unwrap() = Err(OperatorSteerError::new("steer_queue_full", "queue full"));
        let s4 = Uuid::new_v4();
        let _ = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(started.session_id),
                task_id: None,
                submission_id: Some(s4),
                contract: None,
                message: Some("steer rejected".into()),
                delivery_mode: DeliveryMode::Steer,
                expected_task_id: Some(started.task_id),
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        let rec4 = server
            .operator_store()
            .unwrap()
            .lookup_submission(s4)
            .unwrap()
            .unwrap();
        assert_eq!(rec4.disposition, SubmissionDisposition::Rejected);
        assert_eq!(rec4.delivery, SubmissionDelivery::Rejected);

        gate.notify_one();
        let _ = wait_task_finished(&server, started.task_id).await;
    }

    #[tokio::test]
    async fn r4_04_cancel_during_dequeue_resolve_resources_and_late_steer_never_reverts_cancelling() {
        struct SlowSteerSink {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl OperatorSteerSink for SlowSteerSink {
            fn steer(
                &self,
                _cmd: OperatorSteerCommand,
            ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(SteerDelivery::Forwarded)
                })
            }
        }

        struct SlowResolveRunner {
            b_resolutions: AtomicU64,
            gate_a: Arc<tokio::sync::Notify>,
            resolve_entered: Arc<tokio::sync::Notify>,
            resolve_release: Arc<tokio::sync::Notify>,
            steer_entered: Arc<tokio::sync::Notify>,
            steer_release: Arc<tokio::sync::Notify>,
            b_prepared: Arc<AtomicU64>,
        }
        impl OperatorRunner for SlowResolveRunner {
            fn resolve_resources(
                &self,
                contract: &OperatorTaskContract,
                _config: &AppConfig,
            ) -> BoxFuture<'static, Result<Vec<ResourceReservation>, OperatorStartError>> {
                let res = contract.static_resource_reservations();
                // The first resolution pins the queued domains; block only the launch recheck.
                if contract.goal == "TASK_B_SLOW_RESOLVE"
                    && self.b_resolutions.fetch_add(1, Ordering::SeqCst) == 1
                {
                    let entered = Arc::clone(&self.resolve_entered);
                    let release = Arc::clone(&self.resolve_release);
                    return Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(res)
                    });
                }
                Box::pin(async move { Ok(res) })
            }

            fn prepare(
                &self,
                ctx: OperatorRunContext,
            ) -> Result<OperatorPreparedRun, OperatorStartError> {
                if ctx.contract.goal == "TASK_B_SLOW_RESOLVE" {
                    self.b_prepared.fetch_add(1, Ordering::SeqCst);
                }
                let tid = ctx.task_id.0;
                let g = Arc::clone(&self.gate_a);
                let cancel = ctx.cancel.clone();
                let sink = Arc::new(SlowSteerSink {
                    entered: Arc::clone(&self.steer_entered),
                    release: Arc::clone(&self.steer_release),
                });
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Byok,
                    binding: None,
                    steer_sink: sink,
                    effective_timeout_ms: None,
                    run: Box::pin(async move {
                        g.notified().await;
                        if cancel.is_cancelled() {
                            let mut r = completed_receipt(tid, 0, "cancelled");
                            r.status = OperatorStatus::Cancelled;
                            r.completed = false;
                            r.verified = false;
                            return r;
                        }
                        completed_receipt(tid, 0, "done")
                    }),
                })
            }
        }

        let gate_a = Arc::new(tokio::sync::Notify::new());
        let resolve_entered = Arc::new(tokio::sync::Notify::new());
        let resolve_release = Arc::new(tokio::sync::Notify::new());
        let steer_entered = Arc::new(tokio::sync::Notify::new());
        let steer_release = Arc::new(tokio::sync::Notify::new());
        let b_prepared = Arc::new(AtomicU64::new(0));
        let runner = Arc::new(SlowResolveRunner {
            b_resolutions: AtomicU64::new(0),
            gate_a: Arc::clone(&gate_a),
            resolve_entered: Arc::clone(&resolve_entered),
            resolve_release: Arc::clone(&resolve_release),
            steer_entered: Arc::clone(&steer_entered),
            steer_release: Arc::clone(&steer_release),
            b_prepared: Arc::clone(&b_prepared),
        });

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Part 1: Cancel queued task B WHILE it is dequeued and blocked inside `resolve_resources`!
        let a_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(v2_contract_for_target(
                    "phone:R404",
                    OperatorMode::ReadOnly,
                    OperatorEnginePreference::Byok,
                )),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut c_b = v2_contract_for_target(
            "phone:R404",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_b.goal = "TASK_B_SLOW_RESOLVE".into();
        let b_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_b),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // Finish A -> B pops from SQLite and blocks inside `resolve_resources`.
        gate_a.notify_one();
        resolve_entered.notified().await;
        // Cancel B during the `resolve_resources` window!
        let cancel_b = server
            .request(IpcRequest::OperatorControlV2(OperatorControlV2::Cancel {
                task_id: b_ack.task_id,
            }))
            .await;
        assert!(
            matches!(
                cancel_b,
                IpcResponse::OperatorControlV2(OperatorControlV2Response::Cancel(_))
            ),
            "R4-04: cancel during resolve_resources must succeed, got {cancel_b:?}"
        );
        let b_finished = wait_task_finished(&server, b_ack.task_id).await;
        assert_eq!(b_finished.receipt.unwrap().status, OperatorStatus::Cancelled);
        assert_eq!(
            b_prepared.load(Ordering::SeqCst),
            0,
            "R4-04: cancelled dequeued turn must NEVER reach prepare/execute"
        );

        // Part 2: Late steer ACK while turn is Cancelling MUST NOT bump rev or revert to Running!
        let c_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(v2_contract_for_target(
                    "phone:R404B",
                    OperatorMode::ReadOnly,
                    OperatorEnginePreference::Byok,
                )),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let steer_sub = Uuid::new_v4();
        let server_steer = server.clone();
        let steer_task = tokio::spawn(async move {
            server_steer
                .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                    session_id: Some(c_ack.session_id),
                    task_id: None,
                    submission_id: Some(steer_sub),
                    contract: None,
                    message: Some("late steer".into()),
                    delivery_mode: DeliveryMode::Steer,
                    expected_task_id: Some(c_ack.task_id),
                    reply_to: None,
                    handoff_from: None,
                }))
                .await
        });
        steer_entered.notified().await;
        // Cancel C while steer is in flight!
        let _ = server
            .request(IpcRequest::OperatorControlV2(OperatorControlV2::Cancel {
                task_id: c_ack.task_id,
            }))
            .await;
        // Release the late steer ACK!
        steer_release.notify_one();
        let steer_resp = steer_task.await.unwrap();
        assert!(
            matches!(steer_resp, IpcResponse::Error { ref code, .. } if code == "task_cancelling"),
            "R4-04: late steer ACK must NOT return state=Running, got {steer_resp:?}"
        );
        let c_mid = server
            .operator_status_view(JobRef(c_ack.task_id), 0, None)
            .unwrap();
        assert_eq!(c_mid.state, TaskState::Cancelling);
        assert_eq!(c_mid.rev, 0, "R4-04: late steer ACK must keep old rev=0");
        let sub_view = server
            .operator_store()
            .unwrap()
            .lookup_submission(steer_sub)
            .unwrap()
            .unwrap();
        assert_eq!(sub_view.disposition, SubmissionDisposition::Steered);
        assert_eq!(
            sub_view.delivery,
            SubmissionDelivery::Forwarded,
            "R4-04: actual steer transport delivery must still be preserved on submission"
        );
        gate_a.notify_one();
        let _ = wait_task_finished(&server, c_ack.task_id).await;
    }

    #[tokio::test]
    async fn r4_05_fifo_continues_after_head_failure_timeout_from_admission_and_omitted_model_inherits_latest() {
        let gate_a = Arc::new(tokio::sync::Notify::new());
        let gate_blocker = Arc::new(tokio::sync::Notify::new());
        let seen_models = Arc::new(std::sync::Mutex::new(Vec::<(String, Option<String>)>::new()));
        let gate_a_r = Arc::clone(&gate_a);
        let gate_b_r = Arc::clone(&gate_blocker);
        let seen_r = Arc::clone(&seen_models);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let model = ctx.contract.model.clone();
            seen_r.lock().unwrap().push((goal.clone(), model.clone()));
            let ga = Arc::clone(&gate_a_r);
            let gb = Arc::clone(&gate_b_r);
            let resolved_model = model.clone().unwrap_or_else(|| "M1".into());
            let binding = BindingReport {
                requested: crate::daemon::operator::RequestedBinding::default(),
                resolved: crate::daemon::operator::ResolvedBinding {
                    engine: OperatorEngine::Byok,
                    provider: Some("openai".into()),
                    model: resolved_model.clone(),
                    reasoning_effort: None,
                    source: "explicit".into(),
                },
                wire: crate::daemon::operator::WireBinding {
                    protocol: Some("responses".into()),
                    model: Some(resolved_model.clone()),
                    reasoning_effort: None,
                },
                confirmed: Some(crate::daemon::operator::ConfirmedBinding {
                    model: Some(resolved_model),
                    reasoning_effort: None,
                    session_id: None,
                }),
                adjustments: Vec::new(),
                context_fidelity: crate::daemon::operator::ContextFidelity::None,
            };
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: Some(binding.clone()),
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if goal == "A_HOLD" {
                        ga.notified().await;
                    } else if goal == "HOLD_BUSY" {
                        gb.notified().await;
                    }
                    let mut r = completed_receipt(tid, 0, &goal);
                    r.binding = Some(binding);
                    r
                }),
            })
        })));

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Hold phone:BUSY in another session so queued B fails with resource_busy.
        let mut c_busy = v2_contract_for_target(
            "phone:BUSY",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_busy.goal = "HOLD_BUSY".into();
        let busy_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_busy),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Start session S with A_HOLD on model M1.
        let mut c_a = v2_contract_for_target(
            "phone:FREE",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        c_a.goal = "A_HOLD".into();
        c_a.provider = Some("openai".into());
        c_a.model = Some("M1".into());
        let a_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_a),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Queue B1 (targets phone:BUSY -> fails resource_busy at dequeue).
        let mut c_b1 = v2_contract_for_target(
            "phone:BUSY",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_b1.goal = "B1_BUSY".into();
        let b1_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_b1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Queue B2 (explicit timeout_ms = 50 -> expires while waiting for A_HOLD!).
        let mut c_b2 = v2_contract_for_target(
            "phone:FREE",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        c_b2.goal = "B2_EXPIRED".into();
        c_b2.budget = Some(crate::daemon::OperatorBudget {
            timeout_ms: Some(50),
            max_cost_micro_usd: None,
        });
        let b2_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_b2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Queue B3 (explicit model = M2 -> updates session settled model to M2).
        let mut c_b3 = v2_contract_for_target(
            "phone:FREE",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        c_b3.goal = "B3_SWITCH_M2".into();
        c_b3.model = Some("M2".into());
        let b3_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_b3),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Queue C (OMITS model -> MUST inherit M2 at dequeue time, NEVER drift back to M1!).
        let mut c_c = v2_contract_for_target(
            "phone:FREE",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        c_c.goal = "C_INHERIT_LATEST".into();
        c_c.model = None;
        let c_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_c),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Wait >80ms so B2's 50ms admission-time budget expires before A_HOLD finishes!
        tokio::time::sleep(Duration::from_millis(80)).await;
        gate_a.notify_one();

        // Without sending ANY additional request: B1 fails resource_busy, B2 fails timeout (0 exec),
        // B3 runs on M2, and C runs automatically on M2!
        let b1_v = wait_task_finished(&server, b1_ack.task_id).await;
        assert_eq!(b1_v.receipt.unwrap().blocker.unwrap().code, "resource_busy");
        let b2_v = wait_task_finished(&server, b2_ack.task_id).await;
        assert_eq!(b2_v.receipt.unwrap().blocker.unwrap().code, "timeout");
        let b3_v = wait_task_finished(&server, b3_ack.task_id).await;
        assert_eq!(b3_v.receipt.unwrap().status, OperatorStatus::Completed);
        let c_v = wait_task_finished(&server, c_ack.task_id).await;
        assert_eq!(c_v.receipt.unwrap().status, OperatorStatus::Completed);

        let models = seen_models.lock().unwrap().clone();
        assert!(
            !models.iter().any(|(g, _)| g == "B2_EXPIRED"),
            "R4-05: expired queued turn must have 0 executions"
        );
        let c_seen = models
            .iter()
            .find(|(g, _)| g == "C_INHERIT_LATEST")
            .expect("C must have executed automatically");
        assert_eq!(
            c_seen.1.as_deref(),
            Some("M2"),
            "R4-05: queued turn omitting model must inherit latest settled M2, not drift back to M1"
        );

        gate_blocker.notify_one();
        let _ = wait_task_finished(&server, busy_ack.task_id).await;
    }

    #[tokio::test(start_paused = true)]
    async fn r4_06_cleanup_grace_timeout_preserves_prefix_and_unknown_delivery_blocks_queued_write() {
        let unblock_hung = Arc::new(tokio::sync::Notify::new());
        let unblock_r = Arc::clone(&unblock_hung);
        let write_runs = Arc::new(AtomicU64::new(0));
        let write_runs_r = Arc::clone(&write_runs);
        let mcp_write_runs = Arc::new(AtomicU64::new(0));
        let mcp_write_runs_r = Arc::clone(&mcp_write_runs);
        let mcp_readonly_runs = Arc::new(AtomicU64::new(0));
        let mcp_readonly_runs_r = Arc::clone(&mcp_readonly_runs);
        let observe_runs = Arc::new(AtomicU64::new(0));
        let observe_runs_r = Arc::clone(&observe_runs);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let unblock = Arc::clone(&unblock_r);
            let wr = Arc::clone(&write_runs_r);
            let mwr = Arc::clone(&mcp_write_runs_r);
            let mrr = Arc::clone(&mcp_readonly_runs_r);
            let or = Arc::clone(&observe_runs_r);
            // Authoritative tracker (like OperatorActionDeliveryTracker in apps/kiki-dive-cli)
            // — note ZERO `trace_sink` events are emitted, proving SkyDive actions are preserved
            // straight from `ctx.delivery_snapshot` without any trace-log inference!
            let live_deliveries: Arc<
                std::sync::Mutex<Vec<crate::daemon::operator::ActionDeliveryRecord>>,
            > = Arc::new(std::sync::Mutex::new(Vec::new()));
            let live_for_snap = Arc::clone(&live_deliveries);
            ctx.delivery_snapshot.set(Arc::new(move || {
                let records = live_for_snap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                crate::daemon::operator::OperatorDeliverySnapshot::from_records(records)
            }));
            let eng = if ctx.contract.requires_skydive() {
                OperatorEngine::Skydive
            } else {
                OperatorEngine::Byok
            };
            let binding = BindingReport {
                requested: crate::daemon::operator::RequestedBinding::default(),
                resolved: crate::daemon::operator::ResolvedBinding {
                    engine: eng,
                    provider: Some(if eng == OperatorEngine::Skydive { "skydive" } else { "openai" }.into()),
                    model: if eng == OperatorEngine::Skydive { "sd-fast" } else { "gpt-5" }.into(),
                    reasoning_effort: None,
                    source: "explicit".into(),
                },
                wire: crate::daemon::operator::WireBinding {
                    protocol: Some(if eng == OperatorEngine::Skydive { "realtime" } else { "responses" }.into()),
                    model: Some(if eng == OperatorEngine::Skydive { "sd-fast" } else { "gpt-5" }.into()),
                    reasoning_effort: None,
                },
                confirmed: None,
                adjustments: Vec::new(),
                context_fidelity: crate::daemon::operator::ContextFidelity::None,
            };
            Ok(OperatorPreparedRun {
                engine: eng,
                binding: Some(binding),
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: Some(if goal == "HANG_WITH_PREFIX" { 1_000 } else { 10_000 }),
                run: Box::pin(async move {
                    if goal == "HANG_WITH_PREFIX" {
                        {
                            let mut recs = live_deliveries.lock().unwrap();
                            recs.push(crate::daemon::operator::ActionDeliveryRecord {
                                call_id: "skydive_click#1".into(),
                                action_index: 0,
                                target: "phone:R406".into(),
                                delivery: crate::daemon::operator::ActionDeliveryStatus::DeliveredUnverified,
                                retry: crate::daemon::operator::ActionRetrySafety::Unsafe,
                                next: Some("read_only_verify".into()),
                                detail: Some("tapped button".into()),
                            });
                            recs.push(crate::daemon::operator::ActionDeliveryRecord {
                                call_id: "skydive_click#2".into(),
                                action_index: 0,
                                target: "phone:R406".into(),
                                delivery: crate::daemon::operator::ActionDeliveryStatus::DeliveryUncertain,
                                retry: crate::daemon::operator::ActionRetrySafety::Unsafe,
                                next: Some("read_only_verify_before_retry".into()),
                                detail: Some("in-flight hang".into()),
                            });
                        }
                        unblock.notified().await;
                        return completed_receipt(tid, 0, "late exit");
                    }
                    if goal == "SETTLE_UNKNOWN" {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let mut r = completed_receipt(tid, 0, "settled with unknown delivery");
                        r.has_unknown_delivery = true;
                        r.verified = false;
                        return r;
                    }
                    if goal == "QUEUED_WRITE_AFTER_UNKNOWN" {
                        wr.fetch_add(1, Ordering::SeqCst);
                    } else if goal == "QUEUED_MCP_EXECUTE_AFTER_UNKNOWN" {
                        mwr.fetch_add(1, Ordering::SeqCst);
                    } else if goal == "QUEUED_MCP_READONLY_AFTER_UNKNOWN" {
                        mrr.fetch_add(1, Ordering::SeqCst);
                    } else if goal == "QUEUED_OBSERVE_AFTER_UNKNOWN" {
                        or.fetch_add(1, Ordering::SeqCst);
                    }
                    completed_receipt(tid, 0, &goal)
                }),
            })
        })));

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Part 1: SkyDive cleanup grace timeout (ZERO trace_sink events) reads authoritative
        // `delivery_snapshot` and preserves real executed prefix + uncertain step + targets + binding!
        let mut c1 = v2_contract_for_target(
            "phone:R406",
            OperatorMode::Execute,
            OperatorEnginePreference::Skydive,
        );
        c1.goal = "HANG_WITH_PREFIX".into();
        let h_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(16)).await;
        let hv = {
            let mut v = server
                .operator_status_view(JobRef(h_ack.task_id), 0, None)
                .unwrap();
            for _ in 0..400 {
                if v.receipt.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(5));
                v = server
                    .operator_status_view(JobRef(h_ack.task_id), 0, None)
                    .unwrap();
            }
            v
        };
        let hr = hv.receipt.unwrap();
        assert_eq!(hr.blocker.as_ref().unwrap().code, "cleanup_unconfirmed");
        assert!(hr.has_unknown_delivery, "R4-06: cleanup_unconfirmed must set has_unknown_delivery=true");
        assert_eq!(hr.targets.len(), 1);
        assert_eq!(hr.targets[0].target, "phone:R406");
        assert!(hr.binding.is_some(), "R4-06: cleanup_unconfirmed must preserve binding");
        assert_eq!(hr.actions_planned, 2);
        assert_eq!(hr.actions_executed, 1, "R4-06: 1 delivered + 1 uncertain from authoritative snapshot");
        assert_eq!(hr.action_deliveries.len(), 2);
        assert_eq!(
            hr.action_deliveries[0].delivery,
            crate::daemon::operator::ActionDeliveryStatus::DeliveredUnverified
        );
        assert_eq!(
            hr.action_deliveries[1].delivery,
            crate::daemon::operator::ActionDeliveryStatus::DeliveryUncertain
        );
        unblock_hung.notify_one();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        // Part 2: Turn settling normally with `has_unknown_delivery=true` aborts BOTH physical WRITE
        // turns AND `target: null` MCP-only Execute turns, while still allowing read-only & Observe!
        let mut c2 = v2_contract_for_target(
            "phone:R406B",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c2.goal = "SETTLE_UNKNOWN".into();
        let s2 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut qw = v2_contract_for_target(
            "phone:R406B",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        qw.goal = "QUEUED_WRITE_AFTER_UNKNOWN".into();
        let qw_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(s2.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(qw),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // `target: null` MCP-only Execute turn (no physical write domain, yet carries Execute write intent!)
        let mut q_mcp_exec = v2_contract_for_target(
            "phone:R406B",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        q_mcp_exec.target = Some(None);
        q_mcp_exec.tools = Some(vec!["mcp:github".into()]);
        q_mcp_exec.goal = "QUEUED_MCP_EXECUTE_AFTER_UNKNOWN".into();
        let q_mcp_exec_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(s2.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q_mcp_exec),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // `target: null` MCP-only ReadOnly turn (must still execute cleanly!)
        let mut q_mcp_ro = v2_contract_for_target(
            "phone:R406B",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        q_mcp_ro.target = Some(None);
        q_mcp_ro.tools = Some(vec!["mcp:github".into()]);
        q_mcp_ro.goal = "QUEUED_MCP_READONLY_AFTER_UNKNOWN".into();
        let q_mcp_ro_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(s2.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q_mcp_ro),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut qo = v2_contract_for_target(
            "phone:R406B",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        qo.goal = "QUEUED_OBSERVE_AFTER_UNKNOWN".into();
        let qo_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(s2.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(qo),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        tokio::time::advance(Duration::from_millis(100)).await;
        let wait_paused = |tid: Uuid| {
            let s = server.clone();
            async move {
                let mut v = s.operator_status_view(JobRef(tid), 0, None).unwrap();
                for _ in 0..400 {
                    if v.state == TaskState::Finished {
                        break;
                    }
                    tokio::task::yield_now().await;
                    std::thread::sleep(Duration::from_millis(5));
                    v = s.operator_status_view(JobRef(tid), 0, None).unwrap();
                }
                v
            }
        };
        let qw_view = wait_paused(qw_ack.task_id).await;
        assert_eq!(qw_view.state, TaskState::Finished);
        assert_eq!(
            qw_view.receipt.unwrap().blocker.unwrap().code,
            "unknown_prior_delivery"
        );
        let q_mcp_exec_view = wait_paused(q_mcp_exec_ack.task_id).await;
        assert_eq!(q_mcp_exec_view.state, TaskState::Finished);
        assert_eq!(
            q_mcp_exec_view.receipt.unwrap().blocker.unwrap().code,
            "unknown_prior_delivery",
            "R4-06: target:null MCP-only Execute turn must NOT bypass unknown_prior_delivery protection"
        );
        let q_mcp_ro_view = wait_paused(q_mcp_ro_ack.task_id).await;
        assert_eq!(q_mcp_ro_view.state, TaskState::Finished);
        assert_eq!(q_mcp_ro_view.receipt.unwrap().status, OperatorStatus::Completed);
        let qo_view = wait_paused(qo_ack.task_id).await;
        assert_eq!(qo_view.state, TaskState::Finished);
        assert_eq!(qo_view.receipt.unwrap().status, OperatorStatus::Completed);
        assert_eq!(write_runs.load(Ordering::SeqCst), 0);
        assert_eq!(mcp_write_runs.load(Ordering::SeqCst), 0);
        assert_eq!(mcp_readonly_runs.load(Ordering::SeqCst), 1);
        assert_eq!(observe_runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn r4_18_hot_and_cold_progress_cursor_unified_across_eviction_64_events_and_restart() {
        let runner = Arc::new(FnOperatorRunner(Arc::new(|ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let progress = ctx.progress;
            let trace_sink = ctx.trace_sink;
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if goal == "TARGET_70" {
                        for i in 1..=70 {
                            (progress)(format!("step-{i}"));
                            if i % 10 == 0
                                && let Some(ref sink) = trace_sink
                            {
                                (sink)(OperatorTraceEventInput {
                                    task_id: tid,
                                    rev: 0,
                                    kind: "tool_call".into(),
                                    summary: format!("tool-{i}"),
                                    ..Default::default()
                                });
                            }
                        }
                    } else {
                        for i in 1..=15 {
                            (progress)(format!("noise-{i}"));
                        }
                    }
                    completed_receipt(tid, 0, &goal)
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // First create >100 global SQLite events on distracting tasks so global seq >> 100!
        for idx in 0..8 {
            let tid = Uuid::new_v4();
            let mut c = v2_contract_for_target(
                &format!("phone:NOISE{idx}"),
                OperatorMode::Observe,
                OperatorEnginePreference::Byok,
            );
            c.goal = format!("NOISE_{idx}");
            let _ = server
                .request(IpcRequest::OperatorStart {
                    task_id: JobRef(tid),
                    contract: c,
                })
                .await;
            let _ = wait_task_finished(&server, tid).await;
        }

        // Now run TARGET_70 (70 progress events + tool_call/turn_started/turn_finished trace events).
        let target_tid = Uuid::new_v4();
        let mut c_target = v2_contract_for_target(
            "phone:T70",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        c_target.goal = "TARGET_70".into();
        let _ = server
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(target_tid),
                contract: c_target,
            })
            .await;
        let _ = wait_task_finished(&server, target_tid).await;

        // Hot cache read at after_seq=65 -> seq 66..=70, last_seq=70.
        let hot_tail = server
            .operator_status_view(JobRef(target_tid), 65, None)
            .unwrap();
        assert_eq!(hot_tail.last_seq, 70);
        assert!(!hot_tail.gap);
        assert_eq!(
            hot_tail.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![66, 67, 68, 69, 70]
        );
        assert_eq!(hot_tail.events[0].message, "step-66");

        // Evict TARGET_70 from the 8-item RECENT_JOBS hot ring by running 9 more tasks!
        for idx in 0..9 {
            let tid = Uuid::new_v4();
            let mut c = v2_contract_for_target(
                &format!("phone:EVICT{idx}"),
                OperatorMode::Observe,
                OperatorEnginePreference::Byok,
            );
            c.goal = format!("EVICT_{idx}");
            let _ = server
                .request(IpcRequest::OperatorStart {
                    task_id: JobRef(tid),
                    contract: c,
                })
                .await;
            let _ = wait_task_finished(&server, tid).await;
        }

        // Cold SQLite read at after_seq=65 MUST return the EXACT SAME 1-based progress seq 66..=70!
        let cold_tail = server
            .operator_status_view(JobRef(target_tid), 65, None)
            .unwrap();
        assert_eq!(cold_tail.last_seq, 70);
        assert!(!cold_tail.gap);
        assert_eq!(
            cold_tail.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![66, 67, 68, 69, 70],
            "R4-18: cold SQLite cursor must match hot 1-based progress seq 1:1"
        );
        assert_eq!(cold_tail.events[0].message, "step-66");
        assert_eq!(cold_tail.next_cursor, 70);

        // Full paginated read from 0 -> 1..=64 then 65..=70 with zero duplicates or lifecycle rows!
        let p1 = server
            .operator_status_view(JobRef(target_tid), 0, Some(64))
            .unwrap();
        assert_eq!(p1.events.len(), 64);
        assert_eq!(p1.events.first().unwrap().seq, 1);
        assert_eq!(p1.events.first().unwrap().message, "step-1");
        assert_eq!(p1.next_cursor, 64);
        let p2 = server
            .operator_status_view(JobRef(target_tid), p1.next_cursor, Some(64))
            .unwrap();
        assert_eq!(p2.events.len(), 6);
        assert_eq!(p2.events.first().unwrap().seq, 65);
        assert_eq!(p2.events.last().unwrap().seq, 70);
        assert_eq!(
            server
                .operator_status_view(JobRef(target_tid), 71, None)
                .unwrap_err()
                .0,
            "invalid_cursor"
        );

        // Shut down server + release SQLite store handle (letting any exiting supervisor drop its
        // Arc<OperatorStore> and DesktopClaim) and reopen directly from disk to verify cold restart!
        server.cancellation_token().cancel();
        let _ = server.0.operator_store.lock().unwrap().take();
        drop(server);
        let mut reopened = None;
        for _ in 0..100 {
            match crate::daemon::operator_store::OperatorStore::open_for_config_dir(dir.path()) {
                Ok(s) => {
                    reopened = Some(s);
                    break;
                }
                Err(e) if e.code == "store_locked" => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(e) => panic!("unexpected reopen error: {e}"),
            }
        }
        let reopened = reopened.expect("store must unlock cleanly after daemon shutdown");
        let after_restart = reopened
            .load_task_view(target_tid, 65, None)
            .unwrap()
            .unwrap();
        assert_eq!(after_restart.last_seq, 70);
        assert_eq!(
            after_restart.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![66, 67, 68, 69, 70]
        );
    }

    #[tokio::test]
    async fn h2_queued_write_invalidated_on_domain_epoch_change_and_paused_human_needs_no_reply_to() {
        let gate_a = Arc::new(tokio::sync::Notify::new());
        let gate_a_r = Arc::clone(&gate_a);
        let gate_p = Arc::new(tokio::sync::Notify::new());
        let gate_p_r = Arc::clone(&gate_p);
        let b_executed = Arc::new(AtomicU64::new(0));
        let b_exec_r = Arc::clone(&b_executed);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let cancel = ctx.cancel.clone();
            let reason = ctx.cancel_reason.clone();
            let ga = Arc::clone(&gate_a_r);
            let gp = Arc::clone(&gate_p_r);
            let be = Arc::clone(&b_exec_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if goal == "HOLD_E1" {
                        ga.notified().await;
                        return completed_receipt(tid, 0, "done E1");
                    }
                    if goal == "QUEUED_WRITE_E2" {
                        be.fetch_add(1, Ordering::SeqCst);
                        return completed_receipt(tid, 0, "wrote E2");
                    }
                    if goal == "HOLD_FOR_TAKEOVER" {
                        tokio::select! {
                            _ = gp.notified() => return completed_receipt(tid, 0, "done"),
                            _ = cancel.cancelled() => {
                                let r = reason
                                    .lock()
                                    .unwrap()
                                    .unwrap_or(OperatorCancelReason::HumanTakeover);
                                let mut rec = completed_receipt(tid, 0, "human paused");
                                rec.status = r.status();
                                rec.completed = false;
                                rec.verified = false;
                                rec.blocker = Some(OperatorBlocker {
                                    code: r.blocker_code().into(),
                                    detail: "human takeover".into(),
                                    next_step: "resume".into(),
                                    screenshot_path: None,
                                });
                                return rec;
                            }
                        }
                    }
                    if goal == "ASK_USER_QUESTION" {
                        let mut rec = completed_receipt(tid, 0, "confirm payment");
                        rec.status = OperatorStatus::NeedsHuman;
                        rec.completed = false;
                        rec.verified = false;
                        rec.blocker = Some(OperatorBlocker {
                            code: "confirm_payment".into(),
                            detail: "Need user confirmation".into(),
                            next_step: "Reply yes/no".into(),
                            screenshot_path: None,
                        });
                        return rec;
                    }
                    completed_receipt(tid, 0, &goal)
                }),
            })
        })));

        let (_dir, arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Part 1: Queued write turn targeting phone:E2 invalidated when phone:E2 undergoes takeover+release!
        let mut c_a = v2_contract_for_target(
            "phone:E1",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_a.goal = "HOLD_E1".into();
        let a_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_a),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut c_b = v2_contract_for_target(
            "phone:E2",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_b.goal = "QUEUED_WRITE_E2".into();
        let b_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_b),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // Human takes over phone:E2 and hands it back -> phone:E2 control epoch advances!
        arbiter
            .engage_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("E2".into())],
                divekit_contract::ActorOrigin::Human,
                divekit_contract::ControlKind::ManualLock,
                "human",
                Some("brief touch".into()),
            )
            .unwrap();
        arbiter
            .release_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("E2".into())],
                divekit_contract::ActorOrigin::Human,
                None,
            )
            .unwrap();
        gate_a.notify_one();
        let b_view = wait_task_finished(&server, b_ack.task_id).await;
        assert_eq!(b_view.receipt.as_ref().unwrap().status, OperatorStatus::Cancelled);
        assert_eq!(
            b_view.receipt.unwrap().blocker.unwrap().code,
            "write_domain_epoch_changed",
            "H2: queued write must cancel when write domain epoch changed while waiting"
        );
        assert_eq!(b_executed.load(Ordering::SeqCst), 0);

        // Part 2: HumanTakeover -> PausedHuman WITHOUT PendingHumanInput -> follow-up works WITHOUT reply_to!
        let mut c_p = v2_contract_for_target(
            "phone:P2",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_p.goal = "HOLD_FOR_TAKEOVER".into();
        let p_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_p),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        arbiter
            .engage_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("P2".into())],
                divekit_contract::ActorOrigin::Human,
                divekit_contract::ControlKind::ManualLock,
                "human",
                Some("takeover".into()),
            )
            .unwrap();
        let _ = wait_task_finished(&server, p_ack.task_id).await;
        let p_sess = server
            .operator_store()
            .unwrap()
            .load_session(p_ack.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(p_sess.state, OperatorSessionState::PausedHuman);
        assert!(
            p_sess.pending_input.is_none(),
            "H2: PausedHuman from soft takeover must NOT fabricate PendingHumanInput"
        );
        arbiter
            .release_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("P2".into())],
                divekit_contract::ActorOrigin::Human,
                None,
            )
            .unwrap();
        let resume_no_reply_to = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(p_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: None,
                message: Some("continue after takeover".into()),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        assert!(
            matches!(resume_no_reply_to, IpcResponse::OperatorRunV2(_)),
            "H2: resuming PausedHuman without reply_to must succeed, got {resume_no_reply_to:?}"
        );

        // Part 3: Real `AwaitingInput` (agent asked user a question) STILL requires matching `reply_to`!
        let mut c_ask = v2_contract_for_target(
            "phone:P3",
            OperatorMode::ReadOnly,
            OperatorEnginePreference::Byok,
        );
        c_ask.goal = "ASK_USER_QUESTION".into();
        let ask_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_ask),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, ask_ack.task_id).await;
        let ask_sess = server
            .operator_store()
            .unwrap()
            .load_session(ask_ack.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(ask_sess.state, OperatorSessionState::AwaitingInput);
        let pending_id = ask_sess.pending_input.expect("AwaitingInput must carry pending_id").pending_id;

        let missing_reply = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(ask_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: None,
                message: Some("yes".into()),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        assert!(
            matches!(missing_reply, IpcResponse::Error { ref code, .. } if code == "reply_to_required"),
            "real AwaitingInput must still enforce reply_to_required, got {missing_reply:?}"
        );
        let with_reply = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(ask_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: None,
                message: Some("yes".into()),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: Some(pending_id),
                handoff_from: None,
            }))
            .await;
        assert!(
            matches!(with_reply, IpcResponse::OperatorRunV2(_)),
            "matching reply_to must resume AwaitingInput, got {with_reply:?}"
        );
    }

    #[tokio::test]
    async fn r4_01_slow_discovery_coalesces_duplicate_and_never_returns_fake_started_idle() {
        struct SlowDiscoveryRunner {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            fail_resolve: Arc<std::sync::atomic::AtomicBool>,
            prepare_count: Arc<AtomicU64>,
        }
        impl OperatorRunner for SlowDiscoveryRunner {
            fn resolve_resources(
                &self,
                contract: &OperatorTaskContract,
                _config: &AppConfig,
            ) -> futures::future::BoxFuture<
                'static,
                Result<Vec<ResourceReservation>, crate::daemon::operator::OperatorStartError>,
            > {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                let fail = Arc::clone(&self.fail_resolve);
                let mut res = contract.static_resource_reservations();
                Box::pin(async move {
                    entered.notify_waiters();
                    release.notified().await;
                    if fail.load(Ordering::SeqCst) {
                        return Err(crate::daemon::operator::OperatorStartError::new(
                            "target_unavailable",
                            "no online phone for phone:auto",
                        ));
                    }
                    for r in &mut res {
                        if matches!(&r.key, OperatorResourceKey::Phone(s) if s.eq_ignore_ascii_case("auto")) {
                            r.key = OperatorResourceKey::Phone("P9_RESOLVED".into());
                        }
                    }
                    Ok(res)
                })
            }

            fn prepare(
                &self,
                ctx: OperatorRunContext,
            ) -> Result<OperatorPreparedRun, crate::daemon::operator::OperatorStartError> {
                self.prepare_count.fetch_add(1, Ordering::SeqCst);
                let tid = ctx.task_id.0;
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Byok,
                    binding: None,
                    steer_sink: Arc::new(TestSteerSink::new()),
                    effective_timeout_ms: None,
                    run: Box::pin(async move { completed_receipt(tid, 0, "ok") }),
                })
            }
        }

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let fail_resolve = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let prepare_count = Arc::new(AtomicU64::new(0));
        let runner = Arc::new(SlowDiscoveryRunner {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            fail_resolve: Arc::clone(&fail_resolve),
            prepare_count: Arc::clone(&prepare_count),
        });
        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Case 1: Slow `phone:auto` discovery FAILS -> concurrent duplicate B MUST NOT get fake Started/Idle,
        // cross-query status MUST report `submission_pending`, and different payload gets `id_conflict`!
        let sub_fail = Uuid::new_v4();
        let mk_req = |sub: Uuid, goal: &str| {
            let mut c = v2_contract_for_target(
                "phone:auto",
                OperatorMode::ReadOnly,
                OperatorEnginePreference::Byok,
            );
            c.goal = goal.into();
            IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(sub),
                contract: Some(c),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            })
        };

        let s_a = server.clone();
        let h_a = tokio::spawn(async move { s_a.request(mk_req(sub_fail, "discover fail")).await });
        entered.notified().await;

        // Cross-query status while A is still resolving MUST explicitly report pending (never fake Started/Idle)!
        let pending_status = server
            .request(IpcRequest::OperatorControlV2(OperatorControlV2::Status {
                session_id: None,
                task_id: None,
                submission_id: Some(sub_fail),
                active: false,
                after_seq: None,
                limit: None,
            }))
            .await;
        assert!(
            matches!(pending_status, IpcResponse::Error { ref code, .. } if code == "submission_pending"),
            "R4-01: cross-query status during slow discovery must report submission_pending, got {pending_status:?}"
        );

        // Conflicting payload with same submission_id MUST immediately reject with id_conflict!
        let conflict = server.request(mk_req(sub_fail, "DIFFERENT GOAL")).await;
        assert!(
            matches!(conflict, IpcResponse::Error { ref code, .. } if code == "id_conflict"),
            "R4-01: conflicting payload during slow discovery must fail id_conflict, got {conflict:?}"
        );

        // Duplicate retry B joins while A is resolving; release A to fail -> BOTH receive target_unavailable!
        let s_b = server.clone();
        let h_b = tokio::spawn(async move { s_b.request(mk_req(sub_fail, "discover fail")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.notify_waiters();

        let (res_a, res_b) = tokio::join!(h_a, h_b);
        let res_a = res_a.unwrap();
        let res_b = res_b.unwrap();
        assert!(
            matches!(res_a, IpcResponse::Error { ref code, .. } if code == "target_unavailable"),
            "R4-01: A must fail target_unavailable, got {res_a:?}"
        );
        assert!(
            matches!(res_b, IpcResponse::Error { ref code, .. } if code == "target_unavailable"),
            "R4-01: B must coalesce onto A's target_unavailable (NEVER fake Started/Idle), got {res_b:?}"
        );
        assert_eq!(prepare_count.load(Ordering::SeqCst), 0);

        // Case 2: Slow discovery SUCCEEDS -> BOTH A and B receive the EXACT SAME single (session_id, task_id)!
        fail_resolve.store(false, Ordering::SeqCst);
        let sub_ok = Uuid::new_v4();
        let s_a2 = server.clone();
        let h_a2 = tokio::spawn(async move { s_a2.request(mk_req(sub_ok, "discover ok")).await });
        entered.notified().await;
        let s_b2 = server.clone();
        let h_b2 = tokio::spawn(async move { s_b2.request(mk_req(sub_ok, "discover ok")).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.notify_waiters();

        let (ra2, rb2) = tokio::join!(h_a2, h_b2);
        let ack_a = match ra2.unwrap() {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected ack for A2, got {other:?}"),
        };
        let ack_b = match rb2.unwrap() {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("expected ack for B2, got {other:?}"),
        };
        assert_eq!(ack_a.session_id, ack_b.session_id);
        assert_eq!(ack_a.task_id, ack_b.task_id);
        assert_eq!(ack_a.disposition, SubmissionDisposition::Started);
        assert_eq!(ack_b.disposition, SubmissionDisposition::Started);
        assert_eq!(ack_a.delivery, SubmissionDelivery::Applied);
        assert_eq!(ack_b.delivery, SubmissionDelivery::Applied);
        assert_eq!(prepare_count.load(Ordering::SeqCst), 1);
        let _ = wait_task_finished(&server, ack_a.task_id).await;
    }

    async fn submit_v2_turn(
        server: &DaemonServer,
        session_id: Option<Uuid>,
        contract: OperatorTaskContract,
    ) -> OperatorRunAck {
        match server.request(IpcRequest::OperatorRunV2(OperatorRunRequest {
            session_id,
            task_id: None,
            submission_id: Some(Uuid::new_v4()),
            contract: Some(contract),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
        })).await {
            IpcResponse::OperatorRunV2(ack) => ack,
            other => panic!("expected operator submission, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn r4_02_persistent_receipt_failure_settles_expired_and_frozen_turns() {
        for hang in [false, true] {
            let gate = Arc::new(tokio::sync::Notify::new());
            let release = gate.clone();
            let (runs, mut executed) = mpsc::unbounded_channel();
            let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
                let tid = ctx.task_id.0;
                let gate = gate.clone();
                let runs = runs.clone();
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Byok,
                    binding: None,
                    steer_sink: Arc::new(TestSteerSink::new()),
                    effective_timeout_ms: Some(if hang { 1_000 } else { 0 }),
                    run: Box::pin(async move {
                        runs.send(tid).unwrap();
                        gate.notified().await;
                        completed_receipt(tid, 0, "done")
                    }),
                })
            })));
            let (dir, _, server) = operator_test_server_with_arbiter(Some(runner)).await;
            let mut contract = v2_contract_for_target(
                "phone:queue", OperatorMode::Execute, OperatorEnginePreference::Byok,
            );
            let a = submit_v2_turn(&server, None, contract.clone()).await;
            assert_eq!(executed.recv().await, Some(a.task_id));
            contract.budget = Some(crate::daemon::operator::OperatorBudget {
                timeout_ms: Some(1_000), max_cost_micro_usd: None,
            });
            let b = submit_v2_turn(&server, Some(a.session_id), contract).await;
            assert_eq!(b.disposition, SubmissionDisposition::Queued);
            let db = rusqlite::Connection::open(dir.path().join("run/operator/index.sqlite3")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER fail_receipts BEFORE UPDATE OF receipt_json ON turns
                 BEGIN SELECT RAISE(ABORT, 'receipt column unavailable'); END;",
            ).unwrap();
            if hang {
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::task::yield_now().await;
                tokio::time::advance(OPERATOR_CLEANUP_GRACE + Duration::from_secs(1)).await;
            } else {
                assert_eq!(db.execute(
                    "UPDATE queued_turns SET created_at_ms = created_at_ms - 1000 WHERE task_id = ?1",
                    [b.task_id.to_string()],
                ).unwrap(), 1);
                release.notify_one();
            }
            let store = server.operator_store().unwrap();
            for (tid, code) in [
                (b.task_id, if hang { "settlement_persist_failed" } else { "timeout" }),
                (a.task_id, if hang { "cleanup_unconfirmed" } else { "settlement_persist_failed" }),
            ] {
                let response = server.request(IpcRequest::OperatorControlV2(OperatorControlV2::Wait {
                    tasks: vec![tid], wait_ms: 2_000,
                })).await;
                let IpcResponse::OperatorControlV2(OperatorControlV2Response::Wait(w)) = response else {
                    panic!("unexpected wait result {response:?}");
                };
                assert!(!w.timed_out && w.pending.is_empty(), "{tid} hung: {w:?}");
                assert_eq!(w.ready.len(), 1);
                assert_eq!(w.ready[0].state, TaskState::Finished);
                let receipt = w.ready[0].receipt.as_ref().unwrap();
                assert_eq!(receipt.task_id, tid);
                assert_eq!(receipt.blocker.as_ref().unwrap().code, code);
                assert!(!store.is_task_queued(tid).unwrap());
                let durable: String = db.query_row(
                    "SELECT m.value FROM turns t JOIN meta m ON m.key = 'fallback_receipt:' || t.task_id
                     WHERE t.task_id = ?1 AND t.state = 'finished' AND t.receipt_json IS NULL",
                    [tid.to_string()],
                    |row| row.get(0),
                ).unwrap();
                assert_eq!(&serde_json::from_str::<OperatorReceipt>(&durable).unwrap(), receipt);
                for view in [
                    server.operator_status_view(JobRef(tid), 0, None).unwrap(),
                    store.load_task_view(tid, 0, None).unwrap().unwrap(),
                ] {
                    assert_eq!(view.state, TaskState::Finished);
                    assert_eq!(view.receipt.as_ref(), Some(receipt));
                }
            }
            assert!(store.load_session(a.session_id).unwrap().unwrap().active_task_id.is_none());
            assert!(executed.try_recv().is_err(), "no replay or queued execution");
            release.notify_one();
        }
    }

    #[tokio::test]
    async fn r4_02_turns_receipt_update_failure_is_consistent_across_hot_cold_wait_and_drains_queue() {
        let gate_t1 = Arc::new(tokio::sync::Notify::new());
        let gate_t1_r = Arc::clone(&gate_t1);
        let t1_execs = Arc::new(AtomicU64::new(0));
        let t1_execs_r = Arc::clone(&t1_execs);
        let t2_execs = Arc::new(AtomicU64::new(0));
        let t2_execs_r = Arc::clone(&t2_execs);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let g1 = Arc::clone(&gate_t1_r);
            let c1 = Arc::clone(&t1_execs_r);
            let c2 = Arc::clone(&t2_execs_r);
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if goal == "T1_PERSIST_FAIL" {
                        c1.fetch_add(1, Ordering::SeqCst);
                        g1.notified().await;
                        let mut rec = completed_receipt(tid, 0, "executed 1 real click on T1");
                        rec.actions_planned = 1;
                        rec.actions_executed = 1;
                        rec.action_deliveries.push(
                            crate::daemon::operator::ActionDeliveryRecord {
                                call_id: "click#1".into(),
                                action_index: 0,
                                target: "phone:R402U".into(),
                                delivery: crate::daemon::operator::ActionDeliveryStatus::DeliveredVerified,
                                retry: crate::daemon::operator::ActionRetrySafety::Unsafe,
                                next: None,
                                detail: Some("real click applied".into()),
                            },
                        );
                        return rec;
                    }
                    if goal == "T2_QUEUED_FOLLOWUP" {
                        c2.fetch_add(1, Ordering::SeqCst);
                    }
                    completed_receipt(tid, 0, &goal)
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let mut c1 = v2_contract_for_target(
            "phone:R402U",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c1.goal = "T1_PERSIST_FAIL".into();
        let ack1 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut c2 = v2_contract_for_target(
            "phone:R402U",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c2.goal = "T2_QUEUED_FOLLOWUP".into();
        let ack2 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(ack1.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };

        // Install the exact SQLite trigger from R4-02 review: abort `BEFORE UPDATE OF receipt_json ON turns`!
        let db_path = dir.path().join("run").join("operator").join("index.sqlite3");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let trigger_sql = format!(
                "CREATE TRIGGER fail_turns_receipt_update \
                 BEFORE UPDATE OF receipt_json ON turns \
                 WHEN NEW.task_id = '{}' \
                 BEGIN SELECT RAISE(ABORT, 'simulated turns.receipt_json write failure'); END;",
                ack1.task_id
            );
            conn.execute_batch(&trigger_sql).unwrap();
        }

        // Let T1 finish -> triggers settlement persistence failure!
        gate_t1.notify_one();

        // 1. `wait` MUST return immediately with `Finished` + `settlement_persist_failed` (NEVER stuck Running)!
        let wait_resp = server
            .request(IpcRequest::OperatorControlV2(OperatorControlV2::Wait {
                tasks: vec![ack1.task_id],
                wait_ms: 2_000,
            }))
            .await;
        let wait_entry = match wait_resp {
            IpcResponse::OperatorControlV2(OperatorControlV2Response::Wait(w)) => {
                assert!(!w.timed_out, "R4-02: wait must not hang on turns.receipt_json failure");
                assert_eq!(w.ready.len(), 1);
                w.ready.into_iter().next().unwrap()
            }
            other => panic!("expected Wait response, got {other:?}"),
        };
        assert_eq!(wait_entry.state, TaskState::Finished);
        let wait_rec = wait_entry.receipt.expect("wait must carry failure receipt");
        assert_eq!(wait_rec.status, OperatorStatus::Failed);
        assert_eq!(
            wait_rec.blocker.as_ref().unwrap().code,
            "settlement_persist_failed"
        );
        assert_eq!(
            wait_rec.actions_executed, 1,
            "R4-02: must preserve actual executed action facts"
        );
        assert_eq!(wait_rec.action_deliveries.len(), 1);

        // 2. Queued T2 MUST have been auto-dequeued and completed, while T1 executed ONLY ONCE!
        let t2_view = wait_task_finished(&server, ack2.task_id).await;
        assert_eq!(t2_view.receipt.unwrap().status, OperatorStatus::Completed);
        assert_eq!(t1_execs.load(Ordering::SeqCst), 1, "T1 must never auto-replay");
        assert_eq!(t2_execs.load(Ordering::SeqCst), 1, "T2 must not be stranded");

        // 3. Hot query AND Cold SQLite query BOTH agree on Finished + settlement_persist_failed + actions_executed=1!
        let hot = server
            .operator_status_view(JobRef(ack1.task_id), 0, None)
            .unwrap();
        let cold = server
            .operator_store()
            .unwrap()
            .load_task_view(ack1.task_id, 0, None)
            .unwrap()
            .unwrap();
        assert_eq!(hot.state, TaskState::Finished);
        assert_eq!(cold.state, TaskState::Finished);
        assert_eq!(
            hot.receipt.as_ref().unwrap().blocker.as_ref().unwrap().code,
            "settlement_persist_failed"
        );
        assert_eq!(
            cold.receipt.as_ref().unwrap().blocker.as_ref().unwrap().code,
            "settlement_persist_failed"
        );
        assert_eq!(hot.receipt.as_ref().unwrap().actions_executed, 1);
        assert_eq!(cold.receipt.as_ref().unwrap().actions_executed, 1);
    }

    #[tokio::test]
    async fn r4_05_queued_timeout_honors_engine_precedence_unlimited_zero_and_preserves_template() {
        let gate_hold = Arc::new(tokio::sync::Notify::new());
        let gate_hold_r = Arc::clone(&gate_hold);
        let prepared_goals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let prepared_goals_r = Arc::clone(&prepared_goals);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let g = Arc::clone(&gate_hold_r);
            prepared_goals_r.lock().unwrap().push((goal.clone(), ctx.timeout_ms.clone()));
            let eng = if ctx.contract.requires_skydive() {
                OperatorEngine::Skydive
            } else {
                OperatorEngine::Byok
            };
            let eff = ctx.config.effective_operator_timeout_ms_for_engine(
                eng,
                ctx.contract.budget.as_ref().and_then(|b| b.timeout_ms),
            );
            Ok(OperatorPreparedRun {
                engine: eng,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: Some(eff),
                run: Box::pin(async move {
                    if goal.starts_with("HOLD_") {
                        g.notified().await;
                    }
                    completed_receipt(tid, 0, &goal)
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let db_path = dir.path().join("run").join("operator").join("index.sqlite3");

        // Case 1: SkyDive short (1s), Global long (900s), contract omits timeout, queued 3s -> MUST expire BEFORE prepare (0 Sky connections)!
        {
            let mut cfg = server.0.in_force.lock().unwrap();
            cfg.skydive.timeout_secs = 1;
            cfg.control.operator_timeout_ms = Some(900_000);
        }
        let mut h1 = v2_contract_for_target(
            "phone:R405A",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        h1.goal = "HOLD_CASE1".into();
        let a1 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(h1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut q1_exp = v2_contract_for_target(
            "phone:R405A",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        q1_exp.goal = "SKY_SHORT_EXPIRED".into();
        let q1_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a1.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q1_exp),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut q1_next = v2_contract_for_target(
            "phone:R405A",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        q1_next.goal = "SKY_SHORT_NEXT_SURVIVOR".into();
        q1_next.budget = Some(crate::daemon::operator::OperatorBudget {
            timeout_ms: Some(30_000),
            max_cost_micro_usd: None,
        });
        let q1_next_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a1.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q1_next),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // Backdate q1_exp by 3000ms (> 1s SkyDive budget, < 900s global budget).
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE queued_turns SET created_at_ms = created_at_ms - 3000 WHERE task_id = ?1",
                rusqlite::params![q1_ack.task_id.to_string()],
            )
            .unwrap();
        }
        gate_hold.notify_one();
        let q1_v = wait_task_finished(&server, q1_ack.task_id).await;
        assert_eq!(
            q1_v.receipt.unwrap().blocker.unwrap().code,
            "timeout",
            "R4-05: SkyDive 1s engine budget must expire after 3s wait despite 900s global budget"
        );
        let q1_next_v = wait_task_finished(&server, q1_next_ack.task_id).await;
        assert_eq!(q1_next_v.receipt.unwrap().status, OperatorStatus::Completed);
        assert!(
            !prepared_goals
                .lock()
                .unwrap()
                .iter()
                .any(|(g, _)| g == "SKY_SHORT_EXPIRED"),
            "R4-05: expired SkyDive turn must have 0 prepare/connect calls"
        );

        // Case 2: SkyDive long (30s), Global short (1s), contract omits timeout, queued 3s -> MUST RUN (~27s) and NOT write 27s into session template!
        {
            let mut cfg = server.0.in_force.lock().unwrap();
            cfg.skydive.timeout_secs = 30;
            cfg.control.operator_timeout_ms = Some(1_000);
        }
        let mut h2 = v2_contract_for_target(
            "phone:R405B",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        h2.goal = "HOLD_CASE2".into();
        let a2 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(h2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut q2 = v2_contract_for_target(
            "phone:R405B",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        q2.goal = "SKY_LONG_SURVIVES".into();
        let q2_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a2.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE queued_turns SET created_at_ms = created_at_ms - 3000 WHERE task_id = ?1",
                rusqlite::params![q2_ack.task_id.to_string()],
            )
            .unwrap();
        }
        gate_hold.notify_one();
        let q2_v = wait_task_finished(&server, q2_ack.task_id).await;
        assert_eq!(
            q2_v.receipt.unwrap().status,
            OperatorStatus::Completed,
            "R4-05: SkyDive 30s engine budget must NOT be killed by 1s global budget after 3s wait"
        );
        let remaining = prepared_goals
            .lock()
            .unwrap()
            .iter()
            .find(|(g, _)| g == "SKY_LONG_SURVIVES")
            .and_then(|(_, timeout)| timeout.get().copied())
            .unwrap();
        assert!((1_001..=27_000).contains(&remaining), "unexpected remaining SkyDive budget: {remaining}");
        let sess2 = server
            .operator_store()
            .unwrap()
            .load_session(a2.session_id)
            .unwrap()
            .unwrap();
        assert!(
            sess2.contract_template.budget.is_none(),
            "R4-05: remaining queue budget must NOT be written back into stored session contract_template"
        );

        // Case 3: Final effective timeout == 0 (unlimited) -> survives long queue wait with ctx.timeout_ms == 0!
        {
            let mut cfg = server.0.in_force.lock().unwrap();
            cfg.skydive.timeout_secs = 0;
            cfg.control.operator_timeout_ms = Some(0);
        }
        let mut h3 = v2_contract_for_target(
            "phone:R405C",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        h3.goal = "HOLD_CASE3".into();
        let a3 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(h3),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut q3 = v2_contract_for_target(
            "phone:R405C",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        q3.goal = "UNLIMITED_ZERO".into();
        let q3_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a3.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(q3),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE queued_turns SET created_at_ms = created_at_ms - 60000 WHERE task_id = ?1",
                rusqlite::params![q3_ack.task_id.to_string()],
            )
            .unwrap();
        }
        gate_hold.notify_one();
        let q3_v = wait_task_finished(&server, q3_ack.task_id).await;
        assert_eq!(q3_v.receipt.unwrap().status, OperatorStatus::Completed);
        let (_, t3_ms) = prepared_goals
            .lock()
            .unwrap()
            .iter()
            .find(|(g, _)| g == "UNLIMITED_ZERO")
            .cloned()
            .expect("UNLIMITED_ZERO must run");
        assert_eq!(t3_ms.get(), Some(&0), "R4-05: effective 0 must remain unlimited (0)");
    }

    #[tokio::test]
    async fn d5_remote_alias_queue_uses_resolved_route_for_epoch_reservation_and_cancel() {
        use divekit_contract::{ActorOrigin, ControlKind, DomainArbiter, PhysicalDomainKey};
        const TILE: &str = "remote:vnc:work-alias";
        const ENDPOINT: &str = "vnc:127.0.0.1:5901";
        struct RouteRunner {
            gate: Arc<tokio::sync::Notify>,
            started: mpsc::UnboundedSender<Uuid>,
            route: std::sync::Mutex<String>,
            block_lookup: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        }
        impl OperatorRunner for RouteRunner {
            fn resolve_contract_targets(
                &self, contract: &OperatorTaskContract, _: &AppConfig,
            ) -> BoxFuture<'static, Result<ResolvedContractTargets, OperatorStartError>> {
                let contract = contract.clone();
                let resources = if contract.target_str() == Some(TILE) {
                    if let Some(entered) = self.block_lookup.lock().unwrap().take() {
                        return Box::pin(async move {
                            entered.send(()).unwrap();
                            std::future::pending().await
                        });
                    }
                    vec![ResourceReservation {
                        key: OperatorResourceKey::Remote(self.route.lock().unwrap().clone()),
                        access: ResourceAccess::Write,
                    }]
                } else {
                    contract.static_resource_reservations()
                };
                Box::pin(async move { Ok(ResolvedContractTargets { contract, resources }) })
            }

            fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
                let gate = self.gate.clone();
                let tid = ctx.task_id.0;
                if ctx.contract.target_str() == Some(TILE) {
                    assert_eq!(ctx.resolved_resources[0].key, OperatorResourceKey::Remote(ENDPOINT.into()));
                }
                self.started.send(tid).unwrap();
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Byok,
                    binding: None,
                    steer_sink: Arc::new(TestSteerSink::new()),
                    effective_timeout_ms: None,
                    run: Box::pin(async move {
                        tokio::select! {
                            _ = gate.notified() => {},
                            _ = ctx.cancel.cancelled() => {},
                        }
                        completed_receipt(tid, 0, "done")
                    }),
                })
            }
        }
        let (started, mut starts) = mpsc::unbounded_channel();
        let runner = Arc::new(RouteRunner {
            gate: Arc::new(tokio::sync::Notify::new()),
            started,
            route: std::sync::Mutex::new(ENDPOINT.into()),
            block_lookup: std::sync::Mutex::new(None),
        });
        let (_dir, arbiter, server) = operator_test_server_with_arbiter(Some(runner.clone())).await;
        let physical = PhysicalDomainKey::Remote(ENDPOINT.into());
        let alias = PhysicalDomainKey::Remote("vnc:work-alias".into());
        let contract = |target| v2_contract_for_target(target, OperatorMode::Execute, OperatorEnginePreference::Byok);
        let takeover = |key| {
            let domains = [key];
            arbiter.engage_takeover(&domains, ActorOrigin::Human, ControlKind::ManualLock, "user", None).unwrap();
            arbiter.release_takeover(&domains, ActorOrigin::Human, None).unwrap();
        };
        let a = submit_v2_turn(&server, None, contract("local:desktop")).await;
        assert_eq!(starts.try_recv().unwrap(), a.task_id);
        let stale = submit_v2_turn(&server, Some(a.session_id), contract(TILE)).await;
        assert_eq!(stale.resources[0].key.to_physical_domain_key(), physical);
        let store = server.operator_store().unwrap();
        let saved = store.load_turn(stale.task_id).unwrap().unwrap();
        assert_eq!(saved.resources, stale.resources);
        assert_eq!(pin_contract_targets_from_resources(&saved.contract, &saved.resources).target_str(), Some(TILE));
        takeover(physical.clone());
        let fresh = submit_v2_turn(&server, Some(a.session_id), contract(TILE)).await;
        takeover(alias.clone());
        runner.gate.notify_one();
        let view = wait_task_finished(&server, stale.task_id).await;
        assert_eq!(view.receipt.unwrap().blocker.unwrap().code, "write_domain_epoch_changed");
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), starts.recv()).await.unwrap(), Some(fresh.task_id));
        assert!(arbiter.has_active_write(&physical));
        assert!(!arbiter.has_active_write(&alias));
        let drift = submit_v2_turn(&server, Some(a.session_id), contract(TILE)).await;
        *runner.route.lock().unwrap() = "vnc:127.0.0.1:5902".into();
        runner.gate.notify_one();
        let view = wait_task_finished(&server, drift.task_id).await;
        assert_eq!(view.receipt.unwrap().blocker.unwrap().code, "write_domain_epoch_changed");
        assert!(starts.try_recv().is_err());
        *runner.route.lock().unwrap() = ENDPOINT.into();
        // While the launch lookup is pending only the queued physical binding is available.
        let hold = submit_v2_turn(&server, None, contract("local:desktop")).await;
        assert_eq!(starts.try_recv().unwrap(), hold.task_id);
        let launching = submit_v2_turn(&server, Some(hold.session_id), contract(TILE)).await;
        let (tx, entered) = tokio::sync::oneshot::channel();
        *runner.block_lookup.lock().unwrap() = Some(tx);
        runner.gate.notify_one();
        tokio::time::timeout(Duration::from_secs(2), entered).await.unwrap().unwrap();
        takeover(physical.clone());
        let view = wait_task_finished(&server, launching.task_id).await;
        assert_eq!(view.receipt.unwrap().blocker.unwrap().code, "human_takeover_active");
        assert!(starts.try_recv().is_err());

        let active = submit_v2_turn(&server, None, contract(TILE)).await;
        takeover(physical);
        let view = wait_task_finished(&server, active.task_id).await;
        assert_eq!(view.receipt.unwrap().blocker.unwrap().code, "human_takeover_active");
    }

    #[tokio::test]
    async fn r4_08_d5_pins_concrete_hardware_identity_across_template_mosaic_and_queued_epochs() {
        let online_phones: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(vec!["Z_PHONE".into(), "A_PHONE".into()]));
        let auto_choice: Arc<std::sync::Mutex<String>> =
            Arc::new(std::sync::Mutex::new("Z_PHONE".into()));
        let seen_contracts: Arc<std::sync::Mutex<Vec<OperatorTaskContract>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate_local = Arc::new(tokio::sync::Notify::new());
        let queued_b_runs = Arc::new(AtomicU64::new(0));

        struct HardwarePinRunner {
            online_phones: Arc<std::sync::Mutex<Vec<String>>>,
            auto_choice: Arc<std::sync::Mutex<String>>,
            seen_contracts: Arc<std::sync::Mutex<Vec<OperatorTaskContract>>>,
            gate_local: Arc<tokio::sync::Notify>,
            queued_b_runs: Arc<AtomicU64>,
        }
        impl OperatorRunner for HardwarePinRunner {
            fn resolve_resources(
                &self,
                contract: &OperatorTaskContract,
                _config: &AppConfig,
            ) -> futures::future::BoxFuture<
                'static,
                Result<Vec<ResourceReservation>, crate::daemon::operator::OperatorStartError>,
            > {
                let mut res = contract.static_resource_reservations();
                let online = self.online_phones.lock().unwrap().clone();
                let chosen = self.auto_choice.lock().unwrap().clone();
                Box::pin(async move {
                    for r in &mut res {
                        if let OperatorResourceKey::Phone(ref s) = r.key {
                            if s.eq_ignore_ascii_case("auto") {
                                if !online.contains(&chosen) {
                                    return Err(crate::daemon::operator::OperatorStartError::new(
                                        "target_unavailable",
                                        "no auto phone online",
                                    ));
                                }
                                r.key = OperatorResourceKey::Phone(chosen.clone());
                            } else if !online.contains(s) {
                                return Err(crate::daemon::operator::OperatorStartError::new(
                                    "target_unavailable",
                                    format!("pinned phone '{s}' is offline"),
                                ));
                            }
                        }
                    }
                    Ok(crate::daemon::operator::normalize_resource_reservations(res))
                })
            }

            fn prepare(
                &self,
                ctx: OperatorRunContext,
            ) -> Result<OperatorPreparedRun, crate::daemon::operator::OperatorStartError> {
                let tid = ctx.task_id.0;
                let goal = ctx.contract.goal.clone();
                self.seen_contracts.lock().unwrap().push(ctx.contract.clone());
                let g = Arc::clone(&self.gate_local);
                let qb = Arc::clone(&self.queued_b_runs);
                let eng = if ctx.contract.requires_skydive() {
                    OperatorEngine::Skydive
                } else {
                    OperatorEngine::Byok
                };
                Ok(OperatorPreparedRun {
                    engine: eng,
                    binding: None,
                    steer_sink: Arc::new(TestSteerSink::new()),
                    effective_timeout_ms: None,
                    run: Box::pin(async move {
                        if goal == "HOLD_LOCAL_FOR_QUEUE_AUTO" {
                            g.notified().await;
                        } else if goal == "QUEUED_AUTO_WRITE" {
                            qb.fetch_add(1, Ordering::SeqCst);
                        }
                        completed_receipt(tid, 0, &goal)
                    }),
                })
            }
        }

        let runner = Arc::new(HardwarePinRunner {
            online_phones: Arc::clone(&online_phones),
            auto_choice: Arc::clone(&auto_choice),
            seen_contracts: Arc::clone(&seen_contracts),
            gate_local: Arc::clone(&gate_local),
            queued_b_runs: Arc::clone(&queued_b_runs),
        });
        let (_dir, arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // Part 1: Mixed mosaic `t1 = phone:A_PHONE`, `t2 = phone:auto` (where auto resolves to `Z_PHONE`,
        // alphabetically AFTER `A_PHONE`!). `t2` MUST bind to `phone:Z_PHONE`, NOT `phone:A_PHONE`!
        let mut mixed = v2_contract_for_target(
            "phone:A_PHONE",
            OperatorMode::Execute,
            OperatorEnginePreference::Skydive,
        );
        mixed.target = None;
        mixed.surfaces = Some(crate::daemon::operator::OperatorSurfaces {
            layout: crate::daemon::operator::SurfaceLayoutPreference::Split,
            main: Some("t1".into()),
            tiles: vec![
                crate::daemon::operator::OperatorSurfaceTile {
                    id: "t1".into(),
                    tile_ref: "phone:A_PHONE".into(),
                    mode: crate::daemon::operator::SurfaceTileMode::Direct,
                },
                crate::daemon::operator::OperatorSurfaceTile {
                    id: "t2".into(),
                    tile_ref: "phone:auto".into(),
                    mode: crate::daemon::operator::SurfaceTileMode::Direct,
                },
            ],
        });
        mixed.acceptance_criteria = vec![
            AcceptanceCriterion {
                id: "c1".into(),
                description: "t1 ok".into(),
                tile: Some("t1".into()),
                when: CriterionWhen::Final,
                check: None,
                wait_for: None,
            },
            AcceptanceCriterion {
                id: "c2".into(),
                description: "t2 ok".into(),
                tile: Some("t2".into()),
                when: CriterionWhen::Final,
                check: None,
                wait_for: None,
            },
        ];
        mixed.goal = "MIXED_MOSAIC_AUTO".into();
        let m_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(mixed),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, m_ack.task_id).await;
        let seen_m = seen_contracts.lock().unwrap()[0].clone();
        let tiles = &seen_m.surfaces.as_ref().unwrap().tiles;
        assert_eq!(tiles[0].tile_ref, "phone:A_PHONE");
        assert_eq!(
            tiles[1].tile_ref, "phone:Z_PHONE",
            "R4-08: auto tile must pin to Z_PHONE instead of alphabetical first phone A_PHONE"
        );
        // Stored session template MUST also pin Z_PHONE (never keep `phone:auto`)!
        let stored_m = server
            .operator_store()
            .unwrap()
            .load_session(m_ack.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            stored_m.contract_template.surfaces.as_ref().unwrap().tiles[1].tile_ref,
            "phone:Z_PHONE"
        );
        // Unplug Z_PHONE and leave A_PHONE + B_PHONE online -> lightweight follow-up MUST fail offline, NOT jump to B_PHONE!
        *online_phones.lock().unwrap() = vec!["A_PHONE".into(), "B_PHONE".into()];
        *auto_choice.lock().unwrap() = "B_PHONE".into();
        let followup_offline = server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(m_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: None,
                message: Some("follow up after Z unplugged".into()),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await;
        assert!(
            matches!(followup_offline, IpcResponse::Error { ref code, .. } if code == "target_unavailable"),
            "R4-08: follow-up when pinned phone Z_PHONE is unplugged must fail target_unavailable instead of jumping to B_PHONE, got {followup_offline:?}"
        );

        // Part 2: D5/H2 queued Execute turn targeting `phone:auto` (resolves to B_PHONE) captures B_PHONE's
        // real domain epoch at enqueue time -> takeover+release on B_PHONE MUST cancel the queued write!
        let mut c_loc = v2_contract_for_target(
            "local:desktop",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_loc.goal = "HOLD_LOCAL_FOR_QUEUE_AUTO".into();
        let loc_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_loc),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let mut c_qauto = v2_contract_for_target(
            "phone:auto",
            OperatorMode::Execute,
            OperatorEnginePreference::Byok,
        );
        c_qauto.goal = "QUEUED_AUTO_WRITE".into();
        let qa_ack = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(loc_ack.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_qauto),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        assert!(
            qa_ack
                .resources
                .iter()
                .any(|r| r.key == OperatorResourceKey::Phone("B_PHONE".into())),
            "D5: queued phone:auto must bind real Phone(B_PHONE) at enqueue time, got {:?}",
            qa_ack.resources
        );
        // Take over and release real Phone("B_PHONE") while queued!
        arbiter
            .engage_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("B_PHONE".into())],
                divekit_contract::ActorOrigin::Human,
                divekit_contract::ControlKind::ManualLock,
                "human",
                Some("touching B_PHONE".into()),
            )
            .unwrap();
        arbiter
            .release_takeover(
                &[divekit_contract::PhysicalDomainKey::Phone("B_PHONE".into())],
                divekit_contract::ActorOrigin::Human,
                None,
            )
            .unwrap();
        gate_local.notify_one();
        let qa_view = wait_task_finished(&server, qa_ack.task_id).await;
        assert_eq!(
            qa_view.receipt.unwrap().blocker.unwrap().code,
            "write_domain_epoch_changed",
            "D5/H2: takeover on real Phone(B_PHONE) must invalidate queued phone:auto write"
        );
        assert_eq!(queued_b_runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn r4_09_terminal_wire_and_confirmed_binding_match_across_hot_cold_and_restart() {
        let runner = Arc::new(FnOperatorRunner(Arc::new(|ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let initial_binding = BindingReport {
                requested: crate::daemon::operator::RequestedBinding {
                    engine: OperatorEnginePreference::Byok,
                    provider: Some("openai".into()),
                    model: Some("gpt-5".into()),
                    reasoning_effort: Some("high".into()),
                    context_mode: None,
                },
                resolved: crate::daemon::operator::ResolvedBinding {
                    engine: OperatorEngine::Byok,
                    provider: Some("openai".into()),
                    model: "gpt-5".into(),
                    reasoning_effort: Some("high".into()),
                    source: "explicit".into(),
                },
                wire: crate::daemon::operator::WireBinding::default(),
                confirmed: None,
                adjustments: Vec::new(),
                context_fidelity: crate::daemon::operator::ContextFidelity::None,
            };
            let mut terminal_binding = initial_binding.clone();
            match goal.as_str() {
                "PRE_CONNECT_FAIL" => {
                    // Never connected: wire & confirmed stay empty/None!
                }
                "WIRE_NO_ECHO" => {
                    terminal_binding.wire = crate::daemon::operator::WireBinding {
                        protocol: Some("responses".into()),
                        model: Some("gpt-5".into()),
                        reasoning_effort: Some("high".into()),
                    };
                    terminal_binding.confirmed = None;
                }
                "ALIAS_ECHOED" => {
                    terminal_binding.wire = crate::daemon::operator::WireBinding {
                        protocol: Some("responses".into()),
                        model: Some("gpt-5".into()),
                        reasoning_effort: Some("high".into()),
                    };
                    terminal_binding.confirmed = Some(crate::daemon::operator::ConfirmedBinding {
                        model: Some("gpt-5-2026-04-01".into()),
                        reasoning_effort: Some("high".into()),
                        session_id: Some("srv-resp-42".into()),
                    });
                }
                _ => {}
            }
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: Some(initial_binding),
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    let mut r = completed_receipt(tid, 0, &goal);
                    if goal == "PRE_CONNECT_FAIL" {
                        r.status = OperatorStatus::Failed;
                        r.completed = false;
                        r.verified = false;
                    }
                    r.binding = Some(terminal_binding);
                    r
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let mut ids = Vec::new();
        for goal in ["PRE_CONNECT_FAIL", "WIRE_NO_ECHO", "ALIAS_ECHOED"] {
            let mut c = v2_contract_for_target(
                "phone:R409",
                OperatorMode::Observe,
                OperatorEnginePreference::Byok,
            );
            c.goal = goal.into();
            let ack = match server
                .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                    session_id: None,
                    task_id: None,
                    submission_id: Some(Uuid::new_v4()),
                    contract: Some(c),
                    message: None,
                    delivery_mode: DeliveryMode::Queue,
                    expected_task_id: None,
                    reply_to: None,
                    handoff_from: None,
                }))
                .await
            {
                IpcResponse::OperatorRunV2(a) => a,
                other => panic!("{other:?}"),
            };
            let _ = wait_task_finished(&server, ack.task_id).await;
            ids.push((goal, ack.task_id));
        }

        // Hot vs Cold SQLite comparison BEFORE restart:
        for (goal, tid) in &ids {
            let hot = server.operator_status_view(JobRef(*tid), 0, None).unwrap();
            let cold = server
                .operator_store()
                .unwrap()
                .load_task_view(*tid, 0, None)
                .unwrap()
                .unwrap();
            assert_eq!(
                hot.binding, cold.binding,
                "R4-09 ({goal}): hot and cold TaskView.binding must match exactly"
            );
            let b = hot.binding.as_ref().unwrap();
            match *goal {
                "PRE_CONNECT_FAIL" => {
                    assert!(b.wire.model.is_none());
                    assert!(b.confirmed.is_none());
                }
                "WIRE_NO_ECHO" => {
                    assert_eq!(b.wire.model.as_deref(), Some("gpt-5"));
                    assert!(b.confirmed.is_none());
                }
                "ALIAS_ECHOED" => {
                    assert_eq!(b.wire.model.as_deref(), Some("gpt-5"));
                    assert_eq!(
                        b.confirmed.as_ref().unwrap().model.as_deref(),
                        Some("gpt-5-2026-04-01")
                    );
                    assert_eq!(
                        b.confirmed.as_ref().unwrap().session_id.as_deref(),
                        Some("srv-resp-42")
                    );
                }
                _ => unreachable!(),
            }
        }

        // Cold restart check: reopen store directly from disk and verify identical wire/confirmed!
        server.cancellation_token().cancel();
        let _ = server.0.operator_store.lock().unwrap().take();
        drop(server);
        let mut reopened = None;
        for _ in 0..100 {
            match crate::daemon::operator_store::OperatorStore::open_for_config_dir(dir.path()) {
                Ok(s) => {
                    reopened = Some(s);
                    break;
                }
                Err(e) if e.code == "store_locked" => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(e) => panic!("reopen error: {e}"),
            }
        }
        let reopened = reopened.unwrap();
        let after = reopened.load_task_view(ids[2].1, 0, None).unwrap().unwrap();
        assert_eq!(
            after.binding.as_ref().unwrap().confirmed.as_ref().unwrap().model.as_deref(),
            Some("gpt-5-2026-04-01")
        );
    }

    #[tokio::test]
    async fn r4_16_artifact_insert_failure_clears_unfetchable_ids_and_marks_registered_false() {
        let art_dir = tempfile::tempdir().unwrap();
        let png_path = art_dir.path().join("shot.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nFAKE_PNG_PAYLOAD_R416".to_vec();
        std::fs::write(&png_path, &png_bytes).unwrap();
        let png_path_s = png_path.to_string_lossy().into_owned();

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let path = png_path_s.clone();
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Skydive,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    let mut r = completed_receipt(tid, 0, &goal);
                    r.artifacts.push(crate::daemon::operator::OperatorArtifact {
                        id: "art_shot_1".into(),
                        kind: crate::daemon::operator::ArtifactKind::Screenshot,
                        path,
                        target: "phone:R416".into(),
                    });
                    r.verification_evidence.push(
                        crate::daemon::operator::VerificationEvidence {
                            criterion_id: "c1".into(),
                            target: "phone:R416".into(),
                            kind: crate::daemon::operator::VerificationKind::Visual,
                            result: crate::daemon::operator::VerificationResult::Matched,
                            observed: "frame captured".into(),
                            observation_id: Some("obs-1".into()),
                            at_ms: 1,
                            artifact_id: Some("art_shot_1".into()),
                        },
                    );
                    r.warnings.push(
                        "tile 'P1' (phone:R416) native HD screenshot degraded (native_capture_unavailable); saved source=tile_stream_fallback size=720x1280 captured_at_ms=1 artifact_registered=true".into(),
                    );
                    r
                }),
            })
        })));

        let (dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;
        let db_path = dir.path().join("run").join("operator").join("index.sqlite3");

        // 1. Trigger BEFORE INSERT ON artifacts to fail registration even though PNG exists on disk!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_artifacts_insert
                 BEFORE INSERT ON artifacts
                 BEGIN SELECT RAISE(ABORT, 'simulated artifacts registry failure'); END;",
            )
            .unwrap();
        }
        let mut c1 = v2_contract_for_target(
            "phone:R416",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        c1.goal = "ART_FAIL".into();
        let a1 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let v1 = wait_task_finished(&server, a1.task_id).await;
        let r1 = v1.receipt.unwrap();
        assert!(
            r1.artifacts.is_empty(),
            "R4-16: failed registry INSERT must NOT leave unfetchable ID in receipt.artifacts: {:?}",
            r1.artifacts
        );
        assert!(
            r1.verification_evidence[0].artifact_id.is_none(),
            "R4-16: failed registry INSERT must clear unfetchable verification_evidence.artifact_id"
        );
        assert!(
            !r1.warnings.iter().any(|w| w.contains("artifact_registered=true")),
            "R4-16: must not claim artifact_registered=true after registry INSERT failure: {:?}",
            r1.warnings
        );
        assert!(
            r1.warnings
                .iter()
                .any(|w| w.contains("artifact_registration_failed") && w.contains("artifact_registered=false")),
            "R4-16: must disclose artifact_registration_failed with artifact_registered=false: {:?}",
            r1.warnings
        );

        // 2. Positive control: drop trigger -> artifact registers cleanly and chunk API reads exact PNG bytes!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER fail_artifacts_insert;")
                .unwrap();
        }
        let mut c2 = v2_contract_for_target(
            "phone:R416",
            OperatorMode::Observe,
            OperatorEnginePreference::Skydive,
        );
        c2.goal = "ART_OK".into();
        let a2 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c2),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        // Hold the terminal commit after the runner returns its 15ms receipt. The
        // supervisor must include the settlement wait in both hot and durable views.
        let session = server.operator_session_lock(a2.session_id);
        let guard = session.lock().await;
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(75)).await;
        tokio::time::resume();
        drop(guard);
        let v2 = wait_task_finished(&server, a2.task_id).await;
        let r2 = v2.receipt.unwrap();
        assert!(r2.elapsed_ms >= 75, "settlement missing: {r2:?}");
        let persisted = server.operator_store().unwrap().load_turn(a2.task_id).unwrap().unwrap();
        assert_eq!(persisted.receipt.unwrap().elapsed_ms, r2.elapsed_ms);
        assert_eq!(r2.artifacts.len(), 1);
        assert_eq!(r2.artifacts[0].id, "art_shot_1");
        let chunk_resp = server
            .request(IpcRequest::OperatorControlV2(OperatorControlV2::Artifact {
                task_id: a2.task_id,
                artifact_id: "art_shot_1".into(),
                offset: 0,
                length: None,
            }))
            .await;
        match chunk_resp {
            IpcResponse::OperatorControlV2(OperatorControlV2Response::Artifact(chunk)) => {
                use base64::Engine as _;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&chunk.data_base64)
                    .unwrap();
                assert_eq!(decoded, png_bytes);
            }
            other => panic!("expected Artifact chunk, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn r4_19_byok_same_session_summary_mode_carries_prior_turn_summary_distinct_from_direct_and_new() {
        #[derive(Clone, Debug)]
        struct ObservedCtx {
            goal: String,
            has_journal: bool,
            journal_mode: Option<crate::daemon::operator::OperatorContextMode>,
            handoff_summary: Option<String>,
        }
        let observed: Arc<std::sync::Mutex<Vec<ObservedCtx>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_r = Arc::clone(&observed);

        let runner = Arc::new(FnOperatorRunner(Arc::new(move |ctx| {
            let tid = ctx.task_id.0;
            let goal = ctx.contract.goal.clone();
            let on_journal = ctx.on_journal_bound.clone();
            observed_r.lock().unwrap().push(ObservedCtx {
                goal: goal.clone(),
                has_journal: ctx.resume_journal.is_some(),
                journal_mode: ctx.resume_journal.as_ref().and_then(|j| j.context_mode),
                handoff_summary: ctx.handoff_summary.clone(),
            });
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(TestSteerSink::new()),
                effective_timeout_ms: None,
                run: Box::pin(async move {
                    if goal == "TURN1_SEED"
                        && let Some(cb) = on_journal
                    {
                        cb(std::path::PathBuf::from("byok-session-r419.jsonl"), "jsid-r419".into());
                    }
                    completed_receipt(tid, 0, "SENTINEL_R419_PRIOR_FACT")
                }),
            })
        })));

        let (_dir, _arbiter, server) = operator_test_server_with_arbiter(Some(runner)).await;

        // 1. Seed BYOK session with Turn 1 carrying sentinel summary + bound journal.
        let mut c1 = v2_contract_for_target(
            "phone:R419",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        c1.goal = "TURN1_SEED".into();
        let a1 = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c1),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, a1.task_id).await;

        // 2. Same session + `context_mode: Direct` -> full journal, no handoff_summary.
        let mut c_direct = v2_contract_for_target(
            "phone:R419",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        c_direct.goal = "TURN2_DIRECT".into();
        c_direct.context_mode = Some(crate::daemon::operator::OperatorContextMode::Direct);
        let a_dir = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a1.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_direct),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, a_dir.task_id).await;

        // 3. Same session + `context_mode: Summary` (NO `resume_from`!) -> MUST receive prior turn summary containing SENTINEL_R419_PRIOR_FACT!
        let mut c_summary = v2_contract_for_target(
            "phone:R419",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        c_summary.goal = "TURN3_SUMMARY".into();
        c_summary.context_mode = Some(crate::daemon::operator::OperatorContextMode::Summary);
        let a_sum = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: Some(a1.session_id),
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_summary),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, a_sum.task_id).await;

        // 4. Fresh new session -> neither journal nor summary sentinel!
        let mut c_new = v2_contract_for_target(
            "phone:R419",
            OperatorMode::Observe,
            OperatorEnginePreference::Byok,
        );
        c_new.goal = "TURN4_FRESH_SESSION".into();
        let a_new = match server
            .request(IpcRequest::OperatorRunV2(OperatorRunRequest {
                session_id: None,
                task_id: None,
                submission_id: Some(Uuid::new_v4()),
                contract: Some(c_new),
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
            }))
            .await
        {
            IpcResponse::OperatorRunV2(a) => a,
            other => panic!("{other:?}"),
        };
        let _ = wait_task_finished(&server, a_new.task_id).await;

        let obs = observed.lock().unwrap().clone();
        let direct = obs.iter().find(|o| o.goal == "TURN2_DIRECT").unwrap();
        let summary = obs.iter().find(|o| o.goal == "TURN3_SUMMARY").unwrap();
        let fresh = obs.iter().find(|o| o.goal == "TURN4_FRESH_SESSION").unwrap();

        assert!(direct.has_journal);
        assert_eq!(
            direct.journal_mode,
            Some(crate::daemon::operator::OperatorContextMode::Direct)
        );
        assert!(direct.handoff_summary.is_none());

        assert_eq!(
            summary.journal_mode,
            Some(crate::daemon::operator::OperatorContextMode::Summary)
        );
        assert!(
            summary
                .handoff_summary
                .as_deref()
                .is_some_and(|s| s.contains("SENTINEL_R419_PRIOR_FACT")),
            "R4-19: BYOK same-session context_mode=summary must receive prior turn summary even without resume_from, got {:?}",
            summary.handoff_summary
        );

        assert!(!fresh.has_journal);
        assert!(fresh.handoff_summary.is_none());
    }
}
