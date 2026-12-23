//! Replacing the standalone app's code while it runs ([`replace_app`]).
//!
//! The engine is replaced the way a development reload does it
//! ([`crate::AppView::load`]): the running one stops, a new one starts on
//! the same surface. A reload also closes the app's windows and opens new
//! ones; here the native windows stay. Before the engine stops, each normal
//! window leaves the surface with a picture of its content over it
//! ([`keep`]); when the next app opens a window with the same id, it gets
//! that native window ([`adopt`]), and the picture goes with its first
//! frame ([`crate::window`]). Windows the next app does not open again
//! close shortly after its first one shows.

use std::{cell::Cell, rc::Rc, time::Instant};

use nsh_core::desktop::WindowKind;
use nsh_engine::{Bundle, EngineConfig};
use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, NSObjectProtocol},
};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSEvent, NSResponder, NSTextInputClient as _, NSTextInputContext,
    NSView, NSWindow,
};
use objc2_foundation::NSRect;

use crate::{image::AssetBase, surface::Surface};

/// How long a composition or a drag of the user's may hold a replacement
/// back.
const SETTLE_MS: u64 = 3_000;
/// How often [`busy`] is asked meanwhile.
const SETTLE_POLL_MS: u64 = 100;
/// The windows the next app has not opened by then close: this long after
/// one of its windows first shows, for those it opens once it has data...
const UNCLAIMED_MS: u64 = 3_000;
/// ... or after it started, when it opens none.
const ABANDONED_MS: u64 = 15_000;

/// A native window of the app that was replaced.
pub(crate) struct Kept {
    /// The app's id for it.
    name: String,
    pub(crate) window: Retained<NSWindow>,
    /// The picture of its content, over what is under it.
    pub(crate) cover: Option<Retained<Cover>>,
    /// Its frame when last seen windowed, for one in full screen.
    pub(crate) windowed: Option<NSRect>,
    /// The next app's window shows as this one did.
    pub(crate) shown: bool,
    _delegate: Retained<objc2_foundation::NSObject>,
}

/// The windows waiting for the next app, and which replacement they wait
/// for.
#[derive(Default)]
pub(crate) struct Replacing {
    kept: std::cell::RefCell<Vec<Kept>>,
    serial: Cell<u64>,
    /// The engine is being replaced: [`Surface::stop`] leaves the windows.
    under_way: Cell<bool>,
}

/// Replaces the app [`crate::run_app`] runs with `bundle`, its assets in
/// `asset_base`, while the process and its windows stay: the running engine
/// stops (its state is lost, its storage is flushed), and `bundle` starts
/// as at launch. Each normal window of the app keeps its native window, its
/// place, mode and focus, showing a picture of the old content until the
/// next app's first frame, when `bundle` opens a window with the same id;
/// the others close. A window that is hidden stays hidden.
///
/// `on_start` runs on the main thread between the two: the old app's code
/// no longer runs, the new one's has not begun.
///
/// May be called from any thread; it waits (a few seconds at most) for a
/// composition or a drag under way to end. Verify a downloaded package
/// first ([`Bundle::from_package`]): nothing here can fail before the old
/// app is gone. A bundle that does not run is told to [`Bundle::trial`],
/// and replaced by calling this again. With no standalone runner this has
/// no effect.
pub fn replace_app(
    bundle: Bundle,
    asset_base: Option<AssetBase>,
    on_start: impl FnOnce() + Send + 'static,
) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        settle(Instant::now(), move || {
            crate::app::replace_running(bundle, asset_base, on_start);
        });
    });
}

/// Runs `f` once the user is in the middle of nothing, or has been for too
/// long.
fn settle(since: Instant, f: impl FnOnce() + Send + 'static) {
    let waited = since.elapsed().as_millis() as u64;
    match MainThreadMarker::new() {
        Some(mtm) if waited < SETTLE_MS && busy(mtm) => {
            crate::surface::after(SETTLE_POLL_MS, move || settle(since, f));
        }
        _ => f(),
    }
}

/// Whether the user composes text with an input method, or holds a mouse
/// button (a drag, a resize, a menu).
fn busy(mtm: MainThreadMarker) -> bool {
    if NSEvent::pressedMouseButtons() != 0 {
        return true;
    }
    NSTextInputContext::currentInputContext(mtm)
        .is_some_and(|context| context.client().hasMarkedText())
}

/// Replaces what `surface` runs with `config`'s app, keeping its windows.
pub(crate) fn start(surface: &Rc<Surface>, config: EngineConfig, on_start: impl FnOnce()) {
    keep(surface);
    let replacing = &surface.replacing;
    let serial = replacing.serial.get() + 1;
    replacing.serial.set(serial);
    replacing.under_way.set(true);
    surface.stop();
    on_start();
    surface.start(config);
    replacing.under_way.set(false);
    close_later(surface, ABANDONED_MS);
}

/// Takes the app's normal windows out of the surface, each with a picture
/// of its content over it. Those a replacement before this one kept, and
/// its app did not open yet, wait on.
fn keep(surface: &Surface) {
    for w in crate::window::take_normal(surface) {
        let mtm = surface.mtm;
        let cover = w.cover.or_else(|| cover(mtm, &w.window, &w.container));
        w.view.ns().removeFromSuperview();
        if let Some(cover) = &cover {
            w.container.addSubview(cover);
            crate::popup::make_first_responder(&w.window, Some(cover));
        }
        surface.replacing.kept.borrow_mut().push(Kept {
            name: w.name,
            window: w.window,
            cover,
            windowed: w.windowed,
            shown: w.shown,
            _delegate: w.delegate,
        });
    }
}

/// The kept window with the app's id `name`, for a window of `kind` the
/// next app opens.
pub(crate) fn adopt(surface: &Surface, name: &str, kind: WindowKind) -> Option<Kept> {
    if kind != WindowKind::Normal {
        return None;
    }
    let mut kept = surface.replacing.kept.borrow_mut();
    let at = kept.iter().position(|k| k.name == name)?;
    Some(kept.swap_remove(at))
}

/// Whether `window` waits for the next app: the user cannot close it
/// meanwhile, since no app would know.
pub(crate) fn keeps(surface: &Surface, window: &NSWindow) -> bool {
    let kept = surface.replacing.kept.borrow();
    kept.iter().any(|k| &*k.window == window)
}

/// A window of the next app has its first frame: those it did not open
/// again close soon.
pub(crate) fn first_frame(surface: &Surface) {
    if !surface.replacing.kept.borrow().is_empty() {
        close_later(surface, UNCLAIMED_MS);
    }
}

fn close_later(surface: &Surface, ms: u64) {
    if surface.replacing.kept.borrow().is_empty() {
        return;
    }
    let (key, serial) = (surface.key(), surface.replacing.serial.get());
    crate::surface::after(ms, move || {
        if let Some(surface) = Surface::with_key(key)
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
    let kept = std::mem::take(&mut *surface.replacing.kept.borrow_mut());
    for k in kept {
        k.window.setDelegate(None);
        k.window.orderOut(None);
        k.window.setContentView(None);
        k.window.close();
    }
}

/// A picture of `container`, a window's content, drawn in process. Content
/// composited elsewhere (a Metal layer, a web view, a video) is blank in
/// it.
fn cover(mtm: MainThreadMarker, window: &NSWindow, container: &NSView) -> Option<Retained<Cover>> {
    if !window.isVisible() {
        return None;
    }
    if let Some(layer) = container.layer() {
        crate::surface::quiet(|| order_by_z(&layer));
    }
    let bounds = container.bounds();
    let rep = container.bitmapImageRepForCachingDisplayInRect(bounds)?;
    container.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let image = rep.CGImage()?;
    let cover = Cover::new(mtm, bounds);
    let layer = cover.layer()?;
    crate::surface::quiet(|| {
        // SAFETY: a CGImage is a layer's contents; the gravity is an
        // immutable constant of Core Animation.
        unsafe {
            layer.setContents(Some(image.as_ref()));
            layer.setContentsGravity(objc2_quartz_core::kCAGravityTopLeft);
        }
        layer.setContentsScale(window.backingScaleFactor());
    });
    Some(cover)
}

/// Orders the sublayers of `layer` and its sublayers by their `zPosition`
/// (keeping their order where it is equal), as Core Animation composites
/// them: `cacheDisplayInRect:` draws sublayers in their order and ignores
/// `zPosition`, so a decoration added before a layer it is above (a
/// border's stroke before a gradient) would look covered in the shot. The
/// window looks the same either way.
pub(crate) fn order_by_z(layer: &objc2_quartz_core::CALayer) {
    // SAFETY: the main thread reads the layer tree, which nothing else
    // changes meanwhile.
    let Some(sublayers) = (unsafe { layer.sublayers() }) else {
        return;
    };
    let layers: Vec<Retained<objc2_quartz_core::CALayer>> = sublayers.to_vec();
    let sorted = layers
        .windows(2)
        .all(|w| w[0].zPosition() <= w[1].zPosition());
    if !sorted {
        let mut by_z = layers.clone();
        by_z.sort_by(|a, b| a.zPosition().total_cmp(&b.zPosition()));
        for (i, l) in by_z.iter().enumerate() {
            layer.insertSublayer_atIndex(l, i as u32);
        }
    }
    for l in &layers {
        order_by_z(l);
    }
}

define_class!(
    /// The picture over a window between two apps. It takes the keyboard,
    /// so a key pressed meanwhile does not beep, and does nothing with it.
    #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NshReplaceCover"]
    pub(crate) struct Cover;

    unsafe impl NSObjectProtocol for Cover {}

    impl Cover {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> Bool {
            Bool::YES
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, _event: &NSEvent) {}

        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> Bool {
            Bool::NO
        }
    }
);

impl Cover {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Cover> {
        // SAFETY: NSView's designated initializer.
        let this: Retained<Cover> = unsafe { msg_send![Cover::alloc(mtm), initWithFrame: frame] };
        this.setWantsLayer(true);
        this.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        this
    }
}
