//! What is done to a package, and what there is to do next.

use kiki_dive_contract::voice_hub::{
    CancelVoiceDownloadRequest, CatalogEntryKind, DeleteOutcome, DeleteVoiceModelRequest, DownloadJob,
    DownloadJobPhase, DownloadVoiceModelRequest, PackageRef, VoiceBinding, VoiceInventory, VoiceSlot, VoiceSlotPhase,
    VoiceSlotState,
};
use kiki_desktop_core::DesktopApp;
use nsh_core::prelude::*;

use super::super::{Voice, api, labels};

/// What a download was asked for with, to go on with after it stopped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Asked {
    pub runtime: Option<PackageRef>,
    pub source_ref: Option<String>,
}

/// How a slot uses a package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Used {
    Now,
    /// Chosen, and loaded when it is needed.
    Later,
}

/// What a package is, as far as what can be done with it goes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub installed: bool,
    pub needs_runtime: bool,
    pub pending_cleanup: bool,
    pub needs_relocate: bool,
    /// Its download, or that of the runtime it needs.
    pub job: Option<DownloadJob>,
    pub used: Option<Used>,
    /// Why it cannot be had for this computer.
    pub unavailable: Option<SharedString>,
}

/// The one thing to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Pause,
    /// It stops, or finishes, by itself.
    Wait,
    Resume,
    Repair,
    Use,
    InUse(Used),
    Details,
    Download,
}

impl Status {
    pub fn next(&self, kind: CatalogEntryKind) -> Next {
        if let Some(job) = &self.job {
            match job.phase {
                DownloadJobPhase::Cancelling | DownloadJobPhase::Committing => return Next::Wait,
                phase if !phase.is_terminal() => return Next::Pause,
                DownloadJobPhase::Installed | DownloadJobPhase::Cancelled => {}
                _ if job.can_resume => return Next::Resume,
                _ => {}
            }
        }
        let speech = matches!(kind, CatalogEntryKind::Asr | CatalogEntryKind::Tts);
        match (self.installed, speech) {
            (true, true) if self.needs_relocate || self.pending_cleanup => Next::Details,
            (true, true) if self.needs_runtime => Next::Repair,
            (true, true) => self.used.map_or(Next::Use, Next::InUse),
            (true, false) => Next::Details,
            (false, _) => Next::Download,
        }
    }
}

/// How `state` uses `package`, which the settings have it use.
pub fn used(bound: &VoiceBinding, state: Option<&VoiceSlotState>, package: &PackageRef) -> Option<Used> {
    let is = |binding: &VoiceBinding| matches!(binding, VoiceBinding::Package { package: used, .. } if used == package);
    if !is(bound) {
        return None;
    }
    let live = state.is_some_and(|s| is(&s.active) && s.phase == VoiceSlotPhase::Active);
    Some(if live { Used::Now } else { Used::Later })
}

/// The newest job for `package`.
pub fn job_of<'a>(jobs: &'a [DownloadJob], package: &PackageRef) -> Option<&'a DownloadJob> {
    jobs.iter()
        .filter(|j| j.package == *package)
        .max_by_key(|j| (!j.phase.is_terminal(), j.seq))
}

pub fn failed(voice: Voice, package: &PackageRef, message: Option<String>) {
    voice.browser.failures.update(|f| match message {
        Some(message) => {
            f.insert(package.clone(), message.into());
        }
        None => {
            f.remove(package);
        }
    });
}

/// Marks `package` as being seen to; `false` if it is already.
fn begin(voice: Voice, package: &PackageRef) -> bool {
    let begun = voice.browser.working.with_untracked(|w| !w.contains(package));
    if begun {
        voice.browser.working.update(|w| {
            w.insert(package.clone());
        });
        failed(voice, package, None);
    }
    begun
}

fn end(voice: Voice, package: &PackageRef) {
    voice.browser.working.update(|w| {
        w.remove(package);
    });
}

/// Downloads `package` and what it needs.
pub fn download(voice: Voice, package: PackageRef, asked: Asked) {
    voice.browser.asked.update(|a| {
        a.insert(package.clone(), asked.clone());
    });
    start(voice, package, asked);
}

/// Goes on with `job`, which stopped. What was not asked for otherwise since stays
/// as it began with.
pub fn resume(voice: Voice, job: &DownloadJob) {
    let asked = voice
        .browser
        .asked
        .with_untracked(|a| a.get(&job.package).cloned())
        .unwrap_or_default();
    start(voice, job.package.clone(), asked);
}

fn start(voice: Voice, package: PackageRef, asked: Asked) {
    see_to(voice, package.clone(), move |app| {
        api::download_voice_model(
            app,
            DownloadVoiceModelRequest {
                request_id: api::request_id(),
                package,
                runtime: asked.runtime,
                source_ref: asked.source_ref,
                resume_job_id: None,
            },
        )
    });
}

/// Stops a download, which can go on later.
pub fn pause(voice: Voice, job: &DownloadJob) {
    let id = job.job_id.clone();
    see_to(voice, job.package.clone(), |app| {
        api::pause_voice_model_download(app, id)
    });
}

/// Ends a download, at work or not, and gives up what it has.
pub fn cancel(voice: Voice, job: &DownloadJob) {
    let request = CancelVoiceDownloadRequest {
        job_id: job.job_id.clone(),
        keep_partial: false,
    };
    see_to(voice, job.package.clone(), |app| {
        api::cancel_voice_model_download(app, request)
    });
}

/// Runs `command` on the download of `package`, one at a time.
fn see_to<C, F>(voice: Voice, package: PackageRef, command: C)
where
    C: FnOnce(DesktopApp) -> F + Send + 'static,
    F: Future<Output = Result<DownloadJob, String>> + Send + 'static,
{
    if !begin(voice, &package) {
        return;
    }
    let done = voice.store.call(command);
    voice.store.finish(voice.owner, "模型下载操作失败", done, move |done| {
        end(voice, &package);
        match done {
            Ok(job) => voice.take_job(job),
            Err(message) => failed(voice, &package, Some(message)),
        }
    });
}

/// What becomes of the slots that use a package to delete.
#[derive(Clone, Debug, PartialEq)]
pub enum Instead {
    /// None does.
    Nothing,
    Disable,
    Replace(PackageRef),
}

/// Deletes `package`; `ended` hears whether it is still there because
/// something uses it, if the page is.
pub fn delete(
    voice: Voice,
    slot: Option<VoiceSlot>,
    package: PackageRef,
    instead: Instead,
    ended: impl FnOnce(bool) + 'static,
) {
    let replace_with = match &instead {
        Instead::Replace(other) => {
            let Some(setup) = slot.and_then(|slot| voice.setup(slot, other)) else {
                return;
            };
            Some(VoiceBinding::Package {
                package: other.clone(),
                runtime: setup.runtime,
                options: setup.options,
            })
        }
        _ => None,
    };
    if !begin(voice, &package) {
        return;
    }
    let disable_slot = instead == Instead::Disable;
    let gone = package.clone();
    let done = voice.store.call(move |app| async move {
        let expected_selection_revision = app.load_config().voice.selection_revision;
        api::delete_voice_model(
            app,
            DeleteVoiceModelRequest {
                package: gone,
                replace_with,
                disable_slot,
                expected_selection_revision,
            },
        )
        .await
    });
    let done = async move {
        let done = done.await;
        voice.store.refresh();
        voice.look_again();
        match done {
            Ok(result) if result.outcome == DeleteOutcome::RetainedByReferences && !voice.owner.is_live() => {
                Err("还有其他模型或任务在用它。".to_owned())
            }
            done => done,
        }
    };
    voice.store.finish(voice.owner, "模型没有删除", done, move |done| {
        end(voice, &package);
        let mut kept = false;
        match done {
            Ok(result) => {
                kept = result.outcome == DeleteOutcome::RetainedByReferences;
                let words = voice
                    .known(|i| i.map(|i| labels::deleted(i, &result)))
                    .unwrap_or_default();
                if kept {
                    failed(voice, &package, Some(words));
                } else {
                    voice.browser.said.set(Some(words.into()));
                }
            }
            Err(message) => failed(voice, &package, Some(message)),
        }
        ended(kept);
    });
}

/// The packages installed for `slot`, except `but`.
pub fn others(inventory: &VoiceInventory, kind: CatalogEntryKind, but: &PackageRef) -> Vec<PackageRef> {
    inventory
        .installed
        .iter()
        .filter(|r| r.kind == kind && r.package != *but && !r.needs_relocate && !r.pending_cleanup)
        .map(|r| r.package.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(id: &str) -> PackageRef {
        PackageRef {
            id: id.to_owned(),
            revision: "1".to_owned(),
            package_key: "q8".to_owned(),
            target: "win-x64".to_owned(),
        }
    }

    fn job(phase: DownloadJobPhase, can_resume: bool) -> DownloadJob {
        DownloadJob {
            job_id: format!("{phase:?}"),
            seq: 1,
            package: package("a"),
            artifact_role: String::new(),
            phase,
            received_bytes: 0,
            total_bytes: None,
            expanded_bytes: None,
            bytes_per_second: 0.0,
            can_resume,
            reset_reason: None,
            receipt: None,
            error: None,
        }
    }

    #[test]
    fn what_comes_next_follows_the_package() {
        let asr = CatalogEntryKind::Asr;
        let with = |job| Status {
            job: Some(job),
            ..Status::default()
        };
        assert_eq!(Status::default().next(asr), Next::Download);
        assert_eq!(with(job(DownloadJobPhase::Downloading, false)).next(asr), Next::Pause);
        assert_eq!(with(job(DownloadJobPhase::Cancelling, false)).next(asr), Next::Wait);
        assert_eq!(with(job(DownloadJobPhase::Paused, true)).next(asr), Next::Resume);
        assert_eq!(with(job(DownloadJobPhase::Cancelled, false)).next(asr), Next::Download);
        assert_eq!(with(job(DownloadJobPhase::Failed, false)).next(asr), Next::Download);
        let here = Status {
            installed: true,
            ..Status::default()
        };
        assert_eq!(here.next(asr), Next::Use);
        assert_eq!(here.next(CatalogEntryKind::Runtime), Next::Details);
        let used = Status {
            used: Some(Used::Later),
            ..here.clone()
        };
        assert_eq!(used.next(asr), Next::InUse(Used::Later));
        let lacking = Status {
            needs_runtime: true,
            ..used
        };
        assert_eq!(lacking.next(asr), Next::Repair);
    }

    #[test]
    fn a_job_at_work_is_told_of_before_one_that_ended() {
        let mut ended = job(DownloadJobPhase::Failed, false);
        ended.seq = 9;
        let jobs = [ended, job(DownloadJobPhase::Queued, false)];
        assert_eq!(
            job_of(&jobs, &package("a")).map(|j| j.phase),
            Some(DownloadJobPhase::Queued)
        );
        assert!(job_of(&jobs, &package("b")).is_none());
    }
}
