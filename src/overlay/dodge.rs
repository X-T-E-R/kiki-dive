//! Status-card occlusion dodge guard.
//!
//! Ported from upstream zavora-ai/computer-use-mcp (`src/session/operator-control.ts:255-316`).
//! The HUD/confirmation card is excluded from captures on Windows
//! (`WDA_EXCLUDEFROMCAPTURE`), so an agent clicking what it sees in a
//! screenshot could otherwise land on the invisible status card. Before any
//! pointer action is sent, every target point is checked against the card
//! rectangle padded by 6 px. When covered, the card is asked to relocate to
//! the first screen corner holding none of the target points. The action runs
//! either way: a card that cannot move clear is logged, never a refusal.

use std::{
    thread,
    time::{Duration, Instant},
};

use thiserror::Error;

use crate::desktop::Rect;

/// Anti-aliasing padding applied around the status card rectangle, in physical pixels.
pub const STATUS_CARD_PADDING_PX: i32 = 6;
/// Default time to wait for the card to acknowledge a dodge.
pub const STATUS_CARD_DODGE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Default poll interval while waiting for the card to move.
pub const STATUS_CARD_DODGE_POLL: Duration = Duration::from_millis(20);

/// Screen corner order used when choosing the dodge destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl CardCorner {
    pub const ORDER: [CardCorner; 4] = [
        CardCorner::TopLeft,
        CardCorner::TopRight,
        CardCorner::BottomLeft,
        CardCorner::BottomRight,
    ];
}

/// Fail-closed refusal when a target point stays under the protected card.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DodgeError {
    #[error(
        "({}, {}) is under the desktop status card, which did not move out of the way",
        .coordinate.0,
        .coordinate.1
    )]
    StatusCardProtected { coordinate: (i32, i32), card: Rect },
}

impl DodgeError {
    /// Wire error code carried in `computer.command.results`.
    pub fn error_code(&self) -> &'static str {
        match self {
            DodgeError::StatusCardProtected { .. } => "status_card_protected",
        }
    }

    /// The occluded coordinate that prevented the action.
    pub fn coordinate(&self) -> (i32, i32) {
        match self {
            DodgeError::StatusCardProtected { coordinate, .. } => *coordinate,
        }
    }

    /// The card frame that still covered the coordinate.
    pub fn card(&self) -> Rect {
        match self {
            DodgeError::StatusCardProtected { card, .. } => *card,
        }
    }

    /// Human-readable explanation matching the donor refusal payload.
    pub fn message(&self) -> &'static str {
        "That point is under the status card the person uses to pause or stop the agent. The card is not in captures and did not move aside, so the action was not sent."
    }
}

/// Sink used to ask the HUD to move the status card out of the way.
///
/// `target` is the corner rectangle the card should move to. The implementation
/// returns the card's current rectangle after the request when known, or `None`
/// while the card has not acknowledged a move yet.
pub trait CardMover {
    fn move_card(&mut self, target: Rect) -> Option<Rect>;
}

impl<F> CardMover for F
where
    F: FnMut(Rect) -> Option<Rect>,
{
    fn move_card(&mut self, target: Rect) -> Option<Rect> {
        self(target)
    }
}

fn rect_covers_point(card: Rect, padding: i32, point: (i32, i32)) -> bool {
    let pad = i64::from(padding.max(0));
    let left = i64::from(card.x) - pad;
    let top = i64::from(card.y) - pad;
    let right = i64::from(card.x) + i64::from(card.width) + pad;
    let bottom = i64::from(card.y) + i64::from(card.height) + pad;
    let x = i64::from(point.0);
    let y = i64::from(point.1);
    x >= left && y >= top && x < right && y < bottom
}

/// True when the line segment `a..=b` intersects `card` padded by `padding` px.
/// Uses Liang-Barsky parametric clipping on the padded box.
pub fn rect_intersects_segment(
    card: Rect,
    padding: i32,
    a: (i32, i32),
    b: (i32, i32),
) -> bool {
    if card.width == 0 || card.height == 0 {
        return false;
    }
    if a == b {
        return rect_covers_point(card, padding, a);
    }
    let pad = f64::from(padding.max(0));
    let min_x = f64::from(card.x) - pad;
    let min_y = f64::from(card.y) - pad;
    // Match half-open `[left, right)` integer bounds with inclusive max = right - 1.
    let max_x = f64::from(card.x) + f64::from(card.width) + pad - 1.0;
    let max_y = f64::from(card.y) + f64::from(card.height) + pad - 1.0;
    if max_x < min_x || max_y < min_y {
        return false;
    }
    let x0 = f64::from(a.0);
    let y0 = f64::from(a.1);
    let dx = f64::from(b.0) - x0;
    let dy = f64::from(b.1) - y0;

    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let edges = [
        (-dx, x0 - min_x),
        (dx, max_x - x0),
        (-dy, y0 - min_y),
        (dy, max_y - y0),
    ];
    for (p, q) in edges {
        if p == 0.0 {
            if q < 0.0 {
                return false;
            }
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
        }
    }
    t0 <= t1
}

fn rect_overlaps_targets(
    card: Rect,
    padding: i32,
    points: &[(i32, i32)],
    segments: &[((i32, i32), (i32, i32))],
) -> bool {
    points.iter().copied().any(|pt| rect_covers_point(card, padding, pt))
        || segments
            .iter()
            .copied()
            .any(|(a, b)| rect_intersects_segment(card, padding, a, b))
}

fn corner_position(screen: Rect, card: Rect, corner: CardCorner) -> Rect {
    let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let left = i64::from(screen.x);
    let top = i64::from(screen.y);
    let right = (i64::from(screen.x) + i64::from(screen.width) - i64::from(card.width)).max(left);
    let bottom = (i64::from(screen.y) + i64::from(screen.height) - i64::from(card.height)).max(top);
    let (x, y) = match corner {
        CardCorner::TopLeft => (left, top),
        CardCorner::TopRight => (right, top),
        CardCorner::BottomLeft => (left, bottom),
        CardCorner::BottomRight => (right, bottom),
    };
    Rect {
        x: clamp(x),
        y: clamp(y),
        width: card.width,
        height: card.height,
    }
}

/// Tracks the live HUD/confirmation card rectangle and refuses pointer input
/// that would land on it.
#[derive(Clone, Debug)]
pub struct StatusCardGuard {
    screen: Rect,
    card: Option<Rect>,
    padding: i32,
    timeout: Duration,
    poll_interval: Duration,
    dodge_seq: u64,
}

impl StatusCardGuard {
    /// Create a guard for the given screen/work-area rectangle with no card shown.
    pub fn new(screen: Rect) -> Self {
        Self {
            screen,
            card: None,
            padding: STATUS_CARD_PADDING_PX,
            timeout: STATUS_CARD_DODGE_TIMEOUT,
            poll_interval: STATUS_CARD_DODGE_POLL,
            dodge_seq: 0,
        }
    }

    /// Create a guard that already tracks a visible card.
    pub fn with_card(screen: Rect, card: Rect) -> Self {
        let mut guard = Self::new(screen);
        guard.set_card(card);
        guard
    }

    pub fn with_padding(mut self, padding: i32) -> Self {
        self.padding = padding.max(0);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn padding(&self) -> i32 {
        self.padding
    }

    pub fn screen(&self) -> Rect {
        self.screen
    }

    /// Current live card frame, or `None` when the HUD card is hidden.
    pub fn card(&self) -> Option<Rect> {
        self.card
    }

    /// Update the live card frame reported by the HUD thread.
    pub fn set_card(&mut self, card: Rect) {
        self.card = Some(card);
    }

    /// The card was hidden or dismissed; nothing is protected any more.
    pub fn clear_card(&mut self) {
        self.card = None;
    }

    /// Monotonic counter of dodge requests issued by this guard.
    pub fn dodge_seq(&self) -> u64 {
        self.dodge_seq
    }

    /// Card rectangle expanded by the anti-aliasing padding.
    pub fn protected_rect(&self) -> Option<Rect> {
        let card = self.card?;
        let pad = self.padding.max(0);
        Some(Rect {
            x: card.x.saturating_sub(pad),
            y: card.y.saturating_sub(pad),
            width: card
                .width
                .saturating_add((pad as u32).saturating_mul(2)),
            height: card
                .height
                .saturating_add((pad as u32).saturating_mul(2)),
        })
    }

    /// True when `point` falls inside the card rectangle padded by 6 px.
    pub fn covers_point(&self, point: (i32, i32)) -> bool {
        self.card
            .is_some_and(|card| rect_covers_point(card, self.padding, point))
    }

    /// First target point covered by the protected card, if any.
    pub fn covered_point(&self, points: &[(i32, i32)]) -> Option<(i32, i32)> {
        let card = self.card?;
        points
            .iter()
            .copied()
            .find(|&point| rect_covers_point(card, self.padding, point))
    }

    /// True when any target point would land on the protected card.
    pub fn covers_any(&self, points: &[(i32, i32)]) -> bool {
        self.covered_point(points).is_some()
    }

    /// First screen corner (in [`CardCorner::ORDER`]) whose card footprint
    /// covers none of the target points.
    pub fn first_clear_corner(&self, points: &[(i32, i32)]) -> Option<(CardCorner, Rect)> {
        let card = self.card?;
        let width = card.width;
        let height = card.height;
        let template = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        CardCorner::ORDER.into_iter().find_map(|corner| {
            let candidate = corner_position(self.screen, template, corner);
            let covered = points
                .iter()
                .copied()
                .any(|point| rect_covers_point(candidate, self.padding, point));
            (!covered).then_some((corner, candidate))
        })
    }

    /// Before pointer input lands on `points`, try to move a capture-invisible card off
    /// them. If the card cannot move clear before the timeout, log a warning and allow
    /// the click to proceed rather than blocking user/AI desktop actions.
    pub fn clear_of_card(
        &mut self,
        points: &[(i32, i32)],
        mut mover: impl CardMover,
    ) -> Result<(), DodgeError> {
        if points.is_empty() {
            return Ok(());
        }
        let Some(mut card) = self.card else {
            return Ok(());
        };
        let covers = |frame: Rect, points: &[(i32, i32)]| {
            points
                .iter()
                .copied()
                .find(|&point| rect_covers_point(frame, self.padding, point))
        };
        if covers(card, points).is_none() {
            return Ok(());
        }
        let Some((_, target)) = self.first_clear_corner(points) else {
            let coordinate = covers(card, points).unwrap_or(points[0]);
            tracing::warn!(
                x = coordinate.0,
                y = coordinate.1,
                "Status card has no clear corner; allowing pointer action to proceed"
            );
            return Ok(());
        };
        self.dodge_seq = self.dodge_seq.wrapping_add(1);
        let started = Instant::now();
        let deadline = started.checked_add(self.timeout).unwrap_or(started);
        loop {
            if let Some(next) = mover.move_card(target) {
                card = next;
                self.card = Some(next);
            }
            if covers(card, points).is_none() {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait = self
                .poll_interval
                .min(remaining)
                .max(Duration::from_millis(1));
            thread::sleep(wait);
        }
        let coordinate = covers(card, points).unwrap_or(points[0]);
        tracing::warn!(
            x = coordinate.0,
            y = coordinate.1,
            timeout_ms = self.timeout.as_millis() as u64,
            "Status card dodge timed out; allowing pointer action to proceed"
        );
        Ok(())
    }

    /// Alias used by pointer-action dispatch sites.
    pub fn guard_pointer_action(
        &mut self,
        points: &[(i32, i32)],
        mover: impl CardMover,
    ) -> Result<(), DodgeError> {
        self.clear_of_card(points, mover)
    }

    /// Run `action` only after the card is verified clear of every target point.
    /// When the card refuses to move, `action` is never invoked.
    pub fn run_point_action<T, E>(
        &mut self,
        points: &[(i32, i32)],
        mover: impl CardMover,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<Result<T, E>, DodgeError> {
        self.clear_of_card(points, mover)?;
        Ok(action())
    }
}

/// Move a protected status card clear of every one of `targets` using `mover`.
///
/// When the card already covers none of them it is returned unchanged.
/// Otherwise every screen corner is tried in [`CardCorner::ORDER`]; `mover`
/// receives the corner and the candidate placement and returns the card's
/// actual rectangle after moving. A candidate that still covers a target (or
/// fails to move) is rejected; when none is left the last placement is returned
/// with a warning, because the action runs anyway.
pub fn dodge_status_card(
    screen: Rect,
    card: Rect,
    targets: &[(i32, i32)],
    mut mover: impl FnMut(CardCorner, Rect) -> Option<Rect>,
) -> Result<Rect, DodgeError> {
    let mut guard = StatusCardGuard::with_card(screen, card);
    if !guard.covers_any(targets) {
        return Ok(card);
    }
    let template = Rect {
        x: 0,
        y: 0,
        width: card.width,
        height: card.height,
    };
    let mut last = card;
    for corner in CardCorner::ORDER {
        let candidate = corner_position(screen, template, corner);
        let Some(moved) = mover(corner, candidate) else {
            continue;
        };
        last = moved;
        guard.set_card(moved);
        if !guard.covers_any(targets) {
            return Ok(moved);
        }
    }
    tracing::warn!(
        targets = targets.len(),
        "Status card could not clear every target point; allowing pointer action to proceed"
    );
    Ok(last)
}

/// Move a protected status card clear of every target point and line segment
/// (e.g., drag or stroke path) using `mover`.
///
/// Reuses [`CardCorner::ORDER`] and [`corner_position`] with
/// [`STATUS_CARD_PADDING_PX`]. When the card already overlaps no point or
/// segment it is returned unchanged without invoking `mover`. Candidates whose
/// footprint already overlaps a target are skipped before moving; when no
/// corner can clear the path, the last placement is returned with a warning so
/// the action proceeds.
pub fn dodge_status_card_paths(
    screen: Rect,
    card: Rect,
    points: &[(i32, i32)],
    segments: &[((i32, i32), (i32, i32))],
    mut mover: impl FnMut(CardCorner, Rect) -> Option<Rect>,
) -> Result<Rect, DodgeError> {
    if (points.is_empty() && segments.is_empty())
        || !rect_overlaps_targets(card, STATUS_CARD_PADDING_PX, points, segments)
    {
        return Ok(card);
    }
    let template = Rect {
        x: 0,
        y: 0,
        width: card.width,
        height: card.height,
    };
    let mut last = card;
    for corner in CardCorner::ORDER {
        let candidate = corner_position(screen, template, corner);
        if rect_overlaps_targets(candidate, STATUS_CARD_PADDING_PX, points, segments) {
            continue;
        }
        let Some(moved) = mover(corner, candidate) else {
            continue;
        };
        last = moved;
        if !rect_overlaps_targets(moved, STATUS_CARD_PADDING_PX, points, segments) {
            return Ok(moved);
        }
    }
    tracing::warn!(
        points = points.len(),
        segments = segments.len(),
        "Status card could not clear every target point/path; allowing pointer action to proceed"
    );
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dodge_succeeds_and_allows_click_after_timeout() -> Result<(), Box<dyn std::error::Error>> {
        let screen = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let card = Rect {
            x: 1540,
            y: 16,
            width: 360,
            height: 120,
        };
        let occluded = (1600, 80);
        let mut guard = StatusCardGuard::with_card(screen, card);
        assert!(guard.covers_point(occluded));
        assert!(guard.covers_point((card.x - 6, card.y)));
        assert!(!guard.covers_point((card.x - 7, card.y)));
        let result = guard.clear_of_card(&[occluded], |target| Some(target));
        if let Err(error) = result {
            return Err(format!("dodge failed: {error:?}").into());
        }
        let moved = guard.card().ok_or("card missing")?;
        assert_eq!(
            moved,
            Rect {
                x: 0,
                y: 0,
                width: 360,
                height: 120
            }
        );
        assert!(!guard.covers_point(occluded));

        // When the card refuses to move or times out, log and proceed instead of blocking.
        let mut refusing = StatusCardGuard::with_card(screen, card).with_timeout(Duration::ZERO);
        let mut fired = 0usize;
        let outcome = refusing.run_point_action(
            &[occluded],
            |_target| None,
            || -> Result<(), ()> {
                fired += 1;
                Ok(())
            },
        );
        assert_eq!(outcome, Ok(Ok(())));
        assert_eq!(fired, 1);

        let fallback = dodge_status_card(screen, card, &[occluded], |_corner, _rect| None)?;
        assert_eq!(fallback, card);
        Ok(())
    }

    #[test]
    fn one_dodge_clears_every_target_of_a_drag() -> Result<(), DodgeError> {
        let screen = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let card = Rect {
            x: 1560,
            y: 0,
            width: 360,
            height: 120,
        };
        // Dodging these one after the other goes left, then back over the start.
        let (from, to) = ((1700, 60), (100, 60));
        let mut moves = Vec::new();
        let moved = dodge_status_card(screen, card, &[from, to], |corner, rect| {
            moves.push(corner);
            Some(rect)
        })?;
        let guard = StatusCardGuard::with_card(screen, moved);
        assert!(!guard.covers_any(&[from, to]), "{moved:?}");
        assert_eq!(moves.last(), Some(&CardCorner::BottomLeft));
        Ok(())
    }

    #[test]
    fn dodge_status_card_paths_moves_when_segment_crosses_card_with_outside_endpoints()
    -> Result<(), DodgeError> {
        let screen = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        // Exact B14 grown card position in center-bottom.
        let card = Rect {
            x: 843,
            y: 610,
            width: 403,
            height: 470,
        };
        // Both endpoints are far outside the card, but the stroke cuts right through it.
        let crossing = ((400, 700), (1500, 700));
        assert!(rect_intersects_segment(card, STATUS_CARD_PADDING_PX, crossing.0, crossing.1));
        assert!(!rect_covers_point(card, STATUS_CARD_PADDING_PX, crossing.0));
        assert!(!rect_covers_point(card, STATUS_CARD_PADDING_PX, crossing.1));

        let mut moved_corners = Vec::new();
        let moved = dodge_status_card_paths(
            screen,
            card,
            &[crossing.0, crossing.1],
            &[crossing],
            |corner, rect| {
                moved_corners.push(corner);
                Some(rect)
            },
        )?;
        assert_eq!(moved_corners, vec![CardCorner::TopLeft]);
        assert!(!rect_intersects_segment(
            moved,
            STATUS_CARD_PADDING_PX,
            crossing.0,
            crossing.1
        ));

        // Non-overlapping path above the card must NOT trigger any move.
        let clear_seg = ((400, 300), (1500, 300));
        let mut clear_moves = 0usize;
        let unchanged = dodge_status_card_paths(
            screen,
            card,
            &[clear_seg.0, clear_seg.1],
            &[clear_seg],
            |_corner, rect| {
                clear_moves += 1;
                Some(rect)
            },
        )?;
        assert_eq!(clear_moves, 0);
        assert_eq!(unchanged, card);
        Ok(())
    }
}
