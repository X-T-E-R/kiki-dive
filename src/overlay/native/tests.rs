use super::*;
use crate::overlay::layout::appkit_geometry;
use crate::ui_copy::*;
use futures::{FutureExt, StreamExt};

const SCREEN: Rect = Rect {
    x: -320,
    y: 0,
    width: 320,
    height: 480,
};

fn scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: SCREEN,
        shapes: Vec::new(),
        pill,
    }
}

#[derive(Default)]
struct TestSurfaces {
    excluded: bool,
    visible: bool,
    editing: bool,
    lost_target: bool,
    inputs: Vec<UiInput>,
    canvas_updates: usize,
    uploads: usize,
    transient: bool,
    dpi: Option<u32>,
    server_time: Option<u32>,
    fail_draw: bool,
    fail_presentation_time: bool,
    fail_focus: bool,
    focus_calls: usize,
    stale_on_map: bool,
    fail_remap: bool,
    fail_hide: bool,
    maps: usize,
    full_frames_only: bool,
    pointer: Option<(i32, i32)>,
    damage: Vec<Rect>,
    monitors: Vec<crate::desktop::MonitorInfo>,
    dock: Option<Rect>,
    work_area: Option<Rect>,
    canvas: Option<Pixmap>,
    pill_bounds: Option<Rect>,
    canvas_reset: bool,
}

impl Surfaces for TestSurfaces {
    fn take_canvas_reset(&mut self) -> bool {
        std::mem::take(&mut self.canvas_reset)
    }
    fn presentation_time(&mut self) -> ResultOf<Option<u32>> {
        if std::mem::take(&mut self.fail_presentation_time) {
            return Err(OverlayError::Backend("presentation time".into()));
        }
        Ok(self.server_time)
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        if !self.monitors.is_empty() {
            return Ok(self.monitors.clone());
        }
        Ok(vec![crate::desktop::MonitorInfo {
            id: "test".into(),
            bounds: self.dock.unwrap_or(SCREEN),
            scale_factor: self.dpi.unwrap_or(96) as f64 / 96.0,
            primary: true,
            work_area: self.work_area,
        }])
    }
    fn supports_partial_canvas_updates(&self) -> bool {
        !self.full_frames_only
    }
    fn supports_transient_canvas(&self) -> bool {
        self.transient
    }
    fn pointer_position(&self) -> ResultOf<Option<(i32, i32)>> {
        Ok(self.pointer)
    }
    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        if std::mem::take(&mut self.fail_draw) {
            return Err(OverlayError::Backend("one-shot draw error".into()));
        }
        self.uploads += 1;
        self.damage = update.damage.unwrap_or_default().to_vec();
        self.draw(
            update.canvas,
            update.pill,
            update.workspace,
            update.pill_bounds,
        )
    }
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(self.excluded)
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(SCREEN)
    }
    fn draw(&mut self, canvas: Option<&Pixmap>, pill: &Pixmap, _: Rect, b: Rect) -> ResultOf<()> {
        assert_eq!((pill.width(), pill.height()), (b.width, b.height));
        self.pill_bounds = Some(b);
        if let Some(canvas) = canvas {
            self.canvas_updates += 1;
            self.canvas = Some(canvas.clone());
        }
        Ok(())
    }
    fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
        if visible && std::mem::take(&mut self.fail_remap) {
            return Err(OverlayError::Backend("one-shot remap error".into()));
        }
        if !visible && std::mem::take(&mut self.fail_hide) {
            self.visible = false; // Pill was unmapped before the Canvas failed.
            return Err(OverlayError::Backend("canvas unmap".into()));
        }
        if visible {
            self.maps += 1;
            self.stale_on_map = self.canvas.as_ref().is_some_and(has_marks);
        }
        self.visible = visible;
        Ok(())
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
        assert!(!editing || self.visible);
        if editing {
            self.focus_calls += 1;
            if std::mem::take(&mut self.fail_focus) {
                return Err(OverlayError::Backend("focus".into()));
            }
        }
        if !editing && self.lost_target {
            return Err(OverlayError::Backend("BadWindow".into()));
        }
        self.editing = editing;
        Ok(())
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(std::mem::take(&mut self.inputs))
    }
}

fn center(b: Rect) -> (i32, i32) {
    (b.x + b.width as i32 / 2, b.y + b.height as i32 / 2)
}

// A quiet Canvas may still own the noninteractive black shadow.
fn has_marks(p: &Pixmap) -> bool {
    p.pixels().iter().any(|pixel| {
        pixel.red() != 0 || pixel.green() != 0 || pixel.blue() != 0 || pixel.alpha() > 56
    })
}

fn click(region: Option<Rect>) -> UiInput {
    let (x, y) = center(region.unwrap());
    UiInput::Click(x, y, InputSource::Physical, Instant::now())
}

#[test]
fn appkit_delayed_event_uses_its_capture_time_and_never_projects_into_the_future() {
    let now = Instant::now();
    assert_eq!(
        appkit_event_instant(now, 600.75, 600.125),
        now - Duration::from_millis(625)
    );
    assert_eq!(appkit_event_instant(now, 600.75, 601.0), now);
}

#[test]
fn appkit_click_needs_a_native_event_without_a_generator_or_our_marker() {
    let marker = 123;
    assert!(appkit_physical_click(Some((0, 0)), marker));
    assert!(!appkit_physical_click(None, marker));
    assert!(!appkit_physical_click(Some((0, marker)), marker));
    assert!(!appkit_physical_click(Some((55, 0)), marker));
}

#[test]
fn narrow_pill_preserves_status_and_review_controls() {
    for (state, status) in [
        (PillState::Ready, STATUS_READY),
        (PillState::Listening, STATUS_LISTENING),
        (PillState::Running, STATUS_RUNNING),
        (PillState::Editing, STATUS_EDITING),
        (PillState::Paused, STATUS_PAUSED),
        (
            PillState::Reviewing(ReviewPrompt {
                review_id: 1,
                presentation_id: 101,
                details: ReviewDetails::from_summary(""),
                deadline: Instant::now(),
            }),
            STATUS_REVIEWING,
        ),
        (PillState::Terminated, STATUS_TERMINATED),
    ] {
        assert_eq!(state.status(), status);
        let s = scene(state);
        let layout = PillLayout::new(&s, SCREEN);
        assert!(layout.bounds.x >= SCREEN.x && layout.bounds.x + layout.bounds.width as i32 <= 0);
        for item in [
            layout.stop,
            layout.confirm,
            layout.cancel,
            layout.resume,
            layout.editor,
        ]
        .into_iter()
        .flatten()
        {
            assert!(item.x >= 0 && item.x + item.width as i32 <= layout.bounds.width as i32);
            assert!(item.y >= 0 && item.y as u32 + item.height <= layout.bounds.height);
            if s.pill != PillState::Editing {
                assert!(layout::intersection(item, layout.status).is_none());
            }
        }
    }
}

#[test]
fn focus_requires_ack_and_unfocused_keystrokes_are_ignored() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running), true).unwrap();
    let edit = click(hud.layout.as_ref().unwrap().editor);
    hud.windows.inputs = vec![edit, UiInput::Text("x".into())];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
    assert!(!hud.windows.editing && hud.command.is_empty());
    hud.present(scene(PillState::Editing), true).unwrap();
    assert!(hud.windows.editing);
    hud.windows.inputs = vec![
        UiInput::Text("界a".into()),
        UiInput::Backspace,
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert!(!hud.windows.editing);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("界".into())
    );
    assert_eq!(
        hud.windows.canvas_updates,
        if cfg!(target_os = "macos") { 1 } else { 2 }
    );
}

#[test]
fn leaving_the_editor_notifies_control_without_submitting_a_draft() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = Hud::new(TestSurfaces::default(), Events::default());
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing), true).unwrap();
        hud.windows.inputs = vec![UiInput::Text("draft".into()), exit, UiInput::Enter];
        hud.poll().unwrap();
        assert!(!hud.windows.editing);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[test]
fn capture_barrier_defers_mapping_until_the_outermost_restore() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    hud.present(scene(PillState::Editing), true).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.present(scene(PillState::Running), true).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.editing);
}

#[test]
fn native_capture_exclusion_keeps_stop_live() {
    let mut hud = Hud::new(
        TestSurfaces {
            excluded: true,
            ..Default::default()
        },
        Events::default(),
    );
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running), true).unwrap();
    hud.request(Command::Hide).unwrap();
    assert!(hud.windows.visible);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
}

#[test]
fn stop_survives_a_capture_race_or_a_destroyed_focus_target() {
    for lost_target in [true, false] {
        let mut hud = Hud::new(
            TestSurfaces {
                lost_target,
                ..Default::default()
            },
            Events::default(),
        );
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing), true).unwrap();
        hud.windows
            .inputs
            .push(click(hud.layout.as_ref().unwrap().stop));
        if !lost_target {
            hud.request(Command::Hide).unwrap();
        }
        assert_eq!(hud.poll().is_err(), lost_target);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
    }
}

#[test]
fn scene_origin_is_independent_of_workspace_origin() {
    let mut s = scene(PillState::Ready);
    s.bounds = Rect {
        x: -200,
        y: 100,
        width: 100,
        height: 50,
    };
    s.shapes = vec![OverlayShape::Circle {
        center: NormPoint { x: 0.0, y: 0.0 },
        radius_px: 15.0,
    }];
    let mut renderer = Renderer::new();
    let image = renderer
        .render(
            &s,
            SCREEN,
            SCREEN,
            &HudPresentation::None,
            DEFAULT_TOP_OFFSET,
        )
        .unwrap();
    assert!(image.canvas.pixel(135, 100).unwrap().alpha() > 0);
    assert_eq!(image.canvas.pixel(15, 0).unwrap().alpha(), 0);
    s.shapes.push(OverlayShape::Arrow {
        from: NormPoint { x: -1.0, y: 0.0 },
        to: NormPoint { x: 0.0, y: 0.0 },
    });
    assert!(
        renderer
            .render(
                &s,
                SCREEN,
                SCREEN,
                &HudPresentation::None,
                DEFAULT_TOP_OFFSET
            )
            .is_err()
    );
}

#[test]
fn safe_area_inset_shifts_only_the_pill_while_preserving_top_offset_and_canvas() {
    let mut s = scene(PillState::Running);
    let start = NormPoint { x: 0., y: 0. };
    let end = NormPoint { x: 1., y: 1. };
    s.shapes = vec![
        OverlayShape::Circle {
            center: start,
            radius_px: 15.,
        },
        OverlayShape::Box {
            bounds: Rect {
                x: -260,
                y: 22,
                width: 80,
                height: 30,
            },
        },
        OverlayShape::Arrow {
            from: start,
            to: end,
        },
        OverlayShape::Label {
            at: end,
            text: "Corner".into(),
        },
    ];
    let dock = Rect {
        x: -280,
        width: 280,
        height: 360,
        ..SCREEN
    };
    let reference = Renderer::new()
        .render(&s, SCREEN, dock, &HudPresentation::None, DEFAULT_TOP_OFFSET)
        .unwrap();

    let work_area = Some(Rect {
        y: dock.y + 76,
        height: dock.height - 76,
        ..dock
    });
    let mut default_hud = Hud::new(
        TestSurfaces {
            dock: Some(dock),
            work_area,
            ..Default::default()
        },
        Events::default(),
    );
    default_hud.present(s.clone(), true).unwrap();
    let shifted = default_hud.windows.pill_bounds.unwrap();
    assert_eq!(
        shifted.x,
        dock.x + ((dock.width - shifted.width) / 2) as i32
    );
    assert_eq!(shifted.y, dock.y + DEFAULT_TOP_OFFSET as i32 + 76);

    let mut zero_gap_hud = Hud::with_top_offset(
        TestSurfaces {
            dock: Some(dock),
            work_area,
            ..Default::default()
        },
        Events::default(),
        0,
    );
    zero_gap_hud.present(s.clone(), true).unwrap();
    let pill = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!((pill.x, pill.width), (shifted.x, shifted.width));
    assert_eq!(pill.y, dock.y + 76);
    assert!(pill.y + pill.height as i32 <= dock.y + dock.height as i32);
    assert_eq!(zero_gap_hud.workspace, SCREEN);
    let canvas = zero_gap_hud.windows.canvas.as_ref().unwrap();
    assert_eq!(
        (canvas.width(), canvas.height()),
        (SCREEN.width, SCREEN.height)
    );
    assert!(canvas.pixel(15, 0).unwrap().alpha() > 0);
    assert!(
        canvas
            .pixels()
            .iter()
            .zip(reference.canvas.pixels())
            .all(|(a, b)| a == b || (b.alpha() == 0 && a.alpha() <= 56))
    );

    s.pill = PillState::Editing;
    zero_gap_hud.present(s, true).unwrap();
    assert_eq!(zero_gap_hud.windows.pill_bounds.unwrap().width, dock.width);
    zero_gap_hud.windows.work_area = Some(Rect {
        y: dock.y + (dock.height - pill.height) as i32,
        height: pill.height,
        ..dock
    });
    zero_gap_hud.windows.inputs.push(UiInput::Redraw);
    zero_gap_hud.poll().unwrap();
    let clamped = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!(
        clamped.y + clamped.height as i32,
        dock.y + dock.height as i32
    );
    assert_eq!(
        zero_gap_hud.windows.canvas_updates,
        if cfg!(target_os = "macos") { 2 } else { 3 }
    );
}

#[test]
fn appkit_top_inset_handles_retina_notch_and_non_notched_displays() {
    use appkit_geometry::top_inset;
    // AppKit measures upward. A Dock at the bottom must not count toward the top.
    assert_eq!(top_inset((480., 400.), (530., 312.), 32., 2.), 76);
    assert_eq!(top_inset((-400., 400.), (-400., 400.), 38., 2.), 76);
    assert_eq!(top_inset((0., 900.), (40., 836.), 0., 1.), 24);
    assert_eq!(top_inset((0., 900.), (0., 910.), -4., 2.), 0);
}

#[test]
fn appkit_clicks_stay_local_to_the_shifted_pill() {
    use appkit_geometry::{flip_y, local_pixel};
    let now = Instant::now();
    let review = PillState::Reviewing(ReviewPrompt {
        review_id: 7,
        presentation_id: 107,
        details: ReviewDetails::from_summary(""),
        deadline: now + Duration::from_secs(5),
    });
    for state in [PillState::Running, review] {
        let s = scene(state);
        let layout = PillLayout::with_top_offset(&s, SCREEN, 94);
        for scale in [1., 2.] {
            let height = f64::from(layout.bounds.height) / scale;
            let top = f64::from(layout.bounds.y) / scale - 400.;
            let bottom = flip_y(900., top, height);
            assert_eq!(bottom + height, 900. - top);
            for (region, expected) in [
                (layout.stop, OverlayEvent::StopClicked),
                (layout.editor, OverlayEvent::BeginEdit),
                (layout.confirm, confirmation(7, 107)),
                (layout.cancel, OverlayEvent::CancelClicked(7)),
            ] {
                let Some(r) = region else { continue };
                let x = (f64::from(r.x) + 0.5) / scale;
                let y = (f64::from(r.y) + 0.5) / scale;
                let (px, py) = local_pixel(x, 900. - top - y - bottom, height, scale);
                assert_eq!((px, py), (r.x, r.y));
                assert_eq!(
                    layout.hit_test(&s.pill, px, py, now, InputSource::Physical),
                    Some(expected)
                );
            }
        }
    }
}

fn live_hud() -> Hud<TestSurfaces> {
    Hud::new(
        TestSurfaces {
            transient: true,
            ..Default::default()
        },
        Events::default(),
    )
}

// Drive the same request channel as the worker, pausing at dequeue and at
// acknowledgement without relying on a scheduler race.
fn queued_hud() -> (NativeOverlay, Hud<TestSurfaces>, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel();
    let hud = live_hud();
    let overlay = NativeOverlay {
        requests: Some(Arc::new(tx)),
        shared: hud.shared.clone(),
        events: hud.events.clone(),
        waker: None,
        supports_confirmation: true,
        feedback_only: false,
        worker: None,
    };
    (overlay, hud, rx)
}

#[test]
fn a_ui_pack_that_cannot_be_had_leaves_the_built_in_look_and_is_told() {
    let (overlay, _hud, _requests) = queued_hud();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let pack = home.join("ui-packs/aurora");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(
        pack.join("manifest.json"),
        r##"{"schemaVersion":1,"id":"aurora","name":"Aurora","version":"1","accentHex":"#22c55e"}"##,
    )
    .unwrap();
    let used = || {
        let patch = overlay.shared.feedback_patches.lock().unwrap().pop();
        let Some(FeedbackPatch::UiPack(pack)) = patch else {
            panic!("the HUD was not told");
        };
        pack.map(|pack| pack.id)
    };

    overlay.set_ui_pack(&home, Some("aurora")).unwrap();
    assert_eq!(used().as_deref(), Some("aurora"));
    let reason = overlay.set_ui_pack(&home, Some("gone")).unwrap_err();
    assert!(reason.contains("gone"), "{reason}");
    assert_eq!(used(), None);
    overlay.set_ui_pack(&home, None).unwrap();
    assert_eq!(used(), None);
}

fn exclusive_request(overlay: &NativeOverlay, dry_run: bool) -> BoxFuture<'_, ResultOf<()>> {
    let scene = scene(PillState::Running);
    if dry_run {
        overlay.present_dry_run(
            scene,
            HudContext::default(),
            vec![ConfirmPreview::drag((-40, 50), (-20, 80))],
        )
    } else {
        let PillState::Reviewing(prompt) = review_state() else {
            unreachable!()
        };
        overlay.present_trusted(
            scene,
            HudContext::default(),
            TrustedPresentation::DesktopReview {
                prompt,
                preview: None,
            },
        )
    }
}

#[tokio::test]
async fn dropped_queued_presentation_cannot_draw_over_a_new_reservation() {
    for dry_run in [false, true] {
        let (overlay, mut hud, rx) = queued_hud();
        let mut first = exclusive_request(&overlay, dry_run);
        assert!(first.as_mut().now_or_never().is_none());
        drop(first);
        let mut second = exclusive_request(&overlay, !dry_run);
        assert!(second.as_mut().now_or_never().is_none());
        let (stale, ack) = rx.try_recv().unwrap();
        ack(hud.request(stale));
        assert_eq!(
            hud.windows.uploads, 0,
            "cancelled ticket reached the display"
        );
        assert!(hud.scene.is_none());
        let (current, ack) = rx.try_recv().unwrap();
        ack(hud.request(current));
        second.await.unwrap();
        assert_eq!(hud.windows.uploads, 1);
        assert_eq!(overlay.active_trusted().is_some(), dry_run);
    }
}

#[tokio::test]
async fn failed_exclusive_presentation_cannot_reappear_on_poll() {
    for dry_run in [false, true] {
        for stage in ["paint", "map", "acknowledge"] {
            let (overlay, mut hud, rx) = queued_hud();
            hud.windows.fail_draw = stage == "paint";
            hud.windows.fail_remap = stage == "map";
            hud.windows.fail_presentation_time = stage == "acknowledge";
            let mut first = exclusive_request(&overlay, dry_run);
            assert!(first.as_mut().now_or_never().is_none());
            let (command, ack) = rx.try_recv().unwrap();
            ack(hud.request(command));
            assert!(first.await.is_err());

            let uploads = hud.windows.uploads;
            hud.poll().unwrap();
            hud.windows.inputs.push(UiInput::Redraw);
            hud.poll().unwrap();
            assert_eq!(hud.windows.uploads, uploads, "{stage}, dry_run={dry_run}");
            assert!(!hud.windows.visible);
            assert!(overlay.active_trusted().is_none());

            let mut replacement = exclusive_request(&overlay, !dry_run);
            assert!(replacement.as_mut().now_or_never().is_none());
            let (command, ack) = rx.try_recv().unwrap();
            ack(hud.request(command));
            replacement.await.unwrap();
            assert!(hud.windows.visible);
            assert_eq!(overlay.active_trusted().is_some(), dry_run);
        }
    }
}

#[tokio::test]
async fn late_draw_error_cannot_release_a_retried_presentation() {
    let (overlay, mut hud, rx) = queued_hud();
    hud.windows.fail_draw = true;
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    let failed = hud.request(command);
    assert!(failed.is_err());

    // Retry with the very same review ID before observing the first error.
    let mut retry = exclusive_request(&overlay, false);
    assert!(retry.as_mut().now_or_never().is_none());
    ack(failed);
    assert!(first.await.is_err());
    assert!(matches!(
        exclusive_request(&overlay, true).now_or_never(),
        Some(Err(_))
    ));
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    retry.await.unwrap();
    assert_eq!(hud.windows.uploads, 1);
    assert!(overlay.active_trusted().is_some());
}

#[tokio::test]
async fn a_dropped_committed_preview_can_be_replaced_before_its_ack() {
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, true);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, first_ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    assert_eq!(hud.windows.uploads, 1);
    drop(first);

    let mut next = exclusive_request(&overlay, true);
    assert!(next.as_mut().now_or_never().is_none());
    let (command, next_ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    first_ack(Ok(()));
    // A late acknowledgement cannot dismiss the replacement.
    assert!(matches!(
        exclusive_request(&overlay, false).now_or_never(),
        Some(Err(_))
    ));
    next_ack(Ok(()));
    next.await.unwrap();
    assert_eq!(hud.windows.uploads, 2);
}

#[tokio::test]
async fn dropped_committed_presentation_stays_claimed_until_dismissal() {
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    assert_eq!(hud.windows.uploads, 1);
    drop(first);
    assert!(overlay.active_trusted().is_some());
    ack(Ok(()));
    for competing in [true, false] {
        assert!(matches!(
            exclusive_request(&overlay, competing).now_or_never(),
            Some(Err(_))
        ));
    }
    assert!(rx.try_recv().is_err());
    let mut dismiss = overlay.present(scene(PillState::Ready));
    assert!(dismiss.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    dismiss.await.unwrap();
    let mut next = exclusive_request(&overlay, true);
    assert!(next.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    next.await.unwrap();
}

fn show(hud: &mut Hud<TestSurfaces>, state: PillState) {
    hud.request(Command::Present(
        0,
        scene(state),
        Some(HudContext {
            generation_id: 7,
            command: Some("open calendar".into()),
            ..Default::default()
        }),
    ))
    .unwrap();
}

fn feedback(hud: &Hud<TestSurfaces>, generation_id: u64, seq: u64, kind: HudCueKind) {
    hud.shared.feedback.lock().unwrap().push(HudCue {
        generation_id,
        seq,
        at: Instant::now(),
        kind,
    });
}

#[tokio::test(start_paused = true)]
async fn running_and_listening_do_not_wake_to_breathe() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Ready);
    tokio::time::advance(Duration::from_secs(1)).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.uploads, 1);
    for state in [PillState::Running, PillState::Listening] {
        show(&mut hud, state);
        let start = hud.windows.uploads;
        for _ in 0..125 {
            tokio::time::advance(Duration::from_millis(8)).await;
            hud.poll().unwrap();
        }
        assert_eq!(hud.windows.uploads - start, 0);
        hud.request(Command::Hide).unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        hud.poll().unwrap();
        assert_eq!(hud.windows.uploads - start, 0);
        hud.request(Command::Restore).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn pointer_motion_does_not_paint_a_cursor_and_ripple_restores_the_guide() {
    let mut hud = live_hud();
    let mut s = scene(PillState::Running);
    s.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -251,
            y: 150,
            width: 70,
            height: 100,
        },
    });
    hud.request(Command::Present(0, s, Some(HudContext::default())))
        .unwrap();
    let base = hud.windows.canvas.clone().unwrap();
    hud.windows.pointer = Some((-265, 200));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.windows.canvas.as_ref().unwrap().data() == base.data());
    let count = hud.windows.canvas_updates;
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, count);
    hud.windows.pointer = Some((-40, 350));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, count);
    hud.windows.pointer = None;
    feedback(&hud, 0, 1, HudCueKind::Click { at: (-265, 200) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    tokio::time::advance(Duration::from_millis(320)).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas.as_ref().unwrap().data(), base.data());
}

#[tokio::test(start_paused = true)]
async fn feedback_rejects_old_generations_and_sequences_and_cannot_edit_a_draft() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Listening);
    for (generation, seq, text) in [
        (7, 2, "valid"),
        (7, 1, "old"),
        (7, 2, "duplicate"),
        (6, 99, "stale"),
    ] {
        feedback(&hud, generation, seq, HudCueKind::Partial(text.into()));
    }
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.animation.partial, "valid");
    show(&mut hud, PillState::Editing);
    hud.windows.inputs.push(UiInput::Text("draft".into()));
    feedback(&hud, 7, 3, HudCueKind::Partial("ignored".into()));
    hud.poll().unwrap();
    assert_eq!(hud.command, "draft");
    show(&mut hud, PillState::Running);
    assert!(hud.command.is_empty() && hud.animation.partial.is_empty());
    let expected = hud
        .renderer
        .pill(
            &PillState::Running,
            hud.layout.as_ref().unwrap(),
            "open calendar",
            None,
        )
        .unwrap();
    assert_eq!(hud.pill.as_ref().unwrap().data(), expected.data());
    assert_eq!(hud.scene.as_ref().unwrap().revision, 1);
}

#[tokio::test(start_paused = true)]
async fn paused_and_terminated_clear_all_action_marks() {
    let mut hud = live_hud();
    for (n, state) in [PillState::Paused, PillState::Terminated]
        .into_iter()
        .enumerate()
    {
        show(&mut hud, PillState::Running);
        feedback(&hud, 7, n as u64, HudCueKind::Shortcut("Ctrl+A".into()));
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
        assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
        show(&mut hud, state);
        assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
        assert!(!hud.animation.active());
    }
}

#[tokio::test(start_paused = true)]
async fn cursor_does_not_reupload_a_stationary_target_and_completed_marks_expire() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    let target = HudTarget {
        point: (-140, 220),
        bounds: Some(Rect {
            x: -300,
            y: 150,
            width: 260,
            height: 230,
        }),
    };
    feedback(&hud, 7, 1, HudCueKind::Target(target));
    feedback(&hud, 7, 2, HudCueKind::Shortcut("F5".into()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    let locked = hud.windows.canvas.clone().unwrap();
    let uploads = hud.windows.canvas_updates;
    for pointer in [Some(target.point), Some((-1, 0)), None] {
        hud.windows.pointer = pointer;
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
        assert_eq!(hud.windows.canvas_updates, uploads);
    }
    assert_eq!(hud.windows.canvas.as_ref().unwrap().data(), locked.data());
    feedback(&hud, 7, 3, HudCueKind::ActionFinished);
    tokio::time::advance(Duration::from_millis(220)).await;
    hud.poll().unwrap();
    let faded = hud.windows.canvas.as_ref().unwrap();
    assert_eq!(faded.pixel(180, 220).unwrap().alpha(), 0);
    assert!(faded.data().iter().any(|v| *v != 0));
    tokio::time::advance(Duration::from_millis(880)).await;
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn explicit_review_reticle_is_static_even_without_compositing() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let review = scene(PillState::Reviewing(ReviewPrompt {
        review_id: 3,
        presentation_id: 103,
        details: ReviewDetails::from_summary("Confirm"),
        deadline: Instant::now() + Duration::from_secs(10),
    }));
    let context = HudContext {
        presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            prompt: match &review.pill {
                PillState::Reviewing(prompt) => prompt.clone(),
                _ => unreachable!(),
            },
            preview: Some(ConfirmPreview::target(HudTarget {
                point: (-130, 231),
                bounds: None,
            })),
        }),
        ..Default::default()
    };
    hud.request(Command::Present(0, review, Some(context)))
        .unwrap();
    let canvas = hud.windows.canvas.as_ref().unwrap();
    assert_eq!(canvas.pixel(190, 231).unwrap().alpha(), 0);
    assert!(canvas.pixel(207, 244).unwrap().alpha() > 0);
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 1);
    show(&mut hud, PillState::Paused);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

fn confirmation(review_id: u64, presentation_id: u64) -> OverlayEvent {
    OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id,
        presentation_id,
        verified_origin: true,
    })
}

fn review_state() -> PillState {
    PillState::Reviewing(ReviewPrompt {
        review_id: 32,
        presentation_id: 132,
        details: ReviewDetails::from_summary("Send"),
        deadline: Instant::now() + Duration::from_secs(30),
    })
}

#[test]
fn audit_queued_stop_precedes_dpi_redraw() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    hud.windows.dpi = Some(96);
    show(&mut hud, review_state());
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    // The original Stop remains effective after the next layout moves it away.
    let UiInput::Click(x, y, _, _) = stop else {
        unreachable!()
    };
    let next = hud.layout(&scene(review_state())).unwrap();
    assert_eq!(
        next.hit_test(&review_state(), x, y, Instant::now(), InputSource::Physical),
        None
    );
    hud.windows.inputs = vec![UiInput::Redraw, stop];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert_eq!(hud.layout.as_ref().unwrap().scale, 1.5);
}

#[test]
fn audit_live_stop_is_fixed_in_display_pixels() {
    let mut hud = live_hud();
    for width in [1920, 320, 220] {
        hud.windows.dock = Some(Rect {
            x: -2048,
            y: 117,
            width,
            height: 1080,
        });
        for scale in [1., 1.5, 2., 0.5, 3.] {
            hud.options.scale = Some(scale);
            let mut reference = None;
            for state in [
                PillState::Ready,
                PillState::Listening,
                PillState::Running,
                PillState::Paused,
            ] {
                show(&mut hud, state);
                let l = hud.layout.as_ref().unwrap();
                let host = hud.windows.dock.unwrap();
                let left = l.bounds.x - host.x;
                let right = (host.x + host.width as i32) - (l.bounds.x + l.bounds.width as i32);
                assert!((left - right).abs() <= 1);
                let mut stop = l.stop.unwrap();
                assert!(stop.width + 1 >= (68. * l.scale).round() as u32);
                assert!(stop.height.abs_diff((32. * l.scale).round() as u32) <= 1);
                stop.x += l.bounds.x;
                stop.y += l.bounds.y;
                assert_eq!(*reference.get_or_insert(stop), stop);
            }
        }
    }
}

#[test]
fn audit_restore_retries_a_deferred_draw_failure() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    hud.request(Command::Hide).unwrap();
    show(&mut hud, PillState::Editing);
    hud.windows.fail_draw = true;
    assert!(hud.request(Command::Restore).is_err());
    assert!(!hud.windows.visible && hud.pending_remap && hud.deferred);
    let uploads = hud.windows.uploads;
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing && !hud.deferred);
    assert_eq!(hud.hidden, 0);
    assert_eq!(hud.windows.uploads, uploads + 1);
}

#[tokio::test(start_paused = true)]
async fn audit_plain_present_is_static_and_discards_live_impacts() {
    let mut hud = live_hud();
    hud.windows.pointer = Some((-124, 220));
    hud.request(Command::Present(0, scene(PillState::Running), None))
        .unwrap();
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.uploads, 1);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn audit_interrupt_discards_pending_and_rendered_impacts() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.request(Command::Present(
        0,
        scene(PillState::Listening),
        Some(HudContext {
            generation_id: 8,
            ..Default::default()
        }),
    ))
    .unwrap();
    assert!(!hud.animation.active());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn audit_target_expires_without_finish() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(
        &hud,
        7,
        1,
        HudCueKind::Target(HudTarget {
            point: (-140, 200),
            bounds: None,
        }),
    );
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    tokio::time::advance(Duration::from_secs(3)).await;
    hud.poll().unwrap();
    assert!(!hud.animation.active());
}

#[tokio::test(start_paused = true)]
async fn full_frame_surfaces_show_one_finite_ripple_without_following_pointer() {
    let mut hud = live_hud();
    hud.windows.full_frames_only = true;
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-140, 200) });
    for i in 0..7 {
        hud.windows.pointer = Some((-20 - i, 210));
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
    }
    assert_eq!(hud.windows.uploads, 8);
    assert_eq!(hud.windows.canvas_updates, 8);
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 9);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 9);
}

#[test]
fn feedback_returns_while_the_real_inbox_is_locked() {
    let overlay =
        NativeOverlay::start(|| Ok(TestSurfaces::default()), HudOptions::default()).unwrap();
    let cue = HudCue {
        generation_id: 0,
        seq: 1,
        at: Instant::now(),
        kind: HudCueKind::Partial("busy".into()),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut guard = overlay.shared.feedback.lock().unwrap();
        scope.spawn(|| {
            overlay.feedback(cue.clone());
            tx.send(()).unwrap();
        });
        let returned = rx.recv_timeout(Duration::from_secs(2));
        assert!(guard.drain(0).is_empty());
        drop(guard);
        returned.expect("feedback blocked waiting for the inbox");
    });
    overlay.feedback(cue);
    assert_eq!(overlay.shared.feedback.lock().unwrap().drain(0).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn finished_instant_shortcut_survives_only_until_its_original_deadline() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.request(Command::Finish(
        0,
        scene(PillState::Ready),
        HudContext {
            generation_id: 8,
            ..Default::default()
        },
    ))
    .unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Click { at: (-100, 100) });
    tokio::time::advance(Duration::from_millis(1100)).await;
    hud.poll().unwrap();
    assert!(!hud.animation.active());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn physical_annotation_targets_stay_fixed_as_labels_scale() {
    let mut hud = live_hud();
    let mut s = scene(PillState::Ready);
    let start = NormPoint { x: 0.25, y: 0.25 };
    let end = NormPoint { x: 0.75, y: 0.75 };
    s.shapes = vec![
        OverlayShape::Circle {
            center: start,
            radius_px: 32.,
        },
        OverlayShape::Box {
            bounds: Rect {
                x: -300,
                y: 230,
                width: 34,
                height: 80,
            },
        },
        OverlayShape::Arrow {
            from: start,
            to: end,
        },
        OverlayShape::Label {
            at: end,
            text: "Result".into(),
        },
    ];
    let mut label_sizes = std::collections::HashSet::new();
    for scale in [1., 0.5, 1.5, 2., 3.] {
        hud.options.scale = Some(scale);
        hud.windows.dock = Some(Rect {
            width: 3840,
            height: 2160,
            ..SCREEN
        });
        hud.request(Command::Present(
            0,
            scene(PillState::Ready),
            Some(HudContext::default()),
        ))
        .unwrap();
        hud.request(Command::Present(0, s.clone(), Some(HudContext::default())))
            .unwrap();
        let canvas = hud.windows.canvas.as_ref().unwrap();
        assert!(canvas.pixel(112, 120).unwrap().alpha() > 0);
        assert!(canvas.pixel(20, 250).unwrap().alpha() > 0);
        label_sizes.insert(
            canvas
                .pixels()
                .iter()
                .skip(360 * 320)
                .filter(|p| p.alpha() > 100)
                .count(),
        );
    }
    assert!(label_sizes.len() > 1);
}

#[test]
fn stop_delivered_in_poll_after_dpi_redraw() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    show(&mut hud, review_state());
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    assert_eq!(hud.layout.as_ref().unwrap().scale, 1.5);
    hud.windows.inputs.push(stop);
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn partial_hide_recovers_both_surfaces_once_on_restore_or_present() {
    for restore in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Editing);
        hud.windows.fail_hide = true;
        assert!(hud.request(Command::Hide).is_err());
        if restore {
            hud.request(Command::Restore).unwrap();
        } else {
            show(&mut hud, PillState::Editing);
        }
        assert!(hud.windows.visible && hud.windows.editing);
        hud.poll().unwrap();
        assert_eq!(hud.windows.maps, 2);
    }
}

#[test]
fn capture_must_hide_again_after_either_visibility_transition_fails() {
    for failed_show in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Ready);
        if failed_show {
            hud.request(Command::Hide).unwrap();
            hud.windows.fail_remap = true;
            assert!(hud.request(Command::Restore).is_err());
        } else {
            hud.windows.fail_hide = true;
            assert!(hud.request(Command::Hide).is_err());
        }
        // A second backend failure must reach the capture caller.
        hud.windows.fail_hide = true;
        assert!(hud.request(Command::Hide).is_err());
        hud.request(Command::Hide).unwrap();
        hud.poll().unwrap();
        assert!(!hud.windows.visible);
        hud.request(Command::Restore).unwrap();
        assert!(hud.windows.visible);
        assert_eq!(hud.windows.maps, 2);
    }
}

#[test]
fn failed_remap_retries_without_another_capture() {
    for polling in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Editing);
        hud.request(Command::Hide).unwrap();
        hud.windows.fail_remap = true;
        assert!(hud.request(Command::Restore).is_err());
        assert!(!hud.windows.visible && hud.pending_remap);
        assert_eq!(hud.hidden, 0);
        if polling {
            hud.poll().unwrap();
        } else {
            hud.present(scene(PillState::Editing), true).unwrap();
        }
        assert!(hud.windows.visible && hud.windows.editing && hud.mapped && !hud.pending_remap);
        assert_eq!(hud.hidden, 0);
    }
}

#[test]
fn retry_uploads_cleared_canvas_after_draw_error() {
    let mut hud = live_hud();
    let mut marked = scene(PillState::Ready);
    marked.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -260,
            y: 130,
            width: 55,
            height: 32,
        },
    });
    hud.present(marked, true).unwrap();
    assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
    hud.windows.fail_draw = true;
    assert!(hud.present(scene(PillState::Ready), true).is_err());
    hud.present(scene(PillState::Ready), true).unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn drag_is_discrete_on_full_frames_and_expires_with_phase() {
    let mut hud = live_hud();
    hud.windows.full_frames_only = true;
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Phase(HudPhase::Dragging));
    for n in 0..6 {
        feedback(
            &hud,
            7,
            n + 2,
            HudCueKind::Drag {
                from: (-250, 180),
                to: (-100 + n as i32, 250),
            },
        );
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
    }
    assert_eq!(hud.windows.canvas_updates, 2);
    assert_eq!(hud.animation.phase(), Some(HudPhase::Dragging));
    tokio::time::advance(Duration::from_secs(4)).await;
    hud.poll().unwrap();
    assert_eq!(hud.animation.phase(), None);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
    let expected = hud
        .renderer
        .pill(
            &PillState::Running,
            hud.layout.as_ref().unwrap(),
            "open calendar",
            None,
        )
        .unwrap();
    assert_eq!(hud.pill.as_ref().unwrap().data(), expected.data());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn root_click_distinguishes_old_stop_from_new_confirm() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    show(&mut hud, review_state());
    let old = hud.layout.as_ref().unwrap().bounds;
    let stop = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dpi = Some(144);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    let new = hud.layout.as_ref().unwrap().bounds;
    let press = |b: Rect, local: (i32, i32)| UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root: (b.x + local.0, b.y + local.1),
        time: 7,
        predates: false,
    };
    hud.windows.inputs.push(press(old, stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs.push(press(
        new,
        center(hud.layout.as_ref().unwrap().confirm.unwrap()),
    ));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[tokio::test(start_paused = true)]
async fn retirement_clears_active_and_pending_cues_before_next_scene() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.shared.minimum_generation.store(8, Ordering::Release);
    hud.poll().unwrap();
    assert!(!hud.animation.active());
    assert!(hud.shared.feedback.lock().unwrap().drain(8).is_empty());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn old_stop_is_guarded_when_redock_keeps_the_same_window_origin() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    let host = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    hud.windows.dock = Some(host);
    show(&mut hud, review_state());
    let old = hud.layout.as_ref().unwrap().bounds;
    let local = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dpi = Some(144);
    let shift = old.x - hud.layout(&scene(review_state())).unwrap().bounds.x;
    hud.windows.dock = Some(Rect { x: shift, ..host });
    hud.windows.server_time = Some(8);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    tokio::time::advance(LAYOUT_SETTLE).await;
    let new = hud.layout.as_ref().unwrap();
    assert_eq!(new.bounds.x, old.x);
    assert!(!new.stop.unwrap().contains(local.0, local.1));
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root: (old.x + local.0, old.y + local.1),
        time: 7,
        predates: false,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

fn live_on(width: u32, dpi: u32) -> Hud<TestSurfaces> {
    let mut hud = live_hud();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width,
        height: 600,
    });
    hud.windows.dpi = Some(dpi);
    hud
}

fn redraw(hud: &mut Hud<TestSurfaces>, dpi: u32) {
    hud.windows.dpi = Some(dpi);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
}

#[tokio::test(start_paused = true)]
async fn queued_cancel_cannot_confirm_after_same_origin_resize() {
    let mut hud = live_on(800, 192);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    let old = hud.layout.clone().unwrap();
    let stale = click(old.cancel);
    tokio::time::advance(Duration::from_millis(300)).await;
    hud.windows.dpi = Some(144);
    let shift = old.bounds.x - hud.layout(&scene(review_state())).unwrap().bounds.x;
    hud.windows.dock.as_mut().unwrap().x = shift;
    redraw(&mut hud, 144);
    let new = hud.layout.as_ref().unwrap();
    assert_eq!(old.bounds.x, new.bounds.x);
    hud.windows.inputs.extend([stale, click(new.confirm)]);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn queued_editor_click_cannot_authorize_a_new_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let stale = click(hud.layout.as_ref().unwrap().editor);
    tokio::time::advance(Duration::from_millis(1)).await;
    show(&mut hud, review_state());
    hud.windows
        .inputs
        .extend([stale, click(hud.layout.as_ref().unwrap().confirm)]);
    tokio::time::advance(LAYOUT_SETTLE + Duration::from_secs(1)).await;
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_local_cancel_cannot_dismiss_a_replacement_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    let cancel = click(hud.layout.as_ref().unwrap().cancel);
    tokio::time::advance(Duration::from_millis(1)).await;
    let mut replacement = review_state();
    let PillState::Reviewing(prompt) = &mut replacement else {
        unreachable!()
    };
    prompt.presentation_id += 1;
    show(&mut hud, replacement);
    tokio::time::advance(LAYOUT_SETTLE + Duration::from_millis(1)).await;
    hud.windows.inputs.push(cancel);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().cancel));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_local_stop_survives_dpi_redraw_in_running_and_paused() {
    for pill in [PillState::Running, PillState::Paused] {
        let mut hud = live_on(1920, 96);
        let mut events = hud.events.stream();
        show(&mut hud, pill);
        let stop = click(hud.layout.as_ref().unwrap().stop);
        tokio::time::advance(Duration::from_millis(1)).await;
        redraw(&mut hud, 120);
        tokio::time::advance(LAYOUT_SETTLE + Duration::from_millis(1)).await;
        hud.windows.inputs.push(stop);
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn deliberate_local_confirmation_after_settle_is_not_old_stop() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    redraw(&mut hud, 144);
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[test]
fn editing_focus_retries_after_draw_or_remap_error() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Ready);
    hud.windows.fail_draw = true;
    assert!(hud.present(scene(PillState::Editing), true).is_err());
    assert_eq!(hud.windows.focus_calls, 0);
    hud.poll().unwrap();
    assert!(hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    hud.windows.fail_focus = true;
    assert!(hud.request(Command::Restore).is_err());
    assert!(!hud.windows.editing);
    hud.poll().unwrap();
    assert!(hud.windows.editing);
    assert_eq!(hud.windows.focus_calls, 3);
}

#[tokio::test(start_paused = true)]
async fn expired_impacts_are_removed_before_the_first_remapped_frame() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.stale_on_map);
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn x11_rejects_pre_presentation_clicks_even_after_settle_and_across_wrap() {
    for presented in [500u32, 3, u32::MAX - 1] {
        let mut hud = live_on(800, 192);
        let mut events = hud.events.stream();
        show(&mut hud, review_state());
        hud.windows.server_time = Some(presented);
        redraw(&mut hud, 144);
        let layout = hud.layout.as_ref().unwrap();
        let b = layout.bounds;
        let local = center(layout.confirm.unwrap());
        let click = |time, predates| UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root: (b.x + local.0, b.y + local.1),
            time,
            predates,
        };
        tokio::time::advance(Duration::from_secs(1)).await;
        for stale in [
            click(presented.wrapping_sub(1), false),
            click(presented, true),
            click(presented.wrapping_add(249), false),
        ] {
            hud.windows.inputs.push(stale);
            hud.poll().unwrap();
            assert!(events.next().now_or_never().is_none());
        }
        hud.windows
            .inputs
            .push(click(presented.wrapping_add(250), false));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            confirmation(32, 132)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_confirmation_leaves_confirm_and_cancel_available() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    tokio::time::advance(LAYOUT_SETTLE).await;
    let layout = hud.layout.as_ref().unwrap();
    let UiInput::Click(x, y, _, _) = click(layout.confirm) else {
        unreachable!()
    };
    hud.windows.inputs.extend([
        UiInput::Click(x, y, InputSource::Synthetic, Instant::now()),
        click(layout.confirm),
        click(layout.cancel),
    ]);
    hud.poll().unwrap();
    for verified in [false, true] {
        let OverlayEvent::ConfirmClicked(click) =
            events.next().now_or_never().unwrap().unwrap().unwrap()
        else {
            panic!("expected confirmation")
        };
        assert_eq!(click.verified_origin, verified);
    }
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[tokio::test(start_paused = true)]
async fn changed_presentation_rearms_confirm_but_repainting_same_review_does_not() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    tokio::time::advance(LAYOUT_SETTLE).await;
    let mut state = review_state();
    let PillState::Reviewing(prompt) = &mut state else {
        unreachable!()
    };
    prompt.presentation_id = 133;
    show(&mut hud, state.clone());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    tokio::time::advance(LAYOUT_SETTLE).await;
    show(&mut hud, state);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 133)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn queued_editor_click_cannot_cancel_a_new_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let old = hud.layout.as_ref().unwrap();
    let edit = center(old.editor.unwrap());
    let old_root = (old.bounds.x + edit.0, old.bounds.y + edit.1);
    hud.windows.server_time = Some(700);
    show(&mut hud, review_state());
    let current = hud.layout.as_ref().unwrap();
    let local = center(current.cancel.unwrap());
    let root = (current.bounds.x + local.0, current.bounds.y + local.1);
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local: edit,
        root: old_root,
        time: 699,
        predates: true,
    });
    tokio::time::advance(Duration::from_secs(1)).await;
    for (time, predates) in [(699, false), (700, true)] {
        hud.windows.inputs.push(UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root,
            time,
            predates,
        });
        hud.poll().unwrap();
        assert!(events.next().now_or_never().is_none());
    }
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time: 701,
        predates: false,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[test]
fn failed_redock_keeps_the_visible_stop_active() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    hud.windows.fail_draw = true;
    hud.windows.inputs.push(UiInput::Redraw);
    assert!(hud.poll().is_err());
    hud.windows.inputs.push(stop);
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn redraw_does_not_reopen_a_dismissed_editor() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = live_hud();
        let mut events = hud.events.stream();
        show(&mut hud, PillState::Editing);
        hud.windows.inputs = vec![exit, UiInput::Redraw];
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(!hud.desired_editing && !hud.focused_editing && !hud.windows.editing);
        assert_eq!(hud.windows.focus_calls, 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn stale_editor_click_does_not_resume_newly_paused_session() {
    for state in [PillState::Running, PillState::Ready] {
        let mut hud = live_on(1920, 96);
        hud.windows.dock.as_mut().unwrap().height = 1080;
        let mut events = hud.events.stream();
        hud.windows.server_time = Some(100);
        show(&mut hud, state);
        let local = center(hud.layout.as_ref().unwrap().editor.unwrap());
        let old = hud.layout.as_ref().unwrap();
        assert!(old.editor.unwrap().contains(local.0, local.1));
        let root = (old.bounds.x + local.0, old.bounds.y + local.1);
        hud.windows.server_time = Some(200);
        show(&mut hud, PillState::Paused);
        let press = |time| UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root,
            time,
            predates: false,
        };
        hud.windows.inputs.push(press(150));
        hud.poll().unwrap();
        assert!(events.next().now_or_never().is_none());
        hud.windows.inputs.push(press(201));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::ResumeClicked
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn consecutive_presentations_preserve_displaced_stop_until_drained() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let old = hud.layout.as_ref().unwrap().bounds;
    let stop = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dock.as_mut().unwrap().width = 1280;
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Running);
    hud.windows.server_time = Some(300);
    show(&mut hud, review_state());
    let new = hud.layout.as_ref().unwrap().bounds;
    let confirm = center(hud.layout.as_ref().unwrap().confirm.unwrap());
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs = vec![
        UiInput::RootClick {
            source: InputSource::Physical,
            local: confirm,
            root: (new.x + confirm.0, new.y + confirm.1),
            time: 250,
            predates: true,
        },
        UiInput::RootClick {
            source: InputSource::Physical,
            local: stop,
            root: (old.x + stop.0, old.y + stop.1),
            time: 199,
            predates: true,
        },
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert!(hud.prior_stops.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn two_displaced_docks_do_not_turn_intervening_editor_click_into_stop() {
    let mut hud = live_on(1280, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let first = hud.layout.as_ref().unwrap();
    let stop = center(first.stop.unwrap());
    let offset = stop.0 - center(first.editor.unwrap()).0;
    assert!(first.stop.unwrap().contains(stop.0, stop.1));
    let root = (first.bounds.x + stop.0, first.bounds.y + stop.1);

    hud.windows.dock.as_mut().unwrap().x = offset;
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Running);
    let middle = hud.layout.as_ref().unwrap();
    let middle_bounds = middle.bounds;
    let middle_editor = middle.editor.unwrap();
    let editor = (root.0 - middle_bounds.x, root.1 - middle_bounds.y);
    assert!(middle_editor.contains(editor.0, editor.1));

    hud.windows.dock.as_mut().unwrap().x = 4;
    hud.windows.server_time = Some(300);
    show(&mut hud, PillState::Running);
    let last = hud.layout.as_ref().unwrap();
    let current_stop_root = (last.bounds.x + stop.0, last.bounds.y + stop.1);
    let overlap_editor = (
        current_stop_root.0 - middle_bounds.x,
        current_stop_root.1 - middle_bounds.y,
    );
    assert!(middle_editor.contains(overlap_editor.0, overlap_editor.1));

    let press = |local, root, time| UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time,
        predates: true,
    };
    hud.windows.inputs.push(press(editor, root, 250));
    hud.windows
        .inputs
        .push(press(overlap_editor, current_stop_root, 250));
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());

    hud.windows.inputs.push(press(stop, root, 199));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn stationary_stop_survives_review_id_change_before_new_marker() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, review_state());

    let mut next = review_state();
    let PillState::Reviewing(prompt) = &mut next else {
        unreachable!()
    };
    prompt.review_id = 33;
    hud.windows.server_time = Some(200);
    show(&mut hud, next);

    let layout = hud.layout.as_ref().unwrap();
    let b = layout.bounds;
    let confirm = layout.confirm.unwrap();
    let confirm_local = (
        confirm.x + confirm.width as i32 / 2,
        confirm.y + confirm.height as i32 / 2,
    );
    let stop = layout.stop.unwrap();
    let stop_local = (
        stop.x + stop.width as i32 / 2,
        stop.y + stop.height as i32 / 2,
    );
    let root = |p: (i32, i32)| (b.x + p.0, b.y + p.1);

    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs = vec![
        UiInput::RootClick {
            source: InputSource::Physical,
            local: confirm_local,
            root: root(confirm_local),
            time: 199,
            predates: true,
        },
        UiInput::RootClick {
            source: InputSource::Physical,
            local: stop_local,
            root: root(stop_local),
            time: 199,
            predates: true,
        },
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert!(hud.prior_stops.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn stationary_stop_click_after_dpi_redock_but_before_marker_still_stops() {
    let mut hud = live_on(1920, 96);
    hud.windows.dock.as_mut().unwrap().height = 1080;
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let old_stop = hud.layout.as_ref().unwrap().stop.unwrap();
    let old_bounds = hud.layout.as_ref().unwrap().bounds;
    let stop_screen = (
        old_bounds.x + old_stop.x + old_stop.width as i32 / 2,
        old_bounds.y + old_stop.y + old_stop.height as i32 / 2,
    );

    hud.windows.dpi = Some(108);
    hud.windows.server_time = Some(200);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();

    let new_bounds = hud.layout.as_ref().unwrap().bounds;
    let new_local = (stop_screen.0 - new_bounds.x, stop_screen.1 - new_bounds.y);
    assert!(
        hud.layout
            .as_ref()
            .unwrap()
            .stop
            .unwrap()
            .contains(new_local.0, new_local.1)
    );
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local: new_local,
        root: stop_screen,
        time: 199,
        predates: true,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn trusted_drag_tracks_dpi_without_scaling_screen_coordinates() {
    let mut hud = live_hud();
    hud.windows.dock = Some(Rect {
        width: 1024,
        ..SCREEN
    });
    let PillState::Reviewing(prompt) = review_state() else {
        unreachable!()
    };
    let context = HudContext {
        presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            prompt: prompt.clone(),
            preview: Some(ConfirmPreview::drag((-300, 220), (-120, 220))),
        }),
        ..Default::default()
    };
    let mut review = scene(PillState::Reviewing(prompt));
    review.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -220,
            y: 60,
            width: 40,
            height: 40,
        },
    });
    hud.request(Command::Present(0, review, Some(context)))
        .unwrap();
    for scale in [1, 2] {
        if scale == 2 {
            hud.windows.dpi = Some(192);
            hud.windows.inputs.push(UiInput::Redraw);
            hud.poll().unwrap();
        }
        let canvas = hud.windows.canvas.as_ref().unwrap();
        for (x, y) in [
            (100, 220),
            (200 - 14 * scale, 220 + 8 * scale),
            (200 + 21 * scale, 220),
        ] {
            assert_eq!(canvas.pixel(x, y).unwrap().red(), 217);
        }
        assert_eq!(canvas.pixel(100, 80).unwrap().alpha(), 0);
    }
    hud.shared.minimum_generation.store(1, Ordering::Release);
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn agent_permission_requires_a_settled_physical_click_and_exclusive_ticket() {
    use crate::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    let (overlay, mut hud, rx) = queued_hud();
    hud.windows.dock = Some(Rect {
        width: 1600,
        ..SCREEN
    });
    hud.windows.dpi = Some(192);
    let mut events = overlay.events();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 91,
        uplink_name: "codex".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "request".into(),
            title: "Run tests".into(),
            allow: Some("run-1".into()),
            allow_once: Some("run-1".into()),
            reject_once: Some("deny-1".into()),
        },
    };
    for fail in [true, false] {
        hud.windows.fail_draw = fail;
        let mut pending = overlay.present_trusted(
            scene(PillState::Running),
            HudContext::default(),
            card.clone(),
        );
        assert!(pending.as_mut().now_or_never().is_none());
        let (cmd, ack) = rx.try_recv().unwrap();
        ack(hud.request(cmd));
        if fail {
            assert!(matches!(pending.await, Err(OverlayError::Backend(_))));
            assert!(overlay.active_trusted().is_none() && !hud.windows.visible);
        } else {
            pending.await.unwrap();
        }
    }
    assert_eq!(overlay.active_trusted(), Some(card));
    for dry in [true, false] {
        assert!(exclusive_request(&overlay, dry).await.is_err());
    }
    let layout = hud.layout.as_ref().unwrap();
    let allow = layout.confirm.unwrap();
    let deny = layout.cancel.unwrap();
    assert_eq!(allow.height, 72);
    assert!(layout.editor.is_none());
    let stale = click(Some(allow));
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs.extend([
        stale,
        UiInput::Click(
            allow.x + 10,
            allow.y + 10,
            InputSource::Synthetic,
            Instant::now(),
        ),
        UiInput::Click(
            deny.x + 10,
            deny.y + 10,
            InputSource::Synthetic,
            Instant::now(),
        ),
    ]);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    for (button, decision) in [
        (
            allow,
            AgentPermissionDecision::AllowOnce {
                option_id: "run-1".into(),
            },
        ),
        (
            deny,
            AgentPermissionDecision::RejectOnce {
                option_id: "deny-1".into(),
            },
        ),
    ] {
        hud.windows.inputs.push(click(Some(button)));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::AgentPermissionDecided {
                presentation_id: 91,
                decision
            }
        );
    }
    let mut dismiss = overlay.present(scene(PillState::Ready));
    assert!(dismiss.as_mut().now_or_never().is_none());
    let (cmd, ack) = rx.try_recv().unwrap();
    ack(hud.request(cmd));
    dismiss.await.unwrap();
    assert!(overlay.active_trusted().is_none());
    assert!(hud.layout.as_ref().unwrap().confirm.is_none());
    assert!(exclusive_request(&overlay, false).now_or_never().is_none());
}

#[test]
fn canvas_reset_forces_retained_reupload_even_with_equal_workspace() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut s = scene(PillState::Ready);
    s.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -300,
            y: 20,
            width: 80,
            height: 40,
        },
    });
    hud.present(s.clone(), true).unwrap();
    let initial_uploads = hud.windows.canvas_updates;
    assert_eq!(initial_uploads, 1);
    hud.present(s.clone(), false).unwrap();
    assert_eq!(hud.windows.canvas_updates, initial_uploads);
    hud.windows.canvas_reset = true;
    hud.present(s, false).unwrap();
    assert_eq!(hud.windows.canvas_updates, initial_uploads + 1);
}

#[test]
fn synthetic_click_does_not_open_companion_quick_panel() {
    let mut hud = Hud::with_options(
        TestSurfaces::default(),
        Events::default(),
        HudOptions {
            style: HudStyle::Companion,
            ..Default::default()
        },
        Shared::default(),
    );
    hud.present_context(scene(PillState::Ready), Some(HudContext::default()))
        .unwrap();
    assert!(hud.chrome.compact && !hud.chrome.open);
    let layout = hud.layout.as_ref().unwrap().clone();
    let box_rect = hud.chrome.input(&layout).unwrap();
    let local = (
        box_rect.x + box_rect.width as i32 / 2,
        box_rect.y + box_rect.height as i32 / 2,
    );
    let root = (layout.bounds.x + local.0, layout.bounds.y + local.1);

    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Synthetic,
        local,
        root,
        time: 100,
        predates: false,
    });
    hud.poll().unwrap();
    assert!(!hud.chrome.open);

    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time: 101,
        predates: false,
    });
    hud.poll().unwrap();
    assert!(hud.chrome.open);
}

#[tokio::test(start_paused = true)]
async fn listening_replay_preserves_ordinals_across_refresh_then_restores_guide() {
    use crate::telemetry::history::*;
    let mut hud = live_hud();
    let mut scene = scene(PillState::Listening);
    scene.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -260,
            y: 330,
            width: 40,
            height: 40,
        },
    });
    let refresh = || Command::Present(0, scene.clone(), Some(HudContext::default()));
    hud.request(refresh()).unwrap();
    let step = HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Click,
        descriptor: HistoryDescriptor::Point([0.2, 0.5].try_into().unwrap()),
        display_ref: 0,
        offset_ms: 0,
        disposition: HistoryDisposition::Planned,
        confirmed: false,
        dry_run: true,
    };
    let wait = HistoryStep {
        action: HistoryAction::Wait,
        descriptor: HistoryDescriptor::NonSpatial,
        ..step
    };
    for invalid in [
        wait,
        HistoryStep {
            display_ref: 5,
            ..step
        },
    ] {
        assert!(
            hud.request(Command::Replay(vec![invalid].try_into().unwrap()))
                .is_err()
        );
    }
    let next = HistoryStep {
        descriptor: HistoryDescriptor::Point([0.8, 0.5].try_into().unwrap()),
        ..step
    };
    hud.request(Command::Replay(vec![step, wait, next].try_into().unwrap()))
        .unwrap();
    let guide = |h: &Hud<TestSurfaces>| {
        h.windows
            .canvas
            .as_ref()
            .unwrap()
            .pixel(60, 350)
            .unwrap()
            .alpha()
            != 0
    };
    assert!(!guide(&hud));
    tokio::time::advance(Duration::from_millis(900)).await;
    hud.request(refresh()).unwrap();
    hud.request(Command::Locale(Locale::Es)).unwrap();
    tokio::time::advance(Duration::from_millis(450)).await;
    hud.poll().unwrap();
    let mut cues = Cues::default();
    assert!(
        hud.replay
            .as_ref()
            .unwrap()
            .paint(Instant::now(), &mut cues)
    );
    assert_eq!(cues.badges, vec![((-256, 240), 1), ((-65, 240), 3)]);
    assert!(!guide(&hud));
    tokio::time::advance(Duration::from_millis(250)).await;
    hud.poll().unwrap();
    assert!(hud.replay.is_none() && guide(&hud));
}

#[tokio::test(start_paused = true)]
async fn selected_output_docks_inside_its_own_work_area_and_replay_skips_monitor_gaps() {
    use crate::{desktop::MonitorInfo, telemetry::history::*};
    let mut h = live_hud();
    let left = Rect {
        x: -320,
        y: 0,
        width: 120,
        height: 480,
    };
    let right = Rect {
        x: -160,
        y: 0,
        width: 160,
        height: 480,
    };
    h.windows.monitors = vec![
        MonitorInfo {
            id: "primary".into(),
            primary: true,
            bounds: right,
            work_area: None,
            scale_factor: 1.0,
        },
        MonitorInfo {
            id: "left".into(),
            primary: false,
            bounds: left,
            work_area: Some(Rect {
                x: -360,
                y: 30,
                width: 230,
                height: 405,
            }),
            scale_factor: 1.5,
        },
    ];
    h.options.monitor_id = Some("left".into());
    show(&mut h, PillState::Listening);
    let layout = h.layout.as_ref().unwrap();
    assert_eq!(
        layout.host,
        Rect {
            y: 30,
            height: 405,
            ..left
        }
    );
    assert_eq!(layout.bounds.y, 48);
    assert_eq!(h.dock_id, "left");
    let pos = |x, y| {
        let p = NormPoint::from_pixel(SCREEN, x, y).unwrap();
        HistoryPoint::try_from([p.x, p.y]).unwrap()
    };
    let step = HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Drag,
        descriptor: HistoryDescriptor::Vector {
            from: pos(-270, 220),
            to: pos(-40, 220),
        },
        display_ref: 1,
        offset_ms: 0,
        disposition: HistoryDisposition::Executed,
        confirmed: true,
        dry_run: false,
    };
    let point = HistoryStep {
        action: HistoryAction::Move,
        descriptor: HistoryDescriptor::Point([0.5, 0.5].try_into().unwrap()),
        display_ref: 0,
        ..step
    };
    h.request(Command::Replay(vec![step, point].try_into().unwrap()))
        .unwrap();
    tokio::time::advance(Duration::from_millis(500)).await;
    h.poll().unwrap();
    let image = h.windows.canvas.as_ref().unwrap();
    assert!(image.pixel(75, 220).unwrap().blue() > 100);
    assert!(image.pixel(220, 220).unwrap().blue() > 100);
    assert_eq!(image.pixel(140, 220).unwrap().alpha(), 0);
    tokio::time::advance(Duration::from_millis(300)).await;
    let mut cues = Cues::default();
    assert!(h.replay.as_ref().unwrap().paint(Instant::now(), &mut cues));
    assert_eq!(cues.badges, vec![((-40, 220), 1), ((-260, 240), 2)]);
    assert_eq!(cues.paths.len(), 1);
    h.windows.monitors.pop();
    h.windows.inputs.push(UiInput::Redraw);
    h.poll().unwrap();
    assert_eq!(h.dock_id, "primary");
    assert!(h.replay.is_none());
    assert_eq!(h.options.monitor_id.as_deref(), Some("left"));
}

#[tokio::test(start_paused = true)]
async fn a_long_request_scrolls_without_moving_actions_or_the_uplink_name() {
    use crate::daemon::{AgentPermissionRequest, JobRef};
    let mut h = live_hud();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 1,
        uplink_name: "Studio".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "1".into(),
            title: format!("{}{}", "Check settings ".repeat(95), "Final line"),
            allow: Some("one".into()),
            allow_once: Some("one".into()),
            reject_once: None,
        },
    };
    h.present_context(
        scene(PillState::Running),
        Some(HudContext {
            presentation: HudPresentation::Trusted(card),
            ..Default::default()
        }),
    )
    .unwrap();
    let before = h.pill.clone().unwrap();
    let l = h.layout.as_ref().unwrap();
    assert_eq!(l.card.as_ref().unwrap().title, "ACP Studio");
    let controls = (l.stop, l.confirm, l.cancel);
    h.windows.inputs.push(UiInput::CardScroll(100));
    h.poll().unwrap();
    let after = h.pill.as_ref().unwrap();
    let l = h.layout.as_ref().unwrap();
    assert_eq!(controls, (l.stop, l.confirm, l.cancel));
    let rows = |p: &Pixmap, start: usize, end: usize| p.pixels()[start * 320..end * 320].to_vec();
    assert!(rows(&before, 0, 48) == rows(after, 0, 48));
    assert!(rows(&before, 60, 300) != rows(after, 60, 300));
    assert!(rows(&before, 430, 480) == rows(after, 430, 480));
}

fn alpha_near(pixmap: &Pixmap, x: i32, y: i32, radius: i32) -> bool {
    let x0 = (x - radius).max(0) as u32;
    let y0 = (y - radius).max(0) as u32;
    let x1 = ((x + radius) as u32).min(pixmap.width().saturating_sub(1));
    let y1 = ((y + radius) as u32).min(pixmap.height().saturating_sub(1));
    (y0..=y1).any(|yy| {
        (x0..=x1).any(|xx| pixmap.pixel(xx, yy).is_some_and(|pixel| pixel.alpha() > 0))
    })
}

fn history_point(x: f64, y: f64, offset_ms: u64) -> crate::telemetry::history::HistoryStep {
    use crate::telemetry::history::{
        HistoryAction, HistoryDescriptor, HistoryDisposition, HistoryVersion,
    };
    crate::telemetry::history::HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Click,
        descriptor: HistoryDescriptor::Point([x, y].try_into().expect("point")),
        display_ref: 0,
        offset_ms,
        disposition: HistoryDisposition::Executed,
        confirmed: true,
        dry_run: false,
    }
}

#[derive(Default)]
struct SharedSurfaceState {
    workspace: Option<Rect>,
    canvas: Option<Pixmap>,
    uploads: usize,
    fail_draw: bool,
    visible: bool,
    editing: bool,
    targets: Vec<(i32, i32)>,
    seen: Vec<bool>,
    draw_delay: Duration,
    capture_excluded: bool,
    damage_log: Vec<Option<Vec<Rect>>>,
    last_pill_bounds: Option<Rect>,
    on_draw_enter: Option<Arc<dyn Fn(FaceKind, Rect) + Send + Sync>>,
}

#[derive(Clone)]
struct SharedSurface {
    state: Arc<Mutex<SharedSurfaceState>>,
    transient: bool,
    monitors: Vec<crate::desktop::MonitorInfo>,
}

impl SharedSurface {
    fn new(transient: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(SharedSurfaceState {
                workspace: Some(SCREEN),
                ..Default::default()
            })),
            transient,
            monitors: vec![crate::desktop::MonitorInfo {
                id: "shared".into(),
                bounds: SCREEN,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }],
        }
    }

    fn with_monitor(mut self, bounds: Rect) -> Self {
        self.state.lock().unwrap().workspace = Some(bounds);
        self.monitors = vec![crate::desktop::MonitorInfo {
            id: "shared".into(),
            bounds,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }];
        self
    }

    fn with_draw_delay(self, delay: Duration) -> Self {
        self.state.lock().unwrap().draw_delay = delay;
        self
    }

    fn with_capture_excluded(self, excluded: bool) -> Self {
        self.state.lock().unwrap().capture_excluded = excluded;
        self
    }

    fn set_capture_excluded(&self, excluded: bool) {
        self.state.lock().unwrap().capture_excluded = excluded;
    }

    fn visible(&self) -> bool {
        self.state.lock().unwrap().visible
    }

    fn uploads(&self) -> usize {
        self.state.lock().unwrap().uploads
    }

    fn damage_log(&self) -> Vec<Option<Vec<Rect>>> {
        self.state.lock().unwrap().damage_log.clone()
    }

    fn set_targets(&self, targets: Vec<(i32, i32)>) {
        let mut state = self.state.lock().unwrap();
        state.targets = targets;
        state.seen = vec![false; state.targets.len()];
    }

    fn reset_seen(&self) {
        let mut state = self.state.lock().unwrap();
        state.seen.fill(false);
    }

    fn seen(&self) -> Vec<bool> {
        self.state.lock().unwrap().seen.clone()
    }

    fn canvas_snapshot(&self) -> Option<Pixmap> {
        self.state.lock().unwrap().canvas.clone()
    }

    fn fail_next_draw(&self) {
        self.state.lock().unwrap().fail_draw = true;
    }

    fn set_on_draw_enter(&self, hook: Option<Arc<dyn Fn(FaceKind, Rect) + Send + Sync>>) {
        self.state.lock().unwrap().on_draw_enter = hook;
    }

    fn last_pill_bounds(&self) -> Option<Rect> {
        self.state.lock().unwrap().last_pill_bounds
    }
}

impl Surfaces for SharedSurface {
    fn poll_interval(&self) -> Option<Duration> {
        None
    }
    fn supports_partial_canvas_updates(&self) -> bool {
        true
    }
    fn supports_transient_canvas(&self) -> bool {
        self.transient
    }
    fn supports_confirmation(&self) -> bool {
        true
    }
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(self.state.lock().unwrap().capture_excluded)
    }
    fn live_capture_exclusion_probe(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        let state = Arc::clone(&self.state);
        Some(Arc::new(move || state.lock().unwrap().capture_excluded))
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        Ok(self.monitors.clone())
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(self.state.lock().unwrap().workspace.unwrap_or(SCREEN))
    }
    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        let (delay, hook) = {
            let state = self.state.lock().unwrap();
            (state.draw_delay, state.on_draw_enter.clone())
        };
        if let Some(hook) = hook {
            hook(update.face, update.pill_bounds);
        }
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut state = self.state.lock().unwrap();
        if std::mem::take(&mut state.fail_draw) {
            return Err(OverlayError::Backend("injected draw failure".into()));
        }
        state.uploads += 1;
        state.last_pill_bounds = Some(update.pill_bounds);
        state.damage_log.push(update.damage.map(|d| d.to_vec()));
        if let Some(canvas) = update.canvas {
            for index in 0..state.targets.len() {
                let (x, y) = state.targets[index];
                if alpha_near(canvas, x, y, 10) {
                    state.seen[index] = true;
                }
            }
            state.canvas = Some(canvas.clone());
        }
        Ok(())
    }
    fn draw(&mut self, _: Option<&Pixmap>, _: &Pixmap, _: Rect, _: Rect) -> ResultOf<()> {
        Ok(())
    }
    fn draw_feedback_canvas(
        &mut self,
        canvas: &Pixmap,
        workspace: Rect,
        visible: bool,
        damage: Option<&[Rect]>,
    ) -> ResultOf<()> {
        let delay = self.state.lock().unwrap().draw_delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut state = self.state.lock().unwrap();
        if std::mem::take(&mut state.fail_draw) {
            return Err(OverlayError::Backend("injected draw failure".into()));
        }
        state.uploads += 1;
        state.damage_log.push(damage.map(|d| d.to_vec()));
        state.workspace = Some(workspace);
        state.canvas = Some(canvas.clone());
        state.visible = visible;
        Ok(())
    }
    fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
        self.state.lock().unwrap().visible = visible;
        Ok(())
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
        self.state.lock().unwrap().editing = editing;
        Ok(())
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(Vec::new())
    }
}

#[test]
fn visual_replay_reports_remaining_duration_and_finish() {
    use crate::telemetry::history::HistorySteps;
    let displays = [crate::desktop::MonitorInfo {
        id: "monitor".into(),
        bounds: SCREEN,
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    }];
    let steps: HistorySteps = vec![
        history_point(0.25, 0.25, 0),
        history_point(0.5, 0.5, 10),
        history_point(0.75, 0.75, 20),
    ]
    .try_into()
    .unwrap();
    let started = Instant::now();
    let replay = VisualReplay::new(steps, &displays, SCREEN, started).unwrap();
    assert_eq!(replay.remaining_duration(started), Duration::from_millis(2_400));
    assert!(!replay.is_finished(started));
    let middle = started + Duration::from_millis(1_600);
    assert_eq!(replay.remaining_duration(middle), Duration::from_millis(800));
    assert!(!replay.is_finished(middle));
    let last = started + Duration::from_millis(2_399);
    assert_eq!(replay.remaining_duration(last), Duration::from_millis(1));
    assert!(!replay.is_finished(last));
    let end = started + Duration::from_millis(2_400);
    assert_eq!(replay.remaining_duration(end), Duration::ZERO);
    assert!(replay.is_finished(end));
    assert!(replay.is_finished(end + Duration::from_secs(10)));
}

#[tokio::test]
async fn native_overlay_skydive_canvas_renders_clears_and_reports_failure() {
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    let overlay = NativeOverlay::start(move || Ok(surface), HudOptions::default()).unwrap();
    let mut state = SkydiveCanvasState::new();
    state
        .apply(SkydivePrimitive::Fill {
            origin: (10.0, 10.0),
            size: (40.0, 40.0),
            color: SkydiveColor::rgb(255, 40, 40),
        })
        .unwrap();
    overlay.set_skydive_canvas(state.clone()).await.unwrap();
    {
        let canvas = handle.canvas_snapshot().expect("canvas uploaded");
        assert!(has_marks(&canvas));
        let pixel = canvas.pixel(20, 20).unwrap();
        assert_eq!(
            (pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()),
            (255, 40, 40, 255)
        );
        assert!(overlay.hud_window_bounds().is_some());
    }
    handle.fail_next_draw();
    state
        .apply(SkydivePrimitive::Fill {
            origin: (60.0, 10.0),
            size: (20.0, 20.0),
            color: SkydiveColor::rgb(20, 220, 230),
        })
        .unwrap();
    let error = overlay
        .set_skydive_canvas(state.clone())
        .await
        .expect_err("draw failure must reach caller");
    assert!(matches!(error, OverlayError::Backend(_)));
    overlay.set_skydive_canvas(state).await.unwrap();
    assert!(
        handle
            .canvas_snapshot()
            .unwrap()
            .pixel(70, 20)
            .unwrap()
            .alpha()
            > 0
    );
    overlay.clear_skydive_canvas().await.unwrap();
    let canvas = handle.canvas_snapshot().unwrap();
    assert!(!has_marks(&canvas));
    assert!(canvas.pixels().iter().all(|p| {
        p.red() == 0 && p.green() == 0 && p.blue() == 0
    }));
}

#[tokio::test]
async fn native_overlay_draws_for_skydive_only_while_annotations_are_on() {
    let look = |annotations| divekit_contract::InputFeedbackConfig {
        annotations,
        ..Default::default()
    };
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    let options = HudOptions {
        initial_feedback: Some(look(false)),
        ..HudOptions::default()
    };
    let overlay = NativeOverlay::start(move || Ok(surface), options).unwrap();
    let mut state = SkydiveCanvasState::new();
    state
        .apply(SkydivePrimitive::Fill {
            origin: (10.0, 10.0),
            size: (40.0, 40.0),
            color: SkydiveColor::rgb(255, 40, 40),
        })
        .unwrap();
    let drawn = || {
        let canvas = handle.canvas_snapshot();
        canvas.is_some_and(|canvas| canvas.pixel(20, 20).unwrap().alpha() > 0)
    };
    let until = async |what: &str, ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    assert!(!overlay.draws_annotations());
    let refused = overlay.set_skydive_canvas(state.clone()).await.unwrap_err();
    assert!(matches!(refused, OverlayError::Unavailable(_)), "{refused:?}");
    assert!(!drawn());

    overlay.set_feedback_config(look(true));
    until("annotations on", &|| overlay.draws_annotations()).await;
    overlay.set_skydive_canvas(state).await.unwrap();
    assert!(drawn());

    overlay.set_feedback_config(look(false));
    until("what was drawn is gone", &|| !drawn()).await;
}

#[tokio::test]
async fn native_overlay_dodge_moves_hud_clear_and_never_blocks_on_tiny_screen() {
    let surface = SharedSurface::new(true);
    let overlay = NativeOverlay::start(move || Ok(surface), HudOptions::default()).unwrap();
    overlay
        .set_skydive_canvas(SkydiveCanvasState::new())
        .await
        .unwrap();
    let before = overlay.hud_window_bounds().expect("bounds recorded");
    let target = (
        before.x + before.width as i32 / 2,
        before.y + before.height as i32 / 2,
    );
    overlay.dodge_points(vec![target]).await.unwrap();
    let moved = overlay.hud_window_bounds().expect("moved bounds");
    assert_ne!(moved, before);
    assert!(!StatusCardGuard::with_card(SCREEN, moved).covers_point(target));

    let tiny = Rect {
        x: 0,
        y: 0,
        width: 20,
        height: 20,
    };
    let surface = SharedSurface::new(true).with_monitor(tiny);
    let overlay = NativeOverlay::start(move || Ok(surface), HudOptions::default()).unwrap();
    overlay
        .set_skydive_canvas(SkydiveCanvasState::new())
        .await
        .unwrap();
    let bounds = overlay.hud_window_bounds().expect("tiny bounds");
    let target = (
        bounds.x + bounds.width as i32 / 2,
        bounds.y + bounds.height as i32 / 2,
    );
    overlay
        .dodge_points(vec![target])
        .await
        .expect("tiny screen with no clear corner must log and allow click rather than blocking");
}

#[tokio::test]
async fn native_overlay_waits_for_full_replay_and_wakes_on_cancel() {
    use crate::telemetry::history::HistorySteps;
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    handle.set_targets(vec![(80, 120), (160, 240), (240, 360)]);
    let overlay = NativeOverlay::start(move || Ok(surface), HudOptions::default()).unwrap();
    let steps: HistorySteps = vec![
        history_point(0.25, 0.25, 0),
        history_point(0.5, 0.5, 10),
        history_point(0.75, 0.75, 20),
    ]
    .try_into()
    .unwrap();

    let started = Instant::now();
    overlay.start_visual_replay(steps.clone()).await.unwrap();
    {
        let seen = handle.seen();
        assert!(seen[0], "first step must render on the start frame");
        assert!(!seen[2], "last step must not render on the first frame");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(250), overlay.wait_visual_replay())
            .await
            .is_err(),
        "wait_visual_replay must not complete at the first frame"
    );
    tokio::time::timeout(Duration::from_secs(4), overlay.wait_visual_replay())
        .await
        .expect("replay wait must finish after the last step")
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(2_300),
        "replay wait returned too early: {elapsed:?}"
    );
    let seen = handle.seen();
    assert!(
        seen.iter().all(|&seen| seen),
        "first, middle and last steps must all be uploaded: {seen:?}"
    );
    let canvas = handle.canvas_snapshot().expect("final canvas");
    assert!(!has_marks(&canvas), "the last replay frame must be cleared");

    handle.reset_seen();
    overlay.start_visual_replay(steps).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), overlay.wait_visual_replay())
            .await
            .is_err()
    );
    let cancelled_at = Instant::now();
    overlay.cancel_visual_replay();
    tokio::time::timeout(Duration::from_secs(1), overlay.wait_visual_replay())
        .await
        .expect("cancel must wake the replay waiter")
        .unwrap();
    assert!(cancelled_at.elapsed() < Duration::from_millis(800));
    assert!(!handle.seen()[2], "cancel must stop before the last step");
    let canvas = handle.canvas_snapshot().expect("cancelled canvas");
    assert!(!has_marks(&canvas), "cancel must clear the last frame");
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn h03_h09_h10_unified_native_overlay_renders_feedback_publishes_hub_and_hot_reloads_config() {
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    let mut opts = HudOptions::default();
    opts.feedback_only = true;
    opts.initial_feedback = Some(divekit_contract::InputFeedbackConfig::default());

    let overlay = NativeOverlay::start_with_hub(move || Ok(surface), opts, None).unwrap();
    assert!(
        overlay.hud_window_bounds().is_none(),
        "feedback_only NativeOverlay must not allocate pill/panel bounds"
    );

    // Push real RuntimeEvents and verify real non-transparent canvas pixels on the single SharedSurface canvas.
    overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
        seq: 1,
        ts_ms: 100,
        session_id: "sess-unified".into(),
        monitor_id: Some("mon-right".into()),
        payload: kiki_dive_contract::RuntimeEventPayload::SessionState {
            state: divekit_contract::OverlaySessionState::Working,
            reason: None,
        },
    });
    overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
        seq: 2,
        ts_ms: 110,
        session_id: "sess-unified".into(),
        monitor_id: Some("mon-right".into()),
        payload: kiki_dive_contract::RuntimeEventPayload::PointerButton {
            point: NormPoint { x: 0.5, y: 0.5 },
            button: crate::desktop::MouseButton::Left,
            phase: divekit_contract::PointerButtonPhase::Click,
            count: 1,
        },
    });

    // Wait briefly for worker render tick onto SharedSurface canvas.
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut saw_pixels = false;
    while Instant::now() < deadline {
        if let Some(canvas) = handle.canvas_snapshot()
            && has_marks(&canvas)
        {
            saw_pixels = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_pixels,
        "unified NativeOverlay must render non-transparent HudOverlayEngine pixels onto its single canvas"
    );

    // Hot-reload disabled feedback config directly (H09, no disk read) -> canvas clears cleanly.
    let mut disabled = divekit_contract::InputFeedbackConfig::default();
    disabled.pointer_cursor = false;
    disabled.pointer_trail = false;
    disabled.pointer_clicks = false;
    disabled.pointer_drag = false;
    disabled.pointer_scroll = false;
    disabled.edge_glow = false;
    disabled.keystrokes = false;
    disabled.text_input = false;
    disabled.wait_and_observe = false;
    disabled.annotations = false;
    overlay.set_feedback_config(disabled);
    let clear_deadline = Instant::now() + Duration::from_secs(1);
    let mut cleared = false;
    while Instant::now() < clear_deadline {
        if let Some(canvas) = handle.canvas_snapshot()
            && !has_marks(&canvas)
        {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        cleared,
        "set_feedback_config(enabled=false) must clear canvas immediately without disk reload"
    );
}

#[cfg(feature = "byok")]
#[tokio::test(start_paused = true)]
async fn r2_h03_unified_standalone_hud_never_busy_waits_zero_ns_after_shortcut_idle() {
    // Reproduces exact R2 busy-wait counterexample with real polled Present/Finish futures:
    // Running -> legacy Shortcut + structured Hotkey -> ActionFinished -> Finish(Ready) -> Idle.
    let (overlay, mut hud, rx) = queued_hud();
    let mut present = overlay.present_hud(
        scene(PillState::Running),
        HudContext {
            generation_id: 1,
            command: None,
            presentation: HudPresentation::None,
        },
    );
    present
        .as_mut()
        .now_or_never()
        .expect("normal present_hud must be non-blocking")
        .expect("Present acknowledged");
    while let Ok((cmd, ack)) = rx.try_recv() {
        ack(hud.request(cmd));
    }
    hud.poll().unwrap();
    assert_eq!(
        hud.scene.as_ref().map(|s| s.pill.clone()),
        Some(PillState::Running)
    );

    // Feed BOTH a legacy Shortcut cue and a structured Hotkey runtime event + ActionFinished.
    overlay.feedback(HudCue {
        generation_id: 1,
        seq: 1,
        at: Instant::now(),
        kind: HudCueKind::Shortcut("Ctrl+A".into()),
    });
    overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
        seq: 1,
        ts_ms: 100,
        session_id: "s-r2-h03".into(),
        monitor_id: None,
        payload: kiki_dive_contract::RuntimeEventPayload::Hotkey {
            chord: vec!["Ctrl".into(), "A".into()],
            repeat: 1,
            anchor_norm: None,
            hold_ms: Some(1_000),
            app_name: None,
        },
    });
    hud.poll().unwrap();
    overlay.feedback(HudCue {
        generation_id: 1,
        seq: 2,
        at: Instant::now(),
        kind: HudCueKind::ActionFinished,
    });
    let mut finish = overlay.finish_hud(
        scene(PillState::Ready),
        HudContext {
            generation_id: 1,
            command: None,
            presentation: HudPresentation::None,
        },
    );
    finish
        .as_mut()
        .now_or_never()
        .expect("normal finish_hud must be non-blocking")
        .expect("Finish acknowledged");
    while let Ok((cmd, ack)) = rx.try_recv() {
        ack(hud.request(cmd));
    }
    hud.poll().unwrap();
    assert_eq!(
        hud.scene.as_ref().map(|s| s.pill.clone()),
        Some(PillState::Ready)
    );

    overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
        seq: 2,
        ts_ms: 120,
        session_id: "s-r2-h03".into(),
        monitor_id: None,
        payload: kiki_dive_contract::RuntimeEventPayload::SessionState {
            state: divekit_contract::OverlaySessionState::Idle,
            reason: None,
        },
    });

    // Advance Tokio clock and drive only real `hud.poll()` (no manual scratch render!)
    // past the 1s hold + 350ms fade so the host itself commits the clear frame and enters Idle.
    for _ in 0..70 {
        tokio::time::advance(Duration::from_millis(50)).await;
        hud.poll().unwrap();
    }
    assert!(
        !hud.animation.active(),
        "legacy Animation must stay inactive under unified HudOverlayEngine"
    );
    assert_eq!(
        hud.feedback_engine.next_pacing(),
        cua_hud_overlay::FramePacing::Idle
    );

    // Repeated wait_duration checks MUST NEVER return Some(Duration::ZERO)!
    for _ in 0..4 {
        let wait = hud.wait_duration(Instant::now());
        assert_ne!(
            wait,
            Some(Duration::ZERO),
            "unified standalone HUD must not busy-wait with wait=0ns after engine reaches Idle"
        );
        assert_eq!(wait, hud.windows.poll_interval());
    }
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn r2_h06_retire_generation_clears_feedback_only_canvas_to_zero_pixels() {
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    let mut opts = HudOptions::default();
    opts.feedback_only = true;
    opts.initial_feedback = Some(divekit_contract::InputFeedbackConfig::default());
    let overlay = NativeOverlay::start_with_hub(move || Ok(surface), opts, None).unwrap();

    overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
        seq: 1,
        ts_ms: 100,
        session_id: "s-retire".into(),
        monitor_id: None,
        payload: kiki_dive_contract::RuntimeEventPayload::Hotkey {
            chord: vec!["Ctrl".into(), "N".into()],
            repeat: 1,
            anchor_norm: None,
            hold_ms: None,
            app_name: None,
        },
    });
    let show_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < show_deadline {
        if handle.canvas_snapshot().is_some_and(|c| has_marks(&c)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        handle.canvas_snapshot().is_some_and(|c| has_marks(&c)),
        "expected visible keystroke capsule before retire"
    );

    // Invalidate/retire generation (Takeover / Abort) -> feedback_only canvas MUST clear to 0 px!
    overlay.invalidate_feedback(1);
    let clear_deadline = Instant::now() + Duration::from_secs(1);
    let mut cleared = false;
    while Instant::now() < clear_deadline {
        if handle.canvas_snapshot().is_some_and(|c| !has_marks(&c)) {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        cleared,
        "invalidate_feedback on feedback_only overlay must clear keystroke pixels to 0"
    );
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn preview_borrows_the_canvas_and_gives_it_back() {
    let event = |session: &str, payload| kiki_dive_contract::RuntimeEvent {
        seq: 1,
        ts_ms: 1,
        session_id: session.into(),
        monitor_id: None,
        payload,
    };
    let click = |x, y| kiki_dive_contract::RuntimeEventPayload::PointerMove {
        point: NormPoint { x, y },
        vx: 0.0,
        vy: 0.0,
        semantic: divekit_contract::CursorSemantic::Arrow,
    };
    let surface = SharedSurface::new(true);
    let handle = surface.clone();
    let overlay = NativeOverlay::start_with_hub(
        move || Ok(surface),
        HudOptions {
            feedback_only: true,
            initial_feedback: Some(Default::default()),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Which halves of the canvas have marks.
    let halves = || {
        let canvas = handle.canvas_snapshot()?;
        let middle = canvas.width() / 2;
        let marked = |right: bool| {
            canvas.pixels().iter().enumerate().any(|(index, pixel)| {
                (index as u32 % canvas.width() >= middle) == right && pixel.alpha() > 56
            })
        };
        Some((marked(false), marked(true)))
    };
    let settles_at = async |what: &str, expected: (bool, bool)| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while halves() != Some(expected) {
            assert!(Instant::now() < deadline, "{what}: {:?}", halves());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    overlay.runtime_event(event("task", click(0.2, 0.5)));
    settles_at("the session's pointer", (true, false)).await;

    let look = overlay
        .begin_feedback_preview(Some(divekit_contract::InputFeedbackConfig {
            reduced_motion: true,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert!(!look.pointer_trail, "the look in effect, not the raw setting");
    overlay.runtime_event(event(FEEDBACK_PREVIEW_SESSION, click(0.8, 0.5)));
    settles_at("only the demonstration", (false, true)).await;

    overlay.end_feedback_preview();
    overlay.runtime_event(event(FEEDBACK_PREVIEW_SESSION, click(0.8, 0.5)));
    settles_at("the session's pointer again", (true, false)).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn control_plane_never_blocks_on_150ms_slow_renderer_in_full_hud_and_feedback_only() {
    // Falsifiable decoupling proof: with a 150ms/frame slow renderer, 30 consecutive
    // normal present_hud calls would take >= 4500ms if coupled synchronously, but must
    // return in milliseconds under Latest-Wins mailbox decoupling in BOTH full HUD and
    // feedback_only modes, while present_trusted retains its strict synchronous barrier.
    for feedback_only in [false, true] {
        let surface = SharedSurface::new(true)
            .with_draw_delay(Duration::from_millis(150))
            .with_capture_excluded(true);
        let handle = surface.clone();
        let mut opts = HudOptions::default();
        opts.feedback_only = feedback_only;
        opts.initial_feedback = Some(divekit_contract::InputFeedbackConfig::default());
        let overlay = NativeOverlay::start_with_hub(move || Ok(surface), opts, None).unwrap();

        // Trigger a slow render in flight so the render thread is actively busy.
        overlay.runtime_event(kiki_dive_contract::RuntimeEvent {
            seq: 1,
            ts_ms: 10,
            session_id: "s-slow".into(),
            monitor_id: None,
            payload: kiki_dive_contract::RuntimeEventPayload::PointerButton {
                point: NormPoint { x: 0.5, y: 0.5 },
                button: crate::desktop::MouseButton::Left,
                phase: divekit_contract::PointerButtonPhase::Click,
                count: 1,
            },
        });

        let started = Instant::now();
        for rev in 1u64..=30 {
            let mut s = scene(PillState::Running);
            s.revision = rev;
            overlay
                .present_hud(
                    s,
                    HudContext {
                        generation_id: 1,
                        command: None,
                        presentation: HudPresentation::None,
                    },
                )
                .await
                .expect("normal present_hud must succeed");
        }
        overlay
            .finish_hud(
                scene(PillState::Ready),
                HudContext {
                    generation_id: 1,
                    command: None,
                    presentation: HudPresentation::None,
                },
            )
            .await
            .expect("normal finish_hud must succeed");
        let burst_elapsed = started.elapsed();
        assert!(
            burst_elapsed < Duration::from_millis(80),
            "feedback_only={feedback_only}: 30 present_hud + finish_hud blocked for {burst_elapsed:?} behind 150ms renderer"
        );

        // With CaptureStrategy::Native (WDA_EXCLUDEFROMCAPTURE confirmed), hide/restore
        // must also bypass the slow render queue.
        let hide_started = Instant::now();
        overlay.hide_for_capture().await.unwrap();
        overlay.restore_after_capture().await.unwrap();
        assert!(
            hide_started.elapsed() < Duration::from_millis(50),
            "feedback_only={feedback_only}: hide/restore under Native exclusion blocked for {:?}",
            hide_started.elapsed()
        );

        if !feedback_only {
            // Confirm coalescing: render thread settles to the latest state in far fewer
            // than 30 uploads.
            let settle_deadline = Instant::now() + Duration::from_secs(2);
            while handle.uploads() == 0 && Instant::now() < settle_deadline {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            assert!(
                handle.uploads() >= 1 && handle.uploads() <= 10,
                "expected latest-wins coalescing (<10 uploads for 31 updates), got {}",
                handle.uploads()
            );

            // Strict security barrier: present_trusted MUST wait synchronously for the
            // slow renderer to draw and commit the trusted card.
            let trusted_started = Instant::now();
            let PillState::Reviewing(prompt) = review_state() else {
                unreachable!()
            };
            let uploads_before_trusted = handle.uploads();
            overlay
                .present_trusted(
                    scene(PillState::Reviewing(prompt.clone())),
                    HudContext::default(),
                    TrustedPresentation::DesktopReview {
                        prompt,
                        preview: None,
                    },
                )
                .await
                .expect("present_trusted must succeed");
            let trusted_elapsed = trusted_started.elapsed();
            assert!(
                trusted_elapsed >= Duration::from_millis(120),
                "present_trusted must stay synchronous barrier (>=120ms on 150ms renderer), took {trusted_elapsed:?}"
            );
            assert!(
                handle.uploads() > uploads_before_trusted,
                "trusted presentation must have uploaded before synchronous barrier returns"
            );
            assert!(
                overlay.active_trusted().is_some(),
                "trusted presentation must be committed upon synchronous barrier return"
            );
        }
    }
}

#[cfg(feature = "byok")]
#[test]
fn feedback_only_4k_burst_coalesces_by_frame_pacing_and_uploads_partial_dirty_rects() {
    let screen_4k = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    let surface = SharedSurface::new(true).with_monitor(screen_4k);
    let handle = surface.clone();
    let mut opts = HudOptions::default();
    opts.feedback_only = true;
    opts.initial_feedback = Some(divekit_contract::InputFeedbackConfig {
        refresh_mode: divekit_contract::RefreshMode::Fixed { hz: 60 },
        edge_glow: false,
        ..divekit_contract::InputFeedbackConfig::default()
    });
    let shared = Shared::default();
    let mut hud = Hud::with_options(surface, Events::default(), opts, shared.clone());

    let push_move = |seq: u64, x: f64, y: f64| {
        shared
            .runtime_events
            .lock()
            .unwrap()
            .push_back(kiki_dive_contract::RuntimeEvent {
                seq,
                ts_ms: seq,
                session_id: "s-4k".into(),
                monitor_id: None,
                payload: kiki_dive_contract::RuntimeEventPayload::PointerMove {
                    point: NormPoint { x, y },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: divekit_contract::CursorSemantic::Arrow,
                },
            });
    };

    // Frame 1 at (0.1, 0.1): initial allocation uploads once.
    push_move(1, 0.1, 0.1);
    let t0 = Instant::now();
    hud.step_and_render_feedback_only(t0).unwrap();
    assert_eq!(handle.uploads(), 1);

    // Burst 29 pointer moves within 5ms (< 16.6ms 60Hz interval): MUST coalesce to 0 extra uploads!
    for i in 2..=30 {
        push_move(i, 0.1 + (i as f64) * 0.02, 0.5);
        hud.step_and_render_feedback_only(t0 + Duration::from_micros(i * 150))
            .unwrap();
    }
    assert_eq!(
        handle.uploads(),
        1,
        "burst of 29 events inside one 60Hz interval must coalesce without redrawing"
    );

    // Advance past 60Hz interval (20ms): emits 1 incremental dirty-rect frame covering old + new cursor/pill!
    let t1 = t0 + Duration::from_millis(20);
    hud.step_and_render_feedback_only(t1).unwrap();
    assert_eq!(handle.uploads(), 2);

    let log = handle.damage_log();
    let second_damage = log[1]
        .as_ref()
        .expect("second 4K frame must carry incremental damage rects, not full-screen None");
    assert!(!second_damage.is_empty());
    let dirty_pixels: u64 = second_damage
        .iter()
        .map(|r| u64::from(r.width) * u64::from(r.height))
        .sum();
    let full_4k_pixels = 3840u64 * 2160u64;
    assert!(
        dirty_pixels * 10 < full_4k_pixels,
        "incremental 4K damage ({dirty_pixels} px) must be << 10% of 4K ({full_4k_pixels} px)"
    );

    // Verify no ghost pixels remain at the old (0.1, 0.1) cursor location on the 4K canvas.
    let canvas = handle.canvas_snapshot().expect("4K canvas present");
    let old_x = (0.1 * 3839.0) as i32;
    let old_y = (0.1 * 2159.0) as i32;
    assert!(
        !alpha_near(&canvas, old_x, old_y, 6),
        "old cursor position ({old_x}, {old_y}) must be cleanly cleared by partial rect clear"
    );
}

#[tokio::test]
async fn r1_02_wda_loss_falls_back_to_sync_hide_and_full_hud_reports_diagnostics() {
    let surface = SharedSurface::new(true).with_capture_excluded(true);
    let handle = surface.clone();
    let overlay = NativeOverlay::start_with_hub(
        move || Ok(surface),
        HudOptions::default(),
        None,
    )
    .unwrap();

    // Full HUD mode must initialize hud_diagnostics immediately at startup.
    assert_eq!(
        overlay.hud_diagnostics(),
        Some((1.0, CaptureStrategy::Native)),
        "full HUD mode must report real initial hud_diagnostics"
    );

    overlay.present(scene(PillState::Running)).await.unwrap();
    assert!(handle.visible());

    // While WDA exclusion is live, hide_for_capture takes the non-blocking fast path.
    overlay.hide_for_capture().await.unwrap();
    assert!(handle.visible());
    overlay.restore_after_capture().await.unwrap();
    assert!(handle.visible());

    // Live WDA exclusion drops mid-session: diagnostics reflect Hide immediately, and
    // hide_for_capture MUST fall back to synchronous Hide so HUD is hidden during capture.
    handle.set_capture_excluded(false);
    assert_eq!(
        overlay.hud_diagnostics(),
        Some((1.0, CaptureStrategy::Hide)),
        "live WDA loss must reflect Hide in hud_diagnostics"
    );
    overlay.hide_for_capture().await.unwrap();
    assert!(
        !handle.visible(),
        "HUD must be synchronously hidden when live WDA exclusion is lost"
    );

    // WDA exclusion recovers before static Restore: both Restore and subsequent hide_for_capture
    // must report Native again and take the non-blocking fast path without extra uploads.
    handle.set_capture_excluded(true);
    let uploads_before_restore = handle.uploads();
    overlay.restore_after_capture().await.unwrap();
    assert!(
        handle.visible(),
        "HUD must restore cleanly after synchronous Hide"
    );
    assert_eq!(
        overlay.hud_diagnostics(),
        Some((1.0, CaptureStrategy::Native)),
        "WDA recovery before Restore must sync hud_diagnostics back to Native"
    );

    overlay.hide_for_capture().await.unwrap();
    assert!(
        handle.visible(),
        "recovered WDA must resume non-blocking Native capture fast path"
    );
    assert_eq!(
        overlay.hud_diagnostics(),
        Some((1.0, CaptureStrategy::Native)),
        "Native fast path after recovery must keep hud_diagnostics at Native"
    );
    assert_eq!(handle.uploads(), uploads_before_restore);
    overlay.restore_after_capture().await.unwrap();
    assert!(handle.visible());
}

#[tokio::test]
async fn r1_03_presentation_seq_barrier_cancel_reopen_and_clear_trusted_isolation() {
    // Part 1: Queued synchronous Reviewing card must never overwrite a newer non-blocking
    // Terminated scene even when poll() consumes latest_hud before the queued command runs.
    let (overlay, mut hud, rx) = queued_hud();
    let PillState::Reviewing(prompt) = review_state() else {
        unreachable!()
    };
    let mut queued_review = overlay.present_hud(
        scene(PillState::Reviewing(prompt)),
        HudContext {
            generation_id: 1,
            command: None,
            presentation: HudPresentation::None,
        },
    );
    assert!(queued_review.as_mut().now_or_never().is_none());

    overlay.invalidate_feedback(1);
    overlay
        .present_hud(
            scene(PillState::Terminated),
            HudContext {
                generation_id: 2,
                command: None,
                presentation: HudPresentation::None,
            },
        )
        .await
        .expect("non-blocking Terminated present_hud must succeed");

    // Simulate worker loop: poll() runs before draining queued commands from rx.
    hud.poll().unwrap();
    assert_eq!(hud.scene.as_ref().map(|s| &s.pill), Some(&PillState::Terminated));

    while let Ok((cmd, ack)) = rx.try_recv() {
        ack(hud.request(cmd));
    }
    queued_review.await.unwrap();
    hud.poll().unwrap();
    assert_eq!(
        hud.scene.as_ref().map(|s| &s.pill),
        Some(&PillState::Terminated),
        "stale queued Reviewing command must not overwrite newer Terminated state"
    );
    assert!(overlay.active_trusted().is_none());

    // Part 2: Cancel active trusted card via non-blocking present_hud(Ready), then
    // immediately reopen a new trusted card before any render runs — must NOT fail busy.
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (cmd, ack) = rx.try_recv().unwrap();
    ack(hud.request(cmd));
    first.await.unwrap();
    assert!(overlay.active_trusted().is_some());

    overlay
        .present_hud(scene(PillState::Ready), HudContext::default())
        .await
        .expect("non-blocking cancel must succeed");

    let mut reopen = exclusive_request(&overlay, false);
    assert!(
        reopen.as_mut().now_or_never().is_none(),
        "immediate reopen after cancel must reserve slot instead of returning 'Presentation slot is busy'"
    );
    while let Ok((cmd, ack)) = rx.try_recv() {
        ack(hud.request(cmd));
    }
    reopen.await.unwrap();
    assert!(overlay.active_trusted().is_some());

    // Part 3: Mismatched clear_trusted(wrong_id) must never discard a newer non-blocking
    // latest_hud update.
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (cmd, ack) = rx.try_recv().unwrap();
    ack(hud.request(cmd));
    first.await.unwrap();

    overlay
        .present_hud(scene(PillState::Running), HudContext::default())
        .await
        .unwrap();
    let mut wrong_clear = overlay.clear_trusted(999_999);
    assert!(wrong_clear.as_mut().now_or_never().is_none());
    while let Ok((cmd, ack)) = rx.try_recv() {
        ack(hud.request(cmd));
    }
    wrong_clear.await.unwrap();
    hud.poll().unwrap();
    assert_eq!(
        hud.scene.as_ref().map(|s| &s.pill),
        Some(&PillState::Running),
        "mismatched clear_trusted must preserve concurrent non-blocking latest_hud"
    );
}

#[cfg(feature = "byok")]
#[test]
fn r1_04_4k_shaped_text_damage_clears_to_zero_pixels_and_hidden_dib_has_no_residue() {
    // Part 1: Real 3840x2160 HudOverlayEngine pixel-exact check across short, wide ASCII,
    // annotation label, and Chinese browser step text.
    let mut pm = Pixmap::new(3840, 2160).expect("4K pixmap");
    let count_nonzero = |p: &Pixmap| -> usize {
        p.pixels().iter().filter(|px| px.alpha() > 0).count()
    };

    let cases: Vec<(&str, kiki_dive_contract::RuntimeEventPayload)> = vec![
        (
            "short",
            kiki_dive_contract::RuntimeEventPayload::Text {
                preview: Some("Hello".into()),
                char_count: 5,
                masked: false,
                anchor_norm: None,
                app_name: None,
            },
        ),
        (
            "wide_27",
            kiki_dive_contract::RuntimeEventPayload::Text {
                preview: Some("WWW MMM WWW MMM WWW MMM WWW".into()),
                char_count: 27,
                masked: false,
                anchor_norm: None,
                app_name: None,
            },
        ),
        (
            "annotation_label",
            kiki_dive_contract::RuntimeEventPayload::AnnotationDraw {
                command: serde_json::json!({
                    "kind": "label",
                    "at": { "x": 0.3, "y": 0.3 },
                    "label": "WWW MMM WWW 标注超长标签测试"
                }),
            },
        ),
        (
            "browser_cn",
            kiki_dive_contract::RuntimeEventPayload::BrowserStep {
                op: "navigate".into(),
                summary: "打开目标页面并核验列表状态与按钮位置".into(),
            },
        ),
    ];

    for (name, payload) in cases {
        pm.data_mut().fill(0);
        let mut engine = cua_hud_overlay::HudOverlayEngine::new(divekit_contract::InputFeedbackConfig {
            edge_glow: false,
            reduced_motion: true,
            ..divekit_contract::InputFeedbackConfig::default()
        });
        engine.ingest_event(
            &kiki_dive_contract::RuntimeEvent {
                seq: 1,
                ts_ms: 1,
                session_id: "s-r1-04".into(),
                monitor_id: None,
                payload,
            },
            3840,
            2160,
        );
        let dmg = engine.render_into_with_damage(&mut pm);
        let total = count_nonzero(&pm);
        assert!(total > 0, "case {name}: expected visible pixels");
        let rects = dirty_rects_to_canvas(&dmg.rects);
        clear_pixmap_rects(&mut pm, &rects);
        let remaining = count_nonzero(&pm);
        assert_eq!(
            remaining, 0,
            "case {name}: clearing damage rects {rects:?} left {remaining} residual pixels out of {total}"
        );
    }

    // Part 2: Hidden DIB reuse test (A shown -> Hide -> A retires -> Restore -> distant B shown).
    // Simulates Win32 Layer::draw partial DIB copy + double-hidden early return.
    struct DibReuseSurface {
        workspace: Rect,
        dib: Pixmap,
        visible: bool,
    }
    impl Surfaces for DibReuseSurface {
        fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
            Ok(vec![crate::desktop::MonitorInfo {
                id: "dib".into(),
                bounds: self.workspace,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
        }
        fn workspace(&self) -> ResultOf<Rect> {
            Ok(self.workspace)
        }
        fn draw(
            &mut self,
            _: Option<&Pixmap>,
            _: &Pixmap,
            _: Rect,
            _: Rect,
        ) -> ResultOf<()> {
            Ok(())
        }
        fn draw_feedback_canvas(
            &mut self,
            canvas: &Pixmap,
            _: Rect,
            visible: bool,
            damage: Option<&[Rect]>,
        ) -> ResultOf<()> {
            if !visible && !self.visible {
                // Intentionally mirrors Win32 double-hidden early return (no DIB copy).
                return Ok(());
            }
            let w = self.workspace.width as usize;
            match damage {
                None => self.dib.data_mut().copy_from_slice(canvas.data()),
                Some(rects) => {
                    for r in rects {
                        let x0 = (r.x.max(0) as usize).min(w);
                        let y0 = (r.y.max(0) as usize).min(self.workspace.height as usize);
                        let x1 = ((r.x.max(0) as usize) + r.width as usize).min(w);
                        let y1 = ((r.y.max(0) as usize) + r.height as usize)
                            .min(self.workspace.height as usize);
                        for y in y0..y1 {
                            let row = (y * w + x0) * 4..(y * w + x1) * 4;
                            self.dib.data_mut()[row.clone()].copy_from_slice(&canvas.data()[row]);
                        }
                    }
                }
            }
            self.visible = visible;
            Ok(())
        }
        fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
            self.visible = visible;
            Ok(())
        }
        fn set_editing(&mut self, _: bool) -> ResultOf<()> {
            Ok(())
        }
        fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
            Ok(Vec::new())
        }
    }

    let ws = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    let dib_surface = DibReuseSurface {
        workspace: ws,
        dib: Pixmap::new(1280, 720).unwrap(),
        visible: false,
    };
    let mut opts = HudOptions::default();
    opts.feedback_only = true;
    opts.initial_feedback = Some(divekit_contract::InputFeedbackConfig {
        refresh_mode: divekit_contract::RefreshMode::Fixed { hz: 60 },
        edge_glow: false,
        ..divekit_contract::InputFeedbackConfig::default()
    });
    let shared = Shared::default();
    let mut hud = Hud::with_options(dib_surface, Events::default(), opts, shared.clone());

    let push_click = |seq: u64, x: f64, y: f64| {
        shared
            .runtime_events
            .lock()
            .unwrap()
            .push_back(kiki_dive_contract::RuntimeEvent {
                seq,
                ts_ms: seq,
                session_id: "s-dib".into(),
                monitor_id: None,
                payload: kiki_dive_contract::RuntimeEventPayload::PointerButton {
                    point: NormPoint { x, y },
                    button: crate::desktop::MouseButton::Left,
                    phase: divekit_contract::PointerButtonPhase::Click,
                    count: 1,
                },
            });
    };

    // 1. Show feedback A at top-left (0.1, 0.1).
    let t0 = Instant::now();
    push_click(1, 0.1, 0.1);
    hud.step_and_render_feedback_only(t0).unwrap();
    let ax = (0.1 * 1279.0) as i32;
    let ay = (0.1 * 719.0) as i32;
    assert!(alpha_near(&hud.windows.dib, ax, ay, 16), "DIB must show A");

    // 2. Hide (WDA unavailable), retire A while hidden, then Restore.
    hud.hide().unwrap();
    assert!(!hud.windows.visible);
    shared.minimum_generation.store(2, Ordering::Release);
    hud.session_engine().clear_all();
    hud.restore().unwrap();

    // 3. Distant feedback B at bottom-right (0.85, 0.85) must NOT resurrect stale A pixels.
    let t1 = t0 + Duration::from_millis(50);
    push_click(2, 0.85, 0.85);
    hud.step_and_render_feedback_only(t1).unwrap();
    let bx = (0.85 * 1279.0) as i32;
    let by = (0.85 * 719.0) as i32;
    assert!(alpha_near(&hud.windows.dib, bx, by, 16), "DIB must show B");
    assert!(
        !alpha_near(&hud.windows.dib, ax, ay, 16),
        "stale feedback A pixels must not reappear in reused DIB after Hide->Retire->Restore->B"
    );
}

#[tokio::test]
async fn r1_non_colliding_dodge_fast_path_and_colliding_sync_barrier() {
    let surface = SharedSurface::new(true)
        .with_draw_delay(Duration::from_millis(150))
        .with_capture_excluded(true);
    let overlay = NativeOverlay::start_with_hub(
        move || Ok(surface),
        HudOptions::default(),
        None,
    )
    .unwrap();

    // Establish initial visible card bounds.
    overlay.present(scene(PillState::Ready)).await.unwrap();
    let initial_card = overlay
        .hud_window_bounds()
        .expect("visible HUD card must publish hud_window_bounds");

    // Trigger a slow render in flight on the render thread.
    overlay
        .present_hud(
            scene(PillState::Running),
            HudContext {
                generation_id: 1,
                command: None,
                presentation: HudPresentation::None,
            },
        )
        .await
        .unwrap();

    // Far-away non-colliding target must bypass the 150ms render thread (<50ms).
    let far_point = (initial_card.x + 20, initial_card.y + 450);
    assert!(!dodge::rect_covers_point(
        initial_card,
        dodge::STATUS_CARD_PADDING_PX,
        far_point
    ));
    let far_started = Instant::now();
    overlay.dodge_points(vec![far_point]).await.unwrap();
    let far_elapsed = far_started.elapsed();
    assert!(
        far_elapsed < Duration::from_millis(50),
        "non-colliding dodge_points must not wait on slow renderer (<50ms), took {far_elapsed:?}"
    );

    // Colliding target inside the card MUST still synchronously relocate the card.
    let colliding_point = (
        initial_card.x + (initial_card.width as i32) / 2,
        initial_card.y + (initial_card.height as i32) / 2,
    );
    overlay.dodge_points(vec![colliding_point]).await.unwrap();
    let moved_card = overlay
        .hud_window_bounds()
        .expect("card bounds after dodge");
    assert!(
        !dodge::rect_covers_point(moved_card, dodge::STATUS_CARD_PADDING_PX, colliding_point),
        "colliding dodge_points must move card {moved_card:?} clear of {colliding_point:?}"
    );
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn r2_r1_03_cancel_review_during_slow_trusted_draw_allows_immediate_next_confirmation() {
    use divekit_contract::{
        ClientIdentity, CoexistencePolicy, CoreAction, Envelope, ExecutionMode, GrantOwner,
        InputDomain, MouseButton, NormPoint, OperationMode, Target,
    };
    use crate::control::{ActionPacing, ControlConfig, ResultMsg, SessionState, start_control};
    use crate::desktop::{CaptureRequest, FakeDesktop, MonitorInfo};

    let surface = SharedSurface::new(true)
        .with_draw_delay(Duration::from_millis(150))
        .with_capture_excluded(true);
    let handle = surface.clone();
    let overlay = Arc::new(
        NativeOverlay::start_with_hub(move || Ok(surface), HudOptions::default(), None).unwrap(),
    );
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: SCREEN,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .expect("fake desktop"),
    );
    let config = ControlConfig {
        execution_mode: ExecutionMode::StepConfirm,
        motion_trail: false,
        pacing: ActionPacing::Fast,
        coexistence: CoexistencePolicy {
            operation_mode: OperationMode::Preferred,
            auto_yield: false,
            deadband_px: 6,
        },
        ..ControlConfig::default()
    };
    let models =
        crate::models::routing::build_models(&Default::default()).expect("default local models");
    let control = start_control(config, desktop.clone(), overlay.clone(), None, models)
        .await
        .expect("start control");

    let observation = control
        .observe(CaptureRequest::default())
        .await
        .expect("observe");
    let lease = control
        .acquire_lease(
            ClientIdentity::new("r2-r1-03", GrantOwner::Cli, Some(std::process::id())),
            InputDomain::local_desktop(),
            Some(Duration::from_secs(30)),
        )
        .await
        .expect("lease call")
        .expect("lease granted");

    let (trusted_entered_tx, trusted_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(trusted_entered_tx)));
    handle.set_on_draw_enter(Some(Arc::new(move |face, _| {
        if face == FaceKind::Trusted {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    })));

    let status1 = control.status().await.expect("status1");
    let env1 = Envelope {
        session_id: status1.session_id.clone(),
        generation_id: status1.generation_id,
        scene_revision: status1.scene_revision,
        observation_id: Some(observation.observation_id),
        seq: status1.next_seq,
        command_id: "r2-r1-03-batch-1".into(),
    };
    let click = CoreAction::Batch {
        steps: vec![CoreAction::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }],
    };
    let batch1 = tokio::spawn({
        let control = control.clone();
        let lease = lease.clone();
        let click = click.clone();
        async move { control.submit_core_with_lease(lease, env1, click).await }
    });

    tokio::time::timeout(Duration::from_secs(3), trusted_entered_rx)
        .await
        .expect("first trusted card must enter draw_update")
        .expect("entered channel");

    // Watch for the ordinary Ready (FaceKind::Pill) frame to begin drawing right after
    // the cancelled Trusted frame finishes: at that exact instant (the R2 counterexample
    // window), active_trusted() MUST stay None instead of resurrecting old ID 1.
    let (ready_entered_tx, ready_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = Arc::new(Mutex::new(Some(ready_entered_tx)));
    let (second_entered_tx, second_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let second_tx = Arc::new(Mutex::new(Some(second_entered_tx)));
    handle.set_on_draw_enter(Some(Arc::new(move |face, _| {
        if face == FaceKind::Pill {
            if let Some(tx) = ready_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        } else if face == FaceKind::Trusted {
            if let Some(tx) = second_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    })));

    // Cancel review while the first trusted card is still mid-draw (150ms sleep).
    let review_id1 = control
        .status()
        .await
        .expect("status during review1")
        .review_id
        .expect("first review_id must be active");
    control.cancel_review(review_id1).await.expect("cancel_review");
    let batch1_res = tokio::time::timeout(Duration::from_secs(3), batch1)
        .await
        .expect("batch1 join")
        .expect("batch1 task")
        .expect("batch1 result");
    match batch1_res {
        ResultMsg::Batch(receipt) => {
            assert_eq!(
                receipt.items[0].code.as_deref(),
                Some("confirmation_cancelled"),
                "first batch must be cancelled: {receipt:?}"
            );
        }
        other => panic!("expected cancelled Batch receipt, got {other:?}"),
    }

    // Wait until the receiver has started drawing the ordinary Ready frame (after the first
    // slow Trusted draw returned) — active_trusted() must NEVER resurrect old ID 1.
    tokio::time::timeout(Duration::from_secs(3), ready_entered_rx)
        .await
        .expect("ordinary Ready frame must begin drawing after cancel")
        .expect("ready entered channel");
    assert!(
        overlay.active_trusted().is_none(),
        "cancelled mid-draw trusted card must never write back into active_trusted"
    );

    // Submit the second confirmation batch right while Ready is drawing: it must reach a
    // valid second trusted card and NEVER fail with confirmation_unavailable / Paused.
    let status2 = control.status().await.expect("status2");
    assert_eq!(status2.state, SessionState::Ready);
    let env2 = Envelope {
        session_id: status2.session_id.clone(),
        generation_id: status2.generation_id,
        scene_revision: status2.scene_revision,
        observation_id: Some(observation.observation_id),
        seq: status2.next_seq,
        command_id: "r2-r1-03-batch-2".into(),
    };
    let batch2 = tokio::spawn({
        let control = control.clone();
        let lease = lease.clone();
        async move { control.submit_core_with_lease(lease, env2, click).await }
    });

    tokio::time::timeout(Duration::from_secs(3), second_entered_rx)
        .await
        .expect("second confirmation must reach FaceKind::Trusted draw_update")
        .expect("second entered channel");

    // Wait for second trusted card draw to finish and verify Owner is Reviewing (not Paused).
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(trusted) = overlay.active_trusted() {
            assert!(trusted.presentation_id() >= 2);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "second trusted card never became active"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let status_reviewing = control.status().await.expect("status reviewing");
    assert_eq!(
        status_reviewing.state,
        SessionState::Reviewing,
        "session must stay Reviewing on second confirmation, not Paused"
    );

    let review_id2 = status_reviewing
        .review_id
        .expect("second review_id must be active");
    control.cancel_review(review_id2).await.expect("cleanup cancel");
    let _ = tokio::time::timeout(Duration::from_secs(3), batch2).await;
}

#[tokio::test]
async fn r2_d1_cold_first_frame_far_dodge_is_non_blocking_and_colliding_syncs() {
    // Part 1: Cold start (no prior present(Ready) warm-up) with 150ms slow surface.
    // First non-blocking present_hud(Running) + far point (-310, 470) must return < 50ms.
    let surface = SharedSurface::new(true)
        .with_draw_delay(Duration::from_millis(150))
        .with_capture_excluded(true);
    let overlay =
        NativeOverlay::start_with_hub(move || Ok(surface), HudOptions::default(), None).unwrap();

    assert!(overlay.hud_window_bounds().is_none());
    overlay
        .present_hud(
            scene(PillState::Running),
            HudContext {
                generation_id: 1,
                command: None,
                presentation: HudPresentation::None,
            },
        )
        .await
        .unwrap();

    let far_point = (-310, 470);
    let started = Instant::now();
    overlay.dodge_points(vec![far_point]).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "cold first-frame non-colliding dodge_points must not wait on slow render (<50ms), took {elapsed:?}"
    );

    // Part 2: Fresh cold start where worker has already taken latest_hud and is mid-draw
    // (latest_hud empty, hud_bounds still None): colliding point (-160, 40) MUST wait and dodge.
    let surface2 = SharedSurface::new(true)
        .with_draw_delay(Duration::from_millis(150))
        .with_capture_excluded(true);
    let handle2 = surface2.clone();
    let (draw_entered_tx, draw_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(Some(draw_entered_tx)));
    handle2.set_on_draw_enter(Some(Arc::new(move |_, _| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    })));
    let overlay2 =
        NativeOverlay::start_with_hub(move || Ok(surface2), HudOptions::default(), None).unwrap();

    overlay2
        .present_hud(
            scene(PillState::Running),
            HudContext {
                generation_id: 1,
                command: None,
                presentation: HudPresentation::None,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), draw_entered_rx)
        .await
        .expect("cold draw entered")
        .expect("entered channel");
    assert!(
        overlay2.hud_window_bounds().is_none(),
        "hud_bounds must still be None while first frame is mid-draw"
    );

    let colliding_point = (-160, 40);
    overlay2.dodge_points(vec![colliding_point]).await.unwrap();
    let moved_card = handle2
        .last_pill_bounds()
        .expect("receiver surface must have drawn relocated card");
    assert!(
        !dodge::rect_covers_point(moved_card, dodge::STATUS_CARD_PADDING_PX, colliding_point),
        "cold mid-draw colliding point must synchronously dodge card {moved_card:?} clear of {colliding_point:?}"
    );
}

#[tokio::test]
async fn r2_d2_static_hide_restore_restores_hud_bounds_and_dodges_center_click() {
    let surface = SharedSurface::new(true).with_capture_excluded(false);
    let handle = surface.clone();
    let overlay =
        NativeOverlay::start_with_hub(move || Ok(surface), HudOptions::default(), None).unwrap();

    overlay.present(scene(PillState::Ready)).await.unwrap();
    let initial_card = overlay
        .hud_window_bounds()
        .expect("initial visible card bounds");
    let center = (
        initial_card.x + (initial_card.width as i32) / 2,
        initial_card.y + (initial_card.height as i32) / 2,
    );
    let uploads_before_hide = handle.uploads();

    overlay.hide_for_capture().await.unwrap();
    assert!(!handle.visible());
    assert!(overlay.hud_window_bounds().is_none());

    // Static Restore remaps without repainting, and MUST restore hud_window_bounds.
    overlay.restore_after_capture().await.unwrap();
    assert!(handle.visible());
    assert_eq!(handle.uploads(), uploads_before_hide);
    assert_eq!(
        overlay.hud_window_bounds(),
        Some(initial_card),
        "static Restore must restore hud_window_bounds"
    );

    // Target inside restored card center MUST trigger a real dodge relocation.
    overlay.dodge_points(vec![center]).await.unwrap();
    assert!(
        handle.uploads() > uploads_before_hide,
        "dodge on restored visible card must trigger real move upload"
    );
    let moved_card = handle
        .last_pill_bounds()
        .expect("moved card bounds at receiver");
    assert!(
        !dodge::rect_covers_point(moved_card, dodge::STATUS_CARD_PADDING_PX, center),
        "restored card {moved_card:?} must clear center target {center:?}"
    );
}

#[tokio::test]
async fn r2_d3_companion_inflight_anchor_change_blocks_target_corner_and_dodges() {
    let monitor = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let surface = SharedSurface::new(true)
        .with_monitor(monitor)
        .with_draw_delay(Duration::from_millis(150))
        .with_capture_excluded(true);
    let handle = surface.clone();
    let overlay = NativeOverlay::start_with_hub(
        move || Ok(surface),
        HudOptions {
            style: HudStyle::Companion,
            anchor: HudAnchor::BottomRight,
            ..Default::default()
        },
        None,
    )
    .unwrap();

    // Present live Ready scene in Companion mode at BottomRight (1824, 984, 96, 96).
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_slot = Arc::new(Mutex::new(Some(ready_tx)));
    handle.set_on_draw_enter(Some(Arc::new(move |face, _| {
        if face == FaceKind::Companion {
            if let Some(tx) = ready_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    })));
    overlay
        .present_hud(
            Scene {
                revision: 1,
                bounds: monitor,
                shapes: vec![],
                pill: PillState::Ready,
            },
            HudContext::default(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), ready_rx)
        .await
        .expect("initial companion draw entered")
        .expect("ready channel");
    let deadline = Instant::now() + Duration::from_secs(2);
    let initial_card = loop {
        if let Some(bounds) = overlay.hud_window_bounds() {
            break bounds;
        }
        assert!(Instant::now() < deadline, "companion bounds never published");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        initial_card,
        Rect {
            x: 1824,
            y: 984,
            width: 96,
            height: 96,
        }
    );

    // Move anchor to TopLeft and wait until the new TopLeft frame is mid-draw.
    let (anchor_tx, anchor_rx) = tokio::sync::oneshot::channel::<()>();
    let anchor_slot = Arc::new(Mutex::new(Some(anchor_tx)));
    handle.set_on_draw_enter(Some(Arc::new(move |_, bounds| {
        if bounds.x == 0 && bounds.y == 0 {
            if let Some(tx) = anchor_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    })));
    overlay.set_hud_anchor(HudAnchor::TopLeft);
    tokio::time::timeout(Duration::from_secs(2), anchor_rx)
        .await
        .expect("TopLeft anchor draw entered")
        .expect("anchor channel");

    let uploads_before_dodge = handle.uploads();
    assert_eq!(
        uploads_before_dodge, 1,
        "only the initial BottomRight frame should have completed before the in-flight TopLeft draw"
    );

    // Far point away from both old BottomRight and new TopLeft stays non-blocking (<50ms).
    let far_started = Instant::now();
    overlay.dodge_points(vec![(960, 540)]).await.unwrap();
    assert!(
        far_started.elapsed() < Duration::from_millis(50),
        "point far from both old and new anchors must remain non-blocking"
    );

    // Point (40, 40) inside the in-flight TopLeft destination MUST NOT slip through; it must
    // synchronize through the TopLeft frame and relocate Companion clear of (40, 40) BEFORE
    // returning.
    overlay.dodge_points(vec![(40, 40)]).await.unwrap();
    let uploads_after_dodge = handle.uploads();
    assert!(
        uploads_after_dodge >= uploads_before_dodge + 2,
        "colliding dodge_points must complete both the in-flight TopLeft upload and the dodge relocation before returning (before={uploads_before_dodge}, after={uploads_after_dodge})"
    );
    let immediate_card = handle
        .last_pill_bounds()
        .expect("companion bounds after dodge");
    assert_ne!(
        immediate_card, initial_card,
        "dodge_points must not read back the stale pre-anchor BottomRight bounds {initial_card:?}"
    );
    assert!(
        !dodge::rect_covers_point(immediate_card, dodge::STATUS_CARD_PADDING_PX, (40, 40)),
        "in-flight anchor change to TopLeft must dodge target (40, 40) before return, card at {immediate_card:?}"
    );

    // Drain any remaining worker queue work and verify the settled card stays clear of (40, 40)
    // and never reverts to the stale BottomRight initial position.
    overlay.request(Command::Wake).await.unwrap();
    let settled_card = handle
        .last_pill_bounds()
        .expect("settled companion bounds after queue drain");
    assert_ne!(
        settled_card, initial_card,
        "settled card must reflect the relocated post-anchor corner, not stale {initial_card:?}"
    );
    assert!(
        !dodge::rect_covers_point(settled_card, dodge::STATUS_CARD_PADDING_PX, (40, 40)),
        "after draining all in-flight draws, card {settled_card:?} must remain clear of (40, 40)"
    );
}
