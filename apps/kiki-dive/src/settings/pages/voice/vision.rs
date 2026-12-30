//! 视觉识别: the services that look at pictures and read text off them.

use kiki_dive_runtime::{
    config::{AppConfig, RoleRoute},
    models::CapabilityRole,
};
use kiki_desktop_core::commands::{self, SettingsEngine};
use nsh_core::prelude::*;

use super::{
    Voice,
    service::{self, ServiceKind},
};
use crate::ui::{
    Choice, Icon, button, collapsible_section, number_field, secret_field, select, setting_row, settings_group,
};

/// One of the two jobs.
#[derive(Clone, Copy)]
struct Job {
    id: &'static str,
    /// Its key in the settings.
    key: &'static str,
    /// Its name in `test_assist`.
    slot: &'static str,
    title: &'static str,
    add: &'static str,
    kind: ServiceKind,
    get: fn(&AppConfig) -> Option<&RoleRoute>,
    set: fn(&mut AppConfig, Option<RoleRoute>),
    edge: &'static str,
    edge_id: &'static str,
    edge_restored: f64,
}

const JOBS: [Job; 2] = [
    Job {
        id: "voice-vision-slot",
        key: "assist.vision",
        slot: "vision",
        title: "辅助看图",
        add: "添加视觉服务",
        kind: ServiceKind::Vision,
        get: |c| c.assist.vision.as_ref(),
        set: |c, route| c.assist.vision = route,
        edge: "辅助看图最长边",
        edge_id: "voice-vision-edge",
        edge_restored: 1_600.0,
    },
    Job {
        id: "voice-ocr-slot",
        key: "assist.ocr",
        slot: "ocr",
        title: "识别文字",
        add: "添加识字服务",
        kind: ServiceKind::Reading,
        get: |c| c.assist.ocr.as_ref(),
        set: |c, route| c.assist.ocr = route,
        edge: "识别文字最长边",
        edge_id: "voice-ocr-edge",
        edge_restored: 2_048.0,
    },
];

fn provider(config: &AppConfig, job: Job) -> SharedString {
    (job.get)(config)
        .map(|route| route.provider().to_owned())
        .unwrap_or_default()
        .into()
}

/// The longest side pictures are sent with; 0 is the service's own.
fn edge(config: &AppConfig, job: Job) -> u32 {
    config
        .providers
        .get(provider(config, job).as_str())
        .and_then(|p| p.vision_max_edge)
        .unwrap_or(0)
}

pub fn tab(voice: Voice) -> impl IntoElement {
    let store = voice.store;
    view()
        .gap(px(18.0))
        .child(
            settings_group()
                .title("视觉看图与文字识别")
                .child(JOBS.map(|job| service_of(voice, job))),
        )
        .child(
            collapsible_section()
                .id("voice-vision-size")
                .title("图像清晰度与尺寸")
                .summary(store.setting(|c| {
                    let shown = JOBS.map(|job| match edge(c, job) {
                        0 => "默认".to_owned(),
                        px => format!("{px} px"),
                    });
                    Some(format!("看图 {} · 识字 {}", shown[0], shown[1]).into())
                }))
                .child(JOBS.map(|job| {
                    let none = store.setting(move |c| !c.providers.contains_key(provider(c, job).as_str()));
                    let value = store.setting(move |c| f64::from(edge(c, job)));
                    setting_row()
                        .id(job.edge_id)
                        .title(job.edge)
                        .note(move || none.get().then(|| "先选择服务。".into()))
                        .child(
                            number_field()
                                .label(job.edge)
                                .unit("px")
                                .step(64.0)
                                .max(16_384.0)
                                .zero_label(SharedString::from("默认"))
                                .restore(job.edge_restored)
                                .disabled(none)
                                .value(value)
                                .on_change(move |px: &f64| {
                                    let px = *px as u32;
                                    store.set(job.edge_id, move |c| {
                                        let id = provider(c, job);
                                        if let Some(p) = c.providers.get_mut(id.as_str()) {
                                            p.vision_max_edge = (px > 0).then_some(px);
                                        }
                                    });
                                }),
                        )
                })),
        )
}

fn service_of(voice: Voice, job: Job) -> impl IntoElement {
    let store = voice.store;
    let known = store.setting(|c| service::providers(c, CapabilityRole::Verify));
    let current = store.setting(move |c| provider(c, job));
    let adding = signal(false);
    let testing = signal(false);
    let tested = signal(None::<Result<SharedString, SharedString>>);
    // SkyDive looks for itself and asks neither.
    let unused = store.applicability_of(job.key, SettingsEngine::Chat);
    // What another service said is not about this one.
    effect(move || {
        current.with(|_| {});
        tested.set(None);
    });
    let test = move || {
        if testing.get_untracked() {
            return;
        }
        let asked = current.get_untracked();
        testing.set(true);
        tested.set(None);
        let id = asked.to_string();
        let done = store.call_saved(move |app| async move {
            commands::test_assist(&app, job.slot.to_owned(), id, "内置样例".to_owned(), None).await
        });
        spawn(async move {
            let done = done.await;
            testing.set(false);
            if current.get_untracked() != asked {
                return;
            }
            tested.set(Some(match done {
                Ok(receipt) if receipt.ok => Ok(receipt.output.unwrap_or_else(|| "识别成功。".to_owned()).into()),
                Ok(receipt) => Err(receipt.error.unwrap_or_else(|| "识别没有成功。".to_owned()).into()),
                Err(message) => Err(message.into()),
            }));
        });
    };
    view()
        .child(
            setting_row()
                .id(job.id)
                .title(job.title)
                .note(move || {
                    let seen = tested.get().and_then(Result::ok);
                    seen.or_else(|| unused.with(|u| u.as_ref()?.reason.clone().map(Into::into)))
                })
                .error(move || tested.get().and_then(Result::err))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            select()
                                .label(job.title)
                                .width(240.0)
                                .options(move || {
                                    let mut choices = vec![Choice::new("", "未配置")];
                                    choices.extend(known.get());
                                    let current = current.get();
                                    if !choices.iter().any(|c| c.value == current) {
                                        choices.push(Choice::new(current.clone(), format!("{current}（不可用）")));
                                    }
                                    choices
                                })
                                .value(current)
                                .on_change(move |id: &SharedString| {
                                    let route = Some(id.to_string()).filter(|id| !id.is_empty()).map(RoleRoute::Named);
                                    store.set(job.id, move |c| (job.set)(c, route.clone()));
                                }),
                        )
                        .child(
                            button()
                                .label("测试识别")
                                .small(true)
                                .busy(testing)
                                .disabled(move || current.with(|c| c.is_empty()))
                                .on_press(test),
                        )
                        .child(
                            button()
                                .label(move || if adding.get() { "收起表单" } else { job.add })
                                .icon(move || Some(if adding.get() { Icon::ChevronUp } else { Icon::Plus }))
                                .small(true)
                                .on_press(move || adding.update(|a| *a = !*a)),
                        ),
                ),
        )
        .child(when(
            move || !current.with(|c| c.is_empty()),
            move || {
                setting_row()
                    .title(format!("{}服务的密钥", job.title))
                    .stacked(true)
                    .child(
                        secret_field()
                            .target(move || SharedString::from(format!("provider:{}", current.get())))
                            .label(format!("{}服务的密钥", job.title)),
                    )
            },
        ))
        .child(when(adding, move || {
            service::form(voice, job.kind, move || adding.set(false))
        }))
}
