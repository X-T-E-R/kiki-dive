//! The UI pack the built-in hints are drawn in.

use kiki_desktop_core::plugins::UiPack;
use nsh_core::prelude::*;

use super::Inventory;
use crate::{
    store::Store,
    ui::{Choice, Tone, cell, notice, select, setting_row, settings_group},
};

const ID: &str = "plugins-ui-pack";

pub fn group(store: Store, inventory: Inventory) -> impl IntoElement {
    let chosen = store.setting(|c| SharedString::from(c.ui.plugins.active_ui_pack.clone().unwrap_or_default()));
    let packs = computed(move || inventory.with(|i| i.map(|i| i.ui_packs.clone())));
    let offered = computed(move || packs.with(|p| p.as_ref().is_some_and(|p| !p.is_empty())));
    let missing = computed(move || {
        let chosen = chosen.get();
        !chosen.is_empty() && packs.with(|p| p.as_ref().is_some_and(|p| p.iter().all(|p| p.id != chosen.as_str())))
    });
    let choose = move |id: &str| {
        let id = (!id.is_empty()).then(|| id.to_owned());
        store.set(ID, move |c| c.ui.plugins.active_ui_pack.clone_from(&id));
    };
    when(
        move || offered.get() || missing.get(),
        move || {
            settings_group()
                .child(when(offered, move || {
                    setting_row().id(ID).title("外观包").child(
                        select()
                            .label("外观包")
                            .options(move || {
                                let mut choices = vec![Choice::new("", "默认外观")];
                                packs.with(|packs| {
                                    let packs = packs.iter().flatten();
                                    choices
                                        .extend(packs.map(|UiPack { id, name }| Choice::new(id.clone(), name.clone())));
                                });
                                choices
                            })
                            .value(chosen)
                            .placeholder(chosen)
                            .on_change(move |id: &SharedString| choose(id)),
                    )
                }))
                .child(when(missing, move || {
                    cell().child(
                        notice()
                            .tone(Tone::Warn)
                            .title("已选的外观包不可用，正在用默认外观")
                            .action(SharedString::from("改用默认外观"))
                            .on_action(move || choose("")),
                    )
                }))
        },
    )
}
