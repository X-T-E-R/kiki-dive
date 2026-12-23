//! Optional collapsible left sidebar rail (`herdr`-grade multi-machine, worktree,
//! and live agent navigator).

use std::collections::{BTreeMap, HashSet};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::StatefulWidget;
use unicode_width::UnicodeWidthStr;

use crate::synergy::tokens::ColorDepth;
use crate::tui::chrome::truncate_end_width;
use crate::tui::theme::{Attention, AttentionGlyphSet, BadgeKind, TuiTheme, badge_glyph};

pub const RAIL_COMPACT_WIDTH: u16 = 4;
pub const RAIL_DEFAULT_WIDTH: u16 = 26;
pub const RAIL_MIN_WIDTH: u16 = 18;
pub const RAIL_MAX_WIDTH: u16 = 36;
pub const RAIL_DOUBLE_CLICK_MS: u64 = 350;
pub const RAIL_MIN_SECTION_ROWS: u16 = 3;
pub const RAIL_SPLIT_MIN: f32 = 0.1;
pub const RAIL_SPLIT_MAX: f32 = 0.9;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RailMode {
    Hidden,
    Compact,
    #[default]
    Expanded,
}
impl RailMode {
    pub fn width(self, expanded_width: u16) -> u16 {
        match self {
            Self::Hidden => 0,
            Self::Compact => RAIL_COMPACT_WIDTH,
            Self::Expanded => expanded_width.clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RailMachineHealth {
    #[default]
    Online,
    Reconnecting,
    AuthRequired,
    Error,
    Offline,
}
impl RailMachineHealth {
    pub const fn is_stale(self) -> bool {
        !matches!(self, Self::Online)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailMachine {
    pub id: String,
    pub label: String,
    pub health: RailMachineHealth,
    pub collapsed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailWorkspace {
    pub id: String,
    pub machine_id: String,
    pub label: String,
    pub branch: Option<String>,
    pub ahead: u16,
    pub behind: u16,
    pub dirty: bool,
    pub attention: Attention,
    pub worktree_key: Option<String>,
    pub is_linked_worktree: bool,
    pub active: bool,
    pub collapsed: bool,
}
impl RailWorkspace {
    pub fn display_label(&self) -> &str {
        if self.is_linked_worktree {
            self.label.strip_prefix("worktree/").unwrap_or(&self.label)
        } else {
            &self.label
        }
    }
    pub fn git_status_badge(&self) -> Option<String> {
        if self.is_linked_worktree {
            return None;
        }
        let mut s = String::new();
        if self.ahead > 0 {
            s.push_str(&format!("↑{}", self.ahead));
        }
        if self.behind > 0 {
            s.push_str(&format!("↓{}", self.behind));
        }
        if self.dirty {
            s.push('*');
        }
        (!s.is_empty()).then_some(s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailAgent {
    pub id: String,
    pub machine_id: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub tab_label: Option<String>,
    pub agent_name: String,
    pub attention: Attention,
    pub state_change_seq: u64,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowTokenKind {
    StateIcon,
    GitStatus,
    Text,
}
impl RowTokenKind {
    pub const fn is_fixed(self) -> bool {
        matches!(self, Self::StateIcon | Self::GitStatus)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowToken {
    pub kind: RowTokenKind,
    pub text: String,
    pub style: Style,
}
impl RowToken {
    pub fn state_icon(text: impl Into<String>, style: Style) -> Self {
        Self {
            kind: RowTokenKind::StateIcon,
            text: text.into(),
            style,
        }
    }
    pub fn git_status(text: impl Into<String>, style: Style) -> Self {
        Self {
            kind: RowTokenKind::GitStatus,
            text: text.into(),
            style,
        }
    }
    pub fn text(text: impl Into<String>, style: Style) -> Self {
        Self {
            kind: RowTokenKind::Text,
            text: text.into(),
            style,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub text: String,
    pub style: Style,
}

fn sep(prev: RowTokenKind, next: RowTokenKind, unicode: bool) -> &'static str {
    if prev == RowTokenKind::StateIcon || next == RowTokenKind::GitStatus {
        " "
    } else {
        [" . ", " · "][usize::from(unicode)]
    }
}

fn min_w(toks: &[&RowToken], vis: &[bool], uni: bool) -> usize {
    let (mut w, mut prev) = (0usize, None);
    for (t, &v) in toks.iter().zip(vis) {
        if !v {
            continue;
        }
        if let Some(p) = prev {
            w += sep(p, t.kind, uni).width();
        }
        w += if t.kind.is_fixed() { t.text.width() } else { 1 };
        prev = Some(t.kind);
    }
    w
}

/// Fair round-robin width-budget tokenized row engine.
/// Drops flexible tokens left-to-right on overflow (preserving rightmost specificity)
/// and distributes remaining cells round-robin `+1` per pass across surviving flexible tokens.
pub fn resolved_token_spans(
    tokens: &[RowToken],
    max_w: usize,
    sep_style: Style,
    unicode: bool,
) -> Vec<ResolvedSpan> {
    let active: Vec<&RowToken> = tokens.iter().filter(|t| !t.text.is_empty()).collect();
    if max_w == 0 || active.is_empty() {
        return Vec::new();
    }
    let mut vis = vec![true; active.len()];
    // Drop flexible tokens left-to-right while min width exceeds budget.
    for (i, t) in active.iter().enumerate() {
        if min_w(&active, &vis, unicode) <= max_w {
            break;
        }
        if !t.kind.is_fixed() {
            vis[i] = false;
        }
    }
    if min_w(&active, &vis, unicode) > max_w {
        for (i, t) in active.iter().enumerate() {
            if t.kind == RowTokenKind::GitStatus {
                vis[i] = false;
            }
        }
    }
    let base_w = min_w(&active, &vis, unicode);
    if base_w > max_w {
        let first = active.iter().zip(&vis).find(|(_, v)| **v);
        return first
            .map(|(t, _)| {
                let text = truncate_end_width(&t.text, max_w, unicode);
                vec![ResolvedSpan {
                    text,
                    style: t.style,
                }]
            })
            .unwrap_or_default();
    }
    let needs: Vec<usize> = active.iter().map(|t| t.text.width()).collect();
    let mut bud: Vec<usize> = active
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if !vis[i] {
                0
            } else if t.kind.is_fixed() {
                needs[i]
            } else {
                1.min(needs[i])
            }
        })
        .collect();
    let mut rem = max_w - base_w;
    while rem > 0 {
        let mut grew = false;
        for (i, t) in active.iter().enumerate() {
            if vis[i] && !t.kind.is_fixed() && bud[i] < needs[i] && rem > 0 {
                bud[i] += 1;
                rem -= 1;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let (mut out, mut prev) = (Vec::new(), None);
    for (i, t) in active.iter().enumerate() {
        if !vis[i] {
            continue;
        }
        if let Some(p) = prev {
            out.push(ResolvedSpan {
                text: sep(p, t.kind, unicode).into(),
                style: sep_style,
            });
        }
        let text = if t.kind.is_fixed() {
            t.text.clone()
        } else {
            truncate_end_width(&t.text, bud[i], unicode)
        };
        out.push(ResolvedSpan {
            text,
            style: t.style,
        });
        prev = Some(t.kind);
    }
    out
}

pub fn displayed_workspace_attention(
    root: &RailWorkspace,
    children: &[&RailWorkspace],
) -> Attention {
    if !root.collapsed {
        return root.attention;
    }
    children
        .iter()
        .fold(root.attention, |acc, c| acc.escalate(c.attention))
}

pub fn expanded_section_heights(total_rows: u16, split_ratio: f32) -> (u16, u16) {
    if total_rows <= 1 {
        return (total_rows, 0);
    }
    let avail = total_rows - 1;
    let ratio = if split_ratio.is_finite() {
        split_ratio.clamp(RAIL_SPLIT_MIN, RAIL_SPLIT_MAX)
    } else {
        0.5
    };
    let mut top =
        ((f32::from(avail) * ratio).round() as u16).clamp(1, avail.saturating_sub(1).max(1));
    if avail >= RAIL_MIN_SECTION_ROWS * 2 {
        top = top.clamp(RAIL_MIN_SECTION_ROWS, avail - RAIL_MIN_SECTION_ROWS);
    }
    (top, avail - top)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RailHitTarget {
    Machine(String),
    Workspace(String),
    Worktree(String),
    WorktreeToggle(String),
    Agent(String),
    WidthDivider,
    SectionDivider,
    ToggleCollapse,
    NewWorkspace,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RailEffect {
    SelectWorkspace(String),
    SelectWorktree(String),
    SelectAgent(String),
    ToggleGroup(String),
    ToggleCollapse,
    ResizeWidth(u16),
    ResizeSplit(f32),
    ResetWidth,
    NewWorkspace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailHitBox {
    pub target: RailHitTarget,
    pub rect: Rect,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RailHitMap {
    boxes: Vec<RailHitBox>,
    pub rail_rect: Rect,
}
impl RailHitMap {
    pub fn clear(&mut self) {
        self.boxes.clear();
        self.rail_rect = Rect::default();
    }
    pub fn push(&mut self, target: RailHitTarget, rect: Rect) {
        if rect.width > 0 && rect.height > 0 {
            self.boxes.push(RailHitBox { target, rect });
        }
    }
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&RailHitTarget> {
        let hit = |b: &&RailHitBox| {
            col >= b.rect.x && col < b.rect.right() && row >= b.rect.y && row < b.rect.bottom()
        };
        self.boxes.iter().rev().find(hit).map(|b| &b.target)
    }
    pub fn find(&self, target: &RailHitTarget) -> Option<Rect> {
        self.boxes
            .iter()
            .find(|b| &b.target == target)
            .map(|b| b.rect)
    }
    pub fn boxes(&self) -> &[RailHitBox] {
        &self.boxes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RailDrag {
    Width,
    Section,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RailInteraction {
    drag: Option<RailDrag>,
    last_width_click_ms: Option<u64>,
}
impl RailInteraction {
    pub fn handle_mouse(
        &mut self,
        ev: MouseEvent,
        now_ms: u64,
        hits: &RailHitMap,
    ) -> Option<RailEffect> {
        use {MouseButton as B, MouseEventKind as K, RailEffect as E, RailHitTarget as H};
        match ev.kind {
            K::Down(B::Left) => match hits.hit_test(ev.column, ev.row)? {
                H::WidthDivider => {
                    let dbl = self
                        .last_width_click_ms
                        .is_some_and(|p| now_ms.saturating_sub(p) <= RAIL_DOUBLE_CLICK_MS);
                    if dbl {
                        (self.last_width_click_ms, self.drag) = (None, None);
                        return Some(E::ResetWidth);
                    }
                    (self.last_width_click_ms, self.drag) = (Some(now_ms), Some(RailDrag::Width));
                    None
                }
                H::SectionDivider => {
                    self.drag = Some(RailDrag::Section);
                    None
                }
                H::Workspace(id) => Some(E::SelectWorkspace(id.clone())),
                H::Worktree(id) => Some(E::SelectWorktree(id.clone())),
                H::Agent(id) => Some(E::SelectAgent(id.clone())),
                H::Machine(id) | H::WorktreeToggle(id) => Some(E::ToggleGroup(id.clone())),
                H::ToggleCollapse => Some(E::ToggleCollapse),
                H::NewWorkspace => Some(E::NewWorkspace),
            },
            K::Drag(B::Left) => match self.drag? {
                RailDrag::Width => {
                    let w = ev.column.saturating_sub(hits.rail_rect.x).saturating_add(1);
                    Some(E::ResizeWidth(w.clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH)))
                }
                RailDrag::Section => {
                    let num = f32::from(ev.row.saturating_sub(hits.rail_rect.y));
                    let den = f32::from(hits.rail_rect.height.max(1));
                    Some(E::ResizeSplit(
                        (num / den).clamp(RAIL_SPLIT_MIN, RAIL_SPLIT_MAX),
                    ))
                }
            },
            K::Up(B::Left) => {
                self.drag = None;
                None
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RailState {
    pub mode: RailMode,
    pub expanded_width: u16,
    pub section_split: f32,
    pub machines: Vec<RailMachine>,
    pub workspaces: Vec<RailWorkspace>,
    pub agents: Vec<RailAgent>,
    pub glyph_set: AttentionGlyphSet,
    pub mouse_capture: bool,
    pub unicode: bool,
    pub interaction: RailInteraction,
}
impl Default for RailState {
    fn default() -> Self {
        Self {
            mode: RailMode::Expanded,
            expanded_width: RAIL_DEFAULT_WIDTH,
            section_split: 0.55,
            machines: Vec::new(),
            workspaces: Vec::new(),
            agents: Vec::new(),
            glyph_set: AttentionGlyphSet::Dots,
            mouse_capture: true,
            unicode: true,
            interaction: RailInteraction::default(),
        }
    }
}
impl RailState {
    pub fn width(&self) -> u16 {
        self.mode.width(self.expanded_width)
    }
    pub fn handle_mouse(
        &mut self,
        ev: MouseEvent,
        now_ms: u64,
        hits: &RailHitMap,
    ) -> Option<RailEffect> {
        self.mouse_capture
            .then(|| self.interaction.handle_mouse(ev, now_ms, hits))
            .flatten()
    }
}

pub struct RailWidget<'a>(&'a RailState, &'a TuiTheme);
impl<'a> RailWidget<'a> {
    pub const fn new(state: &'a RailState, theme: &'a TuiTheme) -> Self {
        Self(state, theme)
    }
}
impl StatefulWidget for RailWidget<'_> {
    type State = RailHitMap;
    fn render(self, area: Rect, buf: &mut Buffer, hits: &mut Self::State) {
        render_rail(self.0, self.1, area, buf, hits);
    }
}

struct Ctx<'a>(
    &'a RailState,
    &'a TuiTheme,
    &'a mut Buffer,
    &'a mut RailHitMap,
);
impl Ctx<'_> {
    fn row_styles(&self, active: bool, stale: bool) -> (Style, Style) {
        let mut bg = if active {
            self.1.active_row_style()
        } else {
            Style::default()
        };
        let mut fg = if active {
            bg
        } else {
            Style::default().fg(self.1.adaptive().text_fg)
        };
        if stale {
            (bg, fg) = (
                bg.add_modifier(Modifier::DIM),
                fg.add_modifier(Modifier::DIM),
            );
        }
        (bg, fg)
    }
    fn paint_bg(&mut self, x: u16, y: u16, w: u16, st: Style) {
        for c in x..x.saturating_add(w) {
            self.2[(c, y)].set_symbol(" ").set_style(st);
        }
    }
    fn put(&mut self, x: u16, y: u16, right: u16, txt: &str, st: Style) -> u16 {
        let rem = usize::from(right.saturating_sub(x));
        if rem == 0 {
            x
        } else {
            self.2.set_stringn(x, y, txt, rem, st).0.min(right)
        }
    }
    fn put_tokens(&mut self, mut x: u16, y: u16, right: u16, toks: &[RowToken]) {
        let bud = usize::from(right.saturating_sub(x));
        for sp in resolved_token_spans(toks, bud, self.1.dim_style(), self.0.unicode) {
            x = self.put(x, y, right, &sp.text, sp.style);
        }
    }
    fn hit(&mut self, tgt: RailHitTarget, rect: Rect) {
        if self.0.mouse_capture {
            self.3.push(tgt, rect);
        }
    }
}

pub fn render_rail(
    s: &RailState,
    t: &TuiTheme,
    area: Rect,
    buf: &mut Buffer,
    hits: &mut RailHitMap,
) {
    hits.clear();
    let clip = area.intersection(*buf.area());
    let w = s.width().min(clip.width);
    if w == 0 || clip.height == 0 {
        return;
    }
    let rr = Rect::new(clip.x, clip.y, w, clip.height);
    hits.rail_rect = rr;
    let bg = if t.depth() == ColorDepth::Mono {
        Style::default()
    } else {
        Style::default().fg(t.adaptive().text_fg).bg(t.sidebar_bg())
    };
    let mut ctx = Ctx(s, t, buf, hits);
    let (div_x, vbar) = (rr.right() - 1, ["|", "│"][usize::from(s.unicode)]);
    let hair = Style::default().fg(t.surface_dim_color());
    for y in rr.y..rr.bottom() {
        ctx.paint_bg(rr.x, y, rr.width, bg);
        ctx.2[(div_x, y)].set_symbol(vbar).set_style(hair);
    }
    if s.mode == RailMode::Expanded {
        ctx.hit(
            RailHitTarget::WidthDivider,
            Rect::new(div_x, rr.y, 1, rr.height),
        );
    }
    let inner = Rect::new(rr.x, rr.y, rr.width - 1, rr.height);
    if inner.width == 0 {
        return;
    }
    match s.mode {
        RailMode::Hidden => {}
        RailMode::Compact => render_compact(&mut ctx, inner),
        RailMode::Expanded => render_expanded(&mut ctx, inner),
    }
}

fn sorted_agents(agents: &[RailAgent]) -> Vec<&RailAgent> {
    let mut out: Vec<&RailAgent> = agents.iter().collect();
    out.sort_by(|a, b| {
        b.attention
            .priority()
            .cmp(&a.attention.priority())
            .then_with(|| b.state_change_seq.cmp(&a.state_change_seq))
    });
    out
}

fn draw_hbar(ctx: &mut Ctx<'_>, area: Rect, y: u16) {
    let (hbar, st) = (
        ["-", "─"][usize::from(ctx.0.unicode)],
        Style::default().fg(ctx.1.surface_dim_color()),
    );
    for x in area.x..area.right() {
        ctx.2[(x, y)].set_symbol(hbar).set_style(st);
    }
}

fn render_compact(ctx: &mut Ctx<'_>, inner: Rect) {
    let (s, t) = (ctx.0, ctx.1);
    let (top_h, bot_h) = expanded_section_heights(inner.height, s.section_split);
    let roots = s
        .workspaces
        .iter()
        .filter(|w| !w.is_linked_worktree)
        .enumerate();
    for (y, (i, ws)) in (inner.y..inner.y + top_h).zip(roots) {
        let st = if ws.active {
            t.active_row_style()
        } else {
            Style::default()
        };
        if ws.active {
            ctx.paint_bg(inner.x, y, inner.width, st);
        }
        ctx.put(
            inner.x,
            y,
            inner.right(),
            &format!("{}", (i + 1).min(9)),
            st,
        );
        let g = badge_glyph(ws.attention, s.glyph_set);
        ctx.put(
            inner.x + 2,
            y,
            inner.right(),
            g,
            st.patch(t.attention_style(ws.attention)),
        );
        ctx.hit(
            RailHitTarget::Workspace(ws.id.clone()),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
    let div_y = inner.y + top_h;
    if div_y < inner.bottom() {
        draw_hbar(ctx, inner, div_y);
    }
    let a_end = inner
        .bottom()
        .saturating_sub(u16::from(s.mouse_capture && bot_h > 1));
    for (ay, ag) in (div_y + 1..a_end).zip(sorted_agents(&s.agents)) {
        let g = badge_glyph(ag.attention, s.glyph_set);
        ctx.put(
            inner.x + 1,
            ay,
            inner.right(),
            g,
            t.attention_style(ag.attention),
        );
        ctx.hit(
            RailHitTarget::Agent(ag.id.clone()),
            Rect::new(inner.x, ay, inner.width, 1),
        );
    }
    if s.mouse_capture && inner.height >= 2 {
        let ey = inner.bottom() - 1;
        let g = [" > ", " » "][usize::from(s.unicode)];
        ctx.put(inner.x, ey, inner.right(), g, t.dim_style());
        ctx.hit(
            RailHitTarget::ToggleCollapse,
            Rect::new(inner.x, ey, inner.width, 1),
        );
    }
}

fn render_expanded(ctx: &mut Ctx<'_>, inner: Rect) {
    let (top_h, bot_h) = expanded_section_heights(inner.height, ctx.0.section_split);
    render_spaces(ctx, Rect::new(inner.x, inner.y, inner.width, top_h));
    let div_y = inner.y + top_h;
    if div_y < inner.bottom() {
        draw_hbar(ctx, inner, div_y);
        ctx.hit(
            RailHitTarget::SectionDivider,
            Rect::new(inner.x, div_y, inner.width, 1),
        );
    }
    if bot_h > 0 {
        render_agents(ctx, Rect::new(inner.x, div_y + 1, inner.width, bot_h));
    }
}

fn chev(collapsed: bool, uni: bool) -> &'static str {
    match (collapsed, uni) {
        (true, true) => "▸",
        (true, false) => ">",
        (false, true) => "▾",
        (false, false) => "v",
    }
}

fn render_spaces(ctx: &mut Ctx<'_>, area: Rect) {
    if area.height == 0 {
        return;
    }
    let (s, t) = (ctx.0, ctx.1);
    let multi = s.machines.len() > 1;
    let hdr = if multi { " machines" } else { " spaces" };
    ctx.put(
        area.x,
        area.y,
        area.right(),
        hdr,
        t.dim_style().add_modifier(Modifier::BOLD),
    );
    let footer = u16::from(s.mouse_capture && area.height >= 3);
    let (mut y, end_y) = (area.y + 1, area.bottom().saturating_sub(footer));
    if multi {
        for m in &s.machines {
            if y >= end_y {
                break;
            }
            let mut ms = Style::default()
                .fg(t.adaptive().text_fg)
                .add_modifier(Modifier::BOLD);
            if m.health.is_stale() {
                ms = ms.add_modifier(Modifier::DIM);
            }
            let badge = match m.health {
                RailMachineHealth::Online => {
                    RowToken::git_status(["*", "●"][usize::from(s.unicode)], t.ok_style())
                }
                RailMachineHealth::AuthRequired => {
                    RowToken::git_status("!auth", t.badge_style(BadgeKind::Warn))
                }
                RailMachineHealth::Error | RailMachineHealth::Offline => {
                    RowToken::git_status("!err", t.badge_style(BadgeKind::Error))
                }
                RailMachineHealth::Reconnecting => {
                    RowToken::git_status(["~", "◐"][usize::from(s.unicode)], t.warn_style())
                }
            };
            let toks = [
                RowToken::state_icon(chev(m.collapsed, s.unicode), t.dim_style()),
                RowToken::text(&m.label, ms),
                badge,
            ];
            ctx.put_tokens(area.x + 1, y, area.right(), &toks);
            ctx.hit(
                RailHitTarget::Machine(m.id.clone()),
                Rect::new(area.x, y, area.width, 1),
            );
            y += 1;
            if !m.collapsed {
                let ws: Vec<&RailWorkspace> = s
                    .workspaces
                    .iter()
                    .filter(|w| w.machine_id == m.id)
                    .collect();
                render_tree(
                    ctx,
                    &ws,
                    area.x + 3,
                    area,
                    &mut y,
                    end_y,
                    m.health.is_stale(),
                );
            }
        }
    } else {
        let ws: Vec<&RailWorkspace> = s.workspaces.iter().collect();
        let stale = s.machines.first().is_some_and(|m| m.health.is_stale());
        render_tree(ctx, &ws, area.x + 1, area, &mut y, end_y, stale);
    }
    if footer > 0 {
        let fy = area.bottom() - 1;
        ctx.put(area.x + 1, fy, area.right(), "+ new", t.dim_style());
        let fw = 5.min(area.width.saturating_sub(1));
        ctx.hit(
            RailHitTarget::NewWorkspace,
            Rect::new(area.x + 1, fy, fw, 1),
        );
    }
}

fn render_tree(
    ctx: &mut Ctx<'_>,
    ws_list: &[&RailWorkspace],
    indent: u16,
    area: Rect,
    y: &mut u16,
    end_y: u16,
    stale: bool,
) {
    let (s, t) = (ctx.0, ctx.1);
    let mut children_map: BTreeMap<&str, Vec<&RailWorkspace>> = BTreeMap::new();
    let mut roots: HashSet<&str> = HashSet::new();
    for w in ws_list {
        if let Some(k) = w.worktree_key.as_deref() {
            if w.is_linked_worktree {
                children_map.entry(k).or_default().push(w);
            } else {
                roots.insert(k);
            }
        }
    }
    for w in ws_list {
        if *y >= end_y {
            break;
        }
        if w.is_linked_worktree && w.worktree_key.as_deref().is_some_and(|k| roots.contains(k)) {
            continue;
        }
        let kids = w
            .worktree_key
            .as_deref()
            .and_then(|k| children_map.get(k))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let att = displayed_workspace_attention(w, kids);
        let (bg, fg) = ctx.row_styles(w.active, stale);
        if w.active {
            ctx.paint_bg(area.x, *y, area.width, bg);
        }
        let mut toks = vec![
            RowToken::state_icon(
                badge_glyph(att, s.glyph_set),
                bg.patch(t.attention_style(att)),
            ),
            RowToken::text(w.display_label(), fg),
        ];
        if let Some(g) = w.git_status_badge() {
            toks.push(RowToken::git_status(g, t.dim_style()));
        }
        let row_r = area.right().saturating_sub(u16::from(!kids.is_empty()) * 2);
        ctx.put_tokens(indent, *y, row_r, &toks);
        ctx.hit(
            RailHitTarget::Workspace(w.id.clone()),
            Rect::new(area.x, *y, row_r.saturating_sub(area.x), 1),
        );
        if !kids.is_empty() && area.right() > indent + 2 {
            let cx = area.right() - 2;
            let st = Style::default().fg(t.focus_accent_color());
            ctx.put(cx, *y, area.right(), chev(w.collapsed, s.unicode), st);
            ctx.hit(
                RailHitTarget::WorktreeToggle(w.id.clone()),
                Rect::new(cx, *y, 2, 1),
            );
        }
        *y += 1;
        let shown: Vec<&RailWorkspace> = if w.collapsed {
            kids.iter().copied().filter(|c| c.active).collect()
        } else {
            kids.to_vec()
        };
        let last = shown.len().saturating_sub(1);
        for (ci, child) in shown.iter().enumerate() {
            if *y >= end_y {
                break;
            }
            let pref = match (ci == last, s.unicode) {
                (true, true) => "└─ ",
                (true, false) => "`- ",
                (false, true) => "├─ ",
                (false, false) => "|- ",
            };
            let (cbg, cfg) = ctx.row_styles(child.active, stale);
            if child.active {
                ctx.paint_bg(area.x, *y, area.width, cbg);
            }
            let ax = ctx.put(
                (indent + 2).min(area.right()),
                *y,
                area.right(),
                pref,
                t.dim_style(),
            );
            let ctoks = [
                RowToken::state_icon(
                    badge_glyph(child.attention, s.glyph_set),
                    cbg.patch(t.attention_style(child.attention)),
                ),
                RowToken::text(child.display_label(), cfg),
            ];
            ctx.put_tokens(ax, *y, area.right(), &ctoks);
            ctx.hit(
                RailHitTarget::Worktree(child.id.clone()),
                Rect::new(area.x, *y, area.width, 1),
            );
            *y += 1;
        }
    }
}

fn render_agents(ctx: &mut Ctx<'_>, area: Rect) {
    let (s, t) = (ctx.0, ctx.1);
    ctx.put(
        area.x,
        area.y,
        area.right(),
        " agents",
        t.dim_style().add_modifier(Modifier::BOLD),
    );
    let multi = s.machines.len() > 1;
    let m_info: BTreeMap<&str, (&str, bool)> = s
        .machines
        .iter()
        .map(|m| (m.id.as_str(), (m.label.as_str(), m.health.is_stale())))
        .collect();
    let footer = u16::from(s.mouse_capture && area.height >= 2);
    let (mut y, end_y) = (area.y + 1, area.bottom().saturating_sub(footer));
    let ordered = sorted_agents(&s.agents);
    if ordered.is_empty() && y < end_y {
        ctx.put(
            area.x + 1,
            y,
            area.right(),
            "no active agents",
            t.dim_style(),
        );
    }
    for ag in ordered {
        if y >= end_y {
            break;
        }
        let (mlbl, stale) = m_info
            .get(ag.machine_id.as_str())
            .copied()
            .unwrap_or(("", false));
        let (bg, fg) = ctx.row_styles(ag.active, stale);
        if ag.active {
            ctx.paint_bg(area.x, y, area.width, bg);
        }
        let mut toks = vec![RowToken::state_icon(
            badge_glyph(ag.attention, s.glyph_set),
            bg.patch(t.attention_style(ag.attention)),
        )];
        if multi && !mlbl.is_empty() {
            toks.push(RowToken::text(mlbl, t.dim_style()));
        }
        toks.push(RowToken::text(&ag.workspace_label, t.dim_style()));
        if let Some(tab) = ag.tab_label.as_deref().filter(|x| !x.is_empty()) {
            toks.push(RowToken::text(tab, t.dim_style()));
        }
        toks.push(RowToken::text(&ag.agent_name, fg));
        ctx.put_tokens(area.x + 1, y, area.right(), &toks);
        ctx.hit(
            RailHitTarget::Agent(ag.id.clone()),
            Rect::new(area.x, y, area.width, 1),
        );
        y += 1;
    }
    if footer > 0 {
        let (fy, cx) = (
            area.bottom() - 1,
            area.right().saturating_sub(2).max(area.x),
        );
        ctx.put(
            cx,
            fy,
            area.right(),
            ["<", "«"][usize::from(s.unicode)],
            t.dim_style(),
        );
        ctx.hit(
            RailHitTarget::ToggleCollapse,
            Rect::new(cx, fy, (area.right() - cx).min(2), 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::ThemeMode;
    use crossterm::event::KeyModifiers;

    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn fair_round_robin_cjk_budget_and_left_to_right_shedding() {
        let base = Style::default();
        let toks = vec![
            RowToken::state_icon("●", base),
            RowToken::text("gpu-cluster-east", base),
            RowToken::text("核心项目空间", base),
            RowToken::text("pi-agent", base),
        ];
        // Min width for all 4 tokens = 1 + 1 + 1 + 3 + 1 + 3 + 1 = 11 -> max_w 10 MUST shed leftmost flex.
        // Remaining 3 cells distribute round-robin: "核…" (3 cells) + "p…" (2 cells) => "● 核… · p…" (10 cells).
        let s10: String = resolved_token_spans(&toks, 10, base, true)
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(
            s10.width() <= 10 && !s10.contains("gpu") && s10.contains("核") && s10.contains("p…"),
            "unexpected s10: {s10:?}"
        );
        // At max_w = 6 (< 7), both left flex tokens shed while fixed icon + rightmost flex survive.
        let s6: String = resolved_token_spans(&toks, 6, base, true)
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(
            s6.width() <= 6 && !s6.contains("gpu") && !s6.contains("核") && s6.contains("pi"),
            "unexpected s6: {s6:?}"
        );

        let fair_toks = vec![
            RowToken::state_icon("●", base),
            RowToken::text("abcdefghij", base),
            RowToken::text("一二三四五六", base),
        ];
        let fair = resolved_token_spans(&fair_toks, 17, base, true);
        let texts: Vec<_> = fair
            .iter()
            .filter(|s| s.text != "●" && s.text != " " && s.text != " · ")
            .collect();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].text.width().abs_diff(texts[1].text.width()) <= 2);
    }

    #[test]
    fn collapsed_worktree_attention_bubbling_active_pinning_and_git_elision() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let ws = |id: &str, lbl: &str, att, linked, active, collapsed| RailWorkspace {
            id: id.into(),
            machine_id: "local".into(),
            label: lbl.into(),
            branch: Some("main".into()),
            ahead: 4,
            behind: 1,
            dirty: true,
            attention: att,
            worktree_key: Some("k".into()),
            is_linked_worktree: linked,
            active,
            collapsed,
        };
        let root = ws("r", "zenpi", Attention::IdleSeen, false, false, true);
        let hidden = ws(
            "c1",
            "worktree/auth",
            Attention::Blocked,
            true,
            false,
            false,
        );
        let pinned = ws(
            "c2",
            "worktree/fix-ssh",
            Attention::Working,
            true,
            true,
            false,
        );
        assert_eq!(
            displayed_workspace_attention(&root, &[&hidden, &pinned]),
            Attention::Blocked
        );
        assert!(pinned.git_status_badge().is_none() && pinned.display_label() == "fix-ssh");

        let state = RailState {
            glyph_set: AttentionGlyphSet::Symbols,
            workspaces: vec![root, hidden, pinned],
            ..RailState::default()
        };
        let (mut buf, mut hits) = (
            Buffer::empty(Rect::new(0, 0, 26, 14)),
            RailHitMap::default(),
        );
        render_rail(&state, &theme, Rect::new(0, 0, 26, 14), &mut buf, &mut hits);
        let rs = rows(&buf);
        let all = rs.join("\n");
        assert!(
            rs[0].contains("spaces")
                && rs[1].contains("×")
                && rs[2].contains("└─ ")
                && rs[2].contains("fix-ssh")
        );
        assert!(!all.contains("worktree/") && !all.contains("auth") && !rs[2].contains("↑4"));
    }

    #[test]
    fn modes_multi_machine_dimming_split_clamp_and_350ms_double_click_reset() {
        assert_eq!(
            (
                RailMode::Hidden.width(26),
                RailMode::Compact.width(26),
                RailMode::Expanded.width(10),
                RailMode::Expanded.width(50)
            ),
            (0, 4, 18, 36)
        );
        let (t, b) = expanded_section_heights(10, 0.01);
        assert!(t >= 3 && b >= 3 && t + b == 9);

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut state = RailState {
            machines: vec![
                RailMachine {
                    id: "l".into(),
                    label: "Local".into(),
                    health: RailMachineHealth::Online,
                    collapsed: false,
                },
                RailMachine {
                    id: "g".into(),
                    label: "gpu-box".into(),
                    health: RailMachineHealth::Reconnecting,
                    collapsed: false,
                },
            ],
            workspaces: vec![RailWorkspace {
                id: "wg".into(),
                machine_id: "g".into(),
                label: "train-v4".into(),
                branch: None,
                ahead: 0,
                behind: 0,
                dirty: false,
                attention: Attention::Working,
                worktree_key: None,
                is_linked_worktree: false,
                active: false,
                collapsed: false,
            }],
            ..RailState::default()
        };
        let (mut buf, mut hits) = (
            Buffer::empty(Rect::new(0, 0, 26, 14)),
            RailHitMap::default(),
        );
        render_rail(&state, &theme, Rect::new(0, 0, 26, 14), &mut buf, &mut hits);
        let rs = rows(&buf);
        assert!(rs[0].contains("machines") && !rs.join("\n").to_lowercase().contains("online"));
        let gy = hits.find(&RailHitTarget::Workspace("wg".into())).unwrap().y;
        assert!((0..25).any(|x| buf[(x, gy)].modifier.contains(Modifier::DIM)));

        let div = hits.find(&RailHitTarget::WidthDivider).unwrap();
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: div.x,
            row: div.y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(state.handle_mouse(down, 1_000, &hits), None);
        assert_eq!(
            state.handle_mouse(down, 1_300, &hits),
            Some(RailEffect::ResetWidth)
        );
        assert_eq!(state.handle_mouse(down, 2_000, &hits), None);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 30,
            row: div.y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            state.handle_mouse(drag, 2_050, &hits),
            Some(RailEffect::ResizeWidth(31))
        );

        state.mode = RailMode::Compact;
        let mut cbuf = Buffer::empty(Rect::new(0, 0, 4, 10));
        render_rail(&state, &theme, Rect::new(0, 0, 4, 10), &mut cbuf, &mut hits);
        assert_eq!(hits.rail_rect.width, 4);
    }
}
