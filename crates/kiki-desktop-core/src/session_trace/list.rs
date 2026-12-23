//! The session list and one session's timeline.

use std::path::{Path, PathBuf};

use super::{
    ListAgentSessionsParams, SessionCounts, SessionListItem, SessionListResponse, SessionStatus,
    SessionTraceDetail,
    digest::{retain_digests, session_digest},
    files::{
        ReadFailure, discover_session_files, find_session_file, is_being_written,
        read_session_file,
    },
    meta::{SessionsMetaStore, load_meta_store_for_read},
    run_dir_from_state,
};
use crate::commands::DesktopAppState;

/// Every session in the directory with its journal, in no particular order.
pub(super) fn read_session_summaries(
    run_dir: &Path,
    meta_store: &SessionsMetaStore,
    active_session_id: Option<&str>,
) -> Vec<(PathBuf, SessionListItem)> {
    let files = discover_session_files(run_dir);
    retain_digests(run_dir, &files);
    files
        .into_iter()
        .filter_map(|path| {
            let mut summary = session_digest(run_dir, &path)?;
            complete_summary(&mut summary, &path, meta_store, active_session_id);
            Some((path, summary))
        })
        .collect()
}

/// Adds what the journal does not tell: the user's title, archive and pin, and
/// whether the session is running.
fn complete_summary(
    summary: &mut SessionListItem,
    path: &Path,
    meta_store: &SessionsMetaStore,
    active_session_id: Option<&str>,
) {
    if let Some(meta) = meta_store.get(&summary.session_id, path) {
        summary.custom_title = meta
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        summary.archived = meta.archived;
        summary.archived_at_ms = meta.archived_at_ms;
        summary.pinned = meta.pinned;
    }
    if let Some(title) = &summary.custom_title {
        summary.title.clone_from(title);
    }
    if summary.status != SessionStatus::Unreadable
        && (is_being_written(path, &summary.session_id)
            || active_session_id == Some(summary.session_id.as_str()))
    {
        summary.status = SessionStatus::Running;
    }
}

pub fn list_agent_sessions_in_dir(
    run_dir: &Path,
    params: Option<ListAgentSessionsParams>,
    active_session_id: Option<&str>,
) -> Result<SessionListResponse, String> {
    let params = params.unwrap_or_default();
    let meta_store = load_meta_store_for_read(run_dir);
    let mut all_items = read_session_summaries(run_dir, &meta_store, active_session_id)
        .into_iter()
        .map(|(_, summary)| summary)
        .collect::<Vec<_>>();

    let archived_count = all_items.iter().filter(|s| s.archived).count();
    let total = all_items.len();
    let active_count = total.saturating_sub(archived_count);

    // Sort: pinned first -> updated_at_ms descending -> session_id descending
    all_items.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            .then_with(|| b.session_id.cmp(&a.session_id))
    });

    let filter_mode = params
        .archived
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active");
    let query = params
        .query
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let mut filtered: Vec<SessionListItem> = all_items
        .into_iter()
        .filter(|item| match filter_mode {
            "archived" => item.archived,
            "all" => true,
            _ => !item.archived,
        })
        .filter(|item| {
            let Some(q) = query.as_deref() else {
                return true;
            };
            item.title.to_lowercase().contains(q)
                || item.preview_text.to_lowercase().contains(q)
                || item.session_id.to_lowercase().contains(q)
                || item.file_name.to_lowercase().contains(q)
                || item.engine.to_lowercase().contains(q)
                || item
                    .model
                    .as_deref()
                    .is_some_and(|m| m.to_lowercase().contains(q))
        })
        .collect();

    if let Some(limit) = params.limit
        && limit > 0
        && filtered.len() > limit
    {
        filtered.truncate(limit);
    }

    Ok(SessionListResponse {
        sessions: filtered,
        counts: SessionCounts {
            active: active_count,
            archived: archived_count,
            total,
        },
        run_dir: run_dir.display().to_string(),
    })
}

pub fn get_agent_session_detail_in_dir(
    run_dir: &Path,
    session_id: &str,
    active_session_id: Option<&str>,
) -> Result<SessionTraceDetail, String> {
    let (_canonical_id, path) = find_session_file(run_dir, session_id)?;
    let meta_store = load_meta_store_for_read(run_dir);
    let parsed =
        read_session_file(run_dir, &path, true, active_session_id).map_err(|err| match err {
            ReadFailure::NotASession => "这个文件不是会话记录。".to_owned(),
            ReadFailure::Unreadable(session) => session.summary.read_error.unwrap_or_default(),
        })?;
    let mut summary = parsed.summary;
    complete_summary(&mut summary, &path, &meta_store, active_session_id);
    Ok(SessionTraceDetail {
        summary,
        context_injections: parsed.context_injections,
        timeline: parsed.timeline,
        media: parsed.media,
        raw_event_count: parsed.raw_event_count,
    })
}

pub async fn list_agent_sessions(
    state: &DesktopAppState,
    params: Option<ListAgentSessionsParams>,
) -> Result<SessionListResponse, String> {
    let run_dir = run_dir_from_state(state);
    tokio::task::spawn_blocking(move || list_agent_sessions_in_dir(&run_dir, params, None))
        .await
        .map_err(|err| format!("读取会话列表中断：{err}"))?
}

pub async fn get_agent_session_detail(
    state: &DesktopAppState,
    session_id: String,
) -> Result<SessionTraceDetail, String> {
    let run_dir = run_dir_from_state(state);
    tokio::task::spawn_blocking(move || get_agent_session_detail_in_dir(&run_dir, &session_id, None))
        .await
        .map_err(|err| format!("读取会话中断：{err}"))?
}
