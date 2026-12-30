//! SkyDive 实时视频: what is sent of the main view while a task runs.

use kiki_dive_runtime::config::SkydiveVideoSettings;
use kiki_desktop_core::commands::SettingsEngine;
use nsh_core::prelude::*;

use super::used::{Used, used};
use crate::{
    setting,
    settings::bound::{Setting, number_row, number_setting, segmented_row},
    store::Store,
    ui::{
        Choice, SettingRowElement, checkbox, collapsible_section, number_field, segmented,
        setting_row,
    },
};

fn rate(bits: u32) -> String {
    let megabits = (f64::from(bits) / 10_000.0).round() / 100.0;
    format!("{megabits} Mbps")
}

/// What of the video settings is really sent.
#[derive(Clone, Copy)]
struct Sent {
    width: Used,
    height: Used,
    fps: Used,
    bitrate: Used,
}

impl Sent {
    fn new(store: Store) -> Self {
        let of = |key| used(store, key, SettingsEngine::Skydive);
        Self {
            width: of("skydive.video.width"),
            height: of("skydive.video.height"),
            fps: of("skydive.video.fps"),
            bitrate: of("skydive.video.bitrate_bps"),
        }
    }

    fn size(self) -> Option<String> {
        Some(format!("{} × {}", self.width.number()?, self.height.number()?))
    }

    fn summary(self, saved: &SkydiveVideoSettings) -> String {
        let size = self
            .size()
            .unwrap_or_else(|| format!("{} × {}", saved.width, saved.height));
        let fps = self.fps.number().unwrap_or(u64::from(saved.fps));
        let rate = if saved.bitrate_bps == 0 || self.bitrate.never() {
            "自适应码率".to_owned()
        } else {
            rate(saved.bitrate_bps)
        };
        format!("{size} · {fps} 帧/秒 · {rate}")
    }
}

/// Why a setting is not sent as it is saved, after what is sent instead.
fn instead(setting: Used, sent: Option<String>) -> Option<SharedString> {
    let why = setting.reason()?;
    Some(match sent {
        Some(sent) => format!("实际发送 {sent}。{why}").into(),
        None => why,
    })
}

pub fn video(store: Store) -> impl IntoElement {
    let sent = Sent::new(store);
    let fps = computed(move || sent.fps.number());
    collapsible_section()
        .id("display-video")
        .title("SkyDive 实时视频")
        .summary(computed(move || {
            let words = store
                .snapshot
                .with(|s| sent.summary(&s.config.skydive.video));
            Some(SharedString::from(words))
        }))
        .child(size(store, sent))
        .child(
            number_row(
                "display-video-fps",
                "帧率",
                setting!(skydive.video.fps),
                |f| {
                    f.unit("帧/秒")
                        .min(1.0)
                        .max(60.0)
                        .zero_label(SharedString::from("自动"))
                        .restore(15.0)
                },
            )
            .badge(sent.fps.badge(""))
            .note(move || instead(sent.fps, fps.get().map(|fps| format!("{fps} 帧/秒")))),
        )
        .child(quality())
        .child(bitrate(store, sent.bitrate))
        // Unticking 自动 gives a key frame every two seconds.
        .child(dynamic(move || {
            let every = fps.get().map_or(30.0, |fps| fps as f64 * 2.0);
            untracked(|| {
                number_row(
                    "display-video-keyframe",
                    "关键帧间隔",
                    setting!(skydive.video.intra_frame_period),
                    |f| {
                        f.unit("帧")
                            .max(f64::from(u32::MAX))
                            .zero_label(SharedString::from("自动"))
                            .restore(every)
                    },
                )
            })
        }))
}

const SIZE: &str = "display-video-size";
/// The largest side there is a use for.
const SIDE_MAX: f64 = 16_384.0;

fn size(store: Store, sent: Sent) -> impl IntoElement {
    let auto = store.setting(|c| c.skydive.video.width == 0 && c.skydive.video.height == 0);
    let side = |label: &'static str, at: Setting<u32>| {
        number_setting(SIZE, label, at, |f| {
            f.unit("px").min(2.0).max(SIDE_MAX).step(2.0).disabled(auto)
        })
    };
    let line = || {
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
    };
    setting_row()
        .id(SIZE)
        .title("视频尺寸")
        .stacked(true)
        .badge(sent.width.badge(""))
        .note(move || instead(sent.width, sent.size()))
        .child(
            view()
                .gap(px(10.0))
                .child(
                    line()
                        .child(side(
                            "视频宽度",
                            Setting {
                                get: |c| c.skydive.video.width,
                                set: |c, width| c.skydive.video.width = width & !1,
                            },
                        ))
                        .child(side(
                            "视频高度",
                            Setting {
                                get: |c| c.skydive.video.height,
                                set: |c, height| c.skydive.video.height = height & !1,
                            },
                        ))
                        .child(checkbox().label("自动").on(auto).on_change(move |on: &bool| {
                            let (width, height) = if *on {
                                (0, 0)
                            } else {
                                let defaults = SkydiveVideoSettings::default();
                                (defaults.width, defaults.height)
                            };
                            store.set(SIZE, move |c| {
                                c.skydive.video.width = width;
                                c.skydive.video.height = height;
                            });
                        })),
                )
                .child(line().child(super::caption("画面预算")).child(budget(store))),
        )
}

/// The most blocks of 32 × 32 a frame may have. The configuration holds nothing
/// for the client's own default, and 0 for no limit.
fn budget(store: Store) -> impl IntoElement {
    /// A frame of 1920 × 1080, whole.
    const FULL_HD: u64 = 2_040;
    let choice = store.setting(|c| match c.skydive.video.max_patches {
        None => "default",
        Some(0) => "none",
        Some(_) => "custom",
    });
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(
            segmented()
                .label("画面预算")
                .options(Choice::list(&[
                    ("default", "默认"),
                    ("none", "不限"),
                    ("custom", "自定义"),
                ]))
                .value(move || SharedString::from(choice.get()))
                .on_change(move |choice: &SharedString| {
                    let blocks = match choice.as_str() {
                        "none" => Some(0),
                        "custom" => Some(FULL_HD),
                        _ => None,
                    };
                    store.set(SIZE, move |c| c.skydive.video.max_patches = blocks);
                }),
        )
        .child(when(
            move || choice.get() == "custom",
            || {
                number_setting(
                    SIZE,
                    "画面预算块数",
                    Setting {
                        get: |c| c.skydive.video.max_patches.unwrap_or_default(),
                        set: |c, blocks| c.skydive.video.max_patches = Some(blocks),
                    },
                    |f| {
                        f.unit("块（32 × 32 px）")
                            .min(1.0)
                            .max((SIDE_MAX / 32.0).powi(2))
                    },
                )
            },
        ))
}

fn quality() -> SettingRowElement {
    segmented_row(
        "display-video-quality",
        "码率策略",
        setting!(skydive.video.quality_policy),
        &[("manual", "手动码率"), ("adaptive", "自适应")],
    )
}

fn bitrate(store: Store, sent: Used) -> impl IntoElement {
    const ID: &str = "display-video-bitrate";
    let never = computed(move || sent.never());
    setting_row()
        .id(ID)
        .title("目标码率")
        .badge(sent.badge(""))
        .note(move || sent.reason())
        .child(
            number_field()
                .label("目标码率")
                .unit("bit/s")
                .min(100_000.0)
                .max(f64::from(u32::MAX))
                .step(100_000.0)
                .disabled(never)
                .value(store.setting(|c| f64::from(c.skydive.video.bitrate_bps)))
                .on_change(move |bits: &f64| {
                    let bits = *bits as u32;
                    store.set(ID, move |c| c.skydive.video.bitrate_bps = bits);
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_is_told_in_megabits() {
        assert_eq!(rate(3_000_000), "3 Mbps");
        assert_eq!(rate(1_250_000), "1.25 Mbps");
    }
}
