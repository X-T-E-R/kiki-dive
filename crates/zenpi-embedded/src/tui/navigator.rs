//! Unified non-dimmed fuzzy `"Go to"` Navigator overlay (`OverlayKind::Navigator`).
//!
//! Searches Workspaces & Worktrees, Open Panes/Tabs, Headless & Interactive Agents
//! (with 1-key 5-state [`Attention`] filter cycling), and Directories (`Ctrl-T`)
//! backed directly by [`crate::directory_picker`].

use std::cmp::Reverse;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::StatefulWidget;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::directory_picker::{
    complete_directory_input, parent_path_string, resolve_directory_entries,
    validate_directory_input, visible_path,
};
use crate::tui::cells::{ScrollbarMetrics, render_slim_scrollbar};
use crate::tui::chrome::truncate_end_width;
use crate::tui::overlay::{
    ModalStackSpec, OverlayKind, apply_backdrop_dim, centered_popup_rect, modal_stack_areas,
};
use crate::tui::theme::{Attention, AttentionGlyphSet, BadgeKind, TuiTheme, badge_glyph};

pub const NAVIGATOR_MAX_WIDTH: u16 = 116;
pub const NAVIGATOR_MAX_HEIGHT: u16 = 42;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NavigatorMode {
    #[default]
    All,
    Directory,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AttentionFilter {
    #[default]
    All,
    Blocked,
    Done,
    Working,
    Idle,
}
impl AttentionFilter {
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Blocked,
            Self::Blocked => Self::Done,
            Self::Done => Self::Working,
            Self::Working => Self::Idle,
            Self::Idle => Self::All,
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Blocked => "Blocked",
            Self::Done => "Done",
            Self::Working => "Working",
            Self::Idle => "Idle",
        }
    }
    pub const fn matches(self, a: Attention) -> bool {
        match self {
            Self::All => true,
            Self::Blocked => matches!(a, Attention::Blocked),
            Self::Done => matches!(a, Attention::DoneUnseen),
            Self::Working => matches!(a, Attention::Working),
            Self::Idle => matches!(a, Attention::IdleSeen),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigatorEntryKind {
    Workspace {
        workspace_id: String,
        is_worktree: bool,
    },
    Page {
        workspace_id: String,
        page_id: String,
    },
    Pane {
        workspace_id: String,
        page_id: String,
        pane_id: String,
    },
    Agent {
        agent_id: String,
        headless: bool,
    },
    Directory {
        path: PathBuf,
    },
}
impl NavigatorEntryKind {
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Workspace {
                is_worktree: true, ..
            } => "wt",
            Self::Workspace {
                is_worktree: false, ..
            } => "ws",
            Self::Page { .. } => "tab",
            Self::Pane { .. } => "pane",
            Self::Agent { headless: true, .. } => "agent",
            Self::Agent {
                headless: false, ..
            } => "cli",
            Self::Directory { .. } => "dir",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigatorEntry {
    pub kind: NavigatorEntryKind,
    pub title: String,
    pub subtitle: String,
    pub attention: Option<Attention>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigatorAction {
    None,
    JumpWorkspace {
        workspace_id: String,
    },
    JumpPage {
        workspace_id: String,
        page_id: String,
    },
    JumpPane {
        workspace_id: String,
        page_id: String,
        pane_id: String,
    },
    JumpAgent {
        agent_id: String,
    },
    OpenDirectory(PathBuf),
    Dismiss,
}

pub fn fuzzy_score(query: &str, haystack: &str) -> Option<i32> {
    let q = query.trim();
    if q.is_empty() {
        return Some(0);
    }
    let qc: Vec<char> = q.to_lowercase().chars().collect();
    let hc: Vec<char> = haystack.to_lowercase().chars().collect();
    let (mut qi, mut score, mut prev) = (0usize, 0i32, None);
    for (hi, &ch) in hc.iter().enumerate() {
        if qi < qc.len() && ch == qc[qi] {
            let boundary = if hi == 0 {
                18
            } else if matches!(hc[hi - 1], '/' | '-' | '_' | ' ' | ':' | '.') {
                12
            } else {
                0
            };
            let run = if prev == Some(hi.saturating_sub(1)) {
                15
            } else {
                0
            };
            score += 10 + boundary + run;
            prev = Some(hi);
            qi += 1;
        }
    }
    (qi == qc.len()).then(|| score - (hc.len().min(80) as i32 / 4))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigatorHitMap {
    pub popup_rect: Rect,
    pub filter_rect: Option<Rect>,
    pub rows: Vec<(Rect, usize)>,
    pub cursor_pos: Option<(u16, u16)>,
}
impl NavigatorHitMap {
    pub fn clear(&mut self) {
        self.popup_rect = Rect::default();
        self.filter_rect = None;
        self.rows.clear();
        self.cursor_pos = None;
    }
    pub fn in_rect(r: Rect, col: u16, row: u16) -> bool {
        r.width > 0
            && r.height > 0
            && col >= r.x
            && col < r.right()
            && row >= r.y
            && row < r.bottom()
    }
    pub fn row_at(&self, col: u16, row: u16) -> Option<usize> {
        self.rows
            .iter()
            .find(|(r, _)| Self::in_rect(*r, col, row))
            .map(|(_, i)| *i)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigatorState {
    pub mode: NavigatorMode,
    pub query: String,
    pub attention_filter: AttentionFilter,
    pub entries: Vec<NavigatorEntry>,
    pub base_dir: PathBuf,
    dir_entries: Vec<NavigatorEntry>,
    filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    pub error: Option<String>,
    pub glyph_set: AttentionGlyphSet,
    pub unicode: bool,
}
impl NavigatorState {
    pub fn new(entries: Vec<NavigatorEntry>, base_dir: PathBuf) -> Self {
        let mut s = Self {
            mode: NavigatorMode::All,
            query: String::new(),
            attention_filter: AttentionFilter::All,
            entries,
            base_dir,
            dir_entries: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            error: None,
            glyph_set: AttentionGlyphSet::Dots,
            unicode: true,
        };
        s.recompute();
        s
    }
    pub fn open_directory(base_dir: &Path) -> Self {
        let mut s = Self::new(Vec::new(), base_dir.to_path_buf());
        s.set_mode(NavigatorMode::Directory);
        s
    }
    pub fn set_mode(&mut self, mode: NavigatorMode) {
        (self.mode, self.error, self.selected, self.scroll) = (mode, None, 0, 0);
        self.query = if mode == NavigatorMode::Directory {
            self.base_dir.display().to_string()
        } else {
            String::new()
        };
        self.recompute();
    }
    pub fn cycle_attention_filter(&mut self) {
        self.attention_filter = self.attention_filter.next();
        (self.selected, self.scroll) = (0, 0);
        self.recompute();
    }
    pub fn active_entries(&self) -> &[NavigatorEntry] {
        match self.mode {
            NavigatorMode::All => &self.entries,
            NavigatorMode::Directory => &self.dir_entries,
        }
    }
    pub fn visible_count(&self) -> usize {
        self.filtered.len()
    }
    pub fn visible_entry(&self, idx: usize) -> Option<&NavigatorEntry> {
        self.active_entries().get(*self.filtered.get(idx)?)
    }
    pub fn recompute(&mut self) {
        self.filtered.clear();
        match self.mode {
            NavigatorMode::All => {
                let mut scored: Vec<(i32, u8, usize)> = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| {
                        if self.attention_filter != AttentionFilter::All
                            && !self.attention_filter.matches(e.attention?)
                        {
                            return None;
                        }
                        let hay = if e.subtitle.is_empty() {
                            e.title.clone()
                        } else {
                            format!("{} {}", e.title, e.subtitle)
                        };
                        let pr = e.attention.map_or(0, Attention::priority);
                        Some((fuzzy_score(&self.query, &hay)?, pr, i))
                    })
                    .collect();
                scored.sort_by_key(|&(sc, pr, i)| (Reverse(sc), Reverse(pr), i));
                self.filtered = scored.into_iter().map(|(_, _, i)| i).collect();
            }
            NavigatorMode::Directory => {
                let res = resolve_directory_entries(&self.query, &self.base_dir);
                self.error = res.error;
                self.dir_entries = res
                    .entries
                    .into_iter()
                    .map(|path| {
                        let title = path.file_name().map_or_else(
                            || path.display().to_string(),
                            |s| format!("{}/", s.to_string_lossy()),
                        );
                        let subtitle = path.display().to_string();
                        NavigatorEntry {
                            kind: NavigatorEntryKind::Directory { path },
                            title,
                            subtitle,
                            attention: None,
                        }
                    })
                    .collect();
                self.filtered = (0..self.dir_entries.len()).collect();
            }
        }
        if self.filtered.is_empty() {
            (self.selected, self.scroll) = (0, 0);
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
    }
    fn activate(&mut self) -> NavigatorAction {
        use {NavigatorAction as A, NavigatorEntryKind as K};
        if self.mode == NavigatorMode::Directory {
            if let Some(NavigatorEntry {
                kind: K::Directory { path },
                ..
            }) = self.visible_entry(self.selected)
                && validate_directory_input(&self.query, &self.base_dir).is_err()
            {
                return A::OpenDirectory(path.clone());
            }
            return match validate_directory_input(&self.query, &self.base_dir) {
                Ok(p) => A::OpenDirectory(p),
                Err(e) => {
                    self.error = Some(e);
                    A::None
                }
            };
        }
        match self.visible_entry(self.selected).map(|e| &e.kind) {
            Some(K::Workspace { workspace_id, .. }) => A::JumpWorkspace {
                workspace_id: workspace_id.clone(),
            },
            Some(K::Page {
                workspace_id,
                page_id,
            }) => A::JumpPage {
                workspace_id: workspace_id.clone(),
                page_id: page_id.clone(),
            },
            Some(K::Pane {
                workspace_id,
                page_id,
                pane_id,
            }) => A::JumpPane {
                workspace_id: workspace_id.clone(),
                page_id: page_id.clone(),
                pane_id: pane_id.clone(),
            },
            Some(K::Agent { agent_id, .. }) => A::JumpAgent {
                agent_id: agent_id.clone(),
            },
            Some(K::Directory { path }) => A::OpenDirectory(path.clone()),
            None => A::None,
        }
    }
    pub fn handle_key(&mut self, key: KeyEvent) -> NavigatorAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => return NavigatorAction::Dismiss,
                KeyCode::Char('t') => {
                    let next = if self.mode == NavigatorMode::All {
                        NavigatorMode::Directory
                    } else {
                        NavigatorMode::All
                    };
                    self.set_mode(next);
                }
                KeyCode::Char('f') if self.mode == NavigatorMode::All => {
                    self.cycle_attention_filter()
                }
                KeyCode::Char('u') => {
                    self.query.clear();
                    self.error = None;
                    self.recompute();
                }
                KeyCode::Char('w') => {
                    self.query = if self.mode == NavigatorMode::Directory {
                        parent_path_string(&self.query, &self.base_dir)
                    } else {
                        self.query
                            .trim_end()
                            .rsplit_once(' ')
                            .map(|(h, _)| format!("{h} "))
                            .unwrap_or_default()
                    };
                    self.recompute();
                }
                KeyCode::Char('p') => self.selected = self.selected.saturating_sub(1),
                KeyCode::Char('n') if !self.filtered.is_empty() => {
                    self.selected = (self.selected + 1).min(self.filtered.len() - 1);
                }
                _ => {}
            }
            return NavigatorAction::None;
        }
        match key.code {
            KeyCode::Esc => return NavigatorAction::Dismiss,
            KeyCode::Enter => return self.activate(),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down if !self.filtered.is_empty() => {
                self.selected = (self.selected + 1).min(self.filtered.len() - 1);
            }
            KeyCode::Tab if self.mode == NavigatorMode::All => self.cycle_attention_filter(),
            KeyCode::Tab | KeyCode::Right if self.mode == NavigatorMode::Directory => {
                if let Some(NavigatorEntry {
                    kind: NavigatorEntryKind::Directory { path },
                    ..
                }) = self.visible_entry(self.selected)
                {
                    self.query = path.display().to_string();
                    self.recompute();
                } else if key.code == KeyCode::Tab {
                    match complete_directory_input(&self.query, &self.base_dir) {
                        Ok(p) => {
                            self.query = p.display().to_string();
                            self.recompute();
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            KeyCode::Left if self.mode == NavigatorMode::Directory => {
                self.query = parent_path_string(&self.query, &self.base_dir);
                self.recompute();
            }
            KeyCode::Backspace => {
                if let Some((i, _)) = self.query.grapheme_indices(true).next_back() {
                    self.query.truncate(i);
                    self.recompute();
                }
            }
            KeyCode::Char(c) if !c.is_control() => {
                self.query.push(c);
                self.error = None;
                self.recompute();
            }
            _ => {}
        }
        NavigatorAction::None
    }
    pub fn handle_mouse(&mut self, ev: MouseEvent, hits: &NavigatorHitMap) -> NavigatorAction {
        match ev.kind {
            MouseEventKind::Moved => {
                if let Some(i) = hits.row_at(ev.column, ev.row) {
                    self.selected = i;
                }
                NavigatorAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !NavigatorHitMap::in_rect(hits.popup_rect, ev.column, ev.row) {
                    return NavigatorAction::Dismiss;
                }
                if hits
                    .filter_rect
                    .is_some_and(|r| NavigatorHitMap::in_rect(r, ev.column, ev.row))
                {
                    self.cycle_attention_filter();
                    return NavigatorAction::None;
                }
                if let Some(i) = hits.row_at(ev.column, ev.row) {
                    self.selected = i;
                    return self.activate();
                }
                NavigatorAction::None
            }
            MouseEventKind::ScrollUp => {
                self.selected = self.selected.saturating_sub(1);
                NavigatorAction::None
            }
            MouseEventKind::ScrollDown => {
                if !self.filtered.is_empty() {
                    self.selected = (self.selected + 1).min(self.filtered.len() - 1);
                }
                NavigatorAction::None
            }
            _ => NavigatorAction::None,
        }
    }
}

pub struct NavigatorWidget<'a>(&'a mut NavigatorState, &'a TuiTheme);
impl<'a> NavigatorWidget<'a> {
    pub fn new(state: &'a mut NavigatorState, theme: &'a TuiTheme) -> Self {
        Self(state, theme)
    }
}
impl StatefulWidget for NavigatorWidget<'_> {
    type State = NavigatorHitMap;
    fn render(self, area: Rect, buf: &mut Buffer, hits: &mut Self::State) {
        render_navigator(self.0, self.1, area, buf, hits);
    }
}

pub fn render_navigator(
    s: &mut NavigatorState,
    t: &TuiTheme,
    surface: Rect,
    buf: &mut Buffer,
    hits: &mut NavigatorHitMap,
) {
    hits.clear();
    let clip = surface.intersection(*buf.area());
    let _ = apply_backdrop_dim(OverlayKind::Navigator, clip, buf);
    let Some(pop) = centered_popup_rect(clip, NAVIGATOR_MAX_WIDTH, NAVIGATOR_MAX_HEIGHT) else {
        return;
    };
    hits.popup_rect = pop;
    let bg = t.elevated_style();
    for y in pop.y..pop.bottom() {
        for x in pop.x..pop.right() {
            buf[(x, y)].set_symbol(" ").set_style(bg);
        }
    }
    let bst = Style::default()
        .fg(t.focus_accent_color())
        .bg(bg.bg.unwrap_or(t.canvas_bg()));
    draw_box(buf, pop, s.unicode, bst);
    let title = if s.mode == NavigatorMode::Directory {
        " Go to · Folder "
    } else {
        " Go to "
    };
    if pop.width > 4 {
        let av = usize::from(pop.width - 4);
        let ts = Style::default()
            .fg(t.focus_accent_color())
            .add_modifier(Modifier::BOLD);
        buf.set_stringn(
            pop.x + 2,
            pop.y,
            truncate_end_width(title, av, s.unicode),
            av,
            ts,
        );
    }
    if s.mode == NavigatorMode::All && pop.width > 20 {
        let pill = format!(" [{}] ", s.attention_filter.label());
        let pw = pill.width() as u16;
        let px = pop.right().saturating_sub(pw + 2);
        if px > pop.x + 10 {
            let ps = if s.attention_filter == AttentionFilter::All {
                t.dim_style()
            } else {
                t.badge_style(BadgeKind::Mode)
            };
            buf.set_stringn(px, pop.y, &pill, usize::from(pw), ps);
            hits.filter_rect = Some(Rect::new(px, pop.y, pw, 1));
        }
    }
    if pop.width < 4 || pop.height < 4 {
        return;
    }
    let inner = Rect::new(pop.x + 1, pop.y + 1, pop.width - 2, pop.height - 2);
    let spec = ModalStackSpec {
        header_height: 1,
        footer_height: 1,
        actions_height: 0,
        gap: 0,
    };
    let areas = modal_stack_areas(inner, spec);
    let prompt = if s.mode == NavigatorMode::Directory {
        "path> "
    } else {
        "> "
    };
    let qb = usize::from(areas.header_text.width).saturating_sub(prompt.width());
    let sq = if s.mode == NavigatorMode::Directory {
        visible_path(&s.query, qb)
    } else {
        truncate_end_width(&s.query, qb, s.unicode)
    };
    let line = format!("{prompt}{sq}");
    let qst = Style::default()
        .fg(t.adaptive().text_fg)
        .add_modifier(Modifier::BOLD);
    buf.set_stringn(
        areas.header_text.x,
        areas.header_text.y,
        &line,
        usize::from(areas.header_text.width),
        qst,
    );
    let cx = areas
        .header_text
        .x
        .saturating_add(line.width() as u16)
        .min(areas.header_text.right().saturating_sub(1));
    hits.cursor_pos = Some((cx, areas.header_text.y));

    let (list_h, total) = (usize::from(areas.content.height), s.visible_count());
    if list_h > 0 {
        s.scroll = s
            .scroll
            .min(s.selected)
            .max(s.selected.saturating_sub(list_h - 1));
        let has_sb = total > list_h && areas.content.width > 4;
        let rw = areas.content.width - u16::from(has_sb);
        if total == 0 {
            let msg = if s.mode == NavigatorMode::Directory {
                "  (no subfolders; Enter opens this path)"
            } else {
                "  no matching workspaces, panes, or agents"
            };
            buf.set_stringn(
                areas.content.x,
                areas.content.y,
                msg,
                usize::from(rw),
                t.dim_style(),
            );
        } else {
            for off in 0..list_h {
                let idx = s.scroll + off;
                let Some(e) = s.visible_entry(idx) else { break };
                let y = areas.content.y + off as u16;
                let rs = if idx == s.selected {
                    t.active_row_style()
                } else {
                    bg
                };
                for x in areas.content.x..areas.content.x + rw {
                    buf[(x, y)].set_symbol(" ").set_style(rs);
                }
                let (mut col, rr) = (areas.content.x + 1, areas.content.x + rw);
                if let Some(att) = e.attention {
                    buf.set_stringn(
                        col,
                        y,
                        badge_glyph(att, s.glyph_set),
                        2,
                        rs.patch(t.attention_style(att)),
                    );
                }
                col = col.saturating_add(2);
                let tag = format!("[{}] ", e.kind.tag());
                let tw = tag.width() as u16;
                if col + tw < rr {
                    buf.set_stringn(col, y, &tag, usize::from(tw), rs.patch(t.dim_style()));
                    col += tw;
                }
                let ta = usize::from(rr.saturating_sub(col));
                let ts = truncate_end_width(&e.title, ta, s.unicode);
                buf.set_stringn(col, y, &ts, ta, rs);
                col = col.saturating_add(ts.width() as u16 + 2);
                if col < rr && !e.subtitle.is_empty() {
                    let sa = usize::from(rr.saturating_sub(col));
                    let sub = truncate_end_width(&e.subtitle, sa, s.unicode);
                    buf.set_stringn(col, y, sub, sa, rs.patch(t.dim_style()));
                }
                hits.rows.push((Rect::new(areas.content.x, y, rw, 1), idx));
            }
        }
        if has_sb {
            let off_bottom = total.saturating_sub(list_h).saturating_sub(s.scroll);
            let m = ScrollbarMetrics::compute(list_h, total, off_bottom, areas.content.height);
            render_slim_scrollbar(areas.content, m.as_ref(), true, t, buf);
        }
    }
    if let Some(f) = areas.footer {
        let (txt, st) = if let Some(err) = s.error.as_deref() {
            (format!(" ! {err}"), t.error_style())
        } else if s.mode == NavigatorMode::Directory {
            (
                " Enter open · Tab complete · Ctrl-W parent · Ctrl-T all · Esc close".into(),
                t.dim_style(),
            )
        } else {
            (
                " Enter jump · Tab filter · Ctrl-T folder · Esc close".into(),
                t.dim_style(),
            )
        };
        let av = usize::from(f.width);
        buf.set_stringn(f.x, f.y, truncate_end_width(&txt, av, s.unicode), av, st);
    }
}

fn draw_box(buf: &mut Buffer, r: Rect, unicode: bool, style: Style) {
    if r.width < 2 || r.height < 2 {
        return;
    }
    let (tl, tr, bl, br, h, v) = if unicode {
        ("┌", "┐", "└", "┘", "─", "│")
    } else {
        ("+", "+", "+", "+", "-", "|")
    };
    let s = if style.bg == Some(Color::Reset) {
        Style::default().fg(style.fg.unwrap_or(Color::Reset))
    } else {
        style
    };
    buf[(r.x, r.y)].set_symbol(tl).set_style(s);
    buf[(r.right() - 1, r.y)].set_symbol(tr).set_style(s);
    buf[(r.x, r.bottom() - 1)].set_symbol(bl).set_style(s);
    buf[(r.right() - 1, r.bottom() - 1)]
        .set_symbol(br)
        .set_style(s);
    for x in (r.x + 1)..(r.right() - 1) {
        buf[(x, r.y)].set_symbol(h).set_style(s);
        buf[(x, r.bottom() - 1)].set_symbol(h).set_style(s);
    }
    for y in (r.y + 1)..(r.bottom() - 1) {
        buf[(r.x, y)].set_symbol(v).set_style(s);
        buf[(r.right() - 1, y)].set_symbol(v).set_style(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    fn entries() -> Vec<NavigatorEntry> {
        vec![
            NavigatorEntry {
                kind: NavigatorEntryKind::Workspace {
                    workspace_id: "ws-core".into(),
                    is_worktree: false,
                },
                title: "zenpi-core".into(),
                subtitle: "Local · main".into(),
                attention: Some(Attention::IdleSeen),
            },
            NavigatorEntry {
                kind: NavigatorEntryKind::Agent {
                    agent_id: "ag-audit".into(),
                    headless: true,
                },
                title: "security-audit".into(),
                subtitle: "gpu-box".into(),
                attention: Some(Attention::Blocked),
            },
            NavigatorEntry {
                kind: NavigatorEntryKind::Agent {
                    agent_id: "ag-build".into(),
                    headless: true,
                },
                title: "rust-builder".into(),
                subtitle: "Local".into(),
                attention: Some(Attention::DoneUnseen),
            },
            NavigatorEntry {
                kind: NavigatorEntryKind::Pane {
                    workspace_id: "ws-core".into(),
                    page_id: "pg-1".into(),
                    pane_id: "pane-pty".into(),
                },
                title: "Shell PTY".into(),
                subtitle: "Main".into(),
                attention: Some(Attention::Working),
            },
        ]
    }

    #[test]
    fn fuzzy_match_attention_filter_and_non_dimmed_bounds() {
        assert!(
            fuzzy_score("saud", "security-audit").is_some()
                && fuzzy_score("xyz", "security-audit").is_none()
        );
        let mut nav = NavigatorState::new(entries(), PathBuf::from("/tmp"));
        assert_eq!(nav.visible_entry(0).unwrap().title, "security-audit");

        for (expected, count) in [
            (AttentionFilter::Blocked, 1),
            (AttentionFilter::Done, 1),
            (AttentionFilter::Working, 1),
            (AttentionFilter::Idle, 1),
            (AttentionFilter::All, 4),
        ] {
            nav.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            assert_eq!(
                (nav.attention_filter, nav.visible_count()),
                (expected, count)
            );
        }
        for ch in "spty".chars() {
            nav.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let act = nav.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            act,
            NavigatorAction::JumpPane {
                workspace_id: "ws-core".into(),
                page_id: "pg-1".into(),
                pane_id: "pane-pty".into(),
            }
        );
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let (mut buf, mut hits) = (
            Buffer::empty(Rect::new(0, 0, 200, 60)),
            NavigatorHitMap::default(),
        );
        render_navigator(
            &mut nav,
            &theme,
            Rect::new(0, 0, 200, 60),
            &mut buf,
            &mut hits,
        );
        assert!(
            hits.popup_rect.width <= NAVIGATOR_MAX_WIDTH
                && hits.popup_rect.height <= NAVIGATOR_MAX_HEIGHT
        );
        assert!(!buf[(0, 0)].modifier.contains(Modifier::DIM) && hits.cursor_pos.is_some());
    }

    #[test]
    fn ctrl_t_directory_mode_integrates_directory_picker() {
        let root = std::env::temp_dir().join(format!("zenpi-nav-dir-{}", std::process::id()));
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("gamma")).unwrap();

        let mut nav = NavigatorState::new(entries(), root.clone());
        nav.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(
            (nav.mode, nav.visible_count()),
            (NavigatorMode::Directory, 2)
        );
        nav.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for ch in "ga".chars() {
            nav.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(
            nav.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            NavigatorAction::OpenDirectory(root.join("gamma"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
