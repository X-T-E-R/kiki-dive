//! 插件: installing plugins, which there are, and their settings.

mod fields;
mod install;
mod installed;
mod packs;

use kiki_desktop_core::{commands, plugins::PluginInventory};
use nsh_core::prelude::*;

use crate::{
    settings::{
        job::{Job, failure},
        page_title,
    },
    store::store,
    theme,
    ui::{ButtonTone, Icon, button, cell, hint, notice, settings_group},
};

/// What is installed. Read again whenever a setting changes.
type Inventory = Resource<PluginInventory, SharedString>;

pub fn page() -> impl IntoElement {
    let store = store();
    let inventory: Inventory = resource(
        move || store.snapshot.with(|_| Some(())),
        move |(), _| {
            let read = store.call(|app| async move { commands::list_plugins_and_packs(&app).await });
            async move { read.await.map_err(SharedString::from) }
        },
    );
    let pack = store.setting(|c| c.ui.plugins.active_ui_pack.is_some());
    let changed =
        computed(move || pack.get() || inventory.with(|i| i.is_some_and(|i| i.plugins.iter().any(|p| p.enabled))));
    let restore = Job::new(store, "内置提示没有恢复");
    view()
        .gap(px(18.0))
        .child(page_title(
            "插件",
            None::<View>,
            Some(when(changed, move || {
                button()
                    .label("恢复内置提示")
                    .icon(Icon::RotateCcw)
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .busy(restore.busy)
                    .on_press(move || {
                        restore.run(
                            |app| async move { commands::restore_default_native_hud(&app).await },
                            move |receipt| {
                                store.take_receipt(receipt);
                                Ok(())
                            },
                            |()| {},
                        );
                    })
                    .tooltip(hint("停用全部插件和外观包，文件和设置都保留"))
            })),
        ))
        .child(failure(restore.error))
        .child(install::group(store, inventory))
        .child(packs::group(store, inventory))
        .child(
            settings_group()
                .title("已安装插件")
                .child(when(
                    move || store.overlays_in_screenshots.with(|seen| !seen.is_empty()),
                    || cell().child(notice().title("插件悬浮层会出现在截图里")),
                ))
                .child(when(
                    move || inventory.error().is_some(),
                    move || {
                        cell().child(
                            notice()
                                .title(move || inventory.error().unwrap_or_default())
                                .action(SharedString::from("重试"))
                                .busy(move || inventory.loading())
                                .on_action(move || inventory.refetch()),
                        )
                    },
                ))
                .child(when(
                    move || inventory.with(|i| i.is_none_or(|i| i.plugins.is_empty())) && inventory.error().is_none(),
                    move || {
                        cell().child(
                            text(move || {
                                if inventory.with(|i| i.is_none()) {
                                    "正在读取插件…"
                                } else {
                                    "暂未安装本地插件"
                                }
                            })
                            .text_size(px(12.5))
                            .text_color(theme::INK_SECONDARY),
                        )
                    },
                ))
                .child(each(
                    move || inventory.with(|i| i.map(|i| i.plugins.clone()).unwrap_or_default()),
                    |plugin| plugin.id.clone(),
                    move |plugin, _| installed::plugin(store, plugin, inventory),
                )),
        )
}
