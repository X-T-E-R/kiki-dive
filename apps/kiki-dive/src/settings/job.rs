//! What a page asks of the backend, with how it goes.

use kiki_desktop_core::DesktopApp;
use nsh_core::prelude::*;

use crate::{store::Store, theme};

/// Something a page asks of the backend, one at a time. It is done and its failure
/// told even when the page is left.
#[derive(Clone, Copy)]
pub struct Job {
    store: Store,
    /// Where `busy` and `error` show.
    page: Owner,
    undone: &'static str,
    pub busy: Signal<bool>,
    pub error: Signal<Option<SharedString>>,
}

impl Job {
    /// `undone` says what did not happen, for when the page is gone by then.
    pub fn new(store: Store, undone: &'static str) -> Self {
        Self {
            store,
            page: Owner::current(),
            undone,
            busy: signal(false),
            error: signal(None),
        }
    }

    /// Runs `command` once what was changed is saved. `take` gets its answer, page or
    /// no page, and may find that it is a failure; `done` follows only on the page.
    /// The error stays until the next run.
    pub fn run<F, T, D>(
        self,
        command: impl FnOnce(DesktopApp) -> F + Send + 'static,
        take: impl FnOnce(T) -> Result<D, String> + 'static,
        done: impl FnOnce(D) + 'static,
    ) where
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
        D: 'static,
    {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        let answer = self.store.call_saved(command);
        let answer = async move { answer.await.and_then(take) };
        self.store.finish(self.page, self.undone, answer, move |answer| {
            self.busy.set(false);
            match answer {
                Ok(answer) => done(answer),
                Err(message) => self.error.set(Some(message.into())),
            }
        });
    }
}

/// Why something did not work, near it.
pub fn failure(error: impl IntoReactive<Option<SharedString>>) -> impl IntoElement {
    let error = error.into_reactive();
    let error = computed(move || error.get());
    when(
        move || error.with(Option::is_some),
        move || {
            text(move || error.get().unwrap_or_default())
                .role(AccessibilityRole::Alert)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme::DANGER)
                .selectable(true)
        },
    )
}
