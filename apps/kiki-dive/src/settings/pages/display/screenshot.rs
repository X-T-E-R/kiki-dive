//! 发送截图: how the pictures sent to a model are made, for all tasks or for
//! 通用对话 alone. SkyDive is sent a video.

use kiki_dive_contract::ByokVisionDefaults;
use std::time::Duration;

use divekit_contract::settings::{
    EffectiveMediaConfig, JpegSubsampling, MediaPatch, PngCompression, ResizeFilter,
};
use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::commands::{self, SettingsEngine};
use nsh_core::prelude::*;
use serde::{Serialize, de::DeserializeOwned};

use super::used::{Used, used};
use crate::{
    settings::bound::{name_of, value_named},
    store::Store,
    ui::{
        Choice, SettingRowElement, badge, button, collapsible_section, number_field, range,
        segmented, select, setting_row,
    },
};

/// 通用对话's own settings are saved under this name.
const CHAT: &str = "byok";
/// How long the backend may take to answer a change before it counts.
const ANSWERS: Duration = Duration::from_millis(500);

/// Whose pictures.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scope {
    All,
    Chat,
}

impl Scope {
    const LIST: [(&str, &str); 2] = [("all", "所有任务"), (CHAT, "仅通用对话")];

    /// The name its own settings are saved under.
    fn channel(self) -> Option<&'static str> {
        match self {
            Scope::All => None,
            Scope::Chat => Some(CHAT),
        }
    }

    fn named(name: &str) -> Self {
        match name {
            CHAT => Scope::Chat,
            _ => Scope::All,
        }
    }
}

/// What the scope's pictures are made with, every layer of settings counted.
fn effective(c: &AppConfig, scope: Scope) -> EffectiveMediaConfig {
    match c.resolve_media_with_sources(scope.channel(), None, None) {
        Ok(resolved) => resolved.with_byok_vision_defaults().effective,
        Err(_) => EffectiveMediaConfig::default(),
    }
}

/// Whether 通用对话 has settings of its own.
fn has_own(c: &AppConfig) -> bool {
    c.channels
        .get(CHAT)
        .is_some_and(|channel| channel.device.media != MediaPatch::default())
        || c.ui.media_transform.channel_overrides.contains_key(CHAT)
}

fn patch(c: &mut AppConfig, scope: Scope) -> &mut MediaPatch {
    match scope.channel() {
        None => &mut c.media,
        Some(name) => &mut c.channels.entry(name.to_owned()).or_default().device.media,
    }
}

/// Drops what was set for 通用对话 alone.
fn drop_own(c: &mut AppConfig) {
    c.ui.media_transform.channel_overrides.remove(CHAT);
    if let Some(channel) = c.channels.get_mut(CHAT) {
        channel.device.media = MediaPatch::default();
        if *channel == Default::default() {
            c.channels.remove(CHAT);
        }
    }
}

/// The section's rows are all about the scope chosen in it.
#[derive(Clone, Copy)]
struct Pictures {
    store: Store,
    scope: Signal<Scope>,
    now: Memo<EffectiveMediaConfig>,
    chat: Used,
}

impl Pictures {
    /// What 通用对话 uses for a number, by its name in the answer, when that is not
    /// the one `shown`. The answer comes after the change it is about: until then
    /// the old one says nothing.
    fn in_chat(
        self,
        name: &'static str,
        shown: fn(&EffectiveMediaConfig) -> u64,
        words: fn(u64) -> String,
    ) -> Signal<Option<SharedString>> {
        let note = signal(None);
        effect(move || {
            let used = self.chat.value().and_then(|used| {
                let number = used.get(name)?;
                Some(number.as_u64().unwrap_or(0))
            });
            let shown = self.now.with(shown);
            let differs = used.filter(|used| *used != shown);
            let words = differs.map(|used| SharedString::from(words(used)));
            if words.is_none() || note.with_untracked(Option::is_some) {
                note.set(words);
            } else {
                set_timeout(ANSWERS, move || note.set(words));
            }
        });
        note
    }

    fn change(self, id: &'static str, edit: impl Fn(&mut MediaPatch) + Send + Sync + 'static) {
        let scope = self.scope.get_untracked();
        self.store.set(id, move |c| edit(patch(c, scope)));
    }

    /// A row of one from a few.
    fn choice<T: Serialize + DeserializeOwned + Copy + Send + Sync + 'static>(
        self,
        id: &'static str,
        title: &'static str,
        options: &[(&'static str, &'static str)],
        get: fn(&EffectiveMediaConfig) -> T,
        set: fn(&mut MediaPatch, T),
    ) -> SettingRowElement {
        setting_row().id(id).title(title).child(
            segmented()
                .label(title)
                .options(Choice::list(options))
                .value(move || self.now.with(|now| name_of(&get(now))))
                .on_change(move |name: &SharedString| {
                    if let Ok(value) = value_named::<T>(name) {
                        self.change(id, move |media| set(media, value));
                    }
                }),
        )
    }
}

fn summary(now: &EffectiveMediaConfig) -> String {
    let format = match name_of(&now.format).as_str() {
        "png" => "PNG".to_owned(),
        _ => format!("JPEG · 质量 {}", now.jpeg_quality),
    };
    match now.max_edge {
        Some(edge) if edge > 0 => format!("{format} · 最长边 {edge} px"),
        _ => format!("{format} · 最长边不限"),
    }
}

pub fn screenshot(store: Store) -> impl IntoElement {
    let scope = signal(Scope::All);
    let now = computed(move || {
        let scope = scope.get();
        store.snapshot.with(|s| effective(&s.config, scope))
    });
    let pictures = Pictures {
        store,
        scope,
        now,
        chat: used(store, "media", SettingsEngine::Chat),
    };
    let jpeg = computed(move || now.with(|now| name_of(&now.format) == "jpeg"));
    collapsible_section()
        .id("display-screenshot")
        .title("发送截图")
        .summary(store.setting(|c| Some(summary(&effective(c, Scope::All)).into())))
        .child(scope_row(pictures))
        .child(pictures.choice(
            "display-screenshot-format",
            "图片格式",
            &[("jpeg", "JPEG"), ("png", "PNG")],
            |now| now.format,
            |media, format| media.format = Some(format),
        ))
        .child(
            when(jpeg, move || {
                view().child(quality(pictures)).child(pictures.choice(
                    "display-screenshot-subsampling",
                    "色度子采样",
                    &[("s444", "4:4:4"), ("s420", "4:2:0")],
                    |now| now.jpeg_subsampling,
                    |media, mode: JpegSubsampling| media.jpeg_subsampling = Some(mode),
                ))
            })
            .otherwise(move || {
                pictures.choice(
                    "display-screenshot-compression",
                    "PNG 压缩级别",
                    &[("fast", "快速"), ("default", "标准"), ("best", "高压缩")],
                    |now| now.png_compression,
                    |media, level: PngCompression| media.png_compression = Some(level),
                )
            }),
        )
        .child(longest(pictures))
        .child(filter(pictures))
}

fn scope_row(pictures: Pictures) -> impl IntoElement {
    const ID: &str = "display-screenshot-scope";
    let Pictures { store, scope, .. } = pictures;
    let own = store.setting(has_own);
    let shared = move || scope.get() == Scope::All;
    let skydive = used(store, "media", SettingsEngine::Skydive);
    let back = move || {
        if scope.get_untracked() == Scope::Chat {
            return store.set(ID, drop_own);
        }
        let call = store
            .call(|app| async move { commands::reset_media_transform_defaults(&app).await });
        store.task(async move {
            match call.await {
                Ok(receipt) => store.take_receipt(receipt),
                Err(message) => store.fail(message),
            }
        });
    };
    setting_row()
        .id(ID)
        .title("作用范围")
        .badge(
            view().child(
                when(shared, move || skydive.badge("SkyDive ")).otherwise(move || {
                    badge().label(move || {
                        if own.get() {
                            "已单独设置"
                        } else {
                            "沿用通用设置"
                        }
                    })
                }),
            ),
        )
        .note(move || skydive.reason().filter(|_| shared()))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    segmented()
                        .label("作用范围")
                        .options(Choice::list(&Scope::LIST))
                        .value(move || {
                            SharedString::from(scope.get().channel().unwrap_or("all"))
                        })
                        .on_change(move |name: &SharedString| scope.set(Scope::named(name))),
                )
                .child(when(
                    move || shared() || own.get(),
                    move || {
                        button()
                            .label(move || if shared() { "恢复默认" } else { "沿用通用设置" })
                            .small(true)
                            .on_press(back)
                    },
                )),
        )
}

fn quality(pictures: Pictures) -> impl IntoElement {
    const ID: &str = "display-screenshot-quality";
    let value = move || pictures.now.with(|now| now.jpeg_quality);
    let note = pictures.in_chat(
        "jpeg_quality",
        |now| u64::from(now.jpeg_quality),
        |quality| format!("通用对话实际按质量 {quality} 发送。"),
    );
    setting_row().id(ID).title("JPEG 质量").note(note).child(
        range()
            .label("JPEG 质量")
            .min(1.0)
            .max(100.0)
            .value(move || f64::from(value()))
            .shown(move || value().to_string())
            .on_change(move |quality: &f64| {
                let quality = quality.round() as u8;
                pictures.change(ID, move |media| media.jpeg_quality = Some(quality));
            })
            .w(px(260.0)),
    )
}

fn longest(pictures: Pictures) -> impl IntoElement {
    const ID: &str = "display-screenshot-max-edge";
    /// The longest side the configuration takes.
    const EDGE_MAX: f64 = 32_768.0;
    let note = pictures.in_chat(
        "max_edge",
        |now| u64::from(now.max_edge.unwrap_or(0)),
        |edge| match edge {
            0 => "通用对话实际不限制。".to_owned(),
            edge => format!("通用对话实际按最长边 {edge} px 发送。"),
        },
    );
    setting_row().id(ID).title("最长边限制").note(note).child(
        number_field()
            .label("最长边限制")
            .unit("px")
            .min(1.0)
            .max(EDGE_MAX)
            .step(160.0)
            .zero_label(SharedString::from("不设上限"))
            .restore(1_920.0)
            .value(move || pictures.now.with(|now| f64::from(now.max_edge.unwrap_or(0))))
            .on_change(move |edge: &f64| {
                let edge = *edge as u32;
                pictures.change(ID, move |media| media.max_edge = Some(edge));
            }),
    )
}

fn filter(pictures: Pictures) -> impl IntoElement {
    const ID: &str = "display-screenshot-filter";
    const FILTERS: [(&str, &str); 4] = [
        ("fast_bilinear", "双线性"),
        ("triangle", "三角滤波"),
        ("catmull_rom", "Catmull-Rom"),
        ("lanczos3", "Lanczos"),
    ];
    setting_row().id(ID).title("缩放算法").child(
        select()
            .label("缩放算法")
            .options(Choice::list(&FILTERS))
            .value(move || pictures.now.with(|now| name_of(&now.resize_filter)))
            .on_change(move |name: &SharedString| {
                if let Ok(filter) = value_named::<ResizeFilter>(name) {
                    pictures.change(ID, move |media| media.resize_filter = Some(filter));
                }
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_follows_the_common_settings_until_it_has_its_own() {
        let mut config = AppConfig::default();
        patch(&mut config, Scope::All).jpeg_quality = Some(60);
        assert_eq!(effective(&config, Scope::Chat).jpeg_quality, 60);
        assert!(!has_own(&config));

        patch(&mut config, Scope::Chat).jpeg_quality = Some(90);
        assert_eq!(effective(&config, Scope::Chat).jpeg_quality, 90);
        assert_eq!(effective(&config, Scope::All).jpeg_quality, 60);
        assert!(has_own(&config));

        drop_own(&mut config);
        assert_eq!(effective(&config, Scope::Chat).jpeg_quality, 60);
        assert!(config.channels.is_empty());
    }

    #[test]
    fn no_limit_is_a_setting_too() {
        let mut config = AppConfig::default();
        patch(&mut config, Scope::All).max_edge = Some(0);
        assert_eq!(effective(&config, Scope::All).max_edge.unwrap_or(0), 0);
    }
}
