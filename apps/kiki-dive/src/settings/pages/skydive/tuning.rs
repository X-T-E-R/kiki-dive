//! 标注与动作, 连接详情: what few need to change.

use kiki_dive_runtime::config::{AppConfig, SkydiveCursorSpeed, SkydiveDrawingProfile};
use nsh_core::prelude::*;

use crate::{
    nav::{Page, VoiceTab},
    setting,
    settings::bound::{Setting, number_row, number_setting, segmented_row, toggle_row},
    store::Store,
    ui::{Choice, Icon, button, cell, collapsible_section, segmented, setting_row, toggle},
};

/// The most an event carries, in bytes.
const EVENT_BYTES: usize = 65_536;

pub fn motion(store: Store) -> impl IntoElement {
    let custom = store.setting(|c| c.skydive.cursor_speed == SkydiveCursorSpeed::Custom);
    let ink = store.setting(|c| c.skydive.drawing.profile == SkydiveDrawingProfile::Ink);
    collapsible_section()
        .id("skydive-motion")
        .title("标注与动作")
        .summary(store.setting(|c| {
            let drawing = match c.skydive.drawing.profile {
                SkydiveDrawingProfile::Ink => "手绘",
                SkydiveDrawingProfile::Vector => "矢量",
            };
            let speed = match c.skydive.cursor_speed {
                SkydiveCursorSpeed::Balanced => "指针均衡".to_owned(),
                SkydiveCursorSpeed::Careful => "指针审慎".to_owned(),
                SkydiveCursorSpeed::Instant => "指针快速".to_owned(),
                SkydiveCursorSpeed::Custom => {
                    format!("指针 {} 点/秒", c.skydive.cursor_points_per_sec)
                }
            };
            Some(SharedString::from(format!("{drawing} · {speed}")))
        }))
        .child(segmented_row(
            "skydive-drawing-profile",
            "标注方式",
            setting!(skydive.drawing.profile),
            &[("ink", "手绘"), ("vector", "矢量")],
        ))
        .child(toggle_row(
            "skydive-canvases",
            "启用标注画布",
            setting!(skydive.drawing.canvases),
        ))
        .child(label_preview(store, ink))
        .child(segmented_row(
            "skydive-cursor-speed",
            "指针速度",
            Setting {
                get: |c| c.skydive.cursor_speed,
                set: |c: &mut AppConfig, speed: SkydiveCursorSpeed| {
                    c.skydive.cursor_speed = speed;
                    match speed {
                        SkydiveCursorSpeed::Balanced => c.skydive.cursor_points_per_sec = 5200,
                        SkydiveCursorSpeed::Careful => c.skydive.cursor_points_per_sec = 2600,
                        SkydiveCursorSpeed::Instant | SkydiveCursorSpeed::Custom => {}
                    }
                },
            },
            &[
                ("balanced", "均衡"),
                ("careful", "审慎"),
                ("instant", "快速"),
                ("custom", "自定义"),
            ],
        ))
        .child(when(custom, || {
            number_row(
                "skydive-cursor-points",
                "自定义移动速度",
                setting!(skydive.cursor_points_per_sec),
                |f| f.unit("点/秒").min(1.0).max(f64::from(u32::MAX)).step(200.0),
            )
        }))
        .child(number_row(
            "skydive-stroke-settle",
            "短笔画停留间隔",
            setting!(skydive.stroke_settle_ms),
            |f| f.unit("ms"),
        ))
        .child(toggle_row(
            "skydive-elapsed-credit",
            "等待时抵扣已耗时",
            setting!(skydive.elapsed_credit),
        ))
}

/// Labels are only drafted when the drawing is of shapes.
fn label_preview(store: Store, ink: Memo<bool>) -> impl IntoElement {
    const ID: &str = "skydive-label-preview";
    setting_row().id(ID).title("记住标签草稿").disabled(ink).child(
        toggle()
            .label("记住标签草稿")
            .on(store.setting(|c| c.skydive.drawing.label_preview))
            .disabled(ink)
            .on_change(move |on: &bool| {
                let on = *on;
                store.set(ID, move |c| c.skydive.drawing.label_preview = on);
            }),
    )
}

pub fn details(store: Store) -> impl IntoElement {
    let nav = store.nav;
    let go = |label: &'static str| button().label(label).icon(Icon::ArrowRight).small(true);
    collapsible_section()
        .id("skydive-details")
        .title("连接详情")
        .summary(store.setting(|c| {
            let connect = match c.skydive.session_created_timeout_ms {
                0 => "建连不限超时".to_owned(),
                ms => format!("建连 {ms} ms"),
            };
            let session = match c.skydive.timeout_secs {
                0 => "不限会话时长".to_owned(),
                secs => format!("会话上限 {secs} 秒"),
            };
            Some(SharedString::from(format!("{connect} · {session}")))
        }))
        .child(toggle_row(
            "skydive-instant-connect",
            "快速建连",
            setting!(skydive.instant_connect),
        ))
        .child(toggle_row(
            "skydive-primary-dot",
            "查询账号默认关联",
            setting!(skydive.primary_dot_lookup),
        ))
        .child(toggle_row(
            "skydive-frame-telemetry",
            "启用帧统计",
            setting!(skydive.frame_telemetry),
        ))
        .child(number_row(
            "skydive-session-timeout",
            "会话建立超时",
            setting!(skydive.session_created_timeout_ms),
            |f| {
                f.unit("ms")
                    .step(500.0)
                    .zero_label(SharedString::from("不设上限"))
                    .restore(8_000.0)
            },
        ))
        .child(number_row(
            "skydive-session-limit",
            "单次会话总时长上限",
            setting!(skydive.timeout_secs),
            |f| {
                f.unit("秒")
                    .step(60.0)
                    .zero_label(SharedString::from("不设上限"))
                    .restore(1_800.0)
            },
        ))
        .child(tool_results(store))
        .child(toggle_row(
            "skydive-headless",
            "无原生提示模式",
            setting!(skydive.headless),
        ))
        .child(
            cell().child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(go("前往画面与实时视频").on_press(move || {
                        nav.go_to_field(Page::Display, Some("display-video"), "display-video");
                    }))
                    .child(go("前往语音与辅助").on_press(move || {
                        nav.voice_tab.set(VoiceTab::Tts);
                        nav.go(Page::Voice);
                    }))
                    .child(go("前往设备与工具").on_press(move || nav.go(Page::Devices))),
            ),
        )
}

/// How much of a tool's result a model is told. The configuration holds nothing
/// for the client's own default, and 0 for as much as an event carries.
fn tool_results(store: Store) -> impl IntoElement {
    const ID: &str = "skydive-tool-result-bytes";
    /// Below this there may be no room to say that a result was too long.
    const LEAST: f64 = 1_024.0;
    let bytes = store.setting(|c| c.skydive.max_tool_result_bytes);
    let own = signal(false);
    let choice = computed(move || match bytes.get() {
        _ if own.get() => "custom",
        None => "default",
        Some(16_384) => "16k",
        Some(0 | EVENT_BYTES..) => "channel",
        Some(_) => "custom",
    });
    setting_row()
        .id(ID)
        .title("工具结果上限")
        .note(SharedString::from(
            "超过上限的结果会截断，并告诉模型截断了多少。",
        ))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    segmented()
                        .label("工具结果上限")
                        .options(Choice::list(&[
                            ("default", "默认 8 KB"),
                            ("16k", "16 KB"),
                            ("channel", "64 KB（通道上限）"),
                            ("custom", "自定义"),
                        ]))
                        .value(move || SharedString::from(choice.get()))
                        .on_change(move |choice: &SharedString| {
                            own.set(choice.as_str() == "custom");
                            let bytes = match choice.as_str() {
                                "16k" => Some(16_384),
                                "channel" => Some(0),
                                "custom" => Some(32_768),
                                _ => None,
                            };
                            store.set(ID, move |c| c.skydive.max_tool_result_bytes = bytes);
                        }),
                )
                .child(when(
                    move || choice.get() == "custom",
                    || {
                        number_setting(
                            ID,
                            "工具结果上限字节数",
                            Setting {
                                get: |c| c.skydive.max_tool_result_bytes.unwrap_or_default(),
                                set: |c, bytes| c.skydive.max_tool_result_bytes = Some(bytes),
                            },
                            |f| {
                                f.unit("字节")
                                    .min(LEAST)
                                    .max(EVENT_BYTES as f64)
                                    .step(1_024.0)
                            },
                        )
                    },
                )),
        )
}
