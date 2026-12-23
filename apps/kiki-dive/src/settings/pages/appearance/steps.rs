//! What is shown of waiting, the browser's steps and annotations.

use nsh_core::prelude::*;

use super::listed;
use crate::{
    setting,
    settings::bound::{Scale, range_row, toggle_row},
    store::Store,
    ui::collapsible_section,
};

pub fn section(store: Store) -> impl IntoElement {
    let glow = store.setting(|c| c.ui.feedback.edge_glow);
    collapsible_section()
        .id("appearance-steps")
        .title("步骤与标注")
        .summary(store.setting(|c| {
            let f = &c.ui.feedback;
            listed(&[
                (f.wait_and_observe, "等待与观察"),
                (f.browser_steps, "浏览器步骤"),
                (f.annotations, "引导标注"),
                (f.edge_glow, "边缘提示"),
            ])
        }))
        .child(toggle_row(
            "appearance-wait",
            "等待与观察提示",
            setting!(ui.feedback.wait_and_observe),
        ))
        .child(toggle_row(
            "appearance-browser-steps",
            "浏览器操作步骤提示",
            setting!(ui.feedback.browser_steps),
        ))
        .child(toggle_row(
            "appearance-annotations",
            "屏幕引导标注",
            setting!(ui.feedback.annotations),
        ))
        .child(range_row(
            "appearance-ink-speed",
            "标注绘制速度倍数",
            setting!(ui.feedback.ink_speed_multiplier),
            Scale {
                min: 0.25,
                max: 8.0,
                step: 0.25,
                shown: |v| format!("{v:.2}×"),
            },
        ))
        .child(toggle_row(
            "appearance-edge-glow",
            "柔和边缘提示",
            setting!(ui.feedback.edge_glow),
        ))
        .child(when(glow, || {
            range_row(
                "appearance-edge-glow-width",
                "边缘提示宽度",
                setting!(ui.feedback.edge_glow_px),
                Scale {
                    min: 1.0,
                    max: 120.0,
                    step: 1.0,
                    shown: |v| format!("{v} px"),
                },
            )
        }))
}
