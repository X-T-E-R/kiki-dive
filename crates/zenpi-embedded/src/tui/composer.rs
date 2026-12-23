//! Multiline Unicode grapheme-safe composer docked at the bottom of active Chat.
//!
//! Separated by a subtle horizontal hairline `─`, leading `› ` prompt, quiet
//! placeholder when empty, zero permanent keybind-manual spam in borders.
//! Supports `Ctrl-J` multiline, word jump, kill/yank (`Ctrl-K`/`Ctrl-U`/`Ctrl-W`
//! /`Ctrl-Y`), folded large pastes (`PasteFold`, `Alt-Enter` expand), `Ctrl-R`
//! incremental history search, per-project draft preservation, `@file` & `/`
//! trigger detection, `!command` shell classification, busy streaming state, and
//! exact CJK/IME cursor positioning.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::tui::cells::truncate_end;
use crate::tui::theme::TuiTheme;

pub const MAX_COMPOSER_LINES: u16 = 8;
pub const LARGE_PASTE_CHARS: usize = 400;
pub const LARGE_PASTE_LINES: usize = 6;
pub const MAX_HISTORY_ENTRIES: usize = 256;
pub const PLACEHOLDER_TEXT: &str = "Ask a question or type / for commands…";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteFold {
    pub id: u64,
    pub start_byte: usize,
    pub end_byte: usize,
    pub char_count: usize,
    pub line_count: usize,
}
impl PasteFold {
    pub fn chip_label(&self) -> String {
        format!(
            "[Pasted #{} · {} chars, {}L]",
            self.id, self.char_count, self.line_count
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtTrigger {
    pub start_byte: usize,
    pub end_byte: usize,
    pub query: String,
    pub quoted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashTrigger {
    pub start_byte: usize,
    pub end_byte: usize,
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerSubmission {
    Prompt(String),
    SlashCommand(String),
    ShellCommand { raw: String, command: String },
}

pub fn classify_submission(raw: &str) -> Option<ComposerSubmission> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with('/') {
        return Some(ComposerSubmission::SlashCommand(t.to_owned()));
    }
    if let Some(rest) = t.strip_prefix('!') {
        let cmd = rest.trim().to_owned();
        if !cmd.is_empty() {
            return Some(ComposerSubmission::ShellCommand {
                raw: t.to_owned(),
                command: cmd,
            });
        }
    }
    Some(ComposerSubmission::Prompt(raw.to_owned()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyState {
    pub elapsed_secs: u64,
    pub label: String,
    pub waiting_approval: bool,
}
impl BusyState {
    pub fn thinking(elapsed_secs: u64) -> Self {
        Self {
            elapsed_secs,
            label: "thinking".into(),
            waiting_approval: false,
        }
    }
    pub fn waiting_approval() -> Self {
        Self {
            elapsed_secs: 0,
            label: "waiting for approval".into(),
            waiting_approval: true,
        }
    }
    pub fn formatted(&self, unicode: bool) -> String {
        if self.waiting_approval {
            format!(
                "{} {} · Alt-A review · y/n",
                if unicode { "⏸" } else { "||" },
                self.label
            )
        } else {
            format!(
                "{} {} {}s · Ctrl-C",
                if unicode { "◐" } else { "~" },
                self.label,
                self.elapsed_secs
            )
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    None,
    Changed,
    Submit(ComposerSubmission),
    CancelTurn,
    ExpandedFold(u64),
    OpenPalette,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProjectDraft {
    buffer: String,
    cursor: usize,
    folds: Vec<PasteFold>,
    next_fold_id: u64,
    scroll_row: usize,
    kill_ring: String,
    history: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReverseSearch {
    query: String,
    match_idx: Option<usize>,
    saved_buffer: String,
    saved_cursor: usize,
}

type WrappedRow = Vec<(String, bool)>;

#[derive(Clone, Debug)]
struct DisplaySeg {
    raw_start: usize,
    raw_end: usize,
    text: String,
    is_fold: bool,
}

#[derive(Clone, Debug)]
pub struct ComposerState {
    project_id: String,
    drafts: BTreeMap<String, ProjectDraft>,
    buffer: String,
    cursor: usize,
    folds: Vec<PasteFold>,
    next_fold_id: u64,
    kill_ring: String,
    history: Vec<String>,
    history_cursor: Option<usize>,
    history_live_draft: Option<(String, usize)>,
    reverse_search: Option<ReverseSearch>,
    busy: Option<BusyState>,
    scroll_row: usize,
    unicode: bool,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            project_id: "default".into(),
            drafts: BTreeMap::new(),
            buffer: String::new(),
            cursor: 0,
            folds: Vec::new(),
            next_fold_id: 1,
            kill_ring: String::new(),
            history: Vec::new(),
            history_cursor: None,
            history_live_draft: None,
            reverse_search: None,
            busy: None,
            scroll_row: 0,
            unicode: true,
        }
    }
}

impl ComposerState {
    pub fn new(project_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            ..Self::default()
        }
    }
    pub fn text(&self) -> &str {
        &self.buffer
    }
    pub fn persisted_draft(&self) -> (&str, usize) {
        if let Some(rs) = self.reverse_search.as_ref() {
            (&rs.saved_buffer, rs.saved_cursor)
        } else if let Some((buf, cur)) = self.history_live_draft.as_ref() {
            (buf, *cur)
        } else {
            (&self.buffer, self.cursor)
        }
    }
    pub fn remove_project(&mut self, project_id: &str) {
        self.drafts.remove(project_id);
        if self.project_id == project_id {
            self.kill_ring.clear();
            self.history.clear();
        }
    }
    pub const fn cursor_byte(&self) -> usize {
        self.cursor
    }
    pub fn folds(&self) -> &[PasteFold] {
        &self.folds
    }
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
    pub fn kill_ring(&self) -> &str {
        &self.kill_ring
    }
    pub fn history(&self) -> &[String] {
        &self.history
    }
    pub fn is_searching_history(&self) -> bool {
        self.reverse_search.is_some()
    }
    pub fn busy(&self) -> Option<&BusyState> {
        self.busy.as_ref()
    }
    pub fn set_busy(&mut self, busy: Option<BusyState>) {
        self.busy = busy;
    }
    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    pub fn push_history(&mut self, entry: impl Into<String>) {
        let entry = entry.into();
        if entry.trim().is_empty() || self.history.last().is_some_and(|l| l == &entry) {
            return;
        }
        self.history.push(entry);
        if self.history.len() > MAX_HISTORY_ENTRIES {
            self.history
                .drain(..self.history.len() - MAX_HISTORY_ENTRIES);
        }
    }

    pub fn switch_project(&mut self, next_id: impl Into<String>) {
        let next = next_id.into();
        if next == self.project_id {
            return;
        }
        if let Some(rs) = self.reverse_search.take() {
            (self.buffer, self.cursor) = (rs.saved_buffer, rs.saved_cursor);
        }
        if let Some((buf, cur)) = self.history_live_draft.take() {
            (self.buffer, self.cursor) = (buf, cur);
        }
        self.history_cursor = None;
        self.drafts.insert(
            self.project_id.clone(),
            ProjectDraft {
                buffer: std::mem::take(&mut self.buffer),
                cursor: self.cursor,
                folds: std::mem::take(&mut self.folds),
                next_fold_id: self.next_fold_id,
                scroll_row: self.scroll_row,
                kill_ring: std::mem::take(&mut self.kill_ring),
                history: std::mem::take(&mut self.history),
            },
        );
        self.project_id = next.clone();
        if let Some(d) = self.drafts.remove(&next) {
            self.buffer = d.buffer;
            self.cursor = d.cursor.min(self.buffer.len());
            self.folds = d.folds;
            self.next_fold_id = d.next_fold_id.max(1);
            self.scroll_row = d.scroll_row;
            self.kill_ring = d.kill_ring;
            self.history = d.history;
        } else {
            (self.cursor, self.next_fold_id, self.scroll_row) = (0, 1, 0);
        }
    }

    pub fn set_cursor_clamped(&mut self, byte: usize) {
        let mut c = byte.min(self.buffer.len());
        while c > 0 && !self.buffer.is_char_boundary(c) {
            c -= 1;
        }
        if let Some((s, _)) = self
            .buffer
            .grapheme_indices(true)
            .find(|&(s, g)| c > s && c < s + g.len())
        {
            c = s;
        }
        self.cursor = c;
    }
    pub fn try_insert_paste(&mut self, raw: &str) -> Result<Option<u64>, &'static str> {
        let norm = sanitize_composer_text(raw);
        if norm.is_empty() {
            return Ok(None);
        }
        if self.buffer.len().saturating_add(norm.len()) > crate::tui::app::MAX_MESSAGE_BYTES {
            return Err("Paste exceeds 256 KiB; draft unchanged");
        }
        let (start, ins) = (self.cursor, norm.len());
        self.buffer.insert_str(start, &norm);
        self.cursor = start + ins;
        self.adjust_folds(start, start, ins);
        let (chars, lines) = (norm.chars().count(), norm.lines().count().max(1));
        if chars >= LARGE_PASTE_CHARS || lines >= LARGE_PASTE_LINES {
            let id = self.next_fold_id;
            self.next_fold_id = self.next_fold_id.saturating_add(1);
            self.folds.push(PasteFold {
                id,
                start_byte: start,
                end_byte: start + ins,
                char_count: chars,
                line_count: lines,
            });
            self.folds.sort_by_key(|f| f.start_byte);
            return Ok(Some(id));
        }
        Ok(None)
    }
    pub fn insert_paste(&mut self, raw: &str) -> Option<u64> {
        self.try_insert_paste(raw).ok().flatten()
    }
    pub fn paste_into_search(&mut self, raw: &str) -> bool {
        let Some(mut rs) = self.reverse_search.take() else {
            return false;
        };
        rs.query
            .push_str(&sanitize_composer_text(raw).replace('\n', " "));
        self.update_rsearch(rs, self.history.len());
        true
    }
    pub fn set_text_and_cursor(&mut self, text: String, cursor: usize) {
        self.buffer = text;
        self.folds.clear();
        self.scroll_row = 0;
        self.set_cursor_clamped(cursor);
    }

    pub fn expand_fold_at_cursor(&mut self) -> Option<u64> {
        let idx = self
            .folds
            .iter()
            .position(|f| self.cursor >= f.start_byte && self.cursor <= f.end_byte)
            .or_else(|| self.folds.iter().rposition(|f| f.end_byte <= self.cursor))
            .or_else(|| (!self.folds.is_empty()).then_some(0))?;
        Some(self.folds.remove(idx).id)
    }

    pub fn active_at_trigger(&self) -> Option<AtTrigger> {
        let before = &self.buffer[..self.cursor];
        let mut start = None;
        for (i, ch) in before.char_indices().rev() {
            if ch == '@' {
                if i == 0
                    || before[..i]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace)
                {
                    start = Some(i);
                }
                break;
            }
            if ch.is_whitespace() && !before[..i].contains("@\"") {
                break;
            }
        }
        let s = start?;
        let slice = &before[s + 1..];
        let (quoted, query) = if let Some(rest) = slice.strip_prefix('"') {
            if rest.contains('"') {
                return None;
            }
            (true, rest.to_owned())
        } else {
            if slice.chars().any(char::is_whitespace) {
                return None;
            }
            (false, slice.to_owned())
        };
        Some(AtTrigger {
            start_byte: s,
            end_byte: self.cursor,
            query,
            quoted,
        })
    }

    pub fn active_slash_trigger(&self) -> Option<SlashTrigger> {
        let before = &self.buffer[..self.cursor];
        if !self.buffer.starts_with('/')
            || self.cursor == 0
            || before.chars().any(char::is_whitespace)
        {
            return None;
        }
        Some(SlashTrigger {
            start_byte: 0,
            end_byte: self.cursor,
            query: before[1..].to_owned(),
        })
    }

    pub fn apply_completion(&mut self, start: usize, end: usize, replacement: &str) {
        if start <= end && end <= self.buffer.len() {
            self.buffer.replace_range(start..end, replacement);
            self.cursor = start + replacement.len();
            self.adjust_folds(start, end, replacement.len());
        }
    }

    pub fn submit(&mut self) -> Option<ComposerSubmission> {
        let sub = classify_submission(&self.buffer)?;
        self.push_history(self.buffer.clone());
        self.buffer.clear();
        self.folds.clear();
        (
            self.cursor,
            self.scroll_row,
            self.history_cursor,
            self.history_live_draft,
            self.reverse_search,
        ) = (0, 0, None, None, None);
        Some(sub)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        if self.reverse_search.is_some() {
            return self.handle_rsearch_key(key);
        }
        let (ctrl, alt, shift, super_k) = (
            key.modifiers.contains(KeyModifiers::CONTROL),
            key.modifiers.contains(KeyModifiers::ALT),
            key.modifiers.contains(KeyModifiers::SHIFT),
            key.modifiers.contains(KeyModifiers::SUPER),
        );
        if super_k {
            return ComposerAction::None;
        }
        match key.code {
            KeyCode::Esc if self.history_cursor.is_some() => {
                self.history_cursor = None;
                let (buf, cur) = self.history_live_draft.take().unwrap_or_default();
                self.set_text_and_cursor(buf, cur);
            }
            KeyCode::Char('c') if ctrl => {
                if self.busy.is_some() {
                    return ComposerAction::CancelTurn;
                }
                if !self.buffer.is_empty() {
                    self.set_text_and_cursor(String::new(), 0);
                } else {
                    return ComposerAction::None;
                }
            }
            KeyCode::Char('r') if ctrl => self.start_rsearch(),
            KeyCode::Char('j') if ctrl => self.insert_str("\n"),
            KeyCode::Enter if alt => {
                return self
                    .expand_fold_at_cursor()
                    .map_or(ComposerAction::None, ComposerAction::ExpandedFold);
            }
            KeyCode::Enter if shift => self.insert_str("\n"),
            KeyCode::Enter => {
                return self
                    .submit()
                    .map_or(ComposerAction::None, ComposerAction::Submit);
            }
            KeyCode::Char('a') if ctrl => self.move_sol(),
            KeyCode::Char('e') if ctrl => self.move_eol(),
            KeyCode::Char('k') if ctrl => self.kill_eol(),
            KeyCode::Char('u') if ctrl => self.kill_sol(),
            KeyCode::Char('w') if ctrl => self.kill_prev_word(),
            KeyCode::Char('y') if ctrl && !self.kill_ring.is_empty() => {
                let y = self.kill_ring.clone();
                self.insert_str(&y);
            }
            KeyCode::Char('p') if ctrl => self.hist_prev(),
            KeyCode::Char('n') if ctrl => self.hist_next(),
            KeyCode::Backspace if ctrl => self.kill_prev_word(),
            KeyCode::Delete if ctrl => self.kill_next_word(),
            KeyCode::Home if ctrl => self.cursor = 0,
            KeyCode::Left if alt || ctrl => self.move_word_left(),
            KeyCode::Right if alt || ctrl => self.move_word_right(),
            KeyCode::Char('b') if alt => self.move_word_left(),
            KeyCode::Char('f') if alt => self.move_word_right(),
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Home => self.move_sol(),
            KeyCode::End => self.move_eol(),
            KeyCode::Up if !self.move_vert(-1) => self.hist_prev(),
            KeyCode::Up => {}
            KeyCode::Down if !self.move_vert(1) => self.hist_next(),
            KeyCode::Down => {}
            KeyCode::Backspace => {
                return if self.backspace() {
                    ComposerAction::Changed
                } else {
                    ComposerAction::None
                };
            }
            KeyCode::Delete => {
                return if self.del_fwd() {
                    ComposerAction::Changed
                } else {
                    ComposerAction::None
                };
            }
            KeyCode::Tab => return ComposerAction::OpenPalette,
            KeyCode::Char(ch) if !ctrl && !alt && !ch.is_control() => {
                let mut b = [0u8; 4];
                self.insert_str(ch.encode_utf8(&mut b));
            }
            _ => return ComposerAction::None,
        }
        ComposerAction::Changed
    }

    pub fn desired_height(&self, width: u16) -> u16 {
        let (rows, _) = self.wrapped_rows(usize::from(width.saturating_sub(2)).max(1));
        1 + (rows.len().max(1) as u16).min(MAX_COMPOSER_LINES)
            + u16::from(self.reverse_search.is_some())
    }

    /// Exact IME cursor screen coordinates `(col, row)` inside `area`.
    pub fn composer_cursor_position(&self, area: Rect) -> Option<(u16, u16)> {
        if area.width < 3 || area.height < 2 {
            return None;
        }
        if let Some(rs) = self.reverse_search.as_ref() {
            let pfx = format!("(reverse-i-search) '{}': ", rs.query);
            let x = area
                .x
                .saturating_add(pfx.width() as u16)
                .min(area.right() - 1);
            return Some((x, area.bottom() - 1));
        }
        let text_h = usize::from(area.height.saturating_sub(1));
        let (_, (cr, cc)) = self.wrapped_rows(usize::from(area.width.saturating_sub(2)).max(1));
        let vis = cr.saturating_sub(clamp_scroll(cr, self.scroll_row, text_h));
        if vis >= text_h {
            return None;
        }
        Some((
            area.x.saturating_add(2 + cc as u16).min(area.right() - 1),
            area.y.saturating_add(1 + vis as u16),
        ))
    }

    pub fn render(&mut self, area: Rect, theme: &TuiTheme, focused: bool, buf: &mut Buffer) {
        let clip = area.intersection(*buf.area());
        if clip.width == 0 || clip.height == 0 {
            return;
        }
        let canvas = theme.canvas_style();
        for y in clip.y..clip.bottom() {
            for x in clip.x..clip.right() {
                buf[(x, y)].set_symbol(" ").set_style(canvas);
            }
        }
        let (hbar, hair) = (
            if self.unicode { "─" } else { "-" },
            Style::default().fg(theme.surface_dim_color()),
        );
        for x in clip.x..clip.right() {
            buf[(x, clip.y)].set_symbol(hbar).set_style(hair);
        }
        if let Some(b) = self.busy.as_ref() {
            let s = format!(" {} ", b.formatted(self.unicode));
            let sw = (s.width() as u16).min(clip.width);
            buf.set_stringn(
                clip.right() - sw,
                clip.y,
                s,
                usize::from(sw),
                theme.warn_style(),
            );
        }
        if clip.height < 2 {
            return;
        }
        let text_h = usize::from(
            clip.height
                .saturating_sub(1 + u16::from(self.reverse_search.is_some())),
        );
        let pst = if focused {
            Style::default()
                .fg(theme.focus_accent_color())
                .add_modifier(Modifier::BOLD)
        } else {
            theme.dim_style()
        };
        if text_h > 0 {
            buf.set_stringn(
                clip.x,
                clip.y + 1,
                if self.unicode { "› " } else { "> " },
                2,
                pst,
            );
            let (bx, bw) = (clip.x + 2, usize::from(clip.width.saturating_sub(2)).max(1));
            if self.buffer.is_empty() {
                if self.busy.is_none() {
                    buf.set_stringn(
                        bx,
                        clip.y + 1,
                        truncate_end(PLACEHOLDER_TEXT, bw),
                        bw,
                        theme.dim_style(),
                    );
                }
            } else {
                let (rows, (cr, _)) = self.wrapped_rows(bw);
                self.scroll_row = clamp_scroll(cr, self.scroll_row, text_h);
                for (vi, spans) in rows.iter().skip(self.scroll_row).take(text_h).enumerate() {
                    let (mut x, y) = (bx, clip.y + 1 + vi as u16);
                    for (txt, fold) in spans {
                        let st = if *fold {
                            theme.chip_style().add_modifier(Modifier::BOLD)
                        } else {
                            canvas
                        };
                        let rem = usize::from(clip.right().saturating_sub(x));
                        if rem == 0 {
                            break;
                        }
                        x = buf.set_stringn(x, y, txt, rem, st).0.min(clip.right());
                    }
                }
            }
        }
        if let Some(rs) = self.reverse_search.as_ref() {
            let m = rs
                .match_idx
                .and_then(|i| self.history.get(i))
                .map_or("(no match)", String::as_str);
            let line = format!(
                "(reverse-i-search) '{}': {}",
                rs.query,
                m.replace('\n', " ↵ ")
            );
            let w = usize::from(clip.width);
            buf.set_stringn(
                clip.x,
                clip.bottom() - 1,
                truncate_end(&line, w),
                w,
                Style::default().fg(theme.focus_accent_color()),
            );
        }
    }

    fn insert_str(&mut self, text: &str) {
        let s = self.cursor;
        self.buffer.insert_str(s, text);
        self.cursor = s + text.len();
        self.adjust_folds(s, s, text.len());
    }

    fn adjust_folds(&mut self, start: usize, end: usize, ins: usize) {
        if self.folds.is_empty() {
            return;
        }
        let delta = ins as isize - (end - start) as isize;
        self.folds.retain_mut(|f| {
            let hit = (start < f.end_byte && end > f.start_byte)
                || (start == end && start > f.start_byte && start < f.end_byte);
            if hit {
                return false;
            }
            if f.start_byte >= end {
                f.start_byte = (f.start_byte as isize + delta).max(0) as usize;
                f.end_byte = (f.end_byte as isize + delta).max(0) as usize;
            }
            f.end_byte <= self.buffer.len()
                && self.buffer.is_char_boundary(f.start_byte)
                && self.buffer.is_char_boundary(f.end_byte)
        });
    }

    fn prev_g(&self, b: usize) -> usize {
        self.buffer[..b]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |x| x.0)
    }
    fn next_g(&self, b: usize) -> usize {
        self.buffer[b..]
            .graphemes(true)
            .next()
            .map_or(self.buffer.len(), |g| b + g.len())
    }
    fn move_left(&mut self) {
        self.cursor = self
            .folds
            .iter()
            .find(|f| self.cursor == f.end_byte)
            .map_or_else(|| self.prev_g(self.cursor), |f| f.start_byte);
    }
    fn move_right(&mut self) {
        self.cursor = self
            .folds
            .iter()
            .find(|f| self.cursor == f.start_byte)
            .map_or_else(|| self.next_g(self.cursor), |f| f.end_byte);
    }
    fn visible_sol(&self) -> usize {
        let mut p = self.cursor;
        loop {
            let sol = self.buffer[..p].rfind('\n').map_or(0, |n| n + 1);
            if let Some(f) = self
                .folds
                .iter()
                .find(|f| sol > f.start_byte && sol <= f.end_byte)
            {
                p = f.start_byte;
                continue;
            }
            return sol;
        }
    }
    fn visible_eol(&self) -> usize {
        let mut p = self.cursor;
        loop {
            let eol = self.buffer[p..]
                .find('\n')
                .map_or(self.buffer.len(), |o| p + o);
            if let Some(f) = self
                .folds
                .iter()
                .find(|f| eol >= f.start_byte && eol < f.end_byte)
            {
                p = f.end_byte;
                continue;
            }
            return eol;
        }
    }
    fn move_sol(&mut self) {
        self.cursor = self.visible_sol();
    }
    fn move_eol(&mut self) {
        self.cursor = self.visible_eol();
    }

    fn skip_ws(&self, mut i: usize, forward: bool, want_ws: bool) -> usize {
        loop {
            let next = if forward {
                if i >= self.buffer.len() {
                    break;
                }
                self.next_g(i)
            } else {
                if i == 0 {
                    break;
                }
                self.prev_g(i)
            };
            let slice = if forward {
                &self.buffer[i..next]
            } else {
                &self.buffer[next..i]
            };
            if slice.chars().all(char::is_whitespace) != want_ws {
                break;
            }
            i = next;
        }
        i
    }
    fn move_word_left(&mut self) {
        let i = self.skip_ws(self.cursor, false, true);
        self.cursor = self.skip_ws(i, false, false);
    }
    fn move_word_right(&mut self) {
        let i = self.skip_ws(self.cursor, true, false);
        self.cursor = self.skip_ws(i, true, true);
    }

    fn move_vert(&mut self, delta: isize) -> bool {
        let starts: Vec<usize> = std::iter::once(0)
            .chain(self.buffer.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let cur = starts
            .partition_point(|&s| s <= self.cursor)
            .saturating_sub(1);
        let tgt = if delta < 0 {
            if cur == 0 {
                return false;
            }
            cur - 1
        } else if cur + 1 < starts.len() {
            cur + 1
        } else {
            return false;
        };
        let col_w = self.buffer[starts[cur]..self.cursor].width();
        let (ls, le) = (
            starts[tgt],
            starts
                .get(tgt + 1)
                .map_or(self.buffer.len(), |s| s.saturating_sub(1)),
        );
        let (mut used, mut pos) = (0, ls);
        for (off, g) in self.buffer[ls..le].grapheme_indices(true) {
            let gw = g.width();
            if used + gw > col_w {
                break;
            }
            (used, pos) = (used + gw, ls + off + g.len());
        }
        self.cursor = pos;
        true
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let start = self
            .folds
            .iter()
            .find(|f| self.cursor == f.end_byte)
            .map_or_else(|| self.prev_g(self.cursor), |f| f.start_byte);
        let end = self.cursor;
        self.buffer.drain(start..end);
        self.cursor = start;
        self.adjust_folds(start, end, 0);
        true
    }

    fn del_fwd(&mut self) -> bool {
        if self.cursor >= self.buffer.len() {
            return false;
        }
        let end = self
            .folds
            .iter()
            .find(|f| self.cursor == f.start_byte)
            .map_or_else(|| self.next_g(self.cursor), |f| f.end_byte);
        self.buffer.drain(self.cursor..end);
        self.adjust_folds(self.cursor, end, 0);
        true
    }

    fn kill_range(&mut self, start: usize, end: usize) {
        if start < end {
            self.kill_ring = self.buffer[start..end].to_owned();
            self.buffer.drain(start..end);
            self.cursor = start;
            self.adjust_folds(start, end, 0);
        }
    }
    fn kill_eol(&mut self) {
        let e = self.visible_eol();
        let end = if e == self.cursor && e < self.buffer.len() {
            e + 1
        } else {
            e
        };
        self.kill_range(self.cursor, end);
    }
    fn kill_sol(&mut self) {
        let s = self.visible_sol();
        self.kill_range(s, self.cursor);
    }
    fn kill_prev_word(&mut self) {
        let end = self.cursor;
        self.move_word_left();
        self.kill_range(self.cursor, end);
    }
    fn kill_next_word(&mut self) {
        let start = self.cursor;
        self.move_word_right();
        let end = self.cursor;
        self.cursor = start;
        self.kill_range(start, end);
    }

    fn hist_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.history_cursor {
            None => {
                self.history_live_draft = Some((self.buffer.clone(), self.cursor));
                self.history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.history_cursor = Some(idx);
        self.buffer = self.history[idx].clone();
        self.cursor = self.buffer.len();
        self.folds.clear();
    }

    fn hist_next(&mut self) {
        let Some(cur) = self.history_cursor else {
            return;
        };
        if cur + 1 < self.history.len() {
            self.history_cursor = Some(cur + 1);
            self.buffer = self.history[cur + 1].clone();
            self.cursor = self.buffer.len();
        } else {
            self.history_cursor = None;
            let (buf, cur_pos) = self.history_live_draft.take().unwrap_or_default();
            self.buffer = buf;
            self.set_cursor_clamped(cur_pos);
        }
        self.folds.clear();
    }

    fn start_rsearch(&mut self) {
        let match_idx = self.history.len().checked_sub(1);
        let saved_buffer = self.buffer.clone();
        let saved_cursor = self.cursor;
        if let Some(m) = match_idx.and_then(|i| self.history.get(i)) {
            self.buffer = m.clone();
            self.cursor = self.buffer.len();
        }
        self.reverse_search = Some(ReverseSearch {
            query: String::new(),
            match_idx,
            saved_buffer,
            saved_cursor,
        });
    }

    fn update_rsearch(&mut self, mut rs: ReverseSearch, before: usize) {
        rs.match_idx = find_hist(&self.history, &rs.query, before);
        if let Some(e) = rs.match_idx.and_then(|i| self.history.get(i)) {
            self.buffer = e.clone();
            self.cursor = self.buffer.len();
        }
        self.reverse_search = Some(rs);
    }

    fn handle_rsearch_key(&mut self, key: KeyEvent) -> ComposerAction {
        let (ctrl, alt, super_k) = (
            key.modifiers.contains(KeyModifiers::CONTROL),
            key.modifiers.contains(KeyModifiers::ALT),
            key.modifiers.contains(KeyModifiers::SUPER),
        );
        let Some(mut rs) = self.reverse_search.take() else {
            return ComposerAction::None;
        };
        if super_k || alt || (ctrl && key.code != KeyCode::Char('r')) {
            self.reverse_search = Some(rs);
            return ComposerAction::None;
        }
        match key.code {
            KeyCode::Esc => {
                self.buffer = rs.saved_buffer;
                self.set_cursor_clamped(rs.saved_cursor);
            }
            KeyCode::Enter => {
                if let Some(e) = rs.match_idx.and_then(|i| self.history.get(i)) {
                    (self.buffer, self.cursor) = (e.clone(), e.len());
                    self.folds.clear();
                } else {
                    self.buffer = rs.saved_buffer;
                    self.set_cursor_clamped(rs.saved_cursor);
                }
            }
            KeyCode::Char('r') if ctrl => {
                let before = rs.match_idx.unwrap_or(self.history.len());
                self.update_rsearch(rs, before);
            }
            KeyCode::Backspace => {
                rs.query.pop();
                self.update_rsearch(rs, self.history.len());
            }
            KeyCode::Char(ch) if !ctrl && !ch.is_control() => {
                rs.query.push(ch);
                self.update_rsearch(rs, self.history.len());
            }
            _ => {
                self.reverse_search = Some(rs);
                return ComposerAction::None;
            }
        }
        ComposerAction::Changed
    }

    fn display_segments(&self) -> Vec<DisplaySeg> {
        let (mut segs, mut pos) = (Vec::new(), 0usize);
        let push = |out: &mut Vec<DisplaySeg>, s, e, text, is_fold| {
            out.push(DisplaySeg {
                raw_start: s,
                raw_end: e,
                text,
                is_fold,
            });
        };
        for f in &self.folds {
            if f.start_byte > pos {
                push(
                    &mut segs,
                    pos,
                    f.start_byte,
                    self.buffer[pos..f.start_byte].to_owned(),
                    false,
                );
            }
            push(&mut segs, f.start_byte, f.end_byte, f.chip_label(), true);
            pos = f.end_byte;
        }
        if pos < self.buffer.len() {
            push(
                &mut segs,
                pos,
                self.buffer.len(),
                self.buffer[pos..].to_owned(),
                false,
            );
        }
        segs
    }

    fn wrapped_rows(&self, width: usize) -> (Vec<WrappedRow>, (usize, usize)) {
        let (w, mut rows, mut col, mut cur, mut found) =
            (width.max(1), vec![Vec::new()], 0usize, (0, 0), false);
        for seg in self.display_segments() {
            if seg.is_fold {
                if !found && self.cursor >= seg.raw_start && self.cursor < seg.raw_end {
                    (cur, found) = ((rows.len() - 1, col), true);
                }
                let chip = truncate_end(&seg.text, w);
                let cw = chip.width();
                if col > 0 && col + cw > w {
                    rows.push(Vec::new());
                    col = 0;
                }
                rows.last_mut().unwrap().push((chip, true));
                col += cw;
                if !found && self.cursor == seg.raw_end {
                    (cur, found) = ((rows.len() - 1, col), true);
                }
                continue;
            }
            let mut acc = String::new();
            for (rel, g) in seg.text.grapheme_indices(true) {
                if !found && self.cursor == seg.raw_start + rel {
                    (cur, found) = ((rows.len() - 1, col), true);
                }
                if g == "\n" {
                    if !acc.is_empty() {
                        rows.last_mut()
                            .unwrap()
                            .push((std::mem::take(&mut acc), false));
                    }
                    rows.push(Vec::new());
                    col = 0;
                    continue;
                }
                let gw = g.width();
                if gw > 0 && col > 0 && col + gw > w {
                    if !acc.is_empty() {
                        rows.last_mut()
                            .unwrap()
                            .push((std::mem::take(&mut acc), false));
                    }
                    rows.push(Vec::new());
                    col = 0;
                }
                acc.push_str(g);
                col += gw;
            }
            if !acc.is_empty() {
                rows.last_mut().unwrap().push((acc, false));
            }
        }
        if !found {
            cur = (rows.len() - 1, col);
        }
        (rows, cur)
    }
}

pub use crate::tui::app_workspace::sanitize_composer_text;

fn find_hist(hist: &[String], q: &str, before: usize) -> Option<usize> {
    let ql = q.to_ascii_lowercase();
    (0..before.min(hist.len()))
        .rev()
        .find(|&i| ql.is_empty() || hist[i].to_ascii_lowercase().contains(&ql))
}

fn clamp_scroll(cur: usize, scroll: usize, h: usize) -> usize {
    if h == 0 {
        0
    } else if cur < scroll {
        cur
    } else if cur >= scroll + h {
        cur + 1 - h
    } else {
        scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn kc(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    #[test]
    fn multiline_cjk_kill_yank_and_ime_cursor_position() {
        let mut comp = ComposerState::new("proj-a");
        for ch in "你好".chars() {
            comp.handle_key(k(KeyCode::Char(ch)));
        }
        let area = Rect::new(0, 0, 40, 4);
        assert_eq!(comp.composer_cursor_position(area), Some((6, 1)));
        comp.handle_key(kc('j'));
        for ch in "hello world".chars() {
            comp.handle_key(k(KeyCode::Char(ch)));
        }
        assert_eq!(comp.composer_cursor_position(area), Some((13, 2)));
        comp.handle_key(kc('w'));
        assert_eq!((comp.text(), comp.kill_ring()), ("你好\nhello ", "world"));
        comp.handle_key(kc('y'));
        assert_eq!(comp.text(), "你好\nhello world");
        comp.handle_key(kc('a'));
        comp.handle_key(kc('k'));
        assert_eq!((comp.text(), comp.kill_ring()), ("你好\n", "hello world"));
    }

    #[test]
    fn paste_fold_expand_history_search_drafts_triggers_and_busy_render() {
        let mut comp = ComposerState::new("proj-a");
        let big = (0..10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let fid = comp.insert_paste(&big).expect("folds large paste");
        assert_eq!(
            comp.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            ComposerAction::ExpandedFold(fid)
        );
        assert!(comp.folds().is_empty());
        comp.switch_project("proj-b");
        for ch in "check @src/slash".chars() {
            comp.handle_key(k(KeyCode::Char(ch)));
        }
        let trig = comp.active_at_trigger().expect("@ trigger");
        comp.apply_completion(trig.start_byte, trig.end_byte, "@src/slash.rs ");
        comp.switch_project("proj-a");
        assert_eq!(comp.text(), big);
        comp.switch_project("proj-b");
        assert_eq!(comp.text(), "check @src/slash.rs ");
        comp.push_history("cargo clippy --all-targets");
        comp.handle_key(kc('r'));
        for ch in "clippy".chars() {
            comp.handle_key(k(KeyCode::Char(ch)));
        }
        comp.handle_key(k(KeyCode::Enter));
        assert_eq!(comp.text(), "cargo clippy --all-targets");
        assert!(matches!(
            classify_submission("!cargo test"),
            Some(ComposerSubmission::ShellCommand { .. })
        ));
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let (mut empty, area) = (ComposerState::new("p1"), Rect::new(0, 0, 60, 3));
        let mut buf = Buffer::empty(area);
        empty.render(area, &theme, true, &mut buf);
        let row = |b: &Buffer, y: u16| (0..60).map(|x| b[(x, y)].symbol()).collect::<String>();
        assert!(
            row(&buf, 0).starts_with("────")
                && row(&buf, 1).starts_with("› Ask a question or type / for commands…")
        );
        empty.set_busy(Some(BusyState::thinking(3)));
        empty.render(area, &theme, true, &mut buf);
        assert!(row(&buf, 0).contains("◐ thinking 3s · Ctrl-C"));
    }
}
