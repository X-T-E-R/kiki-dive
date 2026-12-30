//! Finding and reading the journals in the run directory.

use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use cua_brain::{
    session_history::SessionJournalReader, skydive::recorder::SessionRecorder,
};

use super::{
    ContextInjectionItem, SessionListItem, SessionStatus, TraceBlock, TraceMediaRef,
    chat::{parse_chat_session_file, persisted_chat_session_id},
    skydive::{
        parse_skydive_session_file, skydive_manifest_session_id, skydive_trace_is_recognizable,
    },
    validate_safe_id,
};

const SESSION_FILE_PREFIX: &str = "brain-session-";
const SKYDIVE_SESSION_FILE_PREFIX: &str = "skydive-session-";
const SESSION_FILE_SUFFIX: &str = ".jsonl";

pub(super) struct ParsedSession {
    pub(super) summary: SessionListItem,
    pub(super) context_injections: Vec<ContextInjectionItem>,
    pub(super) timeline: Vec<TraceBlock>,
    pub(super) media: Vec<TraceMediaRef>,
    pub(super) raw_event_count: usize,
}

pub(super) fn discover_session_files(run_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(run_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if (name.starts_with(SESSION_FILE_PREFIX) || name.starts_with(SKYDIVE_SESSION_FILE_PREFIX))
            && name.ends_with(SESSION_FILE_SUFFIX)
        {
            files.push(path);
        }
    }
    files
}

pub(super) fn is_skydive_session_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with(SKYDIVE_SESSION_FILE_PREFIX) && name.ends_with(SESSION_FILE_SUFFIX)
        })
}

/// Why a file in the run directory did not become a session.
pub(super) enum ReadFailure {
    /// An unrelated file that shares the name prefix. Never listed or deleted.
    NotASession,
    /// A session whose journal cannot be read now.
    Unreadable(Box<UnreadableSession>),
}

pub(super) struct UnreadableSession {
    pub(super) summary: SessionListItem,
    /// The content is broken, so reading it again gives the same answer until it
    /// changes. Otherwise the file could not be opened, which may pass.
    pub(super) damaged: bool,
}

/// Reads one journal. The summary is what the journal alone tells: no title,
/// archive or pin of the user's, and a status as if nothing were writing it.
pub(super) fn read_session_file(
    run_dir: &Path,
    path: &Path,
    include_detail: bool,
    active_session_id: Option<&str>,
) -> Result<ParsedSession, ReadFailure> {
    if is_skydive_session_file(path) {
        parse_skydive_session_file(run_dir, path, active_session_id)
    } else {
        parse_chat_session_file(run_dir, path, include_detail, active_session_id)
    }
}

/// The row that stands in for a session that cannot be read.
pub(super) fn unreadable_session(
    path: &Path,
    session_id: Option<String>,
    created_at_ms: Option<u64>,
    reason: String,
    damaged: bool,
) -> ReadFailure {
    let facts = FileFacts::of(path);
    let created_at_ms = created_at_ms.unwrap_or(facts.modified_ms);
    let title = "无法读取的会话".to_owned();
    ReadFailure::Unreadable(Box::new(UnreadableSession {
        summary: SessionListItem {
            session_id: session_id.unwrap_or_else(|| facts.stem.clone()),
            file_name: facts.name,
            file_path: path.display().to_string(),
            title: title.clone(),
            custom_title: None,
            auto_title: title,
            preview_text: reason.clone(),
            archived: false,
            archived_at_ms: None,
            pinned: false,
            engine: if is_skydive_session_file(path) {
                "skydive"
            } else {
                "chat"
            }
            .to_owned(),
            model: None,
            reasoning_effort: None,
            status: SessionStatus::Unreadable,
            read_error: Some(reason),
            created_at_ms,
            updated_at_ms: facts.modified_ms.max(created_at_ms),
            duration_ms: 0,
            turn_count: 0,
            tool_call_count: 0,
            image_count: 0,
            input_tokens: 0,
            cached_tokens: 0,
            reasoning_tokens: 0,
            output_tokens: 0,
            file_bytes: facts.bytes,
            has_context_trace: false,
            has_media: false,
        },
        damaged,
    }))
}

pub(super) fn describe_lost_records(count: usize) -> Option<String> {
    (count > 0).then(|| format!("有 {count} 条记录已损坏，没有显示。"))
}

/// Says in the user's words why a file could not be opened.
pub(super) fn describe_io_error(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "会话文件已不在磁盘上。".to_owned(),
        std::io::ErrorKind::PermissionDenied => "没有权限读取会话文件。".to_owned(),
        _ => format!("读取会话文件失败：{err}"),
    }
}

pub(super) struct FileFacts {
    pub(super) name: String,
    pub(super) stem: String,
    pub(super) bytes: u64,
    pub(super) modified_ms: u64,
}

impl FileFacts {
    pub(super) fn of(path: &Path) -> Self {
        let text = |part: Option<&std::ffi::OsStr>| {
            part.map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let meta = fs::metadata(path).ok();
        Self {
            name: text(path.file_name()),
            stem: text(path.file_stem()),
            bytes: meta.as_ref().map_or(0, fs::Metadata::len),
            modified_ms: meta
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

/// Whether something is writing this journal now, in this process or another.
pub(super) fn is_being_written(path: &Path, session_id: &str) -> bool {
    if is_skydive_session_file(path) {
        SessionRecorder::is_active_skydive_writer(path)
    } else {
        SessionJournalReader::is_active_writer(path, session_id)
    }
}

pub(super) fn find_session_file(run_dir: &Path, requested_id: &str) -> Result<(String, PathBuf), String> {
    let trimmed = requested_id.trim();
    validate_safe_id(trimmed)?;
    let files = discover_session_files(run_dir);
    // Only claim files whose first line is a `kind: "session"` header.
    // SkyDive traces are claimed by file stem or a validated companion manifest.
    for path in &files {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if is_skydive_session_file(path) {
            let manifest_sid = skydive_manifest_session_id(path);
            if manifest_sid.as_deref() == Some(trimmed) {
                return Ok((trimmed.to_owned(), path.clone()));
            }
            if stem == trimmed && skydive_trace_is_recognizable(path) {
                return Ok((manifest_sid.unwrap_or_else(|| stem.to_owned()), path.clone()));
            }
            continue;
        }
        if let Some(session_id) = persisted_chat_session_id(path)
            && (session_id == trimmed || stem == trimmed)
        {
            return Ok((session_id, path.clone()));
        }
    }
    Err("找不到这条会话，它可能已被删除。".to_owned())
}
