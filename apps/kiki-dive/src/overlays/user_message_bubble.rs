//! Standalone auto-fading toast bubble for `send_user_message` while the
//! floating assistant is folded into an Orb or Collapsed bar.
//!
//! Uses the same click-through, capture-excluded `overlay_window` primitive as
//! plugin overlays and reads the same `store.messages`, `store.assistant`, and
//! `store.capsule` signals as the expanded task card.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use kiki_dive_contract::UserMessageItem;
use kiki_desktop_core::{
    assistant_power::{AssistantPhase, AssistantPowerState},
    capsule::layout::{COLLAPSED_VISIBLE_SIZE, CapsuleState, ORB_VISIBLE_SIZE, SHADOW_PAD},
};
use nsh_core::{
    LiveRegion,
    desktop::{Display, DisplayId, WindowFrame, WindowState},
    element::desktop::{current_window, displays},
    prelude::*,
};

use crate::{
    capsule::conversation::{Kind, Message},
    store::Store,
    theme::{self, frame},
    windows::{Windows, overlay_window},
};

/// Stable window identifier passed to [`overlay_window`].
const OVERLAY_ID: &str = "user-message-bubble";

/// Ephemeral voice-preview sessions share the delivery bus for TTS synthesis
/// previews and must never pop a standalone user-message bubble.
const VOICE_PREVIEW_SESSION_PREFIX: &str = "voice-preview-";

/// Maximum messages shown at once so rapid updates never form a wall over the canvas.
pub const MAX_VISIBLE_BUBBLES: usize = 2;

/// Character caps before graceful ellipsis truncation.
const MAX_PRIMARY_CHARS: usize = 180;
const MAX_SECONDARY_CHARS: usize = 80;

/// Maximum wrapped lines rendered per bubble row.
const MAX_PRIMARY_LINES: u32 = 5;
const MAX_SECONDARY_LINES: u32 = 2;

/// Fallback label when an artifact item arrives without a title.
const FALLBACK_ARTIFACT_TITLE: &str = "新附件";

/// Configurable dwell and transition timings for the user-message bubble.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BubbleTiming {
    pub progress_dwell_ms: u64,
    pub reply_dwell_ms: u64,
    pub alert_dwell_ms: u64,
    pub artifact_dwell_ms: u64,
    pub hint_dwell_ms: u64,
    pub enter_ms: u32,
    pub exit_ms: u64,
}

impl BubbleTiming {
    pub const DEFAULT: Self = Self {
        progress_dwell_ms: 4_500,
        reply_dwell_ms: 6_000,
        alert_dwell_ms: 7_500,
        artifact_dwell_ms: 6_000,
        hint_dwell_ms: 5_000,
        enter_ms: 160,
        exit_ms: 220,
    };

    #[must_use]
    pub const fn dwell_ms(self, kind: Kind) -> u64 {
        match kind {
            Kind::Progress => self.progress_dwell_ms,
            Kind::Reply => self.reply_dwell_ms,
            Kind::Alert => self.alert_dwell_ms,
            Kind::Attachment => self.artifact_dwell_ms,
            Kind::Hint => self.hint_dwell_ms,
        }
    }
}

impl Default for BubbleTiming {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Layout dimensions (in screen points) for positioning and clamping the bubble.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BubbleLayout {
    pub card_width: f32,
    pub min_card_width: f32,
    pub min_card_height: f32,
    pub max_card_height: f32,
    pub shadow_pad: f32,
    pub anchor_gap: f32,
    pub screen_margin: f32,
    pub edge_snap_threshold: f32,
    pub travel_enter: f32,
    pub travel_exit: f32,
}

impl BubbleLayout {
    pub const DEFAULT: Self = Self {
        card_width: 344.0,
        min_card_width: 220.0,
        min_card_height: 54.0,
        max_card_height: 256.0,
        shadow_pad: 10.0,
        anchor_gap: 10.0,
        screen_margin: 10.0,
        edge_snap_threshold: 64.0,
        travel_enter: 8.0,
        travel_exit: 4.0,
    };
}

impl Default for BubbleLayout {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Whether the bubble pops above or flips below the capsule anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalPlacement {
    Above,
    Below,
}

/// Horizontal alignment relative to the capsule anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizontalAlign {
    Left,
    Center,
    Right,
}

/// Computed overlay window placement in `nsh_core` screen points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BubblePlacement {
    /// Outer overlay window rectangle (includes `shadow_pad` on all 4 sides),
    /// strictly clamped inside the owning display's `visible_bounds`.
    pub window_frame: Bounds<Points>,
    /// Effective visible card width inside the overlay window.
    pub card_width: f32,
    pub vertical: VerticalPlacement,
    pub horizontal: HorizontalAlign,
}

/// One message currently shown in the bubble stack, keyed by formal `(session, id)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BubbleEntry {
    pub session: String,
    pub id: u64,
    pub kind: Kind,
    pub text: SharedString,
}

/// Lifecycle phase of the bubble overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BubblePhase {
    /// No active bubble; overlay window is unmounted.
    Hidden,
    /// Visible; `fade_at_ms == None` while TTS playback holds the bubble open.
    Showing { fade_at_ms: Option<u64> },
    /// Smoothly fading out; overlay window unmounts at `hide_at_ms`.
    FadingOut { hide_at_ms: u64 },
}

/// Pure, clock-injected state machine for the standalone user-message bubble.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BubbleState {
    pub timing: BubbleTiming,
    pub phase: BubblePhase,
    /// Active entries in chronological order (oldest first, newest last).
    pub entries: Vec<BubbleEntry>,
    pub capsule_eligible: bool,
    pub speaking: bool,
    seen: HashMap<String, u64>,
}

impl Default for BubbleState {
    fn default() -> Self {
        Self::new(BubbleTiming::DEFAULT)
    }
}

impl BubbleState {
    #[must_use]
    pub fn new(timing: BubbleTiming) -> Self {
        Self {
            timing,
            phase: BubblePhase::Hidden,
            entries: Vec::new(),
            capsule_eligible: false,
            speaking: false,
            seen: HashMap::new(),
        }
    }

    /// Whether the click-through overlay window should be mounted right now.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.capsule_eligible && !self.entries.is_empty() && self.phase != BubblePhase::Hidden
    }

    /// Whether the bubble is currently playing its fade-out transition.
    #[must_use]
    pub const fn is_fading_out(&self) -> bool {
        matches!(self.phase, BubblePhase::FadingOut { .. })
    }

    /// Next monotonic timestamp (ms) at which [`Self::advance`] must run.
    #[must_use]
    pub const fn next_deadline_ms(&self) -> Option<u64> {
        match self.phase {
            BubblePhase::Hidden => None,
            BubblePhase::Showing { fade_at_ms } => fade_at_ms,
            BubblePhase::FadingOut { hide_at_ms } => Some(hide_at_ms),
        }
    }

    /// Records historical/initial items as already seen without popping a bubble.
    pub fn seed_baseline(&mut self, session: &str, items: &[UserMessageItem]) {
        let watermark = self.seen.entry(session.to_owned()).or_insert(0);
        for item in items {
            if let Some(id) = item.numeric_id().filter(|&id| id > 0) {
                *watermark = (*watermark).max(id);
            }
        }
    }

    /// Applies capsule visibility & mode changes. Expanding or hiding immediately
    /// clears and unmounts the standalone bubble to prevent card overlap.
    pub fn on_capsule_state(&mut self, visible: bool, mode: CapsuleState) {
        let eligible = is_capsule_eligible(visible, mode);
        self.capsule_eligible = eligible;
        if !eligible {
            self.clear_visible();
        }
    }

    /// Clears currently visible bubbles when a new conversation begins, while
    /// retaining historical watermarks for older sessions.
    pub fn on_conversation_reset(&mut self) {
        self.clear_visible();
    }

    /// Synchronizes bubble lifetime with active TTS playback (both local assistant
    /// and resident daemon `AudioDuplexGate` leases). While speaking, the bubble
    /// stays visible without timing out; once speaking stops, the dwell countdown
    /// starts fresh from `now_ms`.
    pub fn on_speaking_changed(&mut self, speaking: bool, now_ms: u64) {
        if self.speaking == speaking {
            return;
        }
        self.speaking = speaking;
        if self.entries.is_empty() || self.phase == BubblePhase::Hidden {
            return;
        }
        if speaking {
            self.phase = BubblePhase::Showing { fade_at_ms: None };
        } else {
            let dwell = self.effective_dwell_ms();
            self.phase = BubblePhase::Showing {
                fade_at_ms: Some(now_ms.saturating_add(dwell)),
            };
        }
    }

    /// Processes a full-window `UserMessageWindow` frame from the resident daemon.
    ///
    /// When `live == false` (subscription/lag recovery snapshot or voice-preview
    /// session) or when the capsule is hidden/expanded, all items advance the
    /// per-session watermark without popping a bubble.
    pub fn on_window(
        &mut self,
        session: &str,
        items: &[UserMessageItem],
        live: bool,
        now_ms: u64,
    ) -> bool {
        let watermark = self.seen.entry(session.to_owned()).or_insert(0);
        let mut fresh: Vec<Message> = Vec::new();
        let mut updated_active = false;

        for item in items {
            let Some(id) = item.numeric_id().filter(|&id| id > 0) else {
                continue;
            };
            let is_new = id > *watermark;
            if is_new {
                *watermark = id;
            }
            if !live || !self.capsule_eligible {
                continue;
            }
            let message = normalize_message(session, item);
            if message.text.is_empty() {
                continue;
            }
            if is_new {
                fresh.push(message);
            } else if let Some(existing) = self
                .entries
                .iter_mut()
                .find(|entry| entry.session == session && entry.id == id)
            {
                if existing.text != message.text || existing.kind != message.kind {
                    existing.kind = message.kind;
                    existing.text = message.text;
                    updated_active = true;
                }
            }
        }

        if fresh.is_empty() && !updated_active {
            return false;
        }

        for message in fresh {
            if let Some(existing) = self
                .entries
                .iter_mut()
                .find(|entry| entry.session == message.session && entry.id == message.id)
            {
                existing.kind = message.kind;
                existing.text = message.text;
            } else {
                self.entries.push(BubbleEntry {
                    session: message.session,
                    id: message.id,
                    kind: message.kind,
                    text: message.text,
                });
            }
        }

        let overflow = self.entries.len().saturating_sub(MAX_VISIBLE_BUBBLES);
        if overflow > 0 {
            self.entries.drain(..overflow);
        }

        self.phase = if self.speaking {
            BubblePhase::Showing { fade_at_ms: None }
        } else {
            let dwell = self.effective_dwell_ms();
            BubblePhase::Showing {
                fade_at_ms: Some(now_ms.saturating_add(dwell)),
            }
        };
        true
    }

    /// Advances timed transitions at `now_ms`. Returns `true` when state changed.
    pub fn advance(&mut self, now_ms: u64) -> bool {
        match self.phase {
            BubblePhase::Hidden | BubblePhase::Showing { fade_at_ms: None } => false,
            BubblePhase::Showing {
                fade_at_ms: Some(fade_at),
            } if now_ms >= fade_at => {
                self.phase = BubblePhase::FadingOut {
                    hide_at_ms: now_ms.saturating_add(self.timing.exit_ms),
                };
                true
            }
            BubblePhase::FadingOut { hide_at_ms } if now_ms >= hide_at_ms => {
                self.clear_visible();
                true
            }
            _ => false,
        }
    }

    fn effective_dwell_ms(&self) -> u64 {
        self.entries
            .iter()
            .map(|entry| self.timing.dwell_ms(entry.kind))
            .max()
            .unwrap_or(self.timing.progress_dwell_ms)
    }

    fn clear_visible(&mut self) {
        self.entries.clear();
        self.phase = BubblePhase::Hidden;
    }
}

/// Only compact, visible capsule states allow the standalone bubble.
#[must_use]
pub const fn is_capsule_eligible(visible: bool, mode: CapsuleState) -> bool {
    visible && matches!(mode, CapsuleState::Orb | CapsuleState::Collapsed)
}

/// Whether an incoming `user.message` frame from the local resident delivery
/// service is live (not a subscription replay snapshot and not an internal
/// voice-preview session).
#[must_use]
pub fn is_live_bubble_frame(session_id: &str, snapshot: bool) -> bool {
    !snapshot && !session_id.starts_with(VOICE_PREVIEW_SESSION_PREFIX)
}

fn normalize_message(session: &str, item: &UserMessageItem) -> Message {
    let mut message = Message::now(session, item);
    if message.kind == Kind::Attachment && message.text.is_empty() {
        message.text = FALLBACK_ARTIFACT_TITLE.into();
    }
    message
}

/// Collapses excessive whitespace/newlines and truncates gracefully at `max_chars`.
#[must_use]
pub fn format_bubble_text(raw: &str, max_chars: usize) -> SharedString {
    let mut compact = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut prev_newline = false;
    let mut prev_space = false;

    for ch in raw.trim().chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            if !prev_newline && !compact.is_empty() {
                compact.push('\n');
                prev_newline = true;
                prev_space = false;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !prev_newline && !compact.is_empty() {
                compact.push(' ');
                prev_space = true;
            }
            continue;
        }
        compact.push(ch);
        prev_newline = false;
        prev_space = false;
    }

    if max_chars == 0 {
        return SharedString::default();
    }
    if let Some((cut_byte, _)) = compact.char_indices().nth(max_chars) {
        let truncated = compact[..cut_byte].trim_end();
        format!("{truncated}…").into()
    } else {
        compact.into()
    }
}

/// Strips the capsule window's outer transparent shadow padding to recover the
/// visible Orb/Bar rectangle for crisp visual spacing.
#[must_use]
pub fn inset_visible_capsule_rect(outer: Bounds<Points>) -> Bounds<Points> {
    let pad = SHADOW_PAD as f32;
    if outer.size.width.0 > pad * 2.0 + 1.0 && outer.size.height.0 > pad * 2.0 + 1.0 {
        outer.inset(px(pad))
    } else {
        outer
    }
}

/// Selects the display that owns `anchor`, preferring `preferred_display`, then
/// largest overlap area, then containing center, then nearest distance.
#[must_use]
pub fn select_display<'a>(
    all: &'a [Display],
    anchor: Bounds<Points>,
    preferred: Option<DisplayId>,
) -> Option<&'a Display> {
    if all.is_empty() {
        return None;
    }
    if let Some(id) = preferred
        && let Some(found) = all.iter().find(|d| d.id == id)
    {
        return Some(found);
    }

    let overlap_area = |rect: Bounds<Points>| {
        let hit = anchor.intersect(&rect);
        hit.size.width.0 * hit.size.height.0
    };
    let area = |d: &Display| overlap_area(d.bounds).max(overlap_area(d.visible_bounds));
    if let Some(best) = all
        .iter()
        .max_by(|a, b| area(a).total_cmp(&area(b)))
        .filter(|d| area(d) > 0.0)
    {
        return Some(best);
    }

    let center = anchor.center();
    if let Some(containing) = all.iter().find(|d| d.bounds.contains(&center)) {
        return Some(containing);
    }

    all.iter().min_by(|a, b| {
        rect_distance_sq(a.visible_bounds, center)
            .total_cmp(&rect_distance_sq(b.visible_bounds, center))
    })
}

fn rect_distance_sq(rect: Bounds<Points>, p: Point<Points>) -> f32 {
    let dx = if p.x < rect.left() {
        (rect.left() - p.x).0
    } else if p.x > rect.right() {
        (p.x - rect.right()).0
    } else {
        0.0
    };
    let dy = if p.y < rect.top() {
        (rect.top() - p.y).0
    } else if p.y > rect.bottom() {
        (p.y - rect.bottom()).0
    } else {
        0.0
    };
    dx * dx + dy * dy
}

/// Computes the bubble overlay's screen-point frame anchored to `visible_anchor`
/// within `work_area` (`Display::visible_bounds`).
///
/// Placement rules:
/// - Vertical: prefer directly above the anchor; flip below when top room is
///   insufficient; on tiny screens pick the larger side and clamp strictly inside.
/// - Horizontal: align right edge and expand left when docked near or overflowing
///   the right edge; align left edge and expand right near the left edge; center
///   otherwise.
/// - Clamping: the entire outer overlay window (including shadow padding) is
///   strictly clamped inside `work_area`.
#[must_use]
pub fn compute_bubble_frame(
    visible_anchor: Bounds<Points>,
    work_area: Bounds<Points>,
    desired_card_height: f32,
    layout: BubbleLayout,
) -> BubblePlacement {
    let work_left = work_area.origin.x.0;
    let work_top = work_area.origin.y.0;
    let work_w = work_area.size.width.0.max(1.0);
    let work_h = work_area.size.height.0.max(1.0);
    let work_right = work_left + work_w;
    let work_bottom = work_top + work_h;

    let pad = layout.shadow_pad;
    let pad2 = pad * 2.0;

    // Fit card width to narrow screens while keeping outer window strictly inside `work_area`.
    let max_card_w = (work_w - pad2).max(1.0);
    let card_w = layout
        .card_width
        .min((work_w - layout.screen_margin * 2.0).max(layout.min_card_width))
        .min(max_card_w)
        .max(1.0);
    let outer_w = (card_w + pad2).min(work_w);

    let clamped_card_h = if desired_card_height.is_finite() {
        desired_card_height.clamp(layout.min_card_height, layout.max_card_height)
    } else {
        layout.min_card_height
    };
    let max_card_h = (work_h - pad2).max(1.0);
    let card_h = clamped_card_h.min(max_card_h).max(1.0);
    let outer_h = (card_h + pad2).min(work_h);

    let anchor_left = visible_anchor.origin.x.0;
    let anchor_top = visible_anchor.origin.y.0;
    let anchor_right = anchor_left + visible_anchor.size.width.0;
    let anchor_bottom = anchor_top + visible_anchor.size.height.0;
    let anchor_center_x = anchor_left + visible_anchor.size.width.0 * 0.5;

    // Vertical: prefer above, flip below when top room is insufficient.
    let space_above = anchor_top - (work_top + layout.screen_margin);
    let space_below = (work_bottom - layout.screen_margin) - anchor_bottom;
    let needed_v = card_h + layout.anchor_gap;
    let vertical = if space_above >= needed_v {
        VerticalPlacement::Above
    } else if space_below >= needed_v {
        VerticalPlacement::Below
    } else if space_above >= space_below {
        VerticalPlacement::Above
    } else {
        VerticalPlacement::Below
    };

    let raw_card_y = match vertical {
        VerticalPlacement::Above => anchor_top - layout.anchor_gap - card_h,
        VerticalPlacement::Below => anchor_bottom + layout.anchor_gap,
    };

    // Horizontal: smart right/left edge alignment, centered in the middle.
    let dist_left = anchor_left - work_left;
    let dist_right = work_right - anchor_right;
    let centered_x = anchor_center_x - card_w * 0.5;

    let (horizontal, raw_card_x) = if centered_x + card_w > work_right - layout.screen_margin
        || dist_right <= layout.edge_snap_threshold
    {
        if dist_left < dist_right && dist_left <= layout.edge_snap_threshold {
            (HorizontalAlign::Left, anchor_left)
        } else {
            (HorizontalAlign::Right, anchor_right - card_w)
        }
    } else if centered_x < work_left + layout.screen_margin
        || dist_left <= layout.edge_snap_threshold
    {
        (HorizontalAlign::Left, anchor_left)
    } else {
        (HorizontalAlign::Center, centered_x)
    };

    let raw_outer_x = raw_card_x - pad;
    let raw_outer_y = raw_card_y - pad;

    let max_outer_x = (work_right - outer_w).max(work_left);
    let max_outer_y = (work_bottom - outer_h).max(work_top);
    let outer_x = raw_outer_x.clamp(work_left, max_outer_x);
    let outer_y = raw_outer_y.clamp(work_top, max_outer_y);

    BubblePlacement {
        window_frame: Bounds::new(point(px(outer_x), px(outer_y)), size(px(outer_w), px(outer_h))),
        card_width: (outer_w - pad2).max(1.0),
        vertical,
        horizontal,
    }
}

/// Estimates initial card height in screen points from entries so the first frame
/// opens close to its laid-out size before `.on_layout` refines it.
#[must_use]
fn estimate_card_height(entries: &[BubbleEntry], layout: BubbleLayout) -> f32 {
    if entries.is_empty() {
        return layout.min_card_height;
    }
    let content_w = (layout.card_width - 28.0).max(120.0);
    let mut height = 22.0_f32; // vertical card padding (11 top + 11 bottom)
    for (idx, entry) in entries.iter().enumerate() {
        let is_primary = idx + 1 == entries.len();
        let (max_chars, max_lines, char_px, line_h) = if is_primary {
            (MAX_PRIMARY_CHARS, MAX_PRIMARY_LINES, 13.5_f32, 20.0_f32)
        } else {
            (MAX_SECONDARY_CHARS, MAX_SECONDARY_LINES, 12.0_f32, 17.5_f32)
        };
        let formatted = format_bubble_text(&entry.text, max_chars);
        let lines = estimate_wrapped_lines(&formatted, content_w, char_px).min(max_lines as usize);
        height += 18.0 + 4.0 + (lines as f32 * line_h);
        if idx > 0 {
            height += 17.0; // divider + gaps
        }
    }
    height.ceil().clamp(layout.min_card_height, layout.max_card_height)
}

fn estimate_wrapped_lines(text: &str, content_w: f32, em_px: f32) -> usize {
    let mut lines = 0usize;
    for paragraph in text.split('\n') {
        let mut width = 0.0_f32;
        for ch in paragraph.chars() {
            width += if ch.is_ascii() { em_px * 0.56 } else { em_px };
        }
        let para_lines = (width / content_w).ceil().max(1.0) as usize;
        lines += para_lines;
    }
    lines.max(1)
}

fn fallback_anchor(work: Bounds<Points>, mode: CapsuleState) -> Bounds<Points> {
    let (w, h) = match mode {
        CapsuleState::Orb => (ORB_VISIBLE_SIZE.0 as f32, ORB_VISIBLE_SIZE.1 as f32),
        _ => (
            COLLAPSED_VISIBLE_SIZE.0 as f32,
            COLLAPSED_VISIBLE_SIZE.1 as f32,
        ),
    };
    let (x, y) = match mode {
        CapsuleState::Orb => (
            work.origin.x.0 + work.size.width.0 - w - 14.0,
            work.origin.y.0 + 14.0,
        ),
        _ => (
            work.origin.x.0 + (work.size.width.0 - w) * 0.5,
            work.origin.y.0 + work.size.height.0 - h - 26.0,
        ),
    };
    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
}

fn resolve_placement(
    capsule_window: Option<WindowState>,
    capsule_mode: CapsuleState,
    all_displays: &[Display],
    desired_card_height: f32,
    layout: BubbleLayout,
) -> BubblePlacement {
    let fallback_work = all_displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| all_displays.first())
        .map(|d| d.visible_bounds)
        .unwrap_or_else(|| Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0))));

    let (visible_anchor, preferred_display) = match capsule_window {
        Some(state) if state.bounds.size.width.0 > 0.0 && state.bounds.size.height.0 > 0.0 => {
            (inset_visible_capsule_rect(state.bounds), state.display)
        }
        _ => (fallback_anchor(fallback_work, capsule_mode), None),
    };

    let work_area = select_display(all_displays, visible_anchor, preferred_display)
        .map(|d| d.visible_bounds)
        .unwrap_or(fallback_work);

    compute_bubble_frame(visible_anchor, work_area, desired_card_height, layout)
}

fn frame_changed(a: Bounds<Points>, b: Bounds<Points>) -> bool {
    (a.origin.x.0 - b.origin.x.0).abs() >= 0.5
        || (a.origin.y.0 - b.origin.y.0).abs() >= 0.5
        || (a.size.width.0 - b.size.width.0).abs() >= 0.5
        || (a.size.height.0 - b.size.height.0).abs() >= 0.5
}

/// Mounts the standalone click-through user-message bubble overlay into the app tree.
pub fn user_message_bubble(store: Store, windows: Windows) -> impl IntoElement {
    let origin = stored(Instant::now());
    let now_ms = move || -> u64 {
        origin.with(|started| started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
    };

    let initial = {
        let mut state = BubbleState::new(BubbleTiming::DEFAULT);
        store.capsule.with_untracked(|c| {
            state.on_capsule_state(c.visible, c.mode);
        });
        let speaking = store.daemon_speaking.get_untracked()
            || store.assistant.with_untracked(|a| {
                a.power == AssistantPowerState::On && a.phase == AssistantPhase::Speaking
            });
        state.speaking = speaking;
        // Seed any message window that already existed before mount so cold start never spams.
        store.messages.with_untracked(|existing| {
            if let Some(frame) = existing {
                state.seed_baseline(&frame.session_id, &frame.window.items);
            }
        });
        state
    };
    let bubble = signal(initial);

    // 1. Visibility & mode isolation (Orb/Collapsed only; Expanded/Hidden immediately hides).
    effect(move || {
        let (visible, mode) = store.capsule.with(|c| (c.visible, c.mode));
        bubble.update(|b| b.on_capsule_state(visible, mode));
    });

    // 2. Speaking sync: hold visible while either the local assistant or the
    //    resident daemon's TTS playback lease is speaking; resume dwell when done.
    let speaking = computed(move || {
        store.daemon_speaking.get()
            || store.assistant.with(|a| {
                a.power == AssistantPowerState::On && a.phase == AssistantPhase::Speaking
            })
    });
    effect(move || {
        let speaks = speaking.get();
        let now = now_ms();
        bubble.update(|b| b.on_speaking_changed(speaks, now));
    });

    // 3. Conversation reset clears stale bubbles only when the active desktop
    //    work session actually changes (ignoring no-op `resync` bumps).
    let conversation = store.conversation;
    let known_work_session = stored(
        store
            .app()
            .assistant_power
            .active_work_session_id()
            .map(|id| id.to_string()),
    );
    let first_conversation = stored(true);
    effect(move || {
        let _ = conversation.get();
        if first_conversation.replace(false) {
            return;
        }
        let next = store
            .app()
            .assistant_power
            .active_work_session_id()
            .map(|id| id.to_string());
        if known_work_session.with(|prev| *prev == next) {
            return;
        }
        known_work_session.replace(next);
        bubble.update(BubbleState::on_conversation_reset);
    });

    // 4. Consume the resident delivery service's `store.messages` stream.
    //    All live messages from the same local daemon (desktop Chat/SkyDive or
    //    independent CLI sessions such as `kikidive skydive connect`) pop while
    //    compact; subscription recovery snapshots and voice-preview sessions
    //    only advance the watermark.
    effect(move || {
        let Some(frame) = store.messages.get() else {
            return;
        };
        let live = is_live_bubble_frame(&frame.session_id, frame.snapshot);
        let now = now_ms();
        bubble.update(|b| {
            b.on_window(&frame.session_id, &frame.window.items, live, now);
        });
    });

    // 5. Single event-driven deadline timer (zero polling while hidden or speaking).
    let deadline = computed(move || bubble.with(BubbleState::next_deadline_ms));
    let timer_gen = stored(0_u64);
    effect(move || {
        let generation = timer_gen.with(|g| {
            *g = g.wrapping_add(1);
            *g
        });
        let Some(target_ms) = deadline.get() else {
            return;
        };
        let wait_ms = target_ms.saturating_sub(now_ms());
        spawn(async move {
            if wait_ms > 0 {
                timer(Duration::from_millis(wait_ms)).await;
            }
            if timer_gen.get() != generation {
                return;
            }
            let current = now_ms().max(target_ms);
            bubble.update(|b| {
                b.advance(current);
            });
        });
    });

    let open = computed(move || bubble.with(BubbleState::is_open));

    when(open, move || {
        let layout = BubbleLayout::DEFAULT;
        let initial_height = bubble.with_untracked(|b| estimate_card_height(&b.entries, layout));
        let initial_mode = store.capsule.with_untracked(|c| c.mode);
        let initial_capsule = windows.capsule_window_state.get_untracked();
        let initial_displays = untracked(displays);
        let initial_placement = resolve_placement(
            initial_capsule,
            initial_mode,
            &initial_displays,
            initial_height,
            layout,
        );

        overlay_window(
            store,
            OVERLAY_ID,
            initial_placement.window_frame,
            move || bubble_overlay_content(store, windows, bubble, speaking, initial_placement, layout),
        )
    })
}

fn bubble_overlay_content(
    store: Store,
    windows: Windows,
    bubble: Signal<BubbleState>,
    speaking: Memo<bool>,
    initial_placement: BubblePlacement,
    layout: BubbleLayout,
) -> impl IntoElement {
    let win = current_window();
    let measured_height = signal(None::<f32>);
    let last_frame = stored(initial_placement.window_frame);

    let entries = computed(move || bubble.with(|b| b.entries.clone()));
    let entries_sig = computed(move || {
        bubble.with(|b| {
            b.entries
                .iter()
                .map(|e| (e.session.clone(), e.id, e.text.len()))
                .collect::<Vec<_>>()
        })
    });
    effect(move || {
        let _ = entries_sig.get();
        // Let fresh content resize immediately via the estimate, then `.on_layout` refines it.
        measured_height.set(None);
    });

    let placement = computed(move || {
        let capsule_state = windows.capsule_window_state.get();
        let mode = store.capsule.with(|c| c.mode);
        let all_displays = displays();
        let estimated = bubble.with(|b| estimate_card_height(&b.entries, layout));
        let desired_h = measured_height.get().unwrap_or(estimated);
        resolve_placement(capsule_state, mode, &all_displays, desired_h, layout)
    });

    // Follow orb/bar drags, mode switches, monitor changes, and wrapped text height
    // in place via `set_bounds` without recreating the overlay window.
    effect(move || {
        let next = placement.get().window_frame;
        if frame_changed(last_frame.get(), next) {
            last_frame.replace(next);
            win.set_bounds(WindowFrame {
                x: Some(next.origin.x),
                y: Some(next.origin.y),
                width: Some(next.size.width),
                height: Some(next.size.height),
                animated: Some(false),
            });
        }
    });

    // Smooth enter / fade-out animation matching `overlays/key_hints.rs`.
    let still = store.still;
    let initial_shift = if still.get_untracked() {
        0.0
    } else {
        enter_shift(initial_placement.vertical, layout.travel_enter)
    };
    let opacity = animated_value(0.0_f32);
    let offset_y = animated_value(initial_shift);

    let fading = computed(move || bubble.with(BubbleState::is_fading_out));
    effect(move || {
        let is_fading = fading.get();
        let reduce = still.get();
        let vertical = placement.with_untracked(|p| p.vertical);
        let timing = bubble.with_untracked(|b| b.timing);
        if is_fading {
            let exit_shift = if reduce {
                0.0
            } else {
                exit_shift(vertical, layout.travel_exit)
            };
            offset_y.timing(exit_shift, timing.exit_ms as f32, Easing::EaseInOut);
            opacity.timing(0.0, timing.exit_ms as f32, Easing::EaseInOut);
        } else {
            let enter_ms = timing.enter_ms as f32;
            offset_y.timing(0.0, enter_ms, Easing::EaseOut);
            opacity.timing(1.0, enter_ms, Easing::Linear);
        }
    });

    let has_alert = computed(move || {
        bubble.with(|b| b.entries.iter().any(|entry| entry.kind == Kind::Alert))
    });

    view()
        .flex_1()
        .p(px(layout.shadow_pad))
        .font_family(theme::TEXT)
        .child(when(
            move || placement.with(|p| p.vertical == VerticalPlacement::Above),
            || view().flex_1(),
        ))
        .child(
            view()
                .w(move || px(placement.with(|p| p.card_width)))
                .flex_shrink_0()
                .max_h(px(layout.max_card_height))
                .rounded(px(14.0))
                .border_1()
                .border_color(move || if has_alert.get() { frame::STOP } else { frame::BORDER })
                .bg(frame::PAPER)
                .shadow_md()
                .px(px(14.0))
                .py(px(11.0))
                .gap(px(8.0))
                .accessibility_live_region(move || {
                    if has_alert.get() {
                        LiveRegion::Assertive
                    } else {
                        LiveRegion::Polite
                    }
                })
                .bind_opacity(&opacity)
                .bind_translate_y(&offset_y)
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds
                        .size
                        .height
                        .0
                        .ceil()
                        .clamp(layout.min_card_height, layout.max_card_height);
                    let changed = measured_height
                        .get_untracked()
                        .is_none_or(|prev| (prev - next_h).abs() >= 1.0);
                    if changed {
                        measured_height.set(Some(next_h));
                    }
                })
                .child(dynamic(move || {
                    let list = entries.get();
                    let speaks = speaking.get();
                    render_entries(&list, speaks)
                })),
        )
}

fn enter_shift(vertical: VerticalPlacement, amount: f32) -> f32 {
    match vertical {
        VerticalPlacement::Above => amount,
        VerticalPlacement::Below => -amount,
    }
}

fn exit_shift(vertical: VerticalPlacement, amount: f32) -> f32 {
    match vertical {
        VerticalPlacement::Above => -amount,
        VerticalPlacement::Below => amount,
    }
}

fn badge_meta(kind: Kind) -> (&'static str, AdaptiveColor, AdaptiveColor) {
    match kind {
        Kind::Progress => ("进度", frame::HOT, frame::HOT),
        Kind::Reply => ("回复", theme::OK, frame::INK),
        Kind::Alert => ("告警", frame::STOP, frame::STOP),
        Kind::Attachment => ("附件", frame::MUTED, frame::MUTED),
        Kind::Hint => ("提示", frame::MUTED, frame::MUTED),
    }
}

fn render_entries(entries: &[BubbleEntry], speaking: bool) -> View {
    let mut stack = view().gap(px(8.0));
    let total = entries.len();
    for (idx, entry) in entries.iter().enumerate() {
        let is_primary = idx + 1 == total;
        if idx > 0 {
            stack = stack.child(view().h(px(1.0)).bg(frame::LINE));
        }
        stack = stack.child(render_entry(entry, is_primary, is_primary && speaking));
    }
    stack
}

fn render_entry(entry: &BubbleEntry, is_primary: bool, show_speaking: bool) -> View {
    let (label, dot_color, label_color) = badge_meta(entry.kind);
    let max_chars = if is_primary {
        MAX_PRIMARY_CHARS
    } else {
        MAX_SECONDARY_CHARS
    };
    let max_lines = if is_primary {
        MAX_PRIMARY_LINES
    } else {
        MAX_SECONDARY_LINES
    };
    let body = format_bubble_text(&entry.text, max_chars);

    let mut header = view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            view()
                .size(px(6.0))
                .rounded_full()
                .flex_shrink_0()
                .bg(dot_color),
        )
        .child(
            text(label)
                .font_family(theme::TEXT)
                .number_of_lines(1)
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(label_color),
        );

    if show_speaking {
        header = header.child(view().flex_1()).child(
            view()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .px(px(7.0))
                .py(px(1.5))
                .rounded_full()
                .bg(frame::SOFT)
                .child(view().size(px(5.0)).rounded_full().bg(frame::HOT))
                .child(
                    text("播报中")
                        .font_family(theme::TEXT)
                        .number_of_lines(1)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(frame::MUTED),
                ),
        );
    }

    let body_text = text(body)
        .font_family(theme::TEXT)
        .number_of_lines(max_lines)
        .text_size(px(if is_primary { 13.5 } else { 12.0 }))
        .line_height(px(if is_primary { 20.0 } else { 17.5 }))
        .font_weight(if is_primary && entry.kind == Kind::Alert {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if is_primary { frame::INK } else { frame::MUTED });

    view().gap(px(4.0)).child(header).child(body_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u64, x: f32, y: f32, w: f32, h: f32, taskbar_h: f32, primary: bool, scale: f32) -> Display {
        let bounds = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
        let visible = Bounds::new(
            point(px(x), px(y)),
            size(px(w), px((h - taskbar_h).max(1.0))),
        );
        let mut d = Display::new(DisplayId(id), bounds, visible, primary);
        d.scale_factor = scale;
        d
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Points> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    fn assert_strictly_inside(outer: Bounds<Points>, work: Bounds<Points>) {
        assert!(
            outer.origin.x.0 >= work.origin.x.0 - 1e-3,
            "left {} < work_left {}",
            outer.origin.x.0,
            work.origin.x.0
        );
        assert!(
            outer.origin.y.0 >= work.origin.y.0 - 1e-3,
            "top {} < work_top {}",
            outer.origin.y.0,
            work.origin.y.0
        );
        assert!(
            outer.origin.x.0 + outer.size.width.0 <= work.origin.x.0 + work.size.width.0 + 1e-3,
            "right {} > work_right {}",
            outer.origin.x.0 + outer.size.width.0,
            work.origin.x.0 + work.size.width.0
        );
        assert!(
            outer.origin.y.0 + outer.size.height.0 <= work.origin.y.0 + work.size.height.0 + 1e-3,
            "bottom {} > work_bottom {}",
            outer.origin.y.0 + outer.size.height.0,
            work.origin.y.0 + work.size.height.0
        );
    }

    fn progress(id: u64, text: &str) -> UserMessageItem {
        UserMessageItem::Progress {
            id: id.to_string(),
            text: text.to_owned(),
        }
    }

    fn final_msg(id: u64, text: &str) -> UserMessageItem {
        UserMessageItem::Final {
            id: id.to_string(),
            text: text.to_owned(),
        }
    }

    fn alert(id: u64, text: &str) -> UserMessageItem {
        UserMessageItem::Alert {
            id: id.to_string(),
            text: text.to_owned(),
        }
    }

    fn artifact(id: u64, title: &str) -> UserMessageItem {
        UserMessageItem::Artifact {
            id: id.to_string(),
            title: title.to_owned(),
        }
    }

    // -------------------------------------------------------------------------
    // 1. Multi-monitor & four-corner edge anchoring geometry tests
    // -------------------------------------------------------------------------

    #[test]
    fn prefers_above_anchor_when_top_space_is_sufficient_and_centers_horizontally() {
        let layout = BubbleLayout::DEFAULT;
        let work = rect(0.0, 0.0, 1920.0, 1040.0);
        // Collapsed bar docked at bottom-center.
        let bar = rect(820.0, 970.0, 280.0, 44.0);
        let placed = compute_bubble_frame(bar, work, 92.0, layout);

        assert_eq!(placed.vertical, VerticalPlacement::Above);
        assert_eq!(placed.horizontal, HorizontalAlign::Center);
        assert_strictly_inside(placed.window_frame, work);

        // Card bottom sits `anchor_gap` above bar top.
        let card_bottom = placed.window_frame.origin.y.0 + placed.window_frame.size.height.0 - layout.shadow_pad;
        assert!((card_bottom - (bar.origin.y.0 - layout.anchor_gap)).abs() < 1e-3);

        // Card center aligns with bar center.
        let card_center = placed.window_frame.origin.x.0 + placed.window_frame.size.width.0 * 0.5;
        let bar_center = bar.origin.x.0 + bar.size.width.0 * 0.5;
        assert!((card_center - bar_center).abs() < 1e-3);
    }

    #[test]
    fn flips_below_when_orb_is_near_top_and_right_aligns_expanding_leftward() {
        let layout = BubbleLayout::DEFAULT;
        // 4K display at 150% DPI => 2560 x 1440 screen points (40pt taskbar).
        let work = rect(0.0, 0.0, 2560.0, 1400.0);
        // Default top-right docked Orb (52 x 52 visible).
        let orb = rect(2494.0, 14.0, 52.0, 52.0);
        let placed = compute_bubble_frame(orb, work, 96.0, layout);

        assert_eq!(placed.vertical, VerticalPlacement::Below);
        assert_eq!(placed.horizontal, HorizontalAlign::Right);
        assert_strictly_inside(placed.window_frame, work);

        // Card top sits `anchor_gap` below orb bottom.
        let card_top = placed.window_frame.origin.y.0 + layout.shadow_pad;
        assert!((card_top - (orb.origin.y.0 + orb.size.height.0 + layout.anchor_gap)).abs() < 1e-3);

        // Card right aligns with orb right and expands leftward.
        let card_right = placed.window_frame.origin.x.0 + placed.window_frame.size.width.0 - layout.shadow_pad;
        let orb_right = orb.origin.x.0 + orb.size.width.0;
        assert!((card_right - orb_right).abs() < 1e-3);
        assert!(placed.window_frame.origin.x.0 < orb.origin.x.0);
    }

    #[test]
    fn top_left_and_bottom_left_corners_left_align_expanding_rightward() {
        let layout = BubbleLayout::DEFAULT;
        // 4K display at 200% DPI => 1920 x 1080 screen points.
        let work = rect(0.0, 0.0, 1920.0, 1040.0);

        let top_left_orb = rect(14.0, 14.0, 52.0, 52.0);
        let tl = compute_bubble_frame(top_left_orb, work, 90.0, layout);
        assert_eq!(tl.vertical, VerticalPlacement::Below);
        assert_eq!(tl.horizontal, HorizontalAlign::Left);
        assert_strictly_inside(tl.window_frame, work);
        let tl_card_left = tl.window_frame.origin.x.0 + layout.shadow_pad;
        assert!((tl_card_left - top_left_orb.origin.x.0).abs() < 1e-3);

        let bottom_left_orb = rect(14.0, 960.0, 52.0, 52.0);
        let bl = compute_bubble_frame(bottom_left_orb, work, 90.0, layout);
        assert_eq!(bl.vertical, VerticalPlacement::Above);
        assert_eq!(bl.horizontal, HorizontalAlign::Left);
        assert_strictly_inside(bl.window_frame, work);
        let bl_card_left = bl.window_frame.origin.x.0 + layout.shadow_pad;
        assert!((bl_card_left - bottom_left_orb.origin.x.0).abs() < 1e-3);
    }

    #[test]
    fn multi_monitor_negative_origin_and_mixed_dpi_selects_owning_display_and_clamps() {
        let layout = BubbleLayout::DEFAULT;
        // Left secondary 4K @ 200% (1920x1080 points at negative x),
        // primary 4K @ 150% (2560x1440 points at x=0).
        let secondary = display(2, -1920.0, 0.0, 1920.0, 1080.0, 40.0, false, 2.0);
        let primary = display(1, 0.0, 0.0, 2560.0, 1440.0, 40.0, true, 1.5);
        let monitors = [primary.clone(), secondary.clone()];

        // Orb dragged flush to right edge of secondary display (bordering primary).
        let orb_outer = rect(-68.0, 880.0, 68.0, 68.0);
        let visible_orb = inset_visible_capsule_rect(orb_outer);
        assert_eq!(visible_orb, rect(-60.0, 888.0, 52.0, 52.0));

        let chosen = select_display(&monitors, visible_orb, None).expect("display");
        assert_eq!(chosen.id, DisplayId(2));

        let placed = compute_bubble_frame(visible_orb, chosen.visible_bounds, 110.0, layout);
        assert_eq!(placed.vertical, VerticalPlacement::Above);
        assert_eq!(placed.horizontal, HorizontalAlign::Right);
        // Must stay strictly inside secondary monitor (never bleed into x >= 0 primary monitor).
        assert_strictly_inside(placed.window_frame, secondary.visible_bounds);
    }

    #[test]
    fn oversized_card_and_tiny_work_area_still_clamp_strictly_within_visible_bounds() {
        let layout = BubbleLayout::DEFAULT;
        let tiny_work = rect(100.0, 50.0, 260.0, 140.0);
        let orb = rect(300.0, 60.0, 52.0, 52.0);

        let placed = compute_bubble_frame(orb, tiny_work, 900.0, layout);
        assert_strictly_inside(placed.window_frame, tiny_work);
        assert!(placed.window_frame.size.width.0 <= tiny_work.size.width.0);
        assert!(placed.window_frame.size.height.0 <= tiny_work.size.height.0);
    }

    // -------------------------------------------------------------------------
    // 2. State machine, cold-start baseline, speaking sync & fade-out tests
    // -------------------------------------------------------------------------

    #[test]
    fn cold_start_baseline_does_not_spam_but_first_live_message_pops_immediately() {
        let mut state = BubbleState::new(BubbleTiming::DEFAULT);
        state.on_capsule_state(true, CapsuleState::Orb);

        // Historical backfill from daemon snapshot while assistant is off (`live = false`).
        let history = [progress(1, "历史进度"), final_msg(2, "历史完成")];
        assert!(!state.on_window("old-session", &history, false, 100));
        assert!(!state.is_open());
        assert_eq!(state.phase, BubblePhase::Hidden);

        // Resumed session receives a genuinely new message alongside the old window.
        let resumed = [
            progress(1, "历史进度"),
            final_msg(2, "历史完成"),
            progress(3, "正在打开浏览器"),
        ];
        assert!(state.on_window("old-session", &resumed, true, 500));
        assert!(state.is_open());
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].id, 3);
        assert_eq!(state.entries[0].text.as_ref(), "正在打开浏览器");

        // Brand-new session's very first message pops immediately (never swallowed as baseline).
        state.on_conversation_reset();
        assert!(!state.is_open());
        assert!(state.on_window("new-session", &[progress(1, "已启动 SkyDive")], true, 900));
        assert!(state.is_open());
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].text.as_ref(), "已启动 SkyDive");
    }

    #[test]
    fn expanded_and_hidden_capsule_force_hide_and_suppress_stale_replay_on_fold() {
        let mut state = BubbleState::new(BubbleTiming::DEFAULT);
        state.on_capsule_state(true, CapsuleState::Collapsed);

        assert!(state.on_window("s1", &[progress(1, "步骤一")], true, 1_000));
        assert!(state.is_open());

        // Expanding task card immediately hides standalone bubble.
        state.on_capsule_state(true, CapsuleState::Expanded);
        assert!(!state.is_open());
        assert_eq!(state.phase, BubblePhase::Hidden);
        assert!(state.entries.is_empty());

        // Messages arriving while expanded are marked seen without popping.
        assert!(!state.on_window("s1", &[progress(1, "步骤一"), final_msg(2, "步骤二完成")], true, 2_000));
        assert!(!state.is_open());

        // Folding back to Orb must NOT replay id=2; only a newer id=3 pops.
        state.on_capsule_state(true, CapsuleState::Orb);
        assert!(!state.is_open());
        assert!(!state.on_window("s1", &[progress(1, "步骤一"), final_msg(2, "步骤二完成")], true, 2_500));
        assert!(!state.is_open());

        assert!(state.on_window("s1", &[final_msg(2, "步骤二完成"), alert(3, "需要确认")], true, 3_000));
        assert!(state.is_open());
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].kind, Kind::Alert);

        // Hiding capsule immediately hides bubble.
        state.on_capsule_state(false, CapsuleState::Orb);
        assert!(!state.is_open());
        assert_eq!(state.phase, BubblePhase::Hidden);
    }

    #[test]
    fn rapid_burst_caps_visible_entries_and_resets_dwell_timer() {
        let timing = BubbleTiming::DEFAULT;
        let mut state = BubbleState::new(timing);
        state.on_capsule_state(true, CapsuleState::Orb);

        assert!(state.on_window("s1", &[progress(1, "一")], true, 1_000));
        assert_eq!(state.next_deadline_ms(), Some(1_000 + timing.progress_dwell_ms));

        assert!(state.on_window("s1", &[progress(1, "一"), progress(2, "二")], true, 2_000));
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.next_deadline_ms(), Some(2_000 + timing.progress_dwell_ms));

        // Third message pushes out the oldest, keeping at most MAX_VISIBLE_BUBBLES (2),
        // and upgrades dwell to Final duration (6.0s).
        assert!(state.on_window(
            "s1",
            &[progress(1, "一"), progress(2, "二"), final_msg(3, "三")],
            true,
            3_000,
        ));
        assert_eq!(state.entries.len(), MAX_VISIBLE_BUBBLES);
        assert_eq!(state.entries[0].id, 2);
        assert_eq!(state.entries[1].id, 3);
        assert_eq!(state.next_deadline_ms(), Some(3_000 + timing.reply_dwell_ms));

        // Single burst of 4 new items still caps at 2 newest.
        assert!(state.on_window(
            "s1",
            &[
                progress(4, "四"),
                progress(5, "五"),
                artifact(6, "执行报告.md"),
                alert(7, "权限不足"),
            ],
            true,
            4_000,
        ));
        assert_eq!(state.entries.len(), MAX_VISIBLE_BUBBLES);
        assert_eq!(state.entries[0].id, 6);
        assert_eq!(state.entries[0].kind, Kind::Attachment);
        assert_eq!(state.entries[1].id, 7);
        assert_eq!(state.entries[1].kind, Kind::Alert);
        assert_eq!(state.next_deadline_ms(), Some(4_000 + timing.alert_dwell_ms));
    }

    #[test]
    fn speaking_holds_bubble_indefinitely_and_fades_cleanly_after_speech_ends() {
        let timing = BubbleTiming::DEFAULT;
        let mut state = BubbleState::new(timing);
        state.on_capsule_state(true, CapsuleState::Orb);
        state.on_speaking_changed(true, 1_000);

        // Message arrives while TTS is speaking: no fade deadline scheduled.
        assert!(state.on_window("s1", &[final_msg(1, "我已经帮你整理好表格了")], true, 1_200));
        assert_eq!(state.phase, BubblePhase::Showing { fade_at_ms: None });
        assert_eq!(state.next_deadline_ms(), None);

        // Even 30 seconds later, while still speaking, bubble does not fade.
        assert!(!state.advance(31_200));
        assert!(state.is_open());
        assert!(!state.is_fading_out());

        // Speaking finishes at t = 35_000 -> starts Final dwell (6_000 ms).
        state.on_speaking_changed(false, 35_000);
        assert_eq!(
            state.phase,
            BubblePhase::Showing {
                fade_at_ms: Some(35_000 + timing.reply_dwell_ms),
            }
        );

        // Before deadline: still showing.
        assert!(!state.advance(35_000 + timing.reply_dwell_ms - 1));
        assert!(!state.is_fading_out());

        // At dwell deadline: transitions to FadingOut.
        let fade_start = 35_000 + timing.reply_dwell_ms;
        assert!(state.advance(fade_start));
        assert!(state.is_open());
        assert!(state.is_fading_out());
        assert_eq!(state.next_deadline_ms(), Some(fade_start + timing.exit_ms));

        // If speaking resumes during fade-out, bubble recovers to Showing and holds.
        state.on_speaking_changed(true, fade_start + 80);
        assert_eq!(state.phase, BubblePhase::Showing { fade_at_ms: None });
        assert!(!state.is_fading_out());

        // Speaking ends again -> full dwell -> FadingOut -> Hidden (unmounted).
        state.on_speaking_changed(false, 50_000);
        let fade_again = 50_000 + timing.reply_dwell_ms;
        assert!(state.advance(fade_again));
        assert!(state.is_fading_out());
        assert!(state.advance(fade_again + timing.exit_ms));
        assert!(!state.is_open());
        assert_eq!(state.phase, BubblePhase::Hidden);
        assert!(state.entries.is_empty());
    }

    #[test]
    fn duplicate_replayed_window_after_dismissal_never_repops() {
        let timing = BubbleTiming::DEFAULT;
        let mut state = BubbleState::new(timing);
        state.on_capsule_state(true, CapsuleState::Orb);

        let window = [progress(1, "已打开设置页")];
        assert!(state.on_window("s1", &window, true, 1_000));
        assert!(state.advance(1_000 + timing.progress_dwell_ms));
        assert!(state.advance(1_000 + timing.progress_dwell_ms + timing.exit_ms));
        assert!(!state.is_open());

        // Reconnect replays the exact same window frame: must stay hidden.
        assert!(!state.on_window("s1", &window, true, 20_000));
        assert!(!state.is_open());
    }

    #[test]
    fn long_text_normalizes_blank_lines_and_truncates_with_ellipsis() {
        let messy = "  第一行   有很多空格\n\n\n第二行内容  ";
        assert_eq!(format_bubble_text(messy, 100).as_ref(), "第一行 有很多空格\n第二行内容");

        let long = "这是一段非常长的中文播报消息，用来测试悬浮球独立气泡在超过字数上限时能否按字符边界优雅截断。";
        let cut = format_bubble_text(long, 12);
        assert_eq!(cut.as_ref(), "这是一段非常长的中文播报…");
    }

    #[test]
    fn active_entry_in_place_update_and_empty_artifact_title_stay_clean() {
        let timing = BubbleTiming::DEFAULT;
        let mut state = BubbleState::new(timing);
        state.on_capsule_state(true, CapsuleState::Orb);

        assert!(state.on_window("s1", &[progress(1, "正在查找")], true, 1_000));
        assert_eq!(state.entries.len(), 1);
        assert!(state.on_window("s1", &[progress(1, "正在查找目标窗口")], true, 2_000));
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].text.as_ref(), "正在查找目标窗口");
        assert_eq!(state.next_deadline_ms(), Some(2_000 + timing.progress_dwell_ms));

        assert!(state.on_window("s1", &[progress(1, "正在查找目标窗口"), artifact(2, "   ")], true, 3_000));
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.entries[1].kind, Kind::Attachment);
        assert_eq!(state.entries[1].text.as_ref(), FALLBACK_ARTIFACT_TITLE);

        let layout = BubbleLayout::DEFAULT;
        let single_h = estimate_card_height(&state.entries[..1], layout);
        let double_h = estimate_card_height(&state.entries, layout);
        assert!(double_h > single_h);
        assert!(double_h <= layout.max_card_height);
    }

    #[test]
    fn independent_cli_live_frame_pops_while_voice_preview_and_snapshot_stay_suppressed() {
        let mut state = BubbleState::new(BubbleTiming::DEFAULT);
        state.on_capsule_state(true, CapsuleState::Orb);

        // Snapshot frames never pop even on a compact visible capsule.
        assert!(!is_live_bubble_frame("cli-skydive-42", true));
        assert!(!state.on_window(
            "cli-skydive-42",
            &[progress(1, "旧历史")],
            is_live_bubble_frame("cli-skydive-42", true),
            100,
        ));
        assert!(!state.is_open());

        // Voice-preview sessions never pop standalone bubbles.
        assert!(!is_live_bubble_frame("voice-preview-abc123", false));
        assert!(!state.on_window(
            "voice-preview-abc123",
            &[final_msg(1, "你好，我是你的语音助手")],
            is_live_bubble_frame("voice-preview-abc123", false),
            200,
        ));
        assert!(!state.is_open());

        // Independent CLI live session pops immediately when compact.
        assert!(is_live_bubble_frame("cli-skydive-42", false));
        assert!(state.on_window(
            "cli-skydive-42",
            &[progress(1, "旧历史"), final_msg(2, "已通过 CLI 完成任务")],
            is_live_bubble_frame("cli-skydive-42", false),
            300,
        ));
        assert!(state.is_open());
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].session, "cli-skydive-42");
        assert_eq!(state.entries[0].id, 2);

        // Empty-history independent CLI session pops on its very first message.
        assert!(state.on_window(
            "cli-fresh-99",
            &[artifact(1, "输出报告.md")],
            is_live_bubble_frame("cli-fresh-99", false),
            400,
        ));
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.entries[1].session, "cli-fresh-99");
        assert_eq!(state.entries[1].id, 1);
        assert_eq!(state.entries[1].kind, Kind::Attachment);
    }

    #[test]
    fn non_numeric_or_zero_ids_are_ignored_under_formal_session_id_contract() {
        let mut state = BubbleState::new(BubbleTiming::DEFAULT);
        state.on_capsule_state(true, CapsuleState::Collapsed);

        let malformed = [
            UserMessageItem::Progress {
                id: "0".to_owned(),
                text: "零 ID".to_owned(),
            },
            UserMessageItem::Final {
                id: "non-numeric".to_owned(),
                text: "非法 ID".to_owned(),
            },
        ];
        assert!(!state.on_window("s1", &malformed, true, 100));
        assert!(!state.is_open());
    }
}
