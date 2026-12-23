//! 外观与提示: the capsule, the theme, and what is shown while the assistant
//! works.

mod capsule;
mod keystrokes;
mod placement;
mod pointer;
mod steps;

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use crate::{
    setting,
    settings::{
        bound::{segmented_row, toggle_row},
        job::{Job, failure},
        page_title,
    },
    store::store,
    ui::{ButtonTone, Icon, button, setting_row, settings_group},
};

pub fn page() -> impl IntoElement {
    let store = store();
    let reset = Job::new(store, "提示没有恢复默认");
    let preview = Job::new(store, "试看操作提示时出错");
    view()
        .gap(px(18.0))
        .child(page_title(
            "外观与提示",
            None::<View>,
            Some(
                button()
                    .label("恢复提示默认")
                    .icon(Icon::RotateCcw)
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .busy(reset.busy)
                    .on_press(move || {
                        reset.run(
                            |app| async move { commands::reset_feedback_defaults(&app).await },
                            move |receipt| {
                                store.take_receipt(receipt);
                                Ok(())
                            },
                            |()| {},
                        );
                    }),
            ),
        ))
        .child(failure(reset.error))
        .child(capsule::group(store))
        .child(
            settings_group()
                .child(segmented_row(
                    "appearance-theme",
                    "界面外观",
                    setting!(ui.theme),
                    &[("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")],
                ))
                .child(toggle_row(
                    "appearance-reduced-motion",
                    "减弱动效",
                    setting!(ui.feedback.reduced_motion),
                )),
        )
        .child(
            settings_group().child(
                setting_row()
                    .id("appearance-preview")
                    .title("试看操作提示")
                    .error(preview.error)
                    .child(
                        button()
                            .label(move || {
                                if preview.busy.get() {
                                    "正在试看…"
                                } else {
                                    "试看"
                                }
                            })
                            .icon(Icon::Play)
                            .small(true)
                            .busy(preview.busy)
                            .on_press(move || {
                                preview.run(
                                    |app| async move { commands::preview_feedback(&app, None).await },
                                    Ok,
                                    |()| {},
                                );
                            }),
                    ),
            ),
        )
        .child(pointer::section(store))
        .child(keystrokes::section(store))
        .child(steps::section(store))
        .child(placement::section(store))
}

/// The names of what is on, for a folded section.
fn listed(shown: &[(bool, &str)]) -> Option<SharedString> {
    let on: Vec<&str> = shown.iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect();
    Some(if on.is_empty() {
        "已全部隐藏".into()
    } else {
        on.join("、").into()
    })
}
