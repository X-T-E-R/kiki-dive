//! Dual-unit popup geometry, standardized modal stacks, ephemeral 1-row mode bar,
//! and collision-aware toast notifications.
//!
//! [`InteractionMode::Normal`] occupies **0 rows** (zero permanent bottom footer),
//! fast pickers/menus skip backdrop dimming, and copy feedback toasts shift around
//! active notification banners.

use std::fmt;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use unicode_width::UnicodeWidthStr;

use crate::synergy::tokens::ColorDepth;
use crate::tui::cells::truncate_end;
use crate::tui::theme::TuiTheme;

pub const MIN_POPUP_OUTER_WIDTH: u16 = 6;
pub const MIN_POPUP_OUTER_HEIGHT: u16 = 4;

/// Dual-unit popup dimension: cells (`120`) or viewport percent (`"80%"`, `1..=100`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PopupSize {
    Cells(u16),
    Percent(u8),
}

impl PopupSize {
    pub const fn cells(n: u16) -> Option<Self> {
        if n >= 1 { Some(Self::Cells(n)) } else { None }
    }

    pub const fn percent(p: u8) -> Option<Self> {
        if p >= 1 && p <= 100 {
            Some(Self::Percent(p))
        } else {
            None
        }
    }

    pub fn resolve(self, available: u16) -> u16 {
        match self {
            Self::Cells(n) => n.min(available),
            Self::Percent(p) => {
                let pct = u32::from(p.clamp(1, 100));
                ((u32::from(available) * pct + 50) / 100).min(u32::from(available)) as u16
            }
        }
    }
}

impl Serialize for PopupSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Cells(n) => serializer.serialize_u16(*n),
            Self::Percent(p) => serializer.serialize_str(&format!("{p}%")),
        }
    }
}

impl<'de> Deserialize<'de> for PopupSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = PopupSize;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("positive integer cells or percentage string like \"80%\"")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let n = u16::try_from(v).map_err(|_| E::custom("cells out of u16 range"))?;
                PopupSize::cells(n).ok_or_else(|| E::custom("cells must be >= 1"))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if v < 1 {
                    return Err(E::custom("cells must be >= 1"));
                }
                self.visit_u64(v as u64)
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let num = v
                    .trim()
                    .strip_suffix('%')
                    .ok_or_else(|| E::custom("missing '%'"))?;
                let pct: u8 = num.parse().map_err(|_| E::custom("invalid percentage"))?;
                PopupSize::percent(pct).ok_or_else(|| E::custom("percent must be 1..=100"))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Resolved outer, inner, content, and optional right scrollbar lane for a popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PopupGeometry {
    pub outer: Rect,
    pub inner: Rect,
    pub content: Rect,
    pub scrollbar: Option<Rect>,
}

/// Center a floating popup inside `surface` (default `50% × 50%`, outer min `6×4`,
/// 1-cell border subtracted, right scrollbar lane reserved when `inner.width > 4`).
pub fn resolve_popup_geometry(
    surface: Rect,
    width: Option<PopupSize>,
    height: Option<PopupSize>,
) -> Option<PopupGeometry> {
    if surface.width < MIN_POPUP_OUTER_WIDTH || surface.height < MIN_POPUP_OUTER_HEIGHT {
        return None;
    }
    let w = width
        .unwrap_or(PopupSize::Percent(50))
        .resolve(surface.width)
        .clamp(MIN_POPUP_OUTER_WIDTH, surface.width);
    let h = height
        .unwrap_or(PopupSize::Percent(50))
        .resolve(surface.height)
        .clamp(MIN_POPUP_OUTER_HEIGHT, surface.height);
    let outer = Rect::new(
        surface.x + (surface.width - w) / 2,
        surface.y + (surface.height - h) / 2,
        w,
        h,
    );
    let inner = Rect::new(outer.x + 1, outer.y + 1, outer.width - 2, outer.height - 2);
    let (content, scrollbar) = if inner.width > 4 {
        (
            Rect::new(inner.x, inner.y, inner.width - 1, inner.height),
            Some(Rect::new(inner.right() - 1, inner.y, 1, inner.height)),
        )
    } else {
        (inner, None)
    };
    Some(PopupGeometry {
        outer,
        inner,
        content,
        scrollbar,
    })
}

/// Centered modal rect enforcing 4-col horizontal & 2-row vertical outer margins (min `4×4`).
pub fn centered_popup_rect(surface: Rect, desired_width: u16, desired_height: u16) -> Option<Rect> {
    if surface.width < 4 || surface.height < 4 {
        return None;
    }
    let max_w = surface.width.saturating_sub(4).max(4).min(surface.width);
    let max_h = surface.height.saturating_sub(2).max(4).min(surface.height);
    let (w, h) = (
        desired_width.clamp(4, max_w),
        desired_height.clamp(4, max_h),
    );
    Some(Rect::new(
        surface.x + (surface.width - w) / 2,
        surface.y + (surface.height - h) / 2,
        w,
        h,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalStackSpec {
    pub header_height: u16,
    pub footer_height: u16,
    pub actions_height: u16,
    pub gap: u16,
}

impl Default for ModalStackSpec {
    fn default() -> Self {
        Self {
            header_height: 1,
            footer_height: 0,
            actions_height: 0,
            gap: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalStackAreas {
    pub header: Rect,
    pub header_text: Rect,
    pub content: Rect,
    pub footer: Option<Rect>,
    pub actions: Option<Rect>,
}

/// Partition `inner` into `Header / Content(Min(0)) / Footer? / Actions?` with uniform `gap`.
pub fn modal_stack_areas(inner: Rect, spec: ModalStackSpec) -> ModalStackAreas {
    let bottom = inner.bottom();
    let header_h = spec.header_height.min(inner.height);
    let header = Rect::new(inner.x, inner.y, inner.width, header_h);
    let header_text = Rect::new(
        header.x.saturating_add(1).min(header.right()),
        header.y,
        header.width.saturating_sub(2),
        header.height,
    );
    let mut top = inner.y.saturating_add(header_h);
    if header_h > 0 {
        top = top.saturating_add(spec.gap).min(bottom);
    }

    let mut tail = bottom;
    let take_tail = |h_want: u16, tail: &mut u16| -> Option<Rect> {
        if h_want == 0 || *tail <= top {
            return None;
        }
        let h = h_want.min(*tail - top);
        *tail -= h;
        let r = Rect::new(inner.x, *tail, inner.width, h);
        *tail = tail.saturating_sub(spec.gap).max(top);
        Some(r)
    };
    let actions = take_tail(spec.actions_height, &mut tail);
    let footer = take_tail(spec.footer_height, &mut tail);
    let content = Rect::new(inner.x, top, inner.width, tail.saturating_sub(top));
    ModalStackAreas {
        header,
        header_text,
        content,
        footer,
        actions,
    }
}

/// Floating overlay classification governing backdrop dimming (`BlockingModal` only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OverlayKind {
    BlockingModal,
    Navigator,
    ContextMenu,
    GlobalMenu,
    PopupPane,
}

impl OverlayKind {
    pub const fn dims_backdrop(self) -> bool {
        matches!(self, Self::BlockingModal)
    }
}

/// Apply `Modifier::DIM` across `area` only when `kind.dims_backdrop()` is true.
pub fn apply_backdrop_dim(kind: OverlayKind, area: Rect, buf: &mut Buffer) -> bool {
    if !kind.dims_backdrop() {
        return false;
    }
    let clipped = area.intersection(*buf.area());
    for y in clipped.y..clipped.bottom() {
        for x in clipped.x..clipped.right() {
            buf[(x, y)].modifier.insert(Modifier::DIM);
        }
    }
    true
}

/// Active interaction mode controlling the ephemeral 1-row mode bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InteractionMode {
    /// Normal Chat/Terminal: renders **0 rows** (no permanent bottom footer).
    #[default]
    Normal,
    Navigate {
        update_ready: bool,
    },
    Resize,
    Copy {
        search: Option<String>,
        matches: Option<(usize, usize)>,
    },
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeBarHint {
    pub key: &'static str,
    pub label: &'static str,
}

const NAV_HINTS: &[ModeBarHint] = &[
    ModeBarHint {
        key: "hjkl",
        label: "focus",
    },
    ModeBarHint {
        key: "s/v",
        label: "split",
    },
    ModeBarHint {
        key: "r",
        label: "resize",
    },
    ModeBarHint {
        key: "c",
        label: "copy",
    },
    ModeBarHint {
        key: "esc",
        label: "done",
    },
];
const RESIZE_HINTS: &[ModeBarHint] = &[
    ModeBarHint {
        key: "hjkl",
        label: "size",
    },
    ModeBarHint {
        key: "=",
        label: "balance",
    },
    ModeBarHint {
        key: "esc",
        label: "done",
    },
];
const COPY_HINTS: &[ModeBarHint] = &[
    ModeBarHint {
        key: "hjkl",
        label: "move",
    },
    ModeBarHint {
        key: "v",
        label: "select",
    },
    ModeBarHint {
        key: "y",
        label: "yank",
    },
    ModeBarHint {
        key: "/",
        label: "search",
    },
    ModeBarHint {
        key: "esc",
        label: "done",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeBarSpec {
    pub pill: &'static str,
    pub use_resize_accent: bool,
    pub is_error: bool,
    pub hints: &'static [ModeBarHint],
    pub detail: Option<String>,
    pub right_note: Option<&'static str>,
}

/// Build the ephemeral mode bar projection (`None` in [`InteractionMode::Normal`]).
pub fn mode_bar_spec(mode: &InteractionMode) -> Option<ModeBarSpec> {
    match mode {
        InteractionMode::Normal => None,
        InteractionMode::Navigate { update_ready } => Some(ModeBarSpec {
            pill: " NAVIGATE ",
            use_resize_accent: false,
            is_error: false,
            hints: NAV_HINTS,
            detail: None,
            right_note: (*update_ready).then_some("update ready"),
        }),
        InteractionMode::Resize => Some(ModeBarSpec {
            pill: " RESIZE ",
            use_resize_accent: true,
            is_error: false,
            hints: RESIZE_HINTS,
            detail: None,
            right_note: None,
        }),
        InteractionMode::Copy { search, matches } => Some(ModeBarSpec {
            pill: " COPY ",
            use_resize_accent: false,
            is_error: false,
            hints: COPY_HINTS,
            detail: match (search.as_deref(), *matches) {
                (Some(q), Some((cur, total))) => Some(format!("/{q} ({cur}/{total})")),
                (Some(q), None) => Some(format!("/{q}")),
                (None, Some((cur, total))) => Some(format!("{cur}/{total}")),
                (None, None) => None,
            },
            right_note: None,
        }),
        InteractionMode::Error(msg) => Some(ModeBarSpec {
            pill: " ERROR ",
            use_resize_accent: false,
            is_error: true,
            hints: &[],
            detail: Some(msg.clone()),
            right_note: None,
        }),
    }
}

/// Render the ephemeral 1-row mode bar on the bottom row of `area` (`None` in `Normal`).
pub fn render_mode_bar(
    mode: &InteractionMode,
    area: Rect,
    theme: &TuiTheme,
    buf: &mut Buffer,
) -> Option<Rect> {
    let spec = mode_bar_spec(mode)?;
    let clipped = area.intersection(*buf.area());
    if clipped.width == 0 || clipped.height == 0 {
        return None;
    }
    let bar = Rect::new(clipped.x, clipped.bottom() - 1, clipped.width, 1);
    let bg_style = if theme.depth() == ColorDepth::Mono {
        Style::default()
    } else {
        Style::default().bg(theme.canvas_bg())
    };
    for x in bar.x..bar.right() {
        buf[(x, bar.y)].set_symbol(" ").set_style(bg_style);
    }

    let pill_style = if theme.depth() == ColorDepth::Mono {
        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else if spec.is_error {
        let err = theme.tokens().error;
        Style::default()
            .fg(theme.fill_foreground_for(err))
            .bg(theme.resolve_color(err))
            .add_modifier(Modifier::BOLD)
    } else {
        let bg = if spec.use_resize_accent {
            theme.resize_accent_color()
        } else {
            theme.focus_accent_color()
        };
        Style::default()
            .fg(theme.accent_foreground())
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    };
    let key_style = Style::default()
        .fg(theme.focus_accent_color())
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(theme.overlay0_color());

    let mut cursor = bar.x;
    let right_limit = spec.right_note.map_or(bar.right(), |note| {
        let nw = note.width() as u16;
        if bar.width > nw + 16 {
            let nx = bar.right() - nw;
            buf.set_stringn(nx, bar.y, note, usize::from(nw), label_style);
            nx.saturating_sub(1)
        } else {
            bar.right()
        }
    });

    let pill_w = (spec.pill.width() as u16).min(right_limit.saturating_sub(cursor));
    buf.set_stringn(cursor, bar.y, spec.pill, usize::from(pill_w), pill_style);
    cursor = cursor.saturating_add(pill_w + 1);

    if let Some(detail) = spec.detail.as_deref() {
        let avail = usize::from(right_limit.saturating_sub(cursor));
        if avail > 0 {
            let text = truncate_end(detail, avail);
            let style = if spec.is_error {
                theme.error_style()
            } else {
                Style::default().fg(theme.adaptive().text_fg)
            };
            let w = text.width() as u16;
            buf.set_stringn(cursor, bar.y, text, avail, style);
            cursor = cursor.saturating_add(w + 2);
        }
    }

    for hint in spec.hints {
        let pair_w = hint.key.width() + 1 + hint.label.width();
        let avail = usize::from(right_limit.saturating_sub(cursor));
        if avail < pair_w {
            break;
        }
        buf.set_stringn(cursor, bar.y, hint.key, avail, key_style);
        cursor = cursor.saturating_add(hint.key.width() as u16 + 1);
        buf.set_stringn(
            cursor,
            bar.y,
            hint.label,
            usize::from(right_limit.saturating_sub(cursor)),
            label_style,
        );
        cursor = cursor.saturating_add(hint.label.width() as u16 + 2);
    }
    Some(bar)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ToastAnchor {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    #[default]
    BottomRight,
}

impl ToastAnchor {
    pub const fn is_bottom(self) -> bool {
        matches!(
            self,
            Self::BottomLeft | Self::BottomCenter | Self::BottomRight
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ToastTone {
    #[default]
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub message: String,
    pub tone: ToastTone,
    pub anchor: ToastAnchor,
    pub bordered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedToast {
    pub item: ToastItem,
    pub rect: Rect,
}

pub const fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.width > 0
        && a.height > 0
        && b.width > 0
        && b.height > 0
        && a.x < b.x.saturating_add(b.width)
        && b.x < a.x.saturating_add(a.width)
        && a.y < b.y.saturating_add(b.height)
        && b.y < a.y.saturating_add(a.height)
}

/// Vertical offset preventing a copy feedback toast from colliding with an active notification.
pub const fn copy_feedback_offset_for_toast(copy_rect: Rect, notification_rect: Rect) -> u16 {
    if rects_overlap(copy_rect, notification_rect) {
        notification_rect.height
    } else {
        0
    }
}

pub fn toast_rect(
    surface: Rect,
    message: &str,
    anchor: ToastAnchor,
    bordered: bool,
    vertical_offset: u16,
) -> Option<Rect> {
    let (min_h, min_w, pad): (u16, u16, u16) = if bordered { (3, 6, 6) } else { (1, 4, 4) };
    if surface.width < min_w || surface.height < min_h.saturating_add(vertical_offset) {
        return None;
    }
    let max_w = surface.width.saturating_sub(2).max(min_w);
    let w = (message.width() as u16)
        .saturating_add(pad)
        .clamp(min_w, max_w);
    let x = match anchor {
        ToastAnchor::TopLeft | ToastAnchor::BottomLeft => surface.x.saturating_add(1),
        ToastAnchor::TopCenter | ToastAnchor::BottomCenter => surface.x + (surface.width - w) / 2,
        ToastAnchor::TopRight | ToastAnchor::BottomRight => {
            surface.right().saturating_sub(w + 1).max(surface.x)
        }
    };
    let y = if anchor.is_bottom() {
        surface
            .bottom()
            .saturating_sub(min_h + vertical_offset)
            .max(surface.y)
    } else {
        surface.y.saturating_add(vertical_offset)
    };
    (y.saturating_add(min_h) <= surface.bottom()).then_some(Rect::new(x, y, w, min_h))
}

/// Collision-aware toast stack separating notifications and copy feedback banners.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToastStack {
    notifications: Vec<ToastItem>,
    copy_feedback: Option<ToastItem>,
}

impl ToastStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_notification(&mut self, item: ToastItem) {
        self.notifications.push(item);
    }

    pub fn upsert_notification(&mut self, item: ToastItem) {
        if let Some(slot) = self.notifications.iter_mut().find(|n| n.id == item.id) {
            *slot = item;
        } else {
            self.notifications.push(item);
        }
    }

    pub fn remove_notification(&mut self, id: u64) -> bool {
        let before = self.notifications.len();
        self.notifications.retain(|n| n.id != id);
        self.notifications.len() != before
    }

    pub fn notifications(&self) -> &[ToastItem] {
        &self.notifications
    }

    pub fn set_copy_feedback(&mut self, item: Option<ToastItem>) {
        self.copy_feedback = item;
    }

    pub fn is_empty(&self) -> bool {
        self.notifications.is_empty() && self.copy_feedback.is_none()
    }

    pub fn layout(&self, surface: Rect) -> Vec<PlacedToast> {
        let mut placed = Vec::new();
        for item in &self.notifications {
            if let Some(rect) = place_toast(surface, item, &placed) {
                placed.push(PlacedToast {
                    item: item.clone(),
                    rect,
                });
            }
        }
        if let Some(copy) = &self.copy_feedback
            && let Some(rect) = place_toast(surface, copy, &placed)
        {
            placed.push(PlacedToast {
                item: copy.clone(),
                rect,
            });
        }
        placed
    }

    pub fn render(&self, surface: Rect, theme: &TuiTheme, buf: &mut Buffer) -> Vec<PlacedToast> {
        let placed = self.layout(surface);
        let clip = *buf.area();
        for entry in &placed {
            let rect = entry.rect.intersection(clip);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let accent = match entry.item.tone {
                ToastTone::Success => theme.tokens().ok,
                ToastTone::Warn => theme.tokens().warn,
                ToastTone::Error => theme.tokens().error,
                ToastTone::Info => theme.tokens().info,
            };
            if entry.item.bordered && rect.height >= 3 && rect.width >= 6 {
                draw_bordered_toast(rect, &entry.item.message, accent, theme, buf);
            } else {
                let style = if theme.depth() == ColorDepth::Mono {
                    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(theme.fill_foreground_for(accent))
                        .bg(theme.resolve_color(accent))
                        .add_modifier(Modifier::BOLD)
                };
                for x in rect.x..rect.right() {
                    buf[(x, rect.y)].set_symbol(" ").set_style(style);
                }
                let avail = usize::from(rect.width.saturating_sub(2));
                buf.set_stringn(
                    rect.x + 1,
                    rect.y,
                    truncate_end(&entry.item.message, avail),
                    avail,
                    style,
                );
            }
        }
        placed
    }
}

fn place_toast(surface: Rect, item: &ToastItem, placed: &[PlacedToast]) -> Option<Rect> {
    let mut offset = 0u16;
    for _ in 0..=placed.len() {
        let candidate = toast_rect(surface, &item.message, item.anchor, item.bordered, offset)?;
        if let Some(hit) = placed.iter().find(|p| rects_overlap(candidate, p.rect)) {
            offset = offset.saturating_add(copy_feedback_offset_for_toast(candidate, hit.rect));
        } else {
            return Some(candidate);
        }
    }
    None
}

fn draw_bordered_toast(
    rect: Rect,
    message: &str,
    accent: crate::synergy::tokens::Rgb,
    theme: &TuiTheme,
    buf: &mut Buffer,
) {
    let border_style = Style::default().fg(theme.resolve_color(accent));
    let fill_style = if theme.depth() == ColorDepth::Mono {
        Style::default()
    } else {
        Style::default()
            .fg(theme.adaptive().text_fg)
            .bg(theme.resolve_color(theme.tokens().bg_elevated))
    };
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            buf[(x, y)].set_symbol(" ").set_style(fill_style);
        }
    }
    let (tl, tr, bl, br, h, v) = if theme.depth() == ColorDepth::Mono {
        ("+", "+", "+", "+", "-", "|")
    } else {
        ("┌", "┐", "└", "┘", "─", "│")
    };
    for x in rect.x..rect.right() {
        buf[(x, rect.y)].set_symbol(h).set_style(border_style);
        buf[(x, rect.bottom() - 1)]
            .set_symbol(h)
            .set_style(border_style);
    }
    for y in rect.y..rect.bottom() {
        buf[(rect.x, y)].set_symbol(v).set_style(border_style);
        buf[(rect.right() - 1, y)]
            .set_symbol(v)
            .set_style(border_style);
    }
    buf[(rect.x, rect.y)].set_symbol(tl);
    buf[(rect.right() - 1, rect.y)].set_symbol(tr);
    buf[(rect.x, rect.bottom() - 1)].set_symbol(bl);
    buf[(rect.right() - 1, rect.bottom() - 1)].set_symbol(br);
    let avail = usize::from(rect.width.saturating_sub(4));
    let label = format!("● {}", truncate_end(message, avail.saturating_sub(2)));
    buf.set_stringn(
        rect.x + 2,
        rect.y + 1,
        label,
        avail,
        fill_style.add_modifier(Modifier::BOLD),
    );
}

/// Render right-aligned diagnostic warning lines in bold `fill_foreground()` on `warn` bg.
pub fn render_diagnostic_banner(
    lines: &[&str],
    area: Rect,
    theme: &TuiTheme,
    buf: &mut Buffer,
) -> u16 {
    let clipped = area.intersection(*buf.area());
    if clipped.width == 0 || clipped.height == 0 {
        return 0;
    }
    let style = if theme.depth() == ColorDepth::Mono {
        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme.fill_foreground())
            .bg(theme.resolve_color(theme.tokens().warn))
            .add_modifier(Modifier::BOLD)
    };
    let mut drawn = 0u16;
    for line in lines.iter().copied().filter(|l| !l.trim().is_empty()) {
        if drawn >= clipped.height || clipped.width <= 2 {
            break;
        }
        let label = format!(
            " {} ",
            truncate_end(line.trim(), usize::from(clipped.width - 2))
        );
        let w = (label.width() as u16).min(clipped.width);
        buf.set_stringn(
            clipped.right() - w,
            clipped.y + drawn,
            label,
            usize::from(w),
            style,
        );
        drawn += 1;
    }
    drawn
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::ThemeMode;

    #[test]
    fn popup_size_serde_and_geometry_enforce_bounds_and_scrollbar_lane() {
        let pct: PopupSize = serde_json::from_str("\"80%\"").unwrap();
        assert_eq!(pct, PopupSize::Percent(80));
        assert_eq!(serde_json::to_string(&pct).unwrap(), "\"80%\"");
        let cells: PopupSize = serde_json::from_str("120").unwrap();
        assert_eq!(
            (cells, serde_json::to_string(&cells).unwrap()),
            (PopupSize::Cells(120), "120".into())
        );
        for bad in ["\"0%\"", "\"101%\"", "0", "\"80\""] {
            assert!(serde_json::from_str::<PopupSize>(bad).is_err());
        }
        assert_eq!(
            resolve_popup_geometry(Rect::new(0, 0, 5, 4), None, None),
            None
        );
        assert_eq!(
            resolve_popup_geometry(Rect::new(0, 0, 6, 3), None, None),
            None
        );

        let g = resolve_popup_geometry(Rect::new(0, 0, 100, 40), None, None).unwrap();
        assert_eq!(g.outer, Rect::new(25, 10, 50, 20));
        assert_eq!(g.inner, Rect::new(26, 11, 48, 18));
        assert_eq!(g.content, Rect::new(26, 11, 47, 18));
        assert_eq!(g.scrollbar, Some(Rect::new(73, 11, 1, 18)));

        let tiny = resolve_popup_geometry(
            Rect::new(0, 0, 20, 10),
            PopupSize::cells(6),
            PopupSize::cells(4),
        )
        .unwrap();
        assert_eq!(
            (tiny.outer, tiny.inner, tiny.scrollbar),
            (Rect::new(7, 3, 6, 4), Rect::new(8, 4, 4, 2), None)
        );
    }

    #[test]
    fn centered_modal_stack_and_backdrop_dim_discipline() {
        assert_eq!(
            centered_popup_rect(Rect::new(0, 0, 80, 24), 100, 30),
            Some(Rect::new(2, 1, 76, 22))
        );
        assert_eq!(centered_popup_rect(Rect::new(0, 0, 3, 10), 10, 10), None);

        let stack = modal_stack_areas(
            Rect::new(3, 2, 74, 20),
            ModalStackSpec {
                header_height: 1,
                footer_height: 1,
                actions_height: 1,
                gap: 1,
            },
        );
        assert_eq!(stack.header, Rect::new(3, 2, 74, 1));
        assert_eq!(stack.header_text, Rect::new(4, 2, 72, 1));
        assert_eq!(stack.content, Rect::new(3, 4, 74, 14));
        assert_eq!(stack.footer, Some(Rect::new(3, 19, 74, 1)));
        assert_eq!(stack.actions, Some(Rect::new(3, 21, 74, 1)));

        let r = Rect::new(0, 0, 10, 4);
        let mut buf = Buffer::empty(r);
        assert!(!apply_backdrop_dim(OverlayKind::Navigator, r, &mut buf));
        assert!(!apply_backdrop_dim(OverlayKind::ContextMenu, r, &mut buf));
        assert!(!buf[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(apply_backdrop_dim(OverlayKind::BlockingModal, r, &mut buf));
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn ephemeral_mode_bar_is_none_in_normal_and_renders_for_active_modes() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);

        assert_eq!(mode_bar_spec(&InteractionMode::Normal), None);
        assert_eq!(
            render_mode_bar(&InteractionMode::Normal, area, &theme, &mut buf),
            None
        );
        assert_eq!(buf[(0, 23)].symbol(), " ");

        let nav_rect = render_mode_bar(
            &InteractionMode::Navigate { update_ready: true },
            area,
            &theme,
            &mut buf,
        )
        .unwrap();
        assert_eq!(nav_rect, Rect::new(0, 23, 80, 1));
        let row: String = (0..80).map(|x| buf[(x, 23)].symbol()).collect();
        assert!(row.contains("NAVIGATE") && row.contains("update ready"));

        render_mode_bar(&InteractionMode::Resize, area, &theme, &mut buf).unwrap();
        assert_eq!(buf[(1, 23)].bg, theme.resize_accent_color());

        render_mode_bar(
            &InteractionMode::Copy {
                search: Some("panic".into()),
                matches: Some((2, 7)),
            },
            area,
            &theme,
            &mut buf,
        )
        .unwrap();
        let copy_row: String = (0..80).map(|x| buf[(x, 23)].symbol()).collect();
        assert!(copy_row.contains("COPY") && copy_row.contains("/panic (2/7)"));

        render_mode_bar(
            &InteractionMode::Error("ssh host unreachable".into()),
            area,
            &theme,
            &mut buf,
        )
        .unwrap();
        let err_row: String = (0..80).map(|x| buf[(x, 23)].symbol()).collect();
        assert!(err_row.contains("ERROR") && err_row.contains("ssh host unreachable"));
    }

    #[test]
    fn toast_stack_prevents_copy_feedback_from_overlapping_notifications() {
        let surface = Rect::new(0, 0, 80, 24);
        let mut stack = ToastStack::new();
        stack.push_notification(ToastItem {
            id: 1,
            message: "Remote host reconnected".into(),
            tone: ToastTone::Info,
            anchor: ToastAnchor::BottomRight,
            bordered: true,
        });
        stack.set_copy_feedback(Some(ToastItem {
            id: 2,
            message: "Copied 4 lines".into(),
            tone: ToastTone::Success,
            anchor: ToastAnchor::BottomRight,
            bordered: true,
        }));

        let base_copy =
            toast_rect(surface, "Copied 4 lines", ToastAnchor::BottomRight, true, 0).unwrap();
        let base_notif = toast_rect(
            surface,
            "Remote host reconnected",
            ToastAnchor::BottomRight,
            true,
            0,
        )
        .unwrap();
        assert_eq!(
            copy_feedback_offset_for_toast(base_copy, base_notif),
            base_notif.height
        );

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut buf = Buffer::empty(surface);
        let placed = stack.render(surface, &theme, &mut buf);
        assert_eq!(placed.len(), 2);
        assert!(!rects_overlap(placed[0].rect, placed[1].rect));
        assert_eq!(placed[1].rect.bottom(), placed[0].rect.y);

        let light = TuiTheme::new(ThemeMode::Light, ColorDepth::TrueColor);
        let mut diag_buf = Buffer::empty(Rect::new(0, 0, 50, 4));
        assert_eq!(
            render_diagnostic_banner(
                &["invalid config key", ""],
                Rect::new(0, 0, 50, 4),
                &light,
                &mut diag_buf
            ),
            1
        );
        assert_eq!(diag_buf[(48, 0)].fg, light.fill_foreground());
    }
}
