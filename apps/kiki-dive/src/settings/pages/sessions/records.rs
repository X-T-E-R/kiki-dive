//! What the page has read from disk, and how it reads it again.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use kiki_desktop_core::session_trace::{self, ListAgentSessionsParams, SessionStatus};
use nsh_core::prelude::*;

use super::{
    catalog::{Engine, Entry, Folds, Shelf, matching},
    trace::{Shared, Shot, Trace},
};
use crate::store::Store;

/// Pictures kept of the conversation on screen: they are whole screenshots.
const KEPT: usize = 48;

#[derive(Clone, Copy)]
pub struct Records {
    pub store: Store,
    /// Of the page: a row that starts something may be gone before it ends.
    pub owner: Owner,

    /// None until they were read once.
    pub entries: Signal<Option<Vec<Shared<Entry>>>>,
    /// The user waits for them to be read.
    pub waiting: Signal<bool>,
    reading: Stored<bool>,
    /// Something changed while it was reading.
    again: Stored<bool>,
    /// Why the list could not be read, or an action on it failed.
    pub problem: Signal<Option<SharedString>>,

    pub shelf: Signal<Shelf>,
    pub engine: Signal<Engine>,
    pub query: Signal<String>,
    pub folds: Signal<Folds>,
    pub shown: Memo<Vec<Shared<Entry>>>,
    pub selected: Signal<Option<SharedString>>,
    pub current: Memo<Option<Shared<Entry>>>,

    /// The conversation being renamed, and the one asked about deleting.
    pub renaming: Signal<Option<SharedString>>,
    pub deleting: Signal<Option<SharedString>>,
    /// Those with a change on its way.
    pub changing: Signal<HashSet<SharedString>>,

    /// The timeline, and which conversation it is of.
    pub trace: Signal<Option<(SharedString, Shared<Trace>)>>,
    pub trace_problem: Signal<Option<SharedString>>,
    trace_reading: Stored<Option<SharedString>>,
    trace_again: Stored<bool>,
    /// The groups and steps that are open.
    pub open: Signal<HashSet<SharedString>>,

    pictures: Signal<HashMap<SharedString, Picture>>,
    kept: Stored<VecDeque<SharedString>>,
    /// The screenshot shown over the window.
    pub viewing: Signal<Option<SharedString>>,

    pub now: Signal<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Picture {
    Reading,
    Ready {
        source: SharedString,
        width: u32,
        height: u32,
        bytes: u64,
    },
    Failed(SharedString),
}

fn now() -> i64 {
    nsh_core::time::unix_ms() as i64
}

impl Records {
    pub fn new(store: Store) -> Self {
        let entries = signal(None::<Vec<Shared<Entry>>>);
        let (shelf, engine) = (signal(Shelf::default()), signal(Engine::default()));
        let query = signal(String::new());
        let selected = signal(None::<SharedString>);
        let shown = computed(move || {
            entries.with(|entries| {
                let entries = entries.as_deref().unwrap_or_default();
                query.with(|q| matching(entries, shelf.get(), engine.get(), q))
            })
        });
        let current = computed(move || {
            let id = selected.get()?;
            entries.with(|entries| entries.as_ref()?.iter().find(|e| e.id == id).cloned())
        });
        let records = Records {
            store,
            owner: Owner::current(),
            entries,
            waiting: signal(true),
            reading: stored(false),
            again: stored(false),
            problem: signal(None),
            shelf,
            engine,
            query,
            folds: signal(Folds::default()),
            shown,
            selected,
            current,
            renaming: signal(None),
            deleting: signal(None),
            changing: signal(HashSet::new()),
            trace: signal(None),
            trace_problem: signal(None),
            trace_reading: stored(None),
            trace_again: stored(false),
            open: signal(HashSet::new()),
            pictures: signal(HashMap::new()),
            kept: stored(VecDeque::new()),
            viewing: signal(None),
            now: signal(now()),
        };
        records.follow();
        records
    }

    fn follow(self) {
        // Before the first read: it tells of what changes after that.
        stored(session_trace::watch_sessions(&self.store.app()));

        let reads = computed(move || {
            let readable = |e: &&Shared<Entry>| e.is_readable();
            self.current.with(|e| e.as_ref().filter(readable).map(|e| e.id.clone()))
        });
        effect(move || {
            if let Some(id) = reads.get() {
                untracked(|| self.read_trace(id));
            }
        });
        effect(move || {
            let changed = self.store.sessions.get();
            untracked(|| {
                self.refresh();
                let of =
                    |id: &SharedString| changed.is_none_or(|c| c.updated.iter().any(|changed| changed == id.as_str()));
                if let Some(id) = reads.get().filter(of) {
                    self.read_trace(id);
                }
            });
        });

        // One of those listed is always the one shown.
        effect(move || {
            let first = self.shown.with(|shown| {
                let kept = self.selected.with_untracked(|selected| {
                    let id = selected.as_ref()?;
                    shown.iter().find(|e| e.id == *id)
                });
                kept.or(shown.first()).map(|e| e.id.clone())
            });
            if self.entries.with_untracked(Option::is_some)
                && self.selected.with_untracked(|selected| *selected != first)
            {
                self.select(first);
            }
        });

        // For how long ago things were.
        set_interval(Duration::from_secs(30), move || self.now.set(now()));
    }

    /// Runs `task` for as long as the page is there.
    pub fn spawn(self, task: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(task);
        });
    }

    pub fn select(self, id: Option<SharedString>) {
        if self.selected.with_untracked(|selected| *selected == id) {
            return;
        }
        batch(|| {
            self.selected.set(id);
            self.trace.set(None);
            self.trace_problem.set(None);
            self.open.set(HashSet::new());
            self.pictures.set(HashMap::new());
            self.viewing.set(None);
        });
        self.kept.replace(VecDeque::new());
    }

    /// Reads the list. What changes meanwhile has it read once more.
    pub fn refresh(self) {
        if self.reading.replace(true) {
            self.again.replace(true);
            return;
        }
        self.spawn(async move {
            loop {
                self.again.replace(false);
                let read = self.store.call(|app| async move {
                    let params = ListAgentSessionsParams {
                        archived: Some("all".to_owned()),
                        ..ListAgentSessionsParams::default()
                    };
                    let list = session_trace::list_agent_sessions(&app, Some(params)).await?;
                    Ok(list
                        .sessions
                        .into_iter()
                        .map(|item| Shared::new(Entry::from(item)))
                        .collect::<Vec<_>>())
                });
                let read = read.await;
                batch(|| match read {
                    Ok(entries) => {
                        self.now.set(now());
                        self.entries.set(Some(entries));
                    }
                    Err(message) => self.problem.set(Some(message.into())),
                });
                if !self.again.get() {
                    break;
                }
            }
            self.reading.replace(false);
            self.waiting.set(false);
        });
    }

    /// Reads the timeline of `id`, keeping the one shown until it is there.
    pub fn read_trace(self, id: SharedString) {
        if self.trace_reading.with(|reading| reading.as_ref() == Some(&id)) {
            self.trace_again.replace(true);
            return;
        }
        self.trace_reading.replace(Some(id.clone()));
        self.spawn(async move {
            loop {
                self.trace_again.replace(false);
                let session = id.to_string();
                let read = self
                    .store
                    .call(|app| async move {
                        session_trace::get_agent_session_detail(&app, session)
                            .await
                            .map(|detail| Shared::new(Trace::from(detail)))
                    })
                    .await;
                // Another one was selected, or this one twice.
                let wanted = self.trace_reading.with(|reading| reading.as_ref() == Some(&id))
                    && self.selected.with_untracked(|s| s.as_ref() == Some(&id));
                if !wanted {
                    break;
                }
                batch(|| match read {
                    Ok(trace) => {
                        self.trace_problem.set(None);
                        self.trace.set(Some((id.clone(), trace)));
                    }
                    Err(message) => self.trace_problem.set(Some(message.into())),
                });
                if !self.trace_again.get() {
                    break;
                }
            }
            if self.trace_reading.with(|reading| reading.as_ref() == Some(&id)) {
                self.trace_reading.replace(None);
            }
        });
    }

    /// Runs `command` on conversation `id`; what it did comes as an event. One
    /// change of a conversation at a time.
    pub fn change<C, F, T>(self, id: SharedString, command: C)
    where
        C: FnOnce(kiki_desktop_core::DesktopApp, String) -> F + Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        if !untracked(|| self.changing.with(|c| c.contains(&id))) {
            self.changing.update(|c| {
                c.insert(id.clone());
            });
            self.problem.set(None);
            let session = id.to_string();
            let call = self.store.call(move |app| command(app, session));
            self.store.finish(self.owner, "会话没有改动", call, move |done| {
                self.changing.update(|c| {
                    c.remove(&id);
                });
                if let Err(message) = done {
                    self.problem.set(Some(message.into()));
                }
            });
        }
    }

    pub fn pin(self, entry: &Entry) {
        let pinned = !entry.pinned;
        self.change(entry.id.clone(), move |app, id| async move {
            session_trace::set_agent_session_pinned(&app, id, pinned).await
        });
    }

    pub fn archive(self, entry: &Entry) {
        let archived = !entry.archived;
        self.change(entry.id.clone(), move |app, id| async move {
            session_trace::set_agent_session_archived(&app, id, archived).await
        });
    }

    /// An empty title gives back the one made from the first message.
    pub fn rename(self, entry: &Entry, title: &str) {
        let title = title.trim().to_owned();
        let same = if title.is_empty() {
            !entry.renamed
        } else {
            title == entry.title.as_str()
        };
        if !same {
            self.change(entry.id.clone(), move |app, id| async move {
                session_trace::rename_agent_session(&app, id, title).await
            });
        }
    }

    pub fn restore_title(self, entry: &Entry) {
        self.change(entry.id.clone(), |app, id| async move {
            session_trace::restore_auto_session_title(&app, id).await
        });
    }

    pub fn delete(self, id: SharedString) {
        self.deleting.set(None);
        self.change(id, |app, id| async move {
            session_trace::delete_agent_session(&app, id).await
        });
    }

    pub fn toggle(self, id: &SharedString) {
        self.open.update(|open| {
            if !open.remove(id) {
                open.insert(id.clone());
            }
        });
    }

    pub fn picture(self, shot: &Shot) -> Option<Picture> {
        if let Some(why) = &shot.missing {
            return Some(Picture::Failed(why.clone()));
        }
        self.pictures.with(|p| p.get(&shot.media).cloned())
    }

    /// Reads the picture of `shot`, once, for as long as its conversation is
    /// the one shown.
    pub fn want(self, shot: &Shot) {
        let media = shot.media.clone();
        let known = self.pictures.with_untracked(|p| p.contains_key(&media));
        let Some(session) = self.selected.get_untracked().filter(|_| !known) else {
            return;
        };
        if shot.missing.is_some() {
            return;
        }
        self.kept.with(|kept| kept.push_back(media.clone()));
        let beyond = self.kept.with(|kept| kept.len()).saturating_sub(KEPT);
        let dropped: Vec<_> = self.kept.with(|kept| kept.drain(..beyond).collect());
        self.pictures.update(|p| {
            for old in &dropped {
                p.remove(old);
            }
            p.insert(media.clone(), Picture::Reading);
        });
        let (of, id) = (session.to_string(), media.to_string());
        let call = self.store.call(|app| async move {
            let read = session_trace::read_agent_session_media(&app, of, id).await?;
            Ok(Picture::Ready {
                source: read.data_url.into(),
                width: read.width,
                height: read.height,
                bytes: read.bytes,
            })
        });
        self.spawn(async move {
            let picture = call.await.unwrap_or_else(|why| Picture::Failed(why.into()));
            if self.selected.with_untracked(|s| s.as_ref() == Some(&session)) {
                self.pictures.update(|p| {
                    if let Some(waiting) = p.get_mut(&media) {
                        *waiting = picture;
                    }
                });
            }
        });
    }

    pub fn read_picture_again(self, shot: &Shot) {
        self.kept.with(|kept| kept.retain(|m| *m != shot.media));
        self.pictures.update(|p| {
            p.remove(&shot.media);
        });
        self.want(shot);
    }

    pub fn is_running(self) -> bool {
        self.current
            .with(|e| e.as_ref().is_some_and(|e| e.status == SessionStatus::Running))
    }
}
