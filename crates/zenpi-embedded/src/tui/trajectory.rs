//! v4-themed 3-level Trajectory Viewer (`Alt-T`, `/trajectory`, `ZPT-010`).
//!
//! Centered [`OverlayKind::BlockingModal`] built strictly on [`TuiTheme`],
//! [`crate::tui::overlay`], and [`crate::tui::cells`] with zero hardcoded ANSI
//! palette colors, lazy worker loading, a 4 MiB worker journal cap, and the
//! `00984ff1` idle timeline horizon fix.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use crate::synergy::agent_graph::AgentStatus;
use crate::trajectory::{Trajectory, TrajectoryStats, format_duration_ms, format_offset_ms};
use crate::tui::app::TuiAction;
use crate::tui::cells::{
    PaneBorderItem, PaneBorderStyle, PaneBordersConfig, render_pane_borders,
    scrollbar_gutter_width, truncate_end,
};
use crate::tui::overlay::{
    ModalStackSpec, OverlayKind, apply_backdrop_dim, centered_popup_rect, modal_stack_areas,
};
use crate::tui::theme::{BadgeKind, TuiTheme};
use crate::tui::trajectory_view::{
    agent_row_line, content_section, draw_scrollbar, fill_area, help_lines, inspector_line_style,
    metrics_section, pick, record_line, stats_line,
};

/// Maximum worker journal size synchronously inspectable on the TUI thread (4 MiB).
pub const MAX_WORKER_TRAJECTORY_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrajectoryLevel {
    #[default]
    Agents,
    Records,
    Inspector,
}

/// One agent shown in the L1 overview: master or a DAG/dashboard worker.
#[derive(Debug, Clone)]
pub struct AgentSource {
    pub name: String,
    pub tree: String,
    pub status: AgentStatus,
    pub session: Option<PathBuf>,
    pub trajectory: Option<Trajectory>,
    pub started_ms: Option<u64>,
    pub updated_ms: Option<u64>,
}

pub(crate) enum ViewerKey {
    Stay,
    Close { interrupt_if_busy: bool },
    Action(TuiAction),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum InspectorTab {
    #[default]
    Content,
    Metrics,
    Raw,
}

impl InspectorTab {
    const ALL: [Self; 3] = [Self::Content, Self::Metrics, Self::Raw];
    const fn label(self) -> &'static str {
        match self {
            Self::Content => "Content",
            Self::Metrics => "Metrics",
            Self::Raw => "Raw",
        }
    }
    const fn step(self, fwd: bool) -> Self {
        match (self, fwd) {
            (Self::Content, true) | (Self::Raw, false) => Self::Metrics,
            (Self::Metrics, true) | (Self::Content, false) => Self::Raw,
            (Self::Raw, true) | (Self::Metrics, false) => Self::Content,
        }
    }
}

#[derive(Debug, Clone)]
struct AgentEntry {
    source: AgentSource,
    load_error: Option<String>,
}

impl AgentEntry {
    fn ensure_loaded(&mut self) {
        if self.source.trajectory.is_some() || self.load_error.is_some() {
            return;
        }
        let Some(path) = self.source.session.as_ref() else {
            return;
        };
        let len = match std::fs::metadata(path) {
            Ok(m) => m.len(),
            Err(e) => return self.load_error = Some(e.to_string()),
        };
        if len > MAX_WORKER_TRAJECTORY_BYTES {
            self.load_error = Some(format!("journal exceeds 4 MiB ({len} bytes); skipped"));
            return;
        }
        match crate::session::inspect_session(path) {
            Ok(insp) => {
                let active = is_active_status(self.source.status);
                let root = active
                    .then(|| crate::trajectory::open_root(&insp.turns))
                    .flatten();
                self.source.trajectory = Some(Trajectory::from_turns(&insp.turns, root));
            }
            Err(e) => self.load_error = Some(e.to_string()),
        }
    }

    fn is_active(&self) -> bool {
        let live = self
            .source
            .trajectory
            .as_ref()
            .is_some_and(Trajectory::in_progress);
        is_active_status(self.source.status) || live
    }

    fn time_bounds(&self) -> (Option<u64>, Option<u64>) {
        let t = self.source.trajectory.as_ref();
        let s = t
            .and_then(Trajectory::started_ms)
            .or(self.source.started_ms)
            .or(self.source.updated_ms);
        let e = t
            .and_then(Trajectory::ended_ms)
            .or(self.source.updated_ms)
            .or(s);
        (s, e)
    }
}

const fn is_active_status(s: AgentStatus) -> bool {
    matches!(s, AgentStatus::Running | AgentStatus::WaitingApproval)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Turn(usize),
    Record(usize),
}

#[derive(Debug, Clone, Default)]
struct Search {
    query: String,
    editing: bool,
    matches: Vec<usize>,
    current: usize,
}

/// Interactive 3-level trajectory modal state.
#[derive(Debug, Clone, Default)]
pub struct TrajectoryViewer {
    agents: Vec<AgentEntry>,
    agent: usize,
    level: TrajectoryLevel,
    cursor: usize,
    scroll: usize,
    agent_scroll: usize,
    collapsed: BTreeSet<usize>,
    record: usize,
    tab: InspectorTab,
    inspector_scroll: usize,
    search: Option<Search>,
    help: bool,
    notice: Option<String>,
    page: usize,
    master_revision: u64,
}

impl TrajectoryViewer {
    /// Construct a viewer without eagerly parsing worker journals on the TUI thread.
    pub fn new(sources: Vec<AgentSource>, master_revision: u64) -> Self {
        let agents = sources
            .into_iter()
            .map(|source| AgentEntry {
                source,
                load_error: None,
            })
            .collect();
        Self {
            agents,
            page: 10,
            master_revision,
            ..Self::default()
        }
    }

    pub fn select_agent(mut self, index: usize) -> Self {
        self.agent = index.min(self.agents.len().saturating_sub(1));
        self
    }

    pub fn open_records(mut self) -> Self {
        if !self.agents.is_empty() {
            self.enter_records();
        }
        self
    }

    pub const fn level(&self) -> TrajectoryLevel {
        self.level
    }
    pub const fn master_revision(&self) -> u64 {
        self.master_revision
    }
    pub fn agents_len(&self) -> usize {
        self.agents.len()
    }
    pub fn selected_agent_error(&self) -> Option<&str> {
        self.agents.get(self.agent)?.load_error.as_deref()
    }

    /// Replace the master's trajectory while preserving tail auto-follow.
    pub fn sync_master(&mut self, revision: u64, trajectory: Trajectory, waiting_approval: bool) {
        self.master_revision = revision;
        let status = match (waiting_approval, trajectory.in_progress()) {
            (true, _) => AgentStatus::WaitingApproval,
            (false, true) => AgentStatus::Running,
            (false, false) => AgentStatus::Idle,
        };
        let (started_ms, updated_ms) = (trajectory.started_ms(), trajectory.ended_ms());
        if self.agents.is_empty() {
            if trajectory.is_empty() {
                return;
            }
            let source = AgentSource {
                name: "master".into(),
                tree: String::new(),
                status,
                session: None,
                trajectory: Some(trajectory),
                started_ms,
                updated_ms,
            };
            self.agents.push(AgentEntry {
                source,
                load_error: None,
            });
            self.agent = 0;
            self.enter_records();
            return;
        }
        let following = self.agent == 0 && self.cursor + 1 >= self.rows().len();
        let m = &mut self.agents[0];
        m.source.status = status;
        m.source.started_ms = started_ms.or(m.source.started_ms);
        m.source.updated_ms = updated_ms.or(m.source.updated_ms);
        m.source.trajectory = Some(trajectory);
        m.load_error = None;
        if self.agent != 0 {
            return;
        }
        let rows = self.rows().len();
        if following && self.level == TrajectoryLevel::Records {
            self.cursor = rows.saturating_sub(1);
        }
        self.cursor = self.cursor.min(rows.saturating_sub(1));
        self.record = self.record.min(
            self.trajectory()
                .map_or(0, Trajectory::len)
                .saturating_sub(1),
        );
        self.refresh_search();
    }

    fn trajectory(&self) -> Option<&Trajectory> {
        self.agents.get(self.agent)?.source.trajectory.as_ref()
    }

    fn rows(&self) -> Vec<Row> {
        let Some(t) = self.trajectory() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(t.len() + t.turns.len());
        for (i, g) in t.turns.iter().enumerate() {
            out.push(Row::Turn(i));
            if !self.collapsed.contains(&g.number) {
                out.extend(g.records.iter().map(|p| Row::Record(*p)));
            }
        }
        out
    }

    fn enter_records(&mut self) {
        if let Some(a) = self.agents.get_mut(self.agent) {
            a.ensure_loaded();
        }
        self.level = TrajectoryLevel::Records;
        self.collapsed.clear();
        self.search = None;
        self.cursor = self.rows().len().saturating_sub(1);
        self.scroll = 0;
    }

    fn enter_inspector(&mut self) {
        match self.rows().get(self.cursor).copied() {
            Some(Row::Record(p)) => {
                (self.record, self.level, self.inspector_scroll) =
                    (p, TrajectoryLevel::Inspector, 0);
            }
            Some(Row::Turn(idx)) => self.toggle_fold(idx),
            None => {}
        }
    }

    fn toggle_fold(&mut self, gi: usize) {
        let Some(num) = self
            .trajectory()
            .and_then(|t| t.turns.get(gi))
            .map(|g| g.number)
        else {
            return;
        };
        if !self.collapsed.remove(&num) {
            self.collapsed.insert(num);
        }
        self.cursor = self
            .rows()
            .iter()
            .position(|r| *r == Row::Turn(gi))
            .unwrap_or(0);
    }

    fn cursor_group(&self) -> Option<usize> {
        let t = self.trajectory()?;
        match self.rows().get(self.cursor)? {
            Row::Turn(i) => Some(*i),
            Row::Record(p) => {
                let turn = t.records.get(*p)?.turn;
                t.turns.iter().position(|g| g.number == turn)
            }
        }
    }

    fn reveal(&mut self, pos: usize) {
        let Some(num) = self
            .trajectory()
            .and_then(|t| t.records.get(pos))
            .map(|r| r.turn)
        else {
            return;
        };
        self.collapsed.remove(&num);
        if let Some(row) = self.rows().iter().position(|r| *r == Row::Record(pos)) {
            self.cursor = row;
        }
        if self.level == TrajectoryLevel::Inspector {
            (self.record, self.inspector_scroll) = (pos, 0);
        }
    }

    fn refresh_search(&mut self) {
        let Some(q) = self.search.as_ref().map(|s| s.query.clone()) else {
            return;
        };
        let matches = self.trajectory().map(|t| t.search(&q)).unwrap_or_default();
        if let Some(s) = self.search.as_mut() {
            s.current = s.current.min(matches.len().saturating_sub(1));
            s.matches = matches;
        }
    }

    fn jump_match(&mut self, fwd: bool) {
        let cur = self.current_record();
        let Some(s) = self.search.as_mut() else {
            self.notice = Some("no search: press / to search".into());
            return;
        };
        if s.matches.is_empty() {
            self.notice = Some(format!("no match for \"{}\"", s.query));
            return;
        }
        let n = s.matches.len();
        s.current = match cur.and_then(|c| s.matches.iter().position(|m| *m == c)) {
            Some(at) => (at + if fwd { 1 } else { n - 1 }) % n,
            None if fwd => s
                .matches
                .iter()
                .position(|m| cur.is_none_or(|c| *m > c))
                .unwrap_or(0),
            None => s
                .matches
                .iter()
                .rposition(|m| cur.is_none_or(|c| *m < c))
                .unwrap_or(n - 1),
        };
        let target = s.matches[s.current];
        self.reveal(target);
    }

    fn jump_cache_issue(&mut self) {
        let issues = self
            .trajectory()
            .map(Trajectory::cache_issues)
            .unwrap_or_default();
        let cur = self.current_record();
        let hit = issues.iter().copied().find(|p| cur.is_none_or(|c| *p > c));
        match hit.or_else(|| issues.first().copied()) {
            Some(pos) => self.reveal(pos),
            None => self.notice = Some("no KV-cache issues in this trajectory".into()),
        }
    }

    fn current_record(&self) -> Option<usize> {
        if self.level == TrajectoryLevel::Inspector {
            return Some(self.record);
        }
        match self.rows().get(self.cursor) {
            Some(Row::Record(p)) => Some(*p),
            _ => None,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ViewerKey {
        self.notice = None;
        if self.search.as_ref().is_some_and(|s| s.editing) {
            return self.search_key(key);
        }
        if self.help {
            self.help = false;
            return ViewerKey::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'C') if ctrl => {
                return ViewerKey::Close {
                    interrupt_if_busy: true,
                };
            }
            KeyCode::Char('q') if !ctrl => {
                return ViewerKey::Close {
                    interrupt_if_busy: false,
                };
            }
            KeyCode::Esc => match self.level {
                TrajectoryLevel::Agents => {
                    return ViewerKey::Close {
                        interrupt_if_busy: false,
                    };
                }
                TrajectoryLevel::Records if self.search.is_some() => self.search = None,
                TrajectoryLevel::Records => self.level = TrajectoryLevel::Agents,
                TrajectoryLevel::Inspector => {
                    self.level = TrajectoryLevel::Records;
                    self.reveal(self.record);
                }
            },
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('1' | 'a') => self.level = TrajectoryLevel::Agents,
            KeyCode::Char('2') if self.level == TrajectoryLevel::Inspector => {
                self.level = TrajectoryLevel::Records;
                self.reveal(self.record);
            }
            KeyCode::Char('2') if self.level == TrajectoryLevel::Agents => self.enter_records(),
            KeyCode::Char('3') if self.level == TrajectoryLevel::Records => self.enter_inspector(),
            KeyCode::Char('R') => self.reload_worker(),
            _ => return self.level_key(key),
        }
        ViewerKey::Stay
    }

    fn reload_worker(&mut self) {
        if let Some(a) = self.agents.get_mut(self.agent)
            && a.source.session.is_some()
            && self.agent != 0
        {
            (a.source.trajectory, a.load_error) = (None, None);
            a.ensure_loaded();
            self.notice = Some(match &a.load_error {
                Some(err) => format!("{}: {err}", a.source.name),
                None => format!("reloaded {}", a.source.name),
            });
        }
    }

    fn search_key(&mut self, key: KeyEvent) -> ViewerKey {
        let Some(s) = self.search.as_mut() else {
            return ViewerKey::Stay;
        };
        match key.code {
            KeyCode::Esc => self.search = None,
            KeyCode::Enter => {
                s.editing = false;
                if s.query.trim().is_empty() {
                    self.search = None;
                } else {
                    self.refresh_search();
                    self.jump_match(true);
                }
            }
            KeyCode::Backspace => {
                s.query.pop();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL) && s.query.len() < 256 =>
            {
                s.query.push(c);
            }
            _ => {}
        }
        ViewerKey::Stay
    }

    fn level_key(&mut self, key: KeyEvent) -> ViewerKey {
        let page = self.page.max(1);
        match self.level {
            TrajectoryLevel::Agents => {
                let last = self.agents.len().saturating_sub(1);
                if let Some(next) = step_index(self.agent, last, page, key.code) {
                    self.agent = next;
                } else if matches!(
                    key.code,
                    KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')
                ) && !self.agents.is_empty()
                {
                    self.enter_records();
                }
            }
            TrajectoryLevel::Records => {
                let last = self.rows().len().saturating_sub(1);
                if let Some(next) = step_index(self.cursor, last, page, key.code) {
                    self.cursor = next;
                } else {
                    match key.code {
                        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                            self.enter_inspector()
                        }
                        KeyCode::Left | KeyCode::Char('h') => self.level = TrajectoryLevel::Agents,
                        KeyCode::Char(' ') => {
                            if let Some(g) = self.cursor_group() {
                                self.toggle_fold(g);
                            }
                        }
                        KeyCode::Char('/') => {
                            self.search = Some(Search {
                                editing: true,
                                ..Search::default()
                            });
                        }
                        KeyCode::Char('n') => self.jump_match(true),
                        KeyCode::Char('N') => self.jump_match(false),
                        KeyCode::Char('c') => self.jump_cache_issue(),
                        _ => {}
                    }
                }
            }
            TrajectoryLevel::Inspector => {
                let recs = self.trajectory().map_or(0, Trajectory::len);
                if let Some(next) =
                    step_index(self.inspector_scroll, usize::MAX / 2, page, key.code)
                {
                    self.inspector_scroll = next;
                } else {
                    match key.code {
                        KeyCode::Tab => self.tab = self.tab.step(true),
                        KeyCode::BackTab => self.tab = self.tab.step(false),
                        KeyCode::Left | KeyCode::Char('h') if self.record > 0 => {
                            (self.record, self.inspector_scroll) = (self.record - 1, 0);
                        }
                        KeyCode::Right | KeyCode::Char('l') if self.record + 1 < recs => {
                            (self.record, self.inspector_scroll) = (self.record + 1, 0);
                        }
                        KeyCode::Char('n') => self.jump_match(true),
                        KeyCode::Char('N') => self.jump_match(false),
                        KeyCode::Char('c') => self.jump_cache_issue(),
                        KeyCode::Char('y') => {
                            let text = self.inspector_raw();
                            self.notice = Some(format!("copied {} section", self.tab.label()));
                            return ViewerKey::Action(TuiAction::Copy(text));
                        }
                        _ => {}
                    }
                }
            }
        }
        ViewerKey::Stay
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let code = match mouse.kind {
            MouseEventKind::ScrollDown => KeyCode::Down,
            MouseEventKind::ScrollUp => KeyCode::Up,
            _ => return,
        };
        for _ in 0..3 {
            let _ = self.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
    }

    fn breadcrumb(&self) -> String {
        let mut parts = vec!["Agents".to_owned()];
        if self.level != TrajectoryLevel::Agents
            && let Some(a) = self.agents.get(self.agent)
        {
            parts.push(a.source.name.clone());
            if let Some(r) = self
                .current_record()
                .and_then(|p| self.trajectory()?.records.get(p))
            {
                parts.push(format!("Turn {}", r.turn));
                parts.push(format!("#{}", r.index));
            } else if let Some(g) = self
                .cursor_group()
                .and_then(|i| self.trajectory()?.turns.get(i))
            {
                parts.push(format!("Turn {}", g.number));
            }
        }
        parts.join(" › ")
    }

    fn kv_badge(&self) -> (String, BadgeKind) {
        let stats = if self.level == TrajectoryLevel::Agents {
            let mut agg = TrajectoryStats::default();
            for t in self
                .agents
                .iter()
                .filter_map(|a| a.source.trajectory.as_ref())
            {
                agg.requests += t.stats.requests;
                agg.warnings += t.stats.warnings;
                agg.misses += t.stats.misses;
            }
            agg
        } else {
            self.trajectory()
                .map(|t| t.stats.clone())
                .unwrap_or_default()
        };
        match (stats.requests, stats.kv_issues()) {
            (0, _) => ("KV n/a".into(), BadgeKind::Cwd),
            (_, 0) => ("KV ✓".into(), BadgeKind::Ok),
            (_, n) if stats.misses > 0 => (format!("KV ✗ {n}"), BadgeKind::Error),
            (_, n) => (format!("KV ⚠ {n}"), BadgeKind::Warn),
        }
    }

    /// Render the blocking modal trajectory viewer into `buf`.
    pub fn render(
        &mut self,
        area: Rect,
        theme: &TuiTheme,
        unicode: bool,
        now_ms: u64,
        buf: &mut Buffer,
    ) -> Option<Rect> {
        let clip = area.intersection(*buf.area());
        if clip.width < 12 || clip.height < 6 {
            return None;
        }
        apply_backdrop_dim(OverlayKind::BlockingModal, clip, buf);
        let dw = clip.width.saturating_sub(4).max(24).min(clip.width);
        let dh = clip.height.saturating_sub(2).max(8).min(clip.height);
        let outer = centered_popup_rect(clip, dw, dh).unwrap_or(clip);
        fill_area(buf, outer, theme.elevated_style());

        let item = PaneBorderItem {
            rect: outer,
            focused: true,
            title: Some(format!("Trajectory [{}]", self.breadcrumb())),
        };
        let bstyle = PaneBorderStyle {
            config: PaneBordersConfig::Always,
            outer_borders: true,
            pane_gaps: false,
            unicode,
        };
        render_pane_borders(outer, &[item], bstyle, theme, buf);

        let (badge, bkind) = self.kv_badge();
        let btxt = format!(" {badge} ");
        let bw = btxt.width() as u16;
        if outer.width > bw + 6 {
            let bx = outer.right().saturating_sub(bw + 2);
            let st = theme.badge_style(bkind).add_modifier(Modifier::BOLD);
            buf.set_stringn(bx, outer.y, btxt, usize::from(bw), st);
        }

        let inner = Rect::new(
            outer.x + 1,
            outer.y + 1,
            outer.width.saturating_sub(2),
            outer.height.saturating_sub(2),
        );
        if inner.width < 16 || inner.height < 4 {
            return Some(outer);
        }
        let fh = u16::from(self.level != TrajectoryLevel::Agents) + 1;
        let spec = ModalStackSpec {
            header_height: 0,
            footer_height: fh,
            actions_height: 0,
            gap: 0,
        };
        let stack = modal_stack_areas(inner, spec);
        self.page = usize::from(stack.content.height).saturating_sub(2).max(1);
        if self.help {
            Paragraph::new(help_lines(theme)).render(stack.content, buf);
        } else {
            match self.level {
                TrajectoryLevel::Agents => self.render_agents(stack.content, theme, now_ms, buf),
                TrajectoryLevel::Records => self.render_records(stack.content, theme, buf),
                TrajectoryLevel::Inspector => self.render_inspector(stack.content, theme, buf),
            }
        }
        if let Some(footer) = stack.footer {
            self.render_footer(footer, theme, buf);
        }
        Some(outer)
    }

    fn render_agents(&mut self, area: Rect, theme: &TuiTheme, now_ms: u64, buf: &mut Buffer) {
        let gutter = scrollbar_gutter_width(true, false, area.width);
        let tw = area.width.saturating_sub(gutter).max(1);
        let text_area = Rect::new(area.x, area.y, tw, area.height);
        let width = usize::from(tw);
        let cols = format!(
            "  {:<16} {:<10} {:>5} {:>5} {:>8} {:>6} {:>5} {:>9}  ",
            "Agent", "Status", "Turns", "Reqs", "Tokens", "Cache", "KV", "Duration"
        );
        let bar_w = width.saturating_sub(cols.width()).max(4);
        let bounds: Vec<_> = self
            .agents
            .iter()
            .map(|a| {
                let (s, e) = a.time_bounds();
                (s, e, a.is_active())
            })
            .collect();
        let (origin, horizon) = compute_timeline_window(&bounds, now_ms);

        let bold = Style::default()
            .fg(theme.adaptive().text_fg)
            .add_modifier(Modifier::BOLD);
        let sep = Style::default().fg(theme.surface_dim_color());
        let mut lines = vec![
            Line::styled(truncate_end(&format!("{cols}Timeline"), width), bold),
            Line::styled("─".repeat(width), sep),
        ];
        if self.agents.is_empty() {
            let msg = "  No agent sessions yet. Send a prompt, then reopen with Alt-T.";
            lines.push(Line::styled(msg, theme.dim_style()));
            Paragraph::new(lines).render(text_area, buf);
            return;
        }
        let room = usize::from(area.height.saturating_sub(2)).max(1);
        self.agent = self.agent.min(self.agents.len().saturating_sub(1));
        self.agent_scroll = clamp_window(self.agent, self.agent_scroll, room);

        for (idx, a) in self
            .agents
            .iter()
            .enumerate()
            .skip(self.agent_scroll)
            .take(room)
        {
            lines.push(agent_row_line(
                &a.source,
                a.load_error.as_deref(),
                a.time_bounds(),
                a.is_active(),
                idx == self.agent,
                width,
                bar_w,
                origin,
                horizon,
                theme,
            ));
        }
        if origin < horizon && lines.len() + 2 <= usize::from(area.height) {
            lines.push(Line::raw(""));
            let dash = "─".repeat(bar_w.saturating_sub(18));
            let end_lbl = format_offset_ms(horizon, origin);
            let axis = format!("{:>p$}00:00:00 {dash} {end_lbl}", "", p = cols.width());
            lines.push(Line::styled(truncate_end(&axis, width), theme.dim_style()));
        }
        Paragraph::new(lines).render(text_area, buf);
        let track = Rect::new(
            area.right().saturating_sub(1),
            area.y + 2,
            1,
            area.height.saturating_sub(2),
        );
        draw_scrollbar(
            gutter,
            track,
            room,
            self.agents.len(),
            self.agent_scroll,
            theme,
            buf,
        );
    }

    fn render_records(&mut self, area: Rect, theme: &TuiTheme, buf: &mut Buffer) {
        let gutter = scrollbar_gutter_width(true, false, area.width);
        let tw = area.width.saturating_sub(gutter).max(1);
        let text_area = Rect::new(area.x, area.y, tw, area.height);
        let (width, height) = (usize::from(tw), usize::from(area.height));
        let Some(trajectory) = self.trajectory() else {
            let err = self
                .selected_agent_error()
                .unwrap_or("no trajectory loaded")
                .to_owned();
            Paragraph::new(Line::styled(err, theme.error_style())).render(text_area, buf);
            return;
        };
        if trajectory.is_empty() {
            let msg = "No records yet. Send a prompt to start a trajectory.";
            Paragraph::new(Line::styled(msg, theme.dim_style())).render(text_area, buf);
            return;
        }
        let rows = self.rows();
        self.cursor = self.cursor.min(rows.len().saturating_sub(1));
        self.scroll =
            clamp_window(self.cursor, self.scroll, height).min(rows.len().saturating_sub(height));
        let Some(t) = self.trajectory() else {
            return;
        };
        let origin = t.started_ms().unwrap_or(0);
        let matches: BTreeSet<usize> = self
            .search
            .as_ref()
            .map(|s| s.matches.iter().copied().collect())
            .unwrap_or_default();

        let mut lines = Vec::with_capacity(height);
        for (idx, row) in rows.iter().enumerate().skip(self.scroll).take(height) {
            let sel = idx == self.cursor;
            let base = pick(sel, theme.active_row_style(), theme.elevated_style());
            lines.push(match row {
                Row::Turn(gi) => {
                    let g = &t.turns[*gi];
                    let mark = if self.collapsed.contains(&g.number) {
                        "▸"
                    } else {
                        "▾"
                    };
                    let live = if g.in_progress { " · in progress" } else { "" };
                    let dur = format_duration_ms(g.duration_ms());
                    let off = format_offset_ms(g.started_ms, origin);
                    let txt = format!(
                        "{mark} Turn {} · {} records · {dur} · +{off}{live}",
                        g.number,
                        g.records.len()
                    );
                    Line::styled(truncate_end(&txt, width), base.add_modifier(Modifier::BOLD))
                }
                Row::Record(p) => record_line(
                    &t.records[*p],
                    origin,
                    width,
                    matches.contains(p),
                    sel,
                    theme,
                ),
            });
        }
        Paragraph::new(lines).render(text_area, buf);
        let track = Rect::new(area.right().saturating_sub(1), area.y, 1, area.height);
        draw_scrollbar(gutter, track, height, rows.len(), self.scroll, theme, buf);
    }

    fn render_inspector(&mut self, area: Rect, theme: &TuiTheme, buf: &mut Buffer) {
        let gutter = scrollbar_gutter_width(true, false, area.width);
        let tw = area.width.saturating_sub(gutter).max(1);
        let text_area = Rect::new(area.x, area.y, tw, area.height);
        let width = usize::from(tw);
        let mut tabs = vec![Span::raw(" ")];
        for tab in InspectorTab::ALL {
            let st = pick(
                tab == self.tab,
                theme.badge_style(BadgeKind::Mode),
                theme.dim_style(),
            );
            tabs.push(Span::styled(format!(" {} ", tab.label()), st));
            tabs.push(Span::raw(" "));
        }
        let body_h = usize::from(area.height.saturating_sub(2));
        let raw = self.inspector_raw();
        let win = crate::render::render_plain_window(
            &raw,
            width.saturating_sub(1).max(8),
            self.inspector_scroll,
            body_h.max(1),
        );
        self.inspector_scroll = win.offset;
        let sep = Line::styled(
            "─".repeat(width),
            Style::default().fg(theme.surface_dim_color()),
        );
        let mut body = vec![Line::from(tabs), sep];
        for line in win.lines.into_iter().take(body_h) {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let st = inspector_line_style(&text, theme);
            body.push(Line::styled(text, st));
        }
        Paragraph::new(body).render(text_area, buf);
        let track = Rect::new(
            area.right().saturating_sub(1),
            area.y + 2,
            1,
            area.height.saturating_sub(2),
        );
        draw_scrollbar(
            gutter,
            track,
            body_h,
            win.total_lines,
            self.inspector_scroll,
            theme,
            buf,
        );
    }

    fn inspector_raw(&self) -> String {
        let Some(t) = self.trajectory() else {
            return String::new();
        };
        let Some(r) = t.records.get(self.record) else {
            return "no record selected".into();
        };
        let origin = t.started_ms().unwrap_or(0);
        match self.tab {
            InspectorTab::Content => content_section(r),
            InspectorTab::Metrics => metrics_section(r, origin),
            InspectorTab::Raw => r
                .metadata
                .as_ref()
                .and_then(|m| serde_json::to_string_pretty(m).ok())
                .unwrap_or_else(|| "(no metadata)".into()),
        }
    }

    fn render_footer(&self, area: Rect, theme: &TuiTheme, buf: &mut Buffer) {
        let width = usize::from(area.width);
        let mut lines = Vec::new();
        if self.level != TrajectoryLevel::Agents
            && let Some(t) = self.trajectory()
        {
            let st = Style::default().fg(theme.focus_accent_color());
            lines.push(Line::styled(truncate_end(&stats_line(t, width), width), st));
        }
        let hint = if let Some(s) = self.search.as_ref().filter(|s| s.editing) {
            let q = Span::styled(
                format!("/{}▏", s.query),
                theme.warn_style().add_modifier(Modifier::BOLD),
            );
            Line::from(vec![
                q,
                Span::styled("  Enter search · Esc cancel", theme.dim_style()),
            ])
        } else if let Some(n) = &self.notice {
            Line::styled(truncate_end(n, width), theme.warn_style())
        } else {
            let keys = match self.level {
                TrajectoryLevel::Agents => {
                    "↑↓ select · Enter trajectory · R reload · ? help · Esc close"
                }
                TrajectoryLevel::Records => {
                    "↑↓ move · Enter inspect · Space fold · / search · n/N match · c next KV issue · a agents · Esc back"
                }
                TrajectoryLevel::Inspector => {
                    "Tab section · ←→ record · ↑↓ scroll · c next KV issue · y copy · Esc back"
                }
            };
            let mut spans = Vec::new();
            if let Some(s) = self.search.as_ref() {
                let pos = if s.matches.is_empty() {
                    0
                } else {
                    s.current + 1
                };
                spans.push(Span::styled(
                    format!("/{} {}/{} · ", s.query, pos, s.matches.len()),
                    theme.warn_style(),
                ));
            }
            spans.push(Span::styled(keys, theme.dim_style()));
            Line::from(spans)
        };
        lines.push(hint);
        let skip = lines.len().saturating_sub(usize::from(area.height));
        Paragraph::new(lines.into_iter().skip(skip).collect::<Vec<_>>()).render(area, buf);
    }
}

/// Compute `(origin, horizon)` for L1 timeline (`00984ff1` idle horizon fix).
pub fn compute_timeline_window(
    entries: &[(Option<u64>, Option<u64>, bool)],
    now_ms: u64,
) -> (u64, u64) {
    let origin = entries
        .iter()
        .filter_map(|(s, e, _)| s.or(*e))
        .min()
        .unwrap_or(now_ms);
    let any_active = entries.iter().any(|(_, _, a)| *a);
    let max_end = entries
        .iter()
        .filter_map(|(s, e, _)| e.or(*s))
        .max()
        .unwrap_or(origin);
    let horizon = if any_active {
        now_ms.max(max_end)
    } else {
        max_end.min(now_ms)
    };
    (origin, horizon)
}

/// Render one agent's timeline bar across `[origin, horizon]`.
pub fn render_timeline_bar(
    start: Option<u64>,
    stop: Option<u64>,
    active: bool,
    origin: u64,
    horizon: u64,
    width: usize,
) -> String {
    let Some(start) = start.or(stop) else {
        return "·".repeat(width);
    };
    let end = if active {
        horizon
    } else {
        stop.unwrap_or(start)
    };
    let span = horizon.saturating_sub(origin).max(1) as f64;
    let cell = |at: u64| ((at.saturating_sub(origin)) as f64 / span * width as f64) as usize;
    let from = cell(start).min(width.saturating_sub(1));
    let to = cell(end).clamp(from + 1, width);
    (0..width)
        .map(|i| {
            if (from..to).contains(&i) {
                '█'
            } else {
                '░'
            }
        })
        .collect()
}

fn step_index(cur: usize, last: usize, page: usize, code: KeyCode) -> Option<usize> {
    match code {
        KeyCode::Up | KeyCode::Char('k') => Some(cur.saturating_sub(1)),
        KeyCode::Down | KeyCode::Char('j') => Some(cur.saturating_add(1).min(last)),
        KeyCode::PageUp => Some(cur.saturating_sub(page)),
        KeyCode::PageDown => Some(cur.saturating_add(page).min(last)),
        KeyCode::Home | KeyCode::Char('g') => Some(0),
        KeyCode::End | KeyCode::Char('G') => Some(last),
        _ => None,
    }
}

const fn clamp_window(cursor: usize, scroll: usize, room: usize) -> usize {
    if cursor < scroll {
        cursor
    } else if cursor >= scroll + room {
        cursor + 1 - room
    } else {
        scroll
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}
