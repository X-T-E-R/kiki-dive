//! Kiki Dive's desktop UI on Native Shell.
//!
//! [`App`] is the root: it makes the [`store`], connects the backend's window
//! requests and declares the windows. The backend is `kiki-desktop-core`; the
//! UI holds only what a window needs to show.

pub mod capsule;
mod engines;
pub mod nav;
pub mod overlays;
pub mod settings;
pub mod store;
pub mod theme;
mod tray;
pub mod ui;
pub mod windows;

use kiki_dive_runtime::config::UiTheme;
use kiki_desktop_core::{DesktopApp, SettingsTarget, commands};
use nsh_core::{
    access::{Capabilities, WindowsGrant},
    desktop::QuitMode,
    element::{
        JsHost, JsIn, JsOwned, PropError, TsTypes,
        desktop::{on_app_quit, on_quit_request, on_reopen, set_quit_mode},
    },
    prelude::*,
};

use crate::store::Store;

/// The backend as the root's prop. Only Rust passes it.
#[derive(Clone, Default, PartialEq)]
pub struct Backend(Option<DesktopApp>);

impl Backend {
    /// # Panics
    /// The root was made without one.
    #[must_use]
    pub fn app(&self) -> DesktopApp {
        self.0.clone().expect("the app has a backend")
    }
}

impl From<DesktopApp> for Backend {
    fn from(app: DesktopApp) -> Self {
        Self(Some(app))
    }
}

impl JsValue for Backend {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".to_owned()
    }

    fn from_js(value: JsIn<'_>) -> Result<Self, PropError> {
        Err(value.expected("nothing: the backend is Rust's"))
    }

    fn to_js<'a>(&self, host: &'a dyn JsHost) -> Result<JsOwned<'a>, PropError> {
        None::<bool>.to_js(host)
    }
}

#[derive(Clone, PartialEq, Props)]
pub struct AppProps {
    pub backend: Backend,
}

/// What the app asks of the UI toolkit. Anything else it refuses: a window that
/// lets presses through opens only with `overlay`.
#[must_use]
pub fn capabilities() -> Capabilities {
    let mut granted = Capabilities::default();
    granted.application = true;
    granted.clipboard = true;
    granted.picker = true;
    let mut windows = WindowsGrant::default();
    windows.overlay = true;
    granted.windows = Some(windows);
    granted
}

/// The app: every window, the tray icon, and the backend behind them.
#[component]
pub fn App(props: AppProps) -> impl IntoElement {
    set_quit_mode(QuitMode::Explicit);
    let store = Store::new(props.backend.app());
    provide_context(store);
    // Before the capsule's window: it may start hidden, and has to come up for these.
    provide_context(capsule::Asking::follow(store));

    let theme = store.setting(|c| appearance(c.ui.theme));
    effect(move || set_color_scheme(theme.get()));
    tray::show(store);

    on_reopen(move || store.open(&SettingsTarget::default()));
    on_quit_request(move || {
        store.run(|app| async move {
            commands::quit_application(&app).await;
            Ok(())
        });
    });
    // The system ends the app without asking.
    on_app_quit(move || {
        let stopped = store.call(|app| async move {
            app.shutdown_embedded_daemon_async().await;
            Ok(())
        });
        async move {
            let _ = stopped.await;
        }
    });

    let windows = windows::connect(store).expect("one UI per backend");
    store.open(&SettingsTarget::default());
    store.run(|app| async move {
        kiki_desktop_core::start(&app).await;
        Ok(())
    });

    view()
        .child(settings::settings_window(store))
        .child(windows::capsule_window(windows, capsule::capsule))
        .child(overlays::plugin_overlays(store, windows))
        .child(overlays::user_message_bubble(store, windows))
}

/// The appearance a saved theme asks for.
#[must_use]
pub fn appearance(theme: UiTheme) -> Appearance {
    match theme {
        UiTheme::System => Appearance::System,
        UiTheme::Light => Appearance::Light,
        UiTheme::Dark => Appearance::Dark,
    }
}
