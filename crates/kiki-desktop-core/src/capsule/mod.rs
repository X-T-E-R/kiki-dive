//! The floating assistant: where it is, how large it is and whether it shows.
//!
//! All geometry is in physical pixels, so it stays exact across monitors with
//! different scale factors. The window itself belongs to the UI, behind
//! [`WindowHost`](crate::host::WindowHost).

pub mod layout;

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use kiki_dive_runtime::config::CapsulePosition;

use self::layout::{
    CapsuleLayoutMetrics, CapsuleState, EXPANDED_VISIBLE_MIN_H, HorizontalAnchor, MonitorWorkArea,
    PhysicalRect, capsule_physical_rect, capsule_physical_rect_from_origin, clamp_physical_rect,
    select_monitor_for_physical_rect,
};
use crate::host::{CapsulePlacement, DesktopApp, DesktopEvent};

/// How long the window must rest before a dragged position is saved.
const DRAG_PERSIST_DEBOUNCE: Duration = Duration::from_millis(180);
/// How long a move to exactly where the backend put the window counts as its
/// echo. Any other position is the user's drag.
const PLACEMENT_ECHO: Duration = Duration::from_millis(1_500);

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleStateEvent {
    pub visible: bool,
    pub mode: CapsuleState,
    pub anchor: HorizontalAnchor,
    /// Where the user dragged it; `None` while docked to `anchor`.
    #[serde(default)]
    pub position: Option<CapsulePosition>,
    /// Grows with every placement, so a height measured for an older one is dropped.
    #[serde(default)]
    pub layout_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<CapsuleLayoutMetrics>,
    /// Whether the assistant sees the capsule on its screenshots; `None` when
    /// it is hidden or the window system cannot say.
    #[serde(default)]
    pub in_screenshots: Option<bool>,
}

/// Remaining pointer targets and stroke segments for an in-flight `desktop_act`
/// batch so mid-run `resize_expanded` height growth immediately dodges clear
/// instead of expanding over the active pen path.
#[derive(Clone, Debug)]
struct ActiveDodgePaths {
    screen_bounds: divekit_contract::Rect,
    points: Vec<(i32, i32)>,
    segments: Vec<((i32, i32), (i32, i32))>,
}

/// What placements remember from one to the next.
#[derive(Debug)]
struct Memory {
    revision: u64,
    /// The compact form the card last expanded from: it grows out of its rectangle.
    expand_origin: CapsuleState,
    expanded_height: f64,
    /// Where the expanded card was dragged. Forgotten when it collapses.
    expanded_drag: Option<(i32, i32)>,
    /// Temporary dodge position during an active desktop-act run so mid-run
    /// content growth does not snap the card back under the pointer. Never
    /// overwrites the user's saved `cfg.ui.capsule_position`.
    temporary_dodge: Option<(i32, i32)>,
    /// Active remaining desktop-act paths to keep clear when `resize_expanded`
    /// grows the card mid-run.
    active_dodge_paths: Option<ActiveDodgePaths>,
    applied: Option<PhysicalRect>,
    echo: Option<((i32, i32), Instant)>,
    drag_generation: u64,
}

/// The capsule's placement memory, one per app.
#[derive(Debug)]
pub struct CapsuleMemory {
    memory: Mutex<Memory>,
    placement: Mutex<()>,
}

impl Default for CapsuleMemory {
    fn default() -> Self {
        Self {
            memory: Mutex::new(Memory {
                revision: 0,
                expand_origin: CapsuleState::Collapsed,
                expanded_height: EXPANDED_VISIBLE_MIN_H,
                expanded_drag: None,
                temporary_dodge: None,
                active_dodge_paths: None,
                applied: None,
                echo: None,
                drag_generation: 0,
            }),
            placement: Mutex::new(()),
        }
    }
}

impl CapsuleMemory {
    fn with<T>(&self, f: impl FnOnce(&mut Memory) -> T) -> T {
        f(&mut self.memory.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Held from reading the capsule's state to publishing the one that follows
    /// from it: a card that grows while another thread folds it would open again.
    fn turn(&self) -> MutexGuard<'_, ()> {
        self.placement.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next_revision(&self) -> u64 {
        self.with(|m| {
            m.revision += 1;
            m.revision
        })
    }

    fn enter_mode(&self, mode: CapsuleState) {
        if mode != CapsuleState::Expanded {
            self.with(|m| {
                m.expand_origin = mode;
                m.expanded_drag = None;
                m.temporary_dodge = None;
            });
        }
    }

    /// What an open card folds into.
    pub(crate) fn fold_to(&self, mode: CapsuleState) {
        self.with(|m| m.expand_origin = mode);
    }

    /// The last measured height of the expanded card.
    #[must_use]
    pub fn expanded_height(&self) -> f64 {
        self.with(|m| m.expanded_height)
    }

    pub fn forget_expanded_drag(&self) {
        self.with(|m| {
            m.expanded_drag = None;
            m.temporary_dodge = None;
        });
    }

    /// Notes that the backend puts the window at `rect`: the move that follows
    /// is no drag, and a drag not yet saved is void.
    fn placing(&self, rect: PhysicalRect) {
        self.with(|m| {
            m.echo = Some(((rect.x, rect.y), Instant::now()));
            m.drag_generation += 1;
        });
    }

    fn placed(&self, rect: PhysicalRect) {
        self.with(|m| m.applied = Some(rect));
    }

    /// The generation of a drag to `position`; `None` for an echo.
    fn dragged_to(&self, position: (i32, i32)) -> Option<u64> {
        self.with(|m| {
            if let Some((target, at)) = m.echo {
                if target == position && at.elapsed() < PLACEMENT_ECHO {
                    return None;
                }
                m.echo = None;
            }
            // The window is no longer where it was put: the next placement must move it.
            m.applied = None;
            m.drag_generation += 1;
            Some(m.drag_generation)
        })
    }
}

fn round_f64_to_i32(value: f64) -> i32 {
    value.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

fn physical_pos_from_capsule_position(position: Option<CapsulePosition>) -> Option<(i32, i32)> {
    let position = position?;
    (position.x.is_finite() && position.y.is_finite())
        .then(|| (round_f64_to_i32(position.x), round_f64_to_i32(position.y)))
}

fn position_of(rect: PhysicalRect) -> CapsulePosition {
    CapsulePosition {
        x: f64::from(rect.x),
        y: f64::from(rect.y),
    }
}

/// Stores the capsule's state and tells the UI.
fn publish(app: &DesktopApp, event: CapsuleStateEvent) -> CapsuleStateEvent {
    if let Ok(mut guard) = app.capsule_state.lock() {
        *guard = event;
    }
    app.emit(DesktopEvent::Capsule(event));
    event
}

/// The rectangle for `mode`, the monitor it is on and its measures.
fn target_rect(
    app: &DesktopApp,
    mode: CapsuleState,
    anchor: HorizontalAnchor,
    height: f64,
    position: Option<CapsulePosition>,
) -> Result<(PhysicalRect, MonitorWorkArea, CapsuleLayoutMetrics), String> {
    let (monitors, primary) = app.windows()?.monitors()?;
    let (origin, dragged, dodged) = app
        .capsule
        .with(|m| (m.expand_origin, m.expanded_drag, m.temporary_dodge));
    // A dragged or temporarily dodged expanded card stays where it was moved
    // instead of snapping back to the compact anchor while growing taller.
    let (origin, position) = match dodged.or(dragged) {
        Some(pos) if mode == CapsuleState::Expanded => (CapsuleState::Expanded, Some(pos)),
        _ => (origin, physical_pos_from_capsule_position(position)),
    };
    Ok(capsule_physical_rect_from_origin(
        mode, origin, anchor, height, position, &monitors, primary,
    ))
}

/// Shows the capsule as `mode`, placing it first.
///
/// `height` is of the expanded card; without one it keeps its last height.
/// `focus` gives the expanded card the keyboard.
///
/// # Errors
/// The window could not be placed or shown.
pub fn show(
    app: &DesktopApp,
    mode: CapsuleState,
    anchor: HorizontalAnchor,
    height: Option<f64>,
    position: Option<CapsulePosition>,
    focus: bool,
) -> Result<CapsuleStateEvent, String> {
    let _turn = app.capsule.turn();
    app.capsule.with(|m| m.temporary_dodge = None);
    let height = height
        .filter(|h| h.is_finite() && *h >= EXPANDED_VISIBLE_MIN_H)
        .unwrap_or_else(|| app.capsule.expanded_height());
    let (rect, monitor, metrics) = target_rect(app, mode, anchor, height, position)?;
    app.capsule.placing(rect);
    let windows = app.windows()?;
    windows.show_capsule(CapsulePlacement {
        rect,
        scale_factor: monitor.scale_factor,
        mode,
        focus: focus && mode == CapsuleState::Expanded,
    })?;
    app.capsule.placed(rect);
    app.capsule.enter_mode(mode);
    if mode == CapsuleState::Expanded {
        app.capsule.with(|m| m.expanded_height = height);
    }
    let in_screenshots = windows
        .capsule_in_screenshots()
        .inspect_err(|err| tracing::warn!(error = %err, "capsule_capture_exclusion_unknown"))
        .ok();
    // The saved position is the compact form's: the expanded card keeps it.
    let position = if mode == CapsuleState::Expanded {
        position
    } else {
        position.map(|_| position_of(rect))
    };
    Ok(publish(
        app,
        CapsuleStateEvent {
            visible: true,
            mode,
            anchor,
            position,
            layout_revision: app.capsule.next_revision(),
            metrics: Some(metrics),
            in_screenshots,
        },
    ))
}

/// Hides the capsule and reads back that it is hidden.
///
/// # Errors
/// The window is still visible, or cannot say.
pub fn hide(
    app: &DesktopApp,
    mode: CapsuleState,
    anchor: HorizontalAnchor,
    position: Option<CapsulePosition>,
) -> Result<CapsuleStateEvent, String> {
    let _turn = app.capsule.turn();
    app.capsule.with(|m| {
        m.drag_generation += 1;
        m.temporary_dodge = None;
    });
    let windows = app.windows()?;
    verify_hidden_after_hide(windows.hide_capsule(), windows.capsule_visible())?;
    Ok(publish(
        app,
        CapsuleStateEvent {
            visible: false,
            mode,
            anchor,
            position,
            layout_revision: app.capsule.next_revision(),
            metrics: None,
            in_screenshots: None,
        },
    ))
}

/// Grows or shrinks the expanded card to its content. Never shows or focuses it.
///
/// `None` when there is nothing to do: the card is hidden or compact, or
/// `revision` is of an older placement.
///
/// # Errors
/// The window could not be placed.
pub fn resize_expanded(
    app: &DesktopApp,
    height: f64,
    revision: Option<u64>,
) -> Result<Option<CapsuleStateEvent>, String> {
    let _turn = app.capsule.turn();
    let current = current_state(app);
    if !current.visible
        || current.mode != CapsuleState::Expanded
        || revision.is_some_and(|r| r < current.layout_revision)
        || !height.is_finite()
        || height <= 0.0
        || !app.windows()?.capsule_visible()?
    {
        return Ok(None);
    }
    let height = height.max(EXPANDED_VISIBLE_MIN_H);
    app.capsule.with(|m| m.expanded_height = height);
    let (mut rect, monitor, metrics) = target_rect(
        app,
        CapsuleState::Expanded,
        current.anchor,
        height,
        current.position,
    )?;
    if let Some(active) = app.capsule.with(|m| m.active_dodge_paths.clone()) {
        let card_rect = divekit_contract::Rect {
            x: rect.x,
            y: rect.y,
            width: rect.w,
            height: rect.h,
        };
        let mut dodged_candidate: Option<divekit_contract::Rect> = None;
        let _ = kiki_dive_runtime::overlay::dodge::dodge_status_card_paths(
            active.screen_bounds,
            card_rect,
            &active.points,
            &active.segments,
            |_corner, candidate| {
                dodged_candidate = Some(candidate);
                Some(candidate)
            },
        );
        if let Some(candidate) = dodged_candidate {
            let clamped = clamp_physical_rect(
                PhysicalRect::new(candidate.x, candidate.y, rect.w, rect.h),
                monitor.physical,
            );
            rect = clamped;
            app.capsule
                .with(|m| m.temporary_dodge = Some((clamped.x, clamped.y)));
        }
    }
    if app.capsule.with(|m| m.applied) != Some(rect) {
        app.capsule.placing(rect);
        app.windows()?.place_capsule(rect)?;
        app.capsule.placed(rect);
    }
    Ok(Some(publish(
        app,
        CapsuleStateEvent {
            layout_revision: app.capsule.next_revision(),
            metrics: Some(metrics),
            ..current
        },
    )))
}

/// Moves the capsule to `(x, y)` in physical pixels, kept inside the monitor it
/// overlaps most. Returns where it ended up.
///
/// # Errors
/// The position is not finite, or the window could not be placed.
pub fn move_to(app: &DesktopApp, mode: CapsuleState, x: f64, y: f64) -> Result<CapsulePosition, String> {
    let position = CapsulePosition { x, y };
    let Some((x, y)) = physical_pos_from_capsule_position(Some(position)) else {
        return Err("悬浮块坐标无效。".to_owned());
    };
    let _turn = app.capsule.turn();
    let windows = app.windows()?;
    let (monitors, primary) = windows.monitors()?;
    let current = windows.capsule_rect()?;
    let rect = match current {
        Some(size) if mode == CapsuleState::Expanded && size.w > 0 && size.h > 0 => {
            let rect = PhysicalRect::new(x, y, size.w, size.h);
            let monitor = select_monitor_for_physical_rect(&monitors, rect, primary);
            clamp_physical_rect(rect, monitor.physical)
        }
        _ => {
            capsule_physical_rect(
                mode,
                HorizontalAnchor::Center,
                EXPANDED_VISIBLE_MIN_H,
                Some((x, y)),
                &monitors,
                primary,
            )
            .0
        }
    };
    if current.is_some() {
        app.capsule.placing(rect);
        windows.place_capsule(rect)?;
        app.capsule.placed(rect);
    }
    Ok(position_of(rect))
}

/// The capsule's state as last published.
#[must_use]
pub fn current_state(app: &DesktopApp) -> CapsuleStateEvent {
    crate::commands::get_capsule_state(app.state())
}

/// The UI reports every move of the capsule's window here. Once it rests, a
/// position the user dragged it to is saved.
pub fn on_moved(app: &DesktopApp, x: i32, y: i32) {
    let Some(generation) = app.capsule.dragged_to((x, y)) else {
        return;
    };
    let task_app = app.clone();
    app.spawn(async move {
        tokio::time::sleep(DRAG_PERSIST_DEBOUNCE).await;
        if task_app.capsule.with(|m| m.drag_generation) != generation {
            return;
        }
        if let Err(err) = settle_drag(&task_app) {
            tracing::warn!("failed to keep dragged capsule position: {err}");
        }
    });
}

/// Pulls a dropped capsule inside its monitor and saves where it is.
fn settle_drag(app: &DesktopApp) -> Result<(), String> {
    let turn = app.capsule.turn();
    let current = current_state(app);
    let windows = app.windows()?;
    let Some(rect) = windows.capsule_rect()? else {
        return Ok(());
    };
    if !current.visible || rect.w == 0 || rect.h == 0 {
        return Ok(());
    }
    let (monitors, primary) = windows.monitors()?;
    let monitor = select_monitor_for_physical_rect(&monitors, rect, primary);
    let clamped = clamp_physical_rect(rect, monitor.physical);
    if clamped != rect {
        app.capsule.placing(clamped);
        windows.place_capsule(clamped)?;
        app.capsule.placed(clamped);
    }
    if current.mode == CapsuleState::Expanded {
        app.capsule.with(|m| {
            m.expanded_drag = Some((clamped.x, clamped.y));
            m.temporary_dodge = None;
        });
        return Ok(());
    }
    app.capsule.with(|m| m.temporary_dodge = None);
    let position = position_of(clamped);
    if current.position == Some(position) {
        return Ok(());
    }
    publish(
        app,
        CapsuleStateEvent {
            position: Some(position),
            ..current
        },
    );
    drop(turn);
    app.update_config(|cfg| {
        cfg.ui.capsule_position = Some(position);
        Ok(())
    })
    .map(|_| ())
}

/// Reads the live physical rectangle of the visible floating assistant card
/// directly from the window host, along with whether it appears in screenshots.
/// Returns `None` when hidden or unavailable.
#[must_use]
pub fn live_rect(app: &DesktopApp) -> Option<(PhysicalRect, Option<bool>)> {
    let current = current_state(app);
    if !current.visible {
        return None;
    }
    let windows = app.windows().ok()?;
    if windows.capsule_visible().ok() != Some(true) {
        return None;
    }
    let rect = windows.capsule_rect().ok().flatten()?;
    if rect.w == 0 || rect.h == 0 {
        return None;
    }
    let in_screenshots = windows
        .capsule_in_screenshots()
        .ok()
        .or(current.in_screenshots);
    Some((rect, in_screenshots))
}

/// Registers the remaining active desktop-act pointer targets and stroke
/// segments so any mid-run `resize_expanded` height growth automatically dodges
/// clear without overwriting saved position or stealing focus.
pub fn set_active_dodge_paths(
    app: &DesktopApp,
    screen_bounds: divekit_contract::Rect,
    points: Vec<(i32, i32)>,
    segments: Vec<((i32, i32), (i32, i32))>,
) {
    app.capsule.with(|m| {
        if points.is_empty() && segments.is_empty() {
            m.active_dodge_paths = None;
        } else {
            m.active_dodge_paths = Some(ActiveDodgePaths {
                screen_bounds,
                points,
                segments,
            });
        }
    });
}

/// Clears active desktop-act dodge paths once the batch finishes or cancels.
pub fn clear_active_dodge_paths(app: &DesktopApp) {
    app.capsule.with(|m| m.active_dodge_paths = None);
}

/// Temporarily relocates the visible floating card to `target`'s origin while
/// preserving its live physical size, never stealing focus, never disabling
/// `Alt+T`/manual takeover, and never overwriting the user's saved position.
///
/// # Errors
/// The window host could not be queried or placed.
pub fn dodge_temporarily(
    app: &DesktopApp,
    target: PhysicalRect,
) -> Result<Option<PhysicalRect>, String> {
    let _turn = app.capsule.turn();
    let current = current_state(app);
    if !current.visible {
        return Ok(None);
    }
    let windows = app.windows()?;
    if !windows.capsule_visible()? {
        return Ok(None);
    }
    let Some(live) = windows.capsule_rect()? else {
        return Ok(None);
    };
    if live.w == 0 || live.h == 0 {
        return Ok(None);
    }
    let (monitors, primary) = windows.monitors()?;
    let desired = PhysicalRect::new(target.x, target.y, live.w, live.h);
    let monitor = select_monitor_for_physical_rect(&monitors, desired, primary);
    let clamped = clamp_physical_rect(desired, monitor.physical);
    app.capsule.placing(clamped);
    windows.place_capsule(clamped)?;
    app.capsule.placed(clamped);
    app.capsule
        .with(|m| m.temporary_dodge = Some((clamped.x, clamped.y)));
    let actual = windows.capsule_rect()?.unwrap_or(clamped);
    Ok(Some(actual))
}

/// Verify that a hide call succeeded and visibility reads back `false`.
///
/// # Errors
/// Hiding failed, or the window is still visible.
pub fn verify_hidden_after_hide(
    hide_result: Result<(), String>,
    is_visible_result: Result<bool, String>,
) -> Result<(), String> {
    hide_result?;
    match is_visible_result {
        Ok(false) => Ok(()),
        Ok(true) => Err("悬浮块隐藏后仍处于可见状态。".to_owned()),
        Err(err) => Err(format!("无法回读悬浮块隐藏状态：{err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capsule_state_event_serializes_explicit_null_position_and_metrics() {
        let docked = CapsuleStateEvent {
            visible: true,
            mode: CapsuleState::Collapsed,
            anchor: HorizontalAnchor::Center,
            position: None,
            layout_revision: 3,
            metrics: None,
            in_screenshots: None,
        };
        let value = serde_json::to_value(docked).expect("serialize docked capsule state");
        let object = value.as_object().expect("state object");
        assert!(object.contains_key("position"), "position key must be present");
        assert!(object.get("position").is_some_and(serde_json::Value::is_null));
        assert_eq!(object.get("layoutRevision"), Some(&serde_json::json!(3)));

        // Legacy payloads without `position`, `layoutRevision`, or `metrics` still deserialize.
        let legacy: CapsuleStateEvent = serde_json::from_str(
            r#"{"visible":true,"mode":"orb","anchor":"left"}"#,
        )
        .expect("deserialize legacy state");
        assert_eq!(legacy.position, None);
        assert_eq!(legacy.layout_revision, 0);
        assert_eq!(legacy.metrics, None);
    }

    #[test]
    fn physical_position_conversion_rejects_non_finite_and_rounds() {
        assert_eq!(physical_pos_from_capsule_position(None), None);
        assert_eq!(
            physical_pos_from_capsule_position(Some(CapsulePosition { x: f64::NAN, y: 10.0 })),
            None
        );
        assert_eq!(
            physical_pos_from_capsule_position(Some(CapsulePosition { x: 100.4, y: -709.6 })),
            Some((100, -710))
        );
    }

    #[tokio::test]
    async fn a_card_folded_while_it_grows_stays_folded() {
        let dir = tempfile::tempdir().unwrap();
        let (app, windows) = crate::test_support::test_app(dir.path());
        let show = |mode| show(&app, mode, HorizontalAnchor::Center, None, None, false).unwrap();
        show(CapsuleState::Expanded);
        windows.with(|w| w.move_takes = Duration::from_millis(300));
        std::thread::scope(|threads| {
            let grown = threads.spawn(|| resize_expanded(&app, EXPANDED_VISIBLE_MIN_H + 80.0, None));
            std::thread::sleep(Duration::from_millis(100));
            show(CapsuleState::Collapsed);
            assert!(grown.join().unwrap().unwrap().is_some());
        });
        let now = current_state(&app);
        assert_eq!((now.visible, now.mode), (true, CapsuleState::Collapsed));
        assert_eq!(windows.with(|w| w.rect), app.capsule.with(|m| m.applied));
    }

    #[test]
    fn verify_hidden_after_hide_enforces_hide_ok_and_is_visible_false() {
        assert!(verify_hidden_after_hide(Ok(()), Ok(false)).is_ok());
        assert!(verify_hidden_after_hide(Ok(()), Ok(true)).is_err());
        assert!(verify_hidden_after_hide(Err("os err".into()), Ok(false)).is_err());
        assert!(verify_hidden_after_hide(Ok(()), Err("readback err".into())).is_err());
    }

    #[tokio::test]
    async fn p0_3_dodge_temporarily_moves_card_without_overwriting_saved_position_or_snapping_back() {
        let dir = tempfile::tempdir().unwrap();
        let (app, windows) = crate::test_support::test_app(dir.path());
        let saved = CapsulePosition { x: 840.0, y: 730.0 };
        app.update_config(|cfg| {
            cfg.ui.capsule_position = Some(saved);
            Ok(())
        })
        .expect("persist user capsule position");

        show(
            &app,
            CapsuleState::Expanded,
            HorizontalAnchor::Center,
            Some(EXPANDED_VISIBLE_MIN_H),
            Some(saved),
            false,
        )
        .expect("show expanded capsule");

        // Mid-run growth increases live height.
        let initial_rect = live_rect(&app).expect("initial live rect").0;
        resize_expanded(&app, EXPANDED_VISIBLE_MIN_H + 140.0, None)
            .expect("grow expanded capsule");
        let grown_rect = live_rect(&app).expect("grown live rect").0;
        assert!(
            grown_rect.h > initial_rect.h,
            "live_rect must reflect mid-run height growth: {initial_rect:?} -> {grown_rect:?}"
        );

        // Temporarily dodge to top-left corner (0, 0).
        let dodged = dodge_temporarily(
            &app,
            PhysicalRect::new(0, 0, grown_rect.w, grown_rect.h),
        )
        .expect("dodge_temporarily")
        .expect("dodged rect");
        assert_eq!((dodged.x, dodged.y), (0, 0));
        assert_eq!(dodged.h, grown_rect.h, "dodge preserves live grown height");
        assert_eq!(live_rect(&app).expect("live after dodge").0, dodged);

        // Echo notification from OS window move must NOT persist the dodged corner.
        on_moved(&app, dodged.x, dodged.y);
        tokio::time::sleep(Duration::from_millis(220)).await;
        let persisted = app.load_config().ui.capsule_position;
        assert_eq!(
            persisted,
            Some(saved),
            "temporary dodge must NEVER overwrite user's saved capsule_position"
        );
        assert_eq!(
            current_state(&app).position,
            Some(saved),
            "published saved position remains untouched"
        );

        // Another mid-run growth while dodged must stay at the dodged corner rather
        // than jumping back into the pen's path.
        resize_expanded(&app, EXPANDED_VISIBLE_MIN_H + 200.0, None)
            .expect("grow while dodged");
        let grown_dodged = live_rect(&app).expect("live after second growth").0;
        assert_eq!(
            (grown_dodged.x, grown_dodged.y),
            (dodged.x, dodged.y),
            "mid-run growth must keep card at temporary dodged corner"
        );
        assert!(grown_dodged.h > dodged.h);
        let _ = windows;
    }

    #[tokio::test]
    async fn f2_resize_expanded_mid_run_dodges_active_stroke_path_and_filters_compact_echo() {
        let dir = tempfile::tempdir().unwrap();
        let (app, windows) = crate::test_support::test_app(dir.path());
        let saved = CapsulePosition { x: 400.0, y: 510.0 };
        app.update_config(|cfg| {
            cfg.ui.capsule_position = Some(saved);
            Ok(())
        })
        .expect("persist user capsule position");

        // 1. Expanded mode mid-run growth into an active stroke path must dodge
        //    automatically inside `resize_expanded`, without touching saved config.
        show(
            &app,
            CapsuleState::Expanded,
            HorizontalAnchor::Center,
            Some(EXPANDED_VISIBLE_MIN_H),
            Some(saved),
            false,
        )
        .expect("show expanded");
        let before_growth = live_rect(&app).expect("before growth").0;
        let active_y = before_growth.y + before_growth.h as i32 + 40;
        let screen = divekit_contract::Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        set_active_dodge_paths(
            &app,
            screen,
            vec![(before_growth.x + 20, active_y), (before_growth.x + 220, active_y)],
            vec![((before_growth.x + 20, active_y), (before_growth.x + 220, active_y))],
        );
        resize_expanded(&app, EXPANDED_VISIBLE_MIN_H + 160.0, None)
            .expect("mid-run resize_expanded");
        let after_growth = live_rect(&app).expect("after growth").0;
        let still_intersects = kiki_dive_runtime::overlay::dodge::rect_intersects_segment(
            divekit_contract::Rect {
                x: after_growth.x,
                y: after_growth.y,
                width: after_growth.w,
                height: after_growth.h,
            },
            0,
            (before_growth.x + 20, active_y),
            (before_growth.x + 220, active_y),
        );
        assert!(
            !still_intersects,
            "mid-run resize_expanded must dodge clear of active stroke path: {after_growth:?}"
        );
        assert_eq!(
            app.load_config().ui.capsule_position,
            Some(saved),
            "mid-run resize dodge must never overwrite saved capsule_position"
        );
        clear_active_dodge_paths(&app);

        // 2. Compact mode (where `settle_drag` DOES persist `capsule_position`):
        //    an echo at the dodged coordinates must be filtered out, whereas a
        //    genuine user drag to a new position must persist.
        show(
            &app,
            CapsuleState::Collapsed,
            HorizontalAnchor::Center,
            None,
            Some(saved),
            false,
        )
        .expect("show compact");
        let compact_rect = live_rect(&app).expect("compact rect").0;
        let compact_dodged = dodge_temporarily(
            &app,
            PhysicalRect::new(0, 0, compact_rect.w, compact_rect.h),
        )
        .expect("compact dodge")
        .expect("compact dodged rect");
        assert_eq!((compact_dodged.x, compact_dodged.y), (0, 0));
        // Echo at exact dodged origin -> must be filtered, saved config preserved.
        on_moved(&app, compact_dodged.x, compact_dodged.y);
        tokio::time::sleep(Duration::from_millis(240)).await;
        assert_eq!(
            app.load_config().ui.capsule_position,
            Some(saved),
            "compact-mode echo from temporary dodge must NOT overwrite saved capsule_position"
        );
        // Genuine user drag to (520, 360) -> must persist and clear temporary_dodge.
        let dragged_rect = PhysicalRect::new(520, 360, compact_rect.w, compact_rect.h);
        windows.with(|w| w.rect = Some(dragged_rect));
        on_moved(&app, 520, 360);
        tokio::time::sleep(Duration::from_millis(240)).await;
        assert_eq!(
            app.load_config().ui.capsule_position,
            Some(CapsulePosition { x: 520.0, y: 360.0 }),
            "genuine user drag in compact mode must still persist"
        );
        assert_eq!(app.capsule.with(|m| m.temporary_dodge), None);
    }
}
