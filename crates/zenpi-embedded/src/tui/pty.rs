//! Live Embedded PTY Shell presentation widget (`ZPT-007`).
//!
//! Pure presentation layer backed by [`crate::pty_shell::PtyShell`] — never
//! spawns or creates PTY processes during paint!
//!
//! Reads `pty.in_alt_screen()` (`?1049h`) so [`scrollbar_gutter_width`]
//! automatically reclaims the right column on full-screen apps (`vim`, `htop`,
//! `less`), renders live screen rows with CJK/IME cursor anchoring, paints a
//! slim right-edge scrollbar on primary-screen scrollback, and forwards input
//! via [`pty_key_to_bytes`].

use crossterm::event::{KeyEvent, KeyEventKind, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::pty_shell::{PtyShell, key_bytes};
use crate::tui::cells::{
    ScrollbarMetrics, render_slim_scrollbar, scrollbar_gutter_width, truncate_end,
};
use crate::tui::theme::TuiTheme;

/// Immutable frame snapshot extracted from a live [`PtyShell`] (or synthesized in tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyFrameSnapshot {
    pub lines: Vec<String>,
    pub total_lines: usize,
    pub cursor: (usize, usize),
    pub in_alt_screen: bool,
    pub running: bool,
    pub cwd_label: Option<String>,
}

impl PtyFrameSnapshot {
    /// Extract a bounded presentation snapshot from a live [`PtyShell`] without
    /// mutating or spawning any process.
    pub fn from_pty(pty: &PtyShell, viewport_rows: usize, scroll_offset: usize) -> Self {
        let in_alt_screen = pty.in_alt_screen();
        let effective_offset = if in_alt_screen { 0 } else { scroll_offset };
        let need_rows = viewport_rows.max(1).saturating_add(effective_offset);
        let raw = pty.content(need_rows);
        let mut all_lines: Vec<String> = raw.split('\n').map(str::to_owned).collect();
        let take_end = all_lines.len().saturating_sub(effective_offset);
        let take_start = take_end.saturating_sub(viewport_rows.max(1));
        let lines = all_lines.drain(take_start..take_end).collect();
        let cwd = pty.cwd();
        let cwd_label = (!cwd.as_os_str().is_empty()).then(|| cwd.display().to_string());
        Self {
            lines,
            total_lines: pty.line_count(),
            cursor: pty.cursor(),
            in_alt_screen,
            running: pty.is_running(),
            cwd_label,
        }
    }
}

/// Geometry & cursor metadata returned by [`PtyPaneState::render_snapshot`] / `render_pty`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PtyRenderOutcome {
    pub content_area: Rect,
    pub gutter_width: u16,
    pub cursor_position: Option<(u16, u16)>,
    pub scrollbar_shown: bool,
}

/// Pure presentation state for one embedded PTY shell pane.
#[derive(Clone, Debug)]
pub struct PtyPaneState {
    scroll_offset_from_bottom: usize,
    show_scrollbar: bool,
    reveal_hidden_cursor_for_cjk_ime: bool,
    last_total_lines: usize,
    last_viewport_rows: usize,
    last_in_alt_screen: bool,
}

impl Default for PtyPaneState {
    fn default() -> Self {
        Self {
            scroll_offset_from_bottom: 0,
            show_scrollbar: true,
            reveal_hidden_cursor_for_cjk_ime: true,
            last_total_lines: 1,
            last_viewport_rows: 1,
            last_in_alt_screen: false,
        }
    }
}

impl PtyPaneState {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn scroll_offset(&self) -> usize {
        self.scroll_offset_from_bottom
    }

    pub const fn show_scrollbar(&self) -> bool {
        self.show_scrollbar
    }

    pub fn set_show_scrollbar(&mut self, show: bool) {
        self.show_scrollbar = show;
    }

    pub fn set_reveal_hidden_cursor_for_cjk_ime(&mut self, reveal: bool) {
        self.reveal_hidden_cursor_for_cjk_ime = reveal;
    }

    pub fn scroll_up(&mut self, lines: usize) {
        if self.last_in_alt_screen {
            return;
        }
        let max = self
            .last_total_lines
            .saturating_sub(self.last_viewport_rows);
        self.scroll_offset_from_bottom = self
            .scroll_offset_from_bottom
            .saturating_add(lines)
            .min(max);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll_offset_from_bottom = self.scroll_offset_from_bottom.saturating_sub(lines);
    }

    pub fn jump_to_live(&mut self) {
        self.scroll_offset_from_bottom = 0;
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> bool {
        if self.last_in_alt_screen {
            return false;
        }
        match ev.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_up(3);
                true
            }
            MouseEventKind::ScrollDown => {
                self.scroll_down(3);
                true
            }
            _ => false,
        }
    }

    /// Compute the exact live PTY column/row inner size respecting `?1049h` gutter reclaim.
    pub const fn terminal_content_rect(&self, area: Rect, in_alt_screen: bool) -> (Rect, u16) {
        let gutter = scrollbar_gutter_width(self.show_scrollbar, in_alt_screen, area.width);
        let content = Rect::new(
            area.x,
            area.y,
            area.width.saturating_sub(gutter),
            area.height,
        );
        (content, gutter)
    }

    /// Pure rendering directly from an existing [`PtyShell`] (never spawns!).
    pub fn render_pty(
        &mut self,
        pty: &PtyShell,
        area: Rect,
        theme: &TuiTheme,
        focused: bool,
        buf: &mut Buffer,
    ) -> PtyRenderOutcome {
        let snap = PtyFrameSnapshot::from_pty(
            pty,
            usize::from(area.height.max(1)),
            self.scroll_offset_from_bottom,
        );
        self.render_snapshot(&snap, area, theme, focused, buf)
    }

    /// Render a [`PtyFrameSnapshot`] into `area`, reclaiming the right gutter
    /// automatically when `snap.in_alt_screen` (`?1049h`) is active.
    pub fn render_snapshot(
        &mut self,
        snap: &PtyFrameSnapshot,
        area: Rect,
        theme: &TuiTheme,
        focused: bool,
        buf: &mut Buffer,
    ) -> PtyRenderOutcome {
        let clipped = area.intersection(*buf.area());
        if clipped.width == 0 || clipped.height == 0 {
            return PtyRenderOutcome::default();
        }
        self.last_in_alt_screen = snap.in_alt_screen;
        self.last_total_lines = snap.total_lines.max(snap.lines.len()).max(1);
        self.last_viewport_rows = usize::from(clipped.height);
        if snap.in_alt_screen {
            self.scroll_offset_from_bottom = 0;
        } else {
            let max_off = self
                .last_total_lines
                .saturating_sub(self.last_viewport_rows);
            self.scroll_offset_from_bottom = self.scroll_offset_from_bottom.min(max_off);
        }

        let (content_area, gutter_width) = self.terminal_content_rect(clipped, snap.in_alt_screen);
        let canvas = theme.canvas_style();
        for y in clipped.y..clipped.bottom() {
            for x in clipped.x..clipped.right() {
                buf[(x, y)].set_symbol(" ").set_style(canvas);
            }
        }

        let text_style = if snap.running {
            canvas
        } else {
            theme.dim_style()
        };
        for (idx, line) in snap
            .lines
            .iter()
            .take(usize::from(content_area.height))
            .enumerate()
        {
            let y = content_area.y + idx as u16;
            paint_grapheme_row(
                buf,
                content_area.x,
                y,
                content_area.right(),
                line,
                text_style,
            );
        }

        if !snap.running && content_area.height > 0 {
            let banner = truncate_end("[shell exited]", usize::from(content_area.width));
            let by = content_area.bottom().saturating_sub(1);
            buf.set_stringn(
                content_area.x,
                by,
                banner,
                usize::from(content_area.width),
                theme.warn_style(),
            );
        }

        let scrollbar_shown = if gutter_width > 0 {
            let track = Rect::new(clipped.right() - 1, clipped.y, 1, clipped.height);
            let metrics = ScrollbarMetrics::compute(
                usize::from(clipped.height),
                self.last_total_lines,
                self.scroll_offset_from_bottom,
                clipped.height,
            );
            render_slim_scrollbar(track, metrics.as_ref(), focused, theme, buf)
        } else {
            false
        };

        let cursor_position = if focused {
            self.pty_cursor_position(snap, content_area)
        } else {
            None
        };

        PtyRenderOutcome {
            content_area,
            gutter_width,
            cursor_position,
            scrollbar_shown,
        }
    }

    /// Compute exact cursor anchor `(col, row)` inside `content_area` (CJK IME safe).
    /// Suppressed while viewing scrollback or after process exit.
    pub fn pty_cursor_position(
        &self,
        snap: &PtyFrameSnapshot,
        content_area: Rect,
    ) -> Option<(u16, u16)> {
        if !snap.running
            || self.scroll_offset_from_bottom > 0
            || content_area.width == 0
            || content_area.height == 0
        {
            return None;
        }
        let _ = self.reveal_hidden_cursor_for_cjk_ime;
        let vis_rows = usize::from(content_area.height);
        let top_line = snap.total_lines.saturating_sub(vis_rows);
        let rel_row = snap.cursor.1.saturating_sub(top_line).min(vis_rows - 1);
        let rel_col = snap
            .cursor
            .0
            .min(usize::from(content_area.width.saturating_sub(1)));
        Some((
            content_area.x.saturating_add(rel_col as u16),
            content_area.y.saturating_add(rel_row as u16),
        ))
    }
}

/// Forward a crossterm [`KeyEvent`] into PTY input bytes (ignores `Release` events).
pub fn pty_key_to_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    if matches!(key.kind, KeyEventKind::Release) {
        return None;
    }
    key_bytes(&key.code, key.modifiers)
}

fn paint_grapheme_row(
    buf: &mut Buffer,
    mut x: u16,
    y: u16,
    right: u16,
    text: &str,
    style: ratatui::style::Style,
) {
    for g in text.graphemes(true) {
        let gw = UnicodeWidthStr::width(g);
        if gw == 0 {
            continue;
        }
        if x.saturating_add(gw as u16) > right {
            break;
        }
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(g);
            cell.set_style(style);
        }
        for pad in 1..gw {
            if let Some(cell) = buf.cell_mut((x + pad as u16, y)) {
                cell.set_symbol("");
                cell.set_style(style);
            }
        }
        x = x.saturating_add(gw as u16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};
    use crossterm::event::{KeyCode, KeyModifiers};

    #[test]
    fn alt_screen_1049h_reclaims_scrollbar_gutter_and_restores_on_primary() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut st = PtyPaneState::new();
        let area = Rect::new(0, 0, 20, 5);

        // Primary screen with scrollback reserves 1-col gutter and shows slim scrollbar.
        let primary = PtyFrameSnapshot {
            lines: vec!["line 1".into(), "你好$ ".into()],
            total_lines: 30,
            cursor: (6, 29),
            in_alt_screen: false,
            running: true,
            cwd_label: Some("/tmp".into()),
        };
        let mut buf1 = Buffer::empty(area);
        let out1 = st.render_snapshot(&primary, area, &theme, true, &mut buf1);
        assert_eq!(out1.gutter_width, 1);
        assert_eq!(out1.content_area.width, 19);
        assert!(out1.scrollbar_shown);
        assert_eq!(out1.cursor_position, Some((6, 4)));
        assert!(matches!(buf1[(19, 0)].symbol(), "▕" | "▐"));

        // Alt-screen (?1049h, e.g. vim/htop) immediately reclaims right column (gutter = 0)!
        let full_row = "0123456789abcdefghij"; // exact 20 cols
        let alt = PtyFrameSnapshot {
            lines: vec![full_row.into()],
            total_lines: 5,
            cursor: (4, 0),
            in_alt_screen: true,
            running: true,
            cwd_label: None,
        };
        let mut buf2 = Buffer::empty(area);
        let out2 = st.render_snapshot(&alt, area, &theme, true, &mut buf2);
        assert_eq!(out2.gutter_width, 0);
        assert_eq!(out2.content_area.width, 20);
        assert!(!out2.scrollbar_shown);
        assert_eq!(
            buf2[(19, 0)].symbol(),
            "j",
            "alt-screen must reclaim rightmost column"
        );

        // Scrolling up on primary screen hides live cursor until back at bottom.
        let mut buf3 = Buffer::empty(area);
        let _ = st.render_snapshot(&primary, area, &theme, true, &mut buf3);
        st.scroll_up(4);
        let out3 = st.render_snapshot(&primary, area, &theme, true, &mut buf3);
        assert_eq!(out3.cursor_position, None);
    }

    #[test]
    fn pty_key_to_bytes_forwards_press_and_ignores_release() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(pty_key_to_bytes(enter), Some(vec![b'\r']));

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(pty_key_to_bytes(ctrl_c), Some(vec![3]));

        let mut release = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(pty_key_to_bytes(release), None);
    }
}
