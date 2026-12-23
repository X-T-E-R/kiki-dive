//! Installing a plugin from this computer.

use kiki_desktop_core::{commands, plugins::Installation};
use nsh_core::prelude::*;

use super::Inventory;
use crate::{
    settings::job::Job,
    store::Store,
    ui::{ButtonTone, Icon, button, setting_row, settings_group, text_field},
};

/// What was installed, for the user.
fn told(done: &Installation) -> String {
    let (name, version) = (&done.manifest.name, &done.manifest.version);
    match &done.replaced {
        Some(old) if old != version => format!("「{name}」已从 {old} 更新到 {version}"),
        Some(_) => format!("已重新安装「{name}」{version}"),
        None => format!("已安装并启用「{name}」{version}"),
    }
}

pub fn group(store: Store, inventory: Inventory) -> impl IntoElement {
    let path = signal(SharedString::default());
    let done = signal(None::<SharedString>);
    let install = Job::new(store, "安装插件时出错");
    let open = Job::new(store, "插件目录没有打开");

    let start = move || {
        let source = path.get_untracked().trim().to_owned();
        done.set(None);
        if source.is_empty() {
            install
                .error
                .set(Some("请输入本地插件目录、.zip 或 .cua-plugin 文件路径。".into()));
            return;
        }
        install.run(
            move |app| async move { commands::install_plugin_from_path(&app, source).await },
            move |(installed, receipt)| {
                store.take_receipt(receipt);
                Ok(installed)
            },
            move |installed| {
                path.set(SharedString::default());
                done.set(Some(told(&installed).into()));
            },
        );
    };

    // Installed but not enabled is still installed.
    effect(move || {
        if install.error.with(Option::is_some) {
            inventory.refetch();
        }
    });

    settings_group().title("安装").child(
        setting_row()
            .id("plugins-install")
            .title("安装本地插件")
            .note(done)
            .stacked(true)
            .error(move || install.error.get().or_else(|| open.error.get()))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        view().flex_1().min_w(px(220.0)).child(
                            text_field()
                                .value(path)
                                .label("本地插件路径")
                                .placeholder("输入或粘贴本地插件路径")
                                .mono(true)
                                .immediate(true)
                                .disabled(install.busy)
                                .on_change(move |typed: &SharedString| {
                                    path.set(typed.clone());
                                    done.set(None);
                                    install.error.set(None);
                                })
                                .on_submit(move |_: &SharedString| start()),
                        ),
                    )
                    .child(
                        button()
                            .label(move || {
                                if install.busy.get() {
                                    "正在安装…"
                                } else {
                                    "安装"
                                }
                            })
                            .busy(install.busy)
                            .on_press(start),
                    )
                    .child(
                        button()
                            .label("打开目录")
                            .icon(Icon::FolderOpen)
                            .tone(ButtonTone::Quiet)
                            .busy(open.busy)
                            .on_press(move || {
                                open.run(
                                    |app| async move { commands::open_plugins_directory(&app, None).await },
                                    Ok,
                                    |()| {},
                                );
                            }),
                    ),
            ),
    )
}
