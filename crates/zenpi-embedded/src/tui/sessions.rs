//! Live Session Picker, Tree & Recovery Inspector pane (`ZPT-007`).
//!
//! Renders [`crate::session::SessionSummary`] rows with active selection,
//! turn/event counts, branch/replay metadata, recovery warning counters, slim
//! scrollbar, and typed [`SessionUiAction`] mutations.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::session::SessionSummary;
use crate::tui::app::TuiState;
use crate::tui::cells::{
    PaneBorderItem, PaneBorderStyle, PaneBordersConfig, ScrollbarMetrics, render_pane_borders,
    render_slim_scrollbar, scrollbar_gutter_width, truncate_end,
};
use crate::tui::overlay::{
    ModalStackSpec, OverlayKind, apply_backdrop_dim, centered_popup_rect, modal_stack_areas,
};
use crate::tui::theme::{BadgeKind, TuiTheme};
use crate::tui::workspace::inline_token;

/// Optional tree / replay presentation metadata attached to a [`SessionSummary`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRowMeta {
    pub branch_label: Option<String>,
    pub depth: u8,
    pub is_current: bool,
    pub replay_sequence: Option<u64>,
}

/// One session picker row combining durable [`SessionSummary`] and tree metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub summary: SessionSummary,
    pub meta: SessionRowMeta,
}

impl SessionRow {
    pub fn from_summary(summary: SessionSummary) -> Self {
        Self {
            summary,
            meta: SessionRowMeta::default(),
        }
    }

    pub fn display_name(&self) -> &str {
        self.summary
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&self.summary.session_id)
    }
}

/// Typed action emitted by [`SessionsPaneState::handle_key`] / `handle_mouse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionUiAction {
    None,
    Resume(String),
    NewSession,
    Fork(String),
    Refresh,
}

/// Hit targets recorded during render for mouse selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionsHitMap {
    pub list_area: Rect,
    pub row_ids: Vec<(u16, String)>,
}

/// Live Session Picker & Recovery Inspector state.
#[derive(Clone, Debug)]
pub struct SessionsPaneState {
    rows: Vec<SessionRow>,
    selected: usize,
    scroll: usize,
    unicode: bool,
    hits: SessionsHitMap,
}

impl Default for SessionsPaneState {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            unicode: true,
            hits: SessionsHitMap::default(),
        }
    }
}

impl SessionsPaneState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> &[SessionRow] {
        &self.rows
    }

    pub fn selected_row(&self) -> Option<&SessionRow> {
        self.rows.get(self.selected)
    }

    pub const fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    pub fn set_summaries(&mut self, summaries: Vec<SessionSummary>) {
        self.set_rows(
            summaries
                .into_iter()
                .map(SessionRow::from_summary)
                .collect(),
        );
    }

    pub fn set_rows(&mut self, rows: Vec<SessionRow>) {
        self.rows = rows;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.scroll = self.scroll.min(self.selected);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SessionUiAction {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                SessionUiAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.rows.is_empty() {
                    self.selected = (self.selected + 1).min(self.rows.len() - 1);
                }
                SessionUiAction::None
            }
            KeyCode::Enter => self
                .selected_row()
                .map(|r| SessionUiAction::Resume(r.summary.session_id.clone()))
                .unwrap_or(SessionUiAction::None),
            KeyCode::Char('n') => SessionUiAction::NewSession,
            KeyCode::Char('f') => self
                .selected_row()
                .map(|r| SessionUiAction::Fork(r.summary.session_id.clone()))
                .unwrap_or(SessionUiAction::None),
            KeyCode::Char('r') => SessionUiAction::Refresh,
            _ => SessionUiAction::None,
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> SessionUiAction {
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left)
                if rect_contains(self.hits.list_area, ev.column, ev.row) =>
            {
                if let Some((_, id)) = self.hits.row_ids.iter().find(|(y, _)| *y == ev.row)
                    && let Some(idx) = self.rows.iter().position(|r| &r.summary.session_id == id)
                {
                    let already = self.selected == idx;
                    self.selected = idx;
                    if already {
                        return SessionUiAction::Resume(id.clone());
                    }
                }
                SessionUiAction::None
            }
            MouseEventKind::ScrollUp if rect_contains(self.hits.list_area, ev.column, ev.row) => {
                self.selected = self.selected.saturating_sub(1);
                SessionUiAction::None
            }
            MouseEventKind::ScrollDown if rect_contains(self.hits.list_area, ev.column, ev.row) => {
                if !self.rows.is_empty() {
                    self.selected = (self.selected + 1).min(self.rows.len() - 1);
                }
                SessionUiAction::None
            }
            _ => SessionUiAction::None,
        }
    }

    /// Render the session list, tree prefixes, recovery badges, and inspector footer.
    pub fn render(&mut self, area: Rect, theme: &TuiTheme, focused: bool, buf: &mut Buffer) {
        self.hits = SessionsHitMap::default();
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
        if self.rows.is_empty() {
            let msg = truncate_end(
                "No sessions found (n: new)",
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

        let show_footer = clipped.height >= 4;
        let list_h = clipped
            .height
            .saturating_sub(if show_footer { 2 } else { 0 });
        let list_area = Rect::new(clipped.x, clipped.y, clipped.width, list_h);
        self.hits.list_area = list_area;

        let vis = usize::from(list_area.height);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis {
            self.scroll = self.selected + 1 - vis;
        }
        let max_off = self.rows.len().saturating_sub(vis);
        let gutter = scrollbar_gutter_width(true, false, list_area.width);
        let row_w = list_area.width.saturating_sub(gutter).max(1);

        for (i, row) in self.rows.iter().skip(self.scroll).take(vis).enumerate() {
            let abs = self.scroll + i;
            let y = list_area.y + i as u16;
            let active = abs == self.selected;
            let row_style = if active {
                theme.active_row_style()
            } else {
                canvas
            };
            for x in list_area.x..list_area.x + row_w {
                buf[(x, y)].set_symbol(" ").set_style(row_style);
            }

            let indent = if row.meta.depth > 0 {
                let pad = "  ".repeat(usize::from(row.meta.depth.saturating_sub(1).min(3)));
                let branch_g = if self.unicode { "└─ " } else { "\\- " };
                format!(" {pad}{branch_g}")
            } else if row.meta.is_current {
                if self.unicode { " ● " } else { " * " }.to_owned()
            } else {
                "   ".to_owned()
            };

            let counts = format!(
                "{}t · {}ev",
                row.summary.turn_count, row.summary.event_count
            );
            let mut right_meta = counts;
            if let Some(seq) = row.meta.replay_sequence {
                right_meta.push_str(&format!(" · #{seq}"));
            }
            if row.summary.recovery_warnings > 0 {
                right_meta.push_str(&format!(" !{}", row.summary.recovery_warnings));
            }
            let right_w = UnicodeWidthStr::width(right_meta.as_str()) as u16;

            let lead_style = if row.meta.is_current && !active {
                theme.ok_style()
            } else {
                row_style
            };
            let x1 = buf
                .set_stringn(list_area.x, y, &indent, usize::from(row_w), lead_style)
                .0;
            let name_budget = usize::from(
                (list_area.x + row_w)
                    .saturating_sub(x1)
                    .saturating_sub(if row_w > right_w + 10 { right_w + 2 } else { 0 }),
            );
            let mut label = row.display_name().to_owned();
            if let Some(br) = row.meta.branch_label.as_deref() {
                let icon = if self.unicode { "⎇ " } else { "br:" };
                label.push_str(&format!(" {icon}{br}"));
            }
            buf.set_stringn(
                x1,
                y,
                truncate_end(&label, name_budget),
                name_budget,
                row_style.add_modifier(if active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
            );

            if row_w > right_w + 10 {
                let rx = list_area.x + row_w - right_w - 1;
                let rst = if active {
                    row_style
                } else if row.summary.recovery_warnings > 0 {
                    theme.badge_style(BadgeKind::Warn)
                } else {
                    theme.dim_style()
                };
                buf.set_stringn(rx, y, &right_meta, usize::from(right_w), rst);
            }
            self.hits.row_ids.push((y, row.summary.session_id.clone()));
        }

        if gutter > 0 {
            let offset_from_bottom = max_off.saturating_sub(self.scroll);
            let metrics = ScrollbarMetrics::compute(
                vis,
                self.rows.len(),
                offset_from_bottom,
                list_area.height,
            );
            let track = Rect::new(list_area.right() - 1, list_area.y, 1, list_area.height);
            render_slim_scrollbar(track, metrics.as_ref(), focused, theme, buf);
        }

        if show_footer && let Some(sel) = self.selected_row() {
            let div_y = list_area.bottom();
            let hbar = if self.unicode { "─" } else { "-" };
            let hair = Style::default().fg(theme.surface_dim_color());
            for x in clipped.x..clipped.right() {
                buf[(x, div_y)].set_symbol(hbar).set_style(hair);
            }
            let detail = format!(
                " {} · seq:{} · handoffs:{} · warnings:{} ",
                sel.summary.session_id,
                sel.summary.next_seq,
                sel.summary.handoff_count,
                sel.summary.recovery_warnings,
            );
            let fy = div_y + 1;
            if fy < clipped.bottom() {
                buf.set_stringn(
                    clipped.x,
                    fy,
                    truncate_end(&detail, usize::from(clipped.width)),
                    usize::from(clipped.width),
                    theme.dim_style(),
                );
            }
        }
    }
}

/// Choice offered when `/new` is blocked by pending queued inputs or attachments.
///
/// Defaults fail-closed to `discard == false` (`Keep`) so pressing bare `Enter`
/// or `Esc` never destroys unsent user work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSessionChoice {
    pub project: String,
    pub inputs: Vec<(String, String)>,
    pub pending_attachments: usize,
    pub discard: bool,
}

/// Outcome of handling one key event while [`NewSessionChoice`] is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewSessionChoiceAction {
    None,
    Discard,
    Keep,
}

impl NewSessionChoice {
    pub fn new(project: String, inputs: Vec<(String, String)>, pending_attachments: usize) -> Self {
        Self {
            project,
            inputs,
            pending_attachments,
            discard: false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> NewSessionChoiceAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return NewSessionChoiceAction::Keep;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('2') => NewSessionChoiceAction::Keep,
            KeyCode::Char('1') => {
                self.discard = true;
                NewSessionChoiceAction::Discard
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.discard = true;
                NewSessionChoiceAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.discard = false;
                NewSessionChoiceAction::None
            }
            KeyCode::Enter => {
                if self.discard {
                    NewSessionChoiceAction::Discard
                } else {
                    NewSessionChoiceAction::Keep
                }
            }
            _ => NewSessionChoiceAction::None,
        }
    }
}

/// Render the centered `BlockingModal` asking whether to discard pending inputs
/// before starting `/new`. Uses strictly [`TuiTheme`] semantic styles.
pub fn render_new_session_choice(
    choice: &NewSessionChoice,
    area: Rect,
    theme: &TuiTheme,
    unicode: bool,
    buf: &mut Buffer,
) -> Option<Rect> {
    let preview_rows = choice.inputs.len().min(4)
        + usize::from(choice.inputs.len() > 4)
        + usize::from(choice.pending_attachments > 0);
    let desired_h = (10 + preview_rows).min(18) as u16;
    let desired_w = area.width.saturating_sub(8).clamp(44, 74);
    let outer = centered_popup_rect(area, desired_w, desired_h)?;
    if outer.width < 12 || outer.height < 8 {
        return None;
    }

    apply_backdrop_dim(OverlayKind::BlockingModal, area, buf);
    let bg = theme.elevated_style();
    let clipped = outer.intersection(*buf.area());
    for y in clipped.y..clipped.bottom() {
        for x in clipped.x..clipped.right() {
            buf[(x, y)].set_symbol(" ").set_style(bg);
        }
    }

    let n = choice.inputs.len();
    let header_title = match (n, choice.pending_attachments) {
        (0, a) => format!(
            "New session · {a} pending attachment{}",
            if a == 1 { "" } else { "s" }
        ),
        (i, 0) => format!(
            "New session · {i} pending input{}",
            if i == 1 { "" } else { "s" }
        ),
        (i, a) => format!("New session · {i} pending input(s) · {a} attachment(s)"),
    };
    render_pane_borders(
        outer,
        &[PaneBorderItem {
            rect: outer,
            title: Some(header_title.clone()),
            focused: true,
        }],
        PaneBorderStyle {
            config: PaneBordersConfig::Always,
            outer_borders: true,
            pane_gaps: false,
            unicode,
        },
        theme,
        buf,
    );

    let inner = Rect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );
    let stack = modal_stack_areas(
        inner,
        ModalStackSpec {
            header_height: 1,
            footer_height: 1,
            actions_height: 0,
            gap: 0,
        },
    );
    buf.set_stringn(
        stack.header_text.x,
        stack.header_text.y,
        truncate_end(&header_title, usize::from(stack.header_text.width)),
        usize::from(stack.header_text.width),
        theme.warn_style().add_modifier(Modifier::BOLD),
    );

    let mut y = stack.content.y;
    let max_y = stack.content.bottom();
    let content_x = stack.content.x.saturating_add(1);
    let content_w = usize::from(stack.content.width.saturating_sub(2));
    let bullet = if unicode { "•" } else { "*" };
    for (id, text) in choice.inputs.iter().take(4) {
        if y >= max_y {
            break;
        }
        let line = format!(" {bullet} {} ({id})", inline_token(text, 72));
        buf.set_stringn(
            content_x,
            y,
            truncate_end(&line, content_w),
            content_w,
            theme.dim_style(),
        );
        y += 1;
    }
    if choice.inputs.len() > 4 && y < max_y {
        let more = format!(" ... and {} more", choice.inputs.len() - 4);
        buf.set_stringn(
            content_x,
            y,
            truncate_end(&more, content_w),
            content_w,
            theme.dim_style(),
        );
        y += 1;
    }
    if choice.pending_attachments > 0 && y < max_y {
        let att = format!(
            " {bullet} {} pending attachment(s) will also be cleared if discarded",
            choice.pending_attachments
        );
        buf.set_stringn(
            content_x,
            y,
            truncate_end(&att, content_w),
            content_w,
            theme.warn_style(),
        );
        y += 1;
    }
    if y < max_y {
        y += 1;
    }
    if y < max_y {
        buf.set_stringn(
            content_x,
            y,
            truncate_end("Start a new session?", content_w),
            content_w,
            bg.add_modifier(Modifier::BOLD),
        );
        y += 1;
    }
    let pointer = if unicode { "❯" } else { ">" };
    let options = [
        (true, "1. Discard them and start a new session"),
        (false, "2. Keep them and cancel /new"),
    ];
    for (is_discard, label) in options {
        if y >= max_y {
            break;
        }
        let selected = choice.discard == is_discard;
        let style = if selected {
            theme.active_row_style().add_modifier(Modifier::BOLD)
        } else {
            bg
        };
        for x in stack.content.x..stack.content.right() {
            buf[(x, y)].set_symbol(" ").set_style(style);
        }
        let prefix = if selected { pointer } else { " " };
        let row = format!("{prefix} {label}");
        buf.set_stringn(
            content_x,
            y,
            truncate_end(&row, content_w),
            content_w,
            style,
        );
        y += 1;
    }

    if let Some(footer) = stack.footer {
        let hint = if unicode {
            " ↑↓ select · Enter confirm · 1-2 choose · Esc keep"
        } else {
            " Up/Dn select | Enter confirm | 1-2 choose | Esc keep"
        };
        buf.set_stringn(
            footer.x,
            footer.y,
            truncate_end(hint, usize::from(footer.width)),
            usize::from(footer.width),
            theme.dim_style(),
        );
    }
    Some(outer)
}

impl TuiState {
    /// Open the fail-closed `/new` pending-input discard choice modal.
    pub fn offer_new_session_choice(&mut self, project: String, inputs: Vec<(String, String)>) {
        self.offer_new_session_choice_with_attachments(project, inputs, 0);
    }

    /// Open the fail-closed `/new` choice modal with optional pending attachment count.
    pub fn offer_new_session_choice_with_attachments(
        &mut self,
        project: String,
        inputs: Vec<(String, String)>,
        pending_attachments: usize,
    ) {
        self.new_session_choice = Some(NewSessionChoice::new(project, inputs, pending_attachments));
        self.dirty = true;
    }

    /// Whether the `/new` discard choice modal is currently open for the active project.
    pub fn new_session_choice_open(&self) -> bool {
        self.new_session_choice
            .as_ref()
            .is_some_and(|c| c.project == self.active_project())
    }

    pub fn new_session_choice(&self) -> Option<&NewSessionChoice> {
        self.new_session_choice
            .as_ref()
            .filter(|c| c.project == self.active_project())
    }

    /// Take pending input IDs the user confirmed discarding before retrying `/new`.
    pub fn take_discard_before_new(&mut self, project: &str) -> Vec<String> {
        self.take_discard_before_new_with_attachments(project).0
    }

    /// Take pending input IDs and whether pending attachments should be cleared before `/new`.
    pub fn take_discard_before_new_with_attachments(
        &mut self,
        project: &str,
    ) -> (Vec<String>, bool) {
        if self
            .discard_before_new
            .as_ref()
            .is_some_and(|(p, _, _)| p == project)
            && let Some((_, ids, clear_att)) = self.discard_before_new.take()
        {
            return (ids, clear_att);
        }
        (Vec::new(), false)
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

    fn make_summary(id: &str, name: Option<&str>, turns: usize, warnings: usize) -> SessionSummary {
        SessionSummary {
            path: format!("/tmp/{id}.jsonl"),
            session_id: id.into(),
            name: name.map(str::to_owned),
            created_at_ms: 1_700_000_000_000,
            turn_count: turns,
            handoff_count: 1,
            handoff_record_count: 1,
            runtime_intent_count: 0,
            event_count: turns * 4,
            recovery_warnings: warnings,
            next_seq: (turns * 4 + 1) as u64,
        }
    }

    #[test]
    fn renders_summaries_branch_recovery_badges_and_emits_typed_actions() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut st = SessionsPaneState::new();
        st.set_rows(vec![
            SessionRow {
                summary: make_summary("sess-01", Some("main-work"), 5, 0),
                meta: SessionRowMeta {
                    branch_label: Some("feat/v4".into()),
                    depth: 0,
                    is_current: true,
                    replay_sequence: Some(21),
                },
            },
            SessionRow {
                summary: make_summary("sess-02", Some("fork-debug"), 2, 3),
                meta: SessionRowMeta {
                    branch_label: None,
                    depth: 1,
                    is_current: false,
                    replay_sequence: None,
                },
            },
        ]);

        let area = Rect::new(0, 0, 72, 8);
        let mut buf = Buffer::empty(area);
        st.render(area, &theme, true, &mut buf);
        let txt: String = (0..8)
            .map(|y| (0..72).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(txt.contains("main-work"));
        assert!(txt.contains("⎇ feat/v4"));
        assert!(txt.contains("5t · 20ev"));
        assert!(txt.contains("!3"));
        assert!(txt.contains("└─ fork-debug"));

        let k = |c| KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        assert_eq!(
            st.handle_key(k(KeyCode::Enter)),
            SessionUiAction::Resume("sess-01".into())
        );
        assert_eq!(
            st.handle_key(k(KeyCode::Char('n'))),
            SessionUiAction::NewSession
        );
        assert_eq!(st.handle_key(k(KeyCode::Down)), SessionUiAction::None);
        assert_eq!(
            st.handle_key(k(KeyCode::Char('f'))),
            SessionUiAction::Fork("sess-02".into())
        );
        assert_eq!(
            st.handle_key(k(KeyCode::Char('r'))),
            SessionUiAction::Refresh
        );
    }
}
