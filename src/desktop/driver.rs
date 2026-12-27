//! Native drivers speak physical pixels. This module owns observation identity,
//! serialization of primitives, and the lifetime of synthetic inputs.

use std::{
    collections::VecDeque,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::control::ActionPacing;

// Scope the observer to this action future, including its intermediate glide samples.
tokio::task_local! {
    // Trajectory rows already carry their own deadlines and interpolation.
    static SAMPLED: ();
    static MOVE_MOTION: CursorMotionPolicy;
    static MOTION: Box<dyn Fn((i32, i32)) + Send + Sync>;
    static DRIVER_FEEDBACK: Box<dyn Fn(DriverFeedbackEvent) + Send + Sync>;
}

impl dyn DesktopBackend {
    pub(crate) async fn with_sample_timing<T>(playback: impl Future<Output = T>) -> T {
        SAMPLED.scope((), playback).await
    }

    pub(crate) async fn with_cursor_motion<T>(
        motion: CursorMotionPolicy,
        action: impl Future<Output = T>,
    ) -> T {
        MOVE_MOTION.scope(motion, action).await
    }

    #[cfg(feature = "byok")]
    pub(crate) async fn with_motion_feedback<T>(
        send: impl Fn((i32, i32)) + Send + Sync + 'static,
        action: impl Future<Output = T>,
    ) -> T {
        MOTION.scope(Box::new(send), action).await
    }

    #[cfg(feature = "byok")]
    pub(crate) async fn with_driver_feedback<T>(
        send: impl Fn(DriverFeedbackEvent) + Send + Sync + 'static,
        action: impl Future<Output = T>,
    ) -> T {
        DRIVER_FEEDBACK.scope(Box::new(send), action).await
    }
}

fn emit_driver_feedback(event: DriverFeedbackEvent) {
    let _ = DRIVER_FEEDBACK.try_with(|send| send(event));
}

/// Process-wide callback fired once by the first successful pointer motion,
/// so consumers can observe motion latency without the driver depending on
/// the model layer.
static FIRST_MOTION_HOOK: OnceLock<fn()> = OnceLock::new();
static FIRST_MOTION_SEEN: AtomicBool = AtomicBool::new(false);

/// Register the observer invoked on the first successful pointer motion.
/// Returns `false` when a hook was already registered.
pub fn register_first_motion_hook(hook: fn()) -> bool {
    FIRST_MOTION_HOOK.set(hook).is_ok()
}

fn notify_first_motion() {
    if let Some(hook) = FIRST_MOTION_HOOK.get()
        && !FIRST_MOTION_SEEN.swap(true, Ordering::AcqRel)
    {
        hook();
    }
}

const HISTORY_LEN: usize = 16;
/// Maximum RGBA allocation retained by one backend, excluding caller-owned frames.
pub const FRAME_HISTORY_BYTES: usize = crate::frame::SOURCE_POOL_MAX_BYTES;

struct HistoryEntry {
    meta: ObservationMeta,
    active_window: Option<WindowInfo>,
    pointer: Option<PointerState>,
}

pub(super) trait Driver: Clone + Send + Sync + 'static {
    fn core(&self) -> &DesktopCore;
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError>;
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError>;
    fn captures_opaque_frames(&self) -> bool {
        false
    }
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError>;
    fn foreground_input_context(&self) -> (Option<String>, Option<bool>) {
        let app = self
            .active_window()
            .ok()
            .flatten()
            .and_then(|w| w.app);
        (app, None)
    }
    fn detects_password_focus(&self) -> bool {
        false
    }
    fn input_monitoring_permission(&self) -> Option<bool> {
        None
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError>;
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError>;
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError>;
    fn click_count(&self, _count: u8) {}
    fn wheel(&self, delta: i32) -> Result<(), DesktopError>;
    /// Normalize equivalent physical-key aliases (such as `ShiftLeft` and `shift`)
    /// into one canonical ledger name while keeping distinct physical keys separate.
    fn canonical_key(&self, key: &str) -> String {
        key.to_owned()
    }
    /// Optional cancellation-aware pre-key preparation invoked before locking
    /// `DesktopCore::held` and before the final pre-`SendInput` cancellation check.
    fn before_key_cancellable(
        &self,
        _key: &str,
        _pressed: bool,
        _is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), DesktopError> {
        Ok(())
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError>;
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// A layout-dependent key can leave modifiers down if rollback also fails.
    fn key_needs_release(&self, _key: &str) -> bool {
        false
    }
    fn type_text(&self, text: &str) -> impl Future<Output = Result<(), DesktopError>> + Send;
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    fn input_events_claiming(
        &self,
        _hotkeys: Arc<HotkeyClaims>,
    ) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events()
    }
    fn caps(&self) -> Capabilities;
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    fn list_windows(&self) -> impl Future<Output = Result<Option<Vec<FocusCandidate>>, DesktopError>> + Send {
        async { Ok(None) }
    }
    fn focus_window_by_id(&self, _id: &str) -> impl Future<Output = Result<bool, DesktopError>> + Send {
        async { Ok(false) }
    }
    fn record(&self, _primitive: Primitive) {}
    /// Optional backend-specific input release hook (e.g., Wayland Portal session
    /// release) invoked alongside [`DesktopCore::release`].
    fn release_backend_inputs(&self) -> Result<(), DesktopError> {
        Ok(())
    }
    /// Bounded accessibility summary of the target (or active foreground) window.
    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        _max_nodes: u32,
    ) -> impl Future<Output = cua_contract::AxSummary> + Send {
        async {
            cua_contract::AxSummary {
                status: cua_contract::AxStatus::Unavailable,
                detail: Some("Accessibility provider is unavailable on this desktop backend".into()),
                ..Default::default()
            }
        }
    }

    /// Bounded accessibility summary pushing both `max_nodes` and optional
    /// `max_depth` into the native traversal budget.
    fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        _max_depth: Option<u32>,
    ) -> impl Future<Output = cua_contract::AxSummary> + Send {
        self.accessibility_summary(window_id, max_nodes)
    }

    /// Bounded accessibility summary honoring the full resolved
    /// [`cua_contract::EffectiveA11yConfig`] (depth, nodes, text cap, timeout).
    fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> impl Future<Output = cua_contract::AxSummary> + Send {
        self.accessibility_summary_bounded(window_id, config.max_nodes, Some(config.max_depth))
    }

    fn foreground_window_id_hint(&self) -> Option<String> {
        None
    }
}

pub(super) async fn type_chars(
    text: &str,
    mut send: impl FnMut(char) -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    for ch in text.chars() {
        send(ch)?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct DesktopCore {
    history: Mutex<VecDeque<HistoryEntry>>,
    pool: Arc<crate::frame::SharedSourceFramePool>,
    sequence: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    interrupt: Mutex<CancellationToken>,
    held: Mutex<Vec<Held>>,
    cleanup_dirty: AtomicBool,
    scroll: AtomicI32,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Held {
    Button(MouseButton),
    Key(String),
}

impl Held {
    fn send(&self, driver: &impl Driver, down: bool) -> Result<(), DesktopError> {
        match self {
            Self::Button(b) => driver.button(*b, down),
            Self::Key(k) => driver.key(k, down),
        }
    }
}

impl DesktopCore {
    pub(super) fn wheel(&self, delta: i32) {
        self.scroll.fetch_add(delta, Ordering::Relaxed);
    }

    pub(super) fn observations(&self) -> Vec<Observation> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|entry| {
                let slot = self.pool.get(entry.meta.observation_id).ok()?;
                let frame = if slot.frame.dimensions() == entry.meta.frame_size {
                    Arc::clone(&slot.frame)
                } else {
                    Arc::new(
                        crate::frame::resize_rgba(
                            slot.frame.as_ref(),
                            entry.meta.frame_size.0,
                            entry.meta.frame_size.1,
                            cua_contract::ResizeFilter::FastBilinear,
                        )
                        .ok()?,
                    )
                };
                Some(Observation {
                    observation_id: entry.meta.observation_id,
                    captured_at: entry.meta.captured_at,
                    bounds: entry.meta.bounds,
                    frame,
                    monitors: entry.meta.monitors.clone(),
                    active_window: entry.active_window.clone(),
                    pointer: entry.pointer,
                })
            })
            .collect()
    }

    pub(super) fn pool(&self) -> Arc<crate::frame::SharedSourceFramePool> {
        Arc::clone(&self.pool)
    }

    pub(super) fn held_inputs(&self) -> cua_contract::HeldInputs {
        let held = self.held();
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        for item in held {
            match item {
                Held::Key(k) => keys.push(k),
                Held::Button(b) => buttons.push(b),
            }
        }
        cua_contract::HeldInputs { keys, buttons }
    }

    pub(super) fn metadata(&self) -> Vec<ObservationMeta> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|slot| slot.meta.clone())
            .collect()
    }

    pub(super) fn held(&self) -> Vec<Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Release recorded inputs in reverse press order. A failed release must
    /// not strand the other inputs, and stays tracked for a later attempt.
    fn release_held(driver: &impl Driver, held: &mut Vec<Held>) -> Result<(), DesktopError> {
        let mut error = None;
        for i in (0..held.len()).rev() {
            match held[i].send(driver, false) {
                Ok(()) => {
                    held.remove(i);
                }
                Err(e) => error = Some(e),
            }
        }
        driver.click_count(0);
        error.map_or(Ok(()), Err)
    }

    fn release(&self, driver: &impl Driver) -> Result<(), DesktopError> {
        // A poisoned ledger is recovered, not trusted: recorded inputs are
        // still released in reverse order, and clean state is rebuilt only
        // once every release succeeds.
        let poisoned = self.held.is_poisoned();
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let held_result = Self::release_held(driver, &mut held);
        let backend_result = driver.release_backend_inputs();
        let result = held_result.and(backend_result);
        if result.is_ok() && held.is_empty() {
            if poisoned {
                self.held.clear_poison();
            }
            self.cleanup_dirty.store(false, Ordering::Release);
        } else {
            self.cleanup_dirty.store(true, Ordering::Release);
        }
        result
    }

    /// Clone the current interrupt token. A poisoned lock yields its inner
    /// token, cancels it, and installs a fresh one so stale state cannot keep
    /// an action live.
    fn interrupt_token(&self) -> CancellationToken {
        match self.interrupt.lock() {
            Ok(interrupt) => interrupt.clone(),
            Err(poisoned) => {
                let mut interrupt = poisoned.into_inner();
                let stale = std::mem::replace(&mut *interrupt, CancellationToken::new());
                let fresh = interrupt.clone();
                drop(interrupt);
                stale.cancel();
                self.interrupt.clear_poison();
                fresh
            }
        }
    }

    /// Replace and cancel the current interrupt token so pending actions stop
    /// and later actions start on a fresh token.
    fn cancel_interrupt(&self) {
        let stale = match self.interrupt.lock() {
            Ok(mut interrupt) => std::mem::replace(&mut *interrupt, CancellationToken::new()),
            Err(poisoned) => {
                let mut interrupt = poisoned.into_inner();
                let stale = std::mem::replace(&mut *interrupt, CancellationToken::new());
                drop(interrupt);
                self.interrupt.clear_poison();
                stale
            }
        };
        stale.cancel();
    }

    fn resolve(&self, id: u64, monitors: &[MonitorInfo]) -> Result<Rect, DesktopError> {
        self.pool.retain_monitors(monitors);
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.retain(|o| o.meta.monitors == monitors);
        history
            .iter()
            .find(|o| o.meta.observation_id == id)
            .map(|o| o.meta.bounds)
            .ok_or(DesktopError::StaleObservation(id))
    }
}

fn observe(driver: &impl Driver, request: CaptureRequest) -> Result<Observation, DesktopError> {
    observe_inner(driver, request, true)
}

fn observe_inner(driver: &impl Driver, request: CaptureRequest, publish: bool) -> Result<Observation, DesktopError> {
    let monitors = driver.monitors()?;
    let bounds = CoordinateMapper::new(monitors.clone())?.bounds(request.monitor_id.as_deref())?;
    let (w, h) = request.max_size.unwrap_or((bounds.width, bounds.height));
    if w == 0 || h == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    let native_frame = driver.capture(bounds)?;
    let captured_at = Instant::now();
    let active_window = driver.active_window()?;
    if native_frame.dimensions() != (bounds.width, bounds.height) || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: if publish {
                driver.core().scroll.swap(0, Ordering::Relaxed)
            } else {
                driver.core().scroll.load(Ordering::Relaxed)
            },
        })
    });
    let resize_if_needed = |source: &RgbaImage| -> Result<Option<RgbaImage>, DesktopError> {
        crate::frame::fit_rgba_inside_with_opacity(
            source,
            Some((w, h)),
            cua_contract::ResizeFilter::FastBilinear,
            driver.captures_opaque_frames(),
        )
        .map_err(DesktopError::Backend)
    };
    if !publish {
        let delivered = resize_if_needed(&native_frame)?.unwrap_or(native_frame);
        return Ok(Observation {
            observation_id: 0,
            captured_at,
            bounds,
            frame: Arc::new(delivered),
            monitors,
            active_window,
            pointer,
        });
    }
    let core = driver.core();
    let observation_id = core.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    let native_arc = Arc::new(native_frame);
    let native_obs = Observation {
        observation_id,
        captured_at,
        bounds,
        frame: Arc::clone(&native_arc),
        monitors: monitors.clone(),
        active_window: active_window.clone(),
        pointer,
    };
    // Retain the native undownsampled raster in the shared source pool so
    // same-frame HD zoom crops directly from full resolution. A single frame
    // larger than the pool budget is retained as the sole slot.
    let _ = core.pool.insert(&native_obs, 0);
    let delivered_arc = match resize_if_needed(native_arc.as_ref())? {
        Some(resized) => Arc::new(resized),
        None => native_arc,
    };
    let mut history = core.history.lock().unwrap_or_else(|e| e.into_inner());
    history.retain(|o| o.meta.monitors == monitors);
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(HistoryEntry {
        meta: ObservationMeta {
            observation_id,
            captured_at,
            bounds,
            frame_size: delivered_arc.dimensions(),
            monitor_id: request.monitor_id,
            monitors: monitors.clone(),
        },
        active_window: active_window.clone(),
        pointer,
    });
    Ok(Observation {
        observation_id,
        captured_at,
        bounds,
        frame: delivered_arc,
        monitors,
        active_window,
        pointer,
    })
}

/// Drop runs on task abort too, including while a drag is asleep between samples.
struct Action<'a, D: Driver> {
    driver: &'a D,
    token: CancellationToken,
    interrupted: CancellationToken,
    armed: bool,
    pacing: ActionPacing,
}

impl<D: Driver> Drop for Action<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.driver.core().release(self.driver);
        }
    }
}

/// Compute exact logical-point travel distance across heterogeneous/mixed-DPI
/// monitors by clipping segment `from -> to` against every monitor's physical
/// rect (Liang-Barsky) and dividing each covered sub-segment by that display's
/// `scale_factor` (H04).
fn piecewise_logical_distance(
    from: (i32, i32),
    to: (i32, i32),
    monitors: &[MonitorInfo],
) -> f64 {
    let x0 = f64::from(from.0);
    let y0 = f64::from(from.1);
    let dx = f64::from(to.0) - x0;
    let dy = f64::from(to.1) - y0;
    let total_phys = dx.hypot(dy);
    if total_phys <= 0.0 {
        return 0.0;
    }
    let mut intervals: Vec<(f64, f64, f64)> = Vec::new();
    for m in monitors {
        let scale = if m.scale_factor.is_finite() && m.scale_factor > 0.0 {
            m.scale_factor
        } else {
            1.0
        };
        let min_x = f64::from(m.bounds.x);
        let max_x = f64::from(m.bounds.x) + f64::from(m.bounds.width);
        let min_y = f64::from(m.bounds.y);
        let max_y = f64::from(m.bounds.y) + f64::from(m.bounds.height);
        let mut t0 = 0.0_f64;
        let mut t1 = 1.0_f64;
        let mut clip = |p: f64, q: f64, strict_upper: bool| -> bool {
            if p.abs() <= f64::EPSILON {
                if strict_upper { q > 0.0 } else { q >= 0.0 }
            } else {
                let r = q / p;
                if p < 0.0 {
                    if r > t1 {
                        return false;
                    }
                    if r > t0 {
                        t0 = r;
                    }
                } else {
                    if r < t0 {
                        return false;
                    }
                    if r < t1 {
                        t1 = r;
                    }
                }
                true
            }
        };
        // Monitor bounds are half-open `[min_x, max_x) x [min_y, max_y)` (matching `Rect::contains`):
        // a segment parallel to an upper edge `x == max_x` or `y == max_y` belongs strictly to
        // the adjacent monitor whose lower edge begins there, independent of monitor order (H04).
        if clip(-dx, x0 - min_x, false)
            && clip(dx, max_x - x0, true)
            && clip(-dy, y0 - min_y, false)
            && clip(dy, max_y - y0, true)
            && t1 > t0
        {
            intervals.push((t0, t1, scale));
        }
    }
    if intervals.is_empty() {
        return total_phys;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut cursor_t = 0.0_f64;
    let mut logical = 0.0_f64;
    for (start, end, scale) in intervals {
        if start > cursor_t {
            // Uncovered virtual gap counted at 1.0 scale.
            logical += (start - cursor_t) * total_phys;
            cursor_t = start;
        }
        if end > cursor_t {
            logical += (end - cursor_t) * total_phys / scale.max(0.5);
            cursor_t = end;
        }
    }
    if cursor_t < 1.0 {
        logical += (1.0 - cursor_t) * total_phys;
    }
    logical
}

impl<D: Driver> Action<'_, D> {
    fn check(&self) -> Result<(), DesktopError> {
        if self.token.is_cancelled() || self.interrupted.is_cancelled() {
            Err(DesktopError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn set(&self, input: Held, pressed: bool) -> Result<(), DesktopError> {
        let input = match input {
            Held::Key(key) => Held::Key(self.driver.canonical_key(&key)),
            other => other,
        };
        if pressed && let Held::Key(key) = &input {
            self.check()?;
            let is_cancelled = || self.token.is_cancelled() || self.interrupted.is_cancelled();
            self.driver.before_key_cancellable(key, true, &is_cancelled)?;
            self.check()?;
        }
        let mut held = match self.driver.core().held.lock() {
            Ok(held) => held,
            Err(poisoned) => {
                // A poisoned ledger cannot be trusted to match the desktop.
                // Release everything it still records in reverse order,
                // rebuild clean state once that succeeds, and refuse new
                // presses on this call. Failed releases stay tracked for retry.
                let mut held = poisoned.into_inner();
                let cleanup = DesktopCore::release_held(self.driver, &mut held);
                let empty = held.is_empty();
                drop(held);
                if cleanup.is_ok() && empty {
                    self.driver.core().held.clear_poison();
                }
                self.check()?;
                cleanup?;
                if pressed {
                    return Err(DesktopError::Backend(
                        "input ledger recovered after panic; retry input".into(),
                    ));
                }
                return Ok(());
            }
        };
        self.check()?;
        if pressed {
            if held.contains(&input) {
                return Err(DesktopError::InvalidInput(format!("duplicate {input:?}")));
            }
            let result = input.send(self.driver, true);
            if result.is_ok() || matches!(&input, Held::Key(key) if self.driver.key_needs_release(key)) {
                held.push(input);
            }
            result?;
        } else {
            input.send(self.driver, false)?;
            held.retain(|v| v != &input);
        }
        Ok(())
    }

    fn resolve_current(&self, id: u64) -> Result<Rect, DesktopError> {
        self.driver.core().resolve(id, &self.driver.monitors()?)
    }

    fn motion(&self, point: (i32, i32)) -> Result<(), DesktopError> {
        self.check()?;
        self.driver.move_to(point.0, point.1)?;
        // Form B (`byok`) keeps recording model-motor fluidity telemetry in
        // the task-local motion trace; Form A has no `models` dependency.
        #[cfg(feature = "byok")]
        crate::models::motor::telemetry::record_first_motion();
        notify_first_motion();
        let _ = MOTION.try_with(|send| send(point));
        Ok(())
    }

    async fn wait_until(&self, deadline: Instant) -> Result<(), DesktopError> {
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(DesktopError::Cancelled),
            _ = self.interrupted.cancelled() => Err(DesktopError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Ok(()),
        }
    }

    async fn glide_to(
        &self,
        id: u64,
        target: (i32, i32),
        monitors: &[MonitorInfo],
        is_explicit_move: bool,
    ) -> Result<(), DesktopError> {
        let motion_policy = if is_explicit_move {
            MOVE_MOTION
                .try_with(|m| *m)
                .unwrap_or(CursorMotionPolicy::Pacing)
        } else {
            CursorMotionPolicy::Pacing
        };
        if matches!(motion_policy, CursorMotionPolicy::Instant) {
            return self.motion(target);
        }
        let Some((x, y, ..)) = self.driver.pointer()? else {
            return self.motion(target);
        };
        if (x, y) == target {
            return Ok(());
        }
        let dx = f64::from(target.0) - f64::from(x);
        let dy = f64::from(target.1) - f64::from(y);
        if dx.hypot(dy) <= 3.0 {
            return self.motion(target);
        }
        self.travel_with_hook(id, (x, y), target, monitors, None, is_explicit_move)
            .await
    }

    async fn travel_with_hook(
        &self,
        id: u64,
        from: (i32, i32),
        to: (i32, i32),
        monitors: &[MonitorInfo],
        drag_button: Option<MouseButton>,
        is_explicit_move: bool,
    ) -> Result<(), DesktopError> {
        if from == to {
            return Ok(());
        }
        let motion_policy = if is_explicit_move {
            MOVE_MOTION
                .try_with(|m| *m)
                .unwrap_or(CursorMotionPolicy::Pacing)
        } else {
            CursorMotionPolicy::Pacing
        };
        let dx = f64::from(to.0) - f64::from(from.0);
        let dy = f64::from(to.1) - f64::from(from.1);
        let physical_dist = dx.hypot(dy);
        let (duration, linear_easing) = match motion_policy {
            CursorMotionPolicy::Instant => {
                self.resolve_current(id)?;
                self.motion(to)?;
                if let Some(button) = drag_button {
                    emit_driver_feedback(DriverFeedbackEvent::DragMove { pixel: to, button });
                }
                return Ok(());
            }
            CursorMotionPolicy::Logarithmic { .. } | CursorMotionPolicy::Linear { .. } => {
                // Exact piecewise per-monitor logical distance across mixed-DPI topologies (H04).
                let logical_dist = piecewise_logical_distance(from, to, monitors);
                let secs = motion_policy.duration_secs(logical_dist);
                if secs <= 0.002 {
                    self.resolve_current(id)?;
                    self.motion(to)?;
                    if let Some(button) = drag_button {
                        emit_driver_feedback(DriverFeedbackEvent::DragMove { pixel: to, button });
                    }
                    return Ok(());
                }
                (
                    Duration::from_secs_f64(secs),
                    matches!(motion_policy, CursorMotionPolicy::Linear { .. }),
                )
            }
            CursorMotionPolicy::Pacing => {
                let base_ms = (90.0 + 0.20 * physical_dist).clamp(90.0, 220.0).round() as u64;
                let duration_ms = match self.pacing {
                    ActionPacing::Calm => base_ms * 3 / 2,
                    ActionPacing::Standard => base_ms,
                    ActionPacing::Fast => base_ms / 3,
                };
                (Duration::from_millis(duration_ms), false)
            }
        };
        let duration_nanos = duration.as_nanos();
        let steps = ((duration.as_secs_f64() * 60.0).ceil() as u64).max(1);
        let started = Instant::now();
        let mut last = from;
        for i in 1..=steps {
            // Anchor every sample to the start so a slow backend never accumulates delay.
            let nanos = duration_nanos.saturating_mul(u128::from(i)) / u128::from(steps);
            let deadline = started + Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64);
            if i < steps && Instant::now() > deadline {
                continue;
            }
            self.wait_until(deadline).await?;
            if i == steps {
                break;
            }

            let t = i as f64 / steps as f64;
            let eased = if linear_easing {
                t
            } else {
                match (motion_policy, self.pacing) {
                    (CursorMotionPolicy::Logarithmic { .. }, _) | (_, ActionPacing::Calm) => {
                        t * t * (3.0 - 2.0 * t)
                    }
                    (_, ActionPacing::Standard | ActionPacing::Fast) => 1.0 - (1.0 - t).powi(2),
                }
            };
            let point = (
                (f64::from(from.0) + dx * eased).round() as i32,
                (f64::from(from.1) + dy * eased).round() as i32,
            );
            if point == last || point == to {
                continue;
            }
            if !monitors.is_empty() && !monitors.iter().any(|m| m.bounds.contains(point.0, point.1)) {
                continue;
            }
            self.motion(point)?;
            if let Some(button) = drag_button {
                emit_driver_feedback(DriverFeedbackEvent::DragMove { pixel: point, button });
            }
            last = point;
        }
        // The display layout may have changed while this action was asleep.
        self.resolve_current(id)?;
        self.motion(to)?;
        if let Some(button) = drag_button {
            emit_driver_feedback(DriverFeedbackEvent::DragMove { pixel: to, button });
        }
        Ok(())
    }

    async fn run(&self, id: u64, p: &Primitive) -> Result<(), DesktopError> {
        self.check()?;
        let core = self.driver.core();
        if core.cleanup_dirty.load(Ordering::Acquire) || core.held.is_poisoned() {
            let was_poisoned = core.held.is_poisoned();
            core.release(self.driver)?;
            if was_poisoned && !matches!(p, Primitive::Release { .. } | Primitive::KeyUp { .. }) {
                return Err(DesktopError::Backend(
                    "input ledger recovered after panic; retry input".into(),
                ));
            }
        }
        // In-place release primitives carry no screen coordinates and must not depend
        // on historical observation geometry or display topology.
        match p {
            Primitive::Release { button } => {
                self.set(Held::Button(*button), false)?;
                let pixel = self
                    .driver
                    .pointer()
                    .ok()
                    .flatten()
                    .map(|(x, y, ..)| (x, y));
                emit_driver_feedback(DriverFeedbackEvent::Button {
                    pixel,
                    button: *button,
                    pressed: false,
                });
                return self.check();
            }
            Primitive::KeyUp { key } => {
                if key.trim().is_empty() {
                    return Err(DesktopError::InvalidInput("key".into()));
                }
                self.set(Held::Key(key.clone()), false)?;
                return self.check();
            }
            _ => {}
        }
        let monitors = self.driver.monitors()?;
        let bounds = self.driver.core().resolve(id, &monitors)?;
        let target_pixel = |point: NormPoint| {
            let (x, y) = point.to_pixel(bounds)?;
            if !monitors.iter().any(|monitor| monitor.bounds.contains(x, y)) {
                return Err(DesktopError::InvalidInput("Target outside active displays".into()));
            }
            Ok((x, y))
        };
        let sampled = SAMPLED.try_with(|_| ()).is_ok();
        match p {
            Primitive::Move { point } => {
                let target = target_pixel(*point)?;
                if sampled {
                    self.motion(target)?;
                } else {
                    self.glide_to(id, target, &monitors, true).await?;
                }
            }
            Primitive::Press { button } => {
                self.set(Held::Button(*button), true)?;
                let pixel = self
                    .driver
                    .pointer()
                    .ok()
                    .flatten()
                    .map(|(x, y, ..)| (x, y));
                emit_driver_feedback(DriverFeedbackEvent::Button {
                    pixel,
                    button: *button,
                    pressed: true,
                });
            }
            Primitive::Release { .. } | Primitive::KeyUp { .. } => {
                unreachable!("in-place release primitives are dispatched before resolve")
            }
            Primitive::Click { point, button, count } => {
                if *count == 0 {
                    return Err(DesktopError::InvalidInput("count=0".into()));
                }
                let target = target_pixel(*point)?;
                self.glide_to(id, target, &monitors, false).await?;
                tokio::task::yield_now().await;
                let (hover, hold) = match self.pacing {
                    ActionPacing::Calm => (300, 32),
                    ActionPacing::Standard => (24, 16),
                    ActionPacing::Fast => (4, 4),
                };
                let mut next_press = Instant::now() + Duration::from_millis(hover);
                for i in 1..=*count {
                    self.wait_until(next_press).await?;
                    self.resolve_current(id)?;
                    if self.pacing == ActionPacing::Calm
                        && !self.driver.pointer()?.is_some_and(|(x, y, ..)| {
                            f64::from(x.abs_diff(target.0)).hypot(f64::from(y.abs_diff(target.1))) < 3.0
                        })
                    {
                        return Err(DesktopError::Cancelled);
                    }
                    self.driver.click_count(i);
                    self.set(Held::Button(*button), true)?;
                    emit_driver_feedback(DriverFeedbackEvent::ClickPress {
                        pixel: target,
                        button: *button,
                    });
                    let pressed = Instant::now();
                    next_press = pressed + Duration::from_millis(50);
                    self.wait_until(pressed + Duration::from_millis(hold)).await?;
                    self.set(Held::Button(*button), false)?;
                }
                self.driver.click_count(0);
            }
            Primitive::Drag { from, to, button } => {
                let from = target_pixel(*from)?;
                let to = target_pixel(*to)?;
                self.glide_to(id, from, &monitors, false).await?;
                self.set(Held::Button(*button), true)?;
                emit_driver_feedback(DriverFeedbackEvent::DragStart {
                    pixel: from,
                    button: *button,
                });
                let drag_res = self
                    .travel_with_hook(id, from, to, &monitors, Some(*button), false)
                    .await;
                if let Err(err) = drag_res {
                    let end_px = self
                        .driver
                        .pointer()
                        .ok()
                        .flatten()
                        .map_or(from, |(x, y, ..)| (x, y));
                    emit_driver_feedback(DriverFeedbackEvent::DragEnd {
                        pixel: end_px,
                        button: *button,
                    });
                    return Err(err);
                }
                self.set(Held::Button(*button), false)?;
                emit_driver_feedback(DriverFeedbackEvent::DragEnd {
                    pixel: to,
                    button: *button,
                });
            }
            Primitive::Scroll { target, delta } => {
                let target = target_pixel(*target)?;
                if !sampled {
                    self.glide_to(id, target, &monitors, false).await?;
                }
                tokio::task::yield_now().await;
                self.check()?;
                self.resolve_current(id)?;
                for i in 0..delta.unsigned_abs() {
                    if i > 0 {
                        self.wait_until(Instant::now() + Duration::from_millis(12)).await?;
                        self.resolve_current(id)?;
                    }
                    self.check()?;
                    self.driver.wheel(delta.signum())?;
                    self.driver.core().wheel(delta.signum());
                }
            }
            Primitive::Key { chord } => {
                if chord.is_empty() || chord.iter().any(String::is_empty) {
                    return Err(DesktopError::InvalidInput("chord".into()));
                }
                for key in chord {
                    self.set(Held::Key(key.clone()), true)?;
                    tokio::task::yield_now().await;
                }
                for key in chord.iter().rev() {
                    self.set(Held::Key(key.clone()), false)?;
                }
            }
            Primitive::KeyDown { key } => {
                if key.trim().is_empty() {
                    return Err(DesktopError::InvalidInput("key".into()));
                }
                self.set(Held::Key(key.clone()), true)?;
            }
            Primitive::Text(text) => {
                tokio::select! {
                    biased;
                    _ = self.token.cancelled() => return Err(DesktopError::Cancelled),
                    _ = self.interrupted.cancelled() => return Err(DesktopError::Cancelled),
                    result = self.driver.type_text(text) => result?,
                }
            }
        }
        self.check()
    }
}

fn display_topology_sync(driver: &impl Driver) -> Result<cua_contract::DisplayTopology, DesktopError> {
    let monitors = driver.monitors()?;
    let bounds = CoordinateMapper::new(monitors.clone())?.bounds(None)?;
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: driver.core().scroll.load(Ordering::Relaxed),
        })
    });
    let topology_hash = crate::frame::topology_hash(
        &monitors,
        (bounds.width, bounds.height),
        (bounds.width, bounds.height),
    );
    Ok(cua_contract::DisplayTopology {
        bounds,
        monitors,
        pointer,
        topology_hash,
    })
}

fn capture_staged_sync(driver: &impl Driver, request: CaptureRequest) -> Result<StagedObservation, DesktopError> {
    let monitors = driver.monitors()?;
    let bounds = CoordinateMapper::new(monitors.clone())?.bounds(request.monitor_id.as_deref())?;
    let (w, h) = request.max_size.unwrap_or((bounds.width, bounds.height));
    if w == 0 || h == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    let native_frame = driver.capture(bounds)?;
    let captured_at = Instant::now();
    let active_window = driver.active_window()?;
    if native_frame.dimensions() != (bounds.width, bounds.height) || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: driver.core().scroll.load(Ordering::Relaxed),
        })
    });
    let source_digest = xxhash_rust::xxh3::xxh3_128(native_frame.as_raw());
    let native_arc = Arc::new(native_frame);
    let delivered_frame = match crate::frame::fit_rgba_inside_with_opacity(
        native_arc.as_ref(),
        Some((w, h)),
        cua_contract::ResizeFilter::FastBilinear,
        driver.captures_opaque_frames(),
    )
    .map_err(DesktopError::Backend)?
    {
        Some(resized) => Arc::new(resized),
        None => Arc::clone(&native_arc),
    };
    Ok(StagedObservation {
        captured_at,
        bounds,
        native_frame: native_arc,
        delivered_frame,
        source_digest,
        monitor_id: request.monitor_id,
        monitors,
        active_window,
        pointer,
    })
}

fn commit_staged_sync(driver: &impl Driver, mut staged: StagedObservation) -> Result<Observation, DesktopError> {
    let current_monitors = driver.monitors()?;
    if staged.monitors != current_monitors {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let core = driver.core();
    let scroll = core.scroll.swap(0, Ordering::Relaxed);
    if let Some(pointer) = staged.pointer.as_mut() {
        pointer.scroll = scroll;
    }
    let observation_id = core.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    let native_obs = Observation {
        observation_id,
        captured_at: staged.captured_at,
        bounds: staged.bounds,
        frame: Arc::clone(&staged.native_frame),
        monitors: staged.monitors.clone(),
        active_window: staged.active_window.clone(),
        pointer: staged.pointer,
    };
    let _ = core.pool.insert_prehashed(&native_obs, 0, staged.source_digest);
    let mut history = core.history.lock().unwrap_or_else(|e| e.into_inner());
    history.retain(|o| o.meta.monitors == staged.monitors);
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(HistoryEntry {
        meta: ObservationMeta {
            observation_id,
            captured_at: staged.captured_at,
            bounds: staged.bounds,
            frame_size: staged.delivered_frame.dimensions(),
            monitor_id: staged.monitor_id,
            monitors: staged.monitors.clone(),
        },
        active_window: staged.active_window.clone(),
        pointer: staged.pointer,
    });
    Ok(Observation {
        observation_id,
        captured_at: staged.captured_at,
        bounds: staged.bounds,
        frame: staged.delivered_frame,
        monitors: staged.monitors,
        active_window: staged.active_window,
        pointer: staged.pointer,
    })
}

fn observe_passive_roi_sync(
    driver: &impl Driver,
    request: CaptureRequest,
    roi: Rect,
) -> Result<super::PassiveRoiCapture, DesktopError> {
    let monitors = driver.monitors()?;
    let source_bounds = CoordinateMapper::new(monitors.clone())?.bounds(request.monitor_id.as_deref())?;
    crate::frame::validate_roi(source_bounds, roi)
        .map_err(|err| DesktopError::InvalidInput(err.to_string()))?;
    if let Some((w, h)) = request.max_size
        && (w == 0 || h == 0)
    {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    // Forward the exact physical ROI rectangle directly to `driver.capture(roi)`
    // instead of BitBlting the full display and discarding surrounding pixels.
    let roi_frame = driver.capture(roi)?;
    let captured_at = Instant::now();
    let active_window = driver.active_window()?;
    if roi_frame.dimensions() != (roi.width, roi.height) || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(source_bounds, x, y).ok()?,
            left,
            right,
            scroll: driver.core().scroll.load(Ordering::Relaxed),
        })
    });
    let delivered = match crate::frame::fit_rgba_inside_with_opacity(
        &roi_frame,
        request.max_size,
        cua_contract::ResizeFilter::FastBilinear,
        driver.captures_opaque_frames(),
    )
    .map_err(DesktopError::Backend)?
    {
        Some(resized) => resized,
        None => roi_frame,
    };
    Ok(super::PassiveRoiCapture {
        observation: Observation {
            observation_id: 0,
            captured_at,
            bounds: source_bounds,
            frame: Arc::new(delivered),
            monitors,
            active_window,
            pointer,
        },
        captured_roi: roi,
    })
}

impl<D: Driver> DesktopBackend for D {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe(&driver, request))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn observe_passive(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe_inner(&driver, request, false))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn observe_passive_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> BoxFuture<'_, Result<super::PassiveRoiCapture, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe_passive_roi_sync(&driver, request, roi))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn captures_opaque_frames(&self) -> bool {
        Driver::captures_opaque_frames(self)
    }

    fn display_topology(&self) -> BoxFuture<'_, Result<cua_contract::DisplayTopology, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || display_topology_sync(&driver))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn supports_staged_observe(&self) -> bool {
        true
    }

    fn capture_staged(&self, request: CaptureRequest) -> BoxFuture<'_, Result<StagedObservation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || capture_staged_sync(&driver, request))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn commit_staged(&self, staged: StagedObservation) -> Result<Observation, DesktopError> {
        commit_staged_sync(self, staged)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(observation_id, primitive, ActionPacing::Standard, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let core = self.core();
        let interrupted = core.interrupt_token();
        Box::pin(async move {
            let _serial = core.actions.lock().await;
            let started_at = Instant::now();
            let mut action = Action {
                driver: self,
                token,
                interrupted,
                armed: true,
                pacing,
            };
            let result = action.run(observation_id, &primitive).await;
            action.armed = false;
            if let Err(e) = result {
                core.release(self)?;
                return Err(e);
            }
            self.record(primitive);
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events()
    }

    fn events_claiming(&self, hotkeys: Arc<HotkeyClaims>) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events_claiming(hotkeys)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            driver.core().cancel_interrupt();
            tokio::task::spawn_blocking(move || driver.core().release(&driver))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.caps()
    }

    fn paste_chord(&self) -> Vec<String> {
        Driver::paste_chord(self)
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Driver::capture_backend(self)
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(Driver::list_windows(self))
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move { Driver::focus_window_by_id(self, &id).await })
    }

    fn source_frame_pool(&self) -> Option<Arc<crate::frame::SharedSourceFramePool>> {
        Some(self.core().pool())
    }

    fn held_inputs(&self) -> cua_contract::HeldInputs {
        self.core().held_inputs()
    }

    fn foreground_input_context(&self) -> (Option<String>, Option<bool>) {
        Driver::foreground_input_context(self)
    }

    fn detects_password_focus(&self) -> bool {
        Driver::detects_password_focus(self)
    }

    fn input_monitoring_permission(&self) -> Option<bool> {
        Driver::input_monitoring_permission(self)
    }

    fn accessibility_summary(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        let window_id = window_id.map(str::to_owned);
        Box::pin(async move { Driver::accessibility_summary(self, window_id.as_deref(), max_nodes).await })
    }

    fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        max_depth: Option<u32>,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        let window_id = window_id.map(str::to_owned);
        Box::pin(async move {
            Driver::accessibility_summary_bounded(self, window_id.as_deref(), max_nodes, max_depth).await
        })
    }

    fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        let window_id = window_id.map(str::to_owned);
        Box::pin(async move {
            Driver::accessibility_summary_with_config(self, window_id.as_deref(), config).await
        })
    }

    fn foreground_window_id_hint(&self) -> Option<String> {
        Driver::foreground_window_id_hint(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Default)]
    struct PartialPress {
        desktop: FakeDesktop,
        modifier_down: Arc<AtomicBool>,
        can_release: Arc<AtomicBool>,
    }

    impl Driver for PartialPress {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            assert_eq!(key, "!");
            if pressed {
                // Shift succeeded, then the symbol and the rollback both failed.
                self.modifier_down.store(true, Ordering::Relaxed);
            } else if self.can_release.load(Ordering::Relaxed) {
                assert!(self.modifier_down.swap(false, Ordering::Relaxed), "released twice");
                return Ok(());
            }
            Err(DesktopError::Backend("partial chord".into()))
        }
        fn key_needs_release(&self, _: &str) -> bool {
            self.modifier_down.load(Ordering::Relaxed)
        }
        async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn release_all_retries_residual_strokes_after_a_failed_press_and_rollback() {
        let driver = PartialPress::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let chord = Primitive::Key {
            chord: vec!["!".into()],
        };
        assert!(
            driver
                .apply(frame.observation_id, chord, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(driver.modifier_down.load(Ordering::Relaxed));
        assert!(driver.release_all_inputs().await.is_err());
        driver.can_release.store(true, Ordering::Relaxed);
        driver.release_all_inputs().await.unwrap();
        assert!(!driver.modifier_down.load(Ordering::Relaxed));
        driver.release_all_inputs().await.unwrap();
    }

    static HOOK_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn count_first_motion() {
        HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    fn poison<T>(mutex: &Mutex<T>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("poison lock for test");
        }));
        assert!(mutex.is_poisoned());
    }

    #[derive(Clone, Default)]
    struct FlakyRelease {
        desktop: FakeDesktop,
        fail_release: Arc<AtomicBool>,
        released: Arc<Mutex<Vec<MouseButton>>>,
    }

    impl Driver for FlakyRelease {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            self.desktop.pointer()
        }
        fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
            self.desktop.move_to(x, y)
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            if !pressed {
                if self.fail_release.load(Ordering::Relaxed) {
                    return Err(DesktopError::Backend("release failed".into()));
                }
                self.released.lock().unwrap().push(button);
            }
            self.desktop.button(button, pressed)
        }
        fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
            self.desktop.wheel(delta)
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            self.desktop.key(key, pressed)
        }
        async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
            self.desktop.type_text(text).await
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.desktop.input_events()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_motion_hook_fires_once_on_pointer_motion() {
        assert!(register_first_motion_hook(count_first_motion));
        let driver = FakeDesktop::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        driver
            .apply(
                frame.observation_id,
                Primitive::Move {
                    point: NormPoint { x: 0.5, y: 0.5 },
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        // Another test may supply the first motion after registration, so the
        // process-wide count is exactly one either way.
        assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 1);
        driver
            .apply(
                frame.observation_id,
                Primitive::Move {
                    point: NormPoint { x: 0.25, y: 0.25 },
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn poisoned_held_ledger_releases_inputs_and_recovers_after_cleanup() {
        let driver = FakeDesktop::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_buttons(), [MouseButton::Left]);

        poison(&driver.core().held);
        let refused = driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Right,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(refused, Err(DesktopError::Backend(_))));
        assert!(driver.held_buttons().is_empty());
        assert!(!driver.core().held.is_poisoned());
        let (_, _, left, right) = driver.pointer().unwrap().unwrap();
        assert!(!left && !right, "recorded button was released");

        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Right,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_buttons(), [MouseButton::Right]);
        driver.release_all_inputs().await.unwrap();
        assert!(driver.held_buttons().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn poisoned_held_ledger_keeps_failed_releases_for_retry() {
        let driver = FlakyRelease::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        for button in [MouseButton::Left, MouseButton::Right] {
            driver
                .apply(
                    frame.observation_id,
                    Primitive::Press { button },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        assert_eq!(driver.desktop.held_buttons(), [MouseButton::Left, MouseButton::Right]);

        poison(&driver.core().held);
        driver.fail_release.store(true, Ordering::Relaxed);
        assert!(
            driver
                .apply(
                    frame.observation_id,
                    Primitive::Press {
                        button: MouseButton::Middle,
                    },
                    CancellationToken::new(),
                )
                .await
                .is_err()
        );
        assert_eq!(driver.desktop.held_buttons(), [MouseButton::Left, MouseButton::Right]);
        assert!(driver.released.lock().unwrap().is_empty());

        driver.fail_release.store(false, Ordering::Relaxed);
        driver.release_all_inputs().await.unwrap();
        assert!(driver.desktop.held_buttons().is_empty());
        assert_eq!(
            *driver.released.lock().unwrap(),
            [MouseButton::Right, MouseButton::Left]
        );
        assert!(!driver.core().held.is_poisoned());
    }

    #[tokio::test(start_paused = true)]
    async fn poisoned_interrupt_lock_cancels_stale_token_and_recovers() {
        let driver = FakeDesktop::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let core = driver.core();
        let stale = core.interrupt.lock().unwrap().clone();
        poison(&core.interrupt);
        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(stale.is_cancelled());
        assert!(!core.interrupt.is_poisoned());
        driver.release_all_inputs().await.unwrap();
        assert!(driver.held_buttons().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn poisoned_history_cache_still_serves_observations() {
        let driver = FakeDesktop::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        poison(&driver.core().history);
        let next = driver.observe(CaptureRequest::default()).await.unwrap();
        assert_eq!(next.observation_id, frame.observation_id + 1);
        assert_eq!(driver.observation_metadata().len(), 2);
        assert_eq!(driver.observations().len(), 2);
        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        driver.release_all_inputs().await.unwrap();
    }

    #[derive(Debug, PartialEq, Eq)]
    enum InputOp {
        Move(i32, i32),
        Button(MouseButton, bool),
        Key(String, bool),
    }

    #[derive(Clone, Default)]
    struct TraceDriver {
        desktop: FakeDesktop,
        ops: Arc<Mutex<Vec<InputOp>>>,
    }

    impl Driver for TraceDriver {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            self.desktop.active_window()
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            self.desktop.pointer()
        }
        fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Move(x, y));
            self.desktop.move_to(x, y)
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Button(button, pressed));
            self.desktop.button(button, pressed)
        }
        fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
            self.desktop.wheel(delta)
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            self.ops
                .lock()
                .unwrap()
                .push(InputOp::Key(key.to_owned(), pressed));
            self.desktop.key(key, pressed)
        }
        async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
            self.desktop.type_text(text).await
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.desktop.input_events()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keydown_and_press_persist_across_move_and_release_in_reverse_without_pullback() {
        let driver = TraceDriver::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let start = NormPoint { x: 0.1, y: 0.2 };
        let end = NormPoint { x: 0.8, y: 0.7 };

        driver
            .apply(frame.observation_id, Primitive::Move { point: start }, CancellationToken::new())
            .await
            .unwrap();
        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyDown { key: "Shift".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        driver
            .apply(frame.observation_id, Primitive::Move { point: end }, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(driver.desktop.held_buttons(), vec![MouseButton::Left]);
        assert_eq!(driver.desktop.held_keys(), vec!["Shift".to_owned()]);
        let end_pointer = driver.pointer().unwrap().unwrap();
        let ops_before_release = driver.ops.lock().unwrap().len();

        driver.release_all_inputs().await.unwrap();

        assert!(driver.desktop.held_buttons().is_empty());
        assert!(driver.desktop.held_keys().is_empty());
        let after_pointer = driver.pointer().unwrap().unwrap();
        assert_eq!(
            (after_pointer.0, after_pointer.1),
            (end_pointer.0, end_pointer.1),
            "release_all_inputs must release in-place without pulling cursor back"
        );
        let release_ops: Vec<InputOp> = driver.ops.lock().unwrap().drain(ops_before_release..).collect();
        assert_eq!(
            release_ops,
            vec![
                InputOp::Key("Shift".into(), false),
                InputOp::Button(MouseButton::Left, false),
            ],
            "held inputs must release in strict reverse press order with zero move_to calls"
        );

        // Unheld KeyUp is safe and empty key names are rejected.
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyUp { key: "Alt".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(
            driver
                .apply(
                    frame.observation_id,
                    Primitive::KeyDown { key: "  ".into() },
                    CancellationToken::new(),
                )
                .await,
            Err(DesktopError::InvalidInput(_))
        ));
    }

    #[derive(Clone)]
    struct CancelProbeDriver {
        desktop: FakeDesktop,
        ops: Arc<Mutex<Vec<InputOp>>>,
        ime_switched: Arc<AtomicBool>,
        ime_restores: Arc<AtomicU64>,
        cancel_during_probe: Arc<Mutex<Option<CancellationToken>>>,
        post_probe_cancel: Arc<Mutex<Option<CancellationToken>>>,
    }

    impl CancelProbeDriver {
        fn new() -> Self {
            Self {
                desktop: FakeDesktop::default(),
                ops: Arc::new(Mutex::new(Vec::new())),
                ime_switched: Arc::new(AtomicBool::new(false)),
                ime_restores: Arc::new(AtomicU64::new(0)),
                cancel_during_probe: Arc::new(Mutex::new(None)),
                post_probe_cancel: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl Driver for CancelProbeDriver {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            self.desktop.active_window()
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            self.desktop.pointer()
        }
        fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
            self.desktop.move_to(x, y)
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Button(button, pressed));
            self.desktop.button(button, pressed)
        }
        fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
            self.desktop.wheel(delta)
        }
        fn canonical_key(&self, key: &str) -> String {
            match key.to_ascii_lowercase().as_str() {
                "shift" | "lshift" | "leftshift" | "shiftleft" => "Shift".into(),
                "rshift" | "rightshift" | "shiftright" => "RShift".into(),
                _ => key.to_owned(),
            }
        }
        fn before_key_cancellable(
            &self,
            _key: &str,
            pressed: bool,
            is_cancelled: &(dyn Fn() -> bool + Sync),
        ) -> Result<(), DesktopError> {
            if !pressed {
                return Ok(());
            }
            // Simulate first slow cross-thread IME query returning while cancellation fired.
            if let Some(tok) = self.cancel_during_probe.lock().unwrap().take() {
                tok.cancel();
            }
            if is_cancelled() {
                return Err(DesktopError::Cancelled);
            }
            self.ime_switched.store(true, Ordering::SeqCst);
            // Simulate cancellation racing immediately after IME switch returns.
            if let Some(tok) = self.post_probe_cancel.lock().unwrap().take() {
                tok.cancel();
            }
            Ok(())
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Key(key.to_owned(), pressed));
            self.desktop.key(key, pressed)
        }
        fn release_backend_inputs(&self) -> Result<(), DesktopError> {
            if self.ime_switched.swap(false, Ordering::SeqCst) {
                self.ime_restores.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
            self.desktop.type_text(text).await
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.desktop.input_events()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn wime01_cancel_during_or_after_ime_probe_emits_zero_new_keydown_and_restores_all() {
        let driver = CancelProbeDriver::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();

        // Hold an existing key ("Ctrl") before the cancelled Delete press.
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyDown { key: "Ctrl".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_inputs().keys, vec!["Ctrl".to_owned()]);

        // Case 1: Stop triggers right after first IME query inside before_key_cancellable.
        let tok1 = CancellationToken::new();
        *driver.cancel_during_probe.lock().unwrap() = Some(tok1.clone());
        let err = driver
            .apply(
                frame.observation_id,
                Primitive::Key {
                    chord: vec!["Delete".into()],
                },
                tok1,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, DesktopError::Cancelled));
        let ops = driver.ops.lock().unwrap();
        assert!(
            ops.iter().all(|op| !matches!(op, InputOp::Key(k, true) if k == "Delete")),
            "cancelled probe must emit zero Delete key-down: {ops:?}"
        );
        assert!(driver.held_inputs().keys.is_empty(), "existing held Ctrl must be released");
        assert!(!driver.ime_switched.load(Ordering::SeqCst), "IME must be restored");
        drop(ops);

        // Case 2: Stop races right after IME switched inside before_key_cancellable,
        // BEFORE Action::set reaches input.send(true) -> zero Delete key-down, IME restored!
        let tok2 = CancellationToken::new();
        *driver.post_probe_cancel.lock().unwrap() = Some(tok2.clone());
        let restores_before = driver.ime_restores.load(Ordering::SeqCst);
        let err2 = driver
            .apply(
                frame.observation_id,
                Primitive::Key {
                    chord: vec!["Delete".into()],
                },
                tok2,
            )
            .await
            .unwrap_err();
        assert!(matches!(err2, DesktopError::Cancelled));
        let ops2 = driver.ops.lock().unwrap();
        assert!(
            ops2.iter().all(|op| !matches!(op, InputOp::Key(k, true) if k == "Delete")),
            "post-probe race cancellation must emit zero Delete key-down: {ops2:?}"
        );
        assert!(
            driver.ime_restores.load(Ordering::SeqCst) > restores_before,
            "post-probe cancelled IME switch must be restored by cleanup"
        );
    }

    #[tokio::test]
    async fn wime04_canonical_modifier_aliases_zero_held_ledger_and_keep_lr_distinct() {
        let driver = CancelProbeDriver::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();

        driver
            .apply(
                frame.observation_id,
                Primitive::KeyDown {
                    key: "ShiftLeft".into(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyDown {
                    key: "ShiftRight".into(),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_inputs().keys, vec!["Shift".to_owned(), "RShift".to_owned()]);

        // Releasing lowercase "shift" releases only Left Shift, leaving RShift held.
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyUp { key: "shift".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_inputs().keys, vec!["RShift".to_owned()]);

        // Releasing "rshift" empties the held ledger cleanly.
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyUp { key: "rshift".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(driver.held_inputs().keys.is_empty());
    }

    #[derive(Clone)]
    struct PendingImeDragDriver {
        desktop: FakeDesktop,
        ops: Arc<Mutex<Vec<InputOp>>>,
        ime_mode: Arc<Mutex<usize>>,
        pending_restore_mode: Arc<Mutex<Option<usize>>>,
        window_busy: Arc<AtomicBool>,
    }

    impl PendingImeDragDriver {
        fn new() -> Self {
            Self {
                desktop: FakeDesktop::default(),
                ops: Arc::new(Mutex::new(Vec::new())),
                ime_mode: Arc::new(Mutex::new(0x0401)),
                pending_restore_mode: Arc::new(Mutex::new(None)),
                window_busy: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Driver for PendingImeDragDriver {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
            self.desktop.active_window()
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            self.desktop.pointer()
        }
        fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Move(x, y));
            self.desktop.move_to(x, y)
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Button(button, pressed));
            self.desktop.button(button, pressed)
        }
        fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
            self.desktop.wheel(delta)
        }
        fn before_key_cancellable(
            &self,
            _key: &str,
            pressed: bool,
            _is_cancelled: &(dyn Fn() -> bool + Sync),
        ) -> Result<(), DesktopError> {
            let mut mode = self.ime_mode.lock().unwrap();
            if pressed && *mode == 0x0401 {
                *mode = 0x0000;
            }
            Ok(())
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            self.ops.lock().unwrap().push(InputOp::Key(key.to_owned(), pressed));
            self.desktop.key(key, pressed)?;
            if !pressed {
                // Simulate WIME-02: busy window times out on IME restore during KeyUp ->
                // stash pending restore inside backend WITHOUT marking DesktopCore cleanup_dirty.
                if self.window_busy.load(Ordering::SeqCst) {
                    *self.pending_restore_mode.lock().unwrap() = Some(0x0401);
                } else {
                    *self.ime_mode.lock().unwrap() = 0x0401;
                }
            }
            Ok(())
        }
        fn release_backend_inputs(&self) -> Result<(), DesktopError> {
            let mut pending = self.pending_restore_mode.lock().unwrap();
            if let Some(orig) = pending.take() {
                if self.window_busy.load(Ordering::SeqCst) {
                    *pending = Some(orig);
                    return Err(DesktopError::Backend("win32 IME restore timed out".into()));
                }
                *self.ime_mode.lock().unwrap() = orig;
            }
            Ok(())
        }
        async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
            self.desktop.type_text(text).await
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.desktop.input_events()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wime02_pending_ime_restore_never_releases_held_mouse_drag_during_move() {
        let driver = PendingImeDragDriver::new();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();

        // 1. Start a mouse drag (Left button held).
        driver
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(driver.held_inputs().buttons, vec![MouseButton::Left]);

        // 2. Press and release Shift while target window is briefly busy -> IME restore times out
        //    and is retained as pending_restore inside the backend.
        driver.window_busy.store(true, Ordering::SeqCst);
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyDown { key: "Shift".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(*driver.ime_mode.lock().unwrap(), 0x0000);
        driver
            .apply(
                frame.observation_id,
                Primitive::KeyUp { key: "Shift".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(*driver.pending_restore_mode.lock().unwrap(), Some(0x0401));

        // 3. Continue dragging with Move -> MUST keep Left button held (0 mouse ups!).
        driver
            .apply(
                frame.observation_id,
                Primitive::Move {
                    point: NormPoint { x: 0.7, y: 0.6 },
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            driver.held_inputs().buttons,
            vec![MouseButton::Left],
            "pending IME restore must never release a held mouse drag during Move"
        );
        let mouse_ups = driver
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, InputOp::Button(MouseButton::Left, false)))
            .count();
        assert_eq!(mouse_ups, 0, "zero mouse-up events allowed before explicit Release");

        // 4. Explicit Release emits exactly one mouse-up.
        driver
            .apply(
                frame.observation_id,
                Primitive::Release {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mouse_ups_after_release = driver
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, InputOp::Button(MouseButton::Left, false)))
            .count();
        assert_eq!(mouse_ups_after_release, 1);

        // 5. Explicit cleanup while still busy visibly reports Backend error; once window
        //    recovers, cleanup restores exact 0x401 cleanly.
        assert!(driver.release_all_inputs().await.is_err());
        driver.window_busy.store(false, Ordering::SeqCst);
        driver.release_all_inputs().await.unwrap();
        assert_eq!(*driver.ime_mode.lock().unwrap(), 0x0401);
        assert_eq!(*driver.pending_restore_mode.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn h04_driver_single_travel_respects_instant_logarithmic_linear_and_cancel() {
        let monitors_1x = vec![MonitorInfo {
            id: "m1".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }];
        let desktop = FakeDesktop::with_monitors(monitors_1x).unwrap();
        let obs = desktop.observe(CaptureRequest::default()).await.unwrap();

        // 1. Instant policy: jumps directly to target in 1 single move with zero glide steps.
        let instant_samples = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let s1 = instant_samples.clone();
        let start_instant = Instant::now();
        <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Instant,
            <dyn DesktopBackend>::with_motion_feedback(
                move |pt| s1.lock().unwrap().push(pt),
                desktop.apply_paced(
                    obs.observation_id,
                    Primitive::Move {
                        point: NormPoint { x: 0.5, y: 0.5 },
                    },
                    crate::control::ActionPacing::Standard,
                    CancellationToken::new(),
                ),
            ),
        )
        .await
        .unwrap();
        assert!(start_instant.elapsed() < Duration::from_millis(50));
        assert_eq!(instant_samples.lock().unwrap().len(), 1);

        // 2. Logarithmic 5200 pts/sec: single smooth travel from real OS cursor position to target.
        let log_samples = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let s2 = log_samples.clone();
        <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Logarithmic {
                points_per_sec: 5200.0,
            },
            <dyn DesktopBackend>::with_motion_feedback(
                move |pt| s2.lock().unwrap().push(pt),
                desktop.apply_paced(
                    obs.observation_id,
                    Primitive::Move {
                        point: NormPoint { x: 0.9, y: 0.5 },
                    },
                    crate::control::ActionPacing::Standard,
                    CancellationToken::new(),
                ),
            ),
        )
        .await
        .unwrap();
        let pts = log_samples.lock().unwrap().clone();
        assert!(
            pts.len() >= 3,
            "logarithmic travel must emit smooth intermediate samples from real start: {pts:?}"
        );
        let first_x = pts.first().unwrap().0;
        let last_x = pts.last().unwrap().0;
        assert!(first_x >= 950 && first_x < last_x, "must start from real OS cursor (~960), got {pts:?}");
        assert!((last_x - 1727).abs() <= 2, "must arrive at target x~1727, got {last_x}");

        // 3. Linear 300 pts/sec cancelled mid-flight stops early and returns Cancelled.
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let seen = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let seen_cb = seen.clone();
        let res = <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Linear {
                points_per_sec: 300.0,
            },
            <dyn DesktopBackend>::with_motion_feedback(
                move |pt| {
                    let mut guard = seen_cb.lock().unwrap();
                    guard.push(pt);
                    if guard.len() >= 2 {
                        cancel_clone.cancel();
                    }
                },
                desktop.apply_paced(
                    obs.observation_id,
                    Primitive::Move {
                        point: NormPoint { x: 0.1, y: 0.5 },
                    },
                    crate::control::ActionPacing::Standard,
                    cancel,
                ),
            ),
        )
        .await;
        assert!(matches!(res, Err(DesktopError::Cancelled)));
        let cancelled_last_x = seen.lock().unwrap().last().unwrap().0;
        assert!(
            cancelled_last_x > 300,
            "cancelled linear travel must stop before reaching target x~192, stopped at {cancelled_last_x}"
        );
    }

    #[tokio::test]
    async fn r2_h04_mixed_dpi_piecewise_distance_and_click_never_inherits_move_speed() {
        let monitors = vec![
            MonitorInfo {
                id: "m-100".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            },
            MonitorInfo {
                id: "m-200".into(),
                bounds: Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 2.0,
                primary: false,
                work_area: None,
            },
        ];
        // Exact R2 mixed-DPI counterexample: 1920px @ 1.0x + 60px @ 2.0x = 1950 logical pts -> 1.950 s @ 1000 pt/s.
        let logical = piecewise_logical_distance((0, 0), (1980, 0), &monitors);
        assert!(
            (logical - 1950.0).abs() < 1e-6,
            "mixed-DPI piecewise logical distance must be 1950.0 (not 1320.0), got {logical}"
        );
        let secs = CursorMotionPolicy::Linear {
            points_per_sec: 1000.0,
        }
        .duration_secs(logical);
        assert!((secs - 1.950).abs() < 1e-6, "expected 1.950s, got {secs}");

        // Exact delta counterexample: vertical move along right monitor's first column (x = 1920, 2.0x DPI)
        // must belong strictly to the 2.0x monitor (300 pt -> 300 ms, NOT 600 ms) independent of monitor order!
        let reversed = vec![monitors[1].clone(), monitors[0].clone()];
        for (order_name, mons) in [("left-then-right", &monitors), ("right-then-left", &reversed)] {
            let edge_logical = piecewise_logical_distance((1920, 100), (1920, 700), mons);
            assert!(
                (edge_logical - 300.0).abs() < 1e-6,
                "{order_name}: right-monitor first column 600px@2.0x must be 300.0 logical pts, got {edge_logical}"
            );
        }

        // Verify end-to-end travel timing along (1920,100)->(1920,700) under paused Tokio clock (~300ms, not 600ms).
        tokio::time::pause();
        let dual_desktop = FakeDesktop::with_monitors(monitors.clone()).unwrap();
        let dual_obs = dual_desktop.observe(CaptureRequest::default()).await.unwrap();
        // Move cursor instantaneously to (1920, 100) first.
        <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Instant,
            dual_desktop.apply_paced(
                dual_obs.observation_id,
                Primitive::Move {
                    point: NormPoint {
                        x: 1920.0 / 3839.0,
                        y: 100.0 / 1079.0,
                    },
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        let edge_start = tokio::time::Instant::now();
        <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Linear {
                points_per_sec: 1000.0,
            },
            dual_desktop.apply_paced(
                dual_obs.observation_id,
                Primitive::Move {
                    point: NormPoint {
                        x: 1920.0 / 3839.0,
                        y: 700.0 / 1079.0,
                    },
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        let edge_elapsed = edge_start.elapsed();
        assert!(
            edge_elapsed >= Duration::from_millis(260) && edge_elapsed <= Duration::from_millis(360),
            "right-monitor first-column move 600px@2.0x at 1000 pt/s must take ~300ms (not 600ms), took {edge_elapsed:?}"
        );
        tokio::time::resume();

        // Click pre-positioning must NEVER inherit a slow Linear(100 pt/s) Move policy (would take 6+ s).
        let desktop = FakeDesktop::with_monitors(vec![monitors[0].clone()]).unwrap();
        let obs = desktop.observe(CaptureRequest::default()).await.unwrap();
        let started = Instant::now();
        <dyn DesktopBackend>::with_cursor_motion(
            CursorMotionPolicy::Linear {
                points_per_sec: 100.0,
            },
            desktop.apply_paced(
                obs.observation_id,
                Primitive::Click {
                    point: NormPoint { x: 0.4, y: 0.5 },
                    button: MouseButton::Left,
                    count: 1,
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "Click pre-positioning must use Pacing, not lingering Linear(100) Move policy (elapsed={:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn observe_passive_roi_captures_exact_physical_rect_without_polluting_pool() {
        #[derive(Clone)]
        struct RecordingCaptureDriver {
            core: Arc<DesktopCore>,
            monitors: Vec<MonitorInfo>,
            captured_rects: Arc<Mutex<Vec<Rect>>>,
        }

        impl Driver for RecordingCaptureDriver {
            fn core(&self) -> &DesktopCore {
                &self.core
            }

            fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
                Ok(self.monitors.clone())
            }

            fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
                self.captured_rects.lock().unwrap().push(bounds);
                Ok(RgbaImage::from_pixel(
                    bounds.width,
                    bounds.height,
                    image::Rgba([22, 44, 66, 255]),
                ))
            }

            fn captures_opaque_frames(&self) -> bool {
                true
            }

            fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
                Ok(None)
            }

            fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
                Ok(Some((200, 150, false, false)))
            }

            fn move_to(&self, _x: i32, _y: i32) -> Result<(), DesktopError> {
                Ok(())
            }

            fn button(&self, _button: MouseButton, _pressed: bool) -> Result<(), DesktopError> {
                Ok(())
            }

            fn wheel(&self, _delta: i32) -> Result<(), DesktopError> {
                Ok(())
            }

            fn key(&self, _key: &str, _pressed: bool) -> Result<(), DesktopError> {
                Ok(())
            }

            async fn type_text(&self, _text: &str) -> Result<(), DesktopError> {
                Ok(())
            }

            fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
                Box::pin(futures::stream::pending())
            }

            fn caps(&self) -> Capabilities {
                Capabilities::default()
            }
        }

        let display_bounds = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let captured_rects = Arc::new(Mutex::new(Vec::new()));
        let driver = RecordingCaptureDriver {
            core: Arc::new(DesktopCore::default()),
            monitors: vec![MonitorInfo {
                id: "primary".into(),
                bounds: display_bounds,
                scale_factor: 2.0,
                primary: true,
                work_area: None,
            }],
            captured_rects: Arc::clone(&captured_rects),
        };
        let roi = Rect {
            x: 120,
            y: 90,
            width: 400,
            height: 300,
        };
        let passive = driver
            .observe_passive_roi(
                CaptureRequest {
                    monitor_id: Some("primary".into()),
                    max_size: None,
                },
                roi,
            )
            .await
            .expect("passive ROI capture");

        // Must have forwarded the exact 400x300 physical rectangle to Driver::capture, never 3840x2160.
        assert_eq!(*captured_rects.lock().unwrap(), vec![roi]);
        assert_eq!(passive.captured_roi, roi);
        assert_eq!(passive.observation.bounds, display_bounds);
        assert_eq!(passive.observation.frame.dimensions(), (400, 300));
        assert_eq!(passive.observation.observation_id, 0);
        // Must NOT pollute SharedSourceFramePool or bump sequence.
        assert_eq!(driver.core.sequence.load(Ordering::Relaxed), 0);
        assert_eq!(driver.core.pool.len(), 0);
    }
}
