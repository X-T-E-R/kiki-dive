//! How the local service is, and what is wrong.

use std::time::{Duration, Instant};

use kiki_dive_runtime::control::ExecutionMode;
use kiki_desktop_core::commands::{self, DaemonLifecycleDto, DaemonLifecycleState};
use nsh_core::prelude::*;

use super::{
    health,
    issues::{Issue, Remedy, issues},
};
use crate::{
    store::Store,
    theme,
    ui::{ButtonTone, Icon, Tone, badge, button, cell, setting_row, settings_group},
};

/// The service's answer to being asked how it is, and how long it took.
type Checked = Resource<(DaemonLifecycleDto, Duration), String>;

/// What is done to the service, one thing at a time.
#[derive(Clone, Copy)]
struct Service {
    store: Store,
    /// The page: the button that asks may go before the answer is there.
    owner: Owner,
    checked: Checked,
    working: Signal<bool>,
    refused: Signal<Option<SharedString>>,
    /// How it is now; `None` until it said so once.
    now: Memo<Option<DaemonLifecycleDto>>,
}

impl Service {
    fn new(store: Store) -> Self {
        let checked: Checked = resource(
            || Some(()),
            move |(), _| {
                store.call(|app| async move {
                    let asked = Instant::now();
                    let answer = commands::emit_daemon_lifecycle(&app, &app).await;
                    Ok((answer, asked.elapsed()))
                })
            },
        );
        let now = computed(move || {
            let told = store.lifecycle.get();
            let idle = !told.connected && told.state == DaemonLifecycleState::Stopped;
            // The state the app starts with says the same as a service that is off.
            (!idle || checked.with(|c| c.is_some())).then_some(told)
        });
        Self {
            store,
            owner: Owner::current(),
            checked,
            working: signal(false),
            refused: signal(None),
            now,
        }
    }

    fn state(self) -> Option<DaemonLifecycleState> {
        self.now.with(|s| s.as_ref().map(|s| s.state))
    }

    fn connected(self) -> bool {
        self.now.with(|s| s.as_ref().is_some_and(|s| s.connected))
    }

    fn busy(self) -> bool {
        self.working.get()
            || matches!(
                self.state(),
                Some(DaemonLifecycleState::Starting | DaemonLifecycleState::Stopping)
            )
    }

    /// Has `command` done to it: `undone` says what did not happen.
    fn run<F>(
        self,
        undone: &'static str,
        command: impl FnOnce(kiki_desktop_core::DesktopApp) -> F + Send + 'static,
    ) where
        F: Future<Output = Result<DaemonLifecycleDto, String>> + Send + 'static,
    {
        self.working.set(true);
        self.refused.set(None);
        let call = self.store.call(command);
        self.store.finish(self.owner, undone, call, move |done| {
            self.working.set(false);
            self.refused.set(done.err().map(SharedString::from));
        });
    }

    /// Brings it back, whatever is the matter with it.
    fn revive(self) {
        if self.state() == Some(DaemonLifecycleState::Terminated) {
            self.run("控制服务没有恢复", |app| async move { commands::recover_local_daemon(&app).await });
        } else {
            self.run("控制服务没有启动", |app| async move { commands::start_local_daemon(&app).await });
        }
    }

    fn end(self, act: End) {
        match act {
            End::Restart => self.run("控制服务没有重启", |app| async move {
                commands::restart_local_daemon(&app).await
            }),
            End::Stop => self.run("控制服务没有停止", |app| async move {
                commands::stop_local_daemon(&app).await
            }),
        }
    }
}

/// What ends the service that runs, and the task with it.
#[derive(Clone, Copy)]
enum End {
    Restart,
    Stop,
}

pub fn service(store: Store) -> impl IntoElement {
    let service = Service::new(store);
    let asks = store.setting(|c| c.control.execution_mode == ExecutionMode::StepConfirm);
    let parts = computed(move || {
        store.control_health.with(|health| {
            service.now.with(|now| {
                let now = now.as_ref();
                let connected = now.is_some_and(|s| s.connected);
                health::parts(connected, now.and_then(|s| s.hud.as_ref()), health.as_ref(), asks.get())
            })
        })
    });
    view()
        .gap(px(18.0))
        .child(
            settings_group()
                .id("diagnostics-status")
                .title("服务状态")
                .child(status(service))
                .child(health::rows(parts)),
        )
        .child(wrong(service))
}

fn status(service: Service) -> impl IntoElement {
    let shown = computed(move || {
        let connected = service.connected();
        match service.state() {
            None => ("正在检测", Tone::Neutral),
            Some(DaemonLifecycleState::Starting) => ("正在启动", Tone::Neutral),
            Some(DaemonLifecycleState::Stopping) => ("正在停止", Tone::Neutral),
            Some(DaemonLifecycleState::WaitingForDesktop) => ("等待桌面恢复", Tone::Warn),
            Some(DaemonLifecycleState::Error) => ("启动失败", Tone::Danger),
            Some(DaemonLifecycleState::Terminated) => ("已急停", Tone::Danger),
            Some(DaemonLifecycleState::Takeover) if connected => ("人工接管中", Tone::Teal),
            Some(_) if connected => ("运行中", Tone::Ok),
            Some(_) => ("未连接", Tone::Danger),
        }
    });
    let note = move || {
        let mut lines = Vec::new();
        service.now.with(|s| lines.extend(s.as_ref().and_then(|s| s.detail.clone())));
        if !service.checked.loading() {
            service.checked.with(|c| {
                if let Some((_, took)) = c.filter(|(answer, _)| answer.connected && service.connected()) {
                    lines.push(format!("最近一次检查用时 {} ms", took.as_millis().max(1)));
                }
            });
        }
        let working = service.store.turn.with(|t| t.as_ref().is_some_and(|t| t.outcome.is_none()));
        if working && service.connected() {
            lines.push("重启或停止会中断正在执行的指令。".to_owned());
        }
        (!lines.is_empty()).then(|| lines.join("\n").into())
    };
    let revivable = computed(move || {
        service.state().is_some()
            && (!service.connected() || service.state() == Some(DaemonLifecycleState::Terminated))
    });
    // A service that failed to start says why itself.
    let refused = move || {
        let told = service.now.with(|s| s.as_ref().and_then(|s| s.detail.clone()));
        service.refused.get().filter(|why| told.as_deref() != Some(why.as_str()))
    };
    setting_row()
        .id("diagnostics-service")
        .title("本机控制服务")
        .note(note)
        .error(refused)
        .badge(
            badge()
                .label(move || shown.get().0)
                .tone(move || shown.get().1),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .justify_end()
                .gap(px(8.0))
                .child(
                    button()
                        .label("重新探测")
                        .icon(Icon::RefreshCw)
                        .small(true)
                        .busy(move || service.checked.loading())
                        .on_press(move || service.checked.refetch()),
                )
                .child(when(revivable, move || {
                    button()
                        .label("重连控制服务")
                        .icon(Icon::Power)
                        .small(true)
                        .busy(move || service.busy())
                        .on_press(move || service.revive())
                }))
                .child(when(
                    move || !revivable.get() && service.connected(),
                    move || {
                        let act = move |act: End, label: &'static str| {
                            button()
                                .label(label)
                                .small(true)
                                .busy(move || service.busy())
                                .on_press(move || service.end(act))
                        };
                        view()
                            .flex_row()
                            .gap(px(8.0))
                            .child(act(End::Restart, "重启服务").icon(Icon::RotateCw))
                            .child(act(End::Stop, "停止服务").tone(ButtonTone::Quiet))
                    },
                )),
        )
}

fn wrong(service: Service) -> impl IntoElement {
    let store = service.store;
    let found = computed(move || {
        let now = service.now.get();
        let health = store.control_health.get();
        let assistant = store.assistant.with(|a| a.error.clone());
        let unsaved = store.field_errors.get();
        store.snapshot.with(|snapshot| {
            issues(snapshot, now.as_ref(), health.as_ref(), assistant.as_deref(), &unsaved)
        })
    });
    let none = computed(move || found.with(Vec::is_empty));
    // Over the page already; to say nothing is wrong under it would be false.
    let told = computed(move || {
        store.problem.with(Option::is_some) || store.unwritten.with(Option::is_some)
    });
    when(move || !(none.get() && told.get()), move || {
        settings_group()
            .title("当前异常与告警")
            .child(each(
                found,
                |issue: &Issue| issue.key.clone(),
                move |issue, _| row(service, issue),
            ))
            .child(when(none, move || {
                cell().child(
                    text(move || {
                        if service.state().is_none() {
                            "正在检测…"
                        } else {
                            "当前没有影响任务的异常记录。"
                        }
                    })
                    .text_size(px(12.0))
                    .text_color(theme::INK_SECONDARY),
                )
            }))
    })
}

fn row(service: Service, issue: ReadSignal<Issue>) -> impl IntoElement {
    let store = service.store;
    let mark = computed(move || issue.with(|i| i.weight.mark()));
    setting_row()
        .title(move || issue.with(|i| i.title))
        .note(move || issue.with(|i| i.detail.clone()))
        .badge(
            badge()
                .label(move || mark.get().0)
                .tone(move || mark.get().1),
        )
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(dynamic(move || {
                    issue.with(|i| i.remedy).map(|remedy| match remedy {
                        Remedy::Service => button()
                            .label("重连控制服务")
                            .small(true)
                            .busy(move || service.busy())
                            .on_press(move || service.revive()),
                        Remedy::Setting(page, section) => button()
                            .label("前往设置")
                            .small(true)
                            .on_press(move || {
                                let field = issue.with_untracked(|i| i.key.clone());
                                store.nav.go_to_field(page, section, field);
                            }),
                        Remedy::Default => button()
                            .label("改为默认值")
                            .small(true)
                            .on_press(move || {
                                let key = issue.with_untracked(|i| i.key.to_string());
                                store.replace_invalid(vec![key]);
                            }),
                    })
                }))
                .child(when(
                    move || issue.with(|i| i.dismissable),
                    move || {
                        button()
                            .label("消除")
                            .tone(ButtonTone::Quiet)
                            .small(true)
                            .on_press(move || {
                                let field = issue.with_untracked(|i| i.key.clone());
                                store.field_errors.update(|e| {
                                    e.remove(&field);
                                });
                            })
                    },
                )),
        )
}
