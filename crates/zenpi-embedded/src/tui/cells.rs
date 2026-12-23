//! Shared `LineCell` single-line pane border lattice and slim right-edge scrollbar.
//!
//! Composes tiled pane dividers into a single sparse `(x, y) -> LineCell` lattice
//! (`┼ ┤ ├ ┴ ┬ │ ─ ┌ ┐ └ ┘`, ASCII `+ - |` fallback), renders lone panes borderless
//! under [`PaneBordersConfig::Auto`], and renders a slim 1-column scrollbar (`▕`/`▐`)
//! with a stable primary-screen gutter reclaimed on alt-screen (`?1049h`).

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

use crate::synergy::tokens::ColorDepth;
use crate::tui::theme::TuiTheme;

pub const SCROLLBAR_TRACK_GLYPH: &str = "▕";
pub const SCROLLBAR_THUMB_FOCUSED_GLYPH: &str = "▐";
pub const SCROLLBAR_THUMB_UNFOCUSED_GLYPH: &str = "▕";

/// Policy governing when tiled panes draw box borders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneBordersConfig {
    /// Hide borders for a lone pane (`pane_count <= 1`); draw shared dividers for 2+.
    #[default]
    Auto,
    /// Always draw borders when at least one pane is visible.
    Always,
    /// Never draw borders.
    Off,
}

impl PaneBordersConfig {
    pub const fn shows_borders(self, pane_count: usize) -> bool {
        match self {
            Self::Auto => pane_count > 1,
            Self::Always => pane_count > 0,
            Self::Off => false,
        }
    }
}

/// 4-way connectivity mask for one cell in the shared border lattice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineCell {
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
}

impl LineCell {
    pub const fn is_empty(self) -> bool {
        !(self.up || self.down || self.left || self.right)
    }

    pub fn merge(&mut self, other: Self) {
        self.up |= other.up;
        self.down |= other.down;
        self.left |= other.left;
        self.right |= other.right;
    }

    /// Resolve exact single-line Unicode box glyph (or ASCII `+ - |` when `!unicode`).
    pub const fn glyph(self, unicode: bool) -> &'static str {
        if !unicode {
            return match (self.up || self.down, self.left || self.right) {
                (false, false) => " ",
                (true, false) => "|",
                (false, true) => "-",
                (true, true) => "+",
            };
        }
        match (self.up, self.down, self.left, self.right) {
            (true, true, true, true) => "┼",
            (true, true, true, false) => "┤",
            (true, true, false, true) => "├",
            (true, false, true, true) => "┴",
            (false, true, true, true) => "┬",
            (true, true, false, false)
            | (true, false, false, false)
            | (false, true, false, false) => "│",
            (false, false, true, true)
            | (false, false, true, false)
            | (false, false, false, true) => "─",
            (false, true, false, true) => "┌",
            (false, true, true, false) => "┐",
            (true, false, false, true) => "└",
            (true, false, true, false) => "┘",
            (false, false, false, false) => " ",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneBorderItem {
    pub rect: Rect,
    pub focused: bool,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneBorderStyle {
    pub config: PaneBordersConfig,
    pub outer_borders: bool,
    pub pane_gaps: bool,
    pub unicode: bool,
}

impl Default for PaneBorderStyle {
    fn default() -> Self {
        Self {
            config: PaneBordersConfig::Auto,
            outer_borders: true,
            pane_gaps: false,
            unicode: true,
        }
    }
}

/// Truncate `text` to at most `max_width` Unicode display columns, appending `…`.
pub fn truncate_end(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>() <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > max_width - 1 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn overlaps(a0: u16, a1: u16, b0: u16, b1: u16) -> bool {
    a0 < b1 && b0 < a1
}

fn has_right_neighbor(rect: Rect, panes: &[PaneBorderItem]) -> bool {
    panes.iter().any(|o| {
        o.rect != rect
            && o.rect.x == rect.right()
            && overlaps(rect.y, rect.bottom(), o.rect.y, o.rect.bottom())
    })
}

fn has_bottom_neighbor(rect: Rect, panes: &[PaneBorderItem]) -> bool {
    panes.iter().any(|o| {
        o.rect != rect
            && o.rect.y == rect.bottom()
            && overlaps(rect.x, rect.right(), o.rect.x, o.rect.right())
    })
}

#[derive(Clone, Copy, Debug)]
struct PaneEdges {
    top: bool,
    bottom: bool,
    left: bool,
    right: bool,
    right_x: u16,
    bottom_y: u16,
}

fn pane_edges(
    rect: Rect,
    bounds: Rect,
    panes: &[PaneBorderItem],
    style: PaneBorderStyle,
) -> Option<PaneEdges> {
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    if style.pane_gaps {
        return Some(PaneEdges {
            top: true,
            bottom: true,
            left: true,
            right: true,
            right_x: rect.right().saturating_sub(1),
            bottom_y: rect.bottom().saturating_sub(1),
        });
    }
    let right_nb = has_right_neighbor(rect, panes);
    let bottom_nb = has_bottom_neighbor(rect, panes);
    Some(PaneEdges {
        top: style.outer_borders || rect.y > bounds.y,
        left: style.outer_borders || rect.x > bounds.x,
        right: !right_nb && (style.outer_borders || rect.right() < bounds.right()),
        bottom: !bottom_nb && (style.outer_borders || rect.bottom() < bounds.bottom()),
        right_x: if right_nb {
            rect.right()
        } else {
            rect.right().saturating_sub(1)
        },
        bottom_y: if bottom_nb {
            rect.bottom()
        } else {
            rect.bottom().saturating_sub(1)
        },
    })
}

/// Compute usable content rect inside a pane after shared borders (or 1-cell borderless gap).
pub fn pane_inner_rect(
    rect: Rect,
    bounds: Rect,
    panes: &[PaneBorderItem],
    style: PaneBorderStyle,
) -> Rect {
    if rect.width == 0 || rect.height == 0 {
        return rect;
    }
    if !style.config.shows_borders(panes.len()) {
        if !style.pane_gaps {
            return rect;
        }
        return Rect {
            x: rect.x,
            y: rect.y,
            width: rect
                .width
                .saturating_sub(u16::from(has_right_neighbor(rect, panes))),
            height: rect
                .height
                .saturating_sub(u16::from(has_bottom_neighbor(rect, panes))),
        };
    }
    let Some(e) = pane_edges(rect, bounds, panes, style) else {
        return rect;
    };
    let (dl, dt, dr, db) = (
        u16::from(e.left),
        u16::from(e.top),
        u16::from(e.right),
        u16::from(e.bottom),
    );
    Rect::new(
        rect.x.saturating_add(dl),
        rect.y.saturating_add(dt),
        rect.width.saturating_sub(dl + dr),
        rect.height.saturating_sub(dt + db),
    )
}

fn add_hline(map: &mut BTreeMap<(u16, u16), LineCell>, x0: u16, x1: u16, y: u16) {
    for x in x0..=x1 {
        let cell = map.entry((x, y)).or_default();
        cell.left |= x > x0;
        cell.right |= x < x1;
    }
}

fn add_vline(map: &mut BTreeMap<(u16, u16), LineCell>, x: u16, y0: u16, y1: u16) {
    for y in y0..=y1 {
        let cell = map.entry((x, y)).or_default();
        cell.up |= y > y0;
        cell.down |= y < y1;
    }
}

fn cell_touches_pane(
    x: u16,
    y: u16,
    pane: &PaneBorderItem,
    bounds: Rect,
    panes: &[PaneBorderItem],
    style: PaneBorderStyle,
) -> bool {
    let Some(e) = pane_edges(pane.rect, bounds, panes, style) else {
        return false;
    };
    let r = pane.rect;
    let (on_x, on_y) = (x >= r.x && x <= e.right_x, y >= r.y && y <= e.bottom_y);
    let has_r = e.right || (!style.pane_gaps && has_right_neighbor(r, panes));
    let has_b = e.bottom || (!style.pane_gaps && has_bottom_neighbor(r, panes));
    (e.top && y == r.y && on_x)
        || (e.left && x == r.x && on_y)
        || (has_r && x == e.right_x && on_y)
        || (has_b && y == e.bottom_y && on_x)
}

/// Compose tiled pane edges into a sparse `(x, y) -> (LineCell, is_focused)` lattice.
pub fn compose_border_lattice(
    bounds: Rect,
    panes: &[PaneBorderItem],
    style: PaneBorderStyle,
) -> BTreeMap<(u16, u16), (LineCell, bool)> {
    if bounds.width == 0 || bounds.height == 0 || !style.config.shows_borders(panes.len()) {
        return BTreeMap::new();
    }
    let mut raw: BTreeMap<(u16, u16), LineCell> = BTreeMap::new();
    for pane in panes {
        let Some(e) = pane_edges(pane.rect, bounds, panes, style) else {
            continue;
        };
        let r = pane.rect;
        if e.top {
            add_hline(&mut raw, r.x, e.right_x, r.y);
        }
        if e.bottom {
            add_hline(&mut raw, r.x, e.right_x, e.bottom_y);
        }
        if e.left {
            add_vline(&mut raw, r.x, r.y, e.bottom_y);
        }
        if e.right {
            add_vline(&mut raw, e.right_x, r.y, e.bottom_y);
        }
    }
    raw.into_iter()
        .filter(|&((x, y), cell)| {
            !cell.is_empty()
                && x >= bounds.x
                && x < bounds.right()
                && y >= bounds.y
                && y < bounds.bottom()
        })
        .map(|((x, y), cell)| {
            let focused = panes
                .iter()
                .any(|p| p.focused && cell_touches_pane(x, y, p, bounds, panes, style));
            ((x, y), (cell, focused))
        })
        .collect()
}

/// Render the shared border lattice and optional top-border titles into `buf`.
pub fn render_pane_borders(
    bounds: Rect,
    panes: &[PaneBorderItem],
    style: PaneBorderStyle,
    theme: &TuiTheme,
    buf: &mut Buffer,
) -> usize {
    let lattice = compose_border_lattice(bounds, panes, style);
    if lattice.is_empty() {
        return 0;
    }
    let unicode = style.unicode && theme.depth() != ColorDepth::Mono;
    let mut focused_style = Style::default().fg(theme.focus_accent_color());
    let mut unfocused_style = Style::default().fg(theme.overlay0_color());
    if theme.depth() == ColorDepth::Mono {
        focused_style = focused_style.add_modifier(Modifier::BOLD);
        unfocused_style = unfocused_style.add_modifier(Modifier::DIM);
    } else if !theme.is_native_canvas() {
        let bg = theme.canvas_bg();
        focused_style = focused_style.bg(bg);
        unfocused_style = unfocused_style.bg(bg);
    }

    let area = *buf.area();
    for (&(x, y), &(cell, focused)) in &lattice {
        if x >= area.x && x < area.right() && y >= area.y && y < area.bottom() {
            buf[(x, y)]
                .set_symbol(cell.glyph(unicode))
                .set_style(if focused {
                    focused_style
                } else {
                    unfocused_style
                });
        }
    }

    for pane in panes {
        let Some(title) = pane.title.as_deref().filter(|t| !t.is_empty()) else {
            continue;
        };
        let Some(e) = pane_edges(pane.rect, bounds, panes, style) else {
            continue;
        };
        if !e.top || pane.rect.width <= 4 {
            continue;
        }
        let span_w = e.right_x.saturating_sub(pane.rect.x).saturating_add(1);
        let avail = usize::from(span_w.saturating_sub(4));
        if avail == 0 {
            continue;
        }
        let label = format!(" {} ", truncate_end(title, avail));
        let t_style = if pane.focused {
            focused_style.add_modifier(Modifier::BOLD)
        } else {
            unfocused_style
        };
        let (x, y) = (pane.rect.x.saturating_add(1), pane.rect.y);
        if y >= area.y && y < area.bottom() && x < area.right() {
            let max_w = area.right().saturating_sub(x).min(span_w.saturating_sub(2));
            buf.set_stringn(x, y, label, usize::from(max_w), t_style);
        }
    }
    lattice.len()
}

/// Stable right-edge scrollbar gutter (`1` on primary screen if `enabled && inner_width > 4`,
/// `0` on alt-screen `?1049h` to reclaim the column immediately).
pub const fn scrollbar_gutter_width(enabled: bool, in_alt_screen: bool, inner_width: u16) -> u16 {
    if enabled && !in_alt_screen && inner_width > 4 {
        1
    } else {
        0
    }
}

/// Geometry and drag math for the slim right-edge scrollbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarMetrics {
    pub track_height: u16,
    pub thumb_top: u16,
    pub thumb_len: u16,
    pub max_offset: usize,
    pub offset_from_bottom: usize,
}

impl ScrollbarMetrics {
    /// Returns `None` when `max_offset == 0` so the scrollbar hides completely.
    pub fn compute(
        viewport_rows: usize,
        total_rows: usize,
        offset_from_bottom: usize,
        track_height: u16,
    ) -> Option<Self> {
        if track_height == 0 || viewport_rows == 0 || total_rows <= viewport_rows {
            return None;
        }
        let max_offset = total_rows - viewport_rows;
        let clamped_offset = offset_from_bottom.min(max_offset);
        let thumb_len = ((viewport_rows as f64 * f64::from(track_height) / total_rows as f64)
            .round() as u16)
            .clamp(1, track_height);
        let max_thumb_top = track_height.saturating_sub(thumb_len);
        let scrolled_from_top = max_offset - clamped_offset;
        let thumb_top = if max_thumb_top == 0 {
            0
        } else {
            ((scrolled_from_top as f64 * f64::from(max_thumb_top) / max_offset as f64).round()
                as u16)
                .min(max_thumb_top)
        };
        Some(Self {
            track_height,
            thumb_top,
            thumb_len,
            max_offset,
            offset_from_bottom: clamped_offset,
        })
    }

    pub const fn contains_thumb_row(&self, rel_row: u16) -> bool {
        rel_row >= self.thumb_top && rel_row < self.thumb_top.saturating_add(self.thumb_len)
    }

    pub const fn grab_row_offset(&self, rel_row: u16) -> u16 {
        if self.contains_thumb_row(rel_row) {
            rel_row - self.thumb_top
        } else {
            self.thumb_len / 2
        }
    }

    pub fn offset_for_drag_row(&self, rel_row: u16, grab_offset: u16) -> usize {
        let max_thumb_top = self.track_height.saturating_sub(self.thumb_len);
        if max_thumb_top == 0 {
            return 0;
        }
        let desired_top = rel_row.saturating_sub(grab_offset).min(max_thumb_top);
        let scrolled_from_top = ((f64::from(desired_top) * self.max_offset as f64
            / f64::from(max_thumb_top))
        .round() as usize)
            .min(self.max_offset);
        self.max_offset - scrolled_from_top
    }
}

/// Paint the slim right-edge scrollbar (`▕`/`▐`); paints nothing when `metrics` is `None`.
pub fn render_slim_scrollbar(
    track_area: Rect,
    metrics: Option<&ScrollbarMetrics>,
    focused: bool,
    theme: &TuiTheme,
    buf: &mut Buffer,
) -> bool {
    let Some(m) = metrics else { return false };
    if track_area.width == 0 || track_area.height == 0 {
        return false;
    }
    let x = track_area.right() - 1;
    let area = *buf.area();
    if x < area.x || x >= area.right() {
        return false;
    }
    let (track_style, thumb_style, thumb_glyph) = if focused {
        (
            Style::default().fg(theme.overlay0_color()),
            Style::default().fg(theme.overlay1_color()),
            SCROLLBAR_THUMB_FOCUSED_GLYPH,
        )
    } else {
        (
            Style::default().fg(theme.surface_dim_color()),
            Style::default().fg(theme.overlay0_color()),
            SCROLLBAR_THUMB_UNFOCUSED_GLYPH,
        )
    };
    for row in 0..track_area.height {
        let y = track_area.y + row;
        if y < area.y || y >= area.bottom() {
            continue;
        }
        let is_thumb = m.contains_thumb_row(row);
        buf[(x, y)]
            .set_symbol(if is_thumb {
                thumb_glyph
            } else {
                SCROLLBAR_TRACK_GLYPH
            })
            .set_style(if is_thumb { thumb_style } else { track_style });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::ThemeMode;

    #[test]
    fn auto_borders_render_lone_pane_completely_borderless() {
        assert!(!PaneBordersConfig::Auto.shows_borders(1));
        assert!(PaneBordersConfig::Auto.shows_borders(2));
        assert!(PaneBordersConfig::Always.shows_borders(1));
        assert!(!PaneBordersConfig::Off.shows_borders(4));

        let bounds = Rect::new(0, 0, 20, 10);
        let lone = vec![PaneBorderItem {
            rect: bounds,
            focused: true,
            title: Some("chat".into()),
        }];
        let style = PaneBorderStyle::default();
        assert_eq!(pane_inner_rect(bounds, bounds, &lone, style), bounds);

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut buf = Buffer::empty(bounds);
        assert_eq!(
            render_pane_borders(bounds, &lone, style, &theme, &mut buf),
            0
        );
        assert_eq!(buf[(0, 0)].symbol(), " ");
    }

    #[test]
    fn shared_lattice_composes_exact_cross_and_t_junctions_with_focus_ring() {
        let bounds = Rect::new(0, 0, 20, 10);
        let panes = vec![
            PaneBorderItem {
                rect: Rect::new(0, 0, 10, 5),
                focused: true,
                title: Some("chat".into()),
            },
            PaneBorderItem {
                rect: Rect::new(10, 0, 10, 5),
                focused: false,
                title: Some("terminal-long-title".into()),
            },
            PaneBorderItem {
                rect: Rect::new(0, 5, 10, 5),
                focused: false,
                title: None,
            },
            PaneBorderItem {
                rect: Rect::new(10, 5, 10, 5),
                focused: false,
                title: None,
            },
        ];
        let style = PaneBorderStyle::default();
        let lattice = compose_border_lattice(bounds, &panes, style);

        for (pos, glyph) in [
            ((0, 0), "┌"),
            ((10, 0), "┬"),
            ((19, 0), "┐"),
            ((0, 5), "├"),
            ((10, 5), "┼"),
            ((19, 5), "┤"),
            ((0, 9), "└"),
            ((10, 9), "┴"),
            ((19, 9), "┘"),
        ] {
            assert_eq!(lattice[&pos].0.glyph(true), glyph, "pos={pos:?}");
        }
        assert_eq!(lattice[&(10, 5)].0.glyph(false), "+");
        assert_eq!(lattice[&(10, 2)].0.glyph(false), "|");
        assert_eq!(lattice[&(5, 5)].0.glyph(false), "-");

        assert!(
            lattice[&(0, 0)].1 && lattice[&(10, 2)].1 && lattice[&(5, 5)].1 && lattice[&(10, 5)].1
        );
        assert!(!lattice[&(10, 7)].1 && !lattice[&(15, 5)].1 && !lattice[&(19, 9)].1);

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut buf = Buffer::empty(bounds);
        assert!(render_pane_borders(bounds, &panes, style, &theme, &mut buf) > 0);
        assert_eq!(buf[(10, 5)].symbol(), "┼");
        assert_eq!(buf[(10, 5)].fg, theme.focus_accent_color());
        assert_eq!(buf[(19, 9)].fg, theme.overlay0_color());
        assert_eq!(buf[(2, 0)].symbol(), "c");
        assert!(buf[(2, 0)].modifier.contains(Modifier::BOLD));

        assert_eq!(
            pane_inner_rect(panes[0].rect, bounds, &panes, style),
            Rect::new(1, 1, 9, 4)
        );
        assert_eq!(
            pane_inner_rect(panes[1].rect, bounds, &panes, style),
            Rect::new(11, 1, 8, 4)
        );
    }

    #[test]
    fn scrollbar_gutter_reclaims_on_alt_screen_and_hides_when_unscrolled() {
        assert_eq!(scrollbar_gutter_width(true, false, 80), 1);
        assert_eq!(scrollbar_gutter_width(true, true, 80), 0);
        assert_eq!(scrollbar_gutter_width(false, false, 80), 0);
        assert_eq!(scrollbar_gutter_width(true, false, 4), 0);
        assert_eq!(ScrollbarMetrics::compute(20, 20, 0, 20), None);

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let track = Rect::new(0, 0, 1, 10);
        let mut buf = Buffer::empty(track);
        assert!(!render_slim_scrollbar(track, None, true, &theme, &mut buf));
        assert_eq!(buf[(0, 0)].symbol(), " ");

        let m = ScrollbarMetrics::compute(25, 100, 0, 10).unwrap();
        assert_eq!((m.max_offset, m.thumb_len, m.thumb_top), (75, 3, 7));

        assert!(render_slim_scrollbar(
            track,
            Some(&m),
            true,
            &theme,
            &mut buf
        ));
        assert_eq!(
            (buf[(0, 0)].symbol(), buf[(0, 0)].fg),
            ("▕", theme.overlay0_color())
        );
        assert_eq!(
            (buf[(0, 8)].symbol(), buf[(0, 8)].fg),
            ("▐", theme.overlay1_color())
        );

        let mut ubuf = Buffer::empty(track);
        assert!(render_slim_scrollbar(
            track,
            Some(&m),
            false,
            &theme,
            &mut ubuf
        ));
        assert_eq!(
            (ubuf[(0, 0)].symbol(), ubuf[(0, 0)].fg),
            ("▕", theme.surface_dim_color())
        );
        assert_eq!(
            (ubuf[(0, 8)].symbol(), ubuf[(0, 8)].fg),
            ("▕", theme.overlay0_color())
        );

        let grab = m.grab_row_offset(8);
        assert_eq!(grab, 1);
        assert_eq!(m.offset_for_drag_row(8, grab), 0);
        assert_eq!(m.offset_for_drag_row(1, grab), 75);
    }

    #[test]
    fn truncate_end_respects_unicode_display_width() {
        assert_eq!(truncate_end("hello", 5), "hello");
        assert_eq!(truncate_end("hello world", 5), "hell…");
        assert_eq!(truncate_end("你好世界", 5), "你好…");
        assert_eq!(truncate_end("abc", 1), "…");
        assert_eq!(truncate_end("abc", 0), "");
    }
}
