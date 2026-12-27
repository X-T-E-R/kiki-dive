//! What the user adds to a session: title, archived, pinned. Kept beside the
//! journals in `sessions-meta.json`.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    sync::{Mutex, OnceLock},
};

use serde::{Deserialize, Serialize};

use super::{
    SessionMetaReceipt, SessionSidecarMeta, SessionsChangedEvent, files::find_session_file, now_ms,
    run_dir_from_state,
};
use crate::host::{DesktopApp, DesktopEvent};

const SESSIONS_META_FILE: &str = "sessions-meta.json";

pub(super) fn sidecar_meta_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionsMetaStore {
    #[serde(default = "meta_schema_version")]
    pub(super) version: u32,
    #[serde(default)]
    pub(super) sessions: BTreeMap<String, SessionSidecarMeta>,
    /// Persistent pointer to the active or stopped-resumable conversation (`63A §5.2`).
    /// Protects the conversation's real log header ID and media directory from auto-retention
    /// until the user starts `+ 新会话` or manually deletes that session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) active_conversation: Option<crate::assistant_power::ActiveConversationPointer>,
}

impl SessionsMetaStore {
    /// Early versions filed a session under its file name.
    pub(super) fn get(&self, session_id: &str, path: &Path) -> Option<&SessionSidecarMeta> {
        self.sessions.get(session_id).or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| self.sessions.get(stem))
        })
    }
}

fn meta_schema_version() -> u32 {
    1
}

pub(super) fn load_meta_store_strict(run_dir: &Path) -> Result<SessionsMetaStore, String> {
    let path = run_dir.join(SESSIONS_META_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionsMetaStore {
                version: 1,
                sessions: BTreeMap::new(),
                active_conversation: None,
            });
        }
        Err(err) => {
            return Err(format!("无法读取会话的标题和归档记录：{err}"));
        }
    };
    serde_json::from_str::<SessionsMetaStore>(&raw).map_err(|err| {
        format!("会话的标题和归档记录已损坏，为避免丢失没有改写它：{err}")
    })
}

pub(super) fn load_meta_store_for_read(run_dir: &Path) -> SessionsMetaStore {
    let _guard = sidecar_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match load_meta_store_strict(run_dir) {
        Ok(store) => store,
        Err(err) => {
            tracing::warn!("{err}");
            SessionsMetaStore {
                version: 1,
                sessions: BTreeMap::new(),
                active_conversation: None,
            }
        }
    }
}

pub(super) fn save_meta_store_locked(run_dir: &Path, store: &SessionsMetaStore) -> Result<(), String> {
    fs::create_dir_all(run_dir)
        .map_err(|err| format!("无法创建会话目录：{err}"))?;
    let path = run_dir.join(SESSIONS_META_FILE);
    let payload = serde_json::to_string_pretty(store)
        .map_err(|err| format!("无法保存会话信息：{err}"))?;
    let mut tmp = tempfile::Builder::new()
        .prefix("sessions-meta.tmp.")
        .tempfile_in(run_dir)
        .map_err(|err| format!("无法保存会话信息：{err}"))?;
    tmp.write_all(payload.as_bytes())
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|err| format!("无法保存会话信息：{err}"))?;
    tmp.persist(&path)
        .map_err(|err| format!("无法保存会话信息：{}", err.error))?;
    Ok(())
}

fn meta_receipt(session_id: String, meta: &SessionSidecarMeta) -> SessionMetaReceipt {
    SessionMetaReceipt {
        session_id,
        archived: meta.archived,
        archived_at_ms: meta.archived_at_ms,
        pinned: meta.pinned,
        custom_title: meta.custom_title.clone(),
    }
}

fn edit_session_meta(
    run_dir: &Path,
    session_id: &str,
    edit: impl FnOnce(&mut SessionSidecarMeta),
) -> Result<SessionMetaReceipt, String> {
    let _guard = sidecar_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (session_id, _path) = find_session_file(run_dir, session_id)?;
    let mut store = load_meta_store_strict(run_dir)?;
    let entry = store.sessions.entry(session_id.clone()).or_default();
    edit(entry);
    let receipt = meta_receipt(session_id, entry);
    save_meta_store_locked(run_dir, &store)?;
    Ok(receipt)
}

pub fn set_agent_session_archived_in_dir(
    run_dir: &Path,
    session_id: &str,
    archived: bool,
) -> Result<SessionMetaReceipt, String> {
    edit_session_meta(run_dir, session_id, |meta| {
        meta.archived = archived;
        meta.archived_at_ms = archived.then(now_ms);
    })
}

pub fn set_agent_session_pinned_in_dir(
    run_dir: &Path,
    session_id: &str,
    pinned: bool,
) -> Result<SessionMetaReceipt, String> {
    edit_session_meta(run_dir, session_id, |meta| meta.pinned = pinned)
}

/// An empty `title` brings the automatic one back.
pub fn rename_agent_session_in_dir(
    run_dir: &Path,
    session_id: &str,
    title: &str,
) -> Result<SessionMetaReceipt, String> {
    let title = title.trim();
    edit_session_meta(run_dir, session_id, |meta| {
        meta.custom_title = (!title.is_empty()).then(|| title.to_owned());
    })
}

async fn edit_and_announce(
    app: &DesktopApp,
    edit: impl FnOnce(&Path) -> Result<SessionMetaReceipt, String> + Send + 'static,
) -> Result<SessionMetaReceipt, String> {
    let run_dir = run_dir_from_state(app);
    let receipt = tokio::task::spawn_blocking(move || edit(&run_dir))
        .await
        .map_err(|err| format!("保存会话信息中断：{err}"))??;
    app.emit(DesktopEvent::SessionsChanged(SessionsChangedEvent {
        updated: vec![receipt.session_id.clone()],
        removed: Vec::new(),
    }));
    Ok(receipt)
}

pub async fn set_agent_session_archived(
    app: &DesktopApp,
    session_id: String,
    archived: bool,
) -> Result<SessionMetaReceipt, String> {
    edit_and_announce(app, move |run_dir| {
        set_agent_session_archived_in_dir(run_dir, &session_id, archived)
    })
    .await
}

pub async fn set_agent_session_pinned(
    app: &DesktopApp,
    session_id: String,
    pinned: bool,
) -> Result<SessionMetaReceipt, String> {
    edit_and_announce(app, move |run_dir| {
        set_agent_session_pinned_in_dir(run_dir, &session_id, pinned)
    })
    .await
}

/// An empty `title` brings the automatic one back.
pub async fn rename_agent_session(
    app: &DesktopApp,
    session_id: String,
    title: String,
) -> Result<SessionMetaReceipt, String> {
    edit_and_announce(app, move |run_dir| {
        rename_agent_session_in_dir(run_dir, &session_id, &title)
    })
    .await
}

/// Goes back to the title taken from the conversation
/// ([`SessionListItem::auto_title`](super::SessionListItem::auto_title)).
pub async fn restore_auto_session_title(
    app: &DesktopApp,
    session_id: String,
) -> Result<SessionMetaReceipt, String> {
    rename_agent_session(app, session_id, String::new()).await
}
