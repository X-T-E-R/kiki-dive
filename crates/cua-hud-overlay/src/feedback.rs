//! Unified `tiny-skia` + `cosmic-text` runtime feedback HUD compositor.
//!
//! Renders all 12 toggleable input visualization layers plus core E-Stop status
//! pill from sanitized [`RuntimeEvent`] streams using layered configuration
//! overrides and optional Tier-1 [`UiPackStyle`] styling.

use std::{path::Path, time::Duration};

use cosmic_text::{Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use divekit_contract::{CursorSemantic, DragPhase, FeedbackAnchor, InputFeedbackConfig, InputFeedbackOverrides, LayeredConfigResolver, MouseButton, NormPoint, NormRect, OverlaySessionState, PointerButtonPhase};
use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path as SkiaPath, PathBuilder, Pixmap, Rect,
    Stroke, Transform,
};

use crate::{
    cursor::{CursorMotion, CursorPalette, render_cursor},
    edge_glow::{render_edge_glow, still_secs},
    keystroke::{FeedbackPill, KeystrokeHud, PillKind},
    refresh::{FramePacing, RefreshScheduler},
    ui_pack::UiPackStyle,
};

/// Canvas-local dirty rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Conservative damage metadata produced by [`HudOverlayEngine::render_into_with_damage`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderDamage {
    /// Canvas-local pixel rectangles touched by this frame (empty when `full_frame` or blank).
    pub rects: Vec<DirtyRect>,
    /// True when full-canvas effects (e.g. `edge_glow`) touched the full viewport perimeter.
    pub full_frame: bool,
    /// True when at least one visible feedback layer was rendered into the pixmap.
    pub has_visible: bool,
}

impl RenderDamage {
    fn push_bounds(&mut self, min_x: f32, min_y: f32, max_x: f32, max_y: f32, pm_w: u32, pm_h: u32) {
        if pm_w == 0
            || pm_h == 0
            || !min_x.is_finite()
            || !min_y.is_finite()
            || !max_x.is_finite()
            || !max_y.is_finite()
        {
            return;
        }
        let x0 = min_x.floor().clamp(0.0, pm_w as f32) as u32;
        let y0 = min_y.floor().clamp(0.0, pm_h as f32) as u32;
        let x1 = max_x.ceil().clamp(0.0, pm_w as f32) as u32;
        let y1 = max_y.ceil().clamp(0.0, pm_h as f32) as u32;
        if x1 > x0 && y1 > y0 {
            self.rects.push(DirtyRect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            });
            self.has_visible = true;
        }
    }
}

#[derive(Clone, Debug)]
struct ClickRipple {
    x: f32,
    y: f32,
    button: MouseButton,
    age_secs: f32,
    duration_secs: f32,
}

#[derive(Clone, Debug)]
struct HoldRing {
    x: f32,
    y: f32,
    button: MouseButton,
    age_secs: f32,
    active: bool,
}

#[derive(Clone, Debug)]
struct DragTrace {
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
    age_secs: f32,
    active: bool,
}

#[derive(Clone, Debug)]
struct ScrollPulse {
    x: f32,
    y: f32,
    delta_x: i32,
    delta_y: i32,
    age_secs: f32,
}

#[derive(Clone, Debug)]
struct WaitArc {
    duration_ms: u64,
    elapsed_ms: u64,
    reason: Option<String>,
    age_secs: f32,
}

#[derive(Clone, Debug)]
struct ObserveFrame {
    roi: NormRect,
    age_secs: f32,
}

/// Annotation geometry, normalized to the whole canvas.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Mark {
    Circle { center: NormPoint, radius_px: f32 },
    Box { rect: NormRect },
    Arrow { from: NormPoint, to: NormPoint },
    Label { at: NormPoint },
}

#[derive(Clone, Debug)]
struct Annotation {
    mark: Mark,
    label: Option<String>,
    age_secs: f32,
}

/// Time a mark takes to be drawn at an ink speed of 1.
const INK_SECS: f32 = 0.45;
const MAX_ANNOTATIONS: usize = 64;

/// Complete pure-Rust runtime HUD state machine & software rasterizer.
pub struct HudOverlayEngine {
    base_config: InputFeedbackConfig,
    active_scene: Option<String>,
    request_override: Option<InputFeedbackOverrides>,
    ui_pack: Option<UiPackStyle>,
    scheduler: RefreshScheduler,
    session_state: OverlaySessionState,
    state_reason: Option<String>,
    state_elapsed_secs: f32,
    dirty: bool,
    last_monitor_id: Option<String>,
    /// Canvas-local `(x, y, width, height)` of the primary/active physical display's
    /// work area so default pill placement never lands in a multi-monitor virtual void (H07).
    anchor_rect: Option<(f32, f32, f32, f32)>,
    /// Canvas-local `(x, y, width, height)` work areas for every physical display so
    /// `FollowCursor` pills always flip and clamp inside the cursor's physical display (H07).
    monitor_rects: Vec<(f32, f32, f32, f32)>,
    /// DPI scale of each entry in `monitor_rects`. The canvas is physical pixels.
    monitor_scales: Vec<f32>,
    /// Last valid cursor/input canvas coordinate preserved while keystroke pills fade on Idle (H07).
    last_follow_anchor: Option<(f32, f32)>,

    cursor: CursorMotion,
    keystrokes: KeystrokeHud,
    ripples: Vec<ClickRipple>,
    hold_ring: Option<HoldRing>,
    drag: Option<DragTrace>,
    scroll: Option<ScrollPulse>,
    wait_arc: Option<WaitArc>,
    observe: Option<ObserveFrame>,
    annotations: Vec<Annotation>,

    font_system: FontSystem,
    swash_cache: SwashCache,
}

impl HudOverlayEngine {
    #[must_use]
    pub fn new(config: InputFeedbackConfig) -> Self {
        let scheduler = RefreshScheduler::new(config.refresh_mode, None);
        Self {
            base_config: config,
            active_scene: None,
            request_override: None,
            ui_pack: None,
            scheduler,
            session_state: OverlaySessionState::Idle,
            state_reason: None,
            state_elapsed_secs: 0.0,
            dirty: true,
            last_monitor_id: None,
            anchor_rect: None,
            monitor_rects: Vec::new(),
            monitor_scales: Vec::new(),
            last_follow_anchor: None,
            cursor: CursorMotion::default(),
            keystrokes: KeystrokeHud::default(),
            ripples: Vec::new(),
            hold_ring: None,
            drag: None,
            scroll: None,
            wait_arc: None,
            observe: None,
            annotations: Vec::new(),
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
        }
    }

    /// Resolve effective config across `Default -> Global -> Scene -> Request`.
    #[must_use]
    pub fn effective_config(&self) -> InputFeedbackConfig {
        let mut cfg = LayeredConfigResolver::resolve_feedback(
            &self.base_config,
            self.active_scene.as_deref(),
            self.request_override.as_ref(),
        )
        .effective;
        if let Some(pack) = &self.ui_pack
            && let Some(hold) = pack.default_hold_ms
            && self.request_override.as_ref().and_then(|r| r.hold_ms).is_none()
        {
            cfg.hold_ms = hold.clamp(
                divekit_contract::MIN_FEEDBACK_HOLD_MS,
                divekit_contract::MAX_FEEDBACK_HOLD_MS,
            );
        }
        if cfg.reduced_motion {
            cfg.pointer_trail = false;
        }
        cfg
    }

    #[must_use]
    pub fn ui_pack(&self) -> Option<&UiPackStyle> {
        self.ui_pack.as_ref()
    }

    /// Changes only the stored setting, not what a scene or reduced motion makes of it.
    pub fn set_pointer_trail(&mut self, enabled: bool) {
        self.base_config.pointer_trail = enabled;
        self.dirty = true;
    }

    /// Repaint although nothing changed here: other pixels were on the canvas.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn set_config(&mut self, config: InputFeedbackConfig) {
        self.scheduler.set_mode(config.refresh_mode);
        if !config.pointer_clicks {
            self.ripples.clear();
            self.hold_ring = None;
        }
        if !config.pointer_drag {
            self.drag = None;
        }
        if !config.pointer_scroll {
            self.scroll = None;
        }
        if !config.wait_and_observe {
            self.wait_arc = None;
            self.observe = None;
        }
        if !config.annotations {
            self.annotations.clear();
        }
        if !config.keystrokes && !config.text_input {
            self.keystrokes.clear();
        }
        if config.reduced_motion {
            self.cursor.settle();
        }
        self.base_config = config;
        self.dirty = true;
    }

    pub fn set_scene(&mut self, scene: Option<String>) {
        self.active_scene = scene;
        let eff = self.effective_config();
        self.scheduler.set_mode(eff.refresh_mode);
        self.dirty = true;
    }

    pub fn set_request_override(&mut self, patch: Option<InputFeedbackOverrides>) {
        self.request_override = patch;
        let eff = self.effective_config();
        self.scheduler.set_mode(eff.refresh_mode);
        self.dirty = true;
    }

    pub fn set_ui_pack(&mut self, pack: Option<UiPackStyle>) {
        self.ui_pack = pack;
        self.dirty = true;
    }

    /// Constrain default pill anchors to a real physical monitor's canvas-local
    /// `(x, y, width, height)` rect so non-rectangular multi-monitor layouts never
    /// place capsules into virtual desktop dead space (H07).
    pub fn set_anchor_rect(&mut self, rect: Option<(f32, f32, f32, f32)>) {
        if self.anchor_rect != rect {
            self.anchor_rect = rect;
            self.dirty = true;
        }
    }

    /// Update canvas-local physical display work-area rects `(x, y, width, height)`
    /// so `FollowCursor` pills always flip and clamp inside a physical monitor (never a void).
    pub fn set_monitor_rects(&mut self, rects: Vec<(f32, f32, f32, f32)>) {
        if self.monitor_rects != rects {
            self.monitor_rects = rects;
            self.dirty = true;
        }
    }

    /// DPI scales in the same order as [`Self::set_monitor_rects`].
    pub fn set_monitor_scales(&mut self, scales: Vec<f32>) {
        if self.monitor_scales != scales {
            self.monitor_scales = scales;
            self.dirty = true;
        }
    }

    /// Configured size times the DPI scale of the display under a canvas point.
    fn scale_at(&self, cfg: &InputFeedbackConfig, x: f32, y: f32) -> f32 {
        let dpi = self
            .monitor_index_at(x, y)
            .and_then(|index| self.monitor_scales.get(index).copied())
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .unwrap_or(1.0);
        cfg.scale * dpi
    }

    fn follow_bounds_for(&self, fx: f32, fy: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
        if let Some(index) = self.monitor_index_at(fx, fy) {
            return self.monitor_rects[index];
        }
        self.anchor_rect
            .filter(|&(_, _, rw, rh)| rw >= 1.0 && rh >= 1.0)
            .unwrap_or((0.0, 0.0, w, h))
    }

    /// The display containing a canvas point, or else the nearest one.
    fn monitor_index_at(&self, fx: f32, fy: f32) -> Option<usize> {
        if let Some(contained) = self.monitor_rects.iter().position(|&(rx, ry, rw, rh)| {
            rw >= 1.0 && rh >= 1.0 && fx >= rx && fx < rx + rw && fy >= ry && fy < ry + rh
        }) {
            return Some(contained);
        }
        self.monitor_rects
            .iter()
            .enumerate()
            .filter(|&(_, &(_, _, rw, rh))| rw >= 1.0 && rh >= 1.0)
            .min_by(|&(_, &(ax, ay, aw, ah)), &(_, &(bx, by, bw, bh))| {
                let da_x = fx - fx.clamp(ax, ax + aw);
                let da_y = fy - fy.clamp(ay, ay + ah);
                let db_x = fx - fx.clamp(bx, bx + bw);
                let db_y = fy - fy.clamp(by, by + bh);
                (da_x * da_x + da_y * da_y).total_cmp(&(db_x * db_x + db_y * db_y))
            })
            .map(|(index, _)| index)
    }

    #[must_use]
    pub fn scheduler(&self) -> &RefreshScheduler {
        &self.scheduler
    }

    #[must_use]
    pub fn has_active_animations(&self) -> bool {
        let cfg = self.effective_config();
        let edge_animating = cfg.edge_glow
            && !cfg.reduced_motion
            && !matches!(
                self.session_state,
                OverlaySessionState::Idle | OverlaySessionState::Stopped
            );
        self.cursor.is_animating()
            || self.keystrokes.is_animating()
            || !self.ripples.is_empty()
            || self.hold_ring.is_some()
            || self.drag.is_some()
            || self.scroll.is_some()
            || self.wait_arc.is_some()
            || self.observe.is_some()
            || self.annotations.iter().any(|mark| mark.age_secs < INK_SECS)
            || edge_animating
    }

    /// Clear transient visual feedback and return to idle state (0 Hz after next flush).
    pub fn clear_all(&mut self) {
        self.session_state = OverlaySessionState::Idle;
        self.state_reason = None;
        self.state_elapsed_secs = 0.0;
        self.last_follow_anchor = None;
        self.cursor = CursorMotion::default();
        self.keystrokes.clear();
        self.ripples.clear();
        self.hold_ring = None;
        self.drag = None;
        self.scroll = None;
        self.wait_arc = None;
        self.observe = None;
        self.annotations.clear();
        self.dirty = true;
    }

    /// Adaptive pacing decision: drops to `FramePacing::Idle` (0 Hz) when nothing animates.
    #[must_use]
    pub fn next_pacing(&self) -> FramePacing {
        self.scheduler
            .next_pacing(self.has_active_animations(), self.dirty)
    }

    /// Minimum inter-frame interval implied by the active refresh scheduler.
    #[must_use]
    pub fn min_frame_interval(&self) -> Duration {
        self.scheduler.min_frame_interval()
    }

    /// Apply a sanitized [`RuntimeEvent`] normalized to `(width, height)` viewport pixels.
    pub fn ingest_event(&mut self, event: &RuntimeEvent, width: u32, height: u32) {
        let cfg = self.effective_config();
        let event = event.clone().sanitized(cfg.mask_sensitive_text);
        if event.monitor_id.is_some() && event.monitor_id != self.last_monitor_id {
            self.cursor.clear_trail();
            self.last_monitor_id = event.monitor_id.clone();
        }
        // Closed-endpoint mapping: [0.0, 1.0] -> [0, width-1] x [0, height-1]
        let max_x = width.saturating_sub(1) as f32;
        let max_y = height.saturating_sub(1) as f32;
        let to_px = |p: NormPoint| -> (f32, f32) {
            (
                (p.x.clamp(0.0, 1.0) as f32) * max_x,
                (p.y.clamp(0.0, 1.0) as f32) * max_y,
            )
        };
        self.dirty = true;

        match event.payload {
            RuntimeEventPayload::PointerMove {
                point, semantic, ..
            } => {
                let (x, y) = to_px(point);
                self.last_follow_anchor = Some((x, y));
                self.cursor.move_to(x, y, semantic);
            }
            RuntimeEventPayload::PointerButton {
                point,
                button,
                phase,
                count,
            } => {
                let (x, y) = to_px(point);
                self.last_follow_anchor = Some((x, y));
                self.cursor.move_to(x, y, CursorSemantic::Pointer);
                if cfg.pointer_clicks {
                    match phase {
                        PointerButtonPhase::Click => {
                            let clicks = count.max(1);
                            self.cursor.trigger_press();
                            for idx in 0..clicks {
                                self.ripples.push(ClickRipple {
                                    x,
                                    y,
                                    button,
                                    age_secs: 0.0,
                                    duration_secs: 0.42 + f32::from(idx) * 0.16,
                                });
                            }
                        }
                        PointerButtonPhase::Down => {
                            self.cursor.trigger_press();
                            self.hold_ring = Some(HoldRing {
                                x,
                                y,
                                button,
                                age_secs: 0.0,
                                active: true,
                            });
                        }
                        PointerButtonPhase::Up => {
                            if let Some(ref mut ring) = self.hold_ring {
                                ring.active = false;
                            }
                        }
                    }
                }
            }
            RuntimeEventPayload::PointerDrag {
                from, to, phase, ..
            } => {
                let (fx, fy) = to_px(from);
                let (tx, ty) = to_px(to);
                self.last_follow_anchor = Some((tx, ty));
                self.cursor.move_to(tx, ty, CursorSemantic::Grabbing);
                if cfg.pointer_drag {
                    self.drag = Some(DragTrace {
                        from_x: fx,
                        from_y: fy,
                        to_x: tx,
                        to_y: ty,
                        age_secs: 0.0,
                        active: !matches!(phase, DragPhase::End),
                    });
                }
            }
            RuntimeEventPayload::Scroll {
                point,
                delta_x,
                delta_y,
            } => {
                let (x, y) = to_px(point);
                self.last_follow_anchor = Some((x, y));
                if cfg.pointer_scroll {
                    // Coalesce consecutive scroll events within 400ms
                    if let Some(ref mut existing) = self.scroll
                        && existing.age_secs < 0.4
                    {
                        existing.x = x;
                        existing.y = y;
                        existing.delta_x = existing.delta_x.saturating_add(delta_x);
                        existing.delta_y = existing.delta_y.saturating_add(delta_y);
                        existing.age_secs = 0.0;
                    } else {
                        self.scroll = Some(ScrollPulse {
                            x,
                            y,
                            delta_x,
                            delta_y,
                            age_secs: 0.0,
                        });
                    }
                }
            }
            RuntimeEventPayload::KeyDown {
                key,
                repeat,
                app_name,
            } => {
                self.keystrokes
                    .push_key_down(key, repeat, app_name.as_deref(), &cfg);
            }
            RuntimeEventPayload::KeyUp { key } => {
                self.keystrokes.release_key(&key);
            }
            RuntimeEventPayload::Hotkey {
                chord,
                repeat,
                anchor_norm,
                hold_ms,
                app_name,
            } => {
                if let Some(pt) = anchor_norm {
                    self.last_follow_anchor = Some(to_px(pt));
                }
                self.keystrokes
                    .push_hotkey(chord, repeat, hold_ms, app_name.as_deref(), &cfg);
            }
            RuntimeEventPayload::Text {
                preview,
                char_count,
                masked,
                anchor_norm,
                app_name,
            } => {
                if let Some(pt) = anchor_norm {
                    self.last_follow_anchor = Some(to_px(pt));
                }
                self.keystrokes
                    .push_text(preview, char_count, masked, app_name.as_deref(), &cfg);
            }
            RuntimeEventPayload::Wait {
                duration_ms,
                elapsed_ms,
                reason,
            } => {
                if elapsed_ms >= duration_ms {
                    // The wait ended early or was cut short.
                    self.wait_arc = None;
                } else if cfg.wait_and_observe && duration_ms >= 350 {
                    self.wait_arc = Some(WaitArc {
                        duration_ms,
                        elapsed_ms,
                        reason,
                        age_secs: 0.0,
                    });
                }
            }
            RuntimeEventPayload::Observe { roi_norm, .. } => {
                if cfg.wait_and_observe {
                    let roi = roi_norm.unwrap_or(NormRect {
                        x: 0.0,
                        y: 0.0,
                        width: 1.0,
                        height: 1.0,
                    });
                    self.observe = Some(ObserveFrame {
                        roi,
                        age_secs: 0.0,
                    });
                }
            }
            RuntimeEventPayload::BrowserStep { op, summary } => {
                self.keystrokes.push_browser_step(op, summary, &cfg);
            }
            RuntimeEventPayload::AnnotationDraw { command } => {
                if cfg.annotations {
                    if command.get("kind").and_then(|kind| kind.as_str())
                        == Some("clear_annotations")
                    {
                        self.annotations.clear();
                    } else if let Ok(mark) = serde_json::from_value(command.clone()) {
                        self.annotations.push(Annotation {
                            mark,
                            label: command
                                .get("label")
                                .and_then(|label| label.as_str())
                                .map(ToOwned::to_owned),
                            age_secs: if cfg.reduced_motion { INK_SECS } else { 0.0 },
                        });
                        if self.annotations.len() > MAX_ANNOTATIONS {
                            self.annotations.remove(0);
                        }
                    }
                }
            }
            RuntimeEventPayload::SessionState { state, reason } => {
                self.state_reason = reason;
                if self.session_state != state {
                    self.session_state = state;
                    self.state_elapsed_secs = 0.0;
                    match state {
                        OverlaySessionState::Stopped => {
                            self.cursor = CursorMotion::default();
                            self.last_follow_anchor = None;
                            self.keystrokes.clear();
                            self.ripples.clear();
                            self.hold_ring = None;
                            self.drag = None;
                            self.scroll = None;
                            self.wait_arc = None;
                            self.observe = None;
                            self.annotations.clear();
                        }
                        OverlaySessionState::Takeover => {
                            self.cursor = CursorMotion::default();
                            self.ripples.clear();
                            self.hold_ring = None;
                            self.drag = None;
                            self.wait_arc = None;
                            self.observe = None;
                        }
                        OverlaySessionState::Idle => {
                            // Keep active keystroke capsules visible until their configured
                            // hold+fade window expires naturally (H05) and keep active
                            // cross-request held mouse rings/drags until real release (H06),
                            // while preserving `last_follow_anchor` so FollowCursor pills do
                            // not jump to bottom-center during fade-out (H07).
                            self.cursor = CursorMotion::default();
                            if !self.hold_ring.as_ref().is_some_and(|r| r.active) {
                                self.hold_ring = None;
                            }
                            if !self.drag.as_ref().is_some_and(|d| d.active) {
                                self.drag = None;
                            }
                            self.wait_arc = None;
                            self.observe = None;
                        }
                        _ => {}
                    }
                }
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
        if cfg.reduced_motion {
            self.cursor.settle();
        }
    }

    /// Advance all active visual animations by `dt_secs`.
    pub fn step(&mut self, dt_secs: f32) {
        let cfg = self.effective_config();
        let was_active = self.has_active_animations();
        let dt = if dt_secs.is_finite() {
            dt_secs.max(0.0)
        } else {
            0.0
        };
        let spring_dt = dt.min(0.1);
        self.state_elapsed_secs += dt;

        self.cursor.step(
            spring_dt,
            cfg.trail_lifetime_ms as f32 / 1000.0,
            cfg.pointer_trail,
        );
        self.keystrokes.step(dt);

        for r in &mut self.ripples {
            r.age_secs += dt;
        }
        self.ripples.retain(|r| r.age_secs < r.duration_secs);

        if let Some(ref mut ring) = self.hold_ring {
            ring.age_secs += dt;
            if !ring.active && ring.age_secs > 0.25 {
                self.hold_ring = None;
            }
        }
        if let Some(ref mut drag) = self.drag {
            if !drag.active {
                drag.age_secs += dt;
                if drag.age_secs > 1.2 {
                    self.drag = None;
                }
            }
        }
        if let Some(ref mut scroll) = self.scroll {
            scroll.age_secs += dt;
            if scroll.age_secs > 1.5 {
                self.scroll = None;
            }
        }
        if let Some(ref mut wait) = self.wait_arc {
            wait.age_secs += dt;
            wait.elapsed_ms = wait.elapsed_ms.saturating_add((dt * 1000.0) as u64);
            if wait.elapsed_ms >= wait.duration_ms + 450 {
                self.wait_arc = None;
            }
        }
        if let Some(ref mut obs) = self.observe {
            obs.age_secs += dt;
            if obs.age_secs > 0.9 {
                self.observe = None;
            }
        }
        for ann in &mut self.annotations {
            ann.age_secs += dt * cfg.ink_speed_multiplier.max(0.05);
        }
        // Mark dirty on active -> inactive transitions too so one final transparent
        // clear frame is committed before dropping to 0 Hz Idle (H05).
        if was_active || self.has_active_animations() {
            self.dirty = true;
        }
    }

    /// Render the full HUD frame onto a transparent premultiplied RGBA [`Pixmap`].
    pub fn render_frame(&mut self, width: u32, height: u32) -> Option<Pixmap> {
        let mut pixmap = Pixmap::new(width.max(1), height.max(1))?;
        self.render_into(&mut pixmap);
        Some(pixmap)
    }

    /// Render all active feedback layers onto an existing [`Pixmap`] (transparent or backdrop)
    /// and clear the dirty flag once rendered so both `render_frame` and `render_into` return
    /// cleanly to 0 Hz idle when animations complete.
    pub fn render_into(&mut self, pixmap: &mut Pixmap) {
        let _ = self.render_into_with_damage(pixmap);
    }

    /// Render all active feedback layers onto `pixmap` and return conservative canvas-local
    /// dirty rectangles so callers can locally clear and partially upload only touched pixels
    /// instead of zeroing and uploading an entire 4K frame.
    pub fn render_into_with_damage(&mut self, pixmap: &mut Pixmap) -> RenderDamage {
        let cfg = self.effective_config();
        let pm_w = pixmap.width();
        let pm_h = pixmap.height();
        let w = pm_w as f32;
        let h = pm_h as f32;
        let mut damage = RenderDamage::default();

        // 1. Optional ultra-fine hairline frost mist (off by default)
        if cfg.edge_glow {
            let elapsed = if cfg.reduced_motion {
                still_secs(self.session_state)
            } else {
                self.state_elapsed_secs
            };
            render_edge_glow(pixmap, self.session_state, cfg.edge_glow_px, elapsed);
            damage.full_frame = true;
            damage.has_visible = true;
        }

        // 2. Caller annotations, inked progressively
        if cfg.annotations {
            let accent = self.accent().unwrap_or(Color::from_rgba8(59, 130, 246, 255));
            for ann in self.annotations.clone() {
                if let Some((x0, y0, x1, y1)) = self.draw_annotation(pixmap, &ann, &cfg, accent) {
                    damage.push_bounds(x0, y0, x1, y1, pm_w, pm_h);
                }
            }
        }

        // 3. Observe / Zoom ultra-fine 1px neutral corner brackets (zero black tags)
        if cfg.wait_and_observe
            && let Some(obs) = self.observe.clone()
        {
            let alpha = (1.0 - (obs.age_secs / 0.9)).clamp(0.0, 1.0);
            let rx = (obs.roi.x as f32) * w;
            let ry = (obs.roi.y as f32) * h;
            let rw = (obs.roi.width as f32) * w;
            let rh = (obs.roi.height as f32) * h;
            draw_corner_brackets(
                pixmap,
                rx + 0.5,
                ry + 1.0,
                rw,
                rh,
                14.0,
                Color::from_rgba8(255, 255, 255, (alpha * 110.0) as u8),
            );
            draw_corner_brackets(
                pixmap,
                rx,
                ry,
                rw,
                rh,
                14.0,
                Color::from_rgba8(63, 63, 70, (alpha * 105.0) as u8),
            );
            if alpha > 0.0 {
                damage.push_bounds(rx - 4.0, ry - 4.0, rx + rw + 6.0, ry + rh + 6.0, pm_w, pm_h);
            }
        }

        // 4. Delicate silk drag curve (1.5px low-opacity arc, zero dashed blue lines)
        if cfg.pointer_drag
            && let Some(ref drag) = self.drag
        {
            let alpha = if drag.active {
                1.0
            } else {
                (1.0 - drag.age_secs / 1.2).clamp(0.0, 1.0)
            };
            let scale = self.scale_at(&cfg, drag.to_x, drag.to_y);
            draw_drag_trajectory(pixmap, drag, alpha, scale);
            if alpha > 0.0 {
                let mx = (drag.from_x + drag.to_x) * 0.5;
                let my = (drag.from_y + drag.to_y) * 0.5 - 22.0 * scale;
                let pad = 8.0 * scale + 4.0;
                let min_x = drag.from_x.min(drag.to_x).min(mx) - pad;
                let min_y = drag.from_y.min(drag.to_y).min(my) - pad;
                let max_x = drag.from_x.max(drag.to_x).max(mx) + pad;
                let max_y = drag.from_y.max(drag.to_y).max(my) + pad;
                damage.push_bounds(min_x, min_y, max_x, max_y, pm_w, pm_h);
            }
        }

        // 5. Layered low-saturation mist click ripples & subtle hold ring
        if cfg.pointer_clicks {
            let ripples = self.ripples.clone();
            for ripple in &ripples {
                let scale = self.scale_at(&cfg, ripple.x, ripple.y);
                draw_click_ripple(pixmap, ripple, scale, cfg.reduced_motion);
                let pad = 34.0 * scale + 4.0;
                damage.push_bounds(
                    ripple.x - pad,
                    ripple.y - pad,
                    ripple.x + pad,
                    ripple.y + pad,
                    pm_w,
                    pm_h,
                );
            }
            if let Some(ref ring) = self.hold_ring {
                let scale = self.scale_at(&cfg, ring.x, ring.y);
                draw_hold_ring(pixmap, ring, scale, cfg.reduced_motion);
                let pad = 20.0 * scale + 4.0;
                damage.push_bounds(
                    ring.x - pad,
                    ring.y - pad,
                    ring.x + pad,
                    ring.y + pad,
                    pm_w,
                    pm_h,
                );
            }
        }

        // 6. Synthetic rounded frosted pointer + whisper silk trail
        let mut palette = CursorPalette::for_style(cfg.cursor_style);
        if let Some(pack) = &self.ui_pack {
            if let Some(c) = pack.cursor_fill_hex.as_deref().and_then(UiPackStyle::parse_hex) {
                palette.fill = c;
            }
            if let Some(c) = pack.cursor_stroke_hex.as_deref().and_then(UiPackStyle::parse_hex) {
                palette.stroke = c;
            }
        }
        let cursor_size_px =
            f32::from(cfg.cursor_size_px) * self.scale_at(&cfg, self.cursor.x, self.cursor.y);
        render_cursor(
            pixmap,
            &self.cursor,
            cfg.cursor_style,
            cursor_size_px,
            cfg.trail_lifetime_ms as f32 / 1000.0,
            cfg.pointer_cursor,
            cfg.pointer_trail,
            palette,
        );
        if self.cursor.placed {
            if cfg.pointer_trail && self.cursor.trail.len() >= 2 {
                let mut min_x = f32::INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for pt in &self.cursor.trail {
                    min_x = min_x.min(pt.x);
                    min_y = min_y.min(pt.y);
                    max_x = max_x.max(pt.x);
                    max_y = max_y.max(pt.y);
                }
                if min_x.is_finite() {
                    damage.push_bounds(min_x - 4.0, min_y - 4.0, max_x + 4.0, max_y + 4.0, pm_w, pm_h);
                }
            }
            if cfg.pointer_cursor && cfg.cursor_style != divekit_contract::CursorStyle::RippleOnly {
                let pad = cursor_size_px * 1.6 + 8.0;
                damage.push_bounds(
                    self.cursor.x - pad,
                    self.cursor.y - pad,
                    self.cursor.x + pad,
                    self.cursor.y + pad,
                    pm_w,
                    pm_h,
                );
            }
        }

        // 7. Single translucent frosted-glass Ambient Action Pill (non-interactive feedback only;
        // never lingers on Idle/Stopped once transient keystrokes/scroll/wait have cleared,
        // and stays hidden when all pill-feeding feedback toggles are disabled).
        let pill_enabled =
            cfg.keystrokes || cfg.text_input || cfg.pointer_scroll || cfg.wait_and_observe;
        if pill_enabled
            && (!matches!(
                self.session_state,
                OverlaySessionState::Idle | OverlaySessionState::Stopped
            ) || !self.keystrokes.pills().is_empty()
                || self.scroll.is_some()
                || self.wait_arc.is_some())
        {
            let latest_pill = self.keystrokes.pills().last().cloned();
            if let Some((x0, y0, x1, y1)) =
                self.render_ambient_action_pill(pixmap, latest_pill.as_ref(), &cfg)
            {
                damage.push_bounds(x0, y0, x1, y1, pm_w, pm_h);
            }
        }
        self.dirty = false;
        damage
    }

    /// Save the current rendered frame to a PNG file (for offscreen visual QA).
    pub fn save_png(&mut self, width: u32, height: u32, path: impl AsRef<Path>) -> Result<(), String> {
        let pixmap = self
            .render_frame(width, height)
            .ok_or_else(|| "failed to allocate HUD pixmap".to_owned())?;
        save_pixmap_png(&pixmap, path.as_ref())
    }

    /// Single translucent frosted-glass floating pill (`h = 36px`, full pill radius)
    /// showing only the current single action + subtle stop chip — zero stacked dark bricks.
    fn render_ambient_action_pill(
        &mut self,
        pixmap: &mut Pixmap,
        latest_pill: Option<&FeedbackPill>,
        cfg: &InputFeedbackConfig,
    ) -> Option<(f32, f32, f32, f32)> {
        let w = pixmap.width() as f32;
        let h = pixmap.height() as f32;
        let confirming = self.session_state == OverlaySessionState::Confirming;
        // A pending decision outranks whatever was typed last.
        let latest_pill = latest_pill.filter(|_| !confirming);
        let follow_pt = if self.cursor.placed {
            Some((self.cursor.x, self.cursor.y))
        } else {
            self.last_follow_anchor
        };
        let (bx, by, bw, bh) = self
            .anchor_rect
            .filter(|&(_, _, rw, rh)| rw >= 1.0 && rh >= 1.0)
            .unwrap_or((0.0, 0.0, w, h));
        let scale = match follow_pt.filter(|_| cfg.anchor == FeedbackAnchor::FollowCursor) {
            Some((x, y)) => self.scale_at(cfg, x, y),
            None => self.scale_at(cfg, bx + bw * 0.5, by + bh * 0.5),
        };
        let pill_h = 36.0 * scale;
        let radius = pill_h * 0.5;

        let (dot_color, fallback_action) = match self.session_state {
            OverlaySessionState::Working => (Color::from_rgba8(22, 163, 74, 235), "正在处理当前步骤"),
            OverlaySessionState::Confirming => (Color::from_rgba8(217, 119, 6, 235), "等待确认"),
            OverlaySessionState::Takeover => (Color::from_rgba8(13, 148, 136, 235), "已由你接管"),
            OverlaySessionState::Stopped => (Color::from_rgba8(220, 38, 38, 225), "已停止"),
            OverlaySessionState::Idle => (Color::from_rgba8(113, 113, 122, 220), "Kiki Dive"),
        };

        let dot_color = match self.session_state {
            OverlaySessionState::Working => self.accent().unwrap_or(dot_color),
            _ => dot_color,
        };

        let scroll_label = self.scroll.as_ref().map(|s| {
            let arrow = if s.delta_y < 0 {
                "↓"
            } else if s.delta_y > 0 {
                "↑"
            } else if s.delta_x < 0 {
                "←"
            } else {
                "→"
            };
            format!("滚动 {arrow} {}", s.delta_y.abs().max(s.delta_x.abs()).max(1))
        });

        let wait_label = self.wait_arc.as_ref().map(|wait| {
            let secs = (wait.duration_ms.saturating_sub(wait.elapsed_ms)) as f32 / 1000.0;
            match wait.reason.as_deref() {
                Some(r) if !r.is_empty() => format!("等待 {secs:.1}s · {r}"),
                _ => format!("等待 {secs:.1}s"),
            }
        });

        let action_text: Option<String> = match latest_pill.map(|p| &p.kind) {
            _ if confirming => Some(match self.state_reason.as_deref() {
                Some(reason) => format!("{fallback_action} · {}", ellipsized(reason, 40)),
                None => fallback_action.to_owned(),
            }),
            Some(PillKind::Text { masked: true, .. }) => Some("敏感输入 · 已遮蔽".to_owned()),
            Some(PillKind::Text { text, .. }) => Some(format!("输入 · {text}")),
            Some(PillKind::BrowserStep { op, summary }) => Some(format!("浏览器 · {op} {summary}")),
            Some(PillKind::Hotkey { .. }) => scroll_label.or(wait_label),
            None => wait_label
                .or(scroll_label)
                .or_else(|| Some(fallback_action.to_owned())),
        };

        let hotkey_info: Option<(&[String], u32, bool)> = match latest_pill {
            Some(FeedbackPill {
                kind: PillKind::Hotkey { keys, held },
                repeat,
                ..
            }) if cfg.keystrokes => Some((keys.as_slice(), *repeat, *held)),
            _ => None,
        };

        // Compute adaptive compact pill width from real shaped text widths so
        // rendered glyphs and damage bounds share one source of truth.
        let mut inner_w = 16.0 * scale + 12.0 * scale; // left pad + dot
        let action_text_w = action_text
            .as_deref()
            .map(|txt| self.measure_text_width(txt, 12.5 * scale, true))
            .unwrap_or(0.0);
        if action_text.is_some() {
            inner_w += action_text_w + 6.0 * scale;
        }
        let keycap_widths: Vec<f32> = hotkey_info
            .map(|(keys, _, _)| {
                keys.iter()
                    .map(|k| self.measure_text_width(k, 11.0 * scale, true))
                    .collect()
            })
            .unwrap_or_default();
        if let Some((keys, repeat, held)) = hotkey_info {
            if action_text.is_some() {
                inner_w += 12.0 * scale; // subtle separator dot
            }
            for (i, text_w) in keycap_widths.iter().copied().enumerate() {
                if i > 0 {
                    inner_w += 4.0 * scale;
                }
                inner_w += (text_w + 12.0 * scale).max(20.0 * scale);
            }
            if held {
                inner_w += self.measure_text_width("按住", 11.0 * scale, false) + 8.0 * scale;
            } else if repeat > 1 {
                let rep = format!("×{repeat}");
                inner_w += self.measure_text_width(&rep, 11.5 * scale, true) + 8.0 * scale;
            }
            let _ = keys;
            inner_w += 6.0 * scale;
        }
        let pill_w = (inner_w + 18.0 * scale).clamp(112.0 * scale, 540.0 * scale);

        let (raw_opacity, pill_y_offset, _) = latest_pill
            .map(FeedbackPill::visual_state)
            .unwrap_or((1.0, 0.0, 1.0));
        // Keep full readability through `hold_secs` (including frame 0 before the first
        // tick) and smoothly modulate opacity across the configured `fade_ms` tail (H05).
        let pill_opacity = match latest_pill {
            Some(pill) if pill.age_secs <= pill.hold_secs => 1.0,
            _ => raw_opacity.clamp(0.0, 1.0),
        };
        let whole_pill_alpha = if matches!(self.session_state, OverlaySessionState::Idle)
            && self.scroll.is_none()
            && self.wait_arc.is_none()
            && latest_pill.is_some()
        {
            pill_opacity
        } else {
            1.0
        };
        if whole_pill_alpha <= 0.01 {
            return None;
        }
        let scale_a = |base: u8, mult: f32| -> u8 {
            ((f32::from(base) * mult).round()).clamp(0.0, 255.0) as u8
        };
        let ox = cfg.offset_x_px as f32;
        let oy = cfg.offset_y_px as f32;
        let (x, mut y, clamp_by, clamp_bh) = match cfg.anchor {
            FeedbackAnchor::FollowCursor if follow_pt.is_some() => {
                let (fx, fy) = follow_pt.unwrap();
                let (fbx, fby, fbw, fbh) = self.follow_bounds_for(fx, fy, w, h);
                let desired_x = fx - pill_w * 0.5;
                let desired_y = if fy + 28.0 * scale + pill_h <= fby + fbh - 12.0 {
                    fy + 28.0 * scale
                } else {
                    fy - pill_h - 20.0 * scale
                };
                (
                    desired_x.clamp(fbx + 12.0, (fbx + fbw - pill_w - 12.0).max(fbx + 12.0)),
                    desired_y.clamp(fby + 12.0, (fby + fbh - pill_h - 12.0).max(fby + 12.0)),
                    fby,
                    fbh,
                )
            }
            FeedbackAnchor::TopLeft => (bx + ox, by + oy.max(18.0 * scale), by, bh),
            FeedbackAnchor::TopCenter => {
                (bx + (bw - pill_w) * 0.5, by + oy.max(18.0 * scale), by, bh)
            }
            FeedbackAnchor::TopRight => {
                (bx + bw - pill_w - ox, by + oy.max(18.0 * scale), by, bh)
            }
            FeedbackAnchor::BottomLeft => {
                (bx + ox, by + bh - pill_h - oy.max(22.0 * scale), by, bh)
            }
            FeedbackAnchor::BottomCenter | FeedbackAnchor::FollowCursor => (
                bx + (bw - pill_w) * 0.5,
                by + bh - pill_h - oy.max(22.0 * scale),
                by,
                bh,
            ),
            FeedbackAnchor::BottomRight => (
                bx + bw - pill_w - ox,
                by + bh - pill_h - oy.max(22.0 * scale),
                by,
                bh,
            ),
            FeedbackAnchor::Custom => (
                (bx + ox).clamp(bx + 12.0, (bx + bw - pill_w - 12.0).max(bx + 12.0)),
                (by + oy).clamp(by + 12.0, (by + bh - pill_h - 12.0).max(by + 12.0)),
                by,
                bh,
            ),
        };
        if matches!(self.session_state, OverlaySessionState::Idle)
            && latest_pill.is_some()
            && !cfg.reduced_motion
        {
            y = (y + pill_y_offset * scale).clamp(
                clamp_by + 4.0,
                (clamp_by + clamp_bh - pill_h - 4.0).max(clamp_by + 4.0),
            );
        }

        // 1. Soft multi-layer ambient drop shadow (macOS Liquid Glass depth)
        for (dy, spread, alpha) in [(10.0, 2.5, 11u8), (5.0, 1.0, 15u8), (2.0, 0.0, 18u8)] {
            draw_rounded_rect_fill(
                pixmap,
                x - spread,
                y + dy * scale,
                pill_w + spread * 2.0,
                pill_h,
                radius + spread,
                Color::from_rgba8(15, 23, 42, scale_a(alpha, whole_pill_alpha)),
            );
        }

        // 2. Frosted liquid-ivory translucent body + crisp inner specular rim + outer hairline
        draw_rounded_rect_fill(
            pixmap,
            x,
            y,
            pill_w,
            pill_h,
            radius,
            Color::from_rgba8(255, 255, 255, scale_a(224, whole_pill_alpha)),
        );
        draw_rounded_rect_stroke(
            pixmap,
            x + 1.0,
            y + 1.0,
            pill_w - 2.0,
            pill_h - 2.0,
            (radius - 1.0).max(1.0),
            Color::from_rgba8(255, 255, 255, scale_a(235, whole_pill_alpha)),
            1.0,
        );
        draw_rounded_rect_stroke(
            pixmap,
            x,
            y,
            pill_w,
            pill_h,
            radius,
            Color::from_rgba8(24, 24, 27, scale_a(28, whole_pill_alpha)),
            1.0,
        );

        // 3. Soft 6px breathing status dot + whisper halo
        let mut cursor_x = x + 16.0 * scale;
        let cy = y + pill_h * 0.5;
        let mut halo = PathBuilder::new();
        halo.push_circle(cursor_x + 3.0 * scale, cy, 6.2 * scale);
        if let Some(p) = halo.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color(
                Color::from_rgba(
                    dot_color.red(),
                    dot_color.green(),
                    dot_color.blue(),
                    0.16 * whole_pill_alpha,
                )
                .unwrap_or(dot_color),
            );
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        let mut dot = PathBuilder::new();
        dot.push_circle(cursor_x + 3.0 * scale, cy, 3.0 * scale);
        if let Some(p) = dot.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color(
                Color::from_rgba(
                    dot_color.red(),
                    dot_color.green(),
                    dot_color.blue(),
                    dot_color.alpha() * whole_pill_alpha,
                )
                .unwrap_or(dot_color),
            );
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        cursor_x += 13.0 * scale;

        let pad = 6.0 * scale + 4.0;
        let mut dmg_x0 = x - pad;
        let mut dmg_y0 = y - pad;
        let mut dmg_x1 = x + pill_w + pad;
        let mut dmg_y1 = y + pill_h + 12.0 * scale + pad;
        let clip_right = Some((x + pill_w - 8.0 * scale).max(x));
        let mut extend_dmg = |bbox: Option<(f32, f32, f32, f32)>| {
            if let Some((bx0, by0, bx1, by1)) = bbox {
                dmg_x0 = dmg_x0.min(bx0 - 1.0);
                dmg_y0 = dmg_y0.min(by0 - 1.0);
                dmg_x1 = dmg_x1.max(bx1 + 1.0);
                dmg_y1 = dmg_y1.max(by1 + 1.0);
            }
        };

        // 4. Current single action text (calm near-black ink #18181B)
        let content_alpha = if latest_pill.is_some() {
            pill_opacity.clamp(0.0, 1.0)
        } else {
            whole_pill_alpha
        };
        if let Some(ref txt) = action_text {
            extend_dmg(self.draw_text_clipped(
                pixmap,
                txt,
                cursor_x,
                y + 9.5 * scale,
                12.5 * scale,
                Color::from_rgba8(24, 24, 27, scale_a(235, content_alpha)),
                true,
                clip_right,
            ));
            cursor_x += action_text_w + 6.0 * scale;
        }

        // 5. Optional tactile alabaster micro-keycaps (Raycast / Apple light keycap feel)
        if let Some((keys, repeat, held)) = hotkey_info {
            if action_text.is_some() {
                let mut sep = PathBuilder::new();
                sep.push_circle(cursor_x + 2.0 * scale, cy, 1.4 * scale);
                if let Some(p) = sep.finish() {
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    paint.set_color_rgba8(113, 113, 122, scale_a(120, content_alpha));
                    pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                }
                cursor_x += 10.0 * scale;
            }
            let pack_color = |hex: Option<&String>| {
                hex.and_then(|hex| UiPackStyle::parse_hex(hex)).map(|c| {
                    let c = c.to_color_u8();
                    (c.red(), c.green(), c.blue())
                })
            };
            let pack = self.ui_pack.as_ref();
            let cap_bg = pack_color(pack.and_then(|p| p.keycap_bg_hex.as_ref()))
                .unwrap_or((244, 244, 246));
            let cap_fg = pack_color(pack.and_then(|p| p.keycap_fg_hex.as_ref()))
                .unwrap_or((39, 39, 42));
            let cap_h = 21.0 * scale;
            let cap_y = y + (pill_h - cap_h) * 0.5;
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    cursor_x += 4.0 * scale;
                }
                let text_w = keycap_widths.get(i).copied().unwrap_or(0.0);
                let cap_w = (text_w + 12.0 * scale).max(20.0 * scale);
                extend_dmg(Some((
                    cursor_x - 2.0,
                    cap_y - 2.0,
                    cursor_x + cap_w + 3.0,
                    cap_y + cap_h + 3.0,
                )));
                // Subtle bottom bevel
                draw_rounded_rect_fill(
                    pixmap,
                    cursor_x,
                    cap_y + 1.0,
                    cap_w,
                    cap_h,
                    5.5 * scale,
                    Color::from_rgba8(24, 24, 27, scale_a(22, content_alpha)),
                );
                draw_rounded_rect_fill(
                    pixmap,
                    cursor_x,
                    cap_y,
                    cap_w,
                    cap_h,
                    5.5 * scale,
                    Color::from_rgba8(cap_bg.0, cap_bg.1, cap_bg.2, scale_a(250, content_alpha)),
                );
                draw_rounded_rect_stroke(
                    pixmap,
                    cursor_x,
                    cap_y,
                    cap_w,
                    cap_h,
                    5.5 * scale,
                    Color::from_rgba8(24, 24, 27, scale_a(28, content_alpha)),
                    1.0,
                );
                extend_dmg(self.draw_text_clipped(
                    pixmap,
                    key,
                    cursor_x + (cap_w - text_w) * 0.5,
                    cap_y + 3.5 * scale,
                    11.0 * scale,
                    Color::from_rgba8(cap_fg.0, cap_fg.1, cap_fg.2, scale_a(235, content_alpha)),
                    true,
                    clip_right,
                ));
                cursor_x += cap_w;
            }
            if held {
                extend_dmg(self.draw_text_clipped(
                    pixmap,
                    "按住",
                    cursor_x + 5.0 * scale,
                    y + 10.5 * scale,
                    11.0 * scale,
                    Color::from_rgba8(113, 113, 122, scale_a(220, content_alpha)),
                    false,
                    clip_right,
                ));
            } else if repeat > 1 {
                let rep = format!("×{repeat}");
                extend_dmg(self.draw_text_clipped(
                    pixmap,
                    &rep,
                    cursor_x + 5.0 * scale,
                    y + 10.0 * scale,
                    11.5 * scale,
                    Color::from_rgba8(113, 113, 122, scale_a(225, content_alpha)),
                    true,
                    clip_right,
                ));
            }
        }
        Some((dmg_x0, dmg_y0, dmg_x1, dmg_y1))
    }

    fn accent(&self) -> Option<Color> {
        self.ui_pack
            .as_ref()
            .and_then(|pack| pack.accent_hex.as_deref())
            .and_then(UiPackStyle::parse_hex)
    }

    fn draw_annotation(
        &mut self,
        pixmap: &mut Pixmap,
        ann: &Annotation,
        cfg: &InputFeedbackConfig,
        ink: Color,
    ) -> Option<(f32, f32, f32, f32)> {
        let max_x = pixmap.width().saturating_sub(1) as f32;
        let max_y = pixmap.height().saturating_sub(1) as f32;
        let at = |p: NormPoint| {
            (
                p.x.clamp(0.0, 1.0) as f32 * max_x,
                p.y.clamp(0.0, 1.0) as f32 * max_y,
            )
        };
        let progress = (ann.age_secs / INK_SECS).clamp(0.0, 1.0);
        let (points, label_at) = match &ann.mark {
            Mark::Circle { center, radius_px } => {
                let (cx, cy) = at(*center);
                let radius = radius_px.clamp(1.0, 20_000.0);
                let points: Vec<_> = (0..=72)
                    .map(|step| {
                        let angle = step as f32 / 72.0 * std::f32::consts::TAU
                            - std::f32::consts::FRAC_PI_2;
                        (cx + angle.cos() * radius, cy + angle.sin() * radius)
                    })
                    .collect();
                (points, (cx + radius, cy - radius))
            }
            Mark::Box { rect } => {
                let (x, y) = at(NormPoint { x: rect.x, y: rect.y });
                let (r, b) = at(NormPoint {
                    x: rect.x + rect.width,
                    y: rect.y + rect.height,
                });
                (vec![(x, y), (r, y), (r, b), (x, b), (x, y)], (x, b))
            }
            Mark::Arrow { from, to } => (vec![at(*from), at(*to)], at(*to)),
            Mark::Label { at: point } => (Vec::new(), at(*point)),
        };
        let scale = self.scale_at(cfg, label_at.0, label_at.1);
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_bx = f32::NEG_INFINITY;
        let mut max_by = f32::NEG_INFINITY;
        let stroke_pad = 18.0 * scale + 4.0;
        for &(px, py) in &points {
            min_x = min_x.min(px - stroke_pad);
            min_y = min_y.min(py - stroke_pad);
            max_bx = max_bx.max(px + stroke_pad);
            max_by = max_by.max(py + stroke_pad);
        }
        // A light underlay keeps the ink readable on dark content.
        let halo = Color::from_rgba8(255, 255, 255, 170);
        draw_partial_line(pixmap, &points, progress, halo, 5.0 * scale);
        draw_partial_line(pixmap, &points, progress, ink, 3.0 * scale);
        if let Mark::Arrow { .. } = ann.mark
            && progress >= 1.0
            && let [(fx, fy), (tx, ty)] = points[..]
        {
            let angle = (ty - fy).atan2(tx - fx);
            for (width, color) in [(5.0, halo), (3.0, ink)] {
                let tip = |turn: f32| {
                    let a = angle + turn;
                    (tx - a.cos() * 14.0 * scale, ty - a.sin() * 14.0 * scale)
                };
                draw_partial_line(
                    pixmap,
                    &[tip(0.5), (tx, ty), tip(-0.5)],
                    1.0,
                    color,
                    width * scale,
                );
            }
        }
        if let Some(text) = ann.label.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            let text = ellipsized(text, 60);
            let size = 13.0 * scale;
            let text_w = self.measure_text_width(&text, size, true);
            let width = (text_w + 16.0 * scale).min(max_x.max(1.0));
            let height = 26.0 * scale;
            let x = label_at.0.min(max_x - width).max(0.0);
            let y = (label_at.1 + 6.0 * scale).min(max_y - height).max(0.0);
            draw_rounded_rect_fill(
                pixmap,
                x,
                y,
                width,
                height,
                7.0 * scale,
                Color::from_rgba8(24, 24, 27, (225.0 * progress) as u8),
            );
            let text_bbox = self.draw_text_clipped(
                pixmap,
                &text,
                x + 8.0 * scale,
                y + 5.0 * scale,
                size,
                Color::from_rgba8(255, 255, 255, (245.0 * progress) as u8),
                true,
                Some((x + width - 4.0 * scale).max(x)),
            );
            min_x = min_x.min(x - 4.0);
            min_y = min_y.min(y - 4.0);
            max_bx = max_bx.max(x + width + 4.0);
            max_by = max_by.max(y + height + 4.0);
            if let Some((tx0, ty0, tx1, ty1)) = text_bbox {
                min_x = min_x.min(tx0 - 1.0);
                min_y = min_y.min(ty0 - 1.0);
                max_bx = max_bx.max(tx1 + 1.0);
                max_by = max_by.max(ty1 + 1.0);
            }
        }
        min_x.is_finite().then_some((min_x, min_y, max_bx, max_by))
    }

    fn measure_text_width(&mut self, text: &str, size: f32, bold: bool) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let metrics = Metrics::new(size, size * 1.3);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(None, None);
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::SEMIBOLD);
        }
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0_f32, f32::max)
    }

    #[cfg(test)]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
        bold: bool,
    ) -> Option<(f32, f32, f32, f32)> {
        self.draw_text_clipped(pixmap, text, x, y, size, color, bold, None)
    }

    fn draw_text_clipped(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
        bold: bool,
        max_x_clip: Option<f32>,
    ) -> Option<(f32, f32, f32, f32)> {
        let metrics = Metrics::new(size, size * 1.3);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(None, Some(size * 2.0));
        let mut attrs = Attrs::new().family(Family::SansSerif);
        if bold {
            attrs = attrs.weight(Weight::SEMIBOLD);
        }
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let text_color = TextColor::rgba(
            (color.red() * 255.0) as u8,
            (color.green() * 255.0) as u8,
            (color.blue() * 255.0) as u8,
            (color.alpha() * 255.0) as u8,
        );
        let width = pixmap.width();
        let pw = width as i32;
        let ph = pixmap.height() as i32;
        let clip_right = max_x_clip.map(|v| v.floor() as i32).unwrap_or(pw).min(pw);
        let pixels = pixmap.pixels_mut();
        let mut min_px = i32::MAX;
        let mut min_py = i32::MAX;
        let mut max_px = i32::MIN;
        let mut max_py = i32::MIN;

        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            text_color,
            |gx, gy, _w, _h, col| {
                let px = x.round() as i32 + gx;
                let py = y.round() as i32 + gy;
                // cosmic-text reports glyph coverage alone and drops the alpha it was given.
                let alpha = ((u16::from(col.a()) * u16::from(text_color.a()) + 127) / 255) as u8;
                if px < 0 || py < 0 || px >= clip_right || py >= ph || alpha == 0 {
                    return;
                }
                let idx = (py as u32 * width + px as u32) as usize;
                let src = tiny_skia::ColorU8::from_rgba(col.r(), col.g(), col.b(), alpha).premultiply();
                let dst = pixels[idx];
                let inv = 255u16 - u16::from(src.alpha());
                let r = u16::from(src.red()) + (u16::from(dst.red()) * inv + 127) / 255;
                let g = u16::from(src.green()) + (u16::from(dst.green()) * inv + 127) / 255;
                let b = u16::from(src.blue()) + (u16::from(dst.blue()) * inv + 127) / 255;
                let a = u16::from(src.alpha()) + (u16::from(dst.alpha()) * inv + 127) / 255;
                if let Some(pm) = tiny_skia::PremultipliedColorU8::from_rgba(
                    r.min(255) as u8,
                    g.min(255) as u8,
                    b.min(255) as u8,
                    a.min(255) as u8,
                ) {
                    pixels[idx] = pm;
                    min_px = min_px.min(px);
                    min_py = min_py.min(py);
                    max_px = max_px.max(px);
                    max_py = max_py.max(py);
                }
            },
        );
        (min_px <= max_px && min_py <= max_py).then_some((
            min_px as f32,
            min_py as f32,
            (max_px + 1) as f32,
            (max_py + 1) as f32,
        ))
    }
}

fn ellipsized(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut short: String = line.chars().take(limit.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// Strokes the leading `progress` share of a polyline.
fn draw_partial_line(
    pixmap: &mut Pixmap,
    points: &[(f32, f32)],
    progress: f32,
    color: Color,
    width: f32,
) {
    let length = |a: (f32, f32), b: (f32, f32)| (b.0 - a.0).hypot(b.1 - a.1);
    let total: f32 = points.windows(2).map(|pair| length(pair[0], pair[1])).sum();
    let mut left = total * progress.clamp(0.0, 1.0);
    let Some(&first) = points.first() else {
        return;
    };
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for pair in points.windows(2) {
        let segment = length(pair[0], pair[1]);
        if segment <= 0.0 {
            continue;
        }
        let share = (left / segment).min(1.0);
        pb.line_to(
            pair[0].0 + (pair[1].0 - pair[0].0) * share,
            pair[0].1 + (pair[1].1 - pair[0].1) * share,
        );
        left -= segment;
        if left <= 0.0 {
            break;
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

/// Save a premultiplied `tiny-skia::Pixmap` as a straight-alpha PNG file.
pub fn save_pixmap_png(pixmap: &Pixmap, path: &Path) -> Result<(), String> {
    let mut raw = Vec::with_capacity((pixmap.width() * pixmap.height() * 4) as usize);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        raw.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    let img = image::RgbaImage::from_raw(pixmap.width(), pixmap.height(), raw)
        .ok_or_else(|| "failed to build RGBA image buffer".to_owned())?;
    img.save(path)
        .map_err(|e| format!("failed to encode PNG {}: {e}", path.display()))
}

fn draw_click_ripple(pixmap: &mut Pixmap, ripple: &ClickRipple, scale: f32, still: bool) {
    let t = (ripple.age_secs / ripple.duration_secs.max(0.05)).clamp(0.0, 1.0);
    let ease = if still { 0.6 } else { 1.0 - (1.0 - t).powi(3) };
    let alpha = (1.0 - t).powf(0.85);
    // Low-saturation calm mist palette (never screaming electric blue)
    let [r, g, b] = match ripple.button {
        MouseButton::Left => [113u8, 128, 148],
        MouseButton::Right => [186, 154, 114],
        MouseButton::Middle => [112, 162, 152],
    };

    // Soft layered radial mist washes (capped <= 0.24 alpha)
    for (radius_mul, opacity_cap) in [(26.0, 0.08_f32), (17.0, 0.12_f32), (10.0, 0.16_f32)] {
        let rad = (5.0 + ease * radius_mul) * scale;
        let mut pb = PathBuilder::new();
        pb.push_circle(ripple.x, ripple.y, rad);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color_rgba8(r, g, b, (alpha * opacity_cap * 255.0).round() as u8);
            pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    // Whisper 1px outer halo ring (<= 0.22 alpha)
    let r_ring = (7.0 + ease * 24.0) * scale;
    let mut ring = PathBuilder::new();
    ring.push_circle(ripple.x, ripple.y, r_ring);
    if let Some(path) = ring.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color_rgba8(r, g, b, (alpha * 0.22 * 255.0).round() as u8);
        let stroke = Stroke {
            width: scale,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_hold_ring(pixmap: &mut Pixmap, ring: &HoldRing, scale: f32, still: bool) {
    let progress = if still {
        1.0
    } else if ring.active {
        (0.18 + ring.age_secs / 0.85).clamp(0.0, 1.0)
    } else {
        (ring.age_secs / 0.85).clamp(0.0, 1.0)
    };
    let color = match ring.button {
        MouseButton::Left => Color::from_rgba8(82, 82, 91, 145),
        MouseButton::Right => Color::from_rgba8(180, 130, 70, 145),
        MouseButton::Middle => Color::from_rgba8(72, 148, 136, 145),
    };
    draw_arc_ring(pixmap, ring.x, ring.y, 16.0 * scale, progress, color, 1.5 * scale);
}

fn draw_arc_ring(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    progress: f32,
    color: Color,
    width: f32,
) {
    let steps = 28;
    let max_step = ((progress.clamp(0.0, 1.0)) * steps as f32).ceil() as usize;
    if max_step == 0 {
        return;
    }
    let mut pb = PathBuilder::new();
    for i in 0..=max_step {
        let angle = -std::f32::consts::FRAC_PI_2
            + (i as f32 / steps as f32) * std::f32::consts::TAU;
        let px = cx + angle.cos() * radius;
        let py = cy + angle.sin() * radius;
        if i == 0 {
            pb.move_to(px, py);
        } else {
            pb.line_to(px, py);
        }
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_drag_trajectory(pixmap: &mut Pixmap, drag: &DragTrace, alpha: f32, scale: f32) {
    // Whisper-thin 1.5px fading silk arc (alpha 0.12–0.26, zero harsh dashed blue lines)
    let mx = (drag.from_x + drag.to_x) * 0.5;
    let my = (drag.from_y + drag.to_y) * 0.5 - 22.0 * scale;
    let segments = 18;
    let mut prev = (drag.from_x, drag.from_y);
    for i in 1..=segments {
        let t = i as f32 / segments as f32;
        let inv = 1.0 - t;
        let x = inv * inv * drag.from_x + 2.0 * inv * t * mx + t * t * drag.to_x;
        let y = inv * inv * drag.from_y + 2.0 * inv * t * my + t * t * drag.to_y;
        let seg_alpha = (alpha * (0.10 + 0.16 * t) * 255.0).round() as u8;
        let mut seg = PathBuilder::new();
        seg.move_to(prev.0, prev.1);
        seg.line_to(x, y);
        if let Some(path) = seg.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color_rgba8(100, 116, 139, seg_alpha);
            let stroke = Stroke {
                width: 1.5 * scale,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        prev = (x, y);
    }

    // Subtle hollow frosted origin pin (no solid blue dots)
    let mut start = PathBuilder::new();
    start.push_circle(drag.from_x, drag.from_y, 3.5 * scale);
    if let Some(path) = start.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color_rgba8(100, 116, 139, (alpha * 72.0) as u8);
        let stroke = Stroke {
            width: 1.1 * scale,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_corner_brackets(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    arm: f32,
    color: Color,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y + arm);
    pb.line_to(x, y);
    pb.line_to(x + arm, y);
    pb.move_to(x + w - arm, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + arm);
    pb.move_to(x + w, y + h - arm);
    pb.line_to(x + w, y + h);
    pb.line_to(x + w - arm, y + h);
    pb.move_to(x + arm, y + h);
    pb.line_to(x, y + h);
    pb.line_to(x, y + h - arm);

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<SkiaPath> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn draw_rounded_rect_fill(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    if let Some(path) = rounded_rect_path(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_rounded_rect_stroke(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    width: f32,
) {
    let _ = Rect::from_xywh(x, y, w, h);
    if let Some(path) = rounded_rect_path(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_renders_all_feedback_events_and_returns_to_zero_hz_idle() {
        let mut engine = HudOverlayEngine::new(InputFeedbackConfig::default());
        assert_eq!(engine.next_pacing(), FramePacing::ImmediateDirty);
        let _ = engine.render_frame(960, 540).expect("initial clear frame");
        assert_eq!(engine.next_pacing(), FramePacing::Idle);

        engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 1,
                session_id: "s1".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            960,
            540,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 2,
                session_id: "s1".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 0.42, y: 0.45 },
                    vx: 600.0,
                    vy: -200.0,
                    semantic: CursorSemantic::Pointer,
                },
            },
            960,
            540,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 3,
                session_id: "s1".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerButton {
                    point: NormPoint { x: 0.42, y: 0.45 },
                    button: MouseButton::Left,
                    phase: PointerButtonPhase::Click,
                    count: 1,
                },
            },
            960,
            540,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 4,
                session_id: "s1".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "S".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            960,
            540,
        );

        engine.step(0.05);
        let frame = engine.render_frame(960, 540).expect("rendered frame");
        let non_transparent = frame.pixels().iter().filter(|p| p.alpha() > 0).count();
        assert!(non_transparent > 1000, "rendered HUD must draw visible pixels");
    }

    #[test]
    fn render_into_clears_dirty_closed_endpoint_maps_and_stopped_returns_to_zero_hz() {
        let mut engine = HudOverlayEngine::new(InputFeedbackConfig::default());
        let mut pixmap = Pixmap::new(100, 50).expect("pixmap");
        assert_eq!(engine.next_pacing(), FramePacing::ImmediateDirty);
        engine.render_into(&mut pixmap);
        assert_eq!(
            engine.next_pacing(),
            FramePacing::Idle,
            "render_into must clear dirty so idle drops to 0 Hz"
        );

        // Closed-endpoint mapping: NormPoint(1.0, 1.0) -> (99.0, 49.0), not (100.0, 50.0)
        engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s1".into(),
                monitor_id: Some("mon-a".into()),
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 1.0, y: 1.0 },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            100,
            50,
        );
        assert!((engine.cursor.target_x - 99.0).abs() < 1e-4);
        assert!((engine.cursor.target_y - 49.0).abs() < 1e-4);

        // Double-click creates 2 ripples
        engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 20,
                session_id: "s1".into(),
                monitor_id: Some("mon-a".into()),
                payload: RuntimeEventPayload::PointerButton {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    phase: PointerButtonPhase::Click,
                    count: 2,
                },
            },
            100,
            50,
        );
        assert_eq!(engine.ripples.len(), 2, "double click must spawn 2 ripples");

        // Cross-monitor jump breaks trail
        engine.step(0.03);
        engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 30,
                session_id: "s1".into(),
                monitor_id: Some("mon-b".into()),
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 0.2, y: 0.2 },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            100,
            50,
        );
        assert!(engine.cursor.trail.is_empty(), "monitor switch must break cursor trail");

        // Stopped clears pills & trail and settles back to 0 Hz idle
        engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 40,
                session_id: "s1".into(),
                monitor_id: Some("mon-b".into()),
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "N".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            100,
            50,
        );
        assert!(!engine.keystrokes.pills().is_empty());
        engine.ingest_event(
            &RuntimeEvent {
                seq: 5,
                ts_ms: 50,
                session_id: "s1".into(),
                monitor_id: Some("mon-b".into()),
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Stopped,
                    reason: None,
                },
            },
            100,
            50,
        );
        assert!(engine.keystrokes.pills().is_empty());
        for _ in 0..40 {
            engine.step(0.05);
        }
        let mut stopped_frame = Pixmap::new(100, 50).expect("stopped pixmap");
        engine.render_into(&mut stopped_frame);
        assert_eq!(
            stopped_frame.pixels().iter().filter(|p| p.alpha() > 0).count(),
            0,
            "Stopped frame must render zero residual pixels"
        );
        assert_eq!(
            engine.next_pacing(),
            FramePacing::Idle,
            "Stopped session must settle back to 0 Hz idle"
        );
    }

    #[test]
    fn h05_h06_h07_keystroke_survives_action_finished_clears_final_frame_and_follows_cursor() {
        let count_visible = |pm: &Pixmap| pm.pixels().iter().filter(|p| p.alpha() > 0).count();

        // 1. Working -> Ctrl+N -> Idle (ActionFinished): capsule MUST stay visible during hold window.
        let mut engine = HudOverlayEngine::new(InputFeedbackConfig::default());
        engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 100,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            960,
            540,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 110,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "N".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            960,
            540,
        );
        let during_working = engine.render_frame(960, 540).expect("working frame");
        assert!(count_visible(&during_working) > 500);

        engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 120,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Idle,
                    reason: None,
                },
            },
            960,
            540,
        );
        let right_after_idle = engine.render_frame(960, 540).expect("idle hold frame");
        assert!(
            count_visible(&right_after_idle) > 500,
            "ActionFinished (Idle) must keep Ctrl+N capsule readable during hold_ms"
        );

        // 2. Drive frames strictly by `next_pacing()` until Idle: final frame MUST be 0 visible pixels!
        let mut last_committed_px = count_visible(&right_after_idle);
        let mut steps = 0usize;
        while steps < 100 {
            engine.step(0.05);
            steps += 1;
            match engine.next_pacing() {
                FramePacing::Idle => break,
                FramePacing::ImmediateDirty
                | FramePacing::AutoVsync { .. }
                | FramePacing::FixedCap { .. } => {
                    let frame = engine.render_frame(960, 540).expect("paced frame");
                    last_committed_px = count_visible(&frame);
                    if matches!(engine.next_pacing(), FramePacing::Idle) {
                        break;
                    }
                }
            }
        }
        assert_eq!(
            engine.next_pacing(),
            FramePacing::Idle,
            "keystroke capsule must finish within 5s"
        );
        assert_eq!(
            last_committed_px, 0,
            "final scheduler-committed frame before Idle must be completely transparent (0 px), got {last_committed_px}"
        );

        // 3. Move -> Idle must clear stationary cursor cleanly (0 px, not 636 px).
        engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 4000,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 0.4, y: 0.4 },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            960,
            540,
        );
        let moved = engine.render_frame(960, 540).expect("moved frame");
        assert!(count_visible(&moved) > 0);
        engine.ingest_event(
            &RuntimeEvent {
                seq: 5,
                ts_ms: 4010,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            960,
            540,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 6,
                ts_ms: 4020,
                session_id: "s-h05".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Idle,
                    reason: None,
                },
            },
            960,
            540,
        );
        let move_idle = engine.render_frame(960, 540).expect("move idle frame");
        assert_eq!(
            count_visible(&move_idle),
            0,
            "Move -> Idle must not leave stationary proxy cursor pixels"
        );

        // 4. H06: click count > 5 must NOT be silently clamped to 5.
        engine.ingest_event(
            &RuntimeEvent {
                seq: 7,
                ts_ms: 4100,
                session_id: "s-h06".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerButton {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    phase: PointerButtonPhase::Click,
                    count: 7,
                },
            },
            960,
            540,
        );
        assert_eq!(engine.ripples.len(), 7, "click count 7 must not be clamped to 5");

        // 5. H07: FollowCursor anchor places the pill near cursor (top-left), not bottom-center.
        let mut follow_cfg = InputFeedbackConfig::default();
        follow_cfg.anchor = FeedbackAnchor::FollowCursor;
        follow_cfg.pointer_cursor = false;
        let mut follow_engine = HudOverlayEngine::new(follow_cfg);
        follow_engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-h07".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 0.12, y: 0.12 },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            960,
            540,
        );
        follow_engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 20,
                session_id: "s-h07".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "K".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            960,
            540,
        );
        let follow_frame = follow_engine.render_frame(960, 540).expect("follow frame");
        let top_half_px = (0..270u32)
            .flat_map(|y| (0..480u32).map(move |x| (x, y)))
            .filter(|&(x, y)| follow_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        let bottom_center_px = (450..540u32)
            .flat_map(|y| (320..640u32).map(move |x| (x, y)))
            .filter(|&(x, y)| follow_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        assert!(
            top_half_px > 500 && bottom_center_px == 0,
            "FollowCursor must render pill near top-left cursor (top_half={top_half_px}, bottom_center={bottom_center_px})"
        );
    }

    #[test]
    fn r2_h05_edge_glow_stopped_commits_zero_pixels_and_keystroke_fades_smoothly() {
        let visible_alpha_sum = |pm: &Pixmap| -> u64 {
            pm.pixels().iter().map(|p| u64::from(p.alpha())).sum()
        };
        let count_visible = |pm: &Pixmap| pm.pixels().iter().filter(|p| p.alpha() > 0).count();

        // 1. Edge glow enabled -> Working renders rim pixels -> Stopped MUST commit 0 px + Idle.
        let mut glow_cfg = InputFeedbackConfig::default();
        glow_cfg.edge_glow = true;
        glow_cfg.pointer_cursor = false;
        let mut engine = HudOverlayEngine::new(glow_cfg);
        engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-glow".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            320,
            240,
        );
        let working_frame = engine.render_frame(320, 240).expect("working frame");
        assert!(count_visible(&working_frame) > 100);

        engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 20,
                session_id: "s-glow".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Stopped,
                    reason: None,
                },
            },
            320,
            240,
        );
        let stopped_frame = engine.render_frame(320, 240).expect("stopped frame");
        assert_eq!(
            count_visible(&stopped_frame),
            0,
            "Stopped with edge_glow=true must render 0 pixels (no residual border)"
        );
        assert_eq!(engine.next_pacing(), FramePacing::Idle);

        // 2. Keystroke pill smoothly fades alpha over its 350ms fade window on Idle
        //    (2500ms hold vs 2750ms mid-fade must differ strictly, then 0 px at 2900ms).
        let mut fade_cfg = InputFeedbackConfig::default();
        fade_cfg.hold_ms = 2500;
        fade_cfg.fade_ms = 350;
        fade_cfg.pointer_cursor = false;
        let mut fade_engine = HudOverlayEngine::new(fade_cfg);
        fade_engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-fade".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "N".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            480,
            240,
        );
        for _ in 0..50 {
            fade_engine.step(0.05); // t = 2.50 s (end of hold, alpha = 1.0)
        }
        let at_2500 = fade_engine.render_frame(480, 240).expect("at 2500ms");
        let sum_2500 = visible_alpha_sum(&at_2500);
        assert!(sum_2500 > 10_000);

        for _ in 0..5 {
            fade_engine.step(0.05); // t = 2.75 s (mid-fade)
        }
        let at_2750 = fade_engine.render_frame(480, 240).expect("at 2750ms");
        let sum_2750 = visible_alpha_sum(&at_2750);
        assert!(
            sum_2750 > 0 && sum_2750 < sum_2500 / 2,
            "keystroke pill must smoothly reduce alpha during 350ms fade (sum_2500={sum_2500}, sum_2750={sum_2750})"
        );

        for _ in 0..4 {
            fade_engine.step(0.05); // t = 2.95 s (past 2.85s)
        }
        let at_2950 = fade_engine.render_frame(480, 240).expect("at 2950ms");
        assert_eq!(count_visible(&at_2950), 0);
        assert_eq!(fade_engine.next_pacing(), FramePacing::Idle);
    }

    #[test]
    fn r2_h06_h07_hold_ring_survives_idle_multimonitor_anchor_and_follow_cursor() {
        let count_visible = |pm: &Pixmap| pm.pixels().iter().filter(|p| p.alpha() > 0).count();

        // 1. H06: Real Working -> PointerButton Down -> Idle transition keeps active hold_ring visible until Up.
        let mut cfg = InputFeedbackConfig::default();
        cfg.pointer_cursor = false;
        let mut engine = HudOverlayEngine::new(cfg);
        engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 5,
                session_id: "s-hold".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            320,
            240,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 10,
                session_id: "s-hold".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerButton {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    phase: PointerButtonPhase::Down,
                    count: 1,
                },
            },
            320,
            240,
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 20,
                session_id: "s-hold".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Idle,
                    reason: None,
                },
            },
            320,
            240,
        );
        for _ in 0..4 {
            engine.step(0.05);
        }
        let held_idle = engine.render_frame(320, 240).expect("held idle frame");
        assert!(
            count_visible(&held_idle) > 20,
            "active hold_ring must remain visible across real Working->Idle transition until Up"
        );
        engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 30,
                session_id: "s-hold".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerButton {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    phase: PointerButtonPhase::Up,
                    count: 1,
                },
            },
            320,
            240,
        );
        for _ in 0..10 {
            engine.step(0.05);
        }
        let after_up = engine.render_frame(320, 240).expect("after up frame");
        assert_eq!(count_visible(&after_up), 0);

        // 2. H07: Non-rectangular multi-monitor (3440x1440 left + 1080x1920 right -> 4520x1920 canvas):
        //    anchor_rect on primary left monitor keeps BottomCenter pill strictly inside y < 1440 (0 px in void!).
        let mut mm_cfg = InputFeedbackConfig::default();
        mm_cfg.pointer_cursor = false;
        let mut mm_engine = HudOverlayEngine::new(mm_cfg);
        mm_engine.set_anchor_rect(Some((0.0, 0.0, 688.0, 288.0))); // 1/5 scale of 3440x1440 inside 904x384 workspace
        mm_engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-mm".into(),
                monitor_id: Some("left".into()),
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "S".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            904,
            384,
        );
        let mm_frame = mm_engine.render_frame(904, 384).expect("mm frame");
        let in_primary = (0..288u32)
            .flat_map(|y| (0..688u32).map(move |x| (x, y)))
            .filter(|&(x, y)| mm_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        let in_void = (288..384u32)
            .flat_map(|y| (0..688u32).map(move |x| (x, y)))
            .filter(|&(x, y)| mm_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        assert!(
            in_primary > 500 && in_void == 0,
            "default pill must stay inside physical primary monitor (in_primary={in_primary}, in_void={in_void})"
        );

        // 3. H07: FollowCursor stays at its cursor anchor when transitioning Working -> Idle.
        let mut fc_cfg = InputFeedbackConfig::default();
        fc_cfg.anchor = FeedbackAnchor::FollowCursor;
        fc_cfg.pointer_cursor = false;
        let mut fc_engine = HudOverlayEngine::new(fc_cfg);
        fc_engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-fc".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            640,
            480,
        );
        fc_engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 20,
                session_id: "s-fc".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint { x: 0.5, y: 0.15 },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            640,
            480,
        );
        fc_engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 30,
                session_id: "s-fc".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "B".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            640,
            480,
        );
        fc_engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 40,
                session_id: "s-fc".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Idle,
                    reason: None,
                },
            },
            640,
            480,
        );
        let idle_fc = fc_engine.render_frame(640, 480).expect("idle fc frame");
        let top_px = (0..240u32)
            .flat_map(|y| (0..640u32).map(move |x| (x, y)))
            .filter(|&(x, y)| idle_fc.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        let bottom_px = (360..480u32)
            .flat_map(|y| (0..640u32).map(move |x| (x, y)))
            .filter(|&(x, y)| idle_fc.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        assert!(
            top_px > 500 && bottom_px == 0,
            "FollowCursor pill must NOT jump to bottom-center on Idle (top={top_px}, bottom={bottom_px})"
        );

        // 4. H07: Exact real-scale irregular dual-monitor counterexample:
        //    3440x1440 horizontal left + 1080x1920 vertical right -> 4520x1920 canvas,
        //    cursor at bottom edge of left screen (2259, 1430), Ctrl+N -> Idle + 160ms.
        //    FollowCursor MUST flip above cursor inside left monitor (y < 1440), 0 px in void (y >= 1440, x < 3440)!
        let mut edge_cfg = InputFeedbackConfig::default();
        edge_cfg.anchor = FeedbackAnchor::FollowCursor;
        edge_cfg.pointer_cursor = false;
        let mut edge_engine = HudOverlayEngine::new(edge_cfg);
        edge_engine.set_monitor_rects(vec![
            (0.0, 0.0, 3440.0, 1440.0),
            (3440.0, 0.0, 1080.0, 1920.0),
        ]);
        edge_engine.set_anchor_rect(Some((0.0, 0.0, 3440.0, 1440.0)));
        edge_engine.ingest_event(
            &RuntimeEvent {
                seq: 1,
                ts_ms: 10,
                session_id: "s-edge".into(),
                monitor_id: Some("left".into()),
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                },
            },
            4520,
            1920,
        );
        edge_engine.ingest_event(
            &RuntimeEvent {
                seq: 2,
                ts_ms: 20,
                session_id: "s-edge".into(),
                monitor_id: Some("left".into()),
                payload: RuntimeEventPayload::PointerMove {
                    point: NormPoint {
                        x: 2259.0 / 4519.0,
                        y: 1430.0 / 1919.0,
                    },
                    vx: 0.0,
                    vy: 0.0,
                    semantic: CursorSemantic::Arrow,
                },
            },
            4520,
            1920,
        );
        edge_engine.ingest_event(
            &RuntimeEvent {
                seq: 3,
                ts_ms: 30,
                session_id: "s-edge".into(),
                monitor_id: Some("left".into()),
                payload: RuntimeEventPayload::Hotkey {
                    chord: vec!["Ctrl".into(), "N".into()],
                    repeat: 1,
                    anchor_norm: None,
                    hold_ms: None,
                    app_name: None,
                },
            },
            4520,
            1920,
        );
        edge_engine.ingest_event(
            &RuntimeEvent {
                seq: 4,
                ts_ms: 40,
                session_id: "s-edge".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Idle,
                    reason: None,
                },
            },
            4520,
            1920,
        );
        for _ in 0..4 {
            edge_engine.step(0.04); // 160 ms
        }
        let edge_frame = edge_engine.render_frame(4520, 1920).expect("edge frame");
        let in_left = (1280..1440u32)
            .flat_map(|y| (2000..2550u32).map(move |x| (x, y)))
            .filter(|&(x, y)| edge_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        let in_void = (1440..1920u32)
            .flat_map(|y| (0..3440u32).map(move |x| (x, y)))
            .filter(|&(x, y)| edge_frame.pixel(x, y).is_some_and(|p| p.alpha() > 0))
            .count();
        assert!(
            in_left > 500 && in_void == 0,
            "FollowCursor at (2259, 1430) on Idle must flip inside left physical display with 0 px in void (in_left={in_left}, in_void={in_void})"
        );
    }

    fn event(payload: RuntimeEventPayload) -> RuntimeEvent {
        RuntimeEvent {
            seq: 1,
            ts_ms: 1,
            session_id: "s".into(),
            monitor_id: None,
            payload,
        }
    }

    fn quiet() -> InputFeedbackConfig {
        InputFeedbackConfig {
            pointer_cursor: false,
            pointer_trail: false,
            ..Default::default()
        }
    }

    fn opaque_pixels(engine: &mut HudOverlayEngine) -> usize {
        let frame = engine.render_frame(400, 300).unwrap();
        frame.pixels().iter().filter(|p| p.alpha() > 100).count()
    }

    #[test]
    fn annotations_ink_visibly_at_the_configured_speed_and_clear() {
        let marks = [
            serde_json::json!({"kind": "circle", "center": {"x": 0.5, "y": 0.5}, "radius_px": 60.0}),
            serde_json::json!({"kind": "box", "rect": {"x": 0.2, "y": 0.2, "width": 0.4, "height": 0.4}}),
            serde_json::json!({"kind": "arrow", "from": {"x": 0.1, "y": 0.1}, "to": {"x": 0.8, "y": 0.7}}),
            serde_json::json!({"kind": "label", "at": {"x": 0.3, "y": 0.3}, "label": "Save"}),
        ];
        for mark in marks {
            let inked_after = |speed: f32, secs: f32| {
                let mut engine = HudOverlayEngine::new(InputFeedbackConfig {
                    ink_speed_multiplier: speed,
                    ..quiet()
                });
                engine.ingest_event(
                    &event(RuntimeEventPayload::AnnotationDraw { command: mark.clone() }),
                    400,
                    300,
                );
                engine.step(secs);
                let pixels = opaque_pixels(&mut engine);
                (engine, pixels)
            };
            let (mut engine, done) = inked_after(1.0, INK_SECS);
            assert!(done > 100, "{mark} must be readable, got {done} pixels");
            assert_eq!(engine.next_pacing(), FramePacing::Idle, "a finished mark is static");
            assert!(inked_after(0.5, INK_SECS * 0.5).1 < done, "slow ink is still drawing");

            engine.ingest_event(
                &event(RuntimeEventPayload::AnnotationDraw {
                    command: serde_json::json!({"kind": "clear_annotations"}),
                }),
                400,
                300,
            );
            assert_eq!(opaque_pixels(&mut engine), 0);
        }
    }

    #[test]
    fn text_is_as_transparent_as_the_colour_it_is_drawn_in() {
        let mut engine = HudOverlayEngine::new(InputFeedbackConfig::default());
        let mut strongest = |alpha| {
            let mut pixmap = Pixmap::new(120, 40).unwrap();
            let color = Color::from_rgba8(255, 255, 255, alpha);
            engine.draw_text(&mut pixmap, "S", 4.0, 4.0, 20.0, color, true);
            pixmap.pixels().iter().map(|p| p.alpha()).max().unwrap()
        };
        assert!(strongest(255) > 200);
        assert!((1..=64).contains(&strongest(64)));
        assert_eq!(strongest(0), 0);
    }

    #[test]
    fn reduced_motion_shows_everything_in_place_and_only_fades() {
        let engine_with = |reduced_motion: bool, payloads: &[RuntimeEventPayload]| {
            let mut engine = HudOverlayEngine::new(InputFeedbackConfig {
                reduced_motion,
                edge_glow: true,
                ..Default::default()
            });
            for payload in payloads {
                engine.ingest_event(&event(payload.clone()), 400, 300);
            }
            engine
        };
        // The outline of the solid part, which fading does not change, and its opacity.
        let drawn = |engine: &mut HudOverlayEngine| {
            let frame = engine.render_frame(400, 300).unwrap();
            let strongest = frame.pixels().iter().map(|p| p.alpha()).max().unwrap();
            let solid: Vec<_> = (0..300)
                .flat_map(|y| (0..400).map(move |x| (x, y)))
                .filter(|&(x, y)| frame.pixel(x, y).unwrap().alpha() > strongest / 2)
                .collect();
            let xs = solid.iter().map(|at| at.0);
            let ys = solid.iter().map(|at| at.1);
            ((xs.clone().min(), xs.max(), ys.clone().min(), ys.max()), strongest)
        };

        let pointer_at = |x| RuntimeEventPayload::PointerMove {
            point: NormPoint { x, y: 0.5 },
            vx: 0.0,
            vy: 0.0,
            semantic: CursorSemantic::Arrow,
        };
        let mut pointer = engine_with(true, &[pointer_at(0.1), pointer_at(0.9)]);
        let arrived = drawn(&mut pointer);
        assert!(arrived.0.0.unwrap() > 300, "{arrived:?}");
        pointer.step(0.05);
        assert_eq!(drawn(&mut pointer), arrived);
        assert_eq!(pointer.next_pacing(), FramePacing::Idle, "no trail is left to fade");

        let click = RuntimeEventPayload::PointerButton {
            point: NormPoint { x: 0.5, y: 0.5 },
            button: MouseButton::Left,
            phase: PointerButtonPhase::Click,
            count: 1,
        };
        let hotkey = RuntimeEventPayload::Hotkey {
            chord: vec!["Ctrl".into(), "S".into()],
            repeat: 1,
            anchor_norm: None,
            hold_ms: Some(1_000),
            app_name: None,
        };
        for payload in [&click, &hotkey] {
            let outlines = |reduced| {
                let mut engine = engine_with(reduced, std::slice::from_ref(payload));
                engine.cursor.placed = false;
                let before = drawn(&mut engine).0;
                engine.step(0.06);
                (before, drawn(&mut engine).0)
            };
            let (before, after) = outlines(true);
            assert_eq!(before, after, "{payload:?}");
            let (before, after) = outlines(false);
            assert_ne!(before, after, "{payload:?} normally moves or grows");
        }

        let mut bubble = engine_with(true, &[hotkey]);
        let held = drawn(&mut bubble);
        bubble.step(1.2);
        let fading = drawn(&mut bubble);
        // Blended edge rows may round differently; floating away is several pixels.
        let top = |drawn: &((Option<u32>, Option<u32>, Option<u32>, Option<u32>), u8)| drawn.0.2.unwrap();
        assert!(top(&fading).abs_diff(top(&held)) <= 1, "{fading:?} after {held:?}");
        assert!(fading.1 < held.1, "{fading:?} after {held:?}");

        let mut mark = engine_with(
            true,
            &[RuntimeEventPayload::AnnotationDraw {
                command: serde_json::json!({
                    "kind": "arrow", "from": {"x": 0.1, "y": 0.1}, "to": {"x": 0.8, "y": 0.7}
                }),
            }],
        );
        let inked = drawn(&mut mark);
        assert_eq!(mark.next_pacing(), FramePacing::Idle);
        mark.step(1.0);
        assert_eq!(drawn(&mut mark), inked);

        let mut glow = engine_with(
            true,
            &[RuntimeEventPayload::SessionState {
                state: OverlaySessionState::Working,
                reason: None,
            }],
        );
        assert!(glow.render_frame(400, 300).unwrap().pixel(0, 0).unwrap().alpha() > 0);
        assert_eq!(glow.next_pacing(), FramePacing::Idle, "a steady glow needs no frames");
    }

    #[test]
    fn feedback_is_sized_by_the_display_it_appears_on() {
        let pill_height = |scales: Vec<f32>| {
            let mut engine = HudOverlayEngine::new(quiet());
            engine.set_monitor_rects(vec![(0.0, 0.0, 400.0, 300.0), (400.0, 0.0, 400.0, 300.0)]);
            engine.set_monitor_scales(scales);
            engine.set_anchor_rect(Some((400.0, 0.0, 400.0, 300.0)));
            engine.ingest_event(
                &event(RuntimeEventPayload::SessionState {
                    state: OverlaySessionState::Working,
                    reason: None,
                }),
                800,
                300,
            );
            let frame = engine.render_frame(800, 300).unwrap();
            (0..300)
                .filter(|y| (400..800).any(|x| frame.pixel(x, *y).unwrap().alpha() > 180))
                .count()
        };
        let normal = pill_height(vec![1.0, 1.0]);
        assert_eq!(pill_height(vec![2.0, 1.0]), normal, "another display's DPI is irrelevant");
        assert!(pill_height(vec![1.0, 2.0]) >= normal * 2 - 4);
    }

    #[test]
    fn ui_pack_colors_reach_keycaps() {
        let green = |engine: &mut HudOverlayEngine| {
            engine
                .render_frame(400, 300)
                .unwrap()
                .pixels()
                .iter()
                .filter(|p| p.green() > 200 && p.red() < 40 && p.blue() < 40)
                .count()
        };
        let mut engine = HudOverlayEngine::new(quiet());
        engine.ingest_event(
            &event(RuntimeEventPayload::Hotkey {
                chord: vec!["Ctrl".into(), "S".into()],
                repeat: 1,
                anchor_norm: None,
                hold_ms: None,
                app_name: None,
            }),
            400,
            300,
        );
        assert_eq!(green(&mut engine), 0);
        engine.set_ui_pack(
            serde_json::from_value(serde_json::json!({
                "schemaVersion": 1, "id": "p", "name": "p", "version": "1",
                "keycapBgHex": "#00ff00"
            }))
            .ok(),
        );
        assert!(green(&mut engine) > 50);
    }

    #[test]
    fn wait_indicator_ends_when_the_wait_does() {
        let mut engine = HudOverlayEngine::new(quiet());
        let wait = |elapsed_ms| {
            event(RuntimeEventPayload::Wait {
                duration_ms: 5_000,
                elapsed_ms,
                reason: None,
            })
        };
        engine.ingest_event(&wait(0), 400, 300);
        assert!(engine.has_active_animations());
        engine.ingest_event(&wait(5_000), 400, 300);
        assert!(!engine.has_active_animations());
    }
}
