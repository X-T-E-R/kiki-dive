//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use crate::{
    desktop::InputSource,
    i18n::{I18nCatalog, MsgKey},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tiny_skia::Pixmap;
use tokio::sync::{broadcast, oneshot};

use super::{render::Renderer, *};

#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod tests;

mod animation;
use crate::telemetry::history::HistorySteps;
pub(super) use animation::Animation;
pub(super) use animation::Cues;
use animation::{Canvas, FRAME, FeedbackInbox, MotionTrail, VisualReplay};

const LAYOUT_SETTLE: Duration = Duration::from_millis(250);
const SPEECH_EXPANSION: Duration = Duration::from_millis(160);

pub(super) use super::{DrawUpdate, Surfaces};

mod platform;
pub(super) use platform::*;
mod chrome;
use super::panel::QuickPanel;
use crate::{
    config::{HudAnchor, HudStyle, SkinId},
    control::CommandOutcome,
    i18n::Locale,
    tray::TrayAvailability,
};
pub(super) use chrome::Chrome;

#[allow(dead_code)] // Each backend produces a subset of the portable input events.
pub(super) enum UiInput {
    Click(i32, i32, InputSource, Instant),
    RootClick {
        source: InputSource,
        local: (i32, i32),
        root: (i32, i32),
        time: u32,
        predates: bool,
    },
    // Global physical pointer coordinates, local panel coordinates.
    Press(i32, i32),
    Motion(i32, i32),
    Release(i32, i32),
    CancelDrag,
    Leave,
    PillClick(i32, i32),
    PanelClick(i32, i32),
    PanelHover(Option<(i32, i32)>),
    PanelDrag(i32, i32, bool),
    PanelScroll(i32),
    CardScroll(i32),
    TogglePanel,
    Text(String),
    Backspace,
    Enter,
    Escape,
    FocusLost,
    Redraw,
}

#[derive(Clone)]
pub(super) struct Events(broadcast::Sender<Result<OverlayEvent, String>>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Events {
    pub(super) fn send(&self, event: OverlayEvent) {
        let _ = self.0.send(Ok(event));
    }

    pub(super) fn stream(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                let item = match rx.recv().await {
                    Ok(value) => value.map_err(OverlayError::Backend),
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(error) => Err(OverlayError::Backend(error.to_string())),
                };
                Some((item, rx))
            },
        ))
    }
}

enum Command {
    BeginPreview(Box<PreviewRequest>),
    EndPreview,
    Replay(HistorySteps),
    CancelReplay,
    WaitReplay,
    SetSkydiveCanvas(SkydiveCanvasState),
    ClearSkydiveCanvas,
    SetPointerTrail(bool),
    Dodge(Vec<(i32, i32)>),
    ClearTrusted(u64, u64),
    Present(u64, Scene, Option<HudContext>),
    Reserved(u64, PresentationTicket, Scene, HudContext),
    Finish(u64, Scene, HudContext),
    Wake,
    SkinReady,
    TogglePanel,
    Locale(Locale),
    Skin(SkinId),
    Anchor(HudAnchor),
    Style(HudStyle),
    Tray(TrayAvailability),
    Panel(Box<QuickPanel>),
    Outcome(CommandOutcome),
    #[allow(dead_code)]
    ForceHide,
    #[allow(dead_code)]
    ForceRestore,
    Hide,
    Restore,
}

type Reply = Box<dyn FnOnce(ResultOf<()>) + Send>;
type Request = (Command, Reply);

struct PreviewRequest {
    engine: cua_hud_overlay::HudOverlayEngine,
    config: Option<divekit_contract::InputFeedbackConfig>,
    shown: oneshot::Sender<divekit_contract::InputFeedbackConfig>,
}

/// Look changes, applied in order by the HUD thread that owns the engine.
enum FeedbackPatch {
    Config(divekit_contract::InputFeedbackConfig),
    Scene(Option<String>),
    UiPack(Option<cua_hud_overlay::UiPackStyle>),
}

/// Non-blocking latest-wins HUD state transition published by the control plane
/// and consumed asynchronously by the render thread.
enum PendingHudUpdate {
    Present(Scene, HudContext),
    Finish(Scene, HudContext),
}

fn requires_sync_hud_barrier(scene: &Scene, context: &HudContext) -> bool {
    matches!(scene.pill, PillState::Reviewing(_))
        || matches!(context.presentation, HudPresentation::Trusted(_))
}

type ExclusionProbe = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug, Default)]
struct HudGeometry {
    hud_bounds: Option<Rect>,
    dock: Option<(Rect, f32)>,
    style: HudStyle,
    anchor: HudAnchor,
    initial_pill_bounds: Option<Rect>,
    panel_open: bool,
    recording_active: bool,
    cold_present_pending: bool,
    cold_editing: bool,
    pending_layout_changes: u64,
    predicted_transition_bounds: Option<Rect>,
}

impl HudGeometry {
    fn predict_bounds(&self) -> Option<Rect> {
        if self.panel_open {
            return None;
        }
        let (dock, scale) = self.dock?;
        let style = if self.recording_active {
            HudStyle::Pill
        } else {
            self.style
        };
        match style {
            HudStyle::Pill => self.initial_pill_bounds,
            HudStyle::Companion => Some(
                companion::CompanionGeometry::docked(dock, self.anchor, scale, 0.0).surface_bounds,
            ),
            HudStyle::TrayOnly => None,
        }
    }

    fn begin_layout_change(&mut self, predicted: Option<Rect>) {
        let had_pending = self.pending_layout_changes > 0;
        self.pending_layout_changes = self.pending_layout_changes.saturating_add(1);
        self.predicted_transition_bounds = if !had_pending {
            predicted
        } else {
            match (self.predicted_transition_bounds, predicted) {
                (Some(a), Some(b)) => Some(union_rect(a, b)),
                _ => None,
            }
        };
    }
}

#[derive(Clone)]
struct Shared {
    actions: PanelEvents,
    wake_pending: Arc<std::sync::atomic::AtomicBool>,
    worker_alive: Arc<std::sync::atomic::AtomicBool>,
    live_capture_exclusion_probe: Arc<Mutex<Option<ExclusionProbe>>>,
    excluded_hide_balance: Arc<std::sync::atomic::AtomicUsize>,
    presentation_seq: Arc<AtomicU64>,
    latest_scene_seq: Arc<AtomicU64>,
    latest_hud: Arc<Mutex<Option<(u64, PendingHudUpdate)>>>,
    slot: PresentationSlot,
    trusted: Arc<Mutex<Option<TrustedPresentation>>>,
    minimum_generation: Arc<AtomicU64>,
    feedback: Arc<Mutex<FeedbackInbox>>,
    trail: Arc<Mutex<MotionTrail>>,
    runtime_events: Arc<Mutex<std::collections::VecDeque<kiki_dive_contract::RuntimeEvent>>>,
    feedback_patches: Arc<Mutex<Vec<FeedbackPatch>>>,
    annotations_disabled: Arc<std::sync::atomic::AtomicBool>,
    diagnostics: Arc<Mutex<Option<(f32, CaptureStrategy)>>>,
    hud_geometry: Arc<Mutex<HudGeometry>>,
    own_windows: Arc<Mutex<[isize; 3]>>,
}

impl Shared {
    fn next_presentation_seq(&self) -> u64 {
        self.presentation_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn record_scene_seq(&self, seq: u64) {
        self.latest_scene_seq.fetch_max(seq, Ordering::AcqRel);
    }

    fn publish_latest_hud(&self, seq: u64, update: PendingHudUpdate) {
        let mut slot = self.latest_hud.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_none_or(|(prev, _)| *prev < seq) {
            *slot = Some((seq, update));
        }
    }

    fn clear_older_latest_hud(&self, seq: u64) {
        let mut slot = self.latest_hud.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|(prev, _)| *prev < seq) {
            *slot = None;
        }
    }

    fn latest_hud_seq(&self) -> u64 {
        self.latest_hud
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, |(seq, _)| *seq)
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            actions: PanelEvents::default(),
            wake_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            worker_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            live_capture_exclusion_probe: Arc::new(Mutex::new(None)),
            excluded_hide_balance: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            presentation_seq: Arc::new(AtomicU64::new(0)),
            latest_scene_seq: Arc::new(AtomicU64::new(0)),
            latest_hud: Arc::new(Mutex::new(None)),
            slot: PresentationSlot::default(),
            trusted: Arc::new(Mutex::new(None)),
            minimum_generation: Arc::new(AtomicU64::new(0)),
            feedback: Arc::new(Mutex::new(FeedbackInbox::default())),
            trail: Arc::new(Mutex::new(MotionTrail::default())),
            runtime_events: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            feedback_patches: Arc::new(Mutex::new(Vec::new())),
            annotations_disabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            diagnostics: Arc::new(Mutex::new(None)),
            hud_geometry: Arc::new(Mutex::new(HudGeometry::default())),
            own_windows: Arc::new(Mutex::new([0; 3])),
        }
    }
}

fn clear_pixmap_rects(pm: &mut Pixmap, rects: &[Rect]) {
    let width = pm.width() as usize;
    let height = pm.height() as usize;
    if width == 0 || height == 0 {
        return;
    }
    let data = pm.data_mut();
    for rect in rects {
        let x0 = (rect.x.max(0) as usize).min(width);
        let y0 = (rect.y.max(0) as usize).min(height);
        let x1 = x0.saturating_add(rect.width as usize).min(width);
        let y1 = y0.saturating_add(rect.height as usize).min(height);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let row_bytes = (x1 - x0) * 4;
        for y in y0..y1 {
            let offset = (y * width + x0) * 4;
            data[offset..offset + row_bytes].fill(0);
        }
    }
}

fn dirty_rects_to_canvas(rects: &[cua_hud_overlay::DirtyRect]) -> Vec<Rect> {
    rects
        .iter()
        .map(|r| Rect {
            x: r.x as i32,
            y: r.y as i32,
            width: r.width,
            height: r.height,
        })
        .collect()
}

pub struct NativeOverlay {
    requests: Option<Arc<mpsc::Sender<Request>>>,
    shared: Shared,
    events: Events,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    supports_confirmation: bool,
    feedback_only: bool,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> OverlayError {
    OverlayError::Unavailable("overlay thread".into())
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let left = i64::from(a.x).min(i64::from(b.x));
    let top = i64::from(a.y).min(i64::from(b.y));
    let right = (i64::from(a.x) + i64::from(a.width)).max(i64::from(b.x) + i64::from(b.width));
    let bottom = (i64::from(a.y) + i64::from(a.height)).max(i64::from(b.y) + i64::from(b.height));
    let clamp = |value: i64| value.clamp(0, i64::from(u32::MAX)) as u32;
    Rect {
        x: left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width: clamp(right - left),
        height: clamp(bottom - top),
    }
}

fn position_for_anchor(layout: &mut PillLayout, dock: Rect, anchor: HudAnchor, top_offset: u32) {
    let right = dock
        .x
        .saturating_add_unsigned(dock.width.saturating_sub(layout.bounds.width));
    let bottom = dock
        .y
        .saturating_add_unsigned(dock.height.saturating_sub(layout.bounds.height));
    let middle = dock.y.saturating_add_unsigned(
        dock.height.saturating_sub(layout.bounds.height) / 2,
    );
    let room = dock.height.saturating_sub(layout.bounds.height);
    let top = dock.y.saturating_add_unsigned(top_offset.min(room));
    let (x, y) = match anchor {
        HudAnchor::TopLeft => (dock.x, top),
        HudAnchor::TopRight => (right, top),
        HudAnchor::MiddleLeft => (dock.x, middle),
        HudAnchor::MiddleRight => (right, middle),
        HudAnchor::BottomLeft => (dock.x, bottom),
        HudAnchor::BottomRight => (right, bottom),
    };
    layout.bounds.x = x;
    layout.bounds.y = y;
}

fn annotation_base(
    renderer: &mut Renderer,
    skydive: Option<&SkydiveCanvasState>,
    scene: &Scene,
    workspace: Rect,
    presentation: &HudPresentation,
    scale: f32,
) -> ResultOf<Pixmap> {
    let mut base = renderer.annotations(scene, workspace, presentation, scale)?;
    if let Some(state) = skydive {
        let overlay = renderer.render_skydive_canvas_in_workspace(state, workspace)?;
        let paint = tiny_skia::PixmapPaint {
            blend_mode: tiny_skia::BlendMode::SourceOver,
            ..Default::default()
        };
        base.draw_pixmap(
            0,
            0,
            overlay.as_ref(),
            &paint,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    Ok(base)
}

impl NativeOverlay {
    pub fn new() -> ResultOf<Self> {
        Self::with_top_offset(DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(top_offset: u32) -> ResultOf<Self> {
        Self::with_options(HudOptions {
            top_offset,
            scale: None,
            ..Default::default()
        })
    }

    pub fn with_options(options: HudOptions) -> ResultOf<Self> {
        Self::with_options_and_hub(options, None)
    }

    pub fn with_options_and_hub(
        options: HudOptions,
        event_hub: Option<crate::delivery::RuntimeEventHub>,
    ) -> ResultOf<Self> {
        #[cfg(target_os = "windows")]
        if options.feedback_only {
            return Self::start_with_hub(win32::Windows::new_feedback_only, options, event_hub);
        }
        Self::start_with_hub(Windows::new, options, event_hub)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn with_wayland_options(options: HudOptions) -> ResultOf<Self> {
        Self::with_wayland_options_and_hub(options, None)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn with_wayland_options_and_hub(
        options: HudOptions,
        event_hub: Option<crate::delivery::RuntimeEventHub>,
    ) -> ResultOf<Self> {
        Self::start_with_hub(wayland::Windows::new, options, event_hub)
    }

    fn trigger_waker(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn wake(&self) {
        if !self.shared.wake_pending.swap(true, Ordering::AcqRel) {
            self.notify(Command::Wake);
        }
    }

    fn patch_feedback(&self, patch: FeedbackPatch) {
        self.shared
            .feedback_patches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(patch);
        self.wake();
    }

    fn notify(&self, command: Command) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((command, Box::new(|_| {})));
            self.trigger_waker();
        }
    }

    #[cfg(test)]
    fn start<S: Surfaces + 'static>(
        create: impl FnOnce() -> ResultOf<S> + Send + 'static,
        options: HudOptions,
    ) -> ResultOf<Self> {
        Self::start_with_hub(create, options, None)
    }

    fn start_with_hub<S: Surfaces + 'static>(
        create: impl FnOnce() -> ResultOf<S> + Send + 'static,
        options: HudOptions,
        _event_hub: Option<crate::delivery::RuntimeEventHub>,
    ) -> ResultOf<Self> {
        type Startup = (Option<Arc<dyn Fn() + Send + Sync>>, bool);
        let (ready, started) = mpsc::sync_channel::<ResultOf<Startup>>(1);
        let (tx, rx) = mpsc::channel::<Request>();
        let tx = Arc::new(tx);
        let weak = Arc::downgrade(&tx);
        let shared = Shared::default();
        let feedback_only = options.feedback_only;
        let worker_state = shared.clone();
        let events = Events::default();
        let sink = events.clone();
        let worker = thread::Builder::new()
            .name("kiki-dive-overlay".into())
            .spawn(move || {
                let windows = match create() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let waker = windows.waker();
                let supports_confirmation = windows.supports_confirmation();
                let handles = windows.own_window_handles();
                *worker_state
                    .own_windows
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = handles;
                let wake_pending = worker_state.wake_pending.clone();
                let mut hud = Hud::with_options(windows, sink.clone(), options, worker_state);
                if let Err(e) = platform::install(&mut hud.windows, weak.clone(), waker.clone()) {
                    let _ = ready.send(Err(e));
                    return;
                }
                let wake_tx = weak.clone();
                let wake_os = waker.clone();
                hud.windows.set_wake(Arc::new(move || {
                    if !wake_pending.swap(true, Ordering::AcqRel)
                        && let Some(tx) = wake_tx.upgrade()
                    {
                        let _ = tx.send((Command::Wake, Box::new(|_| {})));
                        if let Some(w) = &wake_os {
                            w();
                        }
                    }
                }));
                hud.chrome
                    .start_loader(weak, hud.options.skin.clone(), waker.clone());
                if ready
                    .send(Ok((waker.clone(), supports_confirmation)))
                    .is_err()
                {
                    return;
                }
                let has_waker = waker.is_some();
                let mut waiting = Vec::<Reply>::new();
                loop {
                    let request = match rx.try_recv() {
                        Ok(req) => Ok(req),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            Err(mpsc::RecvTimeoutError::Disconnected)
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            if has_waker {
                                if let Err(e) = hud.windows.wait(hud.wait_duration(Instant::now()))
                                {
                                    let _ = sink.0.send(Err(e.to_string()));
                                    break;
                                }
                                match rx.try_recv() {
                                    Ok(req) => Ok(req),
                                    Err(mpsc::TryRecvError::Empty) => {
                                        Err(mpsc::RecvTimeoutError::Timeout)
                                    }
                                    Err(mpsc::TryRecvError::Disconnected) => {
                                        Err(mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            } else {
                                match hud.wait_duration(Instant::now()) {
                                    Some(timeout) => rx.recv_timeout(timeout),
                                    None => {
                                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            }
                        }
                    };
                    if matches!(&request, Ok((Command::Wake, _))) {
                        hud.shared.wake_pending.store(false, Ordering::Release);
                    }
                    if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                        break;
                    }
                    // Resolve pending clicks against the scene the person saw,
                    // before swapping review IDs or hiding the surfaces.
                    if let Err(e) = hud.poll() {
                        let _ = sink.0.send(Err(e.to_string()));
                        break;
                    }
                    if hud.replay.is_none() && !hud.replay_waiters.is_empty() {
                        hud.complete_replay_waiters();
                    }
                    if let Ok((command, done)) = request {
                        if matches!(command, Command::WaitReplay) {
                            hud.defer_replay_waiter(done);
                        } else {
                            // Standalone callers use present() as a readiness barrier.
                            // Keep polling Stop while replacement controls settle.
                            let standalone = matches!(&command, Command::Present(_, _, None));
                            let result = hud.request(command);
                            if standalone
                                && result.is_ok()
                                && hud.mapped
                                && !hud.layout_settled(Instant::now())
                            {
                                waiting.push(done);
                            } else {
                                done(result);
                            }
                        }
                        if hud.replay.is_none() && !hud.replay_waiters.is_empty() {
                            hud.complete_replay_waiters();
                        }
                    }
                    if !waiting.is_empty() && hud.layout_settled(Instant::now()) {
                        for done in waiting.drain(..) {
                            done(Ok(()));
                        }
                    }
                }
                let _ = hud.windows.set_editing(false);
                hud.shared.worker_alive.store(false, Ordering::Release);
            })
            .map_err(|e| OverlayError::Unavailable(e.to_string()))?;
        let (waker, supports_confirmation) = started.recv().map_err(|_| closed())??;
        Ok(Self {
            requests: Some(tx),
            shared,
            events,
            waker,
            supports_confirmation,
            feedback_only,
            worker: Some(worker),
        })
    }

    fn request(&self, command: Command) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            let (done, ack) = oneshot::channel();
            self.requests
                .as_ref()
                .ok_or_else(closed)?
                .send((
                    command,
                    Box::new(move |result| {
                        let _ = done.send(result);
                    }),
                ))
                .map_err(|_| closed())?;
            self.trigger_waker();
            ack.await.map_err(|_| closed())?
        })
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        self.requests.take();
        self.trigger_waker();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Overlay for NativeOverlay {
    fn set_locale(&self, v: Locale) {
        if self.requests.is_some() {
            self.shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_layout_change(None);
        }
        self.notify(Command::Locale(v))
    }
    fn set_skin(&self, v: SkinId) {
        self.notify(Command::Skin(v))
    }
    fn set_hud_anchor(&self, v: HudAnchor) {
        if self.requests.is_some() {
            let mut g = self
                .shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            g.anchor = v;
            let predicted = g.predict_bounds();
            g.begin_layout_change(predicted);
        }
        self.notify(Command::Anchor(v))
    }
    fn set_hud_style(&self, v: HudStyle) {
        if self.requests.is_some() {
            let mut g = self
                .shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            g.style = v;
            let predicted = g.predict_bounds();
            g.begin_layout_change(predicted);
        }
        self.notify(Command::Style(v))
    }
    fn set_tray_availability(&self, v: TrayAvailability) {
        if self.requests.is_some() {
            self.shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_layout_change(None);
        }
        self.notify(Command::Tray(v))
    }
    fn set_quick_panel(&self, v: QuickPanel) {
        self.notify(Command::Panel(Box::new(v)))
    }
    fn set_companion_outcome(&self, v: CommandOutcome) {
        self.notify(Command::Outcome(v))
    }
    fn panel_actions(&self) -> BoxStream<'static, PanelAction> {
        self.shared.actions.stream()
    }
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.shared.slot
    }

    fn active_trusted(&self) -> Option<TrustedPresentation> {
        self.shared.trusted.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn clear_trusted(&self, presentation_id: u64) -> BoxFuture<'_, ResultOf<()>> {
        let seq = self.shared.next_presentation_seq();
        self.request(Command::ClearTrusted(seq, presentation_id))
    }

    fn supports_confirmation(&self) -> bool {
        self.supports_confirmation
    }

    fn is_visible_surface(&self) -> bool {
        true
    }

    fn toggle_quick_panel(&self) {
        if self.requests.is_some() {
            self.shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_layout_change(None);
        }
        self.notify(Command::TogglePanel);
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, ResultOf<()>> {
        if self.feedback_only {
            self.shared.slot.dismiss(None);
            return Box::pin(std::future::ready(Ok(())));
        }
        let seq = self.shared.next_presentation_seq();
        self.shared.record_scene_seq(seq);
        self.shared.clear_older_latest_hud(seq);
        self.request(Command::Present(seq, scene, None))
    }

    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        ticket: PresentationTicket,
    ) -> BoxFuture<'_, ResultOf<()>> {
        let seq = self.shared.next_presentation_seq();
        self.shared.record_scene_seq(seq);
        self.shared.clear_older_latest_hud(seq);
        self.request(Command::Reserved(seq, ticket, scene, context))
    }

    fn present_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        if self.feedback_only {
            self.shared.slot.dismiss(None);
            return Box::pin(std::future::ready(Ok(())));
        }
        let seq = self.shared.next_presentation_seq();
        if !requires_sync_hud_barrier(&scene, &context) {
            if self.requests.is_none() || !self.shared.worker_alive.load(Ordering::Acquire) {
                return Box::pin(std::future::ready(Err(closed())));
            }
            {
                let mut g = self
                    .shared
                    .hud_geometry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if g.hud_bounds.is_none() {
                    g.cold_present_pending = true;
                    g.cold_editing = matches!(scene.pill, PillState::Editing);
                }
            }
            {
                let mut trusted = self
                    .shared
                    .trusted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *trusted = None;
                self.shared.slot.dismiss(None);
                self.shared.record_scene_seq(seq);
                self.shared
                    .publish_latest_hud(seq, PendingHudUpdate::Present(scene, context));
            }
            self.wake();
            return Box::pin(std::future::ready(Ok(())));
        }
        self.shared.record_scene_seq(seq);
        self.shared.clear_older_latest_hud(seq);
        self.request(Command::Present(seq, scene, Some(context)))
    }
    fn finish_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        if self.feedback_only {
            self.shared.slot.dismiss(None);
            return Box::pin(std::future::ready(Ok(())));
        }
        let seq = self.shared.next_presentation_seq();
        if !requires_sync_hud_barrier(&scene, &context) {
            if self.requests.is_none() || !self.shared.worker_alive.load(Ordering::Acquire) {
                return Box::pin(std::future::ready(Err(closed())));
            }
            {
                let mut g = self
                    .shared
                    .hud_geometry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if g.hud_bounds.is_none() {
                    g.cold_present_pending = true;
                    g.cold_editing = matches!(scene.pill, PillState::Editing);
                }
            }
            {
                let mut trusted = self
                    .shared
                    .trusted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *trusted = None;
                self.shared.slot.dismiss(None);
                self.shared.record_scene_seq(seq);
                self.shared
                    .publish_latest_hud(seq, PendingHudUpdate::Finish(scene, context));
            }
            self.wake();
            return Box::pin(std::future::ready(Ok(())));
        }
        self.shared.record_scene_seq(seq);
        self.shared.clear_older_latest_hud(seq);
        self.request(Command::Finish(seq, scene, context))
    }
    fn invalidate_feedback(&self, generation_id: u64) {
        // Do not wait for a busy inbox or the native presentation thread.
        self.shared
            .minimum_generation
            .fetch_max(generation_id.saturating_add(1), Ordering::Release);
        self.wake();
    }
    fn feedback(&self, cue: HudCue) {
        if cue.generation_id < self.shared.minimum_generation.load(Ordering::Acquire) {
            return;
        }
        if let HudCueKind::Pointer { at } = cue.kind {
            let Ok(mut trail) = self.shared.trail.try_lock() else {
                return;
            };
            trail.push(&cue, at);
            if !trail.has_samples() {
                return;
            }
        } else if matches!(&cue.kind, HudCueKind::Partial(text) if text.trim().is_empty()) {
            // A retraction has no later sample to repair a missed update. Keep
            // it ordered by the same generation and sequence as the transcript.
            self.shared.feedback.lock().unwrap_or_else(|p| p.into_inner()).push(cue);
        } else if let Ok(mut inbox) = self.shared.feedback.try_lock() {
            inbox.push(cue);
        } else {
            return;
        }
        self.wake();
    }
    fn uses_unified_feedback(&self) -> bool {
        true
    }
    fn runtime_event(&self, event: kiki_dive_contract::RuntimeEvent) {
        {
            let mut queue = self
                .shared
                .runtime_events
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if queue.len() >= 256 {
                // Coalesce/drop oldest transient PointerMove first so discrete
                // release/state events are never evicted under burst load.
                if let Some(idx) = queue.iter().position(|e| {
                    matches!(e.payload, kiki_dive_contract::RuntimeEventPayload::PointerMove { .. })
                }) {
                    queue.remove(idx);
                } else {
                    queue.pop_front();
                }
            }
            queue.push_back(event);
        }
        self.wake();
    }
    fn set_feedback_config(&self, config: divekit_contract::InputFeedbackConfig) {
        {
            let mut trail = self.shared.trail.lock().unwrap_or_else(|p| p.into_inner());
            trail.enable(config.pointer_trail);
            trail.reduce(config.reduced_motion);
        }
        self.patch_feedback(FeedbackPatch::Config(config));
    }
    fn set_feedback_scene(&self, scene: Option<&str>) {
        self.patch_feedback(FeedbackPatch::Scene(scene.map(str::to_owned)));
    }
    fn set_ui_pack(&self, config_dir: &std::path::Path, pack_id: Option<&str>) -> Result<(), String> {
        let pack = pack_id.and_then(|id| {
            cua_hud_overlay::UiPackLoader::new(config_dir)
                .ok()
                .and_then(|packs| packs.load(id))
        });
        let missing = pack_id.filter(|_| pack.is_none());
        self.patch_feedback(FeedbackPatch::UiPack(pack));
        missing.map_or(Ok(()), |id| {
            Err(format!("没有找到「{id}」，或者它的文件有误，正在用默认外观"))
        })
    }
    fn draws_annotations(&self) -> bool {
        !self.shared.annotations_disabled.load(Ordering::Acquire)
    }
    fn set_motion_trail(&self, enabled: bool) {
        self.shared.trail.lock().unwrap_or_else(|p| p.into_inner()).enable(enabled);
        self.notify(Command::SetPointerTrail(enabled));
    }
    fn begin_feedback_preview(
        &self,
        config: Option<divekit_contract::InputFeedbackConfig>,
    ) -> BoxFuture<'_, ResultOf<divekit_contract::InputFeedbackConfig>> {
        Box::pin(async move {
            // Loading fonts would stall the HUD thread.
            let engine = tokio::task::spawn_blocking(|| {
                cua_hud_overlay::HudOverlayEngine::new(Default::default())
            })
            .await
            .map_err(|error| OverlayError::Backend(error.to_string()))?;
            let (shown, look) = oneshot::channel();
            self.request(Command::BeginPreview(Box::new(PreviewRequest {
                engine,
                config,
                shown,
            })))
            .await?;
            look.await.map_err(|_| closed())
        })
    }
    fn end_feedback_preview(&self) {
        self.notify(Command::EndPreview);
    }
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Replay(steps))
    }
    fn wait_visual_replay(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::WaitReplay)
    }
    fn cancel_visual_replay(&self) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((Command::CancelReplay, Box::new(|_| {})));
            self.trigger_waker();
        }
    }
    fn set_skydive_canvas(&self, state: SkydiveCanvasState) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::SetSkydiveCanvas(state))
    }
    fn clear_skydive_canvas(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::ClearSkydiveCanvas)
    }
    fn supports_skydive_canvas(&self) -> bool {
        !self.feedback_only
    }
    fn hud_window_bounds(&self) -> Option<Rect> {
        self.shared
            .hud_geometry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hud_bounds
    }
    fn dodge_points(&self, targets: Vec<(i32, i32)>) -> BoxFuture<'_, ResultOf<()>> {
        if targets.is_empty() || self.feedback_only {
            return Box::pin(std::future::ready(Ok(())));
        }
        if self.requests.is_none() || !self.shared.worker_alive.load(Ordering::Acquire) {
            return Box::pin(std::future::ready(Err(closed())));
        }
        let hits = |rect: Rect| {
            targets
                .iter()
                .copied()
                .any(|pt| dodge::rect_covers_point(rect, dodge::STATUS_CARD_PADDING_PX, pt))
        };
        let needs_dodge = {
            let g = self
                .shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let transition_in_flight = g.pending_layout_changes > 0;
            match g.hud_bounds {
                Some(card) => {
                    if hits(card) {
                        true
                    } else if transition_in_flight {
                        g.predicted_transition_bounds.map_or(true, hits)
                    } else {
                        false
                    }
                }
                None => {
                    let pending_cold = g.cold_present_pending || self.shared.latest_hud_seq() > 0;
                    if !pending_cold {
                        false
                    } else if g.cold_editing {
                        true
                    } else if transition_in_flight && g.predicted_transition_bounds.is_none() {
                        true
                    } else {
                        let base_hit = g.predict_bounds().map_or(true, hits);
                        let trans_hit = transition_in_flight
                            && g.predicted_transition_bounds.map_or(true, hits);
                        base_hit || trans_hit
                    }
                }
            }
        };
        if !needs_dodge {
            return Box::pin(std::future::ready(Ok(())));
        }
        self.request(Command::Dodge(targets))
    }
    fn is_own_window_focused(&self) -> bool {
        let handles = *self
            .shared
            .own_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        platform::foreground_is_own(&handles)
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        let live_strategy = self
            .shared
            .live_capture_exclusion_probe
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .map(|check| {
                if check() {
                    CaptureStrategy::Native
                } else {
                    CaptureStrategy::Hide
                }
            });
        let mut diag = self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (scale, strategy) = (*diag)?;
        let strategy = match live_strategy {
            Some(live) => {
                *diag = Some((scale, live));
                live
            }
            None => strategy,
        };
        Some((scale, strategy))
    }
    fn events(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        let live_excluded = self
            .shared
            .live_capture_exclusion_probe
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .is_some_and(|check| check());
        if self.requests.is_some()
            && self.shared.worker_alive.load(Ordering::Acquire)
            && live_excluded
        {
            if let Some((_, strategy)) = self
                .shared
                .diagnostics
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
            {
                *strategy = CaptureStrategy::Native;
            }
            self.shared
                .excluded_hide_balance
                .fetch_add(1, Ordering::AcqRel);
            return Box::pin(std::future::ready(Ok(())));
        }
        self.request(Command::Hide)
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        if self
            .shared
            .excluded_hide_balance
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return Box::pin(std::future::ready(Ok(())));
        }
        self.request(Command::Restore)
    }
}

struct PriorStop {
    local: Rect,
    screen: Rect,
    expires: Instant,
    presented_at: Option<u32>,
    replaced_at: Option<u32>,
    drained: bool,
}

struct Hud<S> {
    chrome: Chrome,
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    dock_id: String,
    layout: Option<PillLayout>,
    hidden: usize,
    mapped: bool,
    pending_remap: bool,
    displayed: Option<layout::InteractiveLayout>,
    prior_stops: Vec<PriorStop>,
    confirm_armed_at: Option<Instant>,
    pill_presented_time: Option<u32>,
    pill_presented_instant: Option<Instant>,
    confirm_presented_time: Option<u32>,
    desired_editing: bool,
    focused_editing: bool,
    // Local draft only. The accepted command lives in context.
    command: String,
    shared: Shared,
    context: HudContext,
    animation: Animation,
    expanding_since: Option<Instant>,
    replay: Option<VisualReplay>,
    replay_waiters: Vec<Reply>,
    skydive_canvas: Option<SkydiveCanvasState>,
    skydive_dirty: bool,
    dodge_anchor: Option<HudAnchor>,
    fading: bool,
    canvas: Option<Canvas>,
    canvas_presentation: HudPresentation,
    replay_visible: bool,
    pill: Option<Pixmap>,
    next_frame: Instant,
    transient: bool,
    live: bool,
    retired: bool,
    deferred: bool,
    captures: Vec<bool>,
    countdown: Option<String>,
    expired_presentation: Option<u64>,
    last_panel_gen: Option<u64>,
    /// The engine on screen: the session's own, or a demonstration's while the
    /// session's is parked.
    feedback_engine: cua_hud_overlay::HudOverlayEngine,
    parked_engine: Option<(cua_hud_overlay::HudOverlayEngine, Instant)>,
    feedback_engine_active: bool,
    feedback_last_tick: Instant,
    feedback_last_render: Option<Instant>,
    feedback_dirty_pending: bool,
    feedback_prev_damage: Option<Vec<Rect>>,
    feedback_pixmap: Option<Pixmap>,
    feedback_visible_pixels: bool,
    last_retired_generation: u64,
    applied_presentation_seq: u64,
    options: HudOptions,
}

impl<S: Surfaces> Hud<S> {
    #[cfg(test)]
    fn new(windows: S, events: Events) -> Self {
        Self::with_top_offset(windows, events, DEFAULT_TOP_OFFSET)
    }

    #[cfg(test)]
    fn with_top_offset(windows: S, events: Events, top_offset: u32) -> Self {
        Self::with_options(
            windows,
            events,
            HudOptions {
                top_offset,
                style: HudStyle::Pill,
                scale: None,
                ..Default::default()
            },
            Shared::default(),
        )
    }

    fn with_options(windows: S, events: Events, options: HudOptions, shared: Shared) -> Self {
        let initial_feedback = options.initial_feedback.clone().unwrap_or_default();
        let feedback_only = options.feedback_only;
        let initial_workspace = if feedback_only {
            windows.workspace().unwrap_or(Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            })
        } else {
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }
        };
        *shared
            .live_capture_exclusion_probe
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = windows.live_capture_exclusion_probe();
        if let Ok(strategy) = windows.capture_strategy() {
            let scale = windows
                .displays()
                .ok()
                .and_then(|ds| {
                    ds.iter()
                        .find(|d| d.primary)
                        .or_else(|| ds.first())
                        .map(|d| d.scale_factor as f32)
                })
                .unwrap_or(1.0);
            *shared.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((scale, strategy));
        }
        let now = Instant::now();
        let mut hud = Self {
            chrome: Chrome::default(),
            windows,
            events,
            renderer: Renderer::new(),
            scene: None,
            workspace: initial_workspace,
            dock_id: String::new(),
            layout: None,
            hidden: 0,
            mapped: false,
            pending_remap: false,
            displayed: None,
            prior_stops: Vec::new(),
            confirm_armed_at: None,
            pill_presented_time: None,
            pill_presented_instant: None,
            confirm_presented_time: None,
            desired_editing: false,
            focused_editing: false,
            command: String::new(),
            countdown: None,
            expired_presentation: None,
            last_panel_gen: Some(0),
            feedback_engine: cua_hud_overlay::HudOverlayEngine::new(initial_feedback),
            parked_engine: None,
            feedback_engine_active: feedback_only,
            feedback_last_tick: now,
            feedback_last_render: None,
            feedback_dirty_pending: false,
            feedback_prev_damage: None,
            feedback_pixmap: None,
            feedback_visible_pixels: false,
            last_retired_generation: 0,
            applied_presentation_seq: 0,
            options,
            shared,
            context: HudContext::default(),
            animation: Animation::default(),
            expanding_since: None,
            replay: None,
            replay_waiters: Vec::new(),
            skydive_canvas: None,
            skydive_dirty: false,
            dodge_anchor: None,
            fading: false,
            canvas: None,
            canvas_presentation: HudPresentation::None,
            replay_visible: false,
            pill: None,
            next_frame: now,
            transient: false,
            live: false,
            retired: false,
            deferred: false,
            captures: vec![],
        };
        hud.sync_look();
        hud.init_hud_geometry();
        hud
    }

    fn init_hud_geometry(&mut self) {
        if self.options.feedback_only {
            return;
        }
        let Ok(mut displays) = self.windows.displays() else {
            return;
        };
        if displays.is_empty() {
            return;
        }
        for m in &mut displays {
            m.scale_factor = match self.options.scale {
                Some(s) if s.is_finite() => s as f64,
                _ => self
                    .windows
                    .ui_scale(m)
                    .map(f64::from)
                    .unwrap_or(m.scale_factor),
            };
        }
        displays
            .sort_by(|a, b| (a.bounds.x, a.bounds.y, &a.id).cmp(&(b.bounds.x, b.bounds.y, &b.id)));
        let Some(chosen) = self
            .options
            .monitor_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned()
        else {
            return;
        };
        let dock = chosen
            .work_area
            .and_then(|work| layout::intersection(chosen.bounds, work))
            .unwrap_or(chosen.bounds);
        if dock.width == 0 || dock.height == 0 {
            return;
        }
        let mut opts = self.options.clone();
        opts.scale = Some(chosen.scale_factor as f32);
        let probe_scene = Scene {
            revision: 0,
            bounds: dock,
            shapes: vec![],
            pill: PillState::Running,
        };
        let layout = PillLayout::layout(
            &probe_scene,
            dock,
            opts,
            &HudPresentation::None,
            &mut self.renderer.fonts,
            self.windows.supports_confirmation(),
        );
        let mut g = self
            .shared
            .hud_geometry
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        g.dock = Some((dock, layout.scale));
        g.style = self.options.style;
        g.anchor = self.options.anchor;
        g.initial_pill_bounds = Some(layout.bounds);
    }

    fn finish_layout_change(&self) {
        let mut g = self
            .shared
            .hud_geometry
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        g.pending_layout_changes = g.pending_layout_changes.saturating_sub(1);
        if g.pending_layout_changes == 0 {
            g.predicted_transition_bounds = None;
            g.style = self.options.style;
            g.anchor = self.options.anchor;
        }
    }

    fn session_engine(&mut self) -> &mut cua_hud_overlay::HudOverlayEngine {
        match self.parked_engine.as_mut() {
            Some((engine, _)) => engine,
            None => &mut self.feedback_engine,
        }
    }

    fn begin_preview(&mut self, request: PreviewRequest) -> ResultOf<()> {
        if !self.options.feedback_only && self.scene.is_none() {
            return Err(OverlayError::Unavailable("The HUD is not on screen".into()));
        }
        self.end_preview();
        let PreviewRequest {
            mut engine,
            config,
            shown,
        } = request;
        engine.set_ui_pack(self.feedback_engine.ui_pack().cloned());
        engine.set_config(config.unwrap_or_else(|| self.feedback_engine.effective_config()));
        let _ = shown.send(engine.effective_config());
        let session = std::mem::replace(&mut self.feedback_engine, engine);
        self.parked_engine = Some((session, Instant::now()));
        self.feedback_engine_active = true;
        self.update_feedback_anchor_rect(None);
        Ok(())
    }

    fn end_preview(&mut self) {
        if let Some((mut session, since)) = self.parked_engine.take() {
            session.step(since.elapsed().as_secs_f32());
            session.invalidate();
            self.feedback_engine = session;
        }
    }

    /// Compute canvas-local `(x, y, width, height)` for the target/primary physical
    /// display work area so default pill placement stays inside a real display on
    /// non-rectangular multi-monitor setups (H07).
    fn update_feedback_anchor_rect(&mut self, monitor_id: Option<&str>) {
        let Ok(displays) = self.windows.displays() else {
            return;
        };
        let rects: Vec<(f32, f32, f32, f32)> = displays
            .iter()
            .map(|d| {
                let area = d.work_area.unwrap_or(d.bounds);
                (
                    (area.x - self.workspace.x) as f32,
                    (area.y - self.workspace.y) as f32,
                    area.width as f32,
                    area.height as f32,
                )
            })
            .collect();
        self.feedback_engine.set_monitor_rects(rects);
        self.feedback_engine
            .set_monitor_scales(displays.iter().map(|d| d.scale_factor as f32).collect());
        let chosen = monitor_id
            .and_then(|id| displays.iter().find(|d| d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first());
        if let Some(display) = chosen {
            let area = display.work_area.unwrap_or(display.bounds);
            let local_x = (area.x - self.workspace.x) as f32;
            let local_y = (area.y - self.workspace.y) as f32;
            self.feedback_engine.set_anchor_rect(Some((
                local_x,
                local_y,
                area.width as f32,
                area.height as f32,
            )));
        }
    }

    fn sync_look(&mut self) {
        let look = self.session_engine().effective_config();
        self.shared.annotations_disabled.store(!look.annotations, Ordering::Release);
        if !look.annotations && self.skydive_canvas.take().is_some() {
            self.skydive_dirty = true;
        }
        self.chrome.motion.still = look.reduced_motion;
        self.shared
            .trail
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reduce(look.reduced_motion);
    }

    fn drain_runtime_feedback(&mut self) -> bool {
        let mut changed = false;
        let minimum = self.shared.minimum_generation.load(Ordering::Acquire);
        if minimum > self.last_retired_generation {
            self.last_retired_generation = minimum;
            self.shared
                .runtime_events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            self.session_engine().clear_all();
            self.animation.clear_visual_cues();
            self.shared
                .trail
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset(None);
            changed = true;
        }
        let patches = std::mem::take(
            &mut *self
                .shared
                .feedback_patches
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        if !patches.is_empty() {
            for patch in patches {
                match patch {
                    FeedbackPatch::Config(config) => self.session_engine().set_config(config),
                    FeedbackPatch::Scene(scene) => self.session_engine().set_scene(scene),
                    FeedbackPatch::UiPack(pack) => self.session_engine().set_ui_pack(pack),
                }
            }
            self.sync_look();
            changed = true;
        }
        let events: Vec<_> = self
            .shared
            .runtime_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        if !events.is_empty() {
            let w = self.workspace.width.max(1);
            let h = self.workspace.height.max(1);
            let mut latest_monitor: Option<String> = None;
            for ev in events {
                let demonstration = ev.session_id == FEEDBACK_PREVIEW_SESSION;
                if demonstration && self.parked_engine.is_none() {
                    continue;
                }
                if ev.monitor_id.is_some() && (demonstration || self.parked_engine.is_none()) {
                    latest_monitor = ev.monitor_id.clone();
                }
                if demonstration {
                    self.feedback_engine.ingest_event(&ev, w, h);
                    continue;
                }
                // The full HUD already draws annotations from the scene itself.
                if self.options.feedback_only
                    || !matches!(
                        ev.payload,
                        kiki_dive_contract::RuntimeEventPayload::AnnotationDraw { .. }
                    )
                {
                    self.session_engine().ingest_event(&ev, w, h);
                }
            }
            self.update_feedback_anchor_rect(latest_monitor.as_deref());
            self.feedback_engine_active = true;
            // H03: drop any legacy pointer/click/drag/shortcut timers once unified engine owns feedback.
            self.animation.clear_visual_cues();
            self.shared
                .trail
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset(None);
            changed = true;
        }
        changed
    }

    fn step_and_render_feedback_only(&mut self, now: Instant) -> ResultOf<()> {
        if self.workspace.width == 0 || self.workspace.height == 0 {
            self.workspace = self.windows.workspace()?;
        }
        let changed = self.drain_runtime_feedback();
        if changed {
            self.feedback_dirty_pending = true;
        }
        if self.hidden > 0 {
            if changed
                || !matches!(
                    self.feedback_engine.next_pacing(),
                    cua_hud_overlay::FramePacing::Idle
                )
            {
                self.deferred = true;
            }
            return Ok(());
        }
        let pacing = self.feedback_engine.next_pacing();
        let wants_render = self.feedback_dirty_pending
            || self.deferred
            || !matches!(pacing, cua_hud_overlay::FramePacing::Idle);
        if !wants_render {
            return Ok(());
        }
        // FramePacing interval throttle: coalesce burst wakes into at most 1 render per
        // configured refresh interval so rapid runtime feedback never hammers 4K drawing.
        let min_interval = self.feedback_engine.min_frame_interval();
        if !self.deferred
            && let Some(last_render) = self.feedback_last_render
            && now.saturating_duration_since(last_render) < min_interval
        {
            return Ok(());
        }
        let elapsed = now
            .saturating_duration_since(self.feedback_last_tick)
            .as_secs_f32();
        self.feedback_last_tick = now;
        if self.feedback_engine.has_active_animations() && elapsed > 0.0 {
            self.feedback_engine.step(elapsed);
        }
        self.feedback_last_render = Some(now);
        self.feedback_dirty_pending = false;
        let w = self.workspace.width.max(1);
        let h = self.workspace.height.max(1);
        let needs_alloc = self
            .feedback_pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != w || pm.height() != h);
        let prev_damage = if needs_alloc {
            self.feedback_pixmap = Some(
                Pixmap::new(w, h)
                    .ok_or_else(|| OverlayError::Backend("Feedback pixmap unavailable".into()))?,
            );
            self.feedback_prev_damage = None;
            None
        } else {
            let prev = self.feedback_prev_damage.take();
            if let Some(pm) = self.feedback_pixmap.as_mut() {
                match prev.as_deref() {
                    Some(rects) => clear_pixmap_rects(pm, rects),
                    None => pm.data_mut().fill(0),
                }
            }
            prev
        };
        if let Some(pm) = self.feedback_pixmap.as_mut() {
            let was_mapped = self.mapped;
            let render_damage = self.feedback_engine.render_into_with_damage(pm);
            let curr_rects = dirty_rects_to_canvas(&render_damage.rects);
            let next_prev_damage = if render_damage.full_frame {
                None
            } else {
                Some(curr_rects.clone())
            };
            let should_upload =
                render_damage.has_visible || self.feedback_visible_pixels || needs_alloc;
            let mut retained_hidden_damage: Option<Vec<Rect>> = None;
            if should_upload {
                let mut combined = Vec::new();
                let upload_damage =
                    if needs_alloc || render_damage.full_frame || prev_damage.is_none() {
                        None
                    } else {
                        if let Some(prev) = prev_damage {
                            combined.extend(prev);
                        }
                        combined.extend(curr_rects);
                        Some(combined.as_slice())
                    };
                self.windows.draw_feedback_canvas(
                    pm,
                    self.workspace,
                    render_damage.has_visible,
                    upload_damage,
                )?;
                if !render_damage.has_visible && !was_mapped {
                    retained_hidden_damage = if upload_damage.is_none() {
                        None
                    } else {
                        Some(combined)
                    };
                }
            }
            self.feedback_prev_damage =
                if !render_damage.has_visible && !was_mapped && should_upload {
                    retained_hidden_damage
                } else {
                    next_prev_damage
                };
            self.feedback_visible_pixels = render_damage.has_visible;
            self.mapped = render_damage.has_visible;
            self.deferred = false;
        }
        Ok(())
    }

    fn take_latest_hud(&self) -> Option<(u64, PendingHudUpdate)> {
        let mut slot = self
            .shared
            .latest_hud
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (seq, _) = slot.as_ref()?;
        if *seq <= self.applied_presentation_seq {
            *slot = None;
            return None;
        }
        slot.take()
    }

    fn is_stale_presentation(&self, seq: u64, context: Option<&HudContext>) -> bool {
        if seq < self.applied_presentation_seq
            || self.shared.latest_hud_seq() > seq
            || self.shared.latest_scene_seq.load(Ordering::Acquire) > seq
        {
            return true;
        }
        if let Some(ctx) = context {
            let minimum = self.shared.minimum_generation.load(Ordering::Acquire);
            if ctx.generation_id > 0 && ctx.generation_id < minimum {
                return true;
            }
        }
        false
    }

    fn apply_pending_hud(&mut self, seq: u64, pending: PendingHudUpdate) -> ResultOf<()> {
        if seq <= self.applied_presentation_seq {
            return Ok(());
        }
        self.applied_presentation_seq = seq;
        let result = match pending {
            PendingHudUpdate::Present(scene, context) => {
                self.present_context_with_seq(seq, None, scene, Some(context))?;
                if self.shared.latest_hud_seq() <= seq {
                    self.shared.slot.dismiss(None);
                }
                Ok(())
            }
            PendingHudUpdate::Finish(scene, context) => self.finish_context(seq, scene, context),
        };
        if result.is_err() && self.shared.latest_hud_seq() <= seq {
            let mut g = self
                .shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            g.cold_present_pending = false;
            g.cold_editing = false;
        }
        result
    }

    fn finish_context(&mut self, seq: u64, scene: Scene, context: HudContext) -> ResultOf<()> {
        self.retired = false;
        self.replay = None;
        self.complete_replay_waiters();
        self.accept_pending(self.context.generation_id);
        if self.feedback_engine_active {
            self.animation.clear_visual_cues();
        } else {
            self.animation.finish_turn();
        }
        self.shared
            .feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(context.generation_id);
        self.context = context;
        self.present(scene, true)?;
        let mut trusted = self
            .shared
            .trusted
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !self.is_stale_presentation(seq, Some(&self.context)) {
            *trusted = None;
            self.shared.slot.dismiss(None);
        }
        Ok(())
    }

    #[cfg(test)]
    fn present_context(&mut self, scene: Scene, context: Option<HudContext>) -> ResultOf<()> {
        self.present_context_with_seq(self.applied_presentation_seq, None, scene, context)
    }

    fn present_context_with_seq(
        &mut self,
        seq: u64,
        ticket: Option<PresentationTicket>,
        scene: Scene,
        context: Option<HudContext>,
    ) -> ResultOf<()> {
        let live = context.is_some();
        let context = context.unwrap_or_default();
        if matches!(context.presentation, HudPresentation::Trusted(_))
            && !self.windows.supports_confirmation()
        {
            return Err(OverlayError::Unavailable(
                I18nCatalog::new(self.options.locale)
                    .text(MsgKey::CheckUnavailable)
                    .into(),
            ));
        }
        let reset = !live || !self.live || self.context.generation_id != context.generation_id;
        self.live = live;
        self.retired = false;
        self.accept_pending(context.generation_id);
        if reset || self.scene.as_ref().is_none_or(|old| old.pill != scene.pill) {
            self.animation = Animation::default();
            if matches!(scene.pill, PillState::Running | PillState::Listening) {
                self.chrome.motion.done = None;
            }
            let running = live && scene.pill == PillState::Running;
            self.shared
                .trail
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset(running.then_some(context.generation_id));
        }
        let exclusive = !matches!(context.presentation, HudPresentation::None);
        if exclusive {
            self.animation.partial.clear();
        }
        if exclusive
            || !matches!(
                scene.pill,
                PillState::Ready | PillState::Listening | PillState::Paused
            )
        {
            self.replay = None;
            self.complete_replay_waiters();
        }
        self.context = context;
        if let Err(error) = self.present(scene, true) {
            if exclusive {
                // Discard the retained frame before releasing the ticket. A
                // partial map or a failed layout acknowledgement may already
                // have exposed pixels, even though the request failed.
                self.scene = None;
                self.context = HudContext::default();
                self.layout = None;
                self.displayed = None;
                self.deferred = false;
                self.desired_editing = false;
                self.set_mapped(false)?;
            }
            return Err(error);
        }
        let superseded = {
            let mut trusted = self
                .shared
                .trusted
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let stale = self.is_stale_presentation(seq, Some(&self.context))
                || ticket.is_some_and(|t| !self.shared.slot.is_active(t));
            if stale {
                true
            } else {
                *trusted = match &self.context.presentation {
                    HudPresentation::Trusted(card) => Some(card.clone()),
                    _ => None,
                };
                false
            }
        };
        if superseded && exclusive {
            self.context.presentation = HudPresentation::None;
            return Err(OverlayError::Unavailable("Presentation superseded".into()));
        }
        Ok(())
    }

    fn request(&mut self, command: Command) -> ResultOf<()> {
        match command {
            Command::Wake => Ok(()),
            Command::SkinReady => {
                if self.chrome.loaded() {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::TogglePanel => {
                let result = (|| {
                    if self.scene.is_none() {
                        self.present_ready()?;
                    }
                    let can_open = self
                        .scene
                        .as_ref()
                        .is_some_and(|s| Chrome::allows_panel(&s.pill, &self.context.presentation));
                    if can_open {
                        self.chrome.toggle(&self.options.skin);
                        self.redraw_chrome()?;
                    }
                    Ok(())
                })();
                self.finish_layout_change();
                result
            }
            Command::Locale(v) => {
                let result = if self.options.locale == v {
                    Ok(())
                } else {
                    self.options.locale = v;
                    self.relayout()
                };
                self.finish_layout_change();
                result
            }
            Command::Skin(v) => {
                self.options.skin = v.clone();
                self.chrome.select(v);
                self.redraw_chrome()
            }
            Command::Style(v) => {
                self.chrome.remember_style(self.options.style);
                self.options.style = v;
                let result = self.relayout();
                self.finish_layout_change();
                result
            }
            Command::Anchor(v) => {
                self.options.anchor = v;
                self.dodge_anchor = None;
                let result = self.relayout();
                self.finish_layout_change();
                result
            }
            Command::Tray(v) => {
                let result = if self.chrome.tray == v {
                    Ok(())
                } else {
                    self.chrome.tray = v;
                    self.relayout()
                };
                self.finish_layout_change();
                result
            }
            Command::Panel(v) => {
                let mute_changed = self.chrome.model.settings.muted != v.settings.muted;
                if self.chrome.model == *v {
                    return Ok(());
                }
                let rec_changed = self.chrome.model.recording != v.recording;
                let rec_active_changed =
                    self.chrome.model.recording.is_active() != v.recording.is_active();
                if mute_changed {
                    self.accept_pending(self.context.generation_id);
                    self.animation.partial.clear();
                }
                self.chrome.model = *v;
                self.chrome.invalidate();
                if rec_active_changed {
                    // present() already paints and acknowledges this layout in one frame.
                    return self.relayout();
                }
                if rec_changed && let Some(layout) = &mut self.layout {
                    layout.update_recording(&self.chrome.model.recording);
                }
                if self.chrome.open || mute_changed || rec_changed {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Outcome(v) => {
                self.chrome.motion.done = v.is_success().then(Instant::now);
                if self.chrome.compact {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Replay(steps) => {
                if !self.windows.supports_transient_canvas()
                    || self.context.presentation != HudPresentation::None
                    || self.scene.as_ref().is_some_and(|s| {
                        !matches!(
                            s.pill,
                            PillState::Ready | PillState::Listening | PillState::Paused
                        )
                    })
                {
                    return Err(OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(if self.windows.supports_transient_canvas() {
                                MsgKey::PanelReplayBusy
                            } else {
                                MsgKey::ActivityReplayUnavailable
                            })
                            .into(),
                    ));
                }
                if self.scene.is_none() {
                    self.live = true;
                    self.present(
                        Scene {
                            revision: 0,
                            bounds: self.windows.workspace()?,
                            shapes: vec![],
                            pill: PillState::Ready,
                        },
                        true,
                    )?;
                }
                let replay = VisualReplay::new(
                    steps,
                    &self.renderer.displays,
                    self.workspace,
                    Instant::now(),
                )
                .ok_or_else(|| {
                    OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(MsgKey::ActivityReplayUnavailable)
                            .into(),
                    )
                })?;
                self.complete_replay_waiters();
                self.replay = Some(replay);
                self.redraw_replay()
            }
            Command::CancelReplay => {
                if self.replay.take().is_some() {
                    self.redraw_replay()?;
                    self.complete_replay_waiters();
                }
                Ok(())
            }
            Command::WaitReplay => Ok(()),
            Command::SetSkydiveCanvas(state) => {
                if self.options.feedback_only {
                    return Err(OverlayError::Unavailable(
                        "Skydive canvas unavailable on feedback-only overlay".into(),
                    ));
                }
                if self.shared.annotations_disabled.load(Ordering::Acquire) {
                    return Err(OverlayError::Unavailable(
                        "On-screen annotations are turned off in the settings".into(),
                    ));
                }
                self.skydive_canvas = Some(state);
                self.skydive_dirty = true;
                self.redraw_skydive()
            }
            Command::ClearSkydiveCanvas => {
                if self.options.feedback_only {
                    return Ok(());
                }
                if self.skydive_canvas.take().is_none() && !self.skydive_dirty {
                    return Ok(());
                }
                self.skydive_dirty = true;
                self.redraw_skydive()
            }
            Command::SetPointerTrail(enabled) => {
                self.session_engine().set_pointer_trail(enabled);
                Ok(())
            }
            Command::BeginPreview(request) => self.begin_preview(*request),
            Command::EndPreview => {
                self.end_preview();
                Ok(())
            }
            Command::Dodge(targets) => self.dodge_points_at(&targets),
            Command::ClearTrusted(seq, id) => {
                if let HudPresentation::Trusted(card) = &self.context.presentation
                    && card.presentation_id() == id
                {
                    let was_agent = matches!(card, TrustedPresentation::AgentPermission { .. });
                    self.context.presentation = HudPresentation::None;
                    *self.shared.trusted.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    self.shared.slot.dismiss(None);
                    if self.shared.latest_hud_seq() <= seq && seq >= self.applied_presentation_seq {
                        self.applied_presentation_seq = seq;
                        if let Some(mut scene) = self.scene.clone() {
                            if matches!(scene.pill, PillState::Reviewing(_)) || was_agent {
                                scene.pill = PillState::Ready;
                            }
                            self.present(scene, true)?;
                        }
                    }
                }
                Ok(())
            }
            Command::Reserved(seq, ticket, scene, context) => {
                let slot = self.shared.slot.clone();
                if self.is_stale_presentation(seq, Some(&context)) {
                    return slot.commit(ticket, || {
                        Err(OverlayError::Unavailable("Presentation superseded".into()))
                    });
                }
                slot.commit(ticket, || {
                    self.applied_presentation_seq = self.applied_presentation_seq.max(seq);
                    self.present_context_with_seq(seq, Some(ticket), scene, Some(context))
                })
            }
            Command::Present(seq, scene, context) => {
                if self.options.feedback_only {
                    self.shared.slot.dismiss(None);
                    return Ok(());
                }
                if self.is_stale_presentation(seq, context.as_ref()) {
                    return Ok(());
                }
                self.applied_presentation_seq = self.applied_presentation_seq.max(seq);
                self.present_context_with_seq(seq, None, scene, context)?;
                if self.shared.latest_hud_seq() <= seq {
                    self.shared.slot.dismiss(None);
                }
                Ok(())
            }
            Command::Finish(seq, scene, context) => {
                if self.options.feedback_only {
                    self.shared.slot.dismiss(None);
                    return Ok(());
                }
                if self.is_stale_presentation(seq, Some(&context)) {
                    return Ok(());
                }
                self.applied_presentation_seq = self.applied_presentation_seq.max(seq);
                self.finish_context(seq, scene, context)
            }
            Command::Hide => {
                let strategy = self.windows.capture_strategy()?;
                self.record_strategy(strategy);
                let hide = strategy == CaptureStrategy::Hide;
                self.captures.push(hide);
                if hide {
                    self.hide()?;
                }
                Ok(())
            }
            Command::Restore => {
                if self
                    .captures
                    .pop()
                    .unwrap_or(self.deferred || self.pending_remap || self.hidden > 0)
                {
                    self.restore()?;
                }
                Ok(())
            }
            Command::ForceHide => {
                self.record_strategy(CaptureStrategy::Hide);
                self.hide()
            }
            Command::ForceRestore => self.restore(),
        }
    }

    fn redraw_replay(&mut self) -> ResultOf<()> {
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), false, false)
    }

    fn record_strategy(&self, strategy: CaptureStrategy) {
        let scale = self
            .layout
            .as_ref()
            .map(|l| l.scale)
            .or_else(|| {
                self.shared
                    .diagnostics
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .map(|(s, _)| s)
            })
            .unwrap_or(1.0);
        *self.shared.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((scale, strategy));
    }

    fn defer_replay_waiter(&mut self, done: Reply) {
        if self.replay.is_some() {
            self.replay_waiters.push(done);
        } else {
            done(Ok(()));
        }
    }

    fn complete_replay_waiters(&mut self) {
        let waiters = std::mem::take(&mut self.replay_waiters);
        for done in waiters {
            done(Ok(()));
        }
    }

    fn current_hud_bounds(&self) -> Option<Rect> {
        let layout = self.layout.as_ref()?;
        Some(match &self.chrome.view {
            Some(view) => union_rect(layout.bounds, view.bounds),
            None => layout.bounds,
        })
    }

    fn redraw_skydive(&mut self) -> ResultOf<()> {
        if self.scene.is_none() {
            self.live = true;
            self.present(
                Scene {
                    revision: 0,
                    bounds: self.windows.workspace()?,
                    shapes: vec![],
                    pill: PillState::Ready,
                },
                true,
            )?;
            return Ok(());
        }
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), true, false)?;
        self.acknowledge_layout()
    }

    fn dodge_points_at(&mut self, targets: &[(i32, i32)]) -> ResultOf<()> {
        if self.scene.is_none() || self.hidden != 0 || !self.mapped {
            return Ok(());
        }
        let Some(layout) = self.layout.as_ref() else {
            return Ok(());
        };
        let screen = layout.host;
        let card = self.current_hud_bounds().unwrap_or(layout.bounds);
        let original_anchor = self.options.anchor;
        let original_dodge = self.dodge_anchor;
        let mut move_error: Option<OverlayError> = None;
        let outcome = dodge::dodge_status_card(screen, card, targets, |corner, _| {
            let anchor = match corner {
                dodge::CardCorner::TopLeft => HudAnchor::TopLeft,
                dodge::CardCorner::TopRight => HudAnchor::TopRight,
                dodge::CardCorner::BottomLeft => HudAnchor::BottomLeft,
                dodge::CardCorner::BottomRight => HudAnchor::BottomRight,
            };
            self.options.anchor = anchor;
            self.dodge_anchor = Some(anchor);
            match self.relayout() {
                Ok(()) => Some(self.current_hud_bounds().unwrap_or(card)),
                Err(error) => {
                    move_error = Some(error);
                    self.options.anchor = original_anchor;
                    self.dodge_anchor = original_dodge;
                    None
                }
            }
        });
        match outcome {
            Ok(_) => Ok(()),
            Err(_) => {
                self.options.anchor = original_anchor;
                self.dodge_anchor = original_dodge;
                let restore_error = self.relayout().err();
                let detail = move_error.or(restore_error);
                Err(OverlayError::Unavailable(match detail {
                    Some(error) => format!("Status card could not clear target point: {error}"),
                    None => "Status card could not clear target point".into(),
                }))
            }
        }
    }

    fn set_mapped(&mut self, visible: bool) -> ResultOf<()> {
        if self.mapped != visible || self.pending_remap {
            // Either transition can leave just one surface visible.
            self.mapped = false;
            self.pending_remap = true;
            self.windows.set_visible(visible)?;
            self.mapped = visible;
            self.pending_remap = false;
            if !visible {
                let mut g = self
                    .shared
                    .hud_geometry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                g.hud_bounds = None;
                g.cold_present_pending = false;
                g.cold_editing = false;
            } else if let Some(bounds) = self.current_hud_bounds() {
                let mut g = self
                    .shared
                    .hud_geometry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                g.hud_bounds = Some(bounds);
                g.panel_open = self.chrome.open;
                g.cold_present_pending = false;
                g.cold_editing = false;
            }
        }
        Ok(())
    }

    fn set_focus(&mut self, editing: bool) -> ResultOf<()> {
        if self.focused_editing != editing {
            self.windows.set_editing(editing)?;
            self.focused_editing = editing;
        }
        Ok(())
    }

    fn hide(&mut self) -> ResultOf<()> {
        if self.hidden == 0 && (self.mapped || self.pending_remap) {
            self.set_focus(false)?;
            self.set_mapped(false)?;
        }
        self.hidden += 1;
        Ok(())
    }

    fn layout_settled(&self, now: Instant) -> bool {
        self.confirm_ready(now) && self.prior_stops.iter().all(|p| now >= p.expires)
    }

    fn confirm_ready(&self, now: Instant) -> bool {
        self.confirm_armed_at.is_none_or(|until| now >= until)
    }

    /// Commit only what the user can see. Hidden or failed frames cannot
    /// move the input barrier or grant keyboard focus.
    fn acknowledge_layout(&mut self) -> ResultOf<()> {
        if self.hidden != 0 || !self.mapped || self.pending_remap || self.deferred {
            return Ok(());
        }
        let (Some(layout), Some(scene)) = (self.layout.as_ref(), self.scene.as_ref()) else {
            return Ok(());
        };
        let next = layout.interactive(&scene.pill);
        if self.displayed != Some(next) {
            let old_presented_at = self.pill_presented_time;
            self.pill_presented_time = self.windows.presentation_time()?;
            let now = Instant::now();
            self.pill_presented_instant = Some(now);
            let until = now + LAYOUT_SETTLE;
            if let Some((local, screen)) = self.displayed.and_then(|old| old.stop) {
                if self.prior_stops.len() == 8 {
                    self.prior_stops.remove(0);
                }
                self.prior_stops.push(PriorStop {
                    local,
                    screen,
                    // A growing Pill changes local coordinates only. Fresh
                    // presses on its body must not hit an old local Stop.
                    expires: if next.stop.is_some_and(|(_, target)| target == screen) {
                        now
                    } else {
                        until
                    },
                    presented_at: old_presented_at,
                    replaced_at: self.pill_presented_time,
                    drained: false,
                });
            }
            if next.confirm.is_none() && next.permission_id.is_none() {
                self.confirm_armed_at = None;
                self.confirm_presented_time = None;
            } else if self.displayed.is_none_or(|old| {
                old.confirm != next.confirm
                    || old.review != next.review
                    || next.permission_id.is_some()
            }) {
                self.confirm_armed_at = Some(until);
                self.confirm_presented_time = self.pill_presented_time;
            }
            self.displayed = Some(next);
        }
        self.set_focus(self.desired_editing)
    }

    fn restore(&mut self) -> ResultOf<()> {
        self.hidden = self.hidden.saturating_sub(1);
        if self.options.feedback_only {
            if self.hidden == 0 {
                self.deferred = true;
                self.step_and_render_feedback_only(Instant::now())?;
                if let Ok(strategy) = self.windows.capture_strategy() {
                    self.record_strategy(strategy);
                }
            }
            return Ok(());
        }
        if self.hidden != 0 || self.scene.is_none() {
            return Ok(());
        }
        // Expire transient marks against the current clock while still
        // unmapped. Canvas::update repairs only the affected regions.
        let now = Instant::now();
        let full = self.deferred;
        let retired = self.retire_cues();
        let changed = self.live && !self.retired && self.accept_pending(self.context.generation_id);
        self.pending_remap |= !self.mapped;
        let due = self.chrome.motion.next.is_some_and(|at| now >= at);
        if full
            || changed
            || self.animation.active()
            || self.replay.is_some()
            || self.fading
            || retired
            || due
        {
            self.deferred = true;
            self.paint(now, full || changed || retired || due, full)?;
        }
        self.deferred = false;
        self.set_mapped(true)?;
        if let Ok(strategy) = self.windows.capture_strategy() {
            self.record_strategy(strategy);
        }
        self.acknowledge_layout()
    }

    fn accept_pending(&mut self, generation: u64) -> bool {
        let pending = self.shared.feedback.lock().unwrap_or_else(|p| p.into_inner()).drain(generation);
        let Some(scene) = &self.scene else {
            return false;
        };
        let mut repaint = false;
        for mut cue in pending {
            repaint |= match &mut cue.kind {
                HudCueKind::Partial(text) => {
                    if scene.pill != PillState::Listening
                        || self.chrome.model.settings.muted
                        || self.context.presentation != HudPresentation::None
                    {
                        continue;
                    }
                    if text.contains(char::is_control) || text.trim() != text {
                        *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    }
                    if *text == self.animation.partial {
                        continue;
                    }
                    if self.animation.partial.is_empty() && !self.chrome.compact {
                        let now = Instant::now();
                        self.expanding_since = (!self.chrome.motion.still).then_some(now);
                        self.next_frame = now + FRAME;
                    }
                    true
                }
                HudCueKind::Phase(_) | HudCueKind::ActionFinished => true,
                _ if self.feedback_engine_active => continue,
                _ => false,
            };
            self.animation.accept(
                &scene.pill,
                cue,
                self.windows.supports_partial_canvas_updates(),
            );
        }
        repaint
    }

    fn layout(&mut self, scene: &Scene) -> ResultOf<PillLayout> {
        let mut displays = self.windows.displays()?;
        for m in &mut displays {
            m.scale_factor = match self.options.scale {
                Some(s) if s.is_finite() => s as f64,
                _ => self.windows.ui_scale(m)? as f64,
            };
        }
        displays
            .sort_by(|a, b| (a.bounds.x, a.bounds.y, &a.id).cmp(&(b.bounds.x, b.bounds.y, &b.id)));
        if displays != self.renderer.displays {
            self.replay = None;
            self.complete_replay_waiters();
            self.canvas = None;
        }
        let chosen = self
            .options
            .monitor_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned()
            .unwrap_or(crate::desktop::MonitorInfo {
                id: String::new(),
                bounds: self.workspace,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            });
        self.dock_id = chosen.id.clone();
        let dock = chosen
            .work_area
            .and_then(|work| layout::intersection(chosen.bounds, work))
            .unwrap_or(chosen.bounds);
        let mut options = self.options.clone();
        options.scale = Some(chosen.scale_factor as f32);
        self.renderer.displays = displays;
        let mut layout = PillLayout::layout(
            scene,
            dock,
            options,
            &self.context.presentation,
            &mut self.renderer.fonts,
            self.windows.supports_confirmation(),
        );
        if let Some(anchor) = self.dodge_anchor {
            position_for_anchor(&mut layout, dock, anchor, self.options.top_offset);
        }
        Ok(layout)
    }

    fn present(&mut self, scene: Scene, authoritative: bool) -> ResultOf<()> {
        let workspace = self.windows.workspace()?;
        let mut layout = self.layout(&scene)?;
        self.chrome.configure(
            &scene.pill,
            &self.context.presentation,
            self.live,
            &self.options,
            &mut layout,
        );
        if self.canvas_presentation == self.context.presentation
            && let Some(previous) = self.layout.as_ref().and_then(|l| l.card.as_ref())
            && let Some(card) = &mut layout.card
        {
            card.scroll = previous.scroll.min(card.overflow);
        }
        let transient = self.windows.supports_transient_canvas();

        let full = self.canvas.is_none()
            || workspace != self.workspace
            || self.canvas_presentation != self.context.presentation
            || self
                .layout
                .as_ref()
                .is_none_or(|old| old.scale != layout.scale || old.locale != layout.locale)
            || transient != self.transient
            || self.scene.as_ref().is_none_or(|old| {
                (!scene.shapes.is_empty() && old.bounds != scene.bounds)
                    || matches!(old.pill, PillState::Reviewing(_))
                        != matches!(scene.pill, PillState::Reviewing(_))
                    || old.shapes != scene.shapes
            });
        if full {
            self.replay_visible = false;
            let presentation = self.context.presentation.clone();
            let base = annotation_base(
                &mut self.renderer,
                self.skydive_canvas.as_ref(),
                &scene,
                workspace,
                &presentation,
                layout.scale,
            )?;
            self.canvas = Some(Canvas::new(base));
            self.canvas_presentation = presentation;
        }
        if authoritative {
            self.desired_editing = scene.pill == PillState::Editing;
            if !self.desired_editing {
                self.command.clear();
            }
        }
        let now = Instant::now();
        self.countdown = scene.pill.countdown(now);
        self.transient = transient;
        self.workspace = workspace;
        self.layout = Some(layout);
        self.scene = Some(scene);
        self.next_frame = now + FRAME;
        let upload_canvas = full || self.deferred || self.windows.take_canvas_reset();
        // The retained pixels may already differ from the server's copy.
        // Clear this flag only once the entire presentation has succeeded.
        self.deferred = true;
        if self.hidden == 0 {
            self.pending_remap |= !self.mapped;
            self.paint(now, true, upload_canvas)?;
            self.skydive_dirty = false;
            self.deferred = false;
            self.set_mapped(true)?;
            self.acknowledge_layout()?;
        } else {
            let mut g = self
                .shared
                .hud_geometry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            g.cold_present_pending = false;
            g.cold_editing = false;
        }
        Ok(())
    }

    fn retire_cues(&mut self) -> bool {
        let minimum = self.shared.minimum_generation.load(Ordering::Acquire);
        if !self.live || self.retired || self.context.generation_id >= minimum {
            return false;
        }
        self.retired = true;
        self.shared.feedback.lock().unwrap_or_else(|p| p.into_inner()).drain(minimum);
        self.shared.trail.lock().unwrap_or_else(|p| p.into_inner()).reset(None);
        if self.feedback_engine_active {
            self.session_engine().clear_all();
        }
        self.animation = Animation::default();
        self.context.command = None;
        self.context.presentation = HudPresentation::None;
        true
    }

    fn paint(&mut self, now: Instant, repaint: bool, full: bool) -> ResultOf<()> {
        let retired = self.retire_cues();
        let expired = self.animation.expire_phase(now);
        if expired && self.chrome.compact {
            self.chrome.motion.request_frame(now);
        }
        let repaint = retired || (expired && !self.chrome.compact) || repaint;
        let (Some(scene), Some(layout)) = (self.scene.as_ref(), self.layout.as_ref()) else {
            return Ok(());
        };
        let state = &scene.pill;
        let skydive_changed = self.skydive_dirty;
        // A generation can retire between presentations, including while hidden.
        // Remove the pinned pixels from the retained base before uploading again.
        let clear_preview = self.retired && self.canvas_presentation != HudPresentation::None;
        if clear_preview {
            let presentation = HudPresentation::None;
            let base = annotation_base(
                &mut self.renderer,
                self.skydive_canvas.as_ref(),
                scene,
                self.workspace,
                &presentation,
                layout.scale,
            )?;
            self.canvas = Some(Canvas::new(base));
            self.canvas_presentation = HudPresentation::None;
        }
        let full = full || clear_preview || skydive_changed;
        let compact = self.chrome.compact;
        if compact && repaint {
            let Some(layout) = self.layout.as_mut() else {
                return Ok(());
            };
            self.pill = Some(self.chrome.draw(
                layout,
                &self.options,
                state,
                &self.animation,
                now,
                &mut self.renderer.fonts,
            )?);
        }
        let Some(layout) = self.layout.as_mut() else {
            return Ok(());
        };
        if self.animation.partial.is_empty() || compact {
            self.expanding_since = None;
        }
        if repaint && !compact {
            layout.muted = self.chrome.model.settings.muted;
            if *state == PillState::Listening && layout.card.is_none() {
                let fraction = if self.animation.partial.is_empty() {
                    0.
                } else if let Some(start) = self.expanding_since {
                    let t = now.saturating_duration_since(start).as_secs_f32()
                        / SPEECH_EXPANSION.as_secs_f32();
                    1. - (1. - t.min(1.)).powi(2)
                } else {
                    1.
                };
                if !layout.speech_width(fraction) {
                    self.expanding_since = None;
                }
            }
            self.chrome.ensure_panel_view(
                layout,
                &self.options,
                state,
                &mut self.renderer.fonts,
            )?;
            let text = match state {
                PillState::Editing => self.command.as_str(),
                PillState::Listening => &self.animation.partial,
                _ => "",
            };
            self.pill = Some(
                self.renderer
                    .pill(state, layout, text, self.animation.phase())?,
            );
        }
        let partial = self.windows.supports_partial_canvas_updates();
        let mut cues = if self.feedback_engine_active && self.replay.is_none() {
            // H03: Never render legacy pointer/click/drag/shortcut cues alongside
            // `HudOverlayEngine`; keep only one unified native feedback renderer.
            Cues::default()
        } else {
            self.animation.cues(now, partial)
        };
        if !self.live
            || !self.transient
            || matches!(state, PillState::Reviewing(_))
            || self.context.presentation != HudPresentation::None
        {
            cues = Cues::default();
        } else if !self.retired && !self.feedback_engine_active {
            self.shared.trail.lock().unwrap_or_else(|p| p.into_inner()).paint(now, &mut cues);
        }
        self.fading = !cues.trail.is_empty();
        let mut replay_finished = false;
        if let Some(replay) = &self.replay
            && (!self.transient || replay.is_finished(now) || !replay.paint(now, &mut cues))
        {
            self.replay = None;
            replay_finished = true;
        }
        let transition = self.replay_visible != self.replay.is_some();
        if transition || skydive_changed {
            self.replay_visible = self.replay.is_some();
            let base = if self.replay_visible {
                Pixmap::new(self.workspace.width, self.workspace.height)
                    .ok_or_else(|| OverlayError::Backend("Workspace pixmap unavailable".into()))?
            } else {
                annotation_base(
                    &mut self.renderer,
                    self.skydive_canvas.as_ref(),
                    scene,
                    self.workspace,
                    &self.canvas_presentation,
                    layout.scale,
                )?
            };
            self.canvas = Some(Canvas::new(base));
        }
        let full = full || transition;
        let Some(canvas) = self.canvas.as_mut() else {
            return Ok(());
        };
        let mut full = full;
        let damage = if self.feedback_engine_active && self.replay.is_none() {
            let elapsed = now
                .saturating_duration_since(self.feedback_last_tick)
                .as_secs_f32();
            self.feedback_last_tick = now;
            if self.feedback_engine.has_active_animations() && elapsed > 0.0 {
                self.feedback_engine.step(elapsed);
            }
            let engine_dirty = !matches!(
                self.feedback_engine.next_pacing(),
                cua_hud_overlay::FramePacing::Idle
            );
            if full || engine_dirty || self.feedback_visible_pixels {
                self.feedback_last_render = Some(now);
                self.feedback_dirty_pending = false;
                let prev = if full {
                    canvas.restore_base();
                    None
                } else {
                    match self.feedback_prev_damage.take() {
                        Some(rects) => {
                            canvas.restore_base_rects(&rects);
                            Some(rects)
                        }
                        None => {
                            canvas.restore_base();
                            None
                        }
                    }
                };
                let render_damage = self
                    .feedback_engine
                    .render_into_with_damage(&mut canvas.pixels);
                let curr_rects = dirty_rects_to_canvas(&render_damage.rects);
                self.feedback_prev_damage = if render_damage.full_frame {
                    None
                } else {
                    Some(curr_rects.clone())
                };
                self.feedback_visible_pixels =
                    self.feedback_engine.has_active_animations() || render_damage.has_visible;
                if full || render_damage.full_frame || prev.is_none() {
                    full = true;
                    Vec::new()
                } else {
                    let mut combined = prev.unwrap_or_default();
                    combined.extend(curr_rects);
                    combined
                }
            } else {
                Vec::new()
            }
        } else {
            canvas.update(
                &mut self.renderer,
                cues,
                self.workspace,
                layout,
                &self.chrome,
            )
        };
        let Some(pill) = self.pill.as_ref() else {
            return Ok(());
        };
        let panel_dirty = self.last_panel_gen != Some(self.chrome.panel_gen);
        if full || repaint || panel_dirty || !damage.is_empty() {
            let face = if matches!(state, PillState::Reviewing(_))
                || matches!(self.context.presentation, HudPresentation::Trusted(_))
            {
                FaceKind::Trusted
            } else if self.chrome.compact {
                FaceKind::Companion
            } else {
                FaceKind::Pill
            };
            let pill_input = self
                .chrome
                .input(layout)
                .filter(|_| *state != PillState::Terminated)
                .map(|rect| InputShape {
                    rect,
                    radius_px: if compact { 0 } else { layout.radius() },
                });
            let panel_input = self.chrome.view.as_ref().map(|p| InputShape {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: p.pixels.width(),
                    height: p.pixels.height(),
                },
                radius_px: p.radius_px,
            });
            let hud_bounds = match &self.chrome.view {
                Some(view) => union_rect(layout.bounds, view.bounds),
                None => layout.bounds,
            };
            self.windows.draw_update(DrawUpdate {
                canvas: (full || !damage.is_empty()).then_some(&canvas.pixels),
                damage: (!full).then_some(&damage),
                workspace: self.workspace,
                pill_bounds: layout.bounds,
                pill,
                panel: self.chrome.view.as_ref().map(|p| (&p.pixels, p.bounds)),
                panel_dirty,
                pill_dirty: repaint,
                pill_damage: None,
                dock_id: &self.dock_id,
                face,
                pill_input,
                panel_input,
            })?;
            {
                let mut g = self
                    .shared
                    .hud_geometry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                g.hud_bounds = Some(hud_bounds);
                g.dock = Some((layout.host, layout.scale));
                g.panel_open = self.chrome.open;
                g.recording_active = self.chrome.model.recording.is_active();
                g.cold_present_pending = false;
                g.cold_editing = false;
                if g.pending_layout_changes == 0 {
                    g.style = self.options.style;
                    g.anchor = self.options.anchor;
                    if !self.chrome.compact
                        && self.dodge_anchor.is_none()
                        && matches!(
                            scene.pill,
                            PillState::Ready
                                | PillState::Running
                                | PillState::Listening
                                | PillState::Paused
                        )
                        && self.context.presentation == HudPresentation::None
                    {
                        g.initial_pill_bounds = Some(layout.bounds);
                    }
                }
            }
            if let Ok(strategy) = self.windows.capture_strategy() {
                *self.shared.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some((layout.scale, strategy));
            }
            self.last_panel_gen = Some(self.chrome.panel_gen);
        }
        if skydive_changed {
            self.skydive_dirty = false;
        }
        if replay_finished {
            self.complete_replay_waiters();
        }
        Ok(())
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        self.desired_editing = false;
        self.set_focus(false)?;
        Ok(std::mem::take(&mut self.command))
    }

    fn emit(&mut self, event: OverlayEvent) -> ResultOf<()> {
        if self.chrome.open
            && matches!(
                event,
                OverlayEvent::StopClicked | OverlayEvent::BeginEdit | OverlayEvent::ResumeClicked
            )
        {
            self.chrome.close();
        }
        match event {
            OverlayEvent::StopClicked => {
                if self.replay.take().is_some() {
                    self.deferred = true;
                    self.complete_replay_waiters();
                }
                // A disappearing focus target must never swallow Stop.
                let result = self.finish_edit();
                self.events.send(event);
                return result.map(drop);
            }
            OverlayEvent::BeginEdit if self.desired_editing => return Ok(()),
            _ => {}
        }
        self.events.send(event);
        Ok(())
    }

    fn click(
        &mut self,
        state: &PillState,
        local: (i32, i32),
        root: Option<(i32, i32)>,
        server: Option<(u32, bool)>,
        (source, captured_at, allow_companion_toggle): (InputSource, Instant, bool),
    ) -> ResultOf<()> {
        let Some(layout) = &self.layout else {
            return Ok(());
        };
        let now = Instant::now();
        let time = server.map(|(time, _)| time);
        let queued_before_marker = server.is_some_and(|(_, before)| before);
        let delta_ms = time
            .zip(self.pill_presented_time)
            .map(|(e, p)| e.wrapping_sub(p) as i32);
        let predates = queued_before_marker
            || delta_ms.is_some_and(|d| d < 0)
            || (time.is_none() && self.pill_presented_instant.is_some_and(|p| captured_at < p));
        let confirm_settled = self.confirm_ready(captured_at)
            && time
                .zip(self.confirm_presented_time)
                .is_none_or(|(event, presented)| {
                    (event.wrapping_sub(presented) as i32) >= LAYOUT_SETTLE.as_millis() as i32
                });
        let hits_stop = |(button, screen): (Rect, Rect)| match root {
            Some((x, y)) => screen.contains(x, y) && button.contains(local.0, local.1),
            None => button.contains(local.0, local.1),
        };
        let old_stop = self.prior_stops.iter().any(|prior| {
            let eligible = match time.zip(prior.replaced_at) {
                Some((e, r)) => {
                    let d = e.wrapping_sub(r) as i32;
                    let before_replace = d < 0
                        || (queued_before_marker
                            && prior.replaced_at == self.pill_presented_time
                            && d == 0);
                    let after_present = prior
                        .presented_at
                        .is_none_or(|p| (e.wrapping_sub(p) as i32) >= 0);
                    before_replace && after_present
                }
                None => captured_at < prior.expires,
            };
            eligible && hits_stop((prior.local, prior.screen))
        });
        let current = self.displayed == Some(layout.interactive(state));
        let displayed_stop =
            !current && !predates && self.displayed.and_then(|d| d.stop).is_some_and(hits_stop);
        // A queued X11 event carries both origins. Never authorize a
        // confirmation if its local coordinates belong to a different frame.
        let point = root.map_or(local, |(x, y)| {
            (
                x.saturating_sub(layout.bounds.x),
                y.saturating_sub(layout.bounds.y),
            )
        });
        let event = layout.hit_test(state, point.0, point.1, now, source);
        let stationary_stop_screen = root.is_some_and(|(x, y)| {
            self.prior_stops.iter().any(|prior| {
                prior.replaced_at == self.pill_presented_time
                    && prior.screen.contains(x, y)
                    && prior
                        .presented_at
                        .zip(time)
                        .is_none_or(|(p, e)| (e.wrapping_sub(p) as i32) >= 0)
            })
        });
        let current_stop = current
            && point == local
            && event == Some(OverlayEvent::StopClicked)
            && (!predates || stationary_stop_screen);
        if old_stop || displayed_stop || current_stop {
            return self.emit(OverlayEvent::StopClicked);
        }
        if self.hidden != 0
            || predates
            || point != local
            || !current
            || self.deferred
            || self.retired
            || !self.mapped
        {
            return Ok(());
        }
        if self.chrome.compact {
            if source == InputSource::Physical
                && allow_companion_toggle
                && !self.chrome.dragging()
                && self
                    .chrome
                    .input(layout)
                    .is_some_and(|r| r.contains(point.0, point.1))
            {
                self.chrome.toggle(&self.options.skin);
                self.redraw_chrome()?;
            }
            return Ok(());
        }
        if matches!(
            event,
            Some(OverlayEvent::ConfirmClicked(_) | OverlayEvent::AgentPermissionDecided { .. })
        ) && !confirm_settled
        {
            return Ok(());
        }
        if let Some(event) = event {
            self.emit(event)?;
        } else if source == InputSource::Physical
            && layout.contains(point.0, point.1)
            && Chrome::allows_panel(state, &self.context.presentation)
        {
            self.chrome.toggle(&self.options.skin);
            self.redraw_chrome()?;
        }
        Ok(())
    }

    fn poll(&mut self) -> ResultOf<()> {
        let inputs = self.windows.poll()?;
        if self.options.feedback_only {
            let now = Instant::now();
            if inputs.iter().any(|i| matches!(i, UiInput::Redraw)) {
                self.workspace = self.windows.workspace()?;
                self.feedback_pixmap = None;
                self.feedback_prev_damage = None;
                self.deferred = true;
            }
            return self.step_and_render_feedback_only(now);
        }
        let feedback_changed = self.drain_runtime_feedback();
        if feedback_changed {
            self.feedback_dirty_pending = true;
        }
        let retired = self.retire_cues();
        if self.scene.is_none() {
            if let Some((seq, pending)) = self.take_latest_hud() {
                return self.apply_pending_hud(seq, pending);
            }
            return Ok(());
        }
        let Some(scene) = &self.scene else {
            return Ok(());
        };
        let state = scene.pill.clone();
        let now = Instant::now();
        let countdown = state.countdown(now);
        let mut repaint =
            retired || (!self.feedback_engine_active && feedback_changed) || self.countdown != countdown;
        if let PillState::Reviewing(prompt) = &state
            && now >= prompt.deadline
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            self.expired_presentation = Some(prompt.presentation_id);
            self.emit(OverlayEvent::CancelClicked(prompt.review_id))?;
        }
        // Input coordinates are local to the bitmap visible at collection.
        // Commit any DPI/dock change once, after resolving this whole batch.
        let mut redraw = false;
        let panel_gen = self.chrome.panel_gen;
        let has_press = inputs.iter().any(|i| matches!(i, UiInput::Press(..)));
        for input in inputs {
            match input {
                UiInput::Redraw => redraw = true,
                UiInput::Click(x, y, source, captured_at) => {
                    self.click(
                        &state,
                        (x, y),
                        None,
                        None,
                        (source, captured_at, !has_press),
                    )?;
                }
                UiInput::RootClick {
                    source,
                    local,
                    root,
                    time,
                    predates,
                } => {
                    self.click(
                        &state,
                        local,
                        Some(root),
                        Some((time, predates)),
                        (source, now, !has_press),
                    )?;
                }
                _ if self.hidden != 0 => {}
                UiInput::PillClick(x, y)
                    if !self.chrome.compact
                        && Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    // Layer-shell can operate ordinary controls but cannot attest a decision.
                    let Some(layout) = self.layout.as_ref() else {
                        continue;
                    };
                    if layout.contains(x, y) {
                        match layout.hit_test(&state, x, y, now, InputSource::Synthetic) {
                            Some(
                                event @ (OverlayEvent::StopClicked | OverlayEvent::ResumeClicked),
                            ) => self.emit(event)?,
                            None => self.chrome.toggle(&self.options.skin),
                            _ => {}
                        }
                        repaint = true;
                    }
                }
                UiInput::PanelClick(x, y) if self.last_panel_gen == Some(panel_gen) => {
                    if let Some(action) = self.chrome.panel_click(x, y) {
                        self.shared.actions.send(action);
                    }
                }
                UiInput::PanelScroll(rows) => repaint |= self.chrome.panel_scroll(rows),
                UiInput::PanelHover(point) => repaint |= self.chrome.panel_hover(point),
                UiInput::PanelDrag(x, y, end) => repaint |= self.chrome.panel_drag(x, y, end),
                UiInput::CardScroll(rows) => {
                    let Some(layout) = self.layout.as_mut() else {
                        continue;
                    };
                    if let Some(card) = &mut layout.card {
                        repaint |= card.scroll_by(rows, layout.scale);
                    }
                }
                UiInput::Leave if self.chrome.compact => {
                    let Some(layout) = self.layout.as_ref() else {
                        continue;
                    };
                    repaint |= self.chrome.hover(layout, None);
                }
                UiInput::CancelDrag if self.chrome.compact => {
                    self.chrome.cancel_drag();
                }
                UiInput::TogglePanel
                    if Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    self.chrome.toggle(&self.options.skin);
                    repaint = true;
                }
                UiInput::Press(x, y) | UiInput::Motion(x, y) | UiInput::Release(x, y)
                    if self.chrome.compact =>
                {
                    let Some(layout) = self.layout.as_ref() else {
                        continue;
                    };
                    let hovered = self.chrome.motion.hovered;
                    if let Some(anchor) =
                        self.chrome
                            .pointer(&input, (x, y), layout, &self.options.skin)
                    {
                        self.options.anchor = anchor;
                        self.shared.actions.send(PanelAction::SetHudAnchor(anchor));
                    }
                    repaint |= hovered != self.chrome.motion.hovered
                        || matches!(input, UiInput::Release(..));
                }
                UiInput::Escape | UiInput::FocusLost if self.chrome.open => {
                    self.chrome.close();
                    repaint = true;
                }
                _ if self.desired_editing && !self.focused_editing => {}
                UiInput::Text(s) if self.desired_editing => {
                    self.command.extend(s.chars().filter(|c| !c.is_control()));
                    repaint = true;
                }
                UiInput::Backspace if self.desired_editing => {
                    self.command.pop();
                    repaint = true;
                }
                UiInput::Enter if self.desired_editing && !self.command.trim().is_empty() => {
                    let command = self.finish_edit()?;
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape | UiInput::FocusLost if self.desired_editing => {
                    self.finish_edit()?;
                    self.emit(OverlayEvent::CancelEdit)?;
                    repaint = true;
                }
                UiInput::Escape => {
                    if let PillState::Reviewing(p) = &state {
                        self.emit(OverlayEvent::CancelClicked(p.review_id))?;
                    }
                }
                _ => {}
            }
        }
        repaint |= self.last_panel_gen != Some(self.chrome.panel_gen);
        // A redraw can displace another Stop after this batch has drained.
        for prior in &mut self.prior_stops {
            prior.drained = true;
        }
        self.prior_stops.retain(|p| !p.drained || now < p.expires);
        if let Some((seq, pending)) = self.take_latest_hud() {
            return self.apply_pending_hud(seq, pending);
        }
        if redraw {
            let Some(scene) = self.scene.clone() else {
                return Ok(());
            };
            return self.present(scene, false);
        }
        if self.hidden != 0 {
            self.deferred |= repaint;
            return Ok(());
        }
        self.refresh(now, state, countdown, repaint)
    }

    fn present_ready(&mut self) -> ResultOf<()> {
        let scene = Scene {
            revision: 0,
            bounds: self.windows.workspace()?,
            shapes: vec![],
            pill: PillState::Ready,
        };
        self.live = true;
        self.present(scene, true)
    }

    fn relayout(&mut self) -> ResultOf<()> {
        if let Some(scene) = self.scene.clone() {
            self.present(scene, false)?;
        } else if self.chrome.model.recording.is_active() {
            self.present_ready()?;
        }
        Ok(())
    }

    fn redraw_chrome(&mut self) -> ResultOf<()> {
        if self.scene.is_none() {
            return Ok(());
        }
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), true, false)?;
        self.acknowledge_layout()
    }

    fn wait_duration(&self, now: Instant) -> Option<Duration> {
        let mut wait = self.windows.poll_interval();
        let mut until = |at: Instant| {
            let delay = at.saturating_duration_since(now);
            wait = Some(wait.map_or(delay, |old| old.min(delay)));
        };
        if !self.options.feedback_only
            && self
                .shared
                .latest_hud
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        {
            until(now);
        }
        if self.hidden == 0 && self.feedback_engine_active {
            let pending_rt = !self
                .shared
                .runtime_events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
                || !self
                    .shared
                    .feedback_patches
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_empty();
            let min_interval = self.feedback_engine.min_frame_interval();
            let throttle_until = |last: Option<Instant>| match last {
                Some(prev) => prev + min_interval,
                None => now,
            };
            if pending_rt {
                until(now);
            } else if self.feedback_dirty_pending {
                until(throttle_until(self.feedback_last_render));
            } else {
                match self.feedback_engine.next_pacing() {
                    cua_hud_overlay::FramePacing::Idle => {}
                    cua_hud_overlay::FramePacing::ImmediateDirty => {
                        until(throttle_until(self.feedback_last_render));
                    }
                    cua_hud_overlay::FramePacing::AutoVsync { monitor_hz } => {
                        let step = Duration::from_secs_f64(1.0 / f64::from(monitor_hz.max(30)));
                        until(self.feedback_last_render.unwrap_or(self.feedback_last_tick) + step);
                    }
                    cua_hud_overlay::FramePacing::FixedCap { interval, .. } => {
                        until(
                            self.feedback_last_render.unwrap_or(self.feedback_last_tick)
                                + interval.max(Duration::from_millis(1)),
                        );
                    }
                }
            }
        }
        let Some(scene) = &self.scene else {
            return wait;
        };
        for at in self
            .confirm_armed_at
            .into_iter()
            .chain(self.prior_stops.iter().map(|p| p.expires))
        {
            if at > now {
                until(at);
            }
        }
        if let PillState::Reviewing(prompt) = &scene.pill
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            let left = prompt.deadline.saturating_duration_since(now);
            until(
                prompt.deadline
                    - Duration::from_secs(left.saturating_sub(Duration::from_nanos(1)).as_secs()),
            );
        }
        if self.hidden == 0 {
            if self.pending_remap || self.deferred {
                until(now + FRAME);
            }
            if self.chrome.compact
                && let Some(deadline) = self.chrome.motion.next
            {
                until(deadline);
            }
            let partial = self.windows.supports_partial_canvas_updates();
            let continuous = !self.feedback_engine_active
                && self.live
                && !self.retired
                && self.context.presentation == HudPresentation::None
                && self.transient
                && (self.fading || self.shared.trail.lock().unwrap_or_else(|p| p.into_inner()).has_samples());
            if self.replay.is_some() || continuous || self.expanding_since.is_some() {
                until(self.next_frame);
            }
            if let Some(replay) = &self.replay {
                // Never sleep past the replay's remaining duration.
                until(self.next_frame.min(now + replay.remaining_duration(now)));
            }
            if !self.feedback_engine_active
                && let Some(at) = self.animation.deadline(self.next_frame, partial)
            {
                until(at);
            }
        }
        wait
    }

    fn refresh(
        &mut self,
        now: Instant,
        state: PillState,
        countdown: Option<String>,
        mut repaint: bool,
    ) -> ResultOf<()> {
        let partial = self.windows.supports_partial_canvas_updates();
        let live = self.live && !self.retired;
        let pending = live && self.shared.feedback.lock().unwrap_or_else(|p| p.into_inner()).has_pending();
        let trail = !self.feedback_engine_active
            && live
            && self.shared.trail.lock().unwrap_or_else(|p| p.into_inner()).has_samples();
        let expanding = self.expanding_since.is_some() && now >= self.next_frame;
        let tick = expanding
            || (now >= self.next_frame
                && (self.replay.is_some()
                    || (!self.feedback_engine_active
                        && live
                        && (self.animation.active() || self.fading || trail))))
            || self
                .animation
                .deadline(self.next_frame, partial)
                .is_some_and(|at| at <= now);
        if tick || pending {
            if tick {
                self.next_frame = now + FRAME;
            }
            let changed = self.accept_pending(self.context.generation_id);
            if changed
                && self.chrome.compact
                && matches!(state, PillState::Running | PillState::Listening)
            {
                self.chrome.motion.request_frame(now);
            }
            repaint |= expanding || (changed && !self.chrome.compact);
        }
        if self.chrome.compact {
            if let Ok(Some(p)) = self.windows.pointer_position()
                && let Some(layout) = self.layout.as_ref()
            {
                repaint |= self.chrome.hover(layout, Some(p));
            }
            repaint |= self.chrome.motion.next.is_some_and(|at| now >= at);
        }
        let feedback_due = self.feedback_last_render.is_none_or(|last| {
            now.saturating_duration_since(last) >= self.feedback_engine.min_frame_interval()
        });
        let feedback_tick = self.feedback_engine_active
            && (self.feedback_dirty_pending
                || !matches!(
                    self.feedback_engine.next_pacing(),
                    cua_hud_overlay::FramePacing::Idle
                ))
            && feedback_due;
        if repaint
            || tick
            || pending
            || feedback_tick
            || self.deferred
            || (self.pending_remap && self.animation.active())
        {
            self.paint(now, repaint || self.deferred, self.deferred)?;
            self.deferred = false;
            self.countdown = countdown;
        }
        if self.pending_remap
            && let Err(error) = self.set_mapped(true)
        {
            // A transient map failure must not terminate the polling worker.
            tracing::debug!(%error, "HUD remap still pending");
        }
        if let Err(error) = self.acknowledge_layout() {
            tracing::debug!(%error, "HUD presentation acknowledgement still pending");
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct PanelEvents(broadcast::Sender<PanelAction>);
impl Default for PanelEvents {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}
impl PanelEvents {
    pub(super) fn send(&self, action: PanelAction) {
        let _ = self.0.send(action);
    }
    pub(super) fn stream(&self) -> BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(item) => return Some((item, rx)),
                        Err(broadcast::error::RecvError::Closed) => return None,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    }
                }
            },
        ))
    }
}
