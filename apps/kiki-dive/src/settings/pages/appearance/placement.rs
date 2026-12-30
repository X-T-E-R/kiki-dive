//! Where hints go, how large they are and how often they are drawn.

use divekit_contract::settings::RefreshMode;
use nsh_core::prelude::*;

use crate::{
    setting,
    settings::bound::{Scale, name_of, number_setting, range_row, select_row},
    store::Store,
    ui::{Choice, collapsible_section, number_field, segmented, setting_row},
};

const ANCHORS: [(&str, &str); 8] = [
    ("bottom-center", "底部居中"),
    ("bottom-left", "左下角"),
    ("bottom-right", "右下角"),
    ("top-center", "顶部居中"),
    ("top-left", "左上角"),
    ("top-right", "右上角"),
    ("follow-cursor", "跟随光标"),
    ("custom", "自定义坐标"),
];

pub fn section(store: Store) -> impl IntoElement {
    let anchor = store.setting(|c| name_of(&c.ui.feedback.anchor));
    let custom = computed(move || anchor.with(|a| a == "custom"));
    collapsible_section()
        .id("appearance-placement")
        .title("提示位置、缩放与刷新")
        .summary(store.setting(|c| {
            let anchor = name_of(&c.ui.feedback.anchor);
            let label = ANCHORS
                .iter()
                .find(|(name, _)| *name == anchor.as_str())
                .map_or("", |(_, label)| *label);
            Some(format!("{label} · {:.0}%", c.ui.feedback.scale * 100.0).into())
        }))
        .child(select_row(
            "appearance-anchor",
            "提示停靠位置",
            setting!(ui.feedback.anchor),
            &ANCHORS,
        ))
        .child(
            setting_row()
                .id("appearance-offset")
                .title(move || if custom.get() { "坐标" } else { "离边缘的距离" })
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(number_setting(
                            "appearance-offset",
                            "水平",
                            setting!(ui.feedback.offset_x_px),
                            |f| f.unit("x").min(-32_768.0).max(32_767.0),
                        ))
                        .child(number_setting(
                            "appearance-offset",
                            "垂直",
                            setting!(ui.feedback.offset_y_px),
                            |f| f.unit("y").min(-32_768.0).max(32_767.0),
                        )),
                ),
        )
        .child(range_row(
            "appearance-scale",
            "界面提示缩放",
            setting!(ui.feedback.scale),
            Scale {
                min: 0.5,
                max: 2.5,
                step: 0.05,
                shown: |v| format!("{:.0}%", v * 100.0),
            },
        ))
        .child(refresh(store))
}

fn refresh(store: Store) -> impl IntoElement {
    const ID: &str = "appearance-refresh";
    let fixed = store.setting(|c| match c.ui.feedback.refresh_mode {
        RefreshMode::Auto => None,
        RefreshMode::Fixed { hz } => Some(hz),
    });
    setting_row().id(ID).title("刷新率策略").child(
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                segmented()
                    .label("刷新率策略")
                    .options(Choice::list(&[("auto", "自动"), ("fixed", "固定上限")]))
                    .value(move || SharedString::from(if fixed.get().is_some() { "fixed" } else { "auto" }))
                    .on_change(move |mode: &SharedString| {
                        let mode = if mode.as_str() == "fixed" {
                            let detected = store.snapshot.with_untracked(|s| s.detected_monitor_hz);
                            RefreshMode::Fixed {
                                hz: if detected == 0 { 60 } else { detected },
                            }
                        } else {
                            RefreshMode::Auto
                        };
                        store.set(ID, move |c| c.ui.feedback.refresh_mode = mode);
                    }),
            )
            .child(when(
                move || fixed.get().is_some(),
                move || {
                    number_field()
                        .label("刷新率上限")
                        .unit("Hz")
                        .min(1.0)
                        .max(1000.0)
                        .value(move || f64::from(fixed.get().unwrap_or(60)))
                        .on_change(move |hz: &f64| {
                            let hz = *hz as u16;
                            store.set(ID, move |c| {
                                c.ui.feedback.refresh_mode = RefreshMode::Fixed { hz };
                            });
                        })
                },
            )),
    )
}
