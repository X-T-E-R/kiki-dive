//! Observe real X11 overlay surfaces through the SDK's public passive capture path.
use super::*;
use crate::desktop::{CaptureRequest, DesktopBackend, X11Desktop};
use x11rb::protocol::{
    composite::Redirect,
    xproto::{self, MapState},
};

pub(super) struct HudWindows {
    pub canvas: Window,
    pub pill: Window,
    pub panel: Option<Window>,
    pub composited: bool,
    pub hook: HideHook,
}

impl HudWindows {
    fn surfaces(&self) -> impl Iterator<Item = Window> {
        [self.canvas, self.pill].into_iter().chain(self.panel)
    }
}

pub(super) static LAST_HUD: std::sync::Mutex<Option<HudWindows>> = std::sync::Mutex::new(None);

async fn capture(desktop: &X11Desktop, roi: Rect) -> XResult<Arc<image::RgbaImage>> {
    Ok(desktop
        .observe_passive_roi(CaptureRequest::default(), roi)
        .await?
        .observation
        .frame)
}

const CHILD: &str = "KIKI_DIVE_XVFB_COMPOSITE_CHILD";

// Never claim a compositor selection or redirect windows on the user's display.
fn run_xvfb(test: &str, mode: &str, options: &str) -> XResult<()> {
    let (_display_lock, mut xvfb) = crate::xvfb::command("152")?;
    let status = xvfb
        .args(["-s", &format!("-screen 0 640x240x24 {options}")])
        .arg(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("overlay::x11::capture_tests::{test}"),
            "--nocapture",
        ])
        .env(CHILD, mode)
        .status();
    if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        eprintln!("Skipping X11 capture test because xvfb-run is unavailable.");
        return Ok(());
    }
    assert!(status?.success(), "X11 capture with {mode}");
    Ok(())
}

#[tokio::test]
async fn isolated_xvfb_composite_capture() -> XResult<()> {
    if let Ok(mode) = std::env::var(CHILD) {
        return composited_session(mode == "shm").await;
    }
    let test = "isolated_xvfb_composite_capture";
    run_xvfb(test, "shm", "+extension MIT-SHM")?;
    run_xvfb(test, "get-image", "-extension MIT-SHM")
}

const BOUNDS: Rect = Rect {
    x: 0,
    y: 0,
    width: 640,
    height: 240,
};
const BLUE: [u8; 4] = [0, 0, 255, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

#[tokio::test]
async fn isolated_xvfb_plain_capture() -> XResult<()> {
    if std::env::var_os(CHILD).is_none() {
        return run_xvfb("isolated_xvfb_plain_capture", "plain", "");
    }
    let (c, _) = x11rb::connect(None)?;
    let desktop = X11Desktop::new()?;
    let clean = capture(&desktop, BOUNDS).await?;
    let lower = X11Overlay::new()?;
    let first = watch_hud(&c, &desktop, &lower).await?;
    verify_failed_hide(&c, &desktop, &first).await?;
    let upper = X11Overlay::new()?;
    let huds = [first, watch_hud(&c, &desktop, &upper).await?];
    let before = hud_stack(&c, c.setup().roots[0].root, &huds)?;
    assert_eq!(before.last().copied(), huds[1].panel);

    lower.hide_for_capture().await?;
    for (hud, state) in huds.iter().zip([MapState::UNMAPPED, MapState::VIEWABLE]) {
        for window in hud.surfaces() {
            assert_eq!(c.get_window_attributes(window)?.reply()?.map_state, state);
        }
    }
    let observation = desktop.observe(CaptureRequest::default()).await?;
    lower.restore_after_capture().await?;
    assert_eq!(observation.frame, clean);
    check_windows(&c, &huds, true)?;
    let after = hud_stack(&c, c.setup().roots[0].root, &huds)?;
    assert_eq!(after.last().copied(), huds[1].panel);
    assert_eq!(after, before);

    // A new HUD first shown during the hide belongs above both existing HUDs.
    lower.hide_for_capture().await?;
    let newest = X11Overlay::new()?;
    let third = watch_hud(&c, &desktop, &newest).await?;
    lower.restore_after_capture().await?;
    let mut expected = before;
    expected.extend([third.canvas, third.pill, third.panel.unwrap()]);
    let [first, second] = huds;
    assert_eq!(
        hud_stack(&c, c.setup().roots[0].root, &[first, second, third])?,
        expected
    );
    Ok(())
}

async fn verify_failed_hide(c: &RustConnection, desktop: &X11Desktop, first: &HudWindows) -> XResult<()> {
    let (other, screen) = x11rb::connect(None)?;
    let root = c.setup().roots[0].root;
    let canvas = shaped_popup(&other, root)?;
    let pill = shaped_popup(&other, root)?;
    let panel = shaped_popup(&other, root)?;
    // The second owner fails while disarming input, before it can join
    // the shared unmap stack. Recovery restores input and raises its HUD.
    let transition = move |hide| -> XResult<()> {
        if hide {
            for window in [panel, x11rb::NONE] {
                other
                    .shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[])?
                    .check()?;
            }
        } else {
            other
                .shape_mask(SO::SET, SK::INPUT, panel, 0, 0, x11rb::NONE)?
                .check()?;
            other
                .configure_window(panel, &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE))?
                .check()?;
        }
        Ok(())
    };
    let hook = Arc::new(move |hide| transition(hide).map_err(|e| e.to_string()));
    let second = HudRegistration::new(screen, root, canvas, pill, Some(panel), false, hook);
    second.visible(true);
    c.configure_window(
        first.pill,
        &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    )?
    .check()?;
    let before = c.query_tree(root)?.reply()?.children;
    assert!(capture(desktop, BOUNDS).await.is_err());
    // Preserve snapshot stack order when an existing owner failed before before_unmap.
    // Complete a fresh hide/restore cycle via the actual overlay worker.
    (first.hook)(true)?;
    second.after_remap(c)?;
    (first.hook)(false)?;
    check_windows(c, std::slice::from_ref(first), true)?;
    assert!(!c.shape_get_rectangles(panel, SK::INPUT)?.reply()?.rectangles.is_empty());
    assert_eq!(c.query_tree(root)?.reply()?.children, before);
    Ok(())
}

async fn composited_session(shm: bool) -> XResult<()> {
    let (c, screen) = x11rb::connect(None)?;
    let root = c.setup().roots[screen].root;
    let (app, cm) = redirected_app(&c, root)?;
    let desktop = X11Desktop::new()?;
    assert_eq!(desktop.uses_shm(), shm);
    let overlay = X11Overlay::new()?;
    let first = watch_hud(&c, &desktop, &overlay).await?;
    overlay.hide_for_capture().await?;
    // A new worker registers its hidden surfaces before its first scene.
    // The previous HUD remains mapped throughout this handover.
    let next = X11Overlay::new()?;
    verify_direct(&c, &desktop, app).await?;
    check_windows(&c, std::slice::from_ref(&first), false)?;
    let huds = [first, watch_hud(&c, &desktop, &next).await?];
    assert!(capture(&desktop, BOUNDS).await?.pixels().all(|p| p.0 == RED));
    verify_mixed(&c, &desktop).await?;
    check_windows(&c, &huds, false)?;
    verify_fallback(&c, &desktop, &huds, app, cm).await?;
    overlay.restore_after_capture().await?;
    Ok(())
}

fn redirected_app(c: &RustConnection, root: Window) -> XResult<(Window, xproto::Atom)> {
    let cm = c.intern_atom(false, b"_NET_WM_CM_S0")?.reply()?.atom;
    c.composite_query_version(0, 4)?.reply()?;
    c.composite_redirect_subwindows(root, Redirect::AUTOMATIC)?.check()?;
    let app = c.generate_id()?;
    c.create_window(
        0,
        app,
        root,
        0,
        0,
        640,
        240,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x0000ff),
    )?
    .check()?;
    c.map_window(app)?.check()?;
    c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?.check()?;
    Ok((app, cm))
}

async fn watch_hud(c: &RustConnection, desktop: &X11Desktop, overlay: &X11Overlay) -> XResult<HudWindows> {
    let hud = LAST_HUD.lock().unwrap().take().expect("overlay registered");
    assert_eq!(
        c.get_window_attributes(hud.canvas)?.reply()?.map_state,
        MapState::UNMAPPED
    );
    let scene = Scene {
        revision: 1,
        bounds: BOUNDS,
        shapes: vec![OverlayShape::Box {
            bounds: Rect {
                x: 40,
                y: 50,
                width: 120,
                height: 85,
            },
        }],
        pill: PillState::Ready,
    };
    let panel = hud.panel.expect("the Quick Panel must be registered before mapping");
    for window in [hud.canvas, hud.pill, panel] {
        c.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
    }
    overlay.present_hud(scene.clone(), Default::default()).await?;
    assert_eq!(c.get_window_attributes(panel)?.reply()?.map_state, MapState::UNMAPPED);
    let closed = if hud.composited {
        Some(capture(desktop, BOUNDS).await?)
    } else {
        None
    };
    overlay.toggle_quick_panel();
    overlay.present_hud(scene, Default::default()).await?;
    assert_eq!(c.get_window_attributes(panel)?.reply()?.map_state, MapState::VIEWABLE);
    if let Some(closed) = closed {
        assert!(
            capture(desktop, BOUNDS).await? == closed,
            "Quick Panel leaked into capture"
        );
    }
    Ok(hud)
}

fn hud_stack(c: &RustConnection, root: Window, huds: &[HudWindows]) -> XResult<Vec<Window>> {
    Ok(c.query_tree(root)?
        .reply()?
        .children
        .into_iter()
        .filter(|w| huds.iter().any(|h| h.surfaces().any(|id| id == *w)))
        .collect())
}

fn check_windows(c: &RustConnection, huds: &[HudWindows], hidden: bool) -> XResult<()> {
    let mut expected = Vec::new();
    for window in huds.iter().flat_map(HudWindows::surfaces) {
        assert_eq!(c.get_window_attributes(window)?.reply()?.map_state, MapState::VIEWABLE);
        if hidden {
            expected.push(window);
        }
    }
    let mut seen = Vec::new();
    while let Some(event) = c.poll_for_event()? {
        if let Event::UnmapNotify(e) = event {
            seen.push(e.window);
        }
    }
    expected.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, expected, "HUD unmaps");
    Ok(())
}

async fn verify_direct(c: &RustConnection, desktop: &X11Desktop, app: Window) -> XResult<()> {
    // The HUD is mapped and visibly changes the unfiltered root.
    let raw = x11rb::image::Image::get(c, c.setup().roots[0].root, 0, 0, 640, 240)?.0;
    assert!((18..74).any(|y| (80..560).any(|x| raw.get_pixel(x, y) & 0xffffff != 0xff)));
    let image = capture(desktop, BOUNDS).await?;
    assert!(image.pixels().all(|p| p.0 == BLUE));
    c.change_window_attributes(app, &ChangeWindowAttributesAux::new().background_pixel(0xff0000))?
        .check()?;
    c.clear_area(false, app, 0, 0, 0, 0)?.check()?;
    assert!(capture(desktop, BOUNDS).await?.pixels().all(|p| p.0 == RED));
    Ok(())
}

fn shaped_popup(c: &RustConnection, root: Window) -> XResult<Window> {
    let popup = c.generate_id()?;
    c.create_window(
        0,
        popup,
        root,
        40,
        20,
        100,
        80,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x00ff00).override_redirect(1),
    )?
    .check()?;
    c.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        popup,
        0,
        0,
        &[Rectangle {
            x: 7,
            y: 8,
            width: 31,
            height: 12,
        }],
    )?
    .check()?;
    c.map_window(popup)?.check()?;
    Ok(popup)
}

fn translucent_window(c: &RustConnection, s: &xproto::Screen) -> XResult<Window> {
    let root = s.root;
    let alpha = c.generate_id()?;
    let visual = s.allowed_depths.iter().find(|d| d.depth == 32).unwrap().visuals[0].visual_id;
    let map = c.generate_id()?;
    c.create_colormap(ColormapAlloc::NONE, map, root, visual)?.check()?;
    c.create_window(
        32,
        alpha,
        root,
        120,
        20,
        60,
        30,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new()
            .background_pixel(0x80000080)
            .border_pixel(0)
            .colormap(map),
    )?
    .check()?;
    c.map_window(alpha)?.check()?;
    Ok(alpha)
}

async fn verify_mixed(c: &RustConnection, desktop: &X11Desktop) -> XResult<()> {
    // A shaped popup and an alpha source force clipped server-side composition.
    let popup = shaped_popup(c, c.setup().roots[0].root)?;
    let alpha = translucent_window(c, &c.setup().roots[0])?;
    let crop = Rect {
        x: 50,
        y: 25,
        width: 128,
        height: 50,
    };
    for _ in 0..2 {
        for (x, y, p) in capture(desktop, crop).await?.enumerate_pixels() {
            let expected = if x < 28 && (3..15).contains(&y) {
                GREEN
            } else if x >= 70 && y < 25 {
                [127, 0, 128, 255]
            } else {
                RED
            };
            assert_eq!(p.0, expected, "at {x},{y}");
        }
    }
    c.destroy_window(alpha)?.check()?;
    c.destroy_window(popup)?.check()?;
    Ok(())
}

fn green_tile(c: &RustConnection, s: &xproto::Screen) -> XResult<xproto::Pixmap> {
    let root = s.root;
    let tile = c.generate_id()?;
    c.create_pixmap(s.root_depth, tile, root, 640, 240)?.check()?;
    let gc = c.generate_id()?;
    c.create_gc(gc, tile, &CreateGCAux::new().foreground(0x00ff00))?
        .check()?;
    c.poly_fill_rectangle(
        tile,
        gc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: 640,
            height: 240,
        }],
    )?
    .check()?;
    Ok(tile)
}

async fn verify_fallback(
    c: &RustConnection,
    desktop: &X11Desktop,
    huds: &[HudWindows],
    app: Window,
    cm: xproto::Atom,
) -> XResult<()> {
    let root = c.setup().roots[0].root;
    // Resizing leaves an unproven gap. The real worker must hide, capture
    // a clean root, and remap every HUD window for this single frame.
    c.change_window_attributes(root, &ChangeWindowAttributesAux::new().background_pixel(0x0000ff))?
        .check()?;
    c.configure_window(app, &ConfigureWindowAux::new().width(300))?
        .check()?;
    for hud in huds {
        (hud.hook)(true)?;
    }
    let clean_root = capture(desktop, BOUNDS).await?;
    for hud in huds {
        (hud.hook)(false)?;
    }
    for (x, y, p) in clean_root.enumerate_pixels() {
        assert_eq!(p.0, if x < 300 { RED } else { BLUE }, "at {x},{y}");
    }
    check_windows(c, huds, true)?;
    let split = async || -> XResult<()> {
        let before = hud_stack(c, root, huds)?;
        assert_eq!(before.len(), 3 * huds.len());
        assert_eq!(capture(desktop, BOUNDS).await?, clean_root);
        let after = hud_stack(c, root, huds)?;
        assert_eq!(before.last(), after.last(), "fallback changed topmost HUD window");
        assert_eq!(before, after);
        check_windows(c, huds, true)
    };
    split().await?;
    // The earlier worker can have the topmost Pill, with interleaved
    // Canvases. Restoration must follow server order, not creation order.
    c.configure_window(
        huds[0].pill,
        &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    )?
    .check()?;
    split().await?;

    // An advertised pixmap can be unrelated to what is actually visible.
    let wallpaper = c.intern_atom(false, b"_XROOTPMAP_ID")?.reply()?.atom;
    let advertise = |id| -> XResult<()> {
        c.change_property32(PropMode::REPLACE, root, wallpaper, AtomEnum::PIXMAP, &[id])?
            .check()?;
        Ok(())
    };
    advertise(root)?;
    split().await?;

    let tile = green_tile(c, &c.setup().roots[0])?;
    advertise(tile)?;
    split().await?;

    c.set_selection_owner(x11rb::NONE, cm, x11rb::CURRENT_TIME)?.check()?;
    split().await?;
    assert!(capture(desktop, Rect { x: -1, ..BOUNDS }).await.is_err());
    check_windows(c, huds, false)?;

    // Full coverage alone is insufficient when the manager has stopped
    // redirecting fullscreen clients. A bare desktop needs the same path.
    c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?.check()?;
    c.configure_window(app, &ConfigureWindowAux::new().width(640))?
        .check()?;
    c.composite_unredirect_subwindows(root, Redirect::AUTOMATIC)?.check()?;
    assert!(capture(desktop, BOUNDS).await?.pixels().all(|p| p.0 == RED));
    check_windows(c, huds, true)?;
    c.unmap_window(app)?.check()?;
    assert!(capture(desktop, BOUNDS).await?.pixels().all(|p| p.0 == BLUE));
    check_windows(c, huds, true)?;
    Ok(())
}
