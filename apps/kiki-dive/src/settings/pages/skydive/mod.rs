//! SkyDive: how it connects, and how it runs a task.

mod access;
mod address;
mod login;
mod relay;
mod session;
mod status;
mod tuning;

use kiki_desktop_core::{
    assistant_power::{AssistantEngineKind, default_engine_from_config},
    commands,
};
use nsh_core::prelude::*;

use crate::{
    setting,
    settings::{bound::Setting, default_engine_badge, page_title},
    store::store,
    theme,
    ui::{effort_slider, setting_row, settings_group},
};

pub fn page() -> impl IntoElement {
    let store = store();
    let default = store.setting(|c| default_engine_from_config(c) == AssistantEngineKind::Skydive);
    let access = access::Access::new(store);
    view()
        .gap(px(18.0))
        .child(page_title(
            "SkyDive",
            Some(default_engine_badge(move || default.get())),
            None::<View>,
        ))
        .child(access::panel(access))
        .child(settings_group().child(effort()))
        .child(when(access.ready, move || status::status(access)))
        .child(session::session(store))
        .child(tuning::motion(store))
        .child(tuning::details(store))
}

fn effort() -> impl IntoElement {
    const ID: &str = "skydive-reasoning-effort";
    const AT: Setting<String> = setting!(skydive.reasoning_effort);
    let store = store();
    setting_row().id(ID).title("思考强度").stacked(true).child(
        effort_slider()
            .label("思考强度")
            .value(store.setting(|c| SharedString::from((AT.get)(c))))
            .on_change(move |value: &SharedString| {
                let value = value.to_string();
                store.set(ID, move |c| (AT.set)(c, value.clone()));
            }),
    )
}

/// A line of small text.
fn line(words: impl IntoReactive<SharedString>) -> Text {
    text(words)
        .text_size(px(12.0))
        .line_height(px(17.0))
        .text_color(theme::INK_SECONDARY)
}

/// Why something did not work, beside what was asked.
fn failure(words: impl IntoReactive<SharedString>) -> Text {
    line(words)
        .role(AccessibilityRole::Alert)
        .text_color(theme::DANGER)
        .selectable(true)
}

/// Opens `url` in the browser, or says why it did not.
fn open_in_browser(url: &str) -> Result<(), SharedString> {
    let opened = commands::open_external_url(url);
    if opened.ok {
        Ok(())
    } else {
        Err(format!(
            "未能拉起系统浏览器：{}。您可复制上方授权链接手动打开。",
            opened
                .error
                .as_deref()
                .unwrap_or("没有可用的浏览器")
                .trim_end_matches('。')
        )
        .into())
    }
}
