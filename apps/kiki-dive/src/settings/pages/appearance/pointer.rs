//! What is drawn of the pointer.

use nsh_core::prelude::*;

use super::listed;
use crate::{
    setting,
    settings::bound::{Setting, number_row, segmented_row, toggle_row},
    store::Store,
    ui::{checkbox, collapsible_section, setting_row},
};

pub fn section(store: Store) -> impl IntoElement {
    collapsible_section()
        .id("appearance-pointer")
        .title("鼠标")
        .summary(store.setting(|c| {
            let f = &c.ui.feedback;
            listed(&[
                (f.pointer_cursor, "指针"),
                (f.pointer_trail, "轨迹"),
                (f.pointer_clicks, "点击"),
                (f.pointer_drag, "拖拽"),
                (f.pointer_scroll, "滚动"),
            ])
        }))
        .child(toggle_row(
            "appearance-pointer-cursor",
            "显示操作指针",
            setting!(ui.feedback.pointer_cursor),
        ))
        .child(segmented_row(
            "appearance-cursor-style",
            "指针样式",
            setting!(ui.feedback.cursor_style),
            &[
                ("skydive_dart", "浅色"),
                ("cua_cyan", "青灰"),
                ("ripple_only", "只显示点击"),
            ],
        ))
        .child(
            setting_row().id("appearance-trail").title("移动轨迹与点击涟漪").child(
                view()
                    .flex_row()
                    .gap(px(16.0))
                    .child(tick(store, "轨迹", setting!(ui.feedback.pointer_trail)))
                    .child(tick(store, "点击", setting!(ui.feedback.pointer_clicks))),
            ),
        )
        .child(
            setting_row().id("appearance-drag").title("拖拽曲线与滚动方向").child(
                view()
                    .flex_row()
                    .gap(px(16.0))
                    .child(tick(store, "拖拽", setting!(ui.feedback.pointer_drag)))
                    .child(tick(store, "滚动", setting!(ui.feedback.pointer_scroll))),
            ),
        )
        .child(number_row(
            "appearance-cursor-size",
            "指针尺寸",
            setting!(ui.feedback.cursor_size_px),
            |f| f.unit("px").min(8.0).max(256.0),
        ))
        .child(number_row(
            "appearance-trail-lifetime",
            "轨迹停留",
            setting!(ui.feedback.trail_lifetime_ms),
            |f| f.unit("ms").step(20.0).max(10_000.0),
        ))
}

/// A checkbox bound to a setting, for several in one row.
fn tick(store: Store, label: &'static str, at: Setting<bool>) -> impl IntoElement {
    checkbox()
        .label(label)
        .on(store.setting(at.get))
        .on_change(move |on: &bool| {
            let on = *on;
            store.set("", move |c| (at.set)(c, on));
        })
}
