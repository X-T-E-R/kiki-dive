//! Which journal belongs to the conversation in progress, or the stopped one
//! that can still be continued.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use super::meta::{load_meta_store_for_read, load_meta_store_strict, save_meta_store_locked, sidecar_meta_lock};

/// Reads the persisted active / stopped-resumable conversation pointer from `sessions-meta.json`.
pub fn load_active_conversation_pointer(
    run_dir: &Path,
) -> Option<crate::assistant_power::ActiveConversationPointer> {
    load_meta_store_for_read(run_dir).active_conversation
}

static IN_MEMORY_ACTIVE_POINTERS: OnceLock<
    Mutex<HashMap<PathBuf, Option<crate::assistant_power::ActiveConversationPointer>>>,
> = OnceLock::new();

fn canonical_run_dir_key(run_dir: &Path) -> PathBuf {
    fs::canonicalize(run_dir).unwrap_or_else(|_| run_dir.to_path_buf())
}

/// Records the authoritative in-process active/resumable conversation pointer for `run_dir`
/// so a transient `sessions-meta.json` write failure never causes retention cleanup to delete
/// the live/latest real session log (`C02/C03`).
pub fn remember_in_memory_active_pointer(
    run_dir: &Path,
    pointer: Option<&crate::assistant_power::ActiveConversationPointer>,
) {
    let key = canonical_run_dir_key(run_dir);
    let map = IN_MEMORY_ACTIVE_POINTERS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(key, pointer.cloned());
    }
}

pub(super) fn get_in_memory_active_pointer(
    run_dir: &Path,
) -> Option<Option<crate::assistant_power::ActiveConversationPointer>> {
    let key = canonical_run_dir_key(run_dir);
    let map = IN_MEMORY_ACTIVE_POINTERS.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock().ok().and_then(|guard| guard.get(&key).cloned())
}

/// Persists (or clears) the active / stopped-resumable conversation pointer in `sessions-meta.json`.
pub fn save_active_conversation_pointer(
    run_dir: &Path,
    pointer: Option<&crate::assistant_power::ActiveConversationPointer>,
) -> Result<(), String> {
    let _guard = sidecar_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut store = load_meta_store_strict(run_dir)?;
    store.active_conversation = pointer.cloned();
    save_meta_store_locked(run_dir, &store)?;
    remember_in_memory_active_pointer(run_dir, pointer);
    Ok(())
}
