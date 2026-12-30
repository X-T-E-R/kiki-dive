//! 浏览器与工作区: the browser the assistant drives, and what the conversation
//! may do on this machine.

use kiki_dive_runtime::config::AppConfig;
use nsh_core::prelude::*;

use super::{Around, model, part};
use crate::{
    setting,
    settings::bound::{Setting, number_row, text_row, toggle_row},
    ui::{Tone, badge, setting_row, settings_group},
};

pub fn tools(around: Around) -> impl IntoElement {
    view()
        .gap(px(14.0))
        .child(part("浏览器与工作区"))
        .child(
            settings_group()
                .title("浏览器自动化")
                .child(browser(around))
                .child(number_row(
                    "devices-ego-timeout",
                    "脚本超时",
                    setting!(tools.ego.timeout_ms),
                    |f| {
                        f.unit("ms")
                            .step(5_000.0)
                            .min(1_000.0)
                            .max(600_000.0)
                            .zero_label(SharedString::from("不设上限"))
                            .restore(30_000.0)
                    },
                )),
        )
        .child(
            settings_group()
                .title("本机工作区与终端")
                .child(text_row(
                    "devices-chat-tools",
                    "工作目录",
                    Setting {
                        get: |c| c.chat.tools.workspace_root.clone().unwrap_or_default(),
                        set: |c: &mut AppConfig, path: String| {
                            let path = path.trim();
                            c.chat.tools.workspace_root = (!path.is_empty()).then(|| path.to_owned());
                        },
                    },
                    "默认当前目录",
                ))
                .child(toggle_row(
                    "devices-chat-read",
                    "允许读取文件",
                    setting!(chat.tools.enable_read_builtins),
                ))
                .child(toggle_row(
                    "devices-chat-write",
                    "允许修改或创建文件",
                    setting!(chat.tools.enable_write_builtins),
                ))
                .child(toggle_row(
                    "devices-chat-run",
                    "允许运行终端命令",
                    setting!(chat.tools.enable_run_command),
                ))
                .child(toggle_row(
                    "devices-chat-deliver",
                    "允许向我发送消息",
                    setting!(chat.tools.enable_host_delivery),
                )),
        )
}

fn browser(around: Around) -> impl IntoElement {
    let devices = around.devices;
    let state = computed(move || {
        let found = devices.with(|d| d.map(|d| d.cross_targets.ego_available));
        match (found, devices.loading()) {
            (Some(true), _) => ("可以使用", Tone::Ok),
            (Some(false), _) => ("不可用", Tone::Neutral),
            (None, true) => ("正在检测", Tone::Neutral),
            (None, false) => ("未检测", Tone::Neutral),
        }
    });
    let version = computed(move || {
        devices.with(|d| d?.cross_targets.ego_cli_version.as_deref().map(model::version))
    });
    setting_row()
        .title("Ego 浏览器")
        .note(move || devices.with(|d| d?.cross_targets.ego_detail.clone().map(SharedString::from)))
        .badge(
            view()
                .flex_row()
                .gap(px(6.0))
                .child(
                    badge()
                        .label(move || state.get().0)
                        .tone(move || state.get().1),
                )
                .child(when(
                    move || version.with(Option::is_some),
                    move || badge().label(move || version.get().unwrap_or_default()),
                )),
        )
}
