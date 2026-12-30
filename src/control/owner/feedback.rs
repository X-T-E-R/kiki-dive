//! A passive observer installed only for the duration of an approved action.
use std::{
    sync::{Mutex, atomic::Ordering},
    task::{Poll, ready},
};

use crate::{
    desktop::{Capabilities, Primitive},
    models::{Input, Motor, MotorEvent, MotorGoal},
    overlay::HudTarget,
};

use super::*;

#[derive(Clone)]
pub(super) struct Feedback {
    session_id: String,
    generation_id: u64,
    motion_trail: bool,
    seq: Arc<AtomicU64>,
    token: CancellationToken,
    overlay: Arc<dyn Overlay>,
    last_pointer: Arc<Mutex<Option<(NormPoint, Option<String>)>>>,
    shown_keys: Arc<Mutex<Vec<String>>>,
    #[cfg(feature = "byok")]
    event_hub: Option<crate::delivery::RuntimeEventHub>,
}

impl Owner {
    pub(super) fn feedback(&self) -> Feedback {
        Feedback {
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            motion_trail: self.config.motion_trail,
            seq: self.hud_seq.clone(),
            token: self.token.clone(),
            overlay: self.overlay.clone(),
            last_pointer: self.last_feedback_pointer.clone(),
            shown_keys: self.shown_keys.clone(),
            #[cfg(feature = "byok")]
            event_hub: self.runtime.event_hub.clone(),
        }
    }
}

impl Feedback {
    fn remember_pointer(&self, point: NormPoint, monitor_id: Option<String>) {
        *self
            .last_pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((point, monitor_id));
    }

    fn last_pointer(&self) -> Option<(NormPoint, Option<String>)> {
        self.last_pointer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn key_shown(&self, key: &str) -> bool {
        self.shown_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|shown| shown.eq_ignore_ascii_case(key))
    }

    /// Input was released behind the action wrapper's back.
    pub(super) fn all_released(&self) {
        let keys = std::mem::take(&mut *self.shown_keys.lock().unwrap_or_else(|e| e.into_inner()));
        for key in keys {
            self.runtime_event(None, kiki_dive_contract::RuntimeEventPayload::KeyUp { key });
        }
    }

    pub(super) fn waiting(&self, wait: Duration, reason: Option<&str>) {
        self.runtime_event(
            None,
            kiki_dive_contract::RuntimeEventPayload::Wait {
                duration_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                elapsed_ms: 0,
                reason: reason.map(str::to_owned),
            },
        );
    }

    /// A finished wait reports itself as fully elapsed.
    pub(super) fn wait_over(&self) {
        self.runtime_event(
            None,
            kiki_dive_contract::RuntimeEventPayload::Wait {
                duration_ms: 0,
                elapsed_ms: 0,
                reason: None,
            },
        );
    }

    /// Outlines what the assistant just looked at.
    pub(super) fn observed(&self, frame: &Observation, roi: Option<Rect>) {
        let area = roi.unwrap_or(frame.bounds);
        let Some(workspace) = monitors_workspace(&frame.monitors, Some(frame.bounds)) else {
            return;
        };
        let kind = if roi.is_some() {
            divekit_contract::ObserveKind::Zoom
        } else {
            divekit_contract::ObserveKind::Frame
        };
        self.runtime_event(
            monitor_at(&frame.monitors, (area.x, area.y)),
            kiki_dive_contract::RuntimeEventPayload::Observe {
                kind,
                roi_norm: Some(rect_in_workspace(area, workspace)),
            },
        );
    }

    /// Mirrors canvas shapes to the feedback HUD and to event subscribers.
    pub(super) fn annotated(
        &self,
        shapes: &[OverlayShape],
        bounds: Rect,
        monitors: &[crate::desktop::MonitorInfo],
    ) {
        use serde_json::json;
        let draw = |monitor, command| {
            self.runtime_event(
                monitor,
                kiki_dive_contract::RuntimeEventPayload::AnnotationDraw { command },
            );
        };
        if shapes.is_empty() {
            draw(None, json!({ "kind": "clear_annotations" }));
        }
        let Some(workspace) = monitors_workspace(monitors, Some(bounds)) else {
            return;
        };
        let at = |point: &NormPoint| {
            let pixel = point.to_pixel(bounds).ok()?;
            Some(map_physical_to_workspace(pixel, monitors, Some(bounds)))
        };
        for shape in shapes {
            let drawn = match shape {
                OverlayShape::Circle { center, radius_px } => at(center).map(|(center, monitor)| {
                    let mark = json!({
                        "kind": "circle", "center": center, "radius_px": radius_px
                    });
                    (monitor, mark)
                }),
                OverlayShape::Box { bounds } => Some((
                    monitor_at(monitors, (bounds.x, bounds.y)),
                    json!({ "kind": "box", "rect": rect_in_workspace(*bounds, workspace) }),
                )),
                OverlayShape::Arrow { from, to } => at(from).zip(at(to)).map(|((from, _), (to, monitor))| {
                    (monitor, json!({ "kind": "arrow", "from": from, "to": to }))
                }),
                OverlayShape::Label { at: point, text } => at(point).map(|(point, monitor)| {
                    (monitor, json!({ "kind": "label", "at": point, "label": text }))
                }),
            };
            if let Some((monitor, command)) = drawn {
                draw(monitor, command);
            }
        }
    }

    pub(super) fn send(&self, kind: HudCueKind) {
        // When unified `HudOverlayEngine` is mounted, skip duplicate legacy
        // pointer/target/drag/click/shortcut cues so only one feedback clock runs (H03).
        if self.overlay.uses_unified_feedback()
            && matches!(
                kind,
                HudCueKind::Pointer { .. }
                    | HudCueKind::Target(_)
                    | HudCueKind::Drag { .. }
                    | HudCueKind::Click { .. }
                    | HudCueKind::Shortcut(_)
            )
        {
            return;
        }
        // The owner may still be draining a cancelled job before presenting
        // the next generation. Do not add feedback to the retiring HUD.
        if !self.token.is_cancelled() {
            self.overlay.feedback(HudCue {
                generation_id: self.generation_id,
                seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
                at: Instant::now(),
                kind,
            });
        }
    }

    pub(super) fn runtime_event(
        &self,
        monitor_id: Option<String>,
        payload: kiki_dive_contract::RuntimeEventPayload,
    ) {
        if self.token.is_cancelled() {
            return;
        }
        match &payload {
            kiki_dive_contract::RuntimeEventPayload::KeyDown { key, .. } if !self.key_shown(key) => self
                .shown_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(key.clone()),
            kiki_dive_contract::RuntimeEventPayload::KeyUp { key } => self
                .shown_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|shown| !shown.eq_ignore_ascii_case(key)),
            _ => {}
        }
        // H10: publish to the resident `RuntimeEventHub` directly from the control
        // event source so headless or failed-HWND fallback daemons still broadcast
        // authentic runtime events to IPC subscribers.
        #[cfg(feature = "byok")]
        let canonical = if let Some(hub) = &self.event_hub {
            hub.publish(self.session_id.clone(), monitor_id, payload)
        } else {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            let ts_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            kiki_dive_contract::RuntimeEvent {
                seq,
                ts_ms,
                session_id: self.session_id.clone(),
                monitor_id,
                payload,
            }
        };
        #[cfg(not(feature = "byok"))]
        let canonical = {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            let ts_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            kiki_dive_contract::RuntimeEvent {
                seq,
                ts_ms,
                session_id: self.session_id.clone(),
                monitor_id,
                payload,
            }
        };
        self.overlay.runtime_event(canonical);
    }
}

/// Union bounding box across all active monitors (virtual desktop workspace)
/// matching `NativeOverlay`'s canvas origin/dimensions (H07).
pub(super) fn monitors_workspace(monitors: &[crate::desktop::MonitorInfo], fallback: Option<Rect>) -> Option<Rect> {
    if monitors.is_empty() {
        return fallback;
    }
    let mut left = i64::MAX;
    let mut top = i64::MAX;
    let mut right = i64::MIN;
    let mut bottom = i64::MIN;
    for m in monitors {
        left = left.min(i64::from(m.bounds.x));
        top = top.min(i64::from(m.bounds.y));
        right = right.max(i64::from(m.bounds.x) + i64::from(m.bounds.width));
        bottom = bottom.max(i64::from(m.bounds.y) + i64::from(m.bounds.height));
    }
    if right <= left || bottom <= top {
        return fallback;
    }
    Some(Rect {
        x: left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width: (right - left).clamp(1, i64::from(u32::MAX)) as u32,
        height: (bottom - top).clamp(1, i64::from(u32::MAX)) as u32,
    })
}

/// Map a physical screen pixel `(px, py)` onto the virtual desktop workspace
/// closed-endpoint `[0.0, 1.0]` coordinate space while preserving real
/// `monitor_id` identity across negative-origin and mixed-DPI topologies (H07).
pub(super) fn map_physical_to_workspace(
    pixel: (i32, i32),
    monitors: &[crate::desktop::MonitorInfo],
    fallback_bounds: Option<Rect>,
) -> (NormPoint, Option<String>) {
    let monitor_id = monitors
        .iter()
        .find(|m| m.bounds.contains(pixel.0, pixel.1))
        .map(|m| m.id.clone());
    let Some(ws) = monitors_workspace(monitors, fallback_bounds) else {
        return (NormPoint { x: 0.0, y: 0.0 }, monitor_id);
    };
    let nx = if ws.width <= 1 {
        0.0
    } else {
        (f64::from(pixel.0 - ws.x) / f64::from(ws.width - 1)).clamp(0.0, 1.0)
    };
    let ny = if ws.height <= 1 {
        0.0
    } else {
        (f64::from(pixel.1 - ws.y) / f64::from(ws.height - 1)).clamp(0.0, 1.0)
    };
    (NormPoint { x: nx, y: ny }, monitor_id)
}

fn monitor_at(monitors: &[crate::desktop::MonitorInfo], at: (i32, i32)) -> Option<String> {
    monitors
        .iter()
        .find(|monitor| monitor.bounds.contains(at.0, at.1))
        .map(|monitor| monitor.id.clone())
}

pub(super) fn rect_in_workspace(area: Rect, workspace: Rect) -> divekit_contract::NormRect {
    let share = |offset: i64, extent: u32| {
        (offset as f64 / f64::from(extent.max(1))).clamp(0.0, 1.0)
    };
    let x = share(i64::from(area.x) - i64::from(workspace.x), workspace.width);
    let y = share(i64::from(area.y) - i64::from(workspace.y), workspace.height);
    divekit_contract::NormRect {
        x,
        y,
        width: share(i64::from(area.width), workspace.width).min(1.0 - x),
        height: share(i64::from(area.height), workspace.height).min(1.0 - y),
    }
}

fn is_plain_password_char_key(key: &str) -> bool {
    let trimmed = key.trim();
    trimmed.chars().count() == 1
        && trimmed
            .chars()
            .next()
            .is_some_and(|c| !c.is_control())
}

fn is_password_sensitive_single_key(key: &str) -> bool {
    is_plain_password_char_key(key)
        || key.eq_ignore_ascii_case("space")
        || key.eq_ignore_ascii_case("backspace")
}

fn is_password_sensitive_chord(chord: &[String]) -> bool {
    if chord.is_empty() {
        return false;
    }
    let has_command_mod = chord.iter().any(|k| {
        let lower = k.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "ctrl"
                | "control"
                | "lctrl"
                | "rctrl"
                | "ctrlleft"
                | "ctrlright"
                | "alt"
                | "lalt"
                | "ralt"
                | "altleft"
                | "altright"
                | "option"
                | "cmd"
                | "command"
                | "meta"
                | "super"
                | "win"
                | "lwin"
                | "rwin"
        )
    });
    !has_command_mod && chord.iter().any(|k| is_password_sensitive_single_key(k))
}

pub(super) struct ActionFeedback {
    desktop: Arc<dyn DesktopBackend>,
    motor: Arc<dyn Motor>,
    cues: Feedback,
    state: Arc<Mutex<ActionState>>,
}

type Point = (i32, i32);

#[derive(Clone, Copy, Default)]
struct Pointer {
    at: Option<Point>,
    norm: Option<NormPoint>,
    pressed: Option<(MouseButton, Point)>,
}

#[derive(Default)]
struct ActionState {
    frames: VecDeque<(u64, Rect, Vec<crate::desktop::MonitorInfo>)>,
    latest_monitors: Vec<crate::desktop::MonitorInfo>,
    latest_bounds: Option<Rect>,
    target: Option<HudTarget>,
    streaming: bool,
    acted: bool,
    pointer: Pointer,
    click_button: Option<MouseButton>,
    drag: bool,
}

impl ActionState {
    fn remember(&mut self, observation: &Observation) -> Option<(NormPoint, Option<String>)> {
        self.latest_bounds = Some(observation.bounds);
        if !observation.monitors.is_empty() {
            self.latest_monitors = observation.monitors.clone();
        }
        self.frames.push_back((
            observation.observation_id,
            observation.bounds,
            observation.monitors.clone(),
        ));
        observation.pointer.as_ref().and_then(|p| {
            let px = p.point.to_pixel(observation.bounds).ok()?;
            Some(map_physical_to_workspace(
                px,
                &self.latest_monitors,
                Some(observation.bounds),
            ))
        })
    }

    fn frame_geometry(&mut self, id: u64) -> (Option<Rect>, Vec<crate::desktop::MonitorInfo>) {
        // A continuous Motor can consume newer frames before emitting the
        // samples for this one. Retire only frames preceding the applied row.
        if let Some(index) = self.frames.iter().position(|(frame, _, _)| *frame == id) {
            self.frames.drain(..index);
            let (_, bounds, ref monitors) = self.frames[0];
            let mons = if monitors.is_empty() {
                self.latest_monitors.clone()
            } else {
                monitors.clone()
            };
            (Some(bounds), mons)
        } else {
            (self.latest_bounds, self.latest_monitors.clone())
        }
    }

    fn target_at(&self, point: Point) -> HudTarget {
        self.target
            .filter(|t| t.point == point)
            .unwrap_or(HudTarget {
                point,
                bounds: None,
            })
    }
}

fn grounded(event: &MotorEvent, source: (u64, Rect)) -> Option<HudTarget> {
    let MotorEvent::Target {
        observation_id,
        point,
        bounds,
    } = event
    else {
        return None;
    };
    let (id, screen) = source;
    if *observation_id != id {
        return None;
    }
    let point = point.to_pixel(screen).ok()?;
    let bounds = bounds.filter(|r| {
        r.contains(point.0, point.1)
            && screen.contains(r.x, r.y)
            && r.width <= screen.width - screen.x.abs_diff(r.x)
            && r.height <= screen.height - screen.y.abs_diff(r.y)
    });
    Some(HudTarget { point, bounds })
}

impl ActionFeedback {
    pub(super) fn attach(work: &mut Work, cues: Feedback) {
        let mut state = ActionState::default();
        if let Some(last) = &work.last
            && let Some((norm, mon)) = state.remember(last)
            && cues.last_pointer().is_none()
        {
            cues.remember_pointer(norm, mon);
        }
        let observer = Arc::new(Self {
            desktop: work.desktop.clone(),
            motor: work.motor.clone(),
            cues,
            state: Arc::new(Mutex::new(state)),
        });
        work.desktop = observer.clone();
        work.motor = observer;
    }

    fn begin(
        &self,
        id: u64,
        primitive: &Primitive,
    ) -> (
        Pointer,
        Option<Rect>,
        Vec<crate::desktop::MonitorInfo>,
        Option<HudCueKind>,
        Option<(Option<String>, kiki_dive_contract::RuntimeEventPayload)>,
    ) {
        let mut state = self.state.lock().unwrap();
        let (bounds, monitors) = state.frame_geometry(id);
        let pixel = |point: NormPoint| point.to_pixel(bounds?).ok();
        let to_ws = |px: (i32, i32)| map_physical_to_workspace(px, &monitors, bounds);
        let mut pointer = state.pointer;
        let phase = match primitive {
            Primitive::Move { .. } if state.drag && pointer.pressed.is_some() => HudPhase::Dragging,
            Primitive::Move { .. } => HudPhase::Moving,
            Primitive::Press { .. } | Primitive::Release { .. } if state.drag => HudPhase::Dragging,
            Primitive::Click { .. } | Primitive::Press { .. } | Primitive::Release { .. } => {
                HudPhase::Clicking
            }
            Primitive::Drag { .. } => HudPhase::Dragging,
            Primitive::Scroll { .. } => HudPhase::Scrolling,
            Primitive::Key { .. }
            | Primitive::KeyDown { .. }
            | Primitive::KeyUp { .. }
            | Primitive::Text(_) => HudPhase::Typing,
        };
        self.cues.send(HudCueKind::Phase(phase));
        let mut impact = None;
        let mut runtime_impact: Option<(Option<String>, kiki_dive_contract::RuntimeEventPayload)> = None;
        match primitive {
            Primitive::Click { point, .. } => {
                pointer.at = pixel(*point);
                if let Some(at) = pointer.at {
                    let (ws_norm, _) = to_ws(at);
                    pointer.norm = Some(ws_norm);
                    self.cues.send(HudCueKind::Target(state.target_at(at)));
                    impact = Some(HudCueKind::Click { at });
                }
                // Per-press click ripples are emitted directly by `DriverFeedbackEvent::ClickPress`
                // as each physical press succeeds (H06), so cancelled multi-clicks only show the
                // executed prefix and counts > 5 are never clamped.
            }
            Primitive::Drag { from, to, .. } => {
                pointer.at = pixel(*to);
                if let Some(to_px) = pointer.at {
                    pointer.norm = Some(to_ws(to_px).0);
                }
                if let (Some(from_px), Some(to_px)) = (pixel(*from), pixel(*to)) {
                    self.cues.send(HudCueKind::Drag {
                        from: from_px,
                        to: to_px,
                    });
                    impact = Some(HudCueKind::Target(state.target_at(to_px)));
                }
                // Drag Start/Move/End runtime events are emitted from `DriverFeedbackEvent`
                // as the real drag actually starts, moves, and releases (H06).
            }
            Primitive::Move { point } => {
                pointer.at = pixel(*point);
                if let Some(at) = pointer.at {
                    let (ws_norm, mon_id) = to_ws(at);
                    pointer.norm = Some(ws_norm);
                    let semantic = if state.drag && pointer.pressed.is_some() {
                        divekit_contract::CursorSemantic::Grabbing
                    } else {
                        divekit_contract::CursorSemantic::Arrow
                    };
                    // Emit final Move feedback upon verified receipt (below) while live
                    // glide samples stream via `with_motion_feedback`.
                    runtime_impact = Some((
                        mon_id,
                        kiki_dive_contract::RuntimeEventPayload::PointerMove {
                            point: ws_norm,
                            vx: 0.0,
                            vy: 0.0,
                            semantic,
                        },
                    ));
                }
                if state.drag
                    && let (Some((_, from)), Some(to)) = (pointer.pressed, pointer.at)
                    && from != to
                    && pointer.at != state.pointer.at
                {
                    self.cues.send(HudCueKind::Drag { from, to });
                }
            }
            Primitive::Press { button } => {
                if let Some(at) = pointer.at
                    && (state.drag || state.click_button == Some(*button))
                {
                    pointer.pressed = Some((*button, at));
                    self.cues.send(HudCueKind::Target(state.target_at(at)));
                }
                // Button Down runtime event is emitted by `DriverFeedbackEvent::Button` (H06).
            }
            Primitive::Release { button } => {
                if let Some((held, _)) = pointer.pressed
                    && held == *button
                    && let Some(at) = pointer.at
                {
                    pointer.pressed = None;
                    impact = Some(if state.drag {
                        HudCueKind::Target(state.target_at(at))
                    } else {
                        HudCueKind::Click { at }
                    });
                }
                // Button Up runtime event is emitted by `DriverFeedbackEvent::Button` even across
                // separate E1 requests where `pointer.norm` is None (H06).
            }
            Primitive::Key { chord } => {
                impact = shortcut(chord).map(HudCueKind::Shortcut);
                if !chord.is_empty() {
                    let (app_name, is_password_known) = self.desktop.foreground_input_context();
                    // H01: fail-safe mask single-char/plain typing when focused widget is a
                    // password field (`Some(true)`) OR focus security is unverified (`None`).
                    let suppress_secret =
                        is_password_known != Some(false) && is_password_sensitive_chord(chord);
                    if !suppress_secret {
                        let mon_id = pointer.at.and_then(|px| to_ws(px).1);
                        runtime_impact = Some((
                            mon_id,
                            kiki_dive_contract::RuntimeEventPayload::Hotkey {
                                chord: chord.clone(),
                                repeat: 1,
                                anchor_norm: pointer.norm,
                                hold_ms: None,
                                app_name,
                            },
                        ));
                    }
                }
            }
            Primitive::KeyDown { key } => {
                let (app_name, is_password_known) = self.desktop.foreground_input_context();
                let suppress_secret =
                    is_password_known != Some(false) && is_password_sensitive_single_key(key);
                if !suppress_secret {
                    let mon_id = pointer.at.and_then(|px| to_ws(px).1);
                    runtime_impact = Some((
                        mon_id,
                        kiki_dive_contract::RuntimeEventPayload::KeyDown {
                            key: key.clone(),
                            repeat: 1,
                            app_name,
                        },
                    ));
                }
            }
            Primitive::KeyUp { key } => {
                let (_app_name, is_password_known) = self.desktop.foreground_input_context();
                // The focus may have moved since the press. A key already on screen
                // reveals nothing new and must leave it again.
                let suppress_secret = !self.cues.key_shown(key)
                    && is_password_known != Some(false)
                    && is_password_sensitive_single_key(key);
                if !suppress_secret {
                    let mon_id = pointer.at.and_then(|px| to_ws(px).1);
                    runtime_impact = Some((
                        mon_id,
                        kiki_dive_contract::RuntimeEventPayload::KeyUp { key: key.clone() },
                    ));
                }
            }
            Primitive::Text(text) => {
                // H01: fail-safe mask text previews when focused widget is a password field
                // OR when focus security could not be verified (`None` -> treat as password).
                let (app_name, is_password_known) = self.desktop.foreground_input_context();
                let is_password = is_password_known.unwrap_or(true);
                let mon_id = pointer.at.and_then(|px| to_ws(px).1);
                runtime_impact = Some((
                    mon_id,
                    kiki_dive_contract::sanitize_text_event(
                        text,
                        is_password,
                        true,
                        pointer.norm,
                        app_name,
                    ),
                ));
            }
            Primitive::Scroll { target, delta } => {
                pointer.at = pixel(*target);
                if let Some(at) = pointer.at {
                    let (ws_norm, mon_id) = to_ws(at);
                    pointer.norm = Some(ws_norm);
                    runtime_impact = Some((
                        mon_id,
                        kiki_dive_contract::RuntimeEventPayload::Scroll {
                            point: ws_norm,
                            delta_x: 0,
                            delta_y: *delta,
                        },
                    ));
                }
            }
        }
        (pointer, bounds, monitors, impact, runtime_impact)
    }
}

impl Motor for ActionFeedback {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent> {
        self.cues.send(HudCueKind::Phase(HudPhase::Locating));
        let source = {
            let mut state = self.state.lock().unwrap();
            state.streaming = true;
            if let MotorGoal::Click { button, .. } = goal {
                state.click_button = Some(button);
            }
            state.drag = matches!(goal, MotorGoal::Drag { .. });
            state.frames.back().map(|(id, bounds, _)| (*id, *bounds))
        };
        let state = self.state.clone();
        let cues = self.cues.clone();
        let mut events = self.motor.run(ctx, goal, observations);
        struct StreamingGuard(Arc<Mutex<ActionState>>);
        impl Drop for StreamingGuard {
            fn drop(&mut self) {
                self.0.lock().unwrap().streaming = false;
            }
        }
        let guard = StreamingGuard(state.clone());
        futures::stream::poll_fn(move |cx| {
            let _keep_alive = &guard;
            let event = ready!(events.poll_next_unpin(cx));
            match &event {
                None | Some(Ok(MotorEvent::Finished { .. })) => {
                    state.lock().unwrap().streaming = false
                }
                Some(Ok(event)) => {
                    if let Some(target) = source.and_then(|source| grounded(event, source)) {
                        state.lock().unwrap().target = Some(target);
                        cues.send(HudCueKind::Target(target));
                    }
                }
                Some(Err(_)) => {}
            }
            Poll::Ready(event)
        })
        .boxed()
    }
}

impl DesktopBackend for ActionFeedback {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            {
                let state = self.state.lock().unwrap();
                if state.acted && !state.streaming {
                    self.cues.send(HudCueKind::Phase(HudPhase::Checking));
                }
            }
            let observation = self.desktop.observe(request).await?;
            if let Some((norm, mon)) = self.state.lock().unwrap().remember(&observation) {
                self.cues.remember_pointer(norm, mon);
            }
            Ok(observation)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(id, primitive, Default::default(), token)
    }

    fn apply_paced(
        &self,
        id: u64,
        primitive: Primitive,
        pacing: crate::control::ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let (pointer, bounds, monitors, impact, runtime_impact) = self.begin(id, &primitive);
            let sampled =
                matches!(primitive, Primitive::Move { .. }) && self.state.lock().unwrap().streaming;
            let glide = !sampled
                && matches!(
                    primitive,
                    Primitive::Move { .. }
                        | Primitive::Click { .. }
                        | Primitive::Drag { .. }
                        | Primitive::Scroll { .. }
                );
            let action = self.desktop.apply_paced(id, primitive, pacing, token);
            let driver_cues = self.cues.clone();
            let driver_monitors = monitors.clone();
            let drag_origin = Arc::new(Mutex::new(None::<NormPoint>));
            let action_with_driver_events = <dyn DesktopBackend>::with_driver_feedback(
                move |ev| match ev {
                    crate::desktop::DriverFeedbackEvent::ClickPress { pixel, button } => {
                        let (norm, mon) = map_physical_to_workspace(pixel, &driver_monitors, bounds);
                        driver_cues.remember_pointer(norm, mon.clone());
                        driver_cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerButton {
                                point: norm,
                                button,
                                phase: divekit_contract::PointerButtonPhase::Click,
                                count: 1,
                            },
                        );
                    }
                    crate::desktop::DriverFeedbackEvent::Button {
                        pixel,
                        button,
                        pressed,
                    } => {
                        let (norm, mon) = match pixel {
                            Some(px) => {
                                let mapped =
                                    map_physical_to_workspace(px, &driver_monitors, bounds);
                                driver_cues.remember_pointer(mapped.0, mapped.1.clone());
                                mapped
                            }
                            None => driver_cues
                                .last_pointer()
                                .unwrap_or((NormPoint { x: 0.0, y: 0.0 }, None)),
                        };
                        driver_cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerButton {
                                point: norm,
                                button,
                                phase: if pressed {
                                    divekit_contract::PointerButtonPhase::Down
                                } else {
                                    divekit_contract::PointerButtonPhase::Up
                                },
                                count: 1,
                            },
                        );
                    }
                    crate::desktop::DriverFeedbackEvent::DragStart { pixel, button } => {
                        let (norm, mon) = map_physical_to_workspace(pixel, &driver_monitors, bounds);
                        driver_cues.remember_pointer(norm, mon.clone());
                        *drag_origin.lock().unwrap_or_else(|e| e.into_inner()) = Some(norm);
                        driver_cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerDrag {
                                from: norm,
                                to: norm,
                                button,
                                phase: divekit_contract::DragPhase::Start,
                            },
                        );
                    }
                    crate::desktop::DriverFeedbackEvent::DragMove { pixel, button } => {
                        let (norm, mon) = map_physical_to_workspace(pixel, &driver_monitors, bounds);
                        driver_cues.remember_pointer(norm, mon.clone());
                        let from = drag_origin
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .unwrap_or(norm);
                        driver_cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerDrag {
                                from,
                                to: norm,
                                button,
                                phase: divekit_contract::DragPhase::Move,
                            },
                        );
                    }
                    crate::desktop::DriverFeedbackEvent::DragEnd { pixel, button } => {
                        let (norm, mon) = map_physical_to_workspace(pixel, &driver_monitors, bounds);
                        driver_cues.remember_pointer(norm, mon.clone());
                        let from = drag_origin
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .unwrap_or(norm);
                        driver_cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerDrag {
                                from,
                                to: norm,
                                button,
                                phase: divekit_contract::DragPhase::End,
                            },
                        );
                    }
                },
                action,
            );
            let receipt = if sampled {
                <dyn DesktopBackend>::with_motion_feedback(
                    |_| crate::models::motor::telemetry::record_first_motion(),
                    action_with_driver_events,
                )
                .await?
            } else if !glide {
                action_with_driver_events.await?
            } else {
                let cues = self.cues.clone();
                let emit_legacy_trail = cues.motion_trail;
                let motion_monitors = monitors.clone();
                <dyn DesktopBackend>::with_motion_feedback(
                    move |at| {
                        crate::models::motor::telemetry::record_first_motion();
                        if emit_legacy_trail {
                            cues.send(HudCueKind::Pointer { at });
                        }
                        let (norm, mon) = map_physical_to_workspace(at, &motion_monitors, bounds);
                        cues.remember_pointer(norm, mon.clone());
                        cues.runtime_event(
                            mon,
                            kiki_dive_contract::RuntimeEventPayload::PointerMove {
                                point: norm,
                                vx: 0.0,
                                vy: 0.0,
                                semantic: divekit_contract::CursorSemantic::Arrow,
                            },
                        );
                    },
                    action_with_driver_events,
                )
                .await?
            };
            if receipt.observation_id == id {
                let mut state = self.state.lock().unwrap();
                state.acted = true;
                if pointer.at.is_some() || pointer.norm.is_some() {
                    state.pointer = pointer;
                }
                if let Some(at) = pointer.at {
                    let (norm, mon) =
                        map_physical_to_workspace(at, &state.latest_monitors, state.latest_bounds);
                    self.cues.remember_pointer(norm, mon);
                } else if let Some(norm) = pointer.norm {
                    let prev_mon = self.cues.last_pointer().and_then(|(_, m)| m);
                    self.cues.remember_pointer(norm, prev_mon);
                }
                drop(state);
                if sampled
                    && self.cues.motion_trail
                    && let Some(at) = pointer.at
                {
                    self.cues.send(HudCueKind::Pointer { at });
                }
                if let Some(cue) = impact {
                    self.cues.send(cue);
                }
                if let Some((mon, payload)) = runtime_impact {
                    self.cues.runtime_event(mon, payload);
                }
            }
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.desktop.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let before = self.desktop.held_inputs();
        let cues = self.cues.clone();
        let state = self.state.clone();
        Box::pin(async move {
            let res = self.desktop.release_all_inputs().await;
            // H06: emit release events ONLY for buttons/keys that were actually released
            // (diff `before - after`), even when cleanup partially fails, using the real
            // last known cursor position rather than a fabricated `(0, 0)`.
            let after = self.desktop.held_inputs();
            let (last_norm, last_mon) = {
                let st = state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(px) = st.pointer.at {
                    map_physical_to_workspace(px, &st.latest_monitors, st.latest_bounds)
                } else if let Some(carried) = cues.last_pointer() {
                    carried
                } else {
                    (st.pointer.norm.unwrap_or(NormPoint { x: 0.0, y: 0.0 }), None)
                }
            };
            let (_app, is_password_known) = self.desktop.foreground_input_context();
            for button in before.buttons {
                if !after.buttons.contains(&button) {
                    cues.runtime_event(
                        last_mon.clone(),
                        kiki_dive_contract::RuntimeEventPayload::PointerButton {
                            point: last_norm,
                            button,
                            phase: divekit_contract::PointerButtonPhase::Up,
                            count: 1,
                        },
                    );
                }
            }
            for key in before.keys {
                if !after.keys.iter().any(|k| k.eq_ignore_ascii_case(&key)) {
                    let suppress_secret = !cues.key_shown(&key)
                        && is_password_known != Some(false)
                        && is_password_sensitive_single_key(&key);
                    if !suppress_secret {
                        cues.runtime_event(
                            last_mon.clone(),
                            kiki_dive_contract::RuntimeEventPayload::KeyUp { key },
                        );
                    }
                }
            }
            res
        })
    }

    fn foreground_input_context(&self) -> (Option<String>, Option<bool>) {
        self.desktop.foreground_input_context()
    }

    fn capabilities(&self) -> Capabilities {
        self.desktop.capabilities()
    }

    fn detects_password_focus(&self) -> bool {
        self.desktop.detects_password_focus()
    }

    // Preserve underlying desktop queries used by the wrapped batch executor.
    fn foreground_window_id_hint(&self) -> Option<String> {
        self.desktop.foreground_window_id_hint()
    }

    fn supports_background_input(&self) -> bool {
        self.desktop.supports_background_input()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.desktop.held_inputs()
    }

    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.desktop.source_frame_pool()
    }

    fn paste_chord(&self) -> Vec<String> {
        self.desktop.paste_chord()
    }

    fn capture_backend(&self) -> Option<&'static str> {
        self.desktop.capture_backend()
    }

    fn list_windows(
        &self,
    ) -> BoxFuture<'_, Result<Option<Vec<crate::desktop::FocusCandidate>>, DesktopError>> {
        self.desktop.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        self.desktop.focus_window_by_id(id)
    }
}

// Never echo a run of printable keys, even if it was submitted as a chord.
fn shortcut(chord: &[String]) -> Option<String> {
    let (key, modifiers) = chord.split_last()?;
    let mut accelerator = false;
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "alt" | "option" | "meta" | "super" | "win" | "cmd"
            | "command" => accelerator = true,
            "shift" | "fn" => {}
            _ => return None,
        }
    }
    let name = key.to_ascii_lowercase();
    let named = matches!(
        name.as_str(),
        "enter"
            | "return"
            | "tab"
            | "esc"
            | "escape"
            | "space"
            | "backspace"
            | "delete"
            | "del"
            | "insert"
            | "home"
            | "end"
            | "pageup"
            | "page_up"
            | "pagedown"
            | "page_down"
            | "left"
            | "right"
            | "up"
            | "down"
            | "arrowleft"
            | "arrowright"
            | "arrowup"
            | "arrowdown"
    ) || matches!(
        name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()),
        Some(1..=24)
    );
    (named || (accelerator && name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric()))
        .then(|| chord.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{CaptureRequest, FakeDesktop, MonitorInfo, WindowInfo};
    use crate::overlay::{Overlay, OverlayError, OverlayEvent, Scene};
    use futures::stream;

    #[derive(Default)]
    struct RecordingOverlay {
        slot: crate::overlay::PresentationSlot,
        events: Mutex<Vec<kiki_dive_contract::RuntimeEvent>>,
    }

    impl RecordingOverlay {
        fn take_events(&self) -> Vec<kiki_dive_contract::RuntimeEvent> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    impl Overlay for RecordingOverlay {
        fn presentation_slot(&self) -> &crate::overlay::PresentationSlot {
            &self.slot
        }

        fn runtime_event(&self, event: kiki_dive_contract::RuntimeEvent) {
            self.events.lock().unwrap().push(event);
        }

        fn present(&self, _scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }

        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            Box::pin(stream::pending())
        }

        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }

        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct DummyMotor;
    impl crate::models::Motor for DummyMotor {
        fn run(
            &self,
            _ctx: Ctx,
            _goal: MotorGoal,
            _observations: Input<Observation>,
        ) -> Output<MotorEvent> {
            Box::pin(stream::empty())
        }
    }

    fn make_feedback_desktop(
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<RecordingOverlay>,
        session_id: &str,
    ) -> Arc<dyn DesktopBackend> {
        let cues = Feedback {
            session_id: session_id.to_owned(),
            generation_id: 7,
            motion_trail: true,
            seq: Arc::new(AtomicU64::new(0)),
            token: CancellationToken::new(),
            overlay,
            last_pointer: Arc::default(),
            shown_keys: Arc::default(),
            #[cfg(feature = "byok")]
            event_hub: None,
        };
        let state = Arc::new(Mutex::new(ActionState::default()));
        Arc::new(ActionFeedback {
            desktop,
            motor: Arc::new(DummyMotor),
            state,
            cues,
        })
    }

    #[tokio::test]
    async fn key_shown_before_a_password_field_took_focus_is_still_released() {
        use kiki_dive_contract::RuntimeEventPayload::{KeyDown, KeyUp};
        let fake = Arc::new(FakeDesktop::default());
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(fake.clone(), overlay.clone(), "keys");
        let id = wrapped
            .observe(CaptureRequest::default())
            .await
            .unwrap()
            .observation_id;
        let send = |primitive| wrapped.apply(id, primitive, CancellationToken::new());

        send(Primitive::KeyDown { key: "w".into() }).await.unwrap();
        fake.set_foreground_password(Some(true));
        send(Primitive::KeyUp { key: "w".into() }).await.unwrap();
        // Typed entirely inside the password field: neither half may leak.
        send(Primitive::KeyDown { key: "s".into() }).await.unwrap();
        send(Primitive::KeyUp { key: "s".into() }).await.unwrap();

        let keys: Vec<_> = overlay
            .take_events()
            .into_iter()
            .filter_map(|event| match event.payload {
                KeyDown { key, .. } => Some(format!("+{key}")),
                KeyUp { key } => Some(format!("-{key}")),
                _ => None,
            })
            .collect();
        assert_eq!(keys, ["+w", "-w"]);
    }

    #[test]
    fn annotations_and_views_are_placed_on_the_whole_workspace() {
        use kiki_dive_contract::RuntimeEventPayload::{AnnotationDraw, Observe};
        let overlay = Arc::new(RecordingOverlay::default());
        let cues = Feedback {
            session_id: "s".into(),
            generation_id: 1,
            motion_trail: false,
            seq: Arc::default(),
            token: CancellationToken::new(),
            overlay: overlay.clone(),
            last_pointer: Arc::default(),
            shown_keys: Arc::default(),
            #[cfg(feature = "byok")]
            event_hub: None,
        };
        let monitor = |id: &str, x| crate::desktop::MonitorInfo {
            id: id.into(),
            bounds: Rect { x, y: 0, width: 100, height: 100 },
            scale_factor: 1.0,
            primary: x == 0,
            work_area: None,
        };
        let monitors = [monitor("left", -100), monitor("right", 0)];
        let right = monitors[1].bounds;
        cues.annotated(
            &[
                OverlayShape::Box {
                    bounds: Rect { x: 50, y: 0, width: 50, height: 100 },
                },
                OverlayShape::Label {
                    at: NormPoint { x: 0.0, y: 0.0 },
                    text: "Save".into(),
                },
            ],
            right,
            &monitors,
        );
        cues.annotated(&[], right, &[]);
        cues.observed(
            &Observation {
                observation_id: 1,
                captured_at: Instant::now(),
                bounds: right,
                frame: Arc::new(image::RgbaImage::new(1, 1)),
                monitors: monitors.to_vec(),
                active_window: None,
                pointer: None,
            },
            None,
        );
        let events = overlay.take_events();
        let AnnotationDraw { command } = &events[0].payload else {
            panic!("{events:?}");
        };
        assert_eq!(command["kind"], "box");
        assert_eq!(command["rect"]["x"], 0.75);
        assert_eq!(command["rect"]["width"], 0.25);
        let AnnotationDraw { command } = &events[1].payload else {
            panic!("{events:?}");
        };
        assert_eq!(command["label"], "Save");
        assert!((command["at"]["x"].as_f64().unwrap() - 0.5).abs() < 0.01);
        assert_eq!(events[1].monitor_id.as_deref(), Some("right"));
        let AnnotationDraw { command } = &events[2].payload else {
            panic!("{events:?}");
        };
        assert_eq!(command["kind"], "clear_annotations");
        let Observe { roi_norm: Some(roi), .. } = &events[3].payload else {
            panic!("{events:?}");
        };
        assert_eq!((roi.x, roi.width), (0.5, 0.5));
    }

    #[tokio::test]
    async fn h01_password_and_unknown_context_mask_text_while_normal_app_shows_preview() {
        let fake = Arc::new(FakeDesktop::default());
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(fake.clone(), overlay.clone(), "sess-h01");
        let obs = wrapped.observe(CaptureRequest::default()).await.unwrap();

        // 1. Confirmed password field -> masked text, no plaintext preview, plain char key suppressed.
        fake.set_active_window(Some(WindowInfo {
            id: "w-1p".into(),
            title: "Vault".into(),
            app: Some("1Password".into()),
            editable: Some(true),
            bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }),
        }));
        fake.set_foreground_password(Some(true));
        wrapped
            .apply(
                obs.observation_id,
                Primitive::Text("TopSecret123!".into()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        wrapped
            .apply(
                obs.observation_id,
                Primitive::Key {
                    chord: vec!["s".into()],
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        wrapped
            .apply(
                obs.observation_id,
                Primitive::Key {
                    chord: vec!["Ctrl".into(), "a".into()],
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let events = overlay.take_events();
        assert_eq!(events[0].session_id, "sess-h01");
        match &events[0].payload {
            kiki_dive_contract::RuntimeEventPayload::Text {
                char_count,
                masked,
                preview,
                app_name,
                ..
            } => {
                assert_eq!(*char_count, 13);
                assert!(*masked, "password field must be masked");
                assert_eq!(*preview, None, "password field must never expose plaintext");
                assert_eq!(app_name.as_deref(), Some("1Password"));
            }
            other => panic!("expected Text, got {other:?}"),
        }
        assert!(
            events.iter().all(|e| !matches!(
                &e.payload,
                kiki_dive_contract::RuntimeEventPayload::Hotkey { chord, .. } if chord == &vec!["s".to_owned()]
            )),
            "plain single-char key must not be emitted in password field: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                &e.payload,
                kiki_dive_contract::RuntimeEventPayload::Hotkey { chord, .. } if chord == &vec!["Ctrl".to_owned(), "a".to_owned()]
            )),
            "Ctrl+a command shortcut still emits: {events:?}"
        );

        // Verify HudOverlayEngine also silences muted app "1Password" completely.
        #[cfg(feature = "byok")]
        {
            let mut engine = cua_hud_overlay::HudOverlayEngine::new(
                divekit_contract::InputFeedbackConfig::default(),
            );
            engine.ingest_event(
                &kiki_dive_contract::RuntimeEvent {
                    seq: 1,
                    ts_ms: 100,
                    session_id: "sess-h01".into(),
                    monitor_id: None,
                    payload: kiki_dive_contract::RuntimeEventPayload::Hotkey {
                        chord: vec!["Ctrl".into(), "N".into()],
                        repeat: 1,
                        anchor_norm: None,
                        hold_ms: None,
                        app_name: Some("1Password".into()),
                    },
                },
                960,
                540,
            );
            let mut pixmap = tiny_skia::Pixmap::new(960, 540).unwrap();
            engine.render_into(&mut pixmap);
            let non_zero = pixmap.data().chunks_exact(4).filter(|p| p[3] > 0).count();
            assert_eq!(non_zero, 0, "muted app 1Password must produce zero HUD pixels");
        }

        // 2. Unverifiable focus security (`None`) -> fail-safe mask.
        fake.set_active_window(None);
        fake.set_foreground_password(None);
        wrapped
            .apply(
                obs.observation_id,
                Primitive::Text("UnknownCtxSecret".into()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let events = overlay.take_events();
        assert!(matches!(
            &events[0].payload,
            kiki_dive_contract::RuntimeEventPayload::Text {
                char_count: 16,
                masked: true,
                preview: None,
                ..
            }
        ));

        // 3. Verified non-password normal app -> plaintext preview preserved with app_name.
        fake.set_active_window(Some(WindowInfo {
            id: "w-np".into(),
            title: "Untitled - Notepad".into(),
            app: Some("notepad".into()),
            editable: Some(true),
            bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }),
        }));
        fake.set_foreground_password(Some(false));
        wrapped
            .apply(
                obs.observation_id,
                Primitive::Text("Hello world".into()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let events = overlay.take_events();
        match &events[0].payload {
            kiki_dive_contract::RuntimeEventPayload::Text {
                char_count,
                masked,
                preview,
                app_name,
                ..
            } => {
                assert_eq!(*char_count, 11);
                assert!(!*masked);
                assert_eq!(preview.as_deref(), Some("Hello world"));
                assert_eq!(app_name.as_deref(), Some("notepad"));
            }
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn h06_real_per_press_clicks_drag_phases_and_unpositioned_release() {
        let fake = Arc::new(FakeDesktop::default());
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(fake.clone(), overlay.clone(), "sess-h06");
        let obs = wrapped.observe(CaptureRequest::default()).await.unwrap();

        // 1. 7-click emits 7 Click events (no 1..=5 clamp).
        wrapped
            .apply_paced(
                obs.observation_id,
                Primitive::Click {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    count: 7,
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let events = overlay.take_events();
        let clicks = events
            .iter()
            .filter(|e| {
                matches!(
                    e.payload,
                    kiki_dive_contract::RuntimeEventPayload::PointerButton {
                        phase: divekit_contract::PointerButtonPhase::Click,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(clicks, 7, "7-click must emit 7 individual Click ripples: {events:?}");

        // 2. Drag emits real Start -> Move -> End sequence.
        wrapped
            .apply_paced(
                obs.observation_id,
                Primitive::Drag {
                    from: NormPoint { x: 0.2, y: 0.2 },
                    to: NormPoint { x: 0.8, y: 0.6 },
                    button: MouseButton::Left,
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let drag_phases: Vec<_> = overlay
            .take_events()
            .into_iter()
            .filter_map(|e| match e.payload {
                kiki_dive_contract::RuntimeEventPayload::PointerDrag { phase, .. } => Some(phase),
                _ => None,
            })
            .collect();
        assert_eq!(
            drag_phases.first().copied(),
            Some(divekit_contract::DragPhase::Start)
        );
        assert!(drag_phases.contains(&divekit_contract::DragPhase::Move));
        assert_eq!(
            drag_phases.last().copied(),
            Some(divekit_contract::DragPhase::End)
        );

        // 3. Cross-request unpositioned Release on a fresh wrapper (`pointer.norm == None`)
        //    still emits PointerButtonPhase::Up via driver feedback.
        let fresh_overlay = Arc::new(RecordingOverlay::default());
        let fresh = make_feedback_desktop(fake.clone(), fresh_overlay.clone(), "sess-h06b");
        let obs2 = fresh.observe(CaptureRequest::default()).await.unwrap();
        fresh
            .apply(
                obs2.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        fresh
            .apply(
                obs2.observation_id,
                Primitive::Release {
                    button: MouseButton::Left,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let btn_phases: Vec<_> = fresh_overlay
            .take_events()
            .into_iter()
            .filter_map(|e| match e.payload {
                kiki_dive_contract::RuntimeEventPayload::PointerButton { phase, .. } => Some(phase),
                _ => None,
            })
            .collect();
        assert_eq!(
            btn_phases,
            vec![
                divekit_contract::PointerButtonPhase::Down,
                divekit_contract::PointerButtonPhase::Up
            ]
        );

        // 4. release_all_inputs emits release events for held button and key.
        fresh
            .apply(
                obs2.observation_id,
                Primitive::Press {
                    button: MouseButton::Right,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        fresh
            .apply(
                obs2.observation_id,
                Primitive::KeyDown { key: "Ctrl".into() },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let _ = fresh_overlay.take_events();
        fresh.release_all_inputs().await.unwrap();
        let cleanup_events = fresh_overlay.take_events();
        assert!(cleanup_events.iter().any(|e| matches!(
            e.payload,
            kiki_dive_contract::RuntimeEventPayload::PointerButton {
                button: MouseButton::Right,
                phase: divekit_contract::PointerButtonPhase::Up,
                ..
            }
        )));
        assert!(cleanup_events.iter().any(|e| matches!(
            &e.payload,
            kiki_dive_contract::RuntimeEventPayload::KeyUp { key } if key.eq_ignore_ascii_case("ctrl")
        )));
    }

    #[tokio::test]
    async fn h07_negative_origin_dual_monitor_maps_right_screen_without_1920px_offset() {
        let monitors = vec![
            MonitorInfo {
                id: "mon-left".into(),
                bounds: Rect {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                primary: false,
                work_area: None,
            },
            MonitorInfo {
                id: "mon-right".into(),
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
        ];
        let fake = Arc::new(FakeDesktop::with_monitors(monitors).unwrap());
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(fake, overlay.clone(), "sess-h07");

        // Observe ONLY the right monitor (`bounds = (0, 0, 1920, 1080)`),
        // then click its left edge (`x = 0.0, y = 0.5` -> physical `(0, 540)`).
        let obs = wrapped
            .observe(CaptureRequest {
                monitor_id: Some("mon-right".into()),
                ..CaptureRequest::default()
            })
            .await
            .unwrap();
        wrapped
            .apply_paced(
                obs.observation_id,
                Primitive::Click {
                    point: NormPoint { x: 0.0, y: 0.5 },
                    button: MouseButton::Left,
                    count: 1,
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let click_ev = overlay
            .take_events()
            .into_iter()
            .find(|e| {
                matches!(
                    e.payload,
                    kiki_dive_contract::RuntimeEventPayload::PointerButton {
                        phase: divekit_contract::PointerButtonPhase::Click,
                        ..
                    }
                )
            })
            .expect("must emit Click event");
        assert_eq!(click_ev.monitor_id.as_deref(), Some("mon-right"));
        if let kiki_dive_contract::RuntimeEventPayload::PointerButton { point, .. } = click_ev.payload {
            // Workspace spans [-1920, 1920) -> width = 3840.
            // Closed-endpoint map back to canvas local pixel x: point.x * (3840 - 1) must be 1920 (±0.5px)!
            let canvas_x = point.x * 3839.0;
            assert!(
                (canvas_x - 1920.0).abs() <= 0.5,
                "right-monitor x=0 must map to canvas x=1920 (not 0 / -1920px offset), got {canvas_x}"
            );
        } else {
            unreachable!();
        }
    }

    #[test]
    fn h09_control_config_uses_ui_feedback_pointer_trail_as_single_source() {
        let mut app = crate::config::AppConfig::default();
        app.ui.motion_trail = true;
        app.ui.feedback.pointer_trail = false;
        assert!(
            !crate::control::ControlConfig::from(&app).motion_trail,
            "ui.feedback.pointer_trail=false must win over legacy ui.motion_trail=true"
        );

        app.ui.motion_trail = false;
        app.ui.feedback.pointer_trail = true;
        assert!(
            crate::control::ControlConfig::from(&app).motion_trail,
            "ui.feedback.pointer_trail=true must win over legacy ui.motion_trail=false"
        );
    }

    #[tokio::test]
    async fn r2_h01_password_and_unknown_ctx_suppress_keyup_keydown_and_exe_mute_matches() {
        let fake = Arc::new(FakeDesktop::default());
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(fake.clone(), overlay.clone(), "sess-r2-h01");
        let obs = wrapped.observe(CaptureRequest::default()).await.unwrap();

        // Both confirmed password (`Some(true)`) AND unknown context (`None`) MUST suppress
        // Key("t"), KeyDown("u"), AND KeyUp("u")!
        for ctx_pw in [Some(true), None] {
            fake.set_foreground_password(ctx_pw);
            wrapped
                .apply(
                    obs.observation_id,
                    Primitive::Key {
                        chord: vec!["t".into()],
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            wrapped
                .apply(
                    obs.observation_id,
                    Primitive::KeyDown { key: "u".into() },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            wrapped
                .apply(
                    obs.observation_id,
                    Primitive::KeyUp { key: "u".into() },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let evs = overlay.take_events();
            assert!(
                evs.is_empty(),
                "password/unknown ctx ({ctx_pw:?}) must emit ZERO plain-char Hotkey/KeyDown/KeyUp events, got {evs:?}"
            );
        }

        // Windows basename with `.exe` suffix AND CJK mute entries ("微信") must match cleanly
        // without UTF-8 slicing panic (0 px), while `notepad.exe` renders symmetrically (> 500 px).
        #[cfg(feature = "byok")]
        {
            let mut cfg = divekit_contract::InputFeedbackConfig::default();
            cfg.muted_apps.push("微信".into());
            assert!(cfg.is_app_muted(Some("1Password.exe")));
            assert!(cfg.is_app_muted(Some("1password.EXE")));
            assert!(cfg.is_app_muted(Some("微信")));
            assert!(cfg.is_app_muted(Some("微信.exe")));
            assert!(!cfg.is_app_muted(Some("notepad.exe")));

            for muted_app in ["1Password.exe", "微信.exe"] {
                let mut engine = cua_hud_overlay::HudOverlayEngine::new(cfg.clone());
                engine.ingest_event(
                    &kiki_dive_contract::RuntimeEvent {
                        seq: 1,
                        ts_ms: 100,
                        session_id: "s-exe".into(),
                        monitor_id: None,
                        payload: kiki_dive_contract::RuntimeEventPayload::Hotkey {
                            chord: vec!["Ctrl".into(), "N".into()],
                            repeat: 1,
                            anchor_norm: None,
                            hold_ms: None,
                            app_name: Some(muted_app.into()),
                        },
                    },
                    480,
                    240,
                );
                let mut pm = tiny_skia::Pixmap::new(480, 240).unwrap();
                engine.render_into(&mut pm);
                assert_eq!(
                    pm.pixels().iter().filter(|p| p.alpha() > 0).count(),
                    0,
                    "{muted_app} must be muted and draw 0 pixels"
                );
            }

            // Symmetric positive check at the exact same observer for an unmuted app (`notepad.exe`).
            let mut pos_engine = cua_hud_overlay::HudOverlayEngine::new(cfg);
            pos_engine.ingest_event(
                &kiki_dive_contract::RuntimeEvent {
                    seq: 1,
                    ts_ms: 100,
                    session_id: "s-exe-pos".into(),
                    monitor_id: None,
                    payload: kiki_dive_contract::RuntimeEventPayload::Hotkey {
                        chord: vec!["Ctrl".into(), "N".into()],
                        repeat: 1,
                        anchor_norm: None,
                        hold_ms: None,
                        app_name: Some("notepad.exe".into()),
                    },
                },
                480,
                240,
            );
            let mut pos_pm = tiny_skia::Pixmap::new(480, 240).unwrap();
            pos_engine.render_into(&mut pos_pm);
            assert!(
                pos_pm.pixels().iter().filter(|p| p.alpha() > 0).count() > 500,
                "unmuted notepad.exe must render Ctrl+N capsule (> 500 px)"
            );
        }
    }

    #[tokio::test]
    async fn r2_h06_partial_release_all_emits_only_released_diff_with_real_point() {
        struct PartialReleaseDesktop {
            inner: FakeDesktop,
            held: Mutex<divekit_contract::HeldInputs>,
        }
        impl DesktopBackend for PartialReleaseDesktop {
            fn observe(
                &self,
                req: CaptureRequest,
            ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
                self.inner.observe(req)
            }
            fn apply(
                &self,
                id: u64,
                p: Primitive,
                tok: CancellationToken,
            ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
                self.inner.apply(id, p, tok)
            }
            fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
                self.inner.events()
            }
            fn held_inputs(&self) -> divekit_contract::HeldInputs {
                self.held.lock().unwrap().clone()
            }
            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
                // Simulate releasing Left succeeding while Right fails and stays held.
                self.held.lock().unwrap().buttons = vec![MouseButton::Right];
                Box::pin(async { Err(DesktopError::Backend("right stuck".into())) })
            }
            fn capabilities(&self) -> crate::desktop::Capabilities {
                self.inner.capabilities()
            }
        }

        let desktop = Arc::new(PartialReleaseDesktop {
            inner: FakeDesktop::default(),
            held: Mutex::new(divekit_contract::HeldInputs {
                buttons: vec![MouseButton::Left, MouseButton::Right],
                keys: vec!["Ctrl".into()],
            }),
        });
        let overlay = Arc::new(RecordingOverlay::default());
        let wrapped = make_feedback_desktop(desktop, overlay.clone(), "sess-partial");
        let obs = wrapped.observe(CaptureRequest::default()).await.unwrap();
        // Move cursor to (0.6, 0.4) so last known real position is non-zero.
        wrapped
            .apply_paced(
                obs.observation_id,
                Primitive::Move {
                    point: NormPoint { x: 0.6, y: 0.4 },
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let _ = overlay.take_events();

        assert!(wrapped.release_all_inputs().await.is_err());
        let evs = overlay.take_events();
        let ups: Vec<_> = evs
            .iter()
            .filter_map(|e| match e.payload {
                kiki_dive_contract::RuntimeEventPayload::PointerButton {
                    point,
                    button,
                    phase: divekit_contract::PointerButtonPhase::Up,
                    ..
                } => Some((button, point)),
                _ => None,
            })
            .collect();
        assert_eq!(ups.len(), 1, "only actually released Left button must emit Up: {evs:?}");
        assert_eq!(ups[0].0, MouseButton::Left);
        assert!(
            (ups[0].1.x - 0.6).abs() < 0.01 && (ups[0].1.y - 0.4).abs() < 0.01,
            "release Up must use real cursor position, not fake (0,0): {:?}",
            ups[0].1
        );
    }

    #[cfg(feature = "byok")]
    #[tokio::test]
    async fn r2_h06_cross_request_release_all_emits_real_pointer_and_monitor_via_control_handle() {
        let hub = crate::delivery::RuntimeEventHub::default();
        let mut rx = hub.subscribe();
        let desktop = Arc::new(FakeDesktop::default());
        let overlay: Arc<dyn Overlay> = Arc::new(crate::overlay::NoopOverlay::new());
        let models =
            crate::models::routing::build_models(&crate::models::RoutingConfig::default()).unwrap();
        let runtime = crate::control::ControlRuntime {
            event_hub: Some(hub),
            ..crate::control::ControlRuntime::default()
        };
        let control = crate::control::ControlHandle::start_with_runtime(
            crate::control::ControlConfig::default(),
            desktop.clone(),
            overlay,
            None,
            models,
            runtime,
        )
        .await
        .expect("start control");

        let obs = control
            .observe(CaptureRequest::default())
            .await
            .expect("observe");
        let lease = control
            .acquire_lease(
                divekit_contract::ClientIdentity::new("r2-h06-test", divekit_contract::GrantOwner::Cli, None),
                divekit_contract::InputDomain::local_desktop(),
                Some(Duration::from_secs(30)),
            )
            .await
            .expect("acquire lease")
            .expect("lease granted");

        // Request 1: MouseDown at (0.6, 0.4) on primary display.
        let s1 = control.status().await.unwrap();
        let res1 = control
            .submit_core_with_lease(
                lease.clone(),
                divekit_contract::Envelope {
                    session_id: s1.session_id.clone(),
                    generation_id: s1.generation_id,
                    scene_revision: s1.scene_revision,
                    observation_id: Some(obs.observation_id),
                    seq: s1.next_seq,
                    command_id: "r2-h06-down".into(),
                },
                divekit_contract::CoreAction::Batch {
                    steps: vec![divekit_contract::CoreAction::MouseDown {
                        target: Some(divekit_contract::Target::Point(NormPoint { x: 0.6, y: 0.4 })),
                        button: MouseButton::Left,
                    }],
                },
            )
            .await
            .expect("submit down");
        assert!(matches!(res1, crate::control::ResultMsg::Batch(_)));
        assert!(desktop.held_inputs().buttons.contains(&MouseButton::Left));

        // Request 2 (separate request, fresh ActionState): ReleaseAll MUST emit Up at real (0.6, 0.4)@primary!
        let s2 = control.status().await.unwrap();
        let res2 = control
            .submit_core_with_lease(
                lease,
                divekit_contract::Envelope {
                    session_id: s2.session_id.clone(),
                    generation_id: s2.generation_id,
                    scene_revision: s2.scene_revision,
                    observation_id: Some(obs.observation_id),
                    seq: s2.next_seq,
                    command_id: "r2-h06-release".into(),
                },
                divekit_contract::CoreAction::Batch {
                    steps: vec![divekit_contract::CoreAction::ReleaseAll],
                },
            )
            .await
            .expect("submit release_all");
        assert!(matches!(res2, crate::control::ResultMsg::Batch(_)));
        assert!(desktop.held_inputs().buttons.is_empty());

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let down = events.iter().find(|e| {
            matches!(
                e.payload,
                kiki_dive_contract::RuntimeEventPayload::PointerButton {
                    phase: divekit_contract::PointerButtonPhase::Down,
                    button: MouseButton::Left,
                    ..
                }
            )
        });
        let up = events.iter().find(|e| {
            matches!(
                e.payload,
                kiki_dive_contract::RuntimeEventPayload::PointerButton {
                    phase: divekit_contract::PointerButtonPhase::Up,
                    button: MouseButton::Left,
                    ..
                }
            )
        });
        let down = down.expect("expected Down event on hub");
        let up = up.expect("expected Up event on hub after cross-request ReleaseAll");
        let (down_pt, up_pt) = match (&down.payload, &up.payload) {
            (
                kiki_dive_contract::RuntimeEventPayload::PointerButton { point: dp, .. },
                kiki_dive_contract::RuntimeEventPayload::PointerButton { point: up_p, .. },
            ) => (*dp, *up_p),
            _ => unreachable!(),
        };
        assert!((down_pt.x - 0.6).abs() < 0.02 && (down_pt.y - 0.4).abs() < 0.02);
        assert!(
            (up_pt.x - 0.6).abs() < 0.02 && (up_pt.y - 0.4).abs() < 0.02,
            "cross-request ReleaseAll must carry real last pointer (0.6, 0.4), got {up_pt:?}"
        );
        assert_eq!(
            up.monitor_id, down.monitor_id,
            "cross-request ReleaseAll must carry real monitor_id ({:?}), got {:?}",
            down.monitor_id, up.monitor_id
        );
        assert!(up.monitor_id.is_some());
    }

    #[tokio::test]
    async fn r2_h09_legacy_update_settings_motion_trail_syncs_pointer_trail_on_disk() {
        // Verify ALL 3 real DaemonServer::request(UpdateSettings) scenarios:
        // (1) standard true/true -> false,
        // (2) split legacy motion_trail=true / pointer_trail=false -> UpdateSettings(true),
        // (3) legal inline table `[ui]\nfeedback = { pointer_trail = true }` -> UpdateSettings(false).
        let cases = [
            (
                "standard-off",
                "version = 1\n[routing]\n[ui]\nmotion_trail = true\n[ui.feedback]\npointer_trail = true\n",
                false,
            ),
            (
                "split-legacy-on",
                "version = 1\n[routing]\n[ui]\nmotion_trail = true\n[ui.feedback]\npointer_trail = false\n",
                true,
            ),
            (
                "inline-table-off",
                "version = 1\n[routing]\n[ui]\nmotion_trail = true\nfeedback = { pointer_trail = true }\n",
                false,
            ),
        ];

        for (label, initial_toml, target_trail) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("deskdive.toml");
            std::fs::write(&path, initial_toml).unwrap();
            let app = crate::config::AppConfig::from_toml_str(initial_toml).unwrap();
            let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::default());
            let overlay: Arc<dyn Overlay> = Arc::new(crate::overlay::NoopOverlay::new());
            let models =
                crate::models::routing::build_models(&crate::models::RoutingConfig::default())
                    .unwrap();
            let control = crate::control::ControlHandle::start_with_runtime(
                crate::control::ControlConfig::from(&app),
                desktop.clone(),
                overlay.clone(),
                None,
                models,
                crate::control::ControlRuntime::default(),
            )
            .await
            .unwrap();
            let ledger =
                Arc::new(crate::telemetry::JsonlLedger::new(dir.path().join("telemetry")).unwrap());
            let server = crate::daemon::DaemonServer::new_with_options(
                control,
                overlay,
                path.clone(),
                &app,
                ledger,
                None,
                None,
                None,
                Some(desktop),
            )
            .unwrap();

            let resp = server
                .request(crate::daemon::IpcRequest::UpdateSettings(
                    crate::daemon::RuntimeSettingsPatch {
                        motion_trail: Some(target_trail),
                        ..Default::default()
                    },
                ))
                .await;
            match resp {
                crate::daemon::IpcResponse::Settings(settings) => {
                    assert_eq!(settings.motion_trail, target_trail, "{label}: motion_trail");
                    assert!(
                        settings.revision >= 1,
                        "{label}: expected revision >= 1 (must not short-circuit stale split config)"
                    );
                }
                other => panic!("{label}: unexpected response {other:?}"),
            }

            let reloaded = crate::config::AppConfig::from_toml_str(
                &std::fs::read_to_string(&path).unwrap(),
            )
            .unwrap();
            assert_eq!(reloaded.ui.motion_trail, target_trail, "{label}: disk motion_trail");
            assert_eq!(
                reloaded.ui.feedback.pointer_trail, target_trail,
                "{label}: disk ui.feedback.pointer_trail"
            );
            assert_eq!(
                crate::control::ControlConfig::from(&reloaded).motion_trail,
                target_trail,
                "{label}: restarted ControlConfig.motion_trail"
            );
        }
    }

    #[cfg(feature = "byok")]
    #[tokio::test]
    async fn r2_h10_headless_noop_overlay_still_publishes_runtime_events_to_hub() {
        let hub = crate::delivery::RuntimeEventHub::default();
        let mut rx = hub.subscribe();
        let fake = Arc::new(FakeDesktop::default());
        let noop_overlay: Arc<dyn Overlay> = Arc::new(crate::overlay::NoopOverlay::new());
        let cues = Feedback {
            session_id: "sess-headless-h10".into(),
            generation_id: 9,
            motion_trail: true,
            seq: Arc::new(AtomicU64::new(0)),
            token: CancellationToken::new(),
            overlay: noop_overlay,
            last_pointer: Arc::default(),
            shown_keys: Arc::default(),
            event_hub: Some(hub),
        };
        let wrapped: Arc<dyn DesktopBackend> = Arc::new(ActionFeedback {
            desktop: fake,
            motor: Arc::new(DummyMotor),
            state: Arc::new(Mutex::new(ActionState::default())),
            cues,
        });
        let obs = wrapped.observe(CaptureRequest::default()).await.unwrap();
        wrapped
            .apply_paced(
                obs.observation_id,
                Primitive::Click {
                    point: NormPoint { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                    count: 1,
                },
                crate::control::ActionPacing::Fast,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let mut saw_click = false;
        while let Ok(ev) = rx.try_recv() {
            assert_eq!(ev.session_id, "sess-headless-h10");
            if matches!(
                ev.payload,
                kiki_dive_contract::RuntimeEventPayload::PointerButton {
                    phase: divekit_contract::PointerButtonPhase::Click,
                    ..
                }
            ) {
                saw_click = true;
            }
        }
        assert!(
            saw_click,
            "NoopOverlay/headless mode must still publish Click events directly to RuntimeEventHub"
        );
    }
}
