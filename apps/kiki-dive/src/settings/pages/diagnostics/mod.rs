//! 诊断与日志: how the local service is, what is wrong, and what to send someone
//! who helps.

mod export;
mod health;
mod issues;
mod log;
mod service;

use nsh_core::prelude::*;

use crate::{
    nav::Page,
    settings::plain_title,
    store::store,
    theme,
    ui::{Icon, button, setting_row, settings_group},
};

pub fn page() -> impl IntoElement {
    let store = store();
    view()
        .gap(px(18.0))
        .child(plain_title("诊断与日志"))
        .child(service::service(store))
        .child(
            settings_group().child(
                setting_row()
                    .id("diagnostics-sessions")
                    .title("会话轨迹查看器")
                    .note(SharedString::from("查看完整操作轨迹、思考链与点击前后截图"))
                    .child(
                        button()
                            .label("打开会话记录")
                            .icon(Icon::History)
                            .small(true)
                            .on_press(move || store.nav.go(Page::Sessions)),
                    ),
            ),
        )
        .child(export::export(store))
        .child(log::log(store))
}

/// Text as a console shows it.
fn mono(words: impl IntoReactive<SharedString>) -> Text {
    text(words)
        .font_family(theme::MONO)
        .text_size(px(11.5))
        .line_height(px(17.0))
        .text_color(theme::ON_CONSOLE)
}
