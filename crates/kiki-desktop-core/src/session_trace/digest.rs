//! Summaries of the journals, kept until the files change, so listing and
//! searching read only what is new.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use super::{
    SessionListItem,
    files::{ReadFailure, is_skydive_session_file, read_session_file},
    skydive::skydive_manifest_path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified: Option<SystemTime>,
}

/// Changes whenever the session's files do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SessionStamp {
    journal: Option<FileStamp>,
    manifest: Option<FileStamp>,
}

impl SessionStamp {
    pub(super) fn of(journal: &Path) -> Self {
        // Not from the directory listing: on Windows its sizes lag behind while a
        // writer keeps the file open.
        let stamp = |path: &Path| {
            fs::metadata(path).ok().map(|meta| FileStamp {
                bytes: meta.len(),
                modified: meta.modified().ok(),
            })
        };
        Self {
            journal: stamp(journal),
            manifest: is_skydive_session_file(journal)
                .then(|| stamp(&skydive_manifest_path(journal)))
                .flatten(),
        }
    }
}

struct Digest {
    stamp: SessionStamp,
    /// `None` for a file that is not a session.
    summary: Option<SessionListItem>,
}

static DIGESTS: LazyLock<Mutex<HashMap<PathBuf, Digest>>> = LazyLock::new(Mutex::default);

fn digests() -> MutexGuard<'static, HashMap<PathBuf, Digest>> {
    DIGESTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the journal says, without the user's metadata. `None` when the file is
/// not a session.
pub(super) fn session_digest(run_dir: &Path, path: &Path) -> Option<SessionListItem> {
    // Taken before reading: a write during the read leaves an old stamp behind,
    // and the next call reads again.
    let stamp = SessionStamp::of(path);
    if let Some(digest) = digests().get(path)
        && digest.stamp == stamp
    {
        return digest.summary.clone();
    }
    let summary = match read_session_file(run_dir, path, false, None) {
        Ok(parsed) => Some(parsed.summary),
        Err(ReadFailure::NotASession) => None,
        Err(ReadFailure::Unreadable(session)) => {
            tracing::warn!(
                path = %path.display(),
                reason = session.summary.read_error.as_deref().unwrap_or_default(),
                "session journal unreadable"
            );
            if !session.damaged {
                return Some(session.summary);
            }
            Some(session.summary)
        }
    };
    digests().insert(
        path.to_path_buf(),
        Digest {
            stamp,
            summary: summary.clone(),
        },
    );
    summary
}

/// Drops the digests of journals that are gone from `run_dir`.
pub(super) fn retain_digests(run_dir: &Path, present: &[PathBuf]) {
    let present: HashSet<&Path> = present.iter().map(PathBuf::as_path).collect();
    digests()
        .retain(|path, _| path.parent() != Some(run_dir) || present.contains(path.as_path()));
}
