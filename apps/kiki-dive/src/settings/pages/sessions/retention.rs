//! 本地会话清理规则: what is deleted by itself, and when.

use kiki_desktop_core::{
    commands::ConfigChangeReceipt,
    session_trace::{self, SessionCleanupReport, SessionRetentionPolicyDto},
};
use nsh_core::prelude::*;

use super::{format, records::Records};
use crate::{
    store::Problem,
    theme,
    ui::{ButtonTone, Icon, Tone, button, icon_button, notice, number_field, setting_row, settings_group, toggle},
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Policy {
    enabled: bool,
    days: u32,
    sessions: usize,
    disk_mb: u64,
}

impl From<SessionRetentionPolicyDto> for Policy {
    fn from(p: SessionRetentionPolicyDto) -> Self {
        Policy {
            enabled: p.enabled,
            days: p.max_age_days,
            sessions: p.max_sessions,
            disk_mb: p.max_disk_mb,
        }
    }
}

impl From<Policy> for SessionRetentionPolicyDto {
    fn from(p: Policy) -> Self {
        SessionRetentionPolicyDto {
            enabled: p.enabled,
            max_age_days: p.days,
            max_sessions: p.sessions,
            max_disk_mb: p.disk_mb,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    Read,
    Estimate,
    Clean,
    Save,
}

/// What a cleanup deleted, or would.
#[derive(Clone, Debug, PartialEq)]
struct Report {
    estimated: bool,
    failed: bool,
    facts: SharedString,
}

impl From<SessionCleanupReport> for Report {
    fn from(r: SessionCleanupReport) -> Self {
        let (delete, free) = if r.dry_run {
            ("将清理", "释放约")
        } else {
            ("清理", "释放")
        };
        let mut facts = format!(
            "{delete} {} 条 · {free} {}",
            r.deleted_sessions,
            format::bytes(r.reclaimed_bytes)
        );
        let skipped: Vec<_> = [
            ("置顶", r.skipped_pinned),
            ("已归档", r.skipped_archived),
            ("进行中或可继续", r.skipped_running),
            ("无法读取", r.skipped_unreadable),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(what, n)| format!("{what} {n} 条"))
        .collect();
        if !skipped.is_empty() {
            facts.push_str(&format!("\n跳过：{}", skipped.join("、")));
        }
        if !r.errors.is_empty() {
            facts.push_str(&format!("\n部分失败：{}", r.errors.join("；")));
        }
        Report {
            estimated: r.dry_run,
            failed: !r.errors.is_empty(),
            facts: facts.into(),
        }
    }
}

/// Kept by the page: closing the dialog does not end what it started.
#[derive(Clone, Copy)]
pub struct Cleanup {
    records: Records,
    pub open: Signal<bool>,
    saved: Signal<Option<Policy>>,
    draft: Signal<Option<Policy>>,
    job: Signal<Option<Job>>,
    /// Asked whether to delete now.
    asking: Signal<bool>,
    report: Signal<Option<Report>>,
    /// The rules on screen were just saved.
    told: Signal<bool>,
    problem: Signal<Option<SharedString>>,
}

impl Cleanup {
    pub fn new(records: Records) -> Self {
        let cleanup = Cleanup {
            records,
            open: signal(false),
            saved: signal(None),
            draft: signal(None),
            job: signal(None),
            asking: signal(false),
            report: signal(None),
            told: signal(false),
            problem: signal(None),
        };
        effect(move || {
            if cleanup.open.get() {
                untracked(|| cleanup.read());
            }
        });
        cleanup
    }

    /// One at a time; `None` while another runs.
    fn start(self, job: Job) -> Option<()> {
        if self.job.get_untracked().is_some() {
            return None;
        }
        batch(|| {
            self.job.set(Some(job));
            self.asking.set(false);
            self.told.set(false);
            self.report.set(None);
            self.problem.set(None);
        });
        Some(())
    }

    fn end(self, problem: Option<String>) {
        batch(|| {
            self.job.set(None);
            self.problem.set(problem.map(Into::into));
        });
    }

    fn read(self) {
        if self.start(Job::Read).is_none() {
            return;
        }
        // Nothing is written over rules that could not be read.
        batch(|| {
            self.saved.set(None);
            self.draft.set(None);
        });
        let read = self
            .records
            .store
            .call(|app| async move { session_trace::get_session_retention_policy(&app).await });
        self.records.spawn(async move {
            match read.await {
                Ok(policy) => batch(|| {
                    self.saved.set(Some(policy.clone().into()));
                    self.draft.set(Some(policy.into()));
                    self.end(None);
                }),
                Err(why) => self.end(Some(why)),
            }
        });
    }

    fn edit(self, change: impl FnOnce(&mut Policy)) {
        batch(|| {
            self.draft.update(|draft| {
                if let Some(draft) = draft {
                    change(draft);
                }
            });
            // They were about other rules.
            self.report.set(None);
            self.told.set(false);
            self.asking.set(false);
        });
    }

    /// `policy` is on disk, as `receipt` tells.
    fn keep(self, policy: Policy, receipt: ConfigChangeReceipt) {
        if !self.records.owner.is_live() {
            return self.records.store.take_receipt(receipt);
        }
        let saved = SessionRetentionPolicyDto::from(&receipt.snapshot.config.session_retention).into();
        batch(|| {
            self.saved.set(Some(saved));
            // Unless the user went on typing.
            if self.draft.with_untracked(|d| *d == Some(policy)) {
                self.draft.set(Some(saved));
            }
            if !receipt.not_applied.is_empty() {
                self.records
                    .store
                    .problem
                    .set(Some(Problem::NotApplied(receipt.not_applied)));
            }
        });
    }

    fn save_rules(self) {
        let Some(policy) = self.draft.get_untracked() else {
            return;
        };
        if self.start(Job::Save).is_some() {
            let save = self.records.store.call(move |app| async move {
                session_trace::save_session_retention_policy(&app, policy.into()).await
            });
            let saved = async move {
                self.keep(policy, save.await?);
                Ok::<_, String>(())
            };
            let Records { store, owner, .. } = self.records;
            store.finish(owner, "清理规则没有保存", saved, move |done| {
                self.told.set(done.is_ok());
                self.end(done.err());
            });
        }
    }

    fn estimate(self) {
        let Some(policy) = self.draft.get_untracked() else {
            return;
        };
        if self.start(Job::Estimate).is_some() {
            let run = self.records.store.call(move |app| async move {
                session_trace::run_session_cleanup(&app, true, Some(policy.into())).await
            });
            self.records.spawn(async move {
                let done = run.await;
                let current = self.draft.with_untracked(|d| *d == Some(policy));
                let (report, why) = match done {
                    Ok(report) => (Some(Report::from(report)).filter(|_| current), None),
                    Err(why) => (None, Some(why)),
                };
                batch(|| {
                    self.report.set(report);
                    self.end(why);
                });
            });
        }
    }

    fn clean(self) {
        let Some(policy) = self.draft.get_untracked() else {
            return;
        };
        if self.start(Job::Clean).is_some() {
            // One call: leaving the page does not stop it halfway.
            let run = self.records.store.call(move |app| async move {
                let receipt = session_trace::save_session_retention_policy(&app, policy.into()).await?;
                let report = session_trace::run_session_cleanup(&app, false, None).await;
                Ok((receipt, report))
            });
            let Records { store, owner, .. } = self.records;
            let cleaned = async move {
                let (receipt, report) = run.await?;
                self.keep(policy, receipt);
                let report = Report::from(report?);
                if report.failed && !owner.is_live() {
                    // Nobody sees the report any more.
                    return Err(report.facts.to_string());
                }
                Ok(report)
            };
            store.finish(owner, "会话没有清理完", cleaned, move |done| match done {
                Ok(report) => {
                    self.report.set(Some(report));
                    self.end(None);
                }
                Err(why) => self.end(Some(why)),
            });
        }
    }
}

pub fn dialog(cleanup: Cleanup) -> impl IntoElement {
    let close = move || {
        batch(|| {
            cleanup.asking.set(false);
            cleanup.open.set(false);
        });
    };
    let job = cleanup.job;
    let locked = computed(move || cleanup.draft.with(Option::is_none) && job.get() != Some(Job::Read));
    nsh_base::dialog()
        .animation(ModalAnimation::Fade)
        .label("本地会话清理规则")
        .on_cancel(close)
        .flex_1()
        .items_center()
        .justify_center()
        .p(px(24.0))
        .child(
            view()
                .absolute()
                .inset_0()
                .bg(theme::CONSOLE)
                .opacity(0.5)
                .on_press(close),
        )
        .child(
            view()
                .w_full()
                .max_w(px(540.0))
                .max_h_full()
                .rounded(px(14.0))
                .border_1()
                .border_color(theme::LINE_STRONG)
                .bg(theme::CANVAS)
                .text_color(theme::INK)
                .shadow_lg()
                .overflow_hidden()
                .child(
                    view()
                        .flex_row()
                        .items_start()
                        .gap(px(12.0))
                        .px(px(18.0))
                        .pt(px(16.0))
                        .pb(px(12.0))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap(px(3.0))
                                .child(
                                    text("本地会话清理规则")
                                        .role(AccessibilityRole::Header)
                                        .text_size(px(15.0))
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    text("按保留天数、最大条数或磁盘上限清理本地轨迹与截图；填 0 表示不限制。置顶、已归档、进行中和无法读取的会话始终保留。")
                                        .text_size(px(12.0))
                                        .line_height(px(17.0))
                                        .text_color(theme::INK_SECONDARY),
                                ),
                        )
                        .child(icon_button().icon(Icon::X).label("关闭").on_press(close)),
                )
                .child(
                    scroll().flex_shrink(1.0).child(
                        view()
                            .gap(px(12.0))
                            .px(px(18.0))
                            .pb(px(16.0))
                            .child(when(
                                move || job.get() == Some(Job::Read),
                                || {
                                    text("正在读取本地清理规则…")
                                        .py(px(24.0))
                                        .text_center()
                                        .text_size(px(12.5))
                                        .text_color(theme::INK_FAINT)
                                },
                            ))
                            .child(when(locked, move || {
                                notice()
                                    .tone(Tone::Danger)
                                    .title("读取本地清理规则失败，已锁定写入以保护现有规则。")
                                    .note(move || cleanup.problem.get())
                                    .action("重新读取")
                                    .on_action(move || cleanup.read())
                            }))
                            .child(when(
                                move || cleanup.draft.with(Option::is_some),
                                move || rules(cleanup),
                            ))
                            .child(outcome(cleanup)),
                    ),
                )
                .child(when(
                    move || cleanup.draft.with(Option::is_some),
                    move || actions(cleanup),
                )),
        )
}

fn rules(cleanup: Cleanup) -> impl IntoElement {
    let busy = computed(move || cleanup.job.get().is_some());
    let of = move |read: fn(&Policy) -> f64| move || cleanup.draft.with(|d| d.as_ref().map_or(0.0, read));
    let is = move |read: fn(&Policy) -> bool| move || cleanup.draft.with(|d| d.as_ref().is_some_and(read));
    let limit = move |label: &'static str,
                      unit: Option<&'static str>,
                      read: fn(&Policy) -> f64,
                      write: fn(&mut Policy, f64),
                      note: fn(f64) -> String| {
        let value = of(read);
        setting_row()
            .title(label)
            .note(move || Some(note(value()).into()))
            .child(
                number_field()
                    .label(label)
                    .unit(unit.map(SharedString::from))
                    .disabled(busy)
                    .value(of(read))
                    .on_change(move |n: &f64| {
                        let n = n.round();
                        cleanup.edit(|p| write(p, n));
                    }),
            )
    };
    settings_group()
        .child(
            setting_row()
                .title("启用自动清理")
                .note(Some("应用启动及任务完成后按下方阈值自动回收历史轨迹".into()))
                .child(
                    toggle()
                        .label("启用自动清理")
                        .disabled(busy)
                        .on(is(|p| p.enabled))
                        .on_change(move |on: &bool| {
                            let on = *on;
                            cleanup.edit(|p| p.enabled = on);
                        }),
                ),
        )
        .child(limit(
            "保留天数",
            Some("天"),
            |p| f64::from(p.days),
            |p, n| p.days = n as u32,
            |n| match n {
                0.0 => "0 = 不按天数限制".to_owned(),
                n => format!("超过 {n} 天清理"),
            },
        ))
        .child(limit(
            "最多保留条数",
            Some("条"),
            |p| p.sessions as f64,
            |p, n| p.sessions = n as usize,
            |n| match n {
                0.0 => "0 = 不按条数限制".to_owned(),
                n => format!("超出 {n} 条清理"),
            },
        ))
        .child(limit(
            "磁盘上限",
            Some("MB"),
            |p| p.disk_mb as f64,
            |p, n| p.disk_mb = n as u64,
            |n| match n {
                0.0 => "0 = 不按空间限制".to_owned(),
                n => format!("超出 {n} MB 清理"),
            },
        ))
}

fn outcome(cleanup: Cleanup) -> impl IntoElement {
    let report = cleanup.report;
    let store = cleanup.records.store;
    // The banner that tells it is behind the dialog.
    let refused = computed(move || {
        store.problem.with(|p| match p {
            Some(Problem::NotApplied(parts)) => Some(SharedString::from(parts.join("\n"))),
            _ => None,
        })
    });
    view()
        .gap(px(8.0))
        .child(when(
            move || cleanup.problem.with(Option::is_some) && cleanup.draft.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Danger)
                    .title(move || cleanup.problem.get().unwrap_or_default())
            },
        ))
        .child(when(cleanup.told, || {
            text("清理规则已保存。")
                .role(AccessibilityRole::Status)
                .text_size(px(12.5))
                .text_color(theme::OK)
        }))
        .child(when(
            move || refused.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Warn)
                    .title("设置已保存，但运行中的服务没有全部采用")
                    .note(refused)
                    .action("重试应用")
                    .on_action(move || {
                        store.problem.set(None);
                        store.set("", |_| {});
                    })
            },
        ))
        .child(when(
            move || report.with(Option::is_some),
            move || {
                notice()
                    .tone(move || {
                        report.with(|r| match r {
                            Some(r) if r.failed => Tone::Warn,
                            Some(r) if !r.estimated => Tone::Ok,
                            _ => Tone::Neutral,
                        })
                    })
                    .title(move || {
                        if report.with(|r| r.as_ref().is_some_and(|r| r.estimated)) {
                            "预估清理结果（仅按当前草稿估算，未保存规则且未实际删除）"
                        } else {
                            "已完成本地清理"
                        }
                    })
                    .note(move || report.with(|r| r.as_ref().map(|r| r.facts.clone())))
            },
        ))
}

fn actions(cleanup: Cleanup) -> impl IntoElement {
    let job = cleanup.job;
    let working = move |on: Job| move || job.get() == Some(on);
    let other = move |on: Job| move || job.get().is_some_and(|j| j != on);
    let row = || {
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .px(px(18.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(theme::LINE)
    };
    when(cleanup.asking, move || {
        row()
            .bg(theme::DANGER_WASH)
            .child(
                text("保存当前规则并立即删除超出的会话与截图，无法恢复。")
                    .flex_1()
                    .min_w(px(180.0))
                    .text_size(px(12.0))
                    .line_height(px(17.0)),
            )
            .child(
                button()
                    .label("确认清理")
                    .tone(ButtonTone::Danger)
                    .small(true)
                    .on_press(move || cleanup.clean()),
            )
            .child(
                button()
                    .label("取消")
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .on_press(move || cleanup.asking.set(false)),
            )
    })
    .otherwise(move || {
        row()
            .child(
                button()
                    .label("预估清理")
                    .small(true)
                    .busy(working(Job::Estimate))
                    .disabled(other(Job::Estimate))
                    .on_press(move || cleanup.estimate()),
            )
            .child(
                button()
                    .label(move || {
                        if job.get() == Some(Job::Clean) {
                            "正在清理…"
                        } else {
                            "立即清理"
                        }
                    })
                    .tone(ButtonTone::Danger)
                    .small(true)
                    .busy(working(Job::Clean))
                    .disabled(other(Job::Clean))
                    .on_press(move || cleanup.asking.set(true)),
            )
            .child(
                button()
                    .label("保存规则")
                    .tone(ButtonTone::Primary)
                    .small(true)
                    .busy(working(Job::Save))
                    .disabled(move || other(Job::Save)() || cleanup.saved.with(|s| cleanup.draft.with(|d| s == d)))
                    .on_press(move || cleanup.save_rules()),
            )
    })
}
