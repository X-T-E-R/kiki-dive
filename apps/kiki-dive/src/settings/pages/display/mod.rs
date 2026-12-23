//! 屏幕与画质: the screens tasks may see, and what of them is sent.

mod capture;
mod found;
mod monitors;
mod screenshot;
mod sharing;
pub(super) mod used;
mod video;

use nsh_core::prelude::*;

use crate::{
    settings::page_title,
    store::store,
    theme,
    ui::{ButtonTone, Icon, Tone, button, notice},
};

pub fn page() -> impl IntoElement {
    let store = store();
    let found = found::Found::new(store);
    found.read();
    view()
        .gap(px(18.0))
        .child(page_title(
            "屏幕与画质",
            None::<View>,
            Some(
                button()
                    .label(move || {
                        if found.reading.get() {
                            "正在检测..."
                        } else {
                            "重新检测"
                        }
                    })
                    .icon(Icon::RefreshCw)
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .busy(found.reading)
                    .on_press(move || found.read()),
            ),
        ))
        .child(when(
            move || found.problem.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Warn)
                    .title(move || found.problem.get().unwrap_or_default())
            },
        ))
        .child(monitors::monitors(store, found))
        .child(sharing::sharing(store, found))
        .child(video::video(store))
        .child(screenshot::screenshot(store))
        .child(capture::capture(store))
}

/// The name of a control that shares its row.
fn caption(words: &'static str) -> Text {
    text(words)
        .text_size(px(12.5))
        .text_color(theme::INK_SECONDARY)
}
