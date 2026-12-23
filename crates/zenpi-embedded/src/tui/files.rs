//! Live Workspace Files & Git Diff pane (`ZPT-007`).
//!
//! Renders changed files (`M src/slash.rs`, `A ...`, `D ...`, `R ...`, `? ...`),
//! attachment badges, and syntax-tinted unified diffs (`+` ok green, `-` error
//! red, `@@` muted accent) with keyboard/mouse scrolling and a slim right-edge
//! scrollbar.

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::tui::cells::{
    ScrollbarMetrics, render_slim_scrollbar, scrollbar_gutter_width, truncate_end,
};
use crate::tui::theme::{BadgeKind, TuiTheme};

/// Git working-tree change classification for a workspace file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FileChangeStatus {
    #[default]
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

impl FileChangeStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
        }
    }

    pub fn from_git_code(ch: char) -> Self {
        match ch {
            'A' => Self::Added,
            'D' => Self::Deleted,
            'R' => Self::Renamed,
            '?' => Self::Untracked,
            _ => Self::Modified,
        }
    }
}

/// One changed or attached workspace file row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceFileEntry {
    pub path: String,
    pub status: FileChangeStatus,
    pub attached: bool,
    pub additions: usize,
    pub deletions: usize,
    pub diff: String,
}

/// Typed action emitted by [`FilesPaneState::handle_key`] / `handle_mouse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilesUiAction {
    None,
    SelectFile(String),
    ToggleAttach(String),
    Refresh,
}

/// Hit targets written during paint for mouse file selection and diff scroll.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilesHitMap {
    pub list_area: Rect,
    pub diff_area: Rect,
    pub row_paths: Vec<(u16, String)>,
}

/// Live Files & Diff pane state.
#[derive(Clone, Debug)]
pub struct FilesPaneState {
    entries: Vec<WorkspaceFileEntry>,
    selected: usize,
    list_scroll: usize,
    diff_scroll: usize,
    last_diff_rows: usize,
    last_diff_viewport: usize,
    focus_diff: bool,
    unicode: bool,
    hits: FilesHitMap,
}

impl Default for FilesPaneState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            selected: 0,
            list_scroll: 0,
            diff_scroll: 0,
            last_diff_rows: 0,
            last_diff_viewport: 0,
            focus_diff: false,
            unicode: true,
            hits: FilesHitMap::default(),
        }
    }
}

impl FilesPaneState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &[WorkspaceFileEntry] {
        &self.entries
    }

    pub fn selected_entry(&self) -> Option<&WorkspaceFileEntry> {
        self.entries.get(self.selected)
    }

    pub const fn diff_scroll(&self) -> usize {
        self.diff_scroll
    }

    pub const fn hits(&self) -> &FilesHitMap {
        &self.hits
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    pub fn set_entries(&mut self, entries: Vec<WorkspaceFileEntry>) {
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
        self.diff_scroll = 0;
    }

    pub fn set_attached(&mut self, path: &str, attached: bool) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == path) {
            entry.attached = attached;
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> FilesUiAction {
        match key.code {
            KeyCode::Tab => {
                self.focus_diff = !self.focus_diff;
                FilesUiAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.focus_diff {
                    self.diff_scroll = self.diff_scroll.saturating_sub(1);
                    FilesUiAction::None
                } else {
                    self.select_prev()
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.focus_diff {
                    self.scroll_diff_down(1);
                    FilesUiAction::None
                } else {
                    self.select_next()
                }
            }
            KeyCode::PageUp => {
                self.diff_scroll = self
                    .diff_scroll
                    .saturating_sub(self.last_diff_viewport.max(4));
                FilesUiAction::None
            }
            KeyCode::PageDown => {
                self.scroll_diff_down(self.last_diff_viewport.max(4));
                FilesUiAction::None
            }
            KeyCode::Char('a') => self
                .selected_entry()
                .map(|e| FilesUiAction::ToggleAttach(e.path.clone()))
                .unwrap_or(FilesUiAction::None),
            KeyCode::Char('r') => FilesUiAction::Refresh,
            KeyCode::Enter => self
                .selected_entry()
                .map(|e| FilesUiAction::SelectFile(e.path.clone()))
                .unwrap_or(FilesUiAction::None),
            _ => FilesUiAction::None,
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> FilesUiAction {
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left)
                if rect_contains(self.hits.list_area, ev.column, ev.row) =>
            {
                if let Some((_, path)) = self.hits.row_paths.iter().find(|(y, _)| *y == ev.row)
                    && let Some(idx) = self.entries.iter().position(|e| &e.path == path)
                {
                    self.selected = idx;
                    self.diff_scroll = 0;
                    return FilesUiAction::SelectFile(path.clone());
                }
                FilesUiAction::None
            }
            MouseEventKind::ScrollUp if rect_contains(self.hits.diff_area, ev.column, ev.row) => {
                self.diff_scroll = self.diff_scroll.saturating_sub(3);
                FilesUiAction::None
            }
            MouseEventKind::ScrollDown if rect_contains(self.hits.diff_area, ev.column, ev.row) => {
                self.scroll_diff_down(3);
                FilesUiAction::None
            }
            _ => FilesUiAction::None,
        }
    }

    /// Render changed files list + syntax-tinted unified diff with slim scrollbar.
    pub fn render(&mut self, area: Rect, theme: &TuiTheme, focused: bool, buf: &mut Buffer) {
        self.hits = FilesHitMap::default();
        let clipped = area.intersection(*buf.area());
        if clipped.width == 0 || clipped.height == 0 {
            return;
        }
        let canvas = theme.canvas_style();
        for y in clipped.y..clipped.bottom() {
            for x in clipped.x..clipped.right() {
                buf[(x, y)].set_symbol(" ").set_style(canvas);
            }
        }
        if self.entries.is_empty() {
            let msg = truncate_end(
                "Working tree clean",
                usize::from(clipped.width.saturating_sub(1)),
            );
            buf.set_stringn(
                clipped.x + 1,
                clipped.y,
                msg,
                usize::from(clipped.width),
                theme.dim_style(),
            );
            return;
        }

        // Split horizontally when wide (`>= 68` cols), stacked vertically otherwise.
        let (list_area, diff_area) = if clipped.width >= 68 {
            let lw = (clipped.width / 3).clamp(22, 34);
            let div_x = clipped.x + lw;
            let bar = if self.unicode { "│" } else { "|" };
            let hair = Style::default().fg(theme.surface_dim_color());
            for y in clipped.y..clipped.bottom() {
                buf[(div_x, y)].set_symbol(bar).set_style(hair);
            }
            (
                Rect::new(clipped.x, clipped.y, lw, clipped.height),
                Rect::new(
                    div_x + 1,
                    clipped.y,
                    clipped.width.saturating_sub(lw + 1),
                    clipped.height,
                ),
            )
        } else {
            let lh = (clipped.height / 3)
                .clamp(2, 6)
                .min(clipped.height.saturating_sub(2));
            let div_y = clipped.y + lh;
            let hbar = if self.unicode { "─" } else { "-" };
            let hair = Style::default().fg(theme.surface_dim_color());
            if div_y < clipped.bottom() {
                for x in clipped.x..clipped.right() {
                    buf[(x, div_y)].set_symbol(hbar).set_style(hair);
                }
            }
            (
                Rect::new(clipped.x, clipped.y, clipped.width, lh),
                Rect::new(
                    clipped.x,
                    div_y.saturating_add(1).min(clipped.bottom()),
                    clipped.width,
                    clipped.bottom().saturating_sub(div_y.saturating_add(1)),
                ),
            )
        };
        self.hits.list_area = list_area;
        self.hits.diff_area = diff_area;

        self.render_file_list(list_area, theme, buf);
        self.render_diff_body(diff_area, theme, focused, buf);
    }

    fn render_file_list(&mut self, area: Rect, theme: &TuiTheme, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let vis = usize::from(area.height);
        if self.selected < self.list_scroll {
            self.list_scroll = self.selected;
        } else if self.selected >= self.list_scroll + vis {
            self.list_scroll = self.selected + 1 - vis;
        }
        for (i, entry) in self
            .entries
            .iter()
            .skip(self.list_scroll)
            .take(vis)
            .enumerate()
        {
            let abs = self.list_scroll + i;
            let y = area.y + i as u16;
            let active = abs == self.selected;
            let row_style = if active {
                theme.active_row_style()
            } else {
                theme.canvas_style()
            };
            for x in area.x..area.right() {
                buf[(x, y)].set_symbol(" ").set_style(row_style);
            }
            let st_style = match entry.status {
                FileChangeStatus::Modified => theme.warn_style(),
                FileChangeStatus::Added => theme.ok_style(),
                FileChangeStatus::Deleted => theme.error_style(),
                FileChangeStatus::Renamed | FileChangeStatus::Untracked => {
                    Style::default().fg(theme.focus_accent_color())
                }
            };
            let code_style = if active {
                row_style
            } else {
                st_style.add_modifier(Modifier::BOLD)
            };
            let mut x = buf
                .set_stringn(
                    area.x,
                    y,
                    format!(" {} ", entry.status.code()),
                    3,
                    code_style,
                )
                .0;

            let badge = if entry.attached {
                Some(" [att] ")
            } else {
                None
            };
            let badge_w = badge.map_or(0, |b| UnicodeWidthStr::width(b) as u16);
            let path_budget = usize::from(area.right().saturating_sub(x).saturating_sub(badge_w));
            let path = truncate_end(&entry.path, path_budget);
            x = buf.set_stringn(x, y, &path, path_budget, row_style).0;
            if let Some(b) = badge
                && area.right().saturating_sub(x) >= badge_w
            {
                let bx = area.right() - badge_w;
                let bst = if active {
                    row_style
                } else {
                    theme.badge_style(BadgeKind::Info)
                };
                buf.set_stringn(bx, y, b, usize::from(badge_w), bst);
            }
            self.hits.row_paths.push((y, entry.path.clone()));
        }
    }

    fn render_diff_body(&mut self, area: Rect, theme: &TuiTheme, focused: bool, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let vis = usize::from(area.height);
        let diff_owned = self
            .selected_entry()
            .map(|e| e.diff.clone())
            .unwrap_or_default();
        let lines: Vec<&str> = if diff_owned.is_empty() {
            vec!["(no diff for selected file)"]
        } else {
            diff_owned.lines().collect()
        };
        let total = lines.len();
        self.last_diff_rows = total;
        self.last_diff_viewport = vis;
        let max_off = total.saturating_sub(vis);
        self.diff_scroll = self.diff_scroll.min(max_off);

        let gutter = scrollbar_gutter_width(true, false, area.width);
        let text_w = usize::from(area.width.saturating_sub(gutter).max(1));

        for (i, line) in lines.iter().skip(self.diff_scroll).take(vis).enumerate() {
            let y = area.y + i as u16;
            let style = unified_diff_style(line, theme);
            buf.set_stringn(area.x, y, truncate_end(line, text_w), text_w, style);
        }

        if gutter > 0 {
            let offset_from_bottom = max_off.saturating_sub(self.diff_scroll);
            let metrics = ScrollbarMetrics::compute(vis, total, offset_from_bottom, area.height);
            let track = Rect::new(area.right() - 1, area.y, 1, area.height);
            render_slim_scrollbar(track, metrics.as_ref(), focused, theme, buf);
        }
    }

    fn select_prev(&mut self) -> FilesUiAction {
        if self.entries.is_empty() {
            return FilesUiAction::None;
        }
        self.selected = self.selected.saturating_sub(1);
        self.diff_scroll = 0;
        FilesUiAction::SelectFile(self.entries[self.selected].path.clone())
    }

    fn select_next(&mut self) -> FilesUiAction {
        if self.entries.is_empty() {
            return FilesUiAction::None;
        }
        self.selected = (self.selected + 1).min(self.entries.len() - 1);
        self.diff_scroll = 0;
        FilesUiAction::SelectFile(self.entries[self.selected].path.clone())
    }

    fn scroll_diff_down(&mut self, delta: usize) {
        let max = self.last_diff_rows.saturating_sub(self.last_diff_viewport);
        self.diff_scroll = self.diff_scroll.saturating_add(delta).min(max);
    }
}

fn unified_diff_style(line: &str, theme: &TuiTheme) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        theme.ok_style()
    } else if line.starts_with('-') && !line.starts_with("---") {
        theme.error_style()
    } else if line.starts_with("@@") {
        Style::default()
            .fg(theme.focus_accent_color())
            .add_modifier(Modifier::BOLD)
    } else if line.starts_with("diff ") || line.starts_with("+++") || line.starts_with("---") {
        Style::default()
            .fg(theme.overlay1_color())
            .add_modifier(Modifier::BOLD)
    } else {
        theme.canvas_style()
    }
}

const fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    #[test]
    fn renders_changed_files_attachment_badges_and_tinted_diff_with_scrollbar() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let long_diff = std::iter::once("@@ -1,3 +1,20 @@".to_owned())
            .chain(std::iter::once("-removed line".to_owned()))
            .chain((0..20).map(|i| format!("+added line {i}")))
            .collect::<Vec<_>>()
            .join("\n");
        let mut st = FilesPaneState::new();
        st.set_entries(vec![
            WorkspaceFileEntry {
                path: "src/slash.rs".into(),
                status: FileChangeStatus::Modified,
                attached: true,
                additions: 20,
                deletions: 1,
                diff: long_diff,
            },
            WorkspaceFileEntry {
                path: "src/new_mod.rs".into(),
                status: FileChangeStatus::Added,
                attached: false,
                additions: 10,
                deletions: 0,
                diff: "+pub fn ok() {}".into(),
            },
        ]);

        let area = Rect::new(0, 0, 90, 10);
        let mut buf = Buffer::empty(area);
        st.render(area, &theme, true, &mut buf);
        let txt: String = (0..10)
            .map(|y| (0..90).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(txt.contains("M src/slash.rs"));
        assert!(txt.contains("[att]"));
        assert!(txt.contains("A src/new_mod.rs"));
        assert!(txt.contains("@@ -1,3 +1,20 @@"));
        // Slim scrollbar is drawn on rightmost col when diff overflows viewport.
        assert!(matches!(buf[(89, 0)].symbol(), "▐" | "▕"));

        // Diff line colors use TuiTheme semantic tokens.
        let diff_x = st.hits().diff_area.x;
        assert_eq!(
            buf[(diff_x, 1)].fg,
            theme.resolve_color(theme.tokens().error)
        );
        assert_eq!(buf[(diff_x, 2)].fg, theme.resolve_color(theme.tokens().ok));

        // Keyboard scroll + attach toggle + selection work cleanly.
        assert_eq!(
            st.handle_key(KeyEvent::new(
                KeyCode::Char('a'),
                crossterm::event::KeyModifiers::NONE
            )),
            FilesUiAction::ToggleAttach("src/slash.rs".into())
        );
        st.handle_key(KeyEvent::new(
            KeyCode::PageDown,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(st.diff_scroll() > 0);
    }
}
