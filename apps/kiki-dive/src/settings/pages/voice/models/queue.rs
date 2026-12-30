//! The downloads at work, stopped or failed.

use kiki_dive_contract::voice_hub::{DownloadJob, DownloadJobPhase};
use nsh_core::prelude::*;

use super::{
    super::{Voice, api, labels},
    work,
};
use crate::{
    settings::job::failure,
    theme,
    ui::{ButtonTone, Icon, button, cell, settings_group},
};

pub fn card(voice: Voice) -> impl IntoElement {
    let jobs = computed(move || {
        voice
            .jobs
            .with(|jobs| jobs.iter().filter(|j| labels::queued(j)).cloned().collect::<Vec<_>>())
    });
    when(
        move || !jobs.with(Vec::is_empty),
        move || {
            settings_group()
                .title(move || Some(SharedString::from(format!("下载队列 {}", jobs.with(Vec::len)))))
                .child(each(
                    jobs,
                    |job: &DownloadJob| job.job_id.clone(),
                    move |job, _| line(voice, job),
                ))
        },
    )
}

fn line(voice: Voice, job: ReadSignal<DownloadJob>) -> impl IntoElement {
    let running = computed(move || job.with(|j| !j.phase.is_terminal()));
    let resumable = computed(move || job.with(|j| j.can_resume));
    let busy = computed(move || job.with(|j| voice.browser.working.with(|w| w.contains(&j.package))));
    let stopping =
        computed(move || job.with(|j| matches!(j.phase, DownloadJobPhase::Cancelling | DownloadJobPhase::Committing)));
    let part = computed(move || {
        job.with(|j| {
            j.total_bytes
                .filter(|total| *total > 0)
                .map_or(0.0, |total| (j.received_bytes as f32 / total as f32).clamp(0.0, 1.0))
        })
    });
    let name = computed(move || {
        job.with(|j| {
            SharedString::from(
                voice
                    .inventory
                    .with(|i| i.map_or_else(|| j.package.id.clone(), |i| labels::package_title(i, &j.package))),
            )
        })
    });
    cell()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(220.0))
                        .gap(px(2.0))
                        .child(
                            text(name)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::INK),
                        )
                        .child(
                            text(move || job.with(|j| format!("{} · {}", labels::job_state(j), labels::progress(j))))
                                .text_size(px(12.0))
                                .text_color(theme::INK_SECONDARY),
                        )
                        .child(failure(move || {
                            job.with(|j| {
                                voice
                                    .browser
                                    .failures
                                    .with(|f| f.get(&j.package).cloned())
                                    .or_else(|| j.error.as_ref().map(|e| api::worded(e).into()))
                            })
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            when(running, move || {
                                button()
                                    .label("暂停")
                                    .icon(Icon::Pause)
                                    .small(true)
                                    .busy(busy)
                                    .disabled(stopping)
                                    .on_press(move || work::pause(voice, &job.get_untracked()))
                            })
                            .otherwise(move || {
                                button()
                                    .label(move || if resumable.get() { "继续" } else { "重新下载" })
                                    .icon(move || Some(if resumable.get() { Icon::Play } else { Icon::RotateCw }))
                                    .small(true)
                                    .busy(busy)
                                    .on_press(move || work::resume(voice, &job.get_untracked()))
                            }),
                        )
                        .child(
                            button()
                                .label("取消")
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .busy(busy)
                                .disabled(stopping)
                                .on_press(move || work::cancel(voice, &job.get_untracked())),
                        ),
                ),
        )
        .child(
            view()
                .h(px(4.0))
                .rounded_full()
                .overflow_hidden()
                .bg(theme::WASH_STRONG)
                .child(
                    view()
                        .h(px(4.0))
                        .w(move || relative(part.get()))
                        .rounded_full()
                        .bg(theme::CONTROL),
                ),
        )
}
