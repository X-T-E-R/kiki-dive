//! 会话记录: the conversations kept on disk, in the whole window.

mod catalog;
mod format;
mod lightbox;
mod list;
mod records;
mod retention;
mod shots;
mod timeline;
mod trace;

use nsh_core::prelude::*;

use crate::store::store;

pub fn page() -> impl IntoElement {
    let store = store();
    let records = records::Records::new(store);
    let cleanup = retention::Cleanup::new(records);
    view()
        .test_id("sessions-viewer")
        .flex_1()
        .min_h(px(0.0))
        .flex_row()
        .child(list::sidebar(records, cleanup.open))
        .child(timeline::timeline(records))
        .child(when(
            move || records.viewing.with(Option::is_some),
            move || lightbox::lightbox(records),
        ))
        .child(when(cleanup.open, move || retention::dialog(cleanup)))
}
