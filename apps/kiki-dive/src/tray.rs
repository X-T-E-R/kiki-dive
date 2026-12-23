//! The tray icon: seven items, and a color for what the assistant is doing.

use std::time::Duration;

use kiki_desktop_core::{
    commands,
    tray::{TrayDerivedState, derive_tray, render_tray_icon, run_tray_action, system_uses_light_taskbar},
};
use nsh_core::{
    element::{
        ImageSrc,
        desktop::{MenuItem, set_tray, tray},
    },
    prelude::*,
};

use crate::store::Store;

/// How often the taskbar's theme is looked at: nothing reports its changes.
const THEME_POLL: Duration = Duration::from_secs(5);

/// Shows the tray icon, following the state, while the current owner lives.
pub fn show(store: Store) {
    let light = signal(system_uses_light_taskbar());
    set_interval(THEME_POLL, move || light.set(system_uses_light_taskbar()));
    let shown = computed(move || {
        store.assistant.with(|assistant| {
            derive_tray(
                assistant,
                store.lifecycle.with(|l| l.state),
                store.capsule.with(|c| c.visible),
                light.get(),
            )
        })
    });
    effect(move || shown.with(|state| place(store, state)));
}

fn place(store: Store, state: &TrayDerivedState) {
    let menu = state.menu.iter().map(|item| {
        let id = item.id;
        MenuItem::new(item.label).disabled(!item.enabled).on_select(move || {
            store.run(move |app| async move {
                run_tray_action(&app, id).await;
                Ok(())
            });
        })
    });
    let mut icon = tray()
        .tooltip(state.tooltip.clone())
        .menu(menu.collect::<Vec<_>>())
        .on_click(move |_| {
            store.run(|app| async move { commands::summon_capsule(&app).await });
        });
    match render_tray_icon(state.visual, state.light_taskbar) {
        Ok(image) => icon = icon.icon(ImageSrc::rgba(image.width, image.height, image.rgba)),
        Err(err) => tracing::warn!("{err}"),
    }
    set_tray(icon);
}
