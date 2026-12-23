//! Tells the UI when session journals change.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::{task::JoinHandle, time::MissedTickBehavior};

use super::{
    SessionsChangedEvent,
    digest::{SessionStamp, session_digest},
    files::{discover_session_files, is_being_written},
    run_dir_from_state,
};
use crate::host::{DesktopApp, DesktopEvent};

const SCAN_INTERVAL: Duration = Duration::from_millis(700);

/// Keeps [`watch_sessions`] going. Dropping it stops the watch.
#[derive(Debug)]
#[must_use = "the watch stops when this is dropped"]
pub struct SessionWatch(JoinHandle<()>);

impl Drop for SessionWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Emits [`DesktopEvent::SessionsChanged`] whenever a journal appears, grows or
/// goes away, and when a running session ends. Hold it while a view of the
/// sessions is open.
///
/// What the journals looked like is noted before this returns, so a list read
/// afterwards misses nothing.
pub fn watch_sessions(app: &DesktopApp) -> SessionWatch {
    let run_dir = run_dir_from_state(app);
    let watcher = app.clone();
    let stamps: HashMap<PathBuf, SessionStamp> = discover_session_files(&run_dir)
        .into_iter()
        .map(|path| {
            let stamp = SessionStamp::of(&path);
            (path, stamp)
        })
        .collect();
    SessionWatch(app.spawn(async move {
        let mut seen = scan(&run_dir, HashMap::new()).await;
        let moved = moved(&stamps, &seen);
        if !moved.is_empty() {
            watcher.emit(DesktopEvent::SessionsChanged(moved));
        }
        let mut interval = tokio::time::interval(SCAN_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let before = seen.clone();
            seen = scan(&run_dir, seen).await;
            let changes = changes(&before, &seen);
            if !changes.is_empty() {
                watcher.emit(DesktopEvent::SessionsChanged(changes));
            }
        }
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    stamp: SessionStamp,
    running: bool,
    /// `None` for a file that is not a session.
    session_id: Option<String>,
}

async fn scan(run_dir: &Path, before: HashMap<PathBuf, Seen>) -> HashMap<PathBuf, Seen> {
    let run_dir = run_dir.to_path_buf();
    let kept = before.clone();
    tokio::task::spawn_blocking(move || {
        discover_session_files(&run_dir)
            .into_iter()
            .map(|path| {
                let stamp = SessionStamp::of(&path);
                let previous = before.get(&path);
                // A writer that starts also writes, so an unchanged journal that
                // had none has none still.
                if let Some(previous) = previous
                    && previous.stamp == stamp
                    && !previous.running
                {
                    return (path, previous.clone());
                }
                let session_id = session_digest(&run_dir, &path).map(|digest| digest.session_id);
                let running = session_id
                    .as_deref()
                    .is_some_and(|id| is_being_written(&path, id));
                let seen = Seen {
                    stamp,
                    running,
                    session_id,
                };
                (path, seen)
            })
            .collect()
    })
    .await
    .unwrap_or(kept)
}

/// What happened between noting `stamps` and the first scan. A journal that went
/// away in between was never read, so it is named after its file.
fn moved(stamps: &HashMap<PathBuf, SessionStamp>, seen: &HashMap<PathBuf, Seen>) -> SessionsChangedEvent {
    let mut updated: Vec<String> = seen
        .iter()
        .filter(|(path, seen)| stamps.get(*path) != Some(&seen.stamp))
        .filter_map(|(_, seen)| seen.session_id.clone())
        .collect();
    updated.sort();
    let mut removed: Vec<String> = stamps
        .keys()
        .filter(|path| !seen.contains_key(*path))
        .filter_map(|path| path.file_stem()?.to_str().map(ToOwned::to_owned))
        .collect();
    removed.sort();
    SessionsChangedEvent { updated, removed }
}

fn changes(before: &HashMap<PathBuf, Seen>, after: &HashMap<PathBuf, Seen>) -> SessionsChangedEvent {
    let mut updated: Vec<String> = after
        .iter()
        .filter(|(path, seen)| before.get(*path) != Some(*seen))
        .filter_map(|(_, seen)| seen.session_id.clone())
        .collect();
    let mut removed: Vec<String> = before
        .iter()
        .filter(|(path, _)| !after.contains_key(*path))
        .filter_map(|(_, seen)| seen.session_id.clone())
        .collect();
    updated.sort();
    removed.sort();
    SessionsChangedEvent { updated, removed }
}
