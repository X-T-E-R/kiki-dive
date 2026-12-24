//! The backend's [`WindowHost`] over Native Shell. Requests cross from the
//! backend's threads to the UI's, which answers once the window system has.

#[cfg(not(target_os = "windows"))]
#[path = "points.rs"]
mod native;
#[cfg(target_os = "windows")]
#[path = "win32.rs"]
mod native;

use std::{
    sync::mpsc::{SyncSender, sync_channel},
    time::{Duration, Instant},
};

use kiki_desktop_core::{
    CapsulePlacement, PluginOverlaySpec, SettingsTarget, WindowHost,
    capsule::{
        self,
        layout::{CapsuleState, MonitorWorkArea, PhysicalRect},
    },
    commands,
};
use nsh_core::{
    desktop::{
        WindowAttributes, WindowFrameStyle, WindowKind, WindowLevel, WindowPointerEvents,
        WindowPosition, WindowState, Workspaces,
    },
    element::desktop::{Window, WindowRef, current_window, quit, window},
    prelude::*,
};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::mpsc,
    task::block_in_place,
};

use crate::store::Store;

/// How long the backend waits for the window system.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// How long a window has to open, or to take a change. Showing the capsule can
/// take both, and says which of them failed before the backend stops waiting.
const WINDOW_WITHIN: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(8);

type Reply<T> = SyncSender<Result<T, String>>;
type Monitors = (Vec<MonitorWorkArea>, MonitorWorkArea);

enum Request {
    Monitors(Reply<Monitors>),
    ShowCapsule(CapsulePlacement, Reply<()>),
    PlaceCapsule(PhysicalRect, Reply<()>),
    HideCapsule(Reply<()>),
    CapsuleVisible(Reply<bool>),
    CapsuleRect(Reply<Option<PhysicalRect>>),
    CapsuleInScreenshots(Reply<bool>),
    OpenSettings(SettingsTarget, Reply<()>),
    PluginOverlays(Vec<PluginOverlaySpec>, Reply<()>),
    Quit,
}

/// The backend's side: sends a request and waits.
struct Host(mpsc::UnboundedSender<Request>);

impl Host {
    fn ask<T>(&self, request: impl FnOnce(Reply<T>) -> Request) -> Result<T, String> {
        let (reply, answer) = sync_channel(1);
        self.0
            .send(request(reply))
            .map_err(|_| "界面已关闭。".to_owned())?;
        let wait = || {
            answer
                .recv_timeout(ANSWER_WITHIN)
                .unwrap_or_else(|_| Err("窗口系统没有响应。".to_owned()))
        };
        match Handle::try_current() {
            // The other work of this thread goes on elsewhere meanwhile.
            Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
                block_in_place(wait)
            }
            _ => wait(),
        }
    }
}

impl WindowHost for Host {
    fn monitors(&self) -> Result<Monitors, String> {
        self.ask(Request::Monitors)
    }

    fn show_capsule(&self, placement: CapsulePlacement) -> Result<(), String> {
        self.ask(|reply| Request::ShowCapsule(placement, reply))
    }

    fn place_capsule(&self, rect: PhysicalRect) -> Result<(), String> {
        self.ask(|reply| Request::PlaceCapsule(rect, reply))
    }

    fn hide_capsule(&self) -> Result<(), String> {
        self.ask(Request::HideCapsule)
    }

    fn capsule_visible(&self) -> Result<bool, String> {
        self.ask(Request::CapsuleVisible)
    }

    fn capsule_rect(&self) -> Result<Option<PhysicalRect>, String> {
        self.ask(Request::CapsuleRect)
    }

    fn capsule_in_screenshots(&self) -> Result<bool, String> {
        self.ask(Request::CapsuleInScreenshots)
    }

    fn open_settings(&self, target: SettingsTarget) -> Result<(), String> {
        self.ask(|reply| Request::OpenSettings(target, reply))
    }

    fn set_plugin_overlays(&self, overlays: Vec<PluginOverlaySpec>) -> Result<(), String> {
        self.ask(|reply| Request::PluginOverlays(overlays, reply))
    }

    fn quit(&self) {
        let _ = self.0.send(Request::Quit);
    }
}

/// The windows the backend places.
#[derive(Clone, Copy)]
pub struct Windows {
    store: Store,
    /// Where the capsule's window opens. It opens the first time it shows, and
    /// from then on hides and shows.
    first: Signal<Option<CapsulePlacement>>,
    capsule: Stored<Option<Capsule>>,
    /// The capsule window's live screen-point state (bounds, display, scale),
    /// updated on open, mode switch, drag settle, and DPI changes.
    pub capsule_window_state: Signal<Option<WindowState>>,
    mode: Signal<CapsuleState>,
    /// The mounted plugin overlays.
    pub overlays: Signal<Vec<PluginOverlaySpec>>,
}

/// The capsule's window once it is open.
#[derive(Clone)]
struct Capsule {
    window: WindowRef,
    /// Its content's root, by which the platform's window is found.
    root: ElementRef,
    /// Held by the window's content: it goes with it.
    dress: Stored<native::Dress>,
}

/// Connects the backend to the windows of the current owner.
///
/// # Errors
/// The backend has a UI already.
pub fn connect(store: Store) -> Result<Windows, String> {
    let (requests, mut incoming) = mpsc::unbounded_channel();
    store
        .app()
        .connect_windows(std::sync::Arc::new(Host(requests)))?;
    let windows = Windows {
        store,
        first: signal(None),
        capsule: stored(None),
        capsule_window_state: signal(None),
        mode: signal(CapsuleState::Collapsed),
        overlays: signal(Vec::new()),
    };
    spawn(async move {
        while let Some(request) = incoming.recv().await {
            windows.serve(request).await;
        }
    });
    Ok(windows)
}

fn answer<T>(reply: &Reply<T>, result: Result<T, String>) {
    if let Err(err) = &result {
        tracing::warn!("the window system refused a request: {err}");
    }
    // Nobody waits any more: the request took too long.
    let _ = reply.try_send(result);
}

impl Windows {
    async fn serve(self, request: Request) {
        match request {
            Request::Monitors(reply) => answer(&reply, native::monitors()),
            Request::ShowCapsule(placement, reply) => {
                answer(&reply, self.show_capsule(placement).await);
            }
            Request::PlaceCapsule(rect, reply) => answer(&reply, self.place_capsule(rect).await),
            Request::HideCapsule(reply) => answer(&reply, self.hide_capsule().await),
            Request::CapsuleVisible(reply) => {
                let visible = match self.capsule() {
                    Some(capsule) => native::visible(&capsule.window, capsule.root).await,
                    None => Ok(false),
                };
                answer(&reply, visible);
            }
            Request::CapsuleRect(reply) => {
                let rect = match self.capsule() {
                    Some(capsule) => native::rect(&capsule.window, capsule.root).await.map(Some),
                    None => Ok(None),
                };
                answer(&reply, rect);
            }
            Request::CapsuleInScreenshots(reply) => {
                let seen = match self.capsule() {
                    Some(capsule) => native::in_screenshots(capsule.root).await,
                    None => Err("悬浮块窗口尚未打开。".to_owned()),
                };
                answer(&reply, seen);
            }
            Request::OpenSettings(target, reply) => {
                self.store.open(&target);
                answer(&reply, Ok(()));
            }
            Request::PluginOverlays(overlays, reply) => {
                self.overlays.set(overlays);
                answer(&reply, Ok(()));
            }
            Request::Quit => quit(),
        }
    }

    fn capsule(&self) -> Option<Capsule> {
        self.capsule.with(|c| c.clone())
    }

    async fn show_capsule(self, placement: CapsulePlacement) -> Result<(), String> {
        self.mode.set(placement.mode);
        let opened = self.capsule().is_some();
        if !opened {
            self.first.set(Some(placement));
        }
        let capsule = self.opened_capsule().await?;
        // Even in screenshots it is of use. The settings say when it is there.
        match native::dress(capsule.root).await {
            Ok(dress) => {
                capsule.dress.replace(dress);
            }
            Err(err) => tracing::warn!("the assistant may show in screenshots: {err}"),
        }
        native::place(&capsule.window, capsule.root, placement.rect).await?;
        if opened {
            capsule.window.show();
        }
        until(|| native::visible(&capsule.window, capsule.root))
            .await
            .map_err(|()| "悬浮块没有显示出来。".to_owned())?;
        if placement.focus {
            capsule.window.focus();
        }
        Ok(())
    }

    async fn place_capsule(self, rect: PhysicalRect) -> Result<(), String> {
        let capsule = self.capsule().ok_or("悬浮块窗口尚未打开。")?;
        native::place(&capsule.window, capsule.root, rect).await
    }

    async fn hide_capsule(self) -> Result<(), String> {
        let Some(capsule) = self.capsule() else {
            return Ok(());
        };
        capsule.window.hide();
        // Whether it did is the caller's to read.
        let _ = until(async || {
            native::visible(&capsule.window, capsule.root)
                .await
                .map(|visible| !visible)
        })
        .await;
        Ok(())
    }

    /// The capsule once its window shows.
    async fn opened_capsule(self) -> Result<Capsule, String> {
        let until = Instant::now() + WINDOW_WITHIN;
        loop {
            if let Some(capsule) = self.capsule()
                && untracked(|| capsule.window.state().is_some())
            {
                return Ok(capsule);
            }
            if Instant::now() >= until {
                return Err("悬浮块窗口未能打开。".to_owned());
            }
            timer(LOOK_AGAIN).await;
        }
    }
}

/// Waits until `check` says yes.
async fn until<F: Future<Output = Result<bool, String>>>(check: impl Fn() -> F) -> Result<(), ()> {
    let until = Instant::now() + WINDOW_WITHIN;
    loop {
        if check().await == Ok(true) {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(());
        }
        timer(LOOK_AGAIN).await;
    }
}

/// Whether tests want to look at the floating windows, which are then left in
/// screenshots.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn capturable() -> bool {
    std::env::var("RUSTCUA_UI_CAPTURABLE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// A window that floats over everything, see-through where nothing is drawn.
fn floating(kind: WindowKind) -> WindowAttributes {
    let mut attributes = WindowAttributes::default();
    attributes.frame = Some(WindowFrameStyle::None);
    attributes.transparent = Some(true);
    attributes.shadow = Some(false);
    attributes.resizable = Some(false);
    attributes.close_on_escape = Some(false);
    attributes.closable = Some(false);
    attributes.close_on_press = Some(false);
    attributes.level = Some(WindowLevel::Floating);
    attributes.workspaces = Some(Workspaces::All);
    attributes.pointer_events = Some(if kind == WindowKind::Overlay {
        WindowPointerEvents::None
    } else {
        WindowPointerEvents::BoxNone
    });
    attributes
}

/// The capsule's window around `content`.
pub fn capsule_window<E: IntoElement>(
    windows: Windows,
    content: impl Fn() -> E + Copy + 'static,
) -> impl IntoElement {
    when(
        move || windows.first.with(Option::is_some),
        move || -> Window {
            let placement = windows
                .first
                .get_untracked()
                .expect("a placement opens the capsule");
            let frame = native::frame(placement.rect, placement.scale_factor);
            let mode = windows.mode;
            window()
                .id("capsule")
                .kind(WindowKind::Panel)
                .title("Kiki Dive 悬浮助手")
                .default_size(frame.size)
                .default_position(WindowPosition::At(frame.origin))
                .attributes(move || {
                    let mut attributes = floating(WindowKind::Panel);
                    // Only the card takes the keyboard: a press on the small
                    // forms leaves the user's window in front.
                    attributes.focusable = Some(mode.get() == CapsuleState::Expanded);
                    attributes
                })
                // Alt+F4 puts the assistant away, as its own button does.
                .on_close_press(move |_| {
                    windows.store.run(|app| async move {
                        commands::set_capsule_visible(&app, false, None, None).await
                    });
                })
                .content(move || {
                    let root = element_ref();
                    let dress = stored(native::Dress::default());
                    let window = current_window();
                    windows.capsule.replace(Some(Capsule {
                        window: window.clone(),
                        root,
                        dress,
                    }));
                    let state_window = window.clone();
                    effect(move || {
                        windows.capsule_window_state.set(state_window.state());
                    });
                    cleanup(move || {
                        windows.capsule.replace(None);
                        windows.capsule_window_state.set(None);
                    });
                    follow_moves(windows.store, window, root);
                    view()
                        .element_ref(&root)
                        .flex_1()
                        .pointer_events(PointerEvents::BoxNone)
                        .child(content())
                })
        },
    )
}

/// Tells the backend where the user dragged the capsule.
fn follow_moves(store: Store, window: WindowRef, root: ElementRef) {
    let moved = window.clone();
    window.on_bounds_change(move |_| {
        let app = store.app();
        let window = moved.clone();
        spawn(async move {
            if let Ok(rect) = native::rect(&window, root).await {
                capsule::on_moved(&app, rect.x, rect.y);
            }
        });
    });
}

/// A click-through window over `frame`, for a plugin's overlay.
pub fn overlay_window<E: IntoElement>(
    store: Store,
    id: &str,
    frame: Bounds<Points>,
    content: impl Fn() -> E + 'static,
) -> Window {
    let plugin = id.to_owned();
    window()
        .id(format!("overlay:{id}"))
        .kind(WindowKind::Overlay)
        .title("Kiki Dive 提示")
        .default_size(size(frame.size.width, frame.size.height))
        .default_position(WindowPosition::At(point(frame.origin.x, frame.origin.y)))
        .attributes(floating(WindowKind::Overlay))
        .content(move || {
            let root = element_ref();
            let dress = stored(native::Dress::default());
            let seen = store.overlays_in_screenshots;
            let closed = plugin.clone();
            cleanup(move || {
                if seen.with_untracked(|seen| seen.contains(&closed)) {
                    seen.update(|seen| {
                        seen.remove(&closed);
                    });
                }
            });
            let plugin = plugin.clone();
            spawn(async move {
                let dressed = native::dress(root).await.map(|held| dress.replace(held));
                match dressed.and(native::in_screenshots(root).await) {
                    Ok(true) => seen.update(|seen| {
                        seen.insert(plugin);
                    }),
                    Ok(false) => {}
                    Err(err) => tracing::warn!("a plugin overlay may show in screenshots: {err}"),
                }
            });
            view().element_ref(&root).flex_1().child(content())
        })
}
