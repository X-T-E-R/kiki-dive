//! The action that waits for the user's permission. The service waits for the
//! answer here as long as the app runs, so the question comes up whatever the
//! capsule shows, hidden included. It never takes the keyboard, and once it is
//! over the capsule is as it was.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiki_dive_runtime::config::CapsuleStyle;
use kiki_desktop_core::{
    DesktopApp,
    capsule::{self, CapsuleStateEvent, layout::CapsuleState},
    commands::{self, PendingConfirmation},
};
use nsh_core::{LiveRegion, prelude::*};

use super::{
    card::sheet,
    controls::{strip, strip_text, text_button},
    state::Capsule,
};
use crate::{store::Store, theme::frame};

/// A question comes up under a pointer that is on its way to something else.
const ARMS_AFTER: Duration = Duration::from_millis(600);
const COUNTS_EVERY: Duration = Duration::from_millis(250);
/// When the window could not be brought up.
const TRIES_AGAIN: Duration = Duration::from_secs(1);
const LOOKS_AGAIN: Duration = Duration::from_millis(5);

/// How the capsule was before a question brought it up.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Before {
    visible: bool,
    mode: CapsuleState,
    /// What the settings said then: what they say otherwise later is a choice
    /// the user made in the meantime.
    kept_visible: bool,
    kept_style: CapsuleStyle,
}

impl Before {
    fn of(app: &DesktopApp, now: &CapsuleStateEvent) -> Self {
        // The store may not have heard of the latest choice yet.
        let ui = app.load_config().ui;
        Self {
            visible: now.visible,
            mode: now.mode,
            kept_visible: ui.capsule_visible,
            kept_style: ui.capsule_style,
        }
    }

    fn restore(self, app: &DesktopApp) -> Result<CapsuleStateEvent, String> {
        let ui = app.load_config().ui;
        let now = capsule::current_state(app);
        let visible = if ui.capsule_visible == self.kept_visible {
            self.visible
        } else {
            ui.capsule_visible
        };
        let mode = if self.mode == CapsuleState::Expanded || ui.capsule_style == self.kept_style {
            self.mode
        } else {
            commands::capsule_mode_from_style(ui.capsule_style)
        };
        if visible {
            capsule::show(app, mode, now.anchor, None, now.position, false)
        } else {
            capsule::hide(app, mode, now.anchor, now.position)
        }
    }
}

/// An answer that did not reach the service.
#[derive(Clone, Debug, PartialEq)]
struct Unheard {
    question: String,
    why: SharedString,
}

/// Follows the question. `Copy`, as [`Store`] is.
#[derive(Clone, Copy)]
pub struct Asking {
    store: Store,
    before: Signal<Option<Before>>,
    unheard: Signal<Option<Unheard>>,
    /// The question answered and what with, until the service says it is over.
    answer: Signal<Option<(String, bool)>>,
    moving: Stored<bool>,
    owner: Owner,
}

impl Asking {
    /// Brings the capsule up for questions while the current owner lives.
    pub fn follow(store: Store) -> Self {
        let this = Self {
            store,
            before: signal(None),
            unheard: signal(None),
            answer: signal(None),
            moving: stored(false),
            owner: Owner::current(),
        };
        let asks = computed(move || this.asks());
        let shown = computed(move || store.capsule.with(|c| (c.visible, c.mode)));
        effect(move || {
            let _ = (asks.get(), shown.get());
            untracked(|| this.arrange());
        });
        this
    }

    /// Follows it whether there is something the user has to see.
    pub fn asks(self) -> bool {
        self.store.confirmation.with(Option::is_some) || self.unheard.with(Option::is_some)
    }

    /// Follows it whether the card is there for the question alone.
    pub fn alone(self) -> bool {
        self.before.with(Option::is_some)
    }

    /// Brings the capsule up, or puts it back.
    fn arrange(self) {
        if self.moving.get() {
            return;
        }
        let app = self.store.app();
        let now = capsule::current_state(&app);
        let open = now.visible && now.mode == CapsuleState::Expanded;
        let (asks, before) = (self.asks(), self.before.get());
        match before {
            _ if asks && !open => {
                self.before
                    .set(Some(before.unwrap_or_else(|| Before::of(&app, &now))));
                self.place(true, |app| {
                    let now = capsule::current_state(app);
                    let card = CapsuleState::Expanded;
                    capsule::show(app, card, now.anchor, None, now.position, false)
                });
            }
            Some(before) if !asks => self.place(false, move |app| before.restore(app)),
            _ => {}
        }
    }

    fn place(
        self,
        up: bool,
        command: impl FnOnce(&DesktopApp) -> Result<CapsuleStateEvent, String> + Send + 'static,
    ) {
        self.moving.replace(true);
        let call = self.store.call(move |app| async move { command(&app) });
        self.task(async move {
            match call.await {
                // What is on screen follows the event, which is on its way.
                Ok(placed) => {
                    let shown = self.store.capsule;
                    while shown.with_untracked(|c| c.layout_revision < placed.layout_revision) {
                        timer(LOOKS_AGAIN).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(up, "the capsule did not follow the question: {error}");
                    if up {
                        timer(TRIES_AGAIN).await;
                    }
                }
            }
            if !up {
                self.before.set(None);
            }
            self.moving.replace(false);
            untracked(|| self.arrange());
        });
    }

    fn task(self, future: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(future);
        });
    }

    fn answer(self, question: &PendingConfirmation, allow: bool) {
        let (id, key) = (question.id, question.id.to_string());
        if self
            .answer
            .with_untracked(|a| a.as_ref().is_some_and(|a| a.0 == key))
        {
            return;
        }
        batch(|| {
            self.unheard.set(None);
            self.answer.set(Some((key.clone(), allow)));
        });
        let call = self
            .store
            .call(move |app| async move { commands::answer_confirmation(&app, id, allow).await });
        self.task(async move {
            if let Err(why) = call.await {
                batch(|| {
                    self.answer.set(None);
                    self.unheard.set(Some(Unheard {
                        question: key,
                        why: why.into(),
                    }));
                });
            }
        });
    }
}

/// The card with nothing but the question, for when the user has not opened it.
pub fn alone(on: Capsule) -> impl IntoElement {
    sheet(on, "等你允许")
        .child(
            view()
                .h(px(32.0))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(4.0))
                .window_drag(true)
                .child(on.frame.mark(22.0))
                .child(
                    text("助手在等你允许")
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(frame::INK),
                ),
        )
        .child(question(on))
}

/// The question, and what became of the last answer if it was not heard.
pub fn question(on: Capsule) -> impl IntoElement {
    let asking = on.asking;
    let waits = asking.store.confirmation;
    // Of an earlier question it comes first, else under the buttons.
    let earlier = computed(move || {
        let waits = waits.with(|q| q.as_ref().map(|q| q.id.to_string()));
        asking.unheard.with(|u| {
            u.as_ref()
                .is_some_and(|u| waits.is_some_and(|id| id != u.question))
        })
    });
    let failed = computed(move || asking.unheard.with(Option::is_some));
    view()
        .flex_shrink_0()
        .gap(px(8.0))
        .child(when(earlier, move || unheard(asking)))
        .child(each(
            move || waits.with(|q| q.iter().cloned().collect::<Vec<_>>()),
            |q: &PendingConfirmation| q.id.to_string(),
            move |q, _| ask(asking, q),
        ))
        .child(when(
            move || failed.get() && !earlier.get(),
            move || unheard(asking),
        ))
}

fn unheard(asking: Asking) -> impl IntoElement {
    strip(frame::STOP)
        .accessibility_live_region(|| LiveRegion::Assertive)
        .child(strip_text(move || {
            asking
                .unheard
                .with(|u| u.as_ref().map(|u| u.why.clone()).unwrap_or_default())
        }))
        .child(text_button("知道了").on_press(move || asking.unheard.set(None)))
}

fn ask(asking: Asking, question: ReadSignal<PendingConfirmation>) -> impl IntoElement {
    let armed = signal(false);
    set_timeout(ARMS_AFTER, move || armed.set(true));
    let left = signal(question.with_untracked(seconds_left));
    spawn(async move {
        loop {
            timer(COUNTS_EVERY).await;
            left.set(question.with_untracked(seconds_left));
        }
    });
    let given = computed(move || {
        let id = question.with(|q| q.id.to_string());
        asking
            .answer
            .with(|a| a.as_ref().filter(|a| a.0 == id).map(|a| a.1))
    });
    let ready = computed(move || {
        armed.get() && given.get().is_none() && left.get().is_some_and(|left| left > 0)
    });
    let choice = move |name: &'static str, allow: bool| {
        text_button(name)
            .h(px(30.0))
            .px(px(16.0))
            .disabled(move || !ready.get())
            .busy(move || given.get() == Some(allow))
            .on_press(move || question.with_untracked(|q| asking.answer(q, allow)))
    };
    view()
        .role(AccessibilityRole::AlertDialog)
        .label("需要你允许")
        .accessibility_live_region(|| LiveRegion::Assertive)
        .gap(px(6.0))
        .p(px(12.0))
        .rounded(px(11.0))
        .border_1()
        .border_color(frame::HOT)
        .bg(frame::FIELD)
        .child(
            text(move || question.with(|q| SharedString::from(q.summary.clone())))
                .text_size(px(15.0))
                .line_height(px(22.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(frame::INK),
        )
        .child(about("对象", question, |q| q.target.as_deref()))
        .child(about("应用", question, |q| q.application.as_deref()))
        .child(about("内容", question, |q| q.effect.as_deref()))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(
                    text(move || match left.get() {
                        None => SharedString::from("稍等，马上可以选择"),
                        Some(0) => "已超时，自动拒绝".into(),
                        Some(left) => format!("{left} 秒后自动拒绝").into(),
                    })
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(12.0))
                    .text_color(frame::MUTED),
                )
                .child(choice("拒绝", false))
                .child(
                    choice("允许", true)
                        .bg(frame::INK)
                        .border_color(frame::INK)
                        .text_color(frame::PAPER),
                ),
        )
}

/// One thing known about the action. A long one scrolls: the buttons stay.
fn about(
    name: &'static str,
    question: ReadSignal<PendingConfirmation>,
    of: impl Fn(&PendingConfirmation) -> Option<&str> + Copy + 'static,
) -> impl IntoElement {
    let told = computed(move || {
        question.with(|q| SharedString::from(of(q).unwrap_or_default().trim().to_owned()))
    });
    when(
        move || told.with(|t| !t.is_empty()),
        move || {
            view()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .child(
                    text(name)
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .line_height(px(18.0))
                        .text_color(frame::MUTED),
                )
                .child(
                    scroll().flex_1().min_w(px(0.0)).max_h(px(108.0)).child(
                        text(told)
                            .text_size(px(12.0))
                            .line_height(px(18.0))
                            .text_color(frame::INK)
                            .selectable(true),
                    ),
                )
        },
    )
}

fn seconds_left(question: &PendingConfirmation) -> Option<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as u64);
    question
        .expires_at_ms
        .map(|at| at.saturating_sub(now).div_ceil(1000))
}
