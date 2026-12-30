//! What the running service can do: the shortcuts, listening, and drawing on the
//! screen.

use kiki_dive_runtime::control::{
    HotkeyMonitorFault, HotkeyMonitorHealth, HotkeyMonitorState, SpeechListenFault,
    SpeechListenState, SpeechListenStatus,
};
use kiki_desktop_core::commands::{ControlHealth, HudStatus};
use nsh_core::prelude::*;

use crate::ui::{Tone, badge, setting_row};

/// How a part of the service is.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub word: &'static str,
    pub tone: Tone,
    pub note: Option<String>,
    /// Why it does not work although it should.
    pub broken: Option<String>,
}

fn part(word: &'static str, tone: Tone) -> Part {
    Part { word, tone, note: None, broken: None }
}

/// `reason`, with what the system said about it.
fn with_detail(reason: &str, detail: Option<&str>) -> String {
    match detail.map(str::trim).filter(|d| !d.is_empty()) {
        Some(detail) => format!("{reason}\n原因：{detail}"),
        None => reason.to_owned(),
    }
}

fn shortcuts(health: &HotkeyMonitorHealth) -> Part {
    if health.state == HotkeyMonitorState::Healthy {
        return part("正常", Tone::Ok);
    }
    let reason = match health.fault {
        Some(HotkeyMonitorFault::PermissionMissing) => {
            "系统还没有允许 Kiki Dive 监听键盘。请打开「系统设置 → 隐私与安全性 → 输入监控」，允许 Kiki Dive；允许后还不起作用，就重新打开 Kiki Dive。"
        }
        Some(HotkeyMonitorFault::Unsupported) => "这个桌面环境不让应用监听键盘。",
        Some(HotkeyMonitorFault::Disconnected) => "键盘监听中断了，正在自动重试。",
        Some(HotkeyMonitorFault::Backend) | None => "键盘监听出错了，正在自动重试。",
    };
    Part {
        broken: Some(with_detail(reason, health.detail.as_deref())),
        ..part("不起作用", Tone::Danger)
    }
}

fn listening(speech: &SpeechListenStatus) -> Part {
    let told = |reason: &str| Some(with_detail(reason, speech.detail.as_deref()));
    match speech.state {
        SpeechListenState::Off if speech.fault.is_some() => Part {
            note: told("还没有可用的语音识别。"),
            ..part("不能监听", Tone::Warn)
        },
        SpeechListenState::Off => part("没有在监听", Tone::Neutral),
        SpeechListenState::Listening => Part {
            note: speech.wake_enabled.then(|| "听到唤醒词后才开始记录。".to_owned()),
            ..part("正在监听", Tone::Ok)
        },
        SpeechListenState::Recovering => Part {
            note: told(match speech.fault {
                Some(SpeechListenFault::Microphone) => "麦克风中断了，正在自动重试。",
                _ => "语音识别出错了，正在自动重试。",
            }),
            ..part("正在恢复", Tone::Warn)
        },
        SpeechListenState::Failed => Part {
            broken: told(match speech.fault {
                Some(SpeechListenFault::Configuration) => "语音识别的设置不能用，改好之前不会再试。",
                Some(SpeechListenFault::Microphone) => "麦克风多次出错，已经不再重试。",
                _ => "语音识别多次出错，已经不再重试。",
            }),
            ..part("已停止", Tone::Danger)
        },
    }
}

/// `hud` is `None` of a service too old to say. `asks` is whether the user chose
/// to confirm each step.
fn hints(hud: Option<&HudStatus>, health: Option<&ControlHealth>, asks: bool) -> Part {
    let Some(hud) = hud else {
        return part("无法确认", Tone::Neutral);
    };
    if !hud.available {
        return match &hud.reason {
            Some(reason) => Part {
                broken: Some(reason.clone()),
                ..part("打不开", Tone::Danger)
            },
            None => part("已在设置里关闭", Tone::Neutral),
        };
    }
    let missing: Vec<&str> = health
        .map(|h| {
            [
                (h.hud.feedback, "不能显示操作反馈。"),
                (h.hud.annotations, "不能画标注。"),
                (!asks || h.hud.confirm_buttons, "没有确认按钮，每一步请在悬浮助手里确认。"),
                (h.hud.password_detection, "认不出密码框，按键提示会全部打码。"),
            ]
        })
        .into_iter()
        .flatten()
        .filter_map(|(can, without)| (!can).then_some(without))
        .collect();
    Part {
        note: (!missing.is_empty()).then(|| missing.join("\n")),
        ..part("可以显示", Tone::Ok)
    }
}

type Row = (&'static str, &'static str, Part);

/// The parts, with the ids and titles of their rows. None of a service that is
/// not connected.
pub fn parts(
    connected: bool,
    hud: Option<&HudStatus>,
    health: Option<&ControlHealth>,
    asks: bool,
) -> Vec<Row> {
    if !connected {
        return Vec::new();
    }
    let mut parts = Vec::new();
    if let Some(health) = health {
        parts.push(("diagnostics-shortcuts", "快捷键与急停", shortcuts(&health.hotkeys)));
        parts.push(("diagnostics-listening", "语音监听", listening(&health.speech)));
    }
    parts.push(("diagnostics-hints", "屏幕提示", hints(hud, health, asks)));
    parts
}

pub fn rows(parts: Memo<Vec<Row>>) -> impl IntoElement {
    each(
        parts,
        |(id, ..): &Row| *id,
        |row, _| {
            let read = move |f: fn(&Part) -> Option<String>| {
                move || row.with(|(.., part)| f(part).map(SharedString::from))
            };
            let (id, title) = row.with_untracked(|(id, title, _)| (*id, *title));
            setting_row()
                .id(id)
                .title(title)
                .note(read(|p| p.note.clone()))
                .error(read(|p| p.broken.clone()))
                .badge(
                    badge()
                        .label(move || row.with(|(.., part)| part.word))
                        .tone(move || row.with(|(.., part)| part.tone)),
                )
        },
    )
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::control::HudCapabilities;

    use super::*;

    #[test]
    fn dead_shortcuts_say_why() {
        assert_eq!(shortcuts(&HotkeyMonitorHealth::default()).broken, None);
        let dead = shortcuts(&HotkeyMonitorHealth {
            state: HotkeyMonitorState::Recovering,
            fault: Some(HotkeyMonitorFault::PermissionMissing),
            detail: Some(" ".into()),
            failures: 3,
        });
        assert_eq!((dead.word, dead.tone), ("不起作用", Tone::Danger));
        let why = dead.broken.unwrap();
        assert!(why.contains("输入监控") && !why.contains("原因"), "{why}");
    }

    #[test]
    fn listening_that_ended_is_not_listening_that_recovers() {
        let status = |state, fault| SpeechListenStatus {
            state,
            fault,
            detail: Some("device lost".into()),
            ..Default::default()
        };
        let mic = Some(SpeechListenFault::Microphone);
        let recovering = listening(&status(SpeechListenState::Recovering, mic));
        assert_eq!((recovering.word, recovering.broken), ("正在恢复", None));
        assert!(recovering.note.unwrap().ends_with("原因：device lost"));
        let failed = listening(&status(SpeechListenState::Failed, mic));
        assert_eq!(failed.word, "已停止");
        assert!(failed.broken.unwrap().contains("不再重试"));
        let off = listening(&SpeechListenStatus::default());
        assert_eq!((off.word, off.note, off.broken), ("没有在监听", None, None));
    }

    #[test]
    fn hints_turned_off_are_no_failure() {
        let hud = |available, reason: Option<&str>| HudStatus {
            available,
            reason: reason.map(str::to_owned),
        };
        assert_eq!(hints(None, None, false).word, "无法确认");
        assert_eq!(hints(Some(&hud(false, None)), None, false).broken, None);
        let failed = hints(Some(&hud(false, Some("没有可用的显示器"))), None, false);
        assert_eq!(failed.broken.as_deref(), Some("没有可用的显示器"));

        let mut health = ControlHealth {
            hud: HudCapabilities {
                feedback: true,
                annotations: true,
                confirm_buttons: false,
                confirm_shortcut: true,
                password_detection: false,
            },
            ..Default::default()
        };
        let shown = hud(true, None);
        assert!(hints(Some(&shown), Some(&health), false).note.unwrap().contains("打码"));
        health.hud.password_detection = true;
        // Nothing asks unless the user chose so.
        assert_eq!(hints(Some(&shown), Some(&health), false).note, None);
        assert!(hints(Some(&shown), Some(&health), true).note.unwrap().contains("确认"));
    }

    #[test]
    fn nothing_is_said_of_a_service_that_is_not_there() {
        let health = ControlHealth::default();
        assert!(parts(false, None, Some(&health), false).is_empty());
        let ids: Vec<_> = parts(true, None, Some(&health), false).iter().map(|(id, ..)| *id).collect();
        assert_eq!(ids, ["diagnostics-shortcuts", "diagnostics-listening", "diagnostics-hints"]);
    }
}
