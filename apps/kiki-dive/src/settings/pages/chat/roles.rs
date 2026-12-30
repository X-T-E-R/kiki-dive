//! 任务分工: who listens, and the roles something else gave to a service.

use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::commands::ProviderRole;
use nsh_core::prelude::*;

use super::{
    applies::{exceptions, reasons},
    service::{LOCAL_ROLES, local_role, reset_local_role, service},
};
use crate::{
    nav::{Page, VoiceTab},
    store::Store,
    ui::{button, collapsible_section, setting_row},
};

const ID: &str = "chat-roles";

/// A role of the local service that a model service has now.
#[derive(Clone, PartialEq)]
struct Given {
    role: ProviderRole,
    to: SharedString,
}

fn given(config: &AppConfig) -> Vec<Given> {
    LOCAL_ROLES
        .into_iter()
        .filter_map(|role| {
            let to = service(config, local_role(config, role)?.provider())?.name;
            Some(Given { role, to })
        })
        .collect()
}

fn dictation(config: &AppConfig) -> SharedString {
    match config.routing.speech.provider() {
        "disabled" => "未启用".into(),
        "voice-hub" => "本机语音模型".into(),
        id => service(config, id).map_or_else(|| id.to_owned().into(), |s| s.name),
    }
}

pub fn roles(store: Store) -> impl IntoElement {
    collapsible_section()
        .id(ID)
        .title("任务分工")
        .summary(store.setting(|c| Some(SharedString::from(format!("语音识别：{}", dictation(c))))))
        .child(
            setting_row()
                .title("语音识别")
                .note(store.setting(|c| Some(dictation(c))))
                .child(button().label("前往输入与唤醒").small(true).on_press(move || {
                    store.nav.voice_tab.set(VoiceTab::Input);
                    store.nav.go(Page::Voice);
                })),
        )
        .child(each(store.setting(given), |g: &Given| g.role.label(), move |given, _| {
            let role = given.with_untracked(|g| g.role);
            let (id, key) = match role {
                ProviderRole::Decide => ("chat-role-decide", "routing.decide"),
                ProviderRole::Motor => ("chat-role-motor", "routing.motor"),
                _ => ("chat-role-verify", "routing.verify"),
            };
            let reasons = reasons(store, key);
            setting_row()
                .id(id)
                .title(role.label())
                .badge(exceptions(store, key))
                .note(move || {
                    let to = given.with(|g| g.to.clone());
                    Some(match reasons.get() {
                        Some(reasons) => format!("{to}\n{reasons}").into(),
                        None => to,
                    })
                })
                .child(
                    button()
                        .label("恢复本机默认")
                        .small(true)
                        .on_press(move || store.set(id, move |c| reset_local_role(c, role))),
                )
        }))
}
