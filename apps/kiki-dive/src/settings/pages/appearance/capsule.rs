//! The floating assistant: whether it shows, its folded form and its place.

use kiki_dive_runtime::config::CapsuleStyle;
use kiki_desktop_core::{capsule::layout::HorizontalAnchor, commands};
use nsh_core::prelude::*;

use crate::{
    settings::bound::{name_of, value_named},
    store::Store,
    ui::{Choice, button, cell, notice, segmented, setting_row, settings_group, toggle},
};

pub fn group(store: Store) -> impl IntoElement {
    let state = store.capsule;
    let dragged = store.setting(|c| c.ui.capsule_position.map(|p| (p.x as i64, p.y as i64)));
    settings_group()
        .title("桌面悬浮助手")
        .child(
            setting_row()
                .id("appearance-capsule-visible")
                .title("显示桌面悬浮助手")
                .child(
                    toggle()
                        .label("显示桌面悬浮助手")
                        .on(move || state.with(|c| c.visible))
                        .on_change(move |on: &bool| {
                            let on = *on;
                            store.run(
                                move |app| async move { commands::set_capsule_visible(&app, on, None, None).await },
                            );
                        }),
                ),
        )
        .child(when(
            move || state.with(|c| c.in_screenshots == Some(true)),
            || cell().child(notice().title("悬浮助手会出现在截图里")),
        ))
        .child(
            setting_row()
                .id("appearance-capsule-mode")
                .title("收起形态")
                .note(move || dragged.get().map(|(x, y)| format!("当前坐标：({x}, {y})").into()))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            segmented()
                                .label("收起形态")
                                .options(Choice::list(&[("bar", "底部悬浮条"), ("orb", "顶部悬浮球")]))
                                .value(store.setting(|c| name_of(&c.ui.capsule_style)))
                                .on_change(move |style: &SharedString| {
                                    let style = value_named::<CapsuleStyle>(style);
                                    store
                                        .run(move |app| async move { commands::set_capsule_style(&app, style?).await });
                                }),
                        )
                        .child(button().label("立即唤起").small(true).on_press(move || {
                            store.run(|app| async move { commands::summon_capsule(&app).await });
                        }))
                        .child(
                            button()
                                .label("复位位置")
                                .small(true)
                                .disabled(move || dragged.with(Option::is_none))
                                .on_press(move || {
                                    store.run(|app| async move { commands::reset_capsule_position(&app).await });
                                }),
                        ),
                ),
        )
        .child(
            setting_row()
                .id("appearance-capsule-anchor")
                .title("水平停靠位置")
                .child(
                    segmented()
                        .label("水平停靠位置")
                        .options(Choice::list(&[("left", "左侧"), ("center", "居中"), ("right", "右侧")]))
                        .value(store.setting(|c| name_of(&c.ui.capsule_anchor)))
                        .on_change(move |anchor: &SharedString| {
                            let anchor = value_named::<HorizontalAnchor>(anchor);
                            store.run(move |app| async move { commands::set_capsule_anchor(&app, anchor?).await });
                        }),
                ),
        )
}
