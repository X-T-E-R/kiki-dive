//! What a download needs: dependencies, sizes and free space.

use std::collections::HashSet;
use std::path::Path;

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, DownloadPlanResult, ModelCatalogEntry, ModelPackageSpec, PackageRef,
    PlanVoiceDownloadRequest, PlannedArtifactItem, VoiceError,
};
use kiki_dive_runtime::models::voice::receipts::load_receipt;

use super::VoiceModelManager;

// ───────────────────────── internal plan helpers ─────────────────────────

#[derive(Clone)]
pub(super) struct ResolvedDep {
    pub(super) entry: ModelCatalogEntry,
    pub(super) spec: ModelPackageSpec,
    pub(super) pkg: PackageRef,
    pub(super) installed: bool,
    pub(super) deps: Vec<PackageRef>,
}

impl VoiceModelManager {
    fn resolve_package(&self, pkg: &PackageRef) -> Result<(ModelCatalogEntry, ModelPackageSpec), VoiceError> {
        let entry = self.find_entry(&pkg.id).ok_or_else(|| {
            VoiceError::new("not_found", "plan", format!("unknown package '{}'", pkg.id), false).with_field("package")
        })?;
        if let Some(reason) = self.unavailable_reason(&entry) {
            return Err(VoiceError::new("unsupported_platform", "plan", reason, false).with_field("target"));
        }
        if pkg.target != self.inner.target {
            return Err(VoiceError::new(
                "invalid_input",
                "plan",
                format!("这是给 {} 准备的安装包，不能装在这台电脑（{}）上。", pkg.target, self.inner.target),
                false,
            )
            .with_field("target"));
        }
        if entry.revision != pkg.revision {
            return Err(VoiceError::new(
                "not_found",
                "plan",
                format!("revision '{}' of '{}' not found (catalog has '{}')", pkg.revision, pkg.id, entry.revision),
                false,
            )
            .with_field("revision"));
        }
        let spec = entry
            .packages
            .iter()
            .find(|p| p.key == pkg.package_key)
            .cloned()
            .ok_or_else(|| {
                VoiceError::new(
                    "not_found",
                    "plan",
                    format!("package '{}' not found for '{}'", pkg.package_key, pkg.id),
                    false,
                )
                .with_field("packageKey")
            })?;
        Ok((entry, spec))
    }

    fn collect_rec(
        &self,
        pkg: &PackageRef,
        out: &mut Vec<ResolvedDep>,
        visited: &mut HashSet<String>,
    ) -> Result<(), VoiceError> {
        let key = pkg.canonical_key();
        if !visited.insert(key.clone()) {
            return Ok(());
        }
        let (entry, spec) = self.resolve_package(pkg)?;
        let installed = load_receipt(&self.inner.config_dir, pkg).is_ok();
        let mut deps = Vec::new();
        for raw in &spec.requires {
            let dep = PackageRef::parse_canonical_key(raw).ok_or_else(|| {
                VoiceError::new(
                    "invalid_catalog",
                    "plan",
                    format!("invalid dependency key '{raw}' in {key}"),
                    false,
                )
            })?;
            deps.push(dep.clone());
            self.collect_rec(&dep, out, visited)?;
        }
        out.push(ResolvedDep {
            entry,
            spec,
            pkg: pkg.clone(),
            installed,
            deps,
        });
        Ok(())
    }

    pub(super) fn collect_plan_inputs(
        &self,
        package: &PackageRef,
        runtime: Option<&PackageRef>,
    ) -> Result<Vec<ResolvedDep>, VoiceError> {
        let mut visited = HashSet::new();
        let mut collected: Vec<ResolvedDep> = Vec::new();
        if let Some(rt) = runtime {
            let key = rt.canonical_key();
            if !visited.contains(&key) {
                let (entry, _) = self.resolve_package(rt)?;
                if entry.kind != CatalogEntryKind::Runtime {
                    return Err(VoiceError::new(
                        "invalid_input",
                        "plan",
                        format!("runtime '{}' is not a runtime package", rt.id),
                        false,
                    )
                    .with_field("runtime"));
                }
            }
            self.collect_rec(rt, &mut collected, &mut visited)?;
        }
        self.collect_rec(package, &mut collected, &mut visited)?;
        Ok(collected)
    }

    // ───────────────────────── inventory ─────────────────────────
}

impl VoiceModelManager {
    pub fn plan_download(&self, req: &PlanVoiceDownloadRequest) -> Result<DownloadPlanResult, VoiceError> {
        let collected = self.collect_plan_inputs(&req.package, req.runtime.as_ref())?;
        let root = collected
            .last()
            .ok_or_else(|| VoiceError::new("invalid_input", "plan", "empty plan", false))?;
        let root_spec = &root.spec;

        let mut missing = Vec::new();
        let mut reused = Vec::new();
        for dep in &collected {
            for artifact in &dep.spec.sources {
                let expanded = artifact.expanded_bytes.or(artifact.bytes);
                if dep.installed {
                    reused.push(PlannedArtifactItem {
                        package: dep.pkg.clone(),
                        role: artifact.role.clone(),
                        install_as: artifact.install_as.clone(),
                        already_installed: true,
                        download_bytes: artifact.bytes,
                        expanded_bytes: expanded,
                    });
                } else {
                    missing.push(PlannedArtifactItem {
                        package: dep.pkg.clone(),
                        role: artifact.role.clone(),
                        install_as: artifact.install_as.clone(),
                        already_installed: false,
                        download_bytes: artifact.bytes,
                        expanded_bytes: expanded,
                    });
                }
            }
        }
        let (new_download_bytes, expanded_bytes, peak_temp_bytes) = if missing.is_empty() {
            (Some(0), Some(0), Some(0))
        } else {
            let sum_opt = |values: Vec<Option<u64>>| -> Option<u64> {
                let mut total = Some(0u64);
                for v in values {
                    total = match (total, v) {
                        (Some(t), Some(x)) => Some(t.saturating_add(x)),
                        _ => None,
                    };
                }
                total
            };
            let download = sum_opt(missing.iter().map(|i| i.download_bytes).collect());
            let expanded_total = sum_opt(missing.iter().map(|i| i.expanded_bytes).collect());
            let peak = match (download, expanded_total) {
                (Some(d), Some(e)) => Some(d.saturating_add(e)),
                _ => None,
            };
            (download, expanded_total, peak)
        };

        let mut missing_runtime_choices = Vec::new();
        for raw in &root_spec.runtime_choices {
            let Some(choice) = PackageRef::parse_canonical_key(raw) else { continue };
            if req.runtime.as_ref() == Some(&choice) {
                continue;
            }
            if load_receipt(&self.inner.config_dir, &choice).is_ok() {
                continue;
            }
            missing_runtime_choices.push(choice);
        }

        let disk_probe_dir = if self.inner.paths.root.exists() {
            self.inner.paths.root.clone()
        } else {
            self.inner.config_dir.clone()
        };
        let available_disk_bytes = available_disk_bytes(&disk_probe_dir);
        let target_dir = self.inner.paths.package_dir(&req.package).to_string_lossy().into_owned();
        Ok(DownloadPlanResult {
            target_dir,
            missing,
            reused,
            new_download_bytes,
            expanded_bytes,
            peak_temp_bytes,
            available_disk_bytes,
            missing_runtime_choices,
        })
    }
}

pub(super) fn planned_totals(collected: &[ResolvedDep]) -> (Option<u64>, Option<u64>, String) {
    let mut download: Option<u64> = Some(0);
    let mut expanded: Option<u64> = Some(0);
    let mut first_role = String::new();
    let mut any = false;
    for dep in collected {
        if dep.installed {
            continue;
        }
        for a in &dep.spec.sources {
            any = true;
            if first_role.is_empty() {
                first_role = a.role.clone();
            }
            download = match (download, a.bytes) {
                (Some(t), Some(b)) => Some(t.saturating_add(b)),
                _ => None,
            };
            let exp = a.expanded_bytes.or(a.bytes);
            expanded = match (expanded, exp) {
                (Some(t), Some(b)) => Some(t.saturating_add(b)),
                _ => None,
            };
        }
    }
    if !any {
        (Some(0), Some(0), String::new())
    } else {
        (download, expanded, first_role)
    }
}

// ───────────────────────── disk space (Windows FFI) ─────────────────────────

#[cfg(target_os = "windows")]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lpdirectoryname: *const u16,
            lpfreebytesavailabletocaller: *mut u64,
            lptotalnumberofbytes: *mut u64,
            lptotalnumberoffreebytes: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that outlives the call;
    // the out-pointers reference stack locals.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok != 0 {
        Some(available)
    } else {
        None
    }
}

#[cfg(not(target_os = "windows"))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}
