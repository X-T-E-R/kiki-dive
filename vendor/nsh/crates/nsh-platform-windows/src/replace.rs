//! Replacing the standalone app's code while it runs ([`replace_app`]).
//!
//! The engine is replaced the way a development reload does it
//! ([`crate::AppView::load`]): the running one stops, a new one starts on
//! the same surface. A reload also closes the app's windows and opens new
//! ones; here the native windows stay. Before the engine stops, each normal
//! window leaves the surface with its swap chain, which goes on showing its
//! last frame ([`crate::app_window::keep`]); when the next app opens a
//! window with the same id, it gets that native window ([`adopt`]) and
//! draws its first frame into that swap chain. Windows the next app does
//! not open again close shortly after its first one shows.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Mutex,
    time::{Duration, Instant},
};

use nsh_core::desktop::WindowKind;
use nsh_engine::{Bundle, EngineConfig};

use crate::{app_window::Kept, image::AssetBase, surface::Surface, window::UiThread};

/// How long a composition or a press of the user's may hold a replacement
/// back.
const SETTLE: Duration = Duration::from_secs(3);
/// How often it is asked meanwhile.
const SETTLE_POLL: Duration = Duration::from_millis(100);
/// The windows the next app has not opened by then close: this long after
/// one of its windows first shows, for those it opens once it has data...
const UNCLAIMED: Duration = Duration::from_secs(3);
/// ... or after it started, when it opens none.
const ABANDONED: Duration = Duration::from_secs(15);
/// How long a bundle on trial that did not load may be replaced before the
/// app gives up.
const REPLACED_WITHIN: Duration = Duration::from_secs(2);

/// The thread the standalone app runs on, once it is open.
static UI: Mutex<Option<UiThread>> = Mutex::new(None);

/// The windows waiting for the next app, and which replacement they wait
/// for.
#[derive(Default)]
pub(crate) struct Replacing {
    kept: RefCell<Vec<Kept>>,
    serial: Cell<u64>,
    /// The engine is being replaced: [`Surface::stop`] leaves the windows.
    under_way: Cell<bool>,
    /// The bundle that runs is on trial ([`Bundle::trial`]).
    trial: Cell<bool>,
}

impl Replacing {
    pub(crate) fn set_trial(&self, trial: bool) {
        self.trial.set(trial);
    }
}

/// The standalone app is open on `ui`.
pub(crate) fn opened(ui: UiThread) {
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = Some(ui);
}

/// Replaces the app [`crate::run_app`] runs with `bundle`, its assets in
/// `asset_base`, while the process and its windows stay: the running engine
/// stops (its state is lost, its storage is flushed), and `bundle` starts
/// as at launch. Each normal window of the app keeps its native window, its
/// place, mode and focus, and shows the old content until the next app's
/// first frame, when `bundle` opens a window with the same id; the others
/// close. A window that is hidden stays hidden.
///
/// `on_start` runs on the UI thread between the two: the old app's code no
/// longer runs, the new one's has not begun.
///
/// May be called from any thread; it waits (a few seconds at most) for a
/// composition or a press under way to end. Verify a downloaded package
/// first ([`Bundle::from_package`]): nothing here can fail before the old
/// app is gone. A bundle that does not run is told to [`Bundle::trial`],
/// and replaced by calling this again (within two seconds when it did not
/// load at all: the app then says so and quits, as at launch). With no
/// standalone runner this has no effect.
pub fn replace_app(
    bundle: Bundle,
    asset_base: Option<AssetBase>,
    on_start: impl FnOnce() + Send + 'static,
) {
    let Some(ui) = *UI.lock().unwrap_or_else(|e| e.into_inner()) else {
        return log::warn!("no standalone app runs: nothing to replace");
    };
    ui.invoke(move || {
        settle(Instant::now(), move || {
            crate::app::replace_running(bundle, asset_base, on_start);
        });
    });
}

/// Runs `f` once the user is in the middle of nothing, or has been for too
/// long, and the surface is not applying a batch (a nested message loop).
fn settle(since: Instant, f: impl FnOnce() + 'static) {
    let surface = crate::app::standalone_surface();
    let applying = surface.as_ref().is_some_and(|s| !s.can_stop());
    let busy = surface.is_some_and(|s| crate::input::pressed(&s) || crate::app_window::busy(&s));
    if applying || (busy && since.elapsed() < SETTLE) {
        crate::image::after(SETTLE_POLL, move || settle(since, f));
    } else {
        f();
    }
}

/// Replaces what `surface` runs with `config`'s app, keeping its windows.
pub(crate) fn start(surface: &Rc<Surface>, config: EngineConfig, on_start: impl FnOnce()) {
    let replacing = &surface.replacing;
    // Those a replacement before this one kept, and its app did not open
    // yet, wait on.
    let kept = crate::app_window::keep(surface);
    replacing.kept.borrow_mut().extend(kept);
    replacing.serial.set(replacing.serial.get() + 1);
    replacing.under_way.set(true);
    surface.stop();
    on_start();
    surface.start(config);
    replacing.under_way.set(false);
    close_later(surface, ABANDONED);
}

/// The app that runs did not load: runs `quit`, unless it is on trial and
/// whoever runs the trial replaces it.
pub(crate) fn unless_replaced(surface: &Rc<Surface>, quit: impl FnOnce() + 'static) {
    if !surface.replacing.trial.get() {
        return quit();
    }
    let serial = surface.replacing.serial.get();
    let weak = Rc::downgrade(surface);
    crate::image::after(REPLACED_WITHIN, move || {
        if weak
            .upgrade()
            .is_some_and(|surface| surface.replacing.serial.get() == serial)
        {
            quit();
        }
    });
}

/// The kept window with the app's id `name`, for a window of `kind` the
/// next app opens; `composed` when a composition of its own shows it, which
/// a native window is made for or not.
pub(crate) fn adopt(
    surface: &Surface,
    name: &str,
    kind: WindowKind,
    composed: bool,
) -> Option<Kept> {
    if kind != WindowKind::Normal {
        return None;
    }
    let mut kept = surface.replacing.kept.borrow_mut();
    let at = kept
        .iter()
        .position(|k| k.name == name && k.composition.is_some() == composed)?;
    Some(kept.swap_remove(at))
}

/// A window of the next app has its first frame: those it did not open
/// again close soon.
pub(crate) fn first_frame(surface: &Rc<Surface>) {
    close_later(surface, UNCLAIMED);
}

fn close_later(surface: &Rc<Surface>, wait: Duration) {
    if surface.replacing.kept.borrow().is_empty() {
        return;
    }
    let serial = surface.replacing.serial.get();
    let weak = Rc::downgrade(surface);
    crate::image::after(wait, move || {
        if let Some(surface) = weak.upgrade()
            && surface.replacing.serial.get() == serial
        {
            close_kept(&surface);
        }
    });
}

/// The surface stops: the windows still waiting for an app close, unless
/// it stops to start the next one.
pub(crate) fn stopped(surface: &Surface) {
    if !surface.replacing.under_way.get() {
        close_kept(surface);
    }
}

fn close_kept(surface: &Surface) {
    let kept = surface.replacing.kept.take();
    for k in kept {
        crate::app_window::close_kept(k);
    }
}
