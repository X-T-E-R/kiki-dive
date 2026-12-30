//! Deleting packages and clearing leftovers.

use std::fs;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kiki_dive_contract::voice_hub::{
    CleanupCandidateItem, CleanupItemKind, CleanupVoiceModelsRequest, CleanupVoiceModelsResult,
    DeleteOutcome, DeleteVoiceModelRequest, DeleteVoiceModelResult, InstalledPackageReceipt,
    PackageOwnership, PackageRef, VoiceError,
};
use kiki_dive_runtime::models::voice::receipts::{
    PackageLeaseLock, VoiceStoragePaths, list_installed_receipts, write_receipt_atomic,
};

use super::VoiceModelManager;
use super::files::path_bytes;
use super::jobs::JobRuntime;

impl VoiceModelManager {
    pub fn delete_model(
        &self,
        req: &DeleteVoiceModelRequest,
        active_refs: &[String],
    ) -> Result<DeleteVoiceModelResult, VoiceError> {
        let pkg = &req.package;
        let paths = &self.inner.paths;
        let receipt_path = paths.receipt_path(pkg);
        let raw = fs::read_to_string(&receipt_path).map_err(|_| {
            VoiceError::new("not_found", "delete", format!("installed package not found: {}", pkg.canonical_key()), false)
                .with_field("package")
        })?;
        let mut receipt: InstalledPackageReceipt = serde_json::from_str(&raw).map_err(|e| {
            VoiceError::new("corrupt_receipt", "delete", format!("invalid receipt JSON: {e}"), false)
        })?;

        let mut referenced_by = self.collect_references(pkg, active_refs);
        referenced_by.sort();
        referenced_by.dedup();
        if !referenced_by.is_empty() {
            return Ok(DeleteVoiceModelResult {
                outcome: DeleteOutcome::RetainedByReferences,
                package: pkg.clone(),
                selection_revision: req.expected_selection_revision,
                reclaimed_bytes: 0,
                referenced_by,
                message: Some("它正在使用中，或者其他模型还需要它。".to_owned()),
            });
        }

        if receipt.ownership == PackageOwnership::External {
            let _ = fs::remove_file(&receipt_path);
            return Ok(DeleteVoiceModelResult {
                outcome: DeleteOutcome::Unregistered,
                package: pkg.clone(),
                selection_revision: req.expected_selection_revision,
                reclaimed_bytes: 0,
                referenced_by: vec![],
                message: Some("已从列表移除，原文件没有改动。".to_owned()),
            });
        }

        // Managed package: take the cross-process exclusive lock before touching files.
        match PackageLeaseLock::try_acquire_exclusive(&self.inner.config_dir, pkg) {
            Err(e) => Err(VoiceError::new("io_error", "delete", format!("cannot acquire package lock: {e}"), true)),
            Ok(None) => {
                receipt.pending_cleanup = true;
                let _ = write_receipt_atomic(&self.inner.config_dir, &receipt);
                Ok(DeleteVoiceModelResult {
                    outcome: DeleteOutcome::PendingCleanup,
                    package: pkg.clone(),
                    selection_revision: req.expected_selection_revision,
                    reclaimed_bytes: 0,
                    referenced_by: vec![],
                    message: Some("文件正在使用，已标记为稍后清理。".to_owned()),
                })
            }
            Ok(Some(_lock)) => {
                let root = PathBuf::from(&receipt.root_path);
                if !is_managed_package_root(paths, &root) {
                    return Err(VoiceError::new(
                        "unsafe_path",
                        "delete",
                        "managed package root is outside the packages directory; refusing to delete",
                        false,
                    )
                    .with_field("rootPath"));
                }
                let reclaimed = if root.exists() {
                    let bytes = path_bytes(&root);
                    if let Err(e) = fs::remove_dir_all(&root) {
                        receipt.pending_cleanup = true;
                        let _ = write_receipt_atomic(&self.inner.config_dir, &receipt);
                        return Ok(DeleteVoiceModelResult {
                            outcome: DeleteOutcome::PendingCleanup,
                            package: pkg.clone(),
                            selection_revision: req.expected_selection_revision,
                            reclaimed_bytes: 0,
                            referenced_by: vec![],
                            message: Some(format!("文件没有删掉，已标记为稍后清理：{e}")),
                        });
                    }
                    bytes
                } else {
                    0
                };
                let _ = fs::remove_file(&receipt_path);
                Ok(DeleteVoiceModelResult {
                    outcome: DeleteOutcome::Removed,
                    package: pkg.clone(),
                    selection_revision: req.expected_selection_revision,
                    reclaimed_bytes: reclaimed,
                    referenced_by: vec![],
                    message: None,
                })
            }
        }
    }

    fn collect_references(&self, pkg: &PackageRef, active_refs: &[String]) -> Vec<String> {
        let key = pkg.canonical_key();
        let mut referenced_by: Vec<String> = active_refs.iter().filter(|r| **r == key).cloned().collect();
        referenced_by.extend(self.dependents(pkg).iter().map(PackageRef::canonical_key));
        referenced_by
    }

    /// Installed packages that need `pkg`, and downloads under way that do.
    pub fn dependents(&self, pkg: &PackageRef) -> Vec<PackageRef> {
        let key = pkg.canonical_key();
        let mut out: Vec<PackageRef> = list_installed_receipts(&self.inner.config_dir)
            .into_iter()
            .filter(|receipt| {
                receipt.package != *pkg
                    && (receipt.dependencies.contains(pkg) || receipt.runtime_ref.as_ref() == Some(pkg))
            })
            .map(|receipt| receipt.package)
            .collect();
        let jobs: Vec<Arc<JobRuntime>> = self.inner.jobs.lock().unwrap().jobs.values().cloned().collect();
        for job in jobs {
            if job.is_terminal() {
                continue;
            }
            let package = job.snapshot().package;
            let needs = package == *pkg
                || job.request.lock().unwrap().runtime.as_ref() == Some(pkg)
                || self.find_entry(&package.id).is_some_and(|entry| {
                    entry
                        .packages
                        .iter()
                        .find(|p| p.key == package.package_key)
                        .is_some_and(|spec| spec.requires.contains(&key))
                });
            if needs {
                out.push(package);
            }
        }
        out.sort();
        out.dedup();
        out
    }

    // ───────────────────────── cleanup ─────────────────────────

    pub fn cleanup_voice_models(
        &self,
        req: &CleanupVoiceModelsRequest,
        active_refs: &[String],
    ) -> Result<CleanupVoiceModelsResult, VoiceError> {
        let paths = &self.inner.paths;
        let candidates = self.scan_cleanup_candidates(active_refs);

        let selected: Vec<&CleanupCandidate> = if !req.items.is_empty() {
            let wanted: HashSet<&str> = req.items.iter().map(String::as_str).collect();
            candidates.iter().filter(|c| wanted.contains(c.item.item_id.as_str())).collect()
        } else if req.dry_run {
            candidates.iter().collect()
        } else {
            candidates
                .iter()
                .filter(|c| c.item.kind != CleanupItemKind::ResumablePartial)
                .collect()
        };

        if req.dry_run {
            let items: Vec<CleanupCandidateItem> = selected.iter().map(|c| c.item.clone()).collect();
            let total_candidate_bytes: u64 = items.iter().map(|i| i.bytes).sum();
            return Ok(CleanupVoiceModelsResult {
                dry_run: true,
                items,
                total_candidate_bytes,
                reclaimed_bytes: 0,
            });
        }

        let mut result_items = Vec::new();
        let mut reclaimed: u64 = 0;
        for cand in selected {
            let mut item = cand.item.clone();
            match cand.item.kind {
                CleanupItemKind::PendingDelete => {
                    let Some(pkg) = cand.package.as_ref() else {
                        item.error = Some("missing package reference".to_owned());
                        result_items.push(item);
                        continue;
                    };
                    let mut refs = self.collect_references(pkg, active_refs);
                    refs.sort();
                    refs.dedup();
                    if !refs.is_empty() {
                        item.error = Some(format!("package is still referenced by {}", refs.join(", ")));
                        result_items.push(item);
                        continue;
                    }
                    match PackageLeaseLock::try_acquire_exclusive(&self.inner.config_dir, pkg) {
                        Ok(None) => {
                            item.error = Some("package is in use".to_owned());
                        }
                        Err(e) => {
                            item.error = Some(e.to_string());
                        }
                        Ok(Some(_lock)) => {
                            let root = PathBuf::from(&cand.item.path);
                            if !is_managed_package_root(paths, &root) {
                                item.error = Some("managed package root is outside the packages directory".to_owned());
                            } else {
                                let bytes = if root.exists() { path_bytes(&root) } else { 0 };
                                let remove_result = if root.exists() { fs::remove_dir_all(&root) } else { Ok(()) };
                                match remove_result {
                                    Ok(()) => {
                                        let _ = fs::remove_file(paths.receipt_path(pkg));
                                        item.bytes = bytes;
                                        item.removed = true;
                                        reclaimed = reclaimed.saturating_add(bytes);
                                    }
                                    Err(e) => item.error = Some(format!("remove failed: {e}")),
                                }
                            }
                        }
                    }
                }
                CleanupItemKind::ResumablePartial => {
                    let path = PathBuf::from(&cand.item.path);
                    let meta = super::super::downloader::partial_meta_path(&path);
                    let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            let _ = fs::remove_file(&meta);
                            prune_empty_dirs(path.parent(), &paths.staging_dir);
                            item.bytes = bytes;
                            item.removed = true;
                            reclaimed = reclaimed.saturating_add(bytes);
                        }
                        Err(e) => item.error = Some(format!("remove failed: {e}")),
                    }
                }
                CleanupItemKind::UncommittedStaging | CleanupItemKind::FailedTemp => {
                    let path = PathBuf::from(&cand.item.path);
                    match remove_path(&path) {
                        Ok(()) => {
                            prune_empty_dirs(path.parent(), &paths.staging_dir);
                            item.removed = true;
                            reclaimed = reclaimed.saturating_add(item.bytes);
                        }
                        Err(e) => item.error = Some(format!("remove failed: {e}")),
                    }
                }
                CleanupItemKind::OrphanPackage => {
                    let path = PathBuf::from(&cand.item.path);
                    let bytes = if path.exists() { path_bytes(&path) } else { 0 };
                    match remove_path(&path) {
                        Ok(()) => {
                            item.bytes = bytes;
                            item.removed = true;
                            reclaimed = reclaimed.saturating_add(bytes);
                        }
                        Err(e) => item.error = Some(format!("remove failed: {e}")),
                    }
                }
            }
            result_items.push(item);
        }
        let total_candidate_bytes = result_items.iter().map(|i| i.bytes).sum();
        Ok(CleanupVoiceModelsResult {
            dry_run: false,
            items: result_items,
            total_candidate_bytes,
            reclaimed_bytes: reclaimed,
        })
    }

    fn scan_cleanup_candidates(&self, active_refs: &[String]) -> Vec<CleanupCandidate> {
        let paths = &self.inner.paths;
        let mut out: Vec<CleanupCandidate> = Vec::new();
        let receipts = list_installed_receipts(&self.inner.config_dir);

        // Staging dirs owned by active jobs are left alone.
        let active_staging: HashSet<String> = {
            let state = self.inner.jobs.lock().unwrap();
            let mut set: HashSet<String> = HashSet::new();
            for job in state.jobs.values() {
                if !job.is_terminal() {
                    // package_key is the canonical key; derive its safe dir name.
                    if let Some(pkg) = PackageRef::parse_canonical_key(&job.package_key) {
                        set.insert(VoiceStoragePaths::safe_package_key(&pkg));
                    }
                }
            }
            set
        };

        // 1. Package directories without a receipt (and crash-leftover backups).
        if let Ok(entries) = fs::read_dir(&paths.packages_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir && name.contains(".old-") {
                    out.push(CleanupCandidate {
                        item: CleanupCandidateItem {
                            item_id: format!("failed_temp:{name}"),
                            kind: CleanupItemKind::FailedTemp,
                            path: path.to_string_lossy().into_owned(),
                            bytes: path_bytes(&path),
                            removed: false,
                            error: None,
                        },
                        package: None,
                    });
                } else if is_dir {
                    if !paths.receipts_dir.join(format!("{name}.json")).exists() {
                        out.push(CleanupCandidate {
                            item: CleanupCandidateItem {
                                item_id: format!("orphan_package:{name}"),
                                kind: CleanupItemKind::OrphanPackage,
                                path: path.to_string_lossy().into_owned(),
                                bytes: path_bytes(&path),
                                removed: false,
                                error: None,
                            },
                            package: None,
                        });
                    }
                } else {
                    out.push(CleanupCandidate {
                        item: CleanupCandidateItem {
                            item_id: format!("failed_temp:{name}"),
                            kind: CleanupItemKind::FailedTemp,
                            path: path.to_string_lossy().into_owned(),
                            bytes: path_bytes(&path),
                            removed: false,
                            error: None,
                        },
                        package: None,
                    });
                }
            }
        }

        // 2. Receipts pending cleanup -> PendingDelete (only when unreferenced).
        for receipt in &receipts {
            if !receipt.pending_cleanup {
                continue;
            }
            let mut refs = self.collect_references(&receipt.package, active_refs);
            refs.sort();
            refs.dedup();
            if !refs.is_empty() {
                continue;
            }
            let root = PathBuf::from(&receipt.root_path);
            out.push(CleanupCandidate {
                item: CleanupCandidateItem {
                    item_id: format!("pending_delete:{}", receipt.package.canonical_key()),
                    kind: CleanupItemKind::PendingDelete,
                    path: receipt.root_path.clone(),
                    bytes: if root.exists() { path_bytes(&root) } else { 0 },
                    removed: false,
                    error: None,
                },
                package: Some(receipt.package.clone()),
            });
        }

        // 3. Staging leftovers.
        let staging = &paths.staging_dir;
        if let Ok(entries) = fs::read_dir(staging) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    if active_staging.contains(&name) {
                        continue;
                    }
                    collect_staging_dir(&name, &path, staging, &mut out);
                } else {
                    classify_staging_file(&name, &path, staging, &mut out);
                }
            }
        }

        out.sort_by(|a, b| a.item.item_id.cmp(&b.item.item_id));
        out
    }
}

struct CleanupCandidate {
    item: CleanupCandidateItem,
    package: Option<PackageRef>,
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn prune_empty_dirs(start: Option<&Path>, stop_at: &Path) {
    let mut cur = start;
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn is_managed_package_root(paths: &VoiceStoragePaths, root: &Path) -> bool {
    let normalized = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let packages = std::path::absolute(&paths.packages_dir).unwrap_or_else(|_| paths.packages_dir.clone());
    normalized.parent() == Some(packages.as_path())
}

fn collect_staging_dir(top: &str, dir: &Path, staging: &Path, out: &mut Vec<CleanupCandidate>) {
    let mut partials: Vec<PathBuf> = Vec::new();
    let mut other_files: Vec<(String, PathBuf)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut any_file = false;
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                any_file = true;
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
                if name.ends_with(".partial") {
                    partials.push(path);
                } else {
                    let rel = path
                        .strip_prefix(staging)
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|_| name.clone());
                    other_files.push((rel, path));
                }
            }
        }
    }
    // Files inside a `work` directory that still sits under an active/idle staging
    // folder are uncommitted leftovers (partials are handled separately).
    for (rel, path) in &other_files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let meta_of_partial = name.ends_with(".meta.json")
            && path
                .with_file_name(name.trim_end_matches(".meta.json"))
                .exists();
        if meta_of_partial {
            continue;
        }
        let kind = if name.ends_with(".tmp") || name.ends_with(".meta.json") {
            CleanupItemKind::FailedTemp
        } else {
            CleanupItemKind::UncommittedStaging
        };
        let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        out.push(CleanupCandidate {
            item: CleanupCandidateItem {
                item_id: format!(
                    "{}:{}",
                    match kind {
                        CleanupItemKind::FailedTemp => "failed_temp",
                        _ => "uncommitted_staging",
                    },
                    rel
                ),
                kind,
                path: path.to_string_lossy().into_owned(),
                bytes,
                removed: false,
                error: None,
            },
            package: None,
        });
    }
    for path in &partials {
        let rel = path
            .strip_prefix(staging)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| top.to_owned());
        let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        out.push(CleanupCandidate {
            item: CleanupCandidateItem {
                item_id: format!("resumable_partial:{rel}"),
                kind: CleanupItemKind::ResumablePartial,
                path: path.to_string_lossy().into_owned(),
                bytes,
                removed: false,
                error: None,
            },
            package: None,
        });
    }
    if !any_file {
        out.push(CleanupCandidate {
            item: CleanupCandidateItem {
                item_id: format!("uncommitted_staging:{top}"),
                kind: CleanupItemKind::UncommittedStaging,
                path: dir.to_string_lossy().into_owned(),
                bytes: 0,
                removed: false,
                error: None,
            },
            package: None,
        });
    }
}

fn classify_staging_file(name: &str, path: &Path, staging: &Path, out: &mut Vec<CleanupCandidate>) {
    let rel = path
        .strip_prefix(staging)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| name.to_owned());
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let (kind, id_prefix) = if name.ends_with(".partial") {
        (CleanupItemKind::ResumablePartial, "resumable_partial")
    } else if name.ends_with(".tmp") || name.ends_with(".meta.json") {
        (CleanupItemKind::FailedTemp, "failed_temp")
    } else {
        (CleanupItemKind::UncommittedStaging, "uncommitted_staging")
    };
    out.push(CleanupCandidate {
        item: CleanupCandidateItem {
            item_id: format!("{id_prefix}:{rel}"),
            kind,
            path: path.to_string_lossy().into_owned(),
            bytes,
            removed: false,
            error: None,
        },
        package: None,
    });
}
