//! Incremental conversation transcript backed by [`crate::render`].
//!
//! Features per-message rendered row caching (zero full-transcript rewrap on
//! streamed deltas), calm `herdr`-grade `You` / `Agent` headings, compact single-
//! line tool cards (`✓`/`◐`/`×`), collapsible reasoning blocks (`Alt-R`), tool-log
//! folding (`Ctrl-O`), scroll-anchor stability, subtle `↓ Latest` indicator only
//! when scrolled up, and a slim `▕`/`▐` right-edge scrollbar.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::render::{
    MarkdownBlock, parse_markdown, render_markdown_tail_prefixed_with_metadata,
    render_plain_tail_prefixed_with_metadata, render_plain_window,
};
use crate::tui::cells::{
    ScrollbarMetrics, render_slim_scrollbar, scrollbar_gutter_width, truncate_end,
};
use crate::tui::theme::{BadgeKind, TuiTheme};

pub const MAX_TRANSCRIPT_MESSAGES: usize = 2_048;
pub const MAX_TOOL_OUTPUT_PREVIEW_LINES: usize = 48;
const MAX_TRANSCRIPT_WINDOW_ROWS: usize = 8_192;

/// Role of one entry inside [`TranscriptState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TranscriptRole {
    User,
    Assistant,
    Reasoning,
    Tool,
    System,
    Error,
}

/// Execution state of a compact tool card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolCardStatus {
    Running,
    Success,
    Failed,
    Denied,
}

impl ToolCardStatus {
    pub const fn glyph(self, unicode: bool) -> &'static str {
        match (self, unicode) {
            (Self::Running, true) => "◐",
            (Self::Running, false) => "~",
            (Self::Success, true) => "✓",
            (Self::Success, false) => "+",
            (Self::Failed | Self::Denied, true) => "×",
            (Self::Failed | Self::Denied, false) => "x",
        }
    }
}

/// Structured tool invocation rendered as a compact 1-line card (expandable via `Ctrl-O`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCard {
    pub call_id: String,
    pub tool_name: String,
    pub target: String,
    pub status: ToolCardStatus,
    pub output: String,
}

#[derive(Clone, Debug, Default)]
struct CachedRows {
    width: usize,
    revision: u64,
    show_reasoning: bool,
    expand_tools: bool,
    unicode: bool,
    omitted_rows: usize,
    lines: Vec<Line<'static>>,
}

/// One message or tool card in the incremental conversation transcript.
#[derive(Clone, Debug)]
pub struct TranscriptMessage {
    pub id: u64,
    pub role: TranscriptRole,
    pub body: String,
    pub tool: Option<ToolCard>,
    pub revision: u64,
    cache: Option<CachedRows>,
}

impl TranscriptMessage {
    fn new(id: u64, role: TranscriptRole, body: String, tool: Option<ToolCard>) -> Self {
        Self {
            id,
            role,
            body,
            tool,
            revision: 1,
            cache: None,
        }
    }

    fn is_cache_valid(
        &self,
        width: usize,
        show_reasoning: bool,
        expand_tools: bool,
        unicode: bool,
    ) -> bool {
        self.cache.as_ref().is_some_and(|c| {
            c.width == width
                && c.revision == self.revision
                && c.show_reasoning == show_reasoning
                && c.expand_tools == expand_tools
                && c.unicode == unicode
        })
    }
}

/// Hit targets exported during transcript paint for mouse scroll/jump interaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptHitMap {
    pub content_area: Rect,
    pub scrollbar_area: Option<Rect>,
    pub latest_pill: Option<Rect>,
    pub metrics: Option<ScrollbarMetrics>,
}

/// Typed UI actions emitted by [`TranscriptState::handle_key`] / `handle_mouse`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptAction {
    None,
    Scrolled,
    JumpedLatest,
    ToggledReasoning(bool),
    ToggledTools(bool),
}

/// Stateful incremental transcript with per-message render caching and scroll-anchor stability.
#[derive(Clone, Debug)]
pub struct TranscriptState {
    messages: Vec<TranscriptMessage>,
    max_messages: usize,
    evicted_rows: usize,
    next_id: u64,
    offset_from_bottom: usize,
    last_total_rows: usize,
    last_viewport_rows: usize,
    last_wrap_width: usize,
    show_reasoning: bool,
    expand_tools: bool,
    show_scrollbar: bool,
    unicode: bool,
    scrollbar_grab: Option<u16>,
    rewrap_count: usize,
    hits: TranscriptHitMap,
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            max_messages: MAX_TRANSCRIPT_MESSAGES,
            evicted_rows: 0,
            next_id: 1,
            offset_from_bottom: 0,
            last_total_rows: 0,
            last_viewport_rows: 0,
            last_wrap_width: 80,
            show_reasoning: false,
            expand_tools: false,
            show_scrollbar: true,
            unicode: true,
            scrollbar_grab: None,
            rewrap_count: 0,
            hits: TranscriptHitMap::default(),
        }
    }
}

impl TranscriptState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn messages(&self) -> &[TranscriptMessage] {
        &self.messages
    }

    pub const fn offset_from_bottom(&self) -> usize {
        self.offset_from_bottom
    }

    pub const fn is_following_tail(&self) -> bool {
        self.offset_from_bottom == 0
    }

    pub const fn show_reasoning(&self) -> bool {
        self.show_reasoning
    }

    pub const fn expand_tools(&self) -> bool {
        self.expand_tools
    }

    pub const fn rewrap_count(&self) -> usize {
        self.rewrap_count
    }

    pub const fn hits(&self) -> &TranscriptHitMap {
        &self.hits
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    pub fn set_show_scrollbar(&mut self, show: bool) {
        self.show_scrollbar = show;
    }

    pub fn set_max_messages(&mut self, max: usize) {
        self.max_messages = max.clamp(1, MAX_TRANSCRIPT_MESSAGES);
        self.enforce_bound();
    }

    pub fn set_offset_from_bottom(&mut self, offset: usize) {
        self.offset_from_bottom = offset;
    }

    pub const fn last_wrap_width(&self) -> usize {
        self.last_wrap_width
    }

    pub fn clear(&mut self) {
        self.messages.clear();
        self.evicted_rows = 0;
        self.offset_from_bottom = 0;
        self.last_total_rows = 0;
        self.scrollbar_grab = None;
    }

    /// Push a new message, keeping visual scroll position anchored when scrolled up.
    pub fn push_message(&mut self, role: TranscriptRole, body: impl Into<String>) -> u64 {
        let id = self.alloc_id();
        self.messages
            .push(TranscriptMessage::new(id, role, body.into(), None));
        self.enforce_bound();
        id
    }

    /// Push a compact tool card entry.
    pub fn push_tool_card(&mut self, card: ToolCard) -> u64 {
        let id = self.alloc_id();
        self.messages.push(TranscriptMessage::new(
            id,
            TranscriptRole::Tool,
            String::new(),
            Some(card),
        ));
        self.enforce_bound();
        id
    }

    /// Stream an assistant/reasoning text delta onto the last message of `role`
    /// (invalidating ONLY that message's cached lines — never earlier messages).
    pub fn append_delta(&mut self, role: TranscriptRole, delta: &str) -> u64 {
        if let Some(last) = self.messages.last_mut()
            && last.role == role
            && last.tool.is_none()
        {
            last.body.push_str(delta);
            last.revision = last.revision.saturating_add(1);
            return last.id;
        }
        self.push_message(role, delta)
    }

    /// Replace the last streamed message body of `role` in place (or push if none).
    pub fn finalize_last(&mut self, role: TranscriptRole, body: String) {
        if let Some(last) = self.messages.last_mut()
            && last.role == role
            && last.tool.is_none()
        {
            if last.body != body {
                last.body = body;
                last.revision = last.revision.saturating_add(1);
            }
            return;
        }
        let _ = self.push_message(role, body);
    }

    /// Update an existing tool card by `call_id` (invalidating only that card's cache).
    pub fn update_tool_card(
        &mut self,
        call_id: &str,
        status: ToolCardStatus,
        output_append: Option<&str>,
    ) -> bool {
        for msg in self.messages.iter_mut().rev() {
            if let Some(card) = msg.tool.as_mut()
                && card.call_id == call_id
            {
                card.status = status;
                if let Some(out) = output_append {
                    card.output.push_str(out);
                }
                msg.revision = msg.revision.saturating_add(1);
                return true;
            }
        }
        false
    }

    pub fn toggle_reasoning(&mut self) -> bool {
        self.show_reasoning = !self.show_reasoning;
        self.show_reasoning
    }

    pub fn toggle_tool_logs(&mut self) -> bool {
        self.expand_tools = !self.expand_tools;
        self.expand_tools
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let max = self.max_offset();
        self.offset_from_bottom = self.offset_from_bottom.saturating_add(lines).min(max);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.offset_from_bottom = self.offset_from_bottom.saturating_sub(lines);
    }

    pub fn jump_to_latest(&mut self) {
        self.offset_from_bottom = 0;
    }

    pub const fn max_offset(&self) -> usize {
        let cap = if self.last_total_rows > MAX_TRANSCRIPT_WINDOW_ROWS {
            MAX_TRANSCRIPT_WINDOW_ROWS + 1
        } else {
            self.last_total_rows
        };
        cap.saturating_sub(self.last_viewport_rows)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TranscriptAction {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('r') | KeyCode::Char('R') if alt => {
                TranscriptAction::ToggledReasoning(self.toggle_reasoning())
            }
            KeyCode::Char('o') | KeyCode::Char('O') if ctrl => {
                TranscriptAction::ToggledTools(self.toggle_tool_logs())
            }
            KeyCode::PageUp => {
                let step = self.last_viewport_rows.saturating_sub(2).max(3);
                self.scroll_up(step);
                TranscriptAction::Scrolled
            }
            KeyCode::PageDown => {
                let step = self.last_viewport_rows.saturating_sub(2).max(3);
                self.scroll_down(step);
                TranscriptAction::Scrolled
            }
            KeyCode::End if ctrl || alt => {
                self.jump_to_latest();
                TranscriptAction::JumpedLatest
            }
            _ => TranscriptAction::None,
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> TranscriptAction {
        match ev.kind {
            MouseEventKind::ScrollUp
                if rect_contains(self.hits.content_area, ev.column, ev.row) =>
            {
                self.scroll_up(3);
                TranscriptAction::Scrolled
            }
            MouseEventKind::ScrollDown
                if rect_contains(self.hits.content_area, ev.column, ev.row) =>
            {
                self.scroll_down(3);
                TranscriptAction::Scrolled
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(pill) = self.hits.latest_pill
                    && rect_contains(pill, ev.column, ev.row)
                {
                    self.jump_to_latest();
                    return TranscriptAction::JumpedLatest;
                }
                if let (Some(track), Some(m)) = (self.hits.scrollbar_area, self.hits.metrics)
                    && rect_contains(track, ev.column, ev.row)
                {
                    let rel = ev.row.saturating_sub(track.y);
                    let grab = m.grab_row_offset(rel);
                    self.scrollbar_grab = Some(grab);
                    self.offset_from_bottom = m.offset_for_drag_row(rel, grab);
                    return TranscriptAction::Scrolled;
                }
                TranscriptAction::None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let (Some(grab), Some(track), Some(m)) = (
                    self.scrollbar_grab,
                    self.hits.scrollbar_area,
                    self.hits.metrics,
                ) {
                    let rel = ev
                        .row
                        .saturating_sub(track.y)
                        .min(track.height.saturating_sub(1));
                    self.offset_from_bottom = m.offset_for_drag_row(rel, grab);
                    return TranscriptAction::Scrolled;
                }
                TranscriptAction::None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.scrollbar_grab = None;
                TranscriptAction::None
            }
            _ => TranscriptAction::None,
        }
    }

    /// Re-wrap only dirty/uncached messages for `width`, preserving scroll anchor
    /// stability when the user is scrolled up while new tokens stream in.
    pub fn ensure_layout(&mut self, width: usize, theme: &TuiTheme) -> usize {
        let width = width.max(1);
        let width_changed = width != self.last_wrap_width;
        let prev_total = self.last_total_rows;
        let show_r = self.show_reasoning;
        let exp_t = self.expand_tools;
        let uni = self.unicode;

        let msg_len = self.messages.len();
        let mut total_rows = 0usize;
        let mut rolled_rows = 0usize;
        let mut top_notice_added = 0usize;
        for (idx, msg) in self.messages.iter_mut().enumerate() {
            if !msg.is_cache_valid(width, show_r, exp_t, uni) {
                let prev_omitted = msg
                    .cache
                    .as_ref()
                    .filter(|c| c.width == width)
                    .map_or(0, |c| c.omitted_rows);
                let (lines, omitted_rows) =
                    build_message_lines(msg, width, show_r, exp_t, uni, theme);
                if omitted_rows > prev_omitted {
                    rolled_rows = rolled_rows.saturating_add(omitted_rows - prev_omitted);
                    if prev_omitted == 0 {
                        top_notice_added = top_notice_added.saturating_add(1);
                    }
                }
                msg.cache = Some(CachedRows {
                    width,
                    revision: msg.revision,
                    show_reasoning: show_r,
                    expand_tools: exp_t,
                    unicode: uni,
                    omitted_rows,
                    lines,
                });
                self.rewrap_count = self.rewrap_count.saturating_add(1);
            }
            let count = msg.cache.as_ref().map_or(0, |c| c.lines.len());
            total_rows += count;
            if idx + 1 < msg_len && count > 0 {
                total_rows += 1; // calm 1-row rhythm gap between entries
            }
        }

        // Scroll-anchor stability: when scrolled up and new rows arrive at the same
        // wrap width, bump `offset_from_bottom` by added rows (accounting for evictions & tail roll).
        let evicted = std::mem::take(&mut self.evicted_rows);
        let effective = total_rows
            .saturating_add(evicted)
            .saturating_add(rolled_rows)
            .saturating_sub(top_notice_added);
        if !width_changed && prev_total > 0 && self.offset_from_bottom > 0 && effective > prev_total
        {
            self.offset_from_bottom = self
                .offset_from_bottom
                .saturating_add(effective - prev_total);
        }
        self.last_wrap_width = width;
        self.last_total_rows = total_rows;
        total_rows
    }

    /// Render the visible transcript slice into `area` with slim right-edge scrollbar
    /// and subtle `↓ Latest` pill only when scrolled up.
    pub fn render(&mut self, area: Rect, theme: &TuiTheme, focused: bool, buf: &mut Buffer) {
        self.hits = TranscriptHitMap::default();
        let clipped = area.intersection(*buf.area());
        if clipped.width == 0 || clipped.height == 0 {
            return;
        }
        let gutter = scrollbar_gutter_width(self.show_scrollbar, false, clipped.width);
        let text_w = clipped.width.saturating_sub(gutter).max(1);
        let content_area = Rect::new(clipped.x, clipped.y, text_w, clipped.height);
        self.hits.content_area = content_area;
        self.last_viewport_rows = usize::from(clipped.height);

        let total_rows = self.ensure_layout(usize::from(text_w), theme);
        let window_start = total_rows.saturating_sub(MAX_TRANSCRIPT_WINDOW_ROWS);
        let clipped_head = window_start > 0;
        let visible_total = total_rows - window_start + usize::from(clipped_head);
        let max_off = visible_total.saturating_sub(usize::from(clipped.height));
        self.offset_from_bottom = self.offset_from_bottom.min(max_off);

        let canvas = theme.canvas_style();
        for y in clipped.y..clipped.bottom() {
            for x in clipped.x..clipped.right() {
                buf[(x, y)].set_symbol(" ").set_style(canvas);
            }
        }

        if total_rows == 0 {
            let empty = "Start a conversation…";
            let clipped_empty = truncate_end(empty, usize::from(text_w));
            buf.set_stringn(
                content_area.x.saturating_add(1).min(content_area.right()),
                content_area.y,
                clipped_empty,
                usize::from(text_w.saturating_sub(1)),
                theme.dim_style(),
            );
            return;
        }

        let win_start = max_off.saturating_sub(self.offset_from_bottom);
        let win_end = win_start.saturating_add(usize::from(clipped.height));
        let notice_offset = usize::from(clipped_head);
        if clipped_head && win_start == 0 {
            let notice = Line::from(Span::styled(
                truncate_end("  … Earlier rows omitted", usize::from(text_w)),
                theme.dim_style(),
            ));
            draw_line(buf, content_area.x, content_area.y, text_w, &notice, canvas);
        }
        let start_row = window_start.saturating_add(win_start.saturating_sub(notice_offset));
        let end_row = window_start.saturating_add(win_end.saturating_sub(notice_offset));
        let top_pad = usize::from(clipped_head && win_start == 0);
        let mut cur_row = 0usize;
        let msg_count = self.messages.len();

        for (idx, msg) in self.messages.iter().enumerate() {
            let Some(cache) = msg.cache.as_ref() else {
                continue;
            };
            let n = cache.lines.len();
            if n == 0 {
                continue;
            }
            if cur_row + n > start_row && cur_row < end_row {
                let slice_start = start_row.saturating_sub(cur_row);
                let slice_end = n.min(end_row.saturating_sub(cur_row));
                for (i, line) in cache.lines[slice_start..slice_end].iter().enumerate() {
                    let screen_y =
                        content_area.y + (top_pad + cur_row + slice_start + i - start_row) as u16;
                    if screen_y < content_area.bottom() {
                        draw_line(
                            buf,
                            content_area.x,
                            screen_y,
                            content_area.right(),
                            line,
                            canvas,
                        );
                    }
                }
            }
            cur_row += n;
            if idx + 1 < msg_count {
                cur_row += 1; // blank separator row
            }
            if cur_row >= end_row {
                break;
            }
        }

        // Subtle `↓ Latest` indicator ONLY when scrolled up (`offset_from_bottom > 0`).
        if self.offset_from_bottom > 0 && content_area.width >= 10 && content_area.height >= 2 {
            let label = if self.unicode {
                " ↓ Latest "
            } else {
                " v Latest "
            };
            let lw = UnicodeWidthStr::width(label) as u16;
            if lw <= content_area.width {
                let px = content_area.right() - lw;
                let py = content_area.bottom() - 1;
                buf.set_stringn(
                    px,
                    py,
                    label,
                    usize::from(lw),
                    theme.badge_style(BadgeKind::Mode),
                );
                self.hits.latest_pill = Some(Rect::new(px, py, lw, 1));
            }
        }

        if gutter > 0 {
            let track = Rect::new(clipped.right() - 1, clipped.y, 1, clipped.height);
            let metrics = ScrollbarMetrics::compute(
                usize::from(clipped.height),
                total_rows,
                self.offset_from_bottom,
                clipped.height,
            );
            render_slim_scrollbar(track, metrics.as_ref(), focused, theme, buf);
            self.hits.scrollbar_area = Some(track);
            self.hits.metrics = metrics;
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn enforce_bound(&mut self) {
        if self.messages.len() > self.max_messages {
            let excess = self.messages.len() - self.max_messages;
            for msg in self.messages.drain(..excess) {
                if let Some(cache) = msg.cache
                    && !cache.lines.is_empty()
                {
                    self.evicted_rows = self.evicted_rows.saturating_add(cache.lines.len() + 1);
                }
            }
        }
    }
}

fn build_message_lines(
    msg: &TranscriptMessage,
    width: usize,
    show_reasoning: bool,
    expand_tools: bool,
    unicode: bool,
    theme: &TuiTheme,
) -> (Vec<Line<'static>>, usize) {
    if let Some(card) = msg.tool.as_ref() {
        return (
            build_tool_card_lines(card, width, expand_tools, unicode, theme),
            0,
        );
    }
    match msg.role {
        TranscriptRole::Reasoning => (
            build_reasoning_lines(&msg.body, width, show_reasoning, unicode, theme),
            0,
        ),
        TranscriptRole::User => {
            let mut out = vec![Line::from(Span::styled(
                "You",
                Style::default()
                    .fg(theme.focus_accent_color())
                    .add_modifier(Modifier::BOLD),
            ))];
            let tail =
                render_plain_tail_prefixed_with_metadata("  ", &msg.body, width, theme.dim_style());
            if tail.omitted_visual_lines > 0 {
                out.push(Line::from(Span::styled(
                    truncate_end("  … Earlier rows omitted", width),
                    theme.dim_style(),
                )));
            }
            for line in tail.lines {
                out.push(Line::from(retint_spans(
                    line.spans,
                    theme.canvas_style(),
                    theme,
                )));
            }
            (out, tail.omitted_visual_lines)
        }
        TranscriptRole::Assistant => {
            let mut out = vec![Line::from(Span::styled(
                "Agent",
                Style::default()
                    .fg(theme.adaptive().text_fg)
                    .add_modifier(Modifier::BOLD),
            ))];
            let blocks = parse_markdown(&msg.body);
            if blocks.is_empty() {
                return (out, 0);
            }
            let tail = render_markdown_tail_prefixed_with_metadata(
                "  ",
                &msg.body,
                width,
                theme.dim_style(),
            );
            if tail.omitted_visual_lines > 0 {
                out.push(Line::from(Span::styled(
                    truncate_end("  … Earlier rows omitted", width),
                    theme.dim_style(),
                )));
            }
            for line in tail.lines {
                out.push(Line::from(retint_spans(
                    line.spans,
                    theme.canvas_style(),
                    theme,
                )));
            }
            let _ = blocks
                .iter()
                .any(|b| matches!(b, MarkdownBlock::Code { .. }));
            (out, tail.omitted_visual_lines)
        }
        TranscriptRole::System => {
            let win = render_plain_window(&msg.body, width.saturating_sub(2).max(1), 0, 64);
            let lines = win
                .lines
                .into_iter()
                .map(|l| {
                    let mut spans = vec![Span::styled("· ", theme.dim_style())];
                    spans.extend(retint_spans(l.spans, theme.dim_style(), theme));
                    Line::from(spans)
                })
                .collect();
            (lines, 0)
        }
        TranscriptRole::Error => {
            let win = render_plain_window(&msg.body, width.saturating_sub(2).max(1), 0, 256);
            let mark = if unicode { "× " } else { "x " };
            let lines = win
                .lines
                .into_iter()
                .map(|l| {
                    let mut spans = vec![Span::styled(mark, theme.error_style())];
                    spans.extend(retint_spans(l.spans, theme.error_style(), theme));
                    Line::from(spans)
                })
                .collect();
            (lines, 0)
        }
        TranscriptRole::Tool => {
            let win = render_plain_window(&msg.body, width.saturating_sub(2).max(1), 0, 128);
            let lines = win
                .lines
                .into_iter()
                .map(|l| {
                    let mut spans = vec![Span::raw("  ")];
                    spans.extend(retint_spans(l.spans, theme.dim_style(), theme));
                    Line::from(spans)
                })
                .collect();
            (lines, 0)
        }
    }
}

fn build_reasoning_lines(
    body: &str,
    width: usize,
    expanded: bool,
    unicode: bool,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let line_count = body.lines().count().max(1);
    let chev = match (expanded, unicode) {
        (true, true) => "▾",
        (true, false) => "v",
        (false, true) => "▸",
        (false, false) => ">",
    };
    if !expanded {
        let label = format!("  {chev} reasoning ({line_count} lines · Alt-R)");
        return vec![Line::from(Span::styled(
            truncate_end(&label, width),
            theme.dim_style().add_modifier(Modifier::ITALIC),
        ))];
    }
    let mut out = vec![Line::from(Span::styled(
        truncate_end(&format!("  {chev} reasoning"), width),
        theme.dim_style().add_modifier(Modifier::BOLD),
    ))];
    let win = render_plain_window(body, width.saturating_sub(4).max(1), 0, 128);
    let style = theme.dim_style().add_modifier(Modifier::ITALIC);
    for line in win.lines {
        let mut spans = vec![Span::raw("    ")];
        spans.extend(retint_spans(line.spans, style, theme));
        out.push(Line::from(spans));
    }
    out
}

fn build_tool_card_lines(
    card: &ToolCard,
    width: usize,
    expand_tools: bool,
    unicode: bool,
    theme: &TuiTheme,
) -> Vec<Line<'static>> {
    let status_style = match card.status {
        ToolCardStatus::Running => theme.warn_style(),
        ToolCardStatus::Success => theme.ok_style(),
        ToolCardStatus::Failed | ToolCardStatus::Denied => theme.error_style(),
    };
    let name_col = format!("{:<10}", truncate_end(&card.tool_name, 10));
    let out_lines = if card.output.is_empty() {
        0
    } else {
        card.output.lines().count()
    };
    let hint = if !expand_tools && out_lines > 0 {
        format!(" (+{out_lines}L)")
    } else if card.status == ToolCardStatus::Denied {
        " (denied)".to_owned()
    } else {
        String::new()
    };
    let prefix_w = 15 + UnicodeWidthStr::width(hint.as_str());
    let target_budget = width.saturating_sub(prefix_w).max(4);
    let target = truncate_end(&card.target, target_budget);

    let mut out = vec![Line::from(vec![
        Span::raw("  "),
        Span::styled(card.status.glyph(unicode), status_style),
        Span::raw(" "),
        Span::styled(name_col, Style::default().fg(theme.overlay1_color())),
        Span::raw(" "),
        Span::styled(target, theme.canvas_style()),
        Span::styled(hint, theme.dim_style()),
    ])];

    if expand_tools && !card.output.is_empty() {
        let win = render_plain_window(
            &card.output,
            width.saturating_sub(4).max(1),
            0,
            MAX_TOOL_OUTPUT_PREVIEW_LINES,
        );
        let pipe = if unicode { "  │ " } else { "  | " };
        for line in win.lines {
            let mut spans = vec![Span::styled(pipe, theme.dim_style())];
            spans.extend(retint_spans(line.spans, theme.dim_style(), theme));
            out.push(Line::from(spans));
        }
    }
    out
}

/// Re-tint spans emitted by [`crate::render`] onto [`TuiTheme`] tokens (zero legacy ANSI colors).
fn retint_spans(spans: Vec<Span<'static>>, base: Style, theme: &TuiTheme) -> Vec<Span<'static>> {
    spans
        .into_iter()
        .map(|s| {
            let mut st = base;
            if s.style.add_modifier.contains(Modifier::BOLD) {
                st = st.add_modifier(Modifier::BOLD);
            }
            if s.style.add_modifier.contains(Modifier::ITALIC) {
                st = st.add_modifier(Modifier::ITALIC);
            }
            if s.style.add_modifier.contains(Modifier::UNDERLINED) {
                st = st.add_modifier(Modifier::UNDERLINED);
            }
            if s.style.fg.is_some() && !s.style.add_modifier.contains(Modifier::BOLD) {
                st = st.fg(theme.overlay1_color());
            }
            Span::styled(s.content, st)
        })
        .collect()
}

fn draw_line(buf: &mut Buffer, mut x: u16, y: u16, right: u16, line: &Line<'_>, base: Style) {
    for span in &line.spans {
        let style = base.patch(span.style);
        for g in span.content.as_ref().graphemes(true) {
            let gw = UnicodeWidthStr::width(g);
            if gw == 0 {
                continue;
            }
            if x.saturating_add(gw as u16) > right {
                return;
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

    fn render_str(ts: &mut TranscriptState, w: u16, h: u16) -> (Buffer, String) {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
        ts.render(Rect::new(0, 0, w, h), &theme, true, &mut buf);
        let txt = (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        (buf, txt)
    }

    #[test]
    fn per_message_cache_avoids_full_rewrap_on_streamed_tokens() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut ts = TranscriptState::new();
        for i in 0..10 {
            ts.push_message(TranscriptRole::User, format!("question {i}"));
            ts.push_message(TranscriptRole::Assistant, format!("answer {i}"));
        }
        ts.ensure_layout(60, &theme);
        let initial_rewraps = ts.rewrap_count();
        assert_eq!(initial_rewraps, 20);

        // Streaming 5 deltas into the last assistant message rewraps ONLY that 1 message each time!
        for tok in [" one", " two", " three", " four", " five"] {
            ts.append_delta(TranscriptRole::Assistant, tok);
            ts.ensure_layout(60, &theme);
        }
        assert_eq!(ts.rewrap_count(), initial_rewraps + 5);
    }

    #[test]
    fn calm_tool_cards_reasoning_toggle_scroll_anchor_and_latest_indicator() {
        let mut ts = TranscriptState::new();
        ts.push_message(TranscriptRole::User, "check slash.rs");
        ts.push_message(TranscriptRole::Reasoning, "step 1\nstep 2");
        ts.push_tool_card(ToolCard {
            call_id: "c1".into(),
            tool_name: "read".into(),
            target: "src/slash.rs".into(),
            status: ToolCardStatus::Success,
            output: "line A\nline B".into(),
        });
        ts.push_tool_card(ToolCard {
            call_id: "c2".into(),
            tool_name: "bash".into(),
            target: "cargo test".into(),
            status: ToolCardStatus::Running,
            output: String::new(),
        });
        ts.push_message(TranscriptRole::Assistant, "Looks good.");

        // Default: reasoning collapsed, tool logs folded, fits in 30 rows -> no scrollbar & no ↓ Latest.
        let (buf, txt) = render_str(&mut ts, 80, 30);
        assert!(txt.contains("You") && txt.contains("Agent"));
        assert!(txt.contains("✓ read") && txt.contains("src/slash.rs"));
        assert!(txt.contains("◐ bash") && txt.contains("cargo test"));
        assert!(txt.contains("▸ reasoning"));
        assert!(
            !txt.contains("line A"),
            "tool logs should be folded by default"
        );
        assert!(
            !txt.contains("↓ Latest"),
            "Latest pill must stay hidden at bottom"
        );
        assert!(
            ts.hits().metrics.is_none(),
            "scrollbar must hide when max_offset == 0"
        );
        assert_eq!(buf[(79, 0)].symbol(), " ");

        // Alt-R expands reasoning; Ctrl-O expands tool logs.
        assert_eq!(
            ts.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT)),
            TranscriptAction::ToggledReasoning(true)
        );
        assert_eq!(
            ts.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            TranscriptAction::ToggledTools(true)
        );
        let (_, expanded_txt) = render_str(&mut ts, 80, 30);
        assert!(expanded_txt.contains("step 1") && expanded_txt.contains("line A"));

        // Overflow viewport + scroll up shows ↓ Latest + slim scrollbar and keeps anchor stable on stream!
        for i in 0..25 {
            ts.push_message(TranscriptRole::Assistant, format!("history line {i}"));
        }
        let _ = render_str(&mut ts, 80, 10);
        ts.scroll_up(5);
        let anchored_offset = ts.offset_from_bottom();
        let (_, scrolled_txt) = render_str(&mut ts, 80, 10);
        assert!(scrolled_txt.contains("↓ Latest"));
        assert!(ts.hits().metrics.is_some());

        // New streamed message bumps offset_from_bottom so the viewport does not jump.
        ts.push_message(TranscriptRole::Assistant, "new streamed chunk");
        let _ = render_str(&mut ts, 80, 10);
        assert!(ts.offset_from_bottom() > anchored_offset);
    }
}
