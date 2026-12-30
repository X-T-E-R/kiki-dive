//! What is wrong now, worst first, from what the backend says of itself.

use std::collections::HashMap;

use kiki_dive_runtime::control::{HotkeyMonitorState, SpeechListenState};
use kiki_desktop_core::commands::{
    ControlHealth, DaemonLifecycleDto, DaemonLifecycleState, DesktopConfigSnapshot,
};
use nsh_core::prelude::*;

use crate::{
    nav::{Page, SEARCH},
    ui::Tone,
};

/// What deals with an issue.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Remedy {
    /// Starts the service, or readies it again.
    Service,
    /// The setting the issue is about: its page, and the folded section it is in.
    Setting(Page, Option<&'static str>),
    /// Writes the default over the entry of the file the issue is about.
    Default,
}

/// How much is at stake.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Weight {
    /// No task runs until it is dealt with.
    Blocks,
    /// Tasks run, but the user cannot stop them as usual.
    Danger,
    Notice,
}

impl Weight {
    pub const fn mark(self) -> (&'static str, Tone) {
        match self {
            Weight::Blocks => ("阻断", Tone::Danger),
            Weight::Danger => ("注意", Tone::Danger),
            Weight::Notice => ("提示", Tone::Warn),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    /// What it is about: the row's id of a setting that was not saved, the key of
    /// an entry of the file.
    pub key: SharedString,
    pub weight: Weight,
    pub title: &'static str,
    pub detail: Option<SharedString>,
    pub remedy: Option<Remedy>,
    /// Whether it is only news, which the user can put away.
    pub dismissable: bool,
}

/// Where the setting whose row is `field` is.
fn setting(field: &str) -> Option<Remedy> {
    if let Some(entry) = SEARCH.iter().find(|entry| entry.field == field) {
        return Some(Remedy::Setting(entry.page, entry.section));
    }
    // A row's id starts with the name of its page.
    let page = field.split('-').next().and_then(Page::named)?;
    Some(Remedy::Setting(page, None))
}

/// `service` is `None` until it was asked how it is.
pub fn issues(
    snapshot: &DesktopConfigSnapshot,
    service: Option<&DaemonLifecycleDto>,
    health: Option<&ControlHealth>,
    assistant: Option<&str>,
    unsaved: &HashMap<SharedString, SharedString>,
) -> Vec<Issue> {
    use Weight::{Blocks, Danger, Notice};
    let mut found = Vec::new();
    let mut add = |key: &str, weight, title, detail: Option<&str>, remedy, dismissable| {
        found.push(Issue {
            key: key.to_owned().into(),
            weight,
            title,
            detail: detail.map(|d| d.to_owned().into()),
            remedy,
            dismissable,
        });
    };
    let unreadable = snapshot
        .config_read_error
        .as_deref()
        .or(snapshot.config_load_error.as_deref());
    if let Some(detail) = unreadable {
        if snapshot.can_overwrite_config {
            let title = "读取本机配置时遇到问题，请核对配置字段。";
            add("config", Notice, title, Some(detail), None, false);
        } else {
            let title = "读取本机配置时遇到问题，已锁定写入以保护原文件。";
            add("config", Blocks, title, Some(detail), None, false);
        }
    }
    if let Some(service) = service {
        // Why is told where its state is.
        let remedy = Some(Remedy::Service);
        match service.state {
            // On its way: what comes of it shows soon.
            DaemonLifecycleState::Starting | DaemonLifecycleState::Stopping => {}
            DaemonLifecycleState::WaitingForDesktop => {
                add("service", Notice, "屏幕恢复之前，AI 不能操作这台电脑", None, None, false);
            }
            DaemonLifecycleState::Terminated => {
                add("service", Blocks, "本机控制服务已急停", None, remedy, false);
            }
            _ if !service.connected => {
                add("service", Blocks, "本机控制服务尚未就绪", None, remedy, false);
            }
            DaemonLifecycleState::Takeover => {
                add("service", Notice, "人工接管中，自动操作已暂停", None, None, false);
            }
            _ => {}
        }
        if service.connected {
            if health.is_some_and(|h| h.hotkeys.state == HotkeyMonitorState::Recovering) {
                let title = "快捷键现在都不起作用，急停键也不行";
                add("shortcuts", Danger, title, None, None, false);
            }
            if service.hud.as_ref().is_some_and(|h| !h.available && h.reason.is_some()) {
                add("hints", Notice, "屏幕提示打不开，AI 操作时看不到提示", None, None, false);
            }
            if health.is_some_and(|h| h.speech.state == SpeechListenState::Failed) {
                let remedy = Some(Remedy::Setting(Page::Voice, None));
                add("listening", Notice, "语音监听已停止", None, remedy, false);
            }
        }
    }
    if let Some(error) = assistant.filter(|e| !e.trim().is_empty()) {
        add("assistant", Blocks, "助手未能正常运行", Some(error), None, false);
    }
    for field in &snapshot.invalid_fields {
        let mut detail = field.describe();
        if !field.value.is_empty() {
            detail.push_str(&format!("（现在写的是 {}）", field.value));
        }
        let title = "配置文件里有一项不能用，正按默认值运行";
        add(&field.path, Notice, title, Some(&detail), Some(Remedy::Default), false);
    }
    let mut unsaved: Vec<_> = unsaved.iter().collect();
    unsaved.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    for (field, message) in unsaved {
        add(field, Notice, "有一项设置未能保存", Some(message), setting(field), true);
    }
    if snapshot.legacy_config_fallback {
        let title = "已从旧版配置自动兼容加载，保存后会将配置升级为当前格式。";
        add("legacy", Notice, title, None, None, false);
    }
    found
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::config::InvalidField;
    use kiki_desktop_core::commands::{DesktopAppState, HudStatus, build_config_snapshot};

    use super::*;

    fn snapshot() -> DesktopConfigSnapshot {
        let dir = std::env::temp_dir().join("kiki-dive-issues-of-no-config");
        build_config_snapshot(&DesktopAppState::with_config_dir(dir)).unwrap()
    }

    fn service(state: DaemonLifecycleState, connected: bool) -> DaemonLifecycleDto {
        DaemonLifecycleDto {
            connected,
            ..DaemonLifecycleDto::unconnected(state, connected, Some("细节".into()))
        }
    }

    fn titles(found: &[Issue]) -> Vec<&'static str> {
        found.iter().map(|i| i.title).collect()
    }

    #[test]
    fn all_well_is_no_issue() {
        let ready = service(DaemonLifecycleState::Ready, true);
        assert_eq!(issues(&snapshot(), Some(&ready), None, None, &HashMap::new()), []);
        assert_eq!(issues(&snapshot(), None, None, Some(" "), &HashMap::new()), []);
    }

    #[test]
    fn a_service_that_is_not_there_blocks_unless_it_is_coming() {
        let unsaved = HashMap::new();
        for state in [DaemonLifecycleState::Stopped, DaemonLifecycleState::Error] {
            let found = issues(&snapshot(), Some(&service(state, false)), None, None, &unsaved);
            assert_eq!(titles(&found), ["本机控制服务尚未就绪"]);
            assert!(found[0].weight == Weight::Blocks && found[0].remedy == Some(Remedy::Service));
        }
        let starting = service(DaemonLifecycleState::Starting, false);
        assert!(issues(&snapshot(), Some(&starting), None, None, &unsaved).is_empty());
        let waiting = service(DaemonLifecycleState::WaitingForDesktop, false);
        let found = issues(&snapshot(), Some(&waiting), None, None, &unsaved);
        assert!(found.len() == 1 && found[0].weight == Weight::Notice && found[0].remedy.is_none());
        let stopped = service(DaemonLifecycleState::Terminated, true);
        let found = issues(&snapshot(), Some(&stopped), None, None, &unsaved);
        assert_eq!(titles(&found), ["本机控制服务已急停"]);
    }

    #[test]
    fn a_locked_file_blocks_and_a_readable_one_warns() {
        let mut snapshot = snapshot();
        snapshot.config_read_error = Some("第 3 行".into());
        snapshot.can_overwrite_config = false;
        let weight = |snapshot: &DesktopConfigSnapshot| {
            issues(snapshot, None, None, None, &HashMap::new())[0].weight
        };
        assert_eq!(weight(&snapshot), Weight::Blocks);
        snapshot.can_overwrite_config = true;
        assert_eq!(weight(&snapshot), Weight::Notice);
    }

    #[test]
    fn what_a_connected_service_cannot_do_is_listed() {
        let mut ready = service(DaemonLifecycleState::Ready, true);
        ready.hud = Some(HudStatus { available: false, reason: None });
        let mut health = ControlHealth::default();
        let unsaved = HashMap::new();
        assert_eq!(issues(&snapshot(), Some(&ready), Some(&health), None, &unsaved), []);

        ready.hud = Some(HudStatus { available: false, reason: Some("没有显示器".into()) });
        health.hotkeys.state = HotkeyMonitorState::Recovering;
        health.speech.state = SpeechListenState::Failed;
        let found = issues(&snapshot(), Some(&ready), Some(&health), None, &unsaved);
        let marks: Vec<_> = found.iter().map(|i| (i.key.as_str(), i.weight)).collect();
        assert_eq!(
            marks,
            [
                ("shortcuts", Weight::Danger),
                ("hints", Weight::Notice),
                ("listening", Weight::Notice),
            ]
        );

        // What it said last does not outlive it.
        let gone = service(DaemonLifecycleState::Stopped, false);
        let found = issues(&snapshot(), Some(&gone), Some(&health), None, &unsaved);
        assert_eq!(titles(&found), ["本机控制服务尚未就绪"]);
    }

    #[test]
    fn each_bad_entry_of_the_file_is_listed_with_what_it_says() {
        let bad = |path: &str, value: &str| InvalidField {
            path: path.into(),
            reason: "取值无效".into(),
            value: value.into(),
            isolated_path: path.into(),
        };
        let mut snapshot = snapshot();
        snapshot.invalid_fields = vec![bad("ui.theme", "\"neon\""), bad("tools.ego", "")];
        let found = issues(&snapshot, None, None, None, &HashMap::new());
        let details: Vec<_> = found.iter().map(|i| i.detail.as_deref().unwrap()).collect();
        assert_eq!(
            details,
            ["ui.theme：取值无效（现在写的是 \"neon\"）", "tools.ego：取值无效"]
        );
        assert!(found.iter().all(|i| i.remedy == Some(Remedy::Default)));
    }

    #[test]
    fn an_unsaved_setting_leads_to_its_row() {
        let unsaved = HashMap::from([
            ("devices-chat-tools".into(), "路径无效".into()),
            ("appearance-scale".into(), "超出范围".into()),
            ("elsewhere".into(), "未知".into()),
        ]);
        let found = issues(&snapshot(), None, None, None, &unsaved);
        let remedies: Vec<_> = found.iter().map(|i| (i.key.as_str(), i.remedy)).collect();
        assert_eq!(
            remedies,
            [
                ("appearance-scale", Some(Remedy::Setting(Page::Appearance, None))),
                ("devices-chat-tools", Some(Remedy::Setting(Page::Devices, None))),
                ("elsewhere", None),
            ]
        );
    }
}
