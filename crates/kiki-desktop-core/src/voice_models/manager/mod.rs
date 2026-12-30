//! Voice model package manager: inventory, source resolution, download
//! planning/execution, cancellation, local import, deletion and cleanup.
//!
//! Design mirrors Marvis' `sherpa_models/manager.rs` (shared download job +
//! commit gate + subscriber callbacks) and Handy's `managers/model/` download
//! flow (resumable transfer, registry receipts), adapted to the Wave 3
//! `kiki_dive_contract::voice_hub` shapes and `kiki-dive-runtime` receipt/lock primitives.

mod endpoint;
mod files;
mod jobs;
mod plan;
mod remove;
mod resolve;
mod transfer;

pub use jobs::{DownloadObserver, InventoryCallback, JobCallback};

use std::fs;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, DownloadJob, ImportLocalReceipt, ImportLocalVoiceModelRequest,
    ModelCatalogEntry, VoiceError, VoiceHostKind, VoiceInventory, VoiceState,
};
use kiki_dive_runtime::models::voice::probe_host_capabilities;
use kiki_dive_runtime::models::voice::definitions::VoiceDefinitionStore;
use kiki_dive_runtime::models::voice::receipts::{VoiceStoragePaths, list_installed_receipts};
use jobs::JobRuntime;

use super::catalog::{CATALOG_REVISION, ENGINE_AUDIO_CPP, HOST_TARGET, catalog_for};
use super::downloader::{DownloadTimeouts, HfTransferConfig};
use super::importer::import_local_model;

#[derive(Default)]
struct JobsState {
    order: Vec<String>,
    jobs: HashMap<String, Arc<JobRuntime>>,
    request_jobs: HashMap<String, String>,
    package_active: HashMap<String, String>,
}

struct Inner {
    config_dir: PathBuf,
    paths: VoiceStoragePaths,
    target: &'static str,
    jobs: Mutex<JobsState>,
    cancel_gate: tokio::sync::Mutex<()>,
    dyn_entries: Mutex<Vec<ModelCatalogEntry>>,
    timeouts: DownloadTimeouts,
    hf_config: HfTransferConfig,
}

/// Cheaply cloneable, thread-safe voice model manager. Construction performs no
/// network access and loads no model files.
#[derive(Clone)]
pub struct VoiceModelManager {
    inner: Arc<Inner>,
}

impl VoiceModelManager {
    pub fn new(config_dir: PathBuf) -> Self {
        Self::with_download_config(config_dir, DownloadTimeouts::default(), HfTransferConfig::default())
    }

    /// Construct with explicit transport timeouts and Hugging Face transfer
    /// tunables. Any timeout field set to `0` disables that bound.
    pub fn with_download_config(
        config_dir: PathBuf,
        timeouts: DownloadTimeouts,
        hf_config: HfTransferConfig,
    ) -> Self {
        Self::for_target(config_dir, HOST_TARGET, timeouts, hf_config)
    }

    /// Installs for `target` instead of the machine it runs on.
    pub fn for_target(
        config_dir: PathBuf,
        target: &'static str,
        timeouts: DownloadTimeouts,
        hf_config: HfTransferConfig,
    ) -> Self {
        let paths = VoiceStoragePaths::for_config_dir(&config_dir);
        let dyn_entries = load_dynamic_entries(&paths);
        Self {
            inner: Arc::new(Inner {
                config_dir,
                paths,
                target,
                jobs: Mutex::new(JobsState::default()),
                cancel_gate: tokio::sync::Mutex::new(()),
                dyn_entries: Mutex::new(dyn_entries),
                timeouts,
                hf_config,
            }),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.inner.config_dir
    }

    pub fn entries(&self) -> Vec<ModelCatalogEntry> {
        let mut out = catalog_for(self.inner.target).to_vec();
        out.extend(self.inner.dyn_entries.lock().unwrap().iter().cloned());
        out
    }

    fn find_entry(&self, id: &str) -> Option<ModelCatalogEntry> {
        if let Some(entry) = self.inner.dyn_entries.lock().unwrap().iter().find(|e| e.id == id) {
            return Some(entry.clone());
        }
        catalog_for(self.inner.target)
            .iter()
            .find(|e| e.id == id)
            .cloned()
    }

    /// Why `entry` is of no use on this machine; `None` when it is.
    pub fn unavailable_reason(&self, entry: &ModelCatalogEntry) -> Option<String> {
        self.unavailable_reasons(std::slice::from_ref(entry)).pop()?
    }

    /// [`Self::unavailable_reason`] of each of `entries`.
    pub fn unavailable_reasons(&self, entries: &[ModelCatalogEntry]) -> Vec<Option<String>> {
        // Looking for a runtime reads the disk: once will do for all.
        let runtime = std::cell::OnceCell::new();
        let no_runtime = || {
            runtime
                .get_or_init(|| {
                    probe_host_capabilities(&self.inner.config_dir, VoiceHostKind::Embedded)
                        .engine_status
                        .into_iter()
                        .find(|status| status.engine == ENGINE_AUDIO_CPP)?
                        .reason
                })
                .clone()
        };
        entries.iter().map(|entry| self.unavailable_with(entry, no_runtime)).collect()
    }

    fn unavailable_with(
        &self,
        entry: &ModelCatalogEntry,
        no_runtime: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if entry.targets.iter().any(|target| target == self.inner.target) {
            return None;
        }
        let host = match self.inner.target {
            "win-x64" => "Windows x64",
            "win-arm64" => "Windows ARM64",
            "macos-arm64" => "Apple 芯片的 Mac",
            "macos-x64" => "Intel 芯片的 Mac",
            "linux-x64" => "Linux x64",
            "linux-arm64" => "Linux ARM64",
            _ => "这台电脑",
        };
        if entry.engine != ENGINE_AUDIO_CPP {
            return Some(format!("{} 没有{host}的版本。", entry.name));
        }
        if entry.kind == CatalogEntryKind::Runtime {
            return Some(format!("audio.cpp 没有{host}的运行时。"));
        }
        // Models only need a runtime, and the user may have built one.
        no_runtime()
    }

    pub fn list_inventory(&self, state: VoiceState) -> VoiceInventory {
        let installed = list_installed_receipts(&self.inner.config_dir);
        let jobs = self.job_snapshots();
        let store = VoiceDefinitionStore::for_config_dir(&self.inner.config_dir);
        VoiceInventory {
            catalog_revision: CATALOG_REVISION.to_owned(),
            entries: self.entries(),
            installed,
            jobs,
            providers: store.list_provider_summaries(),
            sources: store.list_source_summaries(),
            state,
        }
    }

    fn job_snapshots(&self) -> Vec<DownloadJob> {
        let order = self.inner.jobs.lock().unwrap().order.clone();
        let mut out = Vec::with_capacity(order.len());
        for job_id in order {
            let job = self.inner.jobs.lock().unwrap().jobs.get(&job_id).cloned();
            if let Some(job) = job {
                out.push(job.snapshot());
            }
        }
        out
    }

    pub fn get_job(&self, job_id: &str) -> Option<DownloadJob> {
        self.inner
            .jobs
            .lock()
            .unwrap()
            .jobs
            .get(job_id)
            .map(|j| j.snapshot())
    }

    // ───────────────────────── dynamic entries ─────────────────────────

    fn register_dynamic_entry(&self, entry: ModelCatalogEntry) {
        {
            let mut dyn_entries = self.inner.dyn_entries.lock().unwrap();
            if let Some(existing) = dyn_entries.iter_mut().find(|e| e.id == entry.id) {
                *existing = entry;
            } else {
                dyn_entries.push(entry);
            }
            let snapshot = dyn_entries.clone();
            let paths = self.inner.paths.clone();
            let _ = persist_dynamic_entries(&paths, &snapshot);
        }
    }

    // ───────────────────────── source resolution ─────────────────────────

    // ───────────────────────── local import ─────────────────────────

    pub async fn import_local(&self, req: ImportLocalVoiceModelRequest) -> Result<ImportLocalReceipt, VoiceError> {
        let config_dir = self.inner.config_dir.clone();
        tokio::task::spawn_blocking(move || import_local_model(&config_dir, &req))
            .await
            .map_err(|e| VoiceError::new("io_error", "import", format!("import task failed: {e}"), true))?
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
}

fn dynamic_entries_path(paths: &VoiceStoragePaths) -> PathBuf {
    paths.root.join("resolved_entries.json")
}

fn load_dynamic_entries(paths: &VoiceStoragePaths) -> Vec<ModelCatalogEntry> {
    let Ok(raw) = fs::read_to_string(dynamic_entries_path(paths)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<ModelCatalogEntry>>(&raw).unwrap_or_default()
}

fn persist_dynamic_entries(paths: &VoiceStoragePaths, entries: &[ModelCatalogEntry]) -> std::io::Result<()> {
    paths.ensure_dirs()?;
    let target = dynamic_entries_path(paths);
    let bytes = serde_json::to_vec_pretty(entries).map_err(std::io::Error::other)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&paths.root)?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.persist(&target).map_err(|e| e.error)?;
    Ok(())
}
