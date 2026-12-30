//! Download jobs: what the UI sees of one, and starting, pausing and ending it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use kiki_dive_contract::voice_hub::{
    CancelVoiceDownloadRequest, DownloadJob, DownloadJobPhase, DownloadVoiceModelRequest,
    InstalledPackageReceipt, PackageRef, VoiceError, VoiceInventoryChangedEvent,
};
use kiki_dive_runtime::models::voice::receipts::{VoiceStoragePaths, load_receipt};

use super::{JobsState, VoiceModelManager, short_id};
use super::plan::{ResolvedDep, planned_totals};
use super::super::catalog::CATALOG_REVISION;
use super::super::downloader::{StopFlag, StopReason};
use super::transfer::staging_has_partial;

/// Progress events are coalesced to at most one per this interval; phase
/// changes and terminal states are always emitted immediately.
const PROGRESS_THROTTLE_MS: u64 = 150;

// ───────────────────────── observers ─────────────────────────

pub type JobCallback = Arc<dyn Fn(&DownloadJob) + Send + Sync>;
pub type InventoryCallback = Arc<dyn Fn(&VoiceInventoryChangedEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct DownloadObserver {
    pub on_progress: Option<JobCallback>,
    pub on_inventory_changed: Option<InventoryCallback>,
}

impl DownloadObserver {
    pub fn with_progress(mut self, cb: impl Fn(&DownloadJob) + Send + Sync + 'static) -> Self {
        self.on_progress = Some(Arc::new(cb));
        self
    }
    pub fn with_inventory_changed(mut self, cb: impl Fn(&VoiceInventoryChangedEvent) + Send + Sync + 'static) -> Self {
        self.on_inventory_changed = Some(Arc::new(cb));
        self
    }
}

#[derive(Clone)]
pub(super) struct SubscriberEntry {
    pub(super) request_id: String,
    pub(super) on_progress: Option<JobCallback>,
    pub(super) on_inventory: Option<InventoryCallback>,
}

// ───────────────────────── job runtime ─────────────────────────

#[derive(Clone, Default)]
pub(super) struct JobRequest {
    pub(super) runtime: Option<PackageRef>,
    pub(super) source_ref: Option<String>,
}

pub(super) struct JobRuntime {
    pub(super) job_id: String,
    pub(super) package_key: String,
    pub(super) snapshot: Mutex<DownloadJob>,
    /// What the download was asked for, so a continued one gets the same.
    pub(super) request: Mutex<JobRequest>,
    /// Downloads this one started for packages it needs.
    dependencies: Mutex<Vec<Arc<JobRuntime>>>,
    pub(super) stop: StopFlag,
    pub(super) commit_gate: tokio::sync::Mutex<()>,
    pub(super) subscribers: Mutex<Vec<SubscriberEntry>>,
    pub(super) refs: Mutex<usize>,
    pub(super) terminal_tx: tokio::sync::watch::Sender<bool>,
    pub(super) last_emit: Mutex<Option<Instant>>,
    pub(super) task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// `hf-hub` cache `.sync.part` files created by this job's HF attempts so
    /// cancel/commit cleanup can delete them when resumption is not kept.
    pub(super) hf_partial_paths: Mutex<Vec<PathBuf>>,
}

impl JobRuntime {
    pub(super) fn is_terminal(&self) -> bool {
        self.snapshot.lock().unwrap().phase.is_terminal()
    }

    pub(super) fn snapshot(&self) -> DownloadJob {
        self.snapshot.lock().unwrap().clone()
    }

    pub(super) fn notify_terminal(&self) {
        // Whoever saw it end may have put it back in the queue already.
        if self.is_terminal() {
            self.terminal_tx.send_replace(true);
        }
    }

    pub(super) fn subscribe_terminal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.terminal_tx.subscribe()
    }

    async fn wait_terminal(&self) {
        let mut ended = self.subscribe_terminal();
        while !*ended.borrow() {
            if ended.changed().await.is_err() {
                return;
            }
        }
    }

    pub(super) fn emit(&self, force: bool) {
        let now = Instant::now();
        {
            let mut last = self.last_emit.lock().unwrap();
            let due = force
                || last
                    .as_ref()
                    .map(|t| now.duration_since(*t).as_millis() as u64 >= PROGRESS_THROTTLE_MS)
                    .unwrap_or(true);
            if !due {
                return;
            }
            *last = Some(now);
        }
        let job = {
            let mut snap = self.snapshot.lock().unwrap();
            snap.seq = snap.seq.saturating_add(1);
            snap.clone()
        };
        let subs: Vec<SubscriberEntry> = self.subscribers.lock().unwrap().clone();
        for sub in subs {
            if let Some(cb) = &sub.on_progress {
                cb(&job);
            }
        }
    }

    pub(super) fn emit_inventory_changed(&self, changed_keys: Vec<String>, removed_keys: Vec<String>) {
        let event = VoiceInventoryChangedEvent {
            catalog_revision: CATALOG_REVISION.to_owned(),
            changed_keys,
            removed_keys,
        };
        let subs: Vec<SubscriberEntry> = self.subscribers.lock().unwrap().clone();
        for sub in subs {
            if let Some(cb) = &sub.on_inventory {
                cb(&event);
            }
        }
    }

    pub(super) fn set_phase(&self, phase: DownloadJobPhase, force_emit: bool) {
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.phase = phase;
        }
        self.emit(force_emit);
    }

    fn attach_subscriber(&self, request_id: &str, observer: &DownloadObserver) {
        let mut subs = self.subscribers.lock().unwrap();
        if let Some(existing) = subs.iter_mut().find(|s| s.request_id == request_id) {
            existing.on_progress = observer.on_progress.clone();
            existing.on_inventory = observer.on_inventory_changed.clone();
        } else {
            subs.push(SubscriberEntry {
                request_id: request_id.to_owned(),
                on_progress: observer.on_progress.clone(),
                on_inventory: observer.on_inventory_changed.clone(),
            });
        }
    }
}

impl VoiceModelManager {
    pub fn start_download(
        &self,
        req: DownloadVoiceModelRequest,
        observer: DownloadObserver,
    ) -> Result<DownloadJob, VoiceError> {
        let request_id = if req.request_id.trim().is_empty() {
            format!("req-{}", short_id())
        } else {
            req.request_id.clone()
        };
        // A paused or failed download of the package goes on instead of starting anew.
        let continued = match req.resume_job_id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
            Some(job_id) => {
                let job = self.find_job(job_id, "download", "resumeJobId")?;
                let package = job.snapshot().package;
                if package != req.package {
                    return Err(VoiceError::new(
                        "invalid_input",
                        "download",
                        format!(
                            "job '{job_id}' belongs to {}, not {}",
                            package.canonical_key(),
                            req.package.canonical_key()
                        ),
                        false,
                    )
                    .with_field("resumeJobId"));
                }
                Some(job)
            }
            None => self.unfinished_job(&req.package),
        };
        let mut wanted = continued
            .as_ref()
            .map(|job| job.request.lock().unwrap().clone())
            .unwrap_or_default();
        if req.runtime.is_some() {
            wanted.runtime.clone_from(&req.runtime);
        }
        if req.source_ref.is_some() {
            wanted.source_ref.clone_from(&req.source_ref);
        }
        let source_override = self.resolve_source_override(wanted.source_ref.as_deref())?;

        // Synchronous validation first: errors must surface before any job is created.
        let collected = self.collect_plan_inputs(&req.package, wanted.runtime.as_ref())?;
        let handle = tokio::runtime::Handle::try_current().map_err(|_| {
            VoiceError::new("invalid_state", "download", "start_download must be called from a Tokio runtime", false)
        })?;

        let mut state = self.inner.jobs.lock().unwrap();

        // Same request id re-attaches to its existing job.
        if let Some(job_id) = state.request_jobs.get(&request_id).cloned() {
            if let Some(job) = state.jobs.get(&job_id).cloned() {
                job.attach_subscriber(&request_id, &observer);
                return Ok(job.snapshot());
            }
        }

        if let Some(job) = continued {
            job.attach_subscriber(&request_id, &observer);
            state.request_jobs.insert(request_id, job.job_id.clone());
            let phase = job.snapshot().phase;
            if !phase.is_terminal() || phase == DownloadJobPhase::Installed {
                return Ok(job.snapshot());
            }
            requeue(&mut state, &job, wanted.clone());
            drop(state);
            job.set_phase(DownloadJobPhase::Queued, true);
            let mgr = self.clone();
            let job_clone = job.clone();
            let handle_task = handle.spawn(async move {
                mgr.run_job(job_clone, collected, req.package, wanted.runtime, source_override).await;
            });
            *job.task.lock().unwrap() = Some(handle_task);
            return Ok(job.snapshot());
        }

        // Another active job already owns this package: attach and return it.
        if let Some(job_id) = state.package_active.get(&req.package.canonical_key()).cloned() {
            if let Some(job) = state.jobs.get(&job_id).cloned() {
                job.attach_subscriber(&request_id, &observer);
                state.request_jobs.insert(request_id, job_id);
                return Ok(job.snapshot());
            }
        }

        // Already installed: synthesize a terminal Installed job carrying the receipt.
        if let Ok(receipt) = load_receipt(&self.inner.config_dir, &req.package) {
            let job_id = format!("job-{}", short_id());
            let mut snap = base_snapshot(&job_id, &req.package, "");
            snap.phase = DownloadJobPhase::Installed;
            snap.received_bytes = receipt.total_bytes;
            snap.total_bytes = Some(receipt.total_bytes);
            snap.expanded_bytes = Some(receipt.expanded_bytes);
            snap.can_resume = false;
            snap.receipt = Some(receipt);
            snap.seq = 1;
            let job = Arc::new(JobRuntime {
                job_id: job_id.clone(),
                package_key: req.package.canonical_key(),
                snapshot: Mutex::new(snap.clone()),
                request: Mutex::new(JobRequest::default()),
                stop: StopFlag::new(),
                commit_gate: tokio::sync::Mutex::new(()),
                subscribers: Mutex::new(Vec::new()),
                refs: Mutex::new(0),
                terminal_tx: tokio::sync::watch::channel(true).0,
                last_emit: Mutex::new(None),
                task: Mutex::new(None),
                dependencies: Mutex::new(Vec::new()),
                hf_partial_paths: Mutex::new(Vec::new()),
            });
            job.attach_subscriber(&request_id, &observer);
            state.jobs.insert(job_id.clone(), job);
            state.order.push(job_id.clone());
            state.request_jobs.insert(request_id, job_id);
            return Ok(snap);
        }

        // Fresh job.
        let job_id = format!("job-{}", short_id());
        let (total_download, total_expanded, first_role) = planned_totals(&collected);
        let mut snap = base_snapshot(&job_id, &req.package, &first_role);
        snap.total_bytes = total_download;
        snap.expanded_bytes = total_expanded;
        let job = Arc::new(JobRuntime {
            job_id: job_id.clone(),
            package_key: req.package.canonical_key(),
            snapshot: Mutex::new(snap.clone()),
            request: Mutex::new(wanted.clone()),
            stop: StopFlag::new(),
            commit_gate: tokio::sync::Mutex::new(()),
            subscribers: Mutex::new(Vec::new()),
            refs: Mutex::new(1),
            terminal_tx: tokio::sync::watch::channel(false).0,
            last_emit: Mutex::new(None),
            task: Mutex::new(None),
            dependencies: Mutex::new(Vec::new()),
            hf_partial_paths: Mutex::new(Vec::new()),
        });
        job.attach_subscriber(&request_id, &observer);
        state.jobs.insert(job_id.clone(), job.clone());
        state.order.push(job_id.clone());
        state.request_jobs.insert(request_id, job_id.clone());
        state.package_active.insert(req.package.canonical_key(), job_id);
        drop(state);

        job.set_phase(DownloadJobPhase::Queued, true);
        let mgr = self.clone();
        let job_clone = job.clone();
        let handle_task = handle.spawn(async move {
            mgr.run_job(job_clone, collected, req.package, wanted.runtime, source_override).await;
        });
        *job.task.lock().unwrap() = Some(handle_task);
        Ok(job.snapshot())
    }
}

impl VoiceModelManager {
    fn find_job(&self, job_id: &str, stage: &str, field: &str) -> Result<Arc<JobRuntime>, VoiceError> {
        self.inner.jobs.lock().unwrap().jobs.get(job_id).cloned().ok_or_else(|| {
            VoiceError::new("not_found", stage, format!("download job '{job_id}' not found"), false).with_field(field)
        })
    }

    /// The latest download of `package` that stopped halfway.
    fn unfinished_job(&self, package: &PackageRef) -> Option<Arc<JobRuntime>> {
        let state = self.inner.jobs.lock().unwrap();
        state
            .order
            .iter()
            .rev()
            .filter_map(|id| state.jobs.get(id))
            .find(|job| {
                let snap = job.snapshot.lock().unwrap();
                snap.package == *package
                    && matches!(snap.phase, DownloadJobPhase::Paused | DownloadJobPhase::Failed)
            })
            .cloned()
    }

    /// Stops a download and keeps what it has. [`Self::start_download`] goes on
    /// from there. A download that ended on its own first stays as it ended.
    pub async fn pause_download(&self, job_id: &str) -> Result<DownloadJob, VoiceError> {
        let job = self.find_job(job_id, "pause", "jobId")?;
        if !job.is_terminal() {
            job.stop.request_pause();
            job.wait_terminal().await;
        }
        Ok(job.snapshot())
    }

    /// Ends a download and deletes what it has. Keeping the partial files is a
    /// pause.
    pub async fn cancel_download(&self, req: CancelVoiceDownloadRequest) -> Result<DownloadJob, VoiceError> {
        if req.keep_partial {
            return self.pause_download(&req.job_id).await;
        }
        let job = self.find_job(&req.job_id, "cancel", "jobId")?;
        let _cancel_guard = self.inner.cancel_gate.lock().await;
        let gate = job.commit_gate.lock().await;
        if job.is_terminal() {
            drop(gate);
            self.discard_unfinished(&job);
            return Ok(job.snapshot());
        }
        {
            let mut snap = job.snapshot.lock().unwrap();
            snap.phase = DownloadJobPhase::Cancelling;
        }
        job.emit(true);
        job.stop.request_cancel();
        drop(gate);
        job.wait_terminal().await;
        // It may have paused or failed before it saw the request.
        self.discard_unfinished(&job);
        Ok(job.snapshot())
    }

    /// Deletes what a paused or failed job left and marks it cancelled.
    fn discard_unfinished(&self, job: &Arc<JobRuntime>) {
        let staging_root = {
            let state = self.inner.jobs.lock().unwrap();
            let mut snap = job.snapshot.lock().unwrap();
            if !matches!(snap.phase, DownloadJobPhase::Paused | DownloadJobPhase::Failed) {
                return;
            }
            snap.phase = DownloadJobPhase::Cancelled;
            snap.can_resume = false;
            snap.error = None;
            // Another job for the package may have taken over the partial files.
            state
                .package_active
                .get(&job.package_key)
                .is_none_or(|owner| *owner == job.job_id)
                .then(|| self.staging_root(&snap.package))
        };
        if let Some(staging_root) = staging_root {
            self.restore_hf_partials(job, &staging_root);
            self.remove_hf_partials(job);
            let _ = fs::remove_dir_all(staging_root);
        }
        job.emit(true);
        let dependencies = std::mem::take(&mut *job.dependencies.lock().unwrap());
        for dependency in dependencies {
            self.discard_unfinished(&dependency);
        }
    }

    pub(super) fn staging_root(&self, package: &PackageRef) -> PathBuf {
        self.inner
            .paths
            .staging_dir
            .join(VoiceStoragePaths::safe_package_key(package))
    }

    pub fn pause_all_active_downloads(&self) {
        let jobs: Vec<Arc<JobRuntime>> = self.inner.jobs.lock().unwrap().jobs.values().cloned().collect();
        for job in jobs {
            if !job.is_terminal() {
                job.stop.request_pause();
            }
        }
    }
}

impl VoiceModelManager {
    pub(super) fn register_internal_dep_job(&self, parent: &Arc<JobRuntime>, dep: &ResolvedDep) -> Result<Arc<JobRuntime>, VoiceError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(VoiceError::new(
                "invalid_state",
                "download",
                "start_download must be called from a Tokio runtime",
                false,
            ));
        }
        let request = JobRequest {
            runtime: None,
            source_ref: parent.request.lock().unwrap().source_ref.clone(),
        };
        if let Some(job) = self.unfinished_job(&dep.pkg) {
            requeue(&mut self.inner.jobs.lock().unwrap(), &job, request);
            *job.refs.lock().unwrap() = 1;
            parent.dependencies.lock().unwrap().push(job.clone());
            job.set_phase(DownloadJobPhase::Queued, true);
            return Ok(job);
        }
        let dep_job_id = format!("job-{}", short_id());
        let mut snap = base_snapshot(&dep_job_id, &dep.pkg, "");
        let (td, te, first_role) = planned_totals(std::slice::from_ref(dep));
        snap.artifact_role = first_role;
        snap.total_bytes = td;
        snap.expanded_bytes = te;
        let job = Arc::new(JobRuntime {
            job_id: dep_job_id.clone(),
            package_key: dep.pkg.canonical_key(),
            snapshot: Mutex::new(snap),
            request: Mutex::new(request),
            stop: StopFlag::new(),
            commit_gate: tokio::sync::Mutex::new(()),
            subscribers: Mutex::new(parent.subscribers.lock().unwrap().clone()),
            refs: Mutex::new(1),
            terminal_tx: tokio::sync::watch::channel(false).0,
            last_emit: Mutex::new(None),
            task: Mutex::new(None),
            dependencies: Mutex::new(Vec::new()),
            hf_partial_paths: Mutex::new(Vec::new()),
        });
        let mut state = self.inner.jobs.lock().unwrap();
        state.jobs.insert(dep_job_id.clone(), job.clone());
        state.order.push(dep_job_id.clone());
        state.package_active.entry(dep.pkg.canonical_key()).or_insert(dep_job_id);
        drop(state);
        parent.dependencies.lock().unwrap().push(job.clone());
        job.set_phase(DownloadJobPhase::Queued, true);
        Ok(job)
    }
}

impl VoiceModelManager {
    pub(super) fn finish_stopped(&self, job: &Arc<JobRuntime>, reason: StopReason, staging_root: &Path) {
        let _ = fs::remove_dir_all(staging_root.join("work"));
        let paused = reason == StopReason::Pause;
        if !paused {
            let _ = fs::remove_dir_all(staging_root);
            self.remove_hf_partials(job);
        }
        {
            let mut snap = job.snapshot.lock().unwrap();
            snap.phase = if paused {
                DownloadJobPhase::Paused
            } else {
                DownloadJobPhase::Cancelled
            };
            snap.can_resume = paused;
            snap.bytes_per_second = 0.0;
            snap.error = None;
        }
        self.clear_active_job(&job.job_id);
        job.emit(true);
        job.notify_terminal();
    }

    pub(super) fn finish_failed(&self, job: &Arc<JobRuntime>, error: VoiceError, staging_root: &Path) {
        let _ = fs::remove_dir_all(staging_root.join("work"));
        let non_resumable = matches!(
            error.code.as_str(),
            "checksum_mismatch"
                | "unsafe_archive_path"
                | "unsafe_archive_link"
                | "duplicate_archive_entry"
                | "archive_invalid"
                | "size_mismatch"
                | "missing_layout_file"
                | "invalid_source"
                | "invalid_input"
                | "invalid_catalog"
                | "io_error"
        );
        let hf_partial_present = job.hf_partial_paths.lock().unwrap().iter().any(|p| p.is_file());
        let can_resume = !non_resumable && (staging_has_partial(staging_root) || hf_partial_present);
        if !can_resume {
            let _ = fs::remove_dir_all(staging_root);
            self.remove_hf_partials(job);
        }
        {
            let mut snap = job.snapshot.lock().unwrap();
            snap.phase = DownloadJobPhase::Failed;
            snap.error = Some(error);
            snap.can_resume = can_resume;
            snap.bytes_per_second = 0.0;
        }
        self.clear_active_job(&job.job_id);
        job.emit(true);
        job.notify_terminal();
    }

    pub(super) fn finish_installed_existing(&self, job: &Arc<JobRuntime>, receipt: InstalledPackageReceipt, staging_root: &Path) {
        let _ = fs::remove_dir_all(staging_root);
        self.remove_hf_partials(job);
        {
            let mut snap = job.snapshot.lock().unwrap();
            snap.phase = DownloadJobPhase::Installed;
            snap.received_bytes = receipt.total_bytes;
            snap.total_bytes = Some(receipt.total_bytes);
            snap.expanded_bytes = Some(receipt.expanded_bytes);
            snap.receipt = Some(receipt);
            snap.can_resume = false;
            snap.error = None;
            snap.bytes_per_second = 0.0;
        }
        self.clear_active_job(&job.job_id);
        job.emit(true);
        job.emit_inventory_changed(vec![job.package_key.clone()], vec![]);
        job.notify_terminal();
    }

    pub(super) fn clear_active_job(&self, job_id: &str) {
        let mut state = self.inner.jobs.lock().unwrap();
        let keys: Vec<String> = state
            .package_active
            .iter()
            .filter(|(_, v)| v.as_str() == job_id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            state.package_active.remove(&key);
        }
    }

    // ───────────────────────── local import ─────────────────────────
}

/// Puts a job that stopped halfway back in the queue. The caller runs it.
fn requeue(state: &mut JobsState, job: &Arc<JobRuntime>, request: JobRequest) {
    state
        .package_active
        .insert(job.package_key.clone(), job.job_id.clone());
    job.stop.reset();
    job.terminal_tx.send_replace(false);
    *job.request.lock().unwrap() = request;
    *job.last_emit.lock().unwrap() = None;
    let mut snap = job.snapshot.lock().unwrap();
    snap.phase = DownloadJobPhase::Queued;
    snap.error = None;
    snap.reset_reason = None;
    snap.bytes_per_second = 0.0;
    snap.can_resume = false;
    snap.receipt = None;
}

pub(super) fn job_id_of(job: &JobRuntime) -> String {
    job.job_id.clone()
}

fn base_snapshot(job_id: &str, pkg: &PackageRef, artifact_role: &str) -> DownloadJob {
    DownloadJob {
        job_id: job_id.to_owned(),
        seq: 0,
        package: pkg.clone(),
        artifact_role: artifact_role.to_owned(),
        phase: DownloadJobPhase::Queued,
        received_bytes: 0,
        total_bytes: None,
        expanded_bytes: None,
        bytes_per_second: 0.0,
        can_resume: false,
        reset_reason: None,
        receipt: None,
        error: None,
    }
}

pub(super) fn stop_reason_opt(stop: &StopFlag) -> Option<StopReason> {
    match stop.reason() {
        StopReason::None => None,
        other => Some(other),
    }
}

pub(super) fn stop_reason_value(stop: &StopFlag) -> StopReason {
    stop_reason_opt(stop).unwrap_or(StopReason::Cancel)
}

pub(super) async fn wait_for_stop(rx: &mut tokio::sync::watch::Receiver<StopReason>) {
    loop {
        if *rx.borrow() != StopReason::None {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
