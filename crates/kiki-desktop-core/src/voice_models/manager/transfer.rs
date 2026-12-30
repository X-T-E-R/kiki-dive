//! Runs a download job: dependencies, transfer, unpacking, publishing.

use std::fs;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kiki_dive_contract::voice_hub::{
    ArchiveKind, Artifact, DownloadJobPhase, InstalledFileRecord, InstalledPackageReceipt,
    LayoutEntry, ModelCatalogEntry, Origin, PackageOwnership, PackageRef, VerificationLevel,
    VoiceError,
};
use kiki_dive_runtime::models::voice::receipts::{VoiceStoragePaths, load_receipt, write_receipt_atomic};

use super::{VoiceModelManager, now_ms, short_id};
use super::endpoint::{DownloadTargetKind, SourceOverride, sanitize_url_for_summary};
use super::jobs::{JobRuntime, job_id_of, stop_reason_opt, stop_reason_value, wait_for_stop};
use super::plan::ResolvedDep;
use super::super::downloader::{
    HfTransferRequest, ResumableDownload, StopReason, TransferEvent, TransferOutcome,
    download_hf_resumable, download_resumable, extract_archive_safe, extract_gz_file, sha256_file,
};

impl VoiceModelManager {
    /// Restore the `.sync.part` paths owned by this job: in-memory paths from
    /// the same job plus the staging metadata persisted across pause/resume.
    pub(super) fn restore_hf_partials(&self, job: &Arc<JobRuntime>, staging_root: &Path) {
        let persisted = load_hf_partials(staging_root);
        let mut list = job.hf_partial_paths.lock().unwrap();
        list.retain(|path| path.is_file());
        for path in persisted {
            if path.is_file() && !list.contains(&path) {
                list.push(path);
            }
        }
    }

    /// Persist this job's owned `.sync.part` paths into its staging directory
    /// and drop entries whose file is gone. Never scans the shared HF cache.
    fn persist_hf_partials(&self, job: &Arc<JobRuntime>, staging_root: &Path) {
        let paths = {
            let mut list = job.hf_partial_paths.lock().unwrap();
            list.retain(|path| path.is_file());
            list.clone()
        };
        let meta = hf_partials_meta_path(staging_root);
        if paths.is_empty() {
            let _ = fs::remove_file(&meta);
            return;
        }
        let encoded: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        if let Ok(bytes) = serde_json::to_vec(&encoded) {
            if fs::create_dir_all(staging_root).is_ok() {
                let _ = fs::write(&meta, bytes);
            }
        }
    }

    pub(super) fn remove_hf_partials(&self, job: &Arc<JobRuntime>) {
        let mut list = job.hf_partial_paths.lock().unwrap();
        for path in list.drain(..) {
            let _ = fs::remove_file(path);
        }
    }

    // ───────────────────────── cancellation ─────────────────────────
}

impl VoiceModelManager {
    pub(super) fn run_job(
        self,
        job: Arc<JobRuntime>,
        collected: Vec<ResolvedDep>,
        root_pkg: PackageRef,
        runtime_pkg: Option<PackageRef>,
        source_override: SourceOverride,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            self.run_job_inner(job, collected, root_pkg, runtime_pkg, source_override)
                .await;
        })
    }

    async fn run_job_inner(
        self,
        job: Arc<JobRuntime>,
        collected: Vec<ResolvedDep>,
        root_pkg: PackageRef,
        runtime_pkg: Option<PackageRef>,
        source_override: SourceOverride,
    ) {
        let paths = self.inner.paths.clone();
        let config_dir = self.inner.config_dir.clone();
        let root_key = root_pkg.canonical_key();
        let staging_root = self.staging_root(&root_pkg);
        let work_dir = staging_root.join("work");

        let mut self_stop_rx = job.stop.subscribe();
        let mut dep_download_bytes: u64 = 0;

        // 1. Dependencies (post-order: every package's requires precede it).
        let dep_len = collected.len().saturating_sub(1);
        for dep in &collected[..dep_len] {
            if load_receipt(&config_dir, &dep.pkg).is_ok() {
                continue;
            }
            // Reuse an active job for this dependency, or start an internal one.
            let (dep_job, created) = {
                let state = self.inner.jobs.lock().unwrap();
                let existing = state
                    .package_active
                    .get(&dep.pkg.canonical_key())
                    .and_then(|id| state.jobs.get(id).cloned());
                drop(state);
                match existing {
                    Some(existing) => {
                        *existing.refs.lock().unwrap() += 1;
                        let parent_subs = job.subscribers.lock().unwrap().clone();
                        {
                            let mut subs = existing.subscribers.lock().unwrap();
                            for sub in parent_subs {
                                if !subs.iter().any(|s| s.request_id == sub.request_id) {
                                    subs.push(sub);
                                }
                            }
                        }
                        (existing, false)
                    }
                    None => match self.register_internal_dep_job(&job, dep) {
                        Ok(created_dep) => (created_dep, true),
                        Err(err) => {
                            self.finish_failed(&job, err, &staging_root);
                            return;
                        }
                    },
                }
            };
            if created {
                let handle = match tokio::runtime::Handle::try_current() {
                    Ok(h) => h,
                    Err(_) => {
                        let err = VoiceError::new(
                            "invalid_state",
                            "download",
                            "dependency download requires a Tokio runtime",
                            false,
                        );
                        self.finish_failed(&job, err, &staging_root);
                        return;
                    }
                };
                let mgr = self.clone();
                let dep_job_task = dep_job.clone();
                let dep_clone = dep.clone();
                let source = source_override.clone();
                let dep_root = dep_clone.pkg.clone();
                let join = handle.spawn(async move {
                    mgr.run_job(dep_job_task, vec![dep_clone], dep_root, None, source).await;
                });
                *dep_job.task.lock().unwrap() = Some(join);
            }
            // Wait for dependency completion, or for our own stop request.
            let mut dep_rx = dep_job.subscribe_terminal();
            let mut stopped_by_self = false;
            loop {
                if *dep_rx.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = dep_rx.changed() => {}
                    _ = wait_for_stop(&mut self_stop_rx) => {
                        stopped_by_self = true;
                        break;
                    }
                }
            }
            {
                let mut refs = dep_job.refs.lock().unwrap();
                if *refs > 0 {
                    *refs -= 1;
                }
            }
            if stopped_by_self {
                let reason = stop_reason_value(&job.stop);
                if *dep_job.refs.lock().unwrap() == 0 && !dep_job.is_terminal() {
                    match reason {
                        StopReason::Pause => dep_job.stop.request_pause(),
                        _ => dep_job.stop.request_cancel(),
                    }
                }
                self.finish_stopped(&job, reason, &staging_root);
                return;
            }
            let dep_snap = dep_job.snapshot();
            if dep_snap.phase == DownloadJobPhase::Paused {
                self.finish_stopped(&job, StopReason::Pause, &staging_root);
                return;
            }
            if dep_snap.phase != DownloadJobPhase::Installed {
                let detail = dep_snap
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| format!("dependency job ended in {:?}", dep_snap.phase));
                let err = VoiceError::new(
                    "dependency_failed",
                    "download",
                    format!("dependency {} failed: {}", dep.pkg.canonical_key(), detail),
                    false,
                )
                .with_field("requires");
                self.finish_failed(&job, err, &staging_root);
                return;
            }
            dep_download_bytes = dep_download_bytes.saturating_add(dep_snap.received_bytes);
        }

        // If we were paused/cancelled while resolving dependencies.
        if let Some(reason) = stop_reason_opt(&job.stop) {
            self.finish_stopped(&job, reason, &staging_root);
            return;
        }
        {
            let mut snap = job.snapshot.lock().unwrap();
            snap.received_bytes = snap.received_bytes.max(dep_download_bytes);
        }

        // 2. Root package artifact downloads.
        let root_dep = collected.last().cloned();
        let Some(root_dep) = root_dep else {
            let err = VoiceError::new("invalid_input", "download", "empty download plan", false);
            self.finish_failed(&job, err, &staging_root);
            return;
        };
        if root_dep.pkg != root_pkg {
            let err = VoiceError::new("invalid_catalog", "download", "plan root mismatch", false);
            self.finish_failed(&job, err, &staging_root);
            return;
        }
        if let Ok(receipt) = load_receipt(&config_dir, &root_pkg) {
            self.finish_installed_existing(&job, receipt, &staging_root);
            return;
        }

        // Fresh work dir; keep any resumable partial files and restore this
        // job's own HF `.sync.part` ownership persisted in staging metadata.
        let _ = fs::remove_dir_all(&work_dir);
        self.restore_hf_partials(&job, &staging_root);
        let base_received = dep_download_bytes;

        let spec = root_dep.spec.clone();
        let entry = root_dep.entry.clone();
        let mut downloaded: Vec<DownloadedArtifact> = Vec::new();
        let mut artifact_base = base_received;
        let total_for_job = {
            let snap = job.snapshot.lock().unwrap();
            snap.total_bytes
        };

        for (idx, artifact) in spec.sources.iter().enumerate() {
            let slot = artifact_slot(artifact, idx, &spec.sources);
            let partial_path = staging_root.join(format!("{slot}.partial"));
            let targets = match self.build_download_targets(artifact, &source_override) {
                Ok(targets) => targets,
                Err(err) => {
                    self.finish_failed(&job, err, &staging_root);
                    return;
                }
            };
            {
                let mut snap = job.snapshot.lock().unwrap();
                snap.phase = DownloadJobPhase::Downloading;
                snap.artifact_role = artifact.role.clone();
                snap.received_bytes = artifact_base;
            }
            job.emit(true);

            let job_cb = job.clone();
            let base = artifact_base;
            let on_event = move |event: TransferEvent| match event {
                TransferEvent::Started { received, total: _ } => {
                    let mut snap = job_cb.snapshot.lock().unwrap();
                    snap.received_bytes = base.saturating_add(received);
                    if let Some(t) = total_for_job {
                        snap.total_bytes = Some(t);
                    }
                    drop(snap);
                    job_cb.emit(true);
                }
                TransferEvent::Progress {
                    received,
                    total: _,
                    bytes_per_second,
                } => {
                    let mut snap = job_cb.snapshot.lock().unwrap();
                    snap.received_bytes = base.saturating_add(received);
                    snap.bytes_per_second = bytes_per_second;
                    drop(snap);
                    job_cb.emit(false);
                }
                TransferEvent::ResetPrefix { reason, received } => {
                    let mut snap = job_cb.snapshot.lock().unwrap();
                    snap.reset_reason = Some(reason);
                    snap.received_bytes = base.saturating_add(received);
                    snap.bytes_per_second = 0.0;
                    drop(snap);
                    job_cb.emit(true);
                }
                TransferEvent::Verifying => {
                    {
                        let mut snap = job_cb.snapshot.lock().unwrap();
                        snap.phase = DownloadJobPhase::Verifying;
                    }
                    job_cb.emit(true);
                }
            };
            let emit: Arc<dyn Fn(TransferEvent) + Send + Sync> = Arc::new(on_event);
            let mut outcome: Option<TransferOutcome> = None;
            let mut last_error: Option<VoiceError> = None;
            for target in targets {
                if let Some(reason) = stop_reason_opt(&job.stop) {
                    self.finish_stopped(&job, reason, &staging_root);
                    return;
                }
                match target.kind {
                    DownloadTargetKind::Hf {
                        repo,
                        revision,
                        path,
                        endpoint,
                        token,
                    } => {
                        let request = HfTransferRequest {
                            repo: &repo,
                            revision: &revision,
                            filename: &path,
                            cache_dir: &paths.hf_cache_dir,
                            partial_path: &partial_path,
                            endpoint: &endpoint,
                            token: token.as_deref(),
                            expected_size: artifact.bytes,
                            expected_sha256: artifact.sha256.as_deref(),
                            config: &self.inner.hf_config,
                            timeouts: self.inner.timeouts,
                            stop: job.stop.clone(),
                            partial_recorder: Some(&job.hf_partial_paths),
                        };
                        let result = download_hf_resumable(request, emit.clone()).await;
                        self.persist_hf_partials(&job, &staging_root);
                        match result {
                            Ok(TransferOutcome::Stopped { reason, .. }) => {
                                self.finish_stopped(&job, reason, &staging_root);
                                return;
                            }
                            Ok(done) => {
                                outcome = Some(done);
                                break;
                            }
                            Err(err) => {
                                last_error = Some(err);
                                continue;
                            }
                        }
                    }
                    DownloadTargetKind::Http {
                        urls,
                        headers,
                        proxy,
                    } => {
                        let request = ResumableDownload {
                            urls: &urls,
                            headers: &headers,
                            proxy: proxy.as_deref(),
                            partial_path: &partial_path,
                            expected_size: artifact.bytes,
                            expected_sha256: artifact.sha256.as_deref(),
                            stop: job.stop.clone(),
                            timeouts: self.inner.timeouts,
                        };
                        let http_emit = emit.clone();
                        let result = download_resumable(request, move |event| http_emit(event)).await;
                        match result {
                            Ok(TransferOutcome::Stopped { reason, .. }) => {
                                self.finish_stopped(&job, reason, &staging_root);
                                return;
                            }
                            Ok(done) => {
                                outcome = Some(done);
                                break;
                            }
                            Err(err) => {
                                last_error = Some(err);
                                continue;
                            }
                        }
                    }
                }
            }
            let outcome = match outcome {
                Some(done) => done,
                None => {
                    let err = last_error.unwrap_or_else(|| {
                        VoiceError::new("download_failed", "download", "all download sources failed", true)
                    });
                    self.finish_failed(&job, err, &staging_root);
                    return;
                }
            };
            match outcome {
                TransferOutcome::Completed { bytes, sha256, verification } => {
                    artifact_base = artifact_base.saturating_add(bytes);
                    {
                        let mut snap = job.snapshot.lock().unwrap();
                        snap.received_bytes = artifact_base;
                        snap.bytes_per_second = 0.0;
                    }
                    downloaded.push(DownloadedArtifact {
                        artifact: artifact.clone(),
                        partial_path,
                        bytes,
                        sha256,
                        verification,
                    });
                }
                TransferOutcome::Stopped { reason, .. } => {
                    self.finish_stopped(&job, reason, &staging_root);
                    return;
                }
            }
        }

        // 3. Commit under the gate (races with cancel_download are resolved here).
        job.set_phase(DownloadJobPhase::Committing, true);
        let gate = job.commit_gate.lock().await;
        if let Some(reason) = stop_reason_opt(&job.stop) {
            drop(gate);
            self.finish_stopped(&job, reason, &staging_root);
            return;
        }

        let commit_result = self.commit_package(
            &config_dir,
            &paths,
            &entry,
            &root_dep,
            &root_pkg,
            runtime_pkg.as_ref(),
            &downloaded,
            &staging_root,
            &work_dir,
        );
        match commit_result {
            Ok(receipt) => {
                {
                    let mut snap = job.snapshot.lock().unwrap();
                    snap.phase = DownloadJobPhase::Installed;
                    snap.receipt = Some(receipt.clone());
                    snap.can_resume = false;
                    snap.error = None;
                    snap.bytes_per_second = 0.0;
                    snap.received_bytes = snap.total_bytes.unwrap_or(snap.received_bytes);
                }
                // Publish the terminal state before releasing the commit gate so a
                // racing cancel sees Installed and returns the real receipt.
                self.remove_hf_partials(&job);
                drop(gate);
                self.clear_active_job(&job_id_of(&job));
                job.emit(true);
                job.emit_inventory_changed(vec![root_key.clone()], vec![]);
                job.notify_terminal();
            }
            Err(err) => {
                drop(gate);
                self.finish_failed(&job, err, &staging_root);
            }
        }
    }
}

impl VoiceModelManager {
    #[allow(clippy::too_many_arguments)]
    fn commit_package(
        &self,
        config_dir: &Path,
        paths: &VoiceStoragePaths,
        entry: &ModelCatalogEntry,
        root_dep: &ResolvedDep,
        root_pkg: &PackageRef,
        runtime_pkg: Option<&PackageRef>,
        downloaded: &[DownloadedArtifact],
        staging_root: &Path,
        work_dir: &Path,
    ) -> Result<InstalledPackageReceipt, VoiceError> {
        let spec = &root_dep.spec;
        let safe_key = VoiceStoragePaths::safe_package_key(root_pkg);
        // Stage every artifact into the work directory (blocking file work).
        let prepared = prepare_work_dir(work_dir, downloaded, &spec.layout);
        let prepared = match prepared {
            Ok(p) => p,
            Err(err) => {
                let _ = fs::remove_dir_all(work_dir);
                let _ = fs::remove_dir_all(staging_root);
                return Err(err);
            }
        };

        // Publish: move the prepared work dir to the package directory.
        let target = paths.package_dir(root_pkg);
        let backup = paths
            .packages_dir
            .join(format!("{safe_key}.old-{}", short_id()));
        let mut had_backup = false;
        if target.exists() {
            fs::rename(&target, &backup).map_err(|e| {
                let _ = fs::remove_dir_all(work_dir);
                VoiceError::new("io_error", "commit", format!("cannot move existing package aside: {e}"), true)
            })?;
            had_backup = true;
        }
        if let Err(e) = fs::rename(work_dir, &target) {
            if had_backup {
                let _ = fs::rename(&backup, &target);
            }
            let _ = fs::remove_dir_all(work_dir);
            return Err(VoiceError::new(
                "io_error",
                "commit",
                format!("cannot publish package directory: {e}"),
                true,
            ));
        }

        let verification = aggregate_verification(downloaded);
        let total_bytes: u64 = downloaded.iter().map(|d| d.bytes).sum();
        let runtime_ref = runtime_pkg
            .filter(|rt| load_receipt(config_dir, rt).is_ok())
            .cloned();
        let missing_runtime = if spec.runtime_choices.is_empty() {
            false
        } else {
            runtime_ref.is_none()
        };
        let receipt = InstalledPackageReceipt {
            package: root_pkg.clone(),
            engine: entry.engine.clone(),
            kind: entry.kind,
            name: entry.name.clone(),
            ownership: PackageOwnership::Managed,
            verification_level: verification,
            installed_at_ms: now_ms(),
            root_path: target.to_string_lossy().into_owned(),
            total_bytes,
            expanded_bytes: prepared.expanded_bytes,
            files: prepared.files.clone(),
            layout: spec.layout.clone(),
            dependencies: root_dep.deps.clone(),
            runtime_ref,
            missing_runtime,
            source_summary: Some(summarize_sources(&spec.sources)),
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: Some(entry.capabilities.clone()),
        };
        if let Err(e) = write_receipt_atomic(config_dir, &receipt) {
            let _ = fs::remove_dir_all(&target);
            if had_backup {
                let _ = fs::rename(&backup, &target);
            }
            let _ = fs::remove_dir_all(staging_root);
            return Err(VoiceError::new("io_error", "commit", format!("cannot write receipt: {e}"), true));
        }
        if had_backup {
            let _ = fs::remove_dir_all(&backup);
        }
        let _ = fs::remove_dir_all(staging_root);
        Ok(receipt)
    }
}

#[derive(Clone)]
struct DownloadedArtifact {
    artifact: Artifact,
    partial_path: PathBuf,
    bytes: u64,
    sha256: String,
    verification: VerificationLevel,
}

struct PreparedWork {
    files: Vec<InstalledFileRecord>,
    expanded_bytes: u64,
}

fn summarize_sources(sources: &[Artifact]) -> String {
    let Some(first) = sources.first() else {
        return "unknown".to_owned();
    };
    match &first.source {
        Origin::Hf { repo, revision, .. } => format!("hf:{repo}@{revision}"),
        Origin::Release { repo, tag, .. } => format!("github:{repo}@{tag}"),
        Origin::Url { source_ref, .. } => format!("url:{}", sanitize_url_for_summary(source_ref)),
        Origin::Local { source_ref, .. } => format!("local:{source_ref}"),
    }
}

fn artifact_slot(artifact: &Artifact, idx: usize, all: &[Artifact]) -> String {
    let base: String = artifact
        .role
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c.to_ascii_lowercase() } else { '_' })
        .collect();
    let base = if base.is_empty() { format!("artifact{idx}") } else { base };
    let duplicate = all
        .iter()
        .enumerate()
        .filter(|(_, a)| a.role == artifact.role)
        .count()
        > 1;
    if duplicate {
        format!("{base}-{idx}")
    } else {
        base
    }
}

fn aggregate_verification(downloaded: &[DownloadedArtifact]) -> VerificationLevel {
    if downloaded.is_empty() {
        return VerificationLevel::Unverified;
    }
    if downloaded.iter().all(|d| d.verification == VerificationLevel::UpstreamDigest) {
        return VerificationLevel::UpstreamDigest;
    }
    if downloaded.iter().any(|d| d.verification == VerificationLevel::LocalFingerprint) {
        return VerificationLevel::LocalFingerprint;
    }
    VerificationLevel::Unverified
}

fn normalize_rel_path(raw: &str) -> Option<String> {
    let normalized = raw.trim().replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_end_matches('/');
    if normalized.is_empty() {
        return None;
    }
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return None;
        }
    }
    Some(normalized.to_owned())
}

fn rel_to_fs_path(rel: &str) -> PathBuf {
    rel.split('/').fold(PathBuf::new(), |mut acc, seg| {
        acc.push(seg);
        acc
    })
}

fn layout_paths(entry: &LayoutEntry) -> Vec<&str> {
    match entry {
        LayoutEntry::Single(s) => vec![s.as_str()],
        LayoutEntry::Multiple(list) => list.iter().map(String::as_str).collect(),
    }
}

/// Move/extract all downloaded artifacts into `work` and verify layout slots.
fn prepare_work_dir(
    work: &Path,
    downloaded: &[DownloadedArtifact],
    layout: &BTreeMap<String, LayoutEntry>,
) -> Result<PreparedWork, VoiceError> {
    if work.exists() {
        let _ = fs::remove_dir_all(work);
    }
    fs::create_dir_all(work)
        .map_err(|e| VoiceError::new("io_error", "commit", format!("cannot create work dir: {e}"), true))?;

    let mut known_hashes: HashMap<String, (u64, String)> = HashMap::new();
    for item in downloaded {
        let archive = item.artifact.archive;
        let install_as = normalize_rel_path(&item.artifact.install_as).unwrap_or_else(|| ".".to_owned());
        let partial = &item.partial_path;
        if !partial.exists() {
            return Err(VoiceError::new(
                "io_error",
                "commit",
                format!("downloaded artifact '{}' is missing", item.artifact.role),
                true,
            ));
        }
        match archive {
            ArchiveKind::None => {
                let dest = work.join(rel_to_fs_path(&install_as));
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        VoiceError::new("io_error", "commit", format!("mkdir failed: {e}"), true)
                    })?;
                }
                if dest.exists() {
                    let _ = fs::remove_file(&dest);
                }
                fs::rename(partial, &dest).or_else(|_| {
                    fs::copy(partial, &dest).map(|_| ()).and_then(|_| fs::remove_file(partial))
                }).map_err(|e| {
                    VoiceError::new("io_error", "commit", format!("cannot place {install_as}: {e}"), true)
                })?;
                known_hashes.insert(install_as.clone(), (item.bytes, item.sha256.clone()));
            }
            ArchiveKind::Gz => {
                let out_rel = if let Some(stripped) = install_as.strip_suffix(".gz") {
                    stripped.to_owned()
                } else if install_as == "." {
                    format!("{}.out", item.artifact.role)
                } else {
                    install_as.clone()
                };
                let dest = work.join(rel_to_fs_path(&out_rel));
                let written = extract_gz_file(partial, &dest)?;
                let _ = fs::remove_file(partial);
                let sha = sha256_file(&dest)
                    .map_err(|e| VoiceError::new("io_error", "commit", format!("hash failed: {e}"), true))?;
                known_hashes.insert(out_rel, (written, sha));
            }
            kind => {
                let _ = extract_archive_safe(partial, kind, work)?;
                let _ = fs::remove_file(partial);
            }
        }
    }

    // Layout validation: every expected slot file must exist after extraction.
    for (slot, entry) in layout {
        for raw in layout_paths(entry) {
            let Some(rel) = normalize_rel_path(raw) else {
                return Err(VoiceError::new(
                    "missing_layout_file",
                    "commit",
                    format!("layout slot '{slot}' has an unsafe path '{raw}'"),
                    false,
                )
                .with_field(slot.clone()));
            };
            let path = work.join(rel_to_fs_path(&rel));
            if !path.exists() {
                return Err(VoiceError::new(
                    "missing_layout_file",
                    "commit",
                    format!("layout slot '{slot}' expects '{rel}' which is missing after extraction"),
                    false,
                )
                .with_field(slot.clone()));
            }
        }
    }

    // Collect final files with sizes and hashes (reusing known download digests).
    let mut files = Vec::new();
    let mut expanded_bytes: u64 = 0;
    let mut stack = vec![work.to_path_buf()];
    let mut rel_files: Vec<(String, PathBuf, u64)> = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| VoiceError::new("io_error", "commit", format!("read work dir failed: {e}"), true))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let ft = entry.file_type().map_err(|e| {
                VoiceError::new("io_error", "commit", format!("stat failed: {e}"), true)
            })?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(work)
                    .map_err(|_| VoiceError::new("io_error", "commit", "work path escape", false))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                rel_files.push((rel, path, len));
            }
        }
    }
    rel_files.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path, len) in rel_files {
        let (bytes, sha) = match known_hashes.get(&rel) {
            Some((known_bytes, known_sha)) if *known_bytes == len => (*known_bytes, known_sha.clone()),
            _ => {
                let sha = sha256_file(&path)
                    .map_err(|e| VoiceError::new("io_error", "commit", format!("hash failed for {rel}: {e}"), true))?;
                (len, sha)
            }
        };
        expanded_bytes = expanded_bytes.saturating_add(bytes);
        files.push(InstalledFileRecord {
            relative_path: rel,
            bytes,
            sha256: sha,
        });
    }
    Ok(PreparedWork {
        files,
        expanded_bytes,
    })
}

const HF_PARTIALS_META_FILE: &str = "hf-partials.json";

fn hf_partials_meta_path(staging_root: &Path) -> PathBuf {
    staging_root.join(HF_PARTIALS_META_FILE)
}

fn load_hf_partials(staging_root: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fs::read_to_string(hf_partials_meta_path(staging_root)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(&raw)
        .map(|paths| paths.into_iter().map(PathBuf::from).collect())
        .unwrap_or_default()
}

pub(super) fn staging_has_partial(staging_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(staging_root) else {
        return false;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.ends_with(".partial") {
                return true;
            }
        }
    }
    false
}
