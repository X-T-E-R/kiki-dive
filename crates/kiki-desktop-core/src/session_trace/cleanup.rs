//! Deleting sessions: one by hand, or those past the retention limits.

use std::{
    fs,
    path::{Path, PathBuf},
};

use cua_brain::session_history::SessionJournalReader;

use super::{
    DeleteSessionReceipt, SessionCleanupReport, SessionListItem, SessionRetentionPolicyDto,
    SessionStatus, SessionsChangedEvent,
    files::{find_session_file, is_being_written, is_skydive_session_file},
    list::read_session_summaries,
    meta::{SessionsMetaStore, load_meta_store_strict, save_meta_store_locked, sidecar_meta_lock},
    now_ms,
    pointer::{get_in_memory_active_pointer, remember_in_memory_active_pointer},
    run_dir_from_state,
    skydive::skydive_manifest_path,
};
use crate::{
    assistant_power::ActiveConversationPointer,
    commands::{ConfigChangeReceipt, DesktopAppState, change_config_impl},
    host::{DesktopApp, DesktopEvent},
};

const MILLIS_PER_DAY: u64 = 86_400_000;
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Deletes one session with its screenshots.
///
/// # Errors
/// It is running, or its files could not be deleted.
pub fn delete_agent_session_in_dir(
    run_dir: &Path,
    session_id: &str,
) -> Result<DeleteSessionReceipt, String> {
    let _guard = sidecar_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (session_id, journal) = find_session_file(run_dir, session_id)?;
    if is_being_written(&journal, &session_id) {
        return Err("会话正在进行，请先停止再删除。".to_owned());
    }
    // Before anything is deleted: a damaged store must not leave half a session.
    let mut store = load_meta_store_strict(run_dir)?;
    remove_session_files(run_dir, &journal, &session_id)?;

    let stem = file_stem(&journal);
    let points_here = |pointer: &ActiveConversationPointer| {
        pointer.header_session_id.as_deref() == Some(session_id.as_str())
            || pointer.work_session_id == session_id
            || (!stem.is_empty() && pointer.work_session_id == stem)
    };
    // Lets go of it, whichever engine's it is. Whether it was pointed to.
    let let_go = |pointer: &mut Option<ActiveConversationPointer>| {
        pointer.take_if(|pointer| points_here(pointer)).is_some()
            || pointer.as_mut().is_some_and(|pointer| pointer.forget_other(&session_id))
    };
    let pointer_matched = let_go(&mut store.active_conversation);
    let mut in_memory = get_in_memory_active_pointer(run_dir).flatten();
    if let_go(&mut in_memory) {
        remember_in_memory_active_pointer(run_dir, in_memory.as_ref());
    }
    if forget_session(&mut store, &session_id, &stem) | pointer_matched {
        save_meta_store_locked(run_dir, &store)?;
    }

    Ok(DeleteSessionReceipt {
        deleted: true,
        session_id,
    })
}

pub async fn delete_agent_session(
    app: &DesktopApp,
    session_id: String,
) -> Result<DeleteSessionReceipt, String> {
    let run_dir = run_dir_from_state(app);
    let receipt =
        tokio::task::spawn_blocking(move || delete_agent_session_in_dir(&run_dir, &session_id))
            .await
            .map_err(|err| format!("删除会话中断：{err}"))??;
    app.assistant_power
        .clear_conversation_pointer_if_matches(&receipt.session_id);
    announce_removed(app, vec![receipt.session_id.clone()]);
    Ok(receipt)
}

fn announce_removed(app: &DesktopApp, removed: Vec<String>) {
    if !removed.is_empty() {
        app.emit(DesktopEvent::SessionsChanged(SessionsChangedEvent {
            updated: Vec::new(),
            removed,
        }));
    }
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("")
        .to_owned()
}

fn forget_session(store: &mut SessionsMetaStore, session_id: &str, stem: &str) -> bool {
    store.sessions.remove(session_id).is_some()
        | (!stem.is_empty() && store.sessions.remove(stem).is_some())
}

/// Deletes a session's files, the journal last: until it is gone the session is
/// still listed and can be deleted again.
fn remove_session_files(run_dir: &Path, journal: &Path, session_id: &str) -> Result<(), String> {
    let resolve = |path: &Path| {
        fs::canonicalize(path).map_err(|err| format!("找不到要删除的会话文件：{err}"))
    };
    let run_dir = resolve(run_dir)?;
    let journal = resolve(journal)?;
    if !journal.starts_with(&run_dir) {
        return Err("会话文件不在会话目录里，没有删除。".to_owned());
    }
    let media_root = run_dir.join("media");
    let media_dir = media_root.join(session_id);
    if media_dir.exists() {
        let media_root = resolve(&media_root)?;
        let media_dir = resolve(&media_dir)?;
        if media_dir == media_root || !media_dir.starts_with(&media_root) {
            return Err("截图不在会话目录里，没有删除。".to_owned());
        }
        fs::remove_dir_all(&media_dir)
            .map_err(|err| format!("无法删除会话截图，会话已保留：{err}"))?;
    }
    if is_skydive_session_file(&journal) {
        let manifest = skydive_manifest_path(&journal);
        if manifest.exists() {
            fs::remove_file(&manifest).map_err(|err| format!("无法删除会话文件：{err}"))?;
        }
    }
    fs::remove_file(&journal).map_err(|err| format!("无法删除会话文件：{err}"))?;
    let lock_path = SessionJournalReader::writer_lock_path(&journal);
    if lock_path.exists() {
        let _ = fs::remove_file(&lock_path);
    }
    Ok(())
}

/// Loads `[session_retention]` from `<config_dir>/deskdive.toml` (or the
/// read-only legacy fallback), returning `Err` when the disk config is corrupt
/// so callers never silently act on unintended defaults.
pub fn load_session_retention_policy_from_config_dir(
    config_dir: &Path,
) -> Result<SessionRetentionPolicyDto, String> {
    let (cfg, _legacy, load_err) = crate::commands::load_config_from_dir(config_dir);
    if let Some(err) = load_err {
        return Err(format!("无法读取会话清理规则：{err}"));
    }
    Ok(SessionRetentionPolicyDto::from(&cfg.session_retention))
}

fn directory_file_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total = total.saturating_add(directory_file_bytes(&entry.path()));
        }
    }
    total
}

struct CleanupCandidate {
    session_id: String,
    jsonl_path: PathBuf,
    updated_at_ms: u64,
    pinned: bool,
    archived: bool,
    running: bool,
    footprint_bytes: u64,
}

fn cleanup_candidate(run_dir: &Path, path: PathBuf, summary: SessionListItem) -> CleanupCandidate {
    let file_bytes = |path: &Path| fs::metadata(path).map_or(0, |meta| meta.len());
    let mut footprint_bytes =
        file_bytes(&path).saturating_add(file_bytes(&SessionJournalReader::writer_lock_path(&path)));
    if is_skydive_session_file(&path) {
        footprint_bytes =
            footprint_bytes.saturating_add(file_bytes(&skydive_manifest_path(&path)));
    }
    let media_dir = run_dir.join("media").join(&summary.session_id);
    footprint_bytes = footprint_bytes.saturating_add(directory_file_bytes(&media_dir));
    CleanupCandidate {
        session_id: summary.session_id,
        jsonl_path: path,
        updated_at_ms: summary.updated_at_ms,
        pinned: summary.pinned,
        archived: summary.archived,
        running: summary.status == SessionStatus::Running,
        footprint_bytes,
    }
}

fn is_candidate_protected_by_pointer(
    candidate: &CleanupCandidate,
    run_dir: &Path,
    pointer: Option<&ActiveConversationPointer>,
) -> bool {
    let Some(ptr) = pointer else {
        return false;
    };
    if ptr.header_session_id.as_deref() == Some(candidate.session_id.as_str()) {
        return true;
    }
    if ptr.work_session_id == candidate.session_id {
        return true;
    }
    if let Some(rel) = ptr.log_rel_path.as_deref() {
        let normalized_rel = rel.trim();
        if !normalized_rel.is_empty() {
            let target = run_dir.join(normalized_rel);
            if candidate.jsonl_path == target
                || candidate
                    .jsonl_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name == normalized_rel
                            || normalized_rel.ends_with(&format!("/{name}"))
                            || normalized_rel.ends_with(&format!("\\{name}"))
                    })
            {
                return true;
            }
        }
    }
    false
}

/// Deletes the sessions past the limits; a limit of `0` is off.
///
/// Never deleted, whatever the limits: running sessions, the conversation that
/// can still be continued, pinned and archived ones, and ones that cannot be read.
pub fn run_session_cleanup_in_dir(
    run_dir: &Path,
    policy: &kiki_dive_runtime::config::SessionRetentionPolicy,
    active_session_id: Option<&str>,
    dry_run: bool,
) -> Result<SessionCleanupReport, String> {
    let _guard = sidecar_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut meta_store = load_meta_store_strict(run_dir)?;
    let active_pointer = get_in_memory_active_pointer(run_dir)
        .unwrap_or_else(|| meta_store.active_conversation.clone());
    let (unreadable, readable): (Vec<_>, Vec<_>) =
        read_session_summaries(run_dir, &meta_store, active_session_id)
            .into_iter()
            .partition(|(_, summary)| summary.status == SessionStatus::Unreadable);
    let mut candidates: Vec<CleanupCandidate> = readable
        .into_iter()
        .map(|(path, summary)| cleanup_candidate(run_dir, path, summary))
        .collect();
    candidates.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| b.session_id.cmp(&a.session_id))
    });

    let mut report = SessionCleanupReport {
        dry_run,
        skipped_unreadable: unreadable.len(),
        ..SessionCleanupReport::default()
    };

    // 1. Hard protections (never violated by any threshold below).
    let mut protected = vec![false; candidates.len()];
    for (idx, candidate) in candidates.iter().enumerate() {
        if candidate.running
            || is_candidate_protected_by_pointer(candidate, run_dir, active_pointer.as_ref())
        {
            report.skipped_running += 1;
            protected[idx] = true;
        } else if candidate.pinned {
            report.skipped_pinned += 1;
            protected[idx] = true;
        } else if candidate.archived {
            report.skipped_archived += 1;
            protected[idx] = true;
        }
    }

    let mut marked = vec![false; candidates.len()];
    // 2. Threshold 1: maximum age in days.
    if policy.max_age_days > 0 {
        let max_age_ms = u64::from(policy.max_age_days).saturating_mul(MILLIS_PER_DAY);
        let cutoff = now_ms().saturating_sub(max_age_ms);
        for (idx, candidate) in candidates.iter().enumerate() {
            if !protected[idx] && candidate.updated_at_ms > 0 && candidate.updated_at_ms < cutoff {
                marked[idx] = true;
            }
        }
    }
    // 3. Threshold 2: maximum session count (newest kept).
    if policy.max_sessions > 0 {
        for idx in 0..candidates.len() {
            if idx >= policy.max_sessions && !protected[idx] {
                marked[idx] = true;
            }
        }
    }
    // 4. Threshold 3: maximum total disk footprint in MiB.
    if policy.max_disk_mb > 0 {
        let limit = policy.max_disk_mb.saturating_mul(BYTES_PER_MIB);
        let protected_bytes: u64 = candidates
            .iter()
            .enumerate()
            .filter(|(idx, _)| protected[*idx])
            .map(|(_, candidate)| candidate.footprint_bytes)
            .sum();
        let mut remaining: u64 = candidates
            .iter()
            .enumerate()
            .filter(|(idx, _)| !marked[*idx])
            .map(|(_, candidate)| candidate.footprint_bytes)
            .sum();
        // If hard-protected sessions alone already exceed the cap, no eviction of
        // unprotected sessions can satisfy the limit, so keep them instead of
        // churning newer sessions pointlessly.
        if remaining > limit && protected_bytes < limit {
            for idx in (0..candidates.len()).rev() {
                if remaining <= limit {
                    break;
                }
                if protected[idx] || marked[idx] {
                    continue;
                }
                marked[idx] = true;
                remaining = remaining.saturating_sub(candidates[idx].footprint_bytes);
            }
        }
    }

    let mut meta_dirty = false;
    for (idx, candidate) in candidates.iter().enumerate() {
        if !marked[idx] {
            continue;
        }
        // Close the TOCTOU window: re-check the OS writer lock and active/stopped-resumable
        // conversation pointer immediately before deletion.
        let still_running = is_being_written(&candidate.jsonl_path, &candidate.session_id)
            || active_session_id == Some(candidate.session_id.as_str())
            || is_candidate_protected_by_pointer(candidate, run_dir, active_pointer.as_ref());
        if still_running {
            report.skipped_running += 1;
            continue;
        }
        if dry_run {
            report.deleted_sessions += 1;
            report
                .deleted_session_ids
                .push(candidate.session_id.clone());
            report.reclaimed_bytes = report
                .reclaimed_bytes
                .saturating_add(candidate.footprint_bytes);
            continue;
        }
        match remove_session_files(run_dir, &candidate.jsonl_path, &candidate.session_id) {
            Ok(()) => {
                report.deleted_sessions += 1;
                report
                    .deleted_session_ids
                    .push(candidate.session_id.clone());
                report.reclaimed_bytes = report
                    .reclaimed_bytes
                    .saturating_add(candidate.footprint_bytes);
                meta_dirty |= forget_session(
                    &mut meta_store,
                    &candidate.session_id,
                    &file_stem(&candidate.jsonl_path),
                );
            }
            Err(err) => report.errors.push(err),
        }
    }
    if meta_dirty && !dry_run
        && let Err(err) = save_meta_store_locked(run_dir, &meta_store)
    {
        report.errors.push(err);
    }
    Ok(report)
}

pub async fn get_session_retention_policy(
    state: &DesktopAppState,
) -> Result<SessionRetentionPolicyDto, String> {
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || load_session_retention_policy_from_config_dir(&config_dir))
        .await
        .map_err(|err| format!("读取会话清理规则中断：{err}"))?
}

/// Saves the rule. It takes effect at the next cleanup.
pub async fn save_session_retention_policy(
    app: &DesktopApp,
    policy: SessionRetentionPolicyDto,
) -> Result<ConfigChangeReceipt, String> {
    save_session_retention_policy_impl(app, Some(app), policy).await
}

/// [`save_session_retention_policy`] without a UI to tell when `app` is `None`.
pub async fn save_session_retention_policy_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    policy: SessionRetentionPolicyDto,
) -> Result<ConfigChangeReceipt, String> {
    change_config_impl(state, app, |cfg| {
        cfg.session_retention = policy.to_config();
        Ok(())
    })
    .await
}

/// Deletes the sessions past the limits of `policy`, or of the saved rule
/// without one. A dry run only counts them.
pub async fn run_session_cleanup(
    app: &DesktopApp,
    dry_run: bool,
    policy: Option<SessionRetentionPolicyDto>,
) -> Result<SessionCleanupReport, String> {
    let policy = match policy {
        Some(policy) => policy,
        None => get_session_retention_policy(app).await?,
    };
    clean_up(app, policy, dry_run).await
}

/// [`run_auto_session_cleanup`] in the background.
pub fn spawn_auto_session_cleanup(app: &DesktopApp) {
    let cleaning = app.clone();
    drop(app.spawn(async move { run_auto_session_cleanup(&cleaning).await }));
}

/// Applies the saved rule if the user turned it on: when the app starts and
/// whenever a task ends.
pub async fn run_auto_session_cleanup(app: &DesktopApp) {
    let policy = match get_session_retention_policy(app).await {
        Ok(policy) if policy.enabled => policy,
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(error = %err, "session cleanup skipped");
            return;
        }
    };
    match clean_up(app, policy, false).await {
        Ok(report) if report.errors.is_empty() => {}
        Ok(report) => tracing::warn!(errors = ?report.errors, "session cleanup incomplete"),
        Err(err) => tracing::warn!(error = %err, "session cleanup failed"),
    }
}

async fn clean_up(
    app: &DesktopApp,
    policy: SessionRetentionPolicyDto,
    dry_run: bool,
) -> Result<SessionCleanupReport, String> {
    let run_dir = run_dir_from_state(app);
    // The log in use is kept by the conversation pointer itself, and a running
    // one by its writer.
    let other_session_id = app
        .assistant_power
        .active_conversation_pointer()
        .and_then(|pointer| pointer.other_header_session_id().map(ToOwned::to_owned))
        .or_else(|| app.active_session().map(|session| session.session_id));
    let report = tokio::task::spawn_blocking(move || {
        run_session_cleanup_in_dir(
            &run_dir,
            &policy.to_config(),
            other_session_id.as_deref(),
            dry_run,
        )
    })
    .await
    .map_err(|err| format!("清理会话中断：{err}"))??;
    if !dry_run {
        announce_removed(app, report.deleted_session_ids.clone());
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        assistant_power::{AssistantEngineKind, EngineLog},
        session_trace::{
            list_agent_sessions_in_dir, load_active_conversation_pointer,
            save_active_conversation_pointer,
        },
    };

    const REAL_ZENPI_FIXTURE: &str =
        include_str!("../../../cua-brain/fixtures/real_zenpi_session.jsonl");
    const FIXTURE_SESSION_ID: &str = "session-zenpi-w4z-fixture";

    /// Write a real Zenpi v1 session fixture with a distinct `session_id` into `run_dir`.
    fn write_zenpi_fixture(run_dir: &Path, file_name: &str, session_id: &str) -> String {
        let body = REAL_ZENPI_FIXTURE.replace(FIXTURE_SESSION_ID, session_id);
        std::fs::write(run_dir.join(file_name), body).expect("write zenpi fixture");
        session_id.to_owned()
    }

    /// After a restart the pointer on disk is all there is to go by.
    #[test]
    fn a_deleted_log_of_the_other_engine_is_not_gone_back_to() {
        const USED: &str = "brain-session-used.jsonl";
        const LEFT: &str = "brain-session-left.jsonl";
        let dir = tempfile::tempdir().expect("tempdir");
        let run_dir = dir.path();
        let used = write_zenpi_fixture(run_dir, USED, "session-used-w4z");
        let left = write_zenpi_fixture(run_dir, LEFT, "session-left-w4z");
        let mut pointer = ActiveConversationPointer::new(
            uuid::Uuid::new_v4().to_string(),
            AssistantEngineKind::Chat,
        );
        pointer.log_rel_path = Some(USED.to_owned());
        pointer.header_session_id = Some(used);
        pointer.other = Some(EngineLog {
            engine: AssistantEngineKind::Skydive,
            log_rel_path: Some(LEFT.to_owned()),
            header_session_id: Some(left.clone()),
        });
        save_active_conversation_pointer(run_dir, Some(&pointer)).expect("save");

        delete_agent_session_in_dir(run_dir, &left).expect("delete");

        pointer.other = None;
        assert_eq!(
            load_active_conversation_pointer(run_dir),
            Some(pointer.clone())
        );
        assert_eq!(get_in_memory_active_pointer(run_dir), Some(Some(pointer)));
    }

    /// Real Zenpi-format session history must list cleanly and support selective
    /// deletion/cleanup both with and without `engine-zenpi`.
    #[test]
    fn real_zenpi_fixture_lists_and_selectively_cleans_in_both_feature_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run_dir = dir.path();
        let keep_id = write_zenpi_fixture(
            run_dir,
            "brain-session-keep.jsonl",
            "session-zenpi-keep-01",
        );
        let drop_id = write_zenpi_fixture(
            run_dir,
            "brain-session-drop.jsonl",
            "session-zenpi-drop-02",
        );

        let listed = list_agent_sessions_in_dir(run_dir, None, None).expect("list sessions");
        assert_eq!(listed.sessions.len(), 2);
        for item in &listed.sessions {
            assert_eq!(item.status, SessionStatus::Completed, "item={item:?}");
            assert_eq!(item.read_error, None, "item={item:?}");
            assert_eq!(item.turn_count, 1, "item={item:?}");
            assert!(
                item.title.contains("Check desktop status"),
                "unexpected title: {}",
                item.title
            );
        }

        // Selective deletion removes only `drop_id` and preserves `keep_id`.
        delete_agent_session_in_dir(run_dir, &drop_id).expect("delete drop session");
        assert!(!run_dir.join("brain-session-drop.jsonl").exists());
        assert!(run_dir.join("brain-session-keep.jsonl").exists());

        let after_delete =
            list_agent_sessions_in_dir(run_dir, None, None).expect("list after delete");
        assert_eq!(after_delete.sessions.len(), 1);
        assert_eq!(after_delete.sessions[0].session_id, keep_id);
        assert_eq!(after_delete.sessions[0].status, SessionStatus::Completed);
        assert_eq!(after_delete.sessions[0].read_error, None);
    }
}
