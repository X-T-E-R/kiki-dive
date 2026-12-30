//! 执行与快捷键: who has the mouse, how actions are carried out, the global
//! shortcuts and whether they work, and what the assistant may use.

use kiki_dive_runtime::{
    config::AppConfig,
    control::{
        ExecutionMode, HotkeyMonitorFault, HotkeyMonitorHealth, HotkeyMonitorState,
        SpeechListenFault, SpeechListenState, SpeechListenStatus,
        coexistence::normalize_hotkey_chord,
    },
    desktop::Rect,
};
use kiki_desktop_core::commands::{self, DaemonLifecycleState, SystemPermission};
use nsh_core::prelude::*;

use super::chat::applies::{exceptions, reasons};
use crate::{
    nav::{Page, VoiceTab},
    setting,
    settings::{
        bound::{Number, Setting, number_row, number_setting, segmented_row, select_row, toggle_row},
        job::Job,
        page_title,
    },
    store::{Store, store},
    ui::{
        Tone, badge, button, collapsible_section, notice, setting_row, settings_group,
        shortcut_field, toggle,
    },
};

pub fn page() -> impl IntoElement {
    let store = store();
    // The service may have come or gone while nothing told of it.
    store.run(|app| async move {
        commands::emit_daemon_lifecycle(&app, &app).await;
        Ok(())
    });
    let start = Job::new(store, "控制服务没有启动");
    view()
        .gap(px(18.0))
        .child(page_title(
            "执行与快捷键",
            Some(service_state(store)),
            Some(reconnect(store, start)),
        ))
        .child(not_running(store, start.error))
        .child(dead_shortcuts(store))
        .child(control(store))
        .child(shortcuts(store))
        .child(listening(store))
        .child(limits(store))
}

fn service_state(store: Store) -> impl IntoElement {
    let state = move || store.lifecycle.with(|l| (l.connected, l.state));
    badge()
        .label(move || match state() {
            (true, DaemonLifecycleState::Terminated) => "已急停",
            (true, _) => "本机控制服务在线",
            (false, DaemonLifecycleState::Starting) => "控制服务启动中",
            (false, DaemonLifecycleState::WaitingForDesktop) => "等待桌面恢复",
            (false, _) => "控制服务未连接",
        })
        .tone(move || match state() {
            (true, DaemonLifecycleState::Terminated) => Tone::Danger,
            (true, _) => Tone::Ok,
            (false, _) => Tone::Warn,
        })
}

/// Starts the service again, also after an emergency stop.
fn reconnect(store: Store, start: Job) -> impl IntoElement {
    let stopped = computed(move || {
        store
            .lifecycle
            .with(|l| l.connected && l.state == DaemonLifecycleState::Terminated)
    });
    let run = move || {
        start.run(
            |app| async move { commands::start_local_daemon(&app).await },
            move |now| {
                let why = now.detail.clone().unwrap_or("没能连上控制服务，请重试。".to_owned());
                let started = now.connected.then_some(()).ok_or(why);
                store.lifecycle.set(now);
                started
            },
            |()| {},
        );
    };
    view().child(when(
        move || stopped.get() || !store.lifecycle.with(|l| l.connected),
        move || {
            button()
                .label(move || match (start.busy.get(), stopped.get()) {
                    (true, _) => "正在连接…",
                    (_, true) => "恢复",
                    (_, false) => "重新连接",
                })
                .small(true)
                .busy(start.busy)
                .on_press(run)
        },
    ))
}

/// Why there is no service, or why it stays stopped: `refused` once starting it
/// was tried.
fn not_running(store: Store, refused: Signal<Option<SharedString>>) -> impl IntoElement {
    let why = computed(move || {
        store.lifecycle.with(|l| match l.state {
            DaemonLifecycleState::Starting => None,
            DaemonLifecycleState::Error | DaemonLifecycleState::WaitingForDesktop if !l.connected => {
                l.detail.clone().map(SharedString::from).or_else(|| refused.get())
            }
            DaemonLifecycleState::Terminated => refused.get(),
            _ if l.connected => None,
            _ => refused.get(),
        })
    });
    when(move || why.with(Option::is_some), move || {
        notice()
            .tone(Tone::Danger)
            .title(move || {
                if store.lifecycle.with(|l| l.connected) {
                    "没能恢复控制服务"
                } else {
                    "控制服务没有启动"
                }
            })
            .note(why)
    })
}

/// Why no global shortcut works; `None` while they do, or no service listens.
fn deaf(store: Store) -> Memo<Option<HotkeyMonitorHealth>> {
    computed(move || {
        store.control_health.with(|h| {
            h.as_ref()
                .map(|h| h.hotkeys.clone())
                .filter(|h| h.state == HotkeyMonitorState::Recovering)
        })
    })
}

/// With what the system said about it, when it said anything.
fn with_detail(reason: &str, detail: Option<&String>) -> SharedString {
    match detail.map(|d| d.trim()).filter(|d| !d.is_empty()) {
        Some(detail) => format!("{reason}\n原因：{detail}").into(),
        None => reason.to_owned().into(),
    }
}

fn dead_shortcuts(store: Store) -> impl IntoElement {
    let deaf = deaf(store);
    let why = move || {
        let health = deaf.get()?;
        let reason = match health.fault {
            Some(HotkeyMonitorFault::PermissionMissing) => {
                "系统还没有允许 Kiki Dive 监听键盘。请打开「系统设置 → 隐私与安全性 → 输入监控」，允许 Kiki Dive；允许后还不起作用，就重新打开 Kiki Dive。"
            }
            Some(HotkeyMonitorFault::Unsupported) => "这个桌面环境不让应用监听键盘。",
            Some(HotkeyMonitorFault::Disconnected) => "键盘监听中断了，正在自动重试。",
            Some(HotkeyMonitorFault::Backend) | None => "键盘监听出错了，正在自动重试。",
        };
        Some(with_detail(reason, health.detail.as_ref()))
    };
    let forbidden = move || {
        let missing = Some(HotkeyMonitorFault::PermissionMissing);
        deaf.with(|h| h.as_ref().is_some_and(|h| h.fault == missing))
    };
    when(move || deaf.with(Option::is_some), move || {
        notice()
            .tone(Tone::Danger)
            .title("全局快捷键现在都不起作用，包括急停")
            .note(why)
            .action(move || forbidden().then(|| SharedString::from("打开系统设置")))
            .on_action(move || {
                store.run(|_| commands::open_permission_page(SystemPermission::InputMonitoring));
            })
    })
}

fn control(store: Store) -> impl IntoElement {
    let mode = store.setting(|c| match c.control.execution_mode {
        ExecutionMode::Standard => "所有操作直接执行，不询问。",
        ExecutionMode::StepConfirm => "每一步都先问我。",
        ExecutionMode::DryRun => "只演示要做什么，不动鼠标和键盘。",
        ExecutionMode::Guide => "只告诉我怎么做，由我自己操作。",
    });
    let yields = store.setting(|c| c.control.coexistence.auto_yield);
    let hands_off = store.setting(|c| c.control.coexistence.is_background_strict());
    // Only Windows lets an application work the controls of another's windows.
    let without_hands = if cfg!(windows) {
        "只操作窗口里的控件，不动鼠标和键盘。"
    } else {
        "这台电脑上的操作都要用鼠标和键盘，选这一项就什么都做不了。"
    };
    settings_group()
        .title("控制方式")
        .child(
            segmented_row(
                "exec-operation-mode",
                "谁优先",
                setting!(control.coexistence.operation_mode),
                &[
                    ("preferred", "后台优先"),
                    ("background_strict", "只在后台"),
                    ("foreground", "使用前台"),
                ],
            )
            .note(move || hands_off.get().then(|| SharedString::from(without_hands))),
        )
        .child(toggle_row(
            "exec-auto-yield",
            "我移动鼠标时暂停",
            setting!(control.coexistence.auto_yield),
        ))
        .child(number_row(
            "exec-deadband",
            "动鼠标触发阈值",
            setting!(control.coexistence.deadband_px),
            |f| f.unit("px").step(2.0).disabled(move || !yields.get()),
        ))
        .child(
            select_row(
                "exec-execution-mode",
                "执行方式",
                setting!(control.execution_mode),
                &[
                    ("standard", "直接执行"),
                    ("step_confirm", "逐步确认"),
                    ("dry_run", "预演"),
                    ("guide", "只指导"),
                ],
            )
            .note(move || Some(SharedString::from(mode.get()))),
        )
        .child(segmented_row(
            "exec-pacing",
            "执行节奏",
            setting!(control.pacing),
            &[("calm", "舒缓"), ("standard", "标准"), ("fast", "紧凑")],
        ))
}

/// A global shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    Summon,
    Takeover,
    Estop,
    PushToTalk,
}

impl Shortcut {
    const ALL: [Shortcut; 4] = [
        Shortcut::Summon,
        Shortcut::Takeover,
        Shortcut::Estop,
        Shortcut::PushToTalk,
    ];

    /// What a conflict calls it.
    fn name(self) -> &'static str {
        match self {
            Shortcut::Summon => "唤起助手",
            Shortcut::Takeover => "人工接管",
            Shortcut::Estop => "急停",
            Shortcut::PushToTalk => "按住说话",
        }
    }

    fn of(self, config: &AppConfig) -> String {
        let hotkeys = &config.ui.hotkeys;
        match self {
            Shortcut::Summon => hotkeys.summon.clone(),
            Shortcut::Takeover => hotkeys.takeover.clone(),
            Shortcut::Estop => hotkeys.estop.clone(),
            Shortcut::PushToTalk => config
                .resolve_audio_input(None, None, false)
                .map(|input| input.effective.ptt_shortcut)
                .unwrap_or_default(),
        }
    }

    /// The shortcut that is the same keys as this one, however each is spelled.
    fn conflict(self, config: &AppConfig) -> Option<Shortcut> {
        let keys = normalize_hotkey_chord(&self.of(config))?;
        Self::ALL
            .into_iter()
            .filter(|other| *other != self)
            .find(|other| normalize_hotkey_chord(&other.of(config)).as_ref() == Some(&keys))
    }
}

fn shortcut_row(
    store: Store,
    id: &'static str,
    title: &'static str,
    shortcut: Shortcut,
    at: Setting<String>,
) -> impl IntoElement {
    setting_row().id(id).title(title).badge(dead_badge(store)).child(
        shortcut_field()
            .label(title)
            .value(store.setting(move |c| SharedString::from((at.get)(c))))
            .on_change(move |keys: &SharedString| {
                let keys = keys.to_string();
                store.change(id, move |c| {
                    (at.set)(c, keys.clone());
                    match shortcut.conflict(c) {
                        Some(other) => Err(format!(
                            "「{}」与「{}」快捷键冲突，请重新录制。",
                            shortcut.name(),
                            other.name()
                        )),
                        None => Ok(()),
                    }
                });
            }),
    )
}

fn dead_badge(store: Store) -> View {
    let deaf = deaf(store);
    view().child(when(
        move || deaf.with(Option::is_some),
        || badge().label("不起作用").tone(Tone::Danger),
    ))
}

fn shortcuts(store: Store) -> impl IntoElement {
    settings_group()
        .title("全局快捷键与急停")
        .child(shortcut_row(
            store,
            "exec-hotkeys",
            "唤起悬浮助手",
            Shortcut::Summon,
            setting!(ui.hotkeys.summon),
        ))
        .child(shortcut_row(
            store,
            "exec-hotkey-takeover",
            "人工接管 / 恢复",
            Shortcut::Takeover,
            setting!(ui.hotkeys.takeover),
        ))
        .child(shortcut_row(
            store,
            "exec-hotkey-estop",
            "全局急停",
            Shortcut::Estop,
            setting!(ui.hotkeys.estop),
        ))
        .child(
            toggle_row(
                "exec-double-escape",
                "连按两次 Esc 急停",
                setting!(ui.hotkeys.double_escape_estop),
            )
            .badge(dead_badge(store)),
        )
}

/// How listening goes, in a word and why.
fn heard(speech: &SpeechListenStatus) -> (&'static str, Tone, Option<SharedString>) {
    let detail = speech.detail.as_ref();
    match (speech.state, speech.fault) {
        (SpeechListenState::Listening, _) => (
            "正在监听",
            Tone::Ok,
            speech.wake_enabled.then(|| "听到唤醒词后才开始记录。".into()),
        ),
        (SpeechListenState::Off, Some(_)) => {
            ("不能监听", Tone::Warn, Some("还没有可用的语音识别，请先设置。".into()))
        }
        (SpeechListenState::Off, None) => ("没有在监听", Tone::Neutral, None),
        (SpeechListenState::Recovering, fault) => {
            let reason = match fault {
                Some(SpeechListenFault::Microphone) => "麦克风中断了，正在自动重试。",
                _ => "语音识别出错了，正在自动重试。",
            };
            ("正在恢复", Tone::Warn, Some(with_detail(reason, detail)))
        }
        (SpeechListenState::Failed, fault) => {
            let reason = match fault {
                Some(SpeechListenFault::Configuration) => "语音识别的设置不能用，改好之前不会再试。",
                Some(SpeechListenFault::Microphone) => "麦克风多次出错，已经不再重试。",
                _ => "语音识别多次出错，已经不再重试。",
            };
            ("已停止", Tone::Danger, Some(with_detail(reason, detail)))
        }
    }
}

/// Whether the assistant hears the user. Only a connected service knows.
fn listening(store: Store) -> impl IntoElement {
    let speech =
        computed(move || store.control_health.with(|h| h.as_ref().map(|h| h.speech.clone())));
    let heard = computed(move || speech.with(|s| s.as_ref().map(heard)));
    when(move || heard.with(Option::is_some), move || {
        settings_group().title("语音").child(
            setting_row()
                .id("exec-listening")
                .title("语音监听")
                .badge(
                    badge()
                        .label(move || heard.get().map_or("", |(word, ..)| word))
                        .tone(move || heard.get().map_or(Tone::Neutral, |(_, tone, _)| tone)),
                )
                .note(move || heard.get()?.2)
                .child(button().label("输入与唤醒").small(true).on_press(move || {
                    store.nav.voice_tab.set(VoiceTab::Input);
                    store.nav.go(Page::Voice);
                })),
        )
    })
}

const REGION: Rect = Rect {
    x: 0,
    y: 0,
    width: 800,
    height: 600,
};

/// A side of the region that is checked. Nothing to set while there is none.
macro_rules! region {
    ($side:ident) => {
        Setting {
            get: |c| c.control.verify_roi.unwrap_or(REGION).$side,
            set: |c, value| {
                if let Some(region) = &mut c.control.verify_roi {
                    region.$side = value;
                }
            },
        }
    };
}

fn limits(store: Store) -> impl IntoElement {
    const REGION_ON: &str = "exec-verify-region";
    let region = store.setting(|c| c.control.verify_roi.is_some());
    collapsible_section()
        .id("exec-advanced")
        .title("动作范围与本机服务限制")
        .summary(store.setting(|c| {
            Some(SharedString::from(if c.local_only {
                "仅使用本机服务"
            } else {
                "允许云端与本机服务"
            }))
        }))
        .child(toggle_row("exec-local-only", "模型仅使用本机服务", setting!(local_only)))
        .child(
            setting_row()
                .id(REGION_ON)
                .title("限定结果核对区域")
                .badge(exceptions(store, "control.verify_roi"))
                .note(reasons(store, "control.verify_roi"))
                .child(
                    toggle()
                        .label("限定结果核对区域")
                        .on(region)
                        .on_change(move |on: &bool| {
                            let on = *on;
                            store.set(REGION_ON, move |c| {
                                let region = &mut c.control.verify_roi;
                                *region = on.then(|| region.unwrap_or(REGION));
                            });
                        }),
                ),
        )
        .child(when(region, || {
            setting_row()
                .id(SIDES)
                .title("核对区域坐标与尺寸")
                .stacked(true)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(side("X", region!(x), -10_000.0))
                        .child(side("Y", region!(y), -10_000.0))
                        .child(side("宽", region!(width), 1.0))
                        .child(side("高", region!(height), 1.0)),
                )
        }))
}

const SIDES: &str = "exec-verify-region-sides";

fn side<N: Number>(label: &'static str, at: Setting<N>, min: f64) -> impl IntoElement {
    number_setting(SIDES, label, at, |f| {
        f.unit(format!("{label} · px")).min(min).step(10.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_keys_conflict_however_they_are_spelled() {
        let mut config = AppConfig::default();
        for shortcut in Shortcut::ALL {
            assert_eq!(shortcut.conflict(&config), None, "{shortcut:?}");
        }
        config.ui.hotkeys.takeover = "shift+control+space".to_owned();
        assert_eq!(Shortcut::Takeover.conflict(&config), Some(Shortcut::Summon));
        config.ui.hotkeys.takeover = "Alt+T".to_owned();
        config.audio_input.ptt_shortcut = Some("alt+t".to_owned());
        assert_eq!(Shortcut::Takeover.conflict(&config), Some(Shortcut::PushToTalk));
        config.ui.hotkeys.takeover = String::new();
        assert_eq!(Shortcut::Takeover.conflict(&config), None);
    }
}
