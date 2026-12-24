//! The assistant that floats over the desktop: a ball, a bar, or a card, as
//! the backend says. The window is `windows`' part.

mod asking;
mod bar;
mod card;
mod composer;
mod controls;
pub(crate) mod conversation;
mod frame;
mod motion;
mod notices;
mod orb;
mod state;
mod status;
mod turn;

use kiki_desktop_core::capsule::layout::{CapsuleState, SHADOW_PAD};
use nsh_core::prelude::*;

use crate::{store::store, theme};
pub use asking::Asking;
use state::Capsule;

/// The capsule's content. It is there from the first time the window shows, so
/// the root provides [`Asking`] for the questions that come before.
pub fn capsule() -> impl IntoElement {
    let store = store();
    let asking = use_context::<Asking>().unwrap_or_else(|| Asking::follow(store));
    let on = Capsule::new(store, asking);
    let mode = computed(move || store.capsule.with(|c| c.mode));
    // The room around it is for the shadow, and the desktop's to press.
    view()
        .flex_1()
        .items_start()
        .p(px(SHADOW_PAD as f32))
        .font_family(theme::TEXT)
        .pointer_events(PointerEvents::BoxNone)
        .child(when(
            move || mode.get() == CapsuleState::Orb,
            move || orb::orb(on),
        ))
        .child(when(
            move || mode.get() == CapsuleState::Collapsed,
            move || bar::bar(on),
        ))
        .child(when(
            move || mode.get() == CapsuleState::Expanded && !asking.alone(),
            move || card::card(on),
        ))
        .child(when(
            move || mode.get() == CapsuleState::Expanded && asking.alone(),
            move || asking::alone(on),
        ))
}
