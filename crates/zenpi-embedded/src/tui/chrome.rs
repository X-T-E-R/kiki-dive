//! Lean max-2-row Workspace / Page+Worktree chrome bar (`herdr × zenterm`).
//! Pure projection emitting typed [`ChromeEffect`] mutations; max 2 rows ALWAYS.

use crate::directory_picker::visible_path;
use crate::synergy::ConnectionPhase;
use crate::synergy::bento::{PageViewMode, PresetKind};
use crate::synergy::tokens::ColorDepth;
use crate::tui::cells::truncate_end;
use crate::tui::theme::{BadgeKind, StatusTone, TuiTheme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::StatefulWidget;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
pub const CHROME_DRAG_THRESHOLD_COLS: u16 = 2;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChromeWorkspace {
    pub id: String,
    pub label: String,
    pub accent_index: usize,
    pub ssh_host: Option<String>,
    pub connection_phase: Option<ConnectionPhase>,
    pub env_tag: Option<String>,
    pub attention_count: usize,
    pub closable: bool,
}
impl ChromeWorkspace {
    pub fn local(id: impl Into<String>, label: impl Into<String>, accent_index: usize) -> Self {
        let mut w = Self::default();
        (w.id, w.label, w.accent_index, w.closable) = (id.into(), label.into(), accent_index, true);
        w
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ChromePageKind {
    #[default]
    Main,
    Term,
    Worktree,
}
impl ChromePageKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::Term => "Term",
            Self::Worktree => "Worktree",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromePage {
    pub id: String,
    pub label: String,
    pub kind: ChromePageKind,
    pub branch: Option<String>,
    pub dirty: bool,
    pub status: StatusTone,
    pub attention_count: usize,
    pub closable: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeModeBadge {
    Freeform,
    Preset(PresetKind),
    Dag,
}
impl Default for ChromeModeBadge {
    fn default() -> Self {
        Self::Preset(PresetKind::Project)
    }
}
impl ChromeModeBadge {
    pub const fn from_page_view(mode: PageViewMode, preset: Option<PresetKind>) -> Self {
        match (mode, preset) {
            (PageViewMode::Freeform, _) => Self::Freeform,
            (PageViewMode::Dashboard, _) => Self::Dag,
            (PageViewMode::Preset, Some(k)) => Self::Preset(k),
            (PageViewMode::Preset, None) => Self::Preset(PresetKind::Project),
        }
    }
    pub fn label(self) -> String {
        match self {
            Self::Freeform => "[FREEFORM]".into(),
            Self::Preset(k) => format!("[PRESET:{}]", k.as_str()),
            Self::Dag => "[DAG]".into(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeRenameTarget {
    Workspace(usize),
    Page(usize),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChromeRenameOutcome {
    Editing,
    Committed(String),
    ValidationError(String),
    Cancelled,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChromeEffect {
    SelectWorkspace(usize),
    CloseWorkspace(usize),
    ReorderWorkspace {
        from: usize,
        to: usize,
    },
    SelectPage(usize),
    ClosePage(usize),
    ReorderPage {
        from: usize,
        to: usize,
    },
    CommitRename {
        target: ChromeRenameTarget,
        label: String,
    },
    CycleMode,
    AddWorkspace,
    AddPage,
    ToggleRail,
    OpenNavigator,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromeRenameState {
    pub target: ChromeRenameTarget,
    pub buffer: String,
    cursor_byte: usize,
    pub error: Option<String>,
}
impl ChromeRenameState {
    pub fn new(target: ChromeRenameTarget, initial: impl Into<String>) -> Self {
        let b = initial.into();
        let n = b.len();
        Self {
            target,
            buffer: b,
            cursor_byte: n,
            error: None,
        }
    }
    pub fn handle_key(&mut self, key: KeyEvent, sibs: &[&str]) -> ChromeRenameOutcome {
        use {ChromeRenameOutcome as R, KeyCode as K};
        let ok = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let (c, b) = (self.cursor_byte, &self.buffer);
        let prev = b[..c].grapheme_indices(true).next_back().map(|x| x.0);
        let next = b[c..].graphemes(true).next().map(|g| c + g.len());
        match (key.code, prev, next) {
            (K::Esc, _, _) => return R::Cancelled,
            (K::Enter, _, _) => {
                let (t, low) = (self.buffer.trim(), self.buffer.trim().to_lowercase());
                let dup = sibs.iter().any(|s| s.trim().to_lowercase() == low);
                let msg = t.is_empty().then(|| "Name cannot be empty".into());
                self.error = msg.or_else(|| dup.then(|| format!("Duplicate name: {t}")));
                let e = self.error.clone();
                return e.map_or_else(|| R::Committed(t.into()), R::ValidationError);
            }
            (K::Home, _, _) => self.cursor_byte = 0,
            (K::End, _, _) => self.cursor_byte = self.buffer.len(),
            (K::Left, Some(i), _) => self.cursor_byte = i,
            (K::Right, _, Some(e)) => self.cursor_byte = e,
            (K::Backspace, Some(i), _) => {
                self.buffer.drain(i..c);
                (self.cursor_byte, self.error) = (i, None);
            }
            (K::Delete, _, Some(e)) => {
                self.buffer.drain(c..e);
                self.error = None;
            }
            (K::Char(ch), _, _) if !ch.is_control() && ok => {
                self.buffer.insert(c, ch);
                (self.cursor_byte, self.error) = (c + ch.len_utf8(), None);
            }
            _ => {}
        }
        R::Editing
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromeHitTarget {
    WorkspaceTab(usize),
    CloseWorkspace(usize),
    AddWorkspace,
    PageTab(usize),
    ClosePage(usize),
    AddPage,
    Scroll { row: u8, delta: i8 },
    ModeChip,
    ToggleRail,
    OpenNavigator,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromeHitBox {
    pub target: ChromeHitTarget,
    pub col: u16,
    pub row: u16,
    pub width: u16,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChromeHitMap {
    boxes: Vec<ChromeHitBox>,
    pub rename_cursor_pos: Option<(u16, u16)>,
}
impl ChromeHitMap {
    pub fn clear(&mut self) {
        self.boxes.clear();
        self.rename_cursor_pos = None;
    }
    pub fn push(&mut self, target: ChromeHitTarget, col: u16, row: u16, width: u16) {
        if width > 0 {
            self.boxes.push(ChromeHitBox {
                target,
                col,
                row,
                width,
            });
        }
    }
    pub fn hit_test(&self, col: u16, row: u16) -> Option<ChromeHitTarget> {
        let ok = |b: &&ChromeHitBox| b.row == row && col >= b.col && col < b.col + b.width;
        self.boxes.iter().rev().find(ok).map(|b| b.target)
    }
    pub fn find(&self, target: ChromeHitTarget) -> Option<ChromeHitBox> {
        self.boxes.iter().find(|b| b.target == target).copied()
    }
    pub fn boxes(&self) -> &[ChromeHitBox] {
        &self.boxes
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeMouseOutcome {
    None,
    Hover(Option<ChromeHitTarget>),
    Click(ChromeHitTarget),
    DragStart {
        source: ChromeHitTarget,
        col: u16,
        row: u16,
    },
    DragMove {
        source: ChromeHitTarget,
        over: Option<ChromeHitTarget>,
        col: u16,
        row: u16,
    },
    DragDrop {
        source: ChromeHitTarget,
        over: Option<ChromeHitTarget>,
    },
    Cancelled,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChromeDragState {
    press: Option<(ChromeHitTarget, u16, u16)>,
    dragging: bool,
}
impl ChromeDragState {
    pub const fn is_dragging(&self) -> bool {
        self.dragging
    }
    pub fn on_mouse_event(&mut self, ev: MouseEvent, hits: &ChromeHitMap) -> ChromeMouseOutcome {
        use {
            ChromeHitTarget as H, ChromeMouseOutcome as O, MouseButton as B, MouseEventKind as K,
        };
        let (col, row, over) = (ev.column, ev.row, hits.hit_test(ev.column, ev.row));
        let tab = |t| matches!(t, H::WorkspaceTab(_) | H::PageTab(_));
        let thr =
            |x: u16, y: u16| col.abs_diff(x) >= CHROME_DRAG_THRESHOLD_COLS.max(row.abs_diff(y));
        match (ev.kind, self.press, self.dragging) {
            (K::Down(B::Left), _, _) => {
                (self.press, self.dragging) = (over.map(|t| (t, col, row)), false);
                O::None
            }
            (K::Drag(B::Left), Some((source, _, _)), true) => O::DragMove {
                source,
                over,
                col,
                row,
            },
            (K::Drag(B::Left), Some((source, ox, oy)), false) if tab(source) && thr(ox, oy) => {
                self.dragging = true;
                O::DragStart { source, col, row }
            }
            (K::Up(B::Left), p, d) => {
                *self = Self::default();
                match p {
                    Some((source, _, _)) if d => O::DragDrop { source, over },
                    Some((s, _, _)) if over == Some(s) => O::Click(s),
                    Some(_) => O::Cancelled,
                    None => O::None,
                }
            }
            (K::Moved, _, _) => O::Hover(over),
            _ => O::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromeState {
    pub workspaces: Vec<ChromeWorkspace>,
    pub active_workspace: usize,
    pub pages: Vec<ChromePage>,
    pub active_page: usize,
    pub mode: ChromeModeBadge,
    pub cwd: String,
    pub hovered: Option<ChromeHitTarget>,
    pub rename: Option<ChromeRenameState>,
    pub drag: ChromeDragState,
    pub unicode: bool,
    pub hide_tab_bar_when_single_tab: bool,
    pub mouse_capture: bool,
    pub workspace_scroll: usize,
    pub page_scroll: usize,
}
impl Default for ChromeState {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            active_workspace: 0,
            pages: Vec::new(),
            active_page: 0,
            mode: ChromeModeBadge::default(),
            cwd: String::new(),
            hovered: None,
            rename: None,
            drag: ChromeDragState::default(),
            unicode: true,
            hide_tab_bar_when_single_tab: false,
            mouse_capture: true,
            workspace_scroll: 0,
            page_scroll: 0,
        }
    }
}
type RenameResult = (Option<ChromeRenameOutcome>, Option<ChromeEffect>);
type MouseResult = (ChromeMouseOutcome, Option<ChromeEffect>);
impl ChromeState {
    /// ALWAYS `1` or `2` (never expands to a 3rd row on rename error).
    pub fn desired_height(&self) -> u16 {
        let on2 =
            matches!(&self.rename, Some(r) if matches!(r.target, ChromeRenameTarget::Page(_)));
        1 + u16::from(!self.hide_tab_bar_when_single_tab || self.pages.len() > 1 || on2)
    }
    pub fn start_rename(&mut self, target: ChromeRenameTarget) -> bool {
        let name = match target {
            ChromeRenameTarget::Workspace(i) => self.workspaces.get(i).map(|w| w.label.clone()),
            ChromeRenameTarget::Page(i) => self.pages.get(i).map(|p| p.label.clone()),
        };
        let Some(init) = name else { return false };
        self.rename = Some(ChromeRenameState::new(target, init));
        true
    }
    pub fn handle_rename_key_effect(&mut self, key: KeyEvent) -> RenameResult {
        use {ChromeRenameOutcome as R, ChromeRenameTarget as RT};
        let Some(ren) = self.rename.as_mut() else {
            return (None, None);
        };
        let target = ren.target;
        let (k, mut sibs): (usize, Vec<&str>) = match target {
            RT::Workspace(k) => (
                k,
                self.workspaces.iter().map(|w| w.label.as_str()).collect(),
            ),
            RT::Page(k) => (k, self.pages.iter().map(|p| p.label.as_str()).collect()),
        };
        if k < sibs.len() {
            sibs.remove(k);
        }
        let out = ren.handle_key(key, &sibs);
        let eff = match &out {
            R::Committed(l) => Some(ChromeEffect::CommitRename {
                target,
                label: l.clone(),
            }),
            _ => None,
        };
        if !matches!(out, R::Editing | R::ValidationError(_)) {
            self.rename = None;
        }
        (Some(out), eff)
    }
    pub fn handle_rename_key(&mut self, key: KeyEvent) -> Option<ChromeRenameOutcome> {
        use ChromeRenameTarget as RT;
        let (out, eff) = self.handle_rename_key_effect(key);
        if let Some(ChromeEffect::CommitRename { target, label }) = eff {
            let slot = match target {
                RT::Workspace(i) => self.workspaces.get_mut(i).map(|w| &mut w.label),
                RT::Page(i) => self.pages.get_mut(i).map(|p| &mut p.label),
            };
            if let Some(dst) = slot {
                *dst = label;
            }
        }
        out
    }
    pub fn handle_mouse_effect(&mut self, ev: MouseEvent, hits: &ChromeHitMap) -> MouseResult {
        if !self.mouse_capture {
            return (ChromeMouseOutcome::None, None);
        }
        use {ChromeEffect as E, ChromeHitTarget as T, ChromeMouseOutcome as O};
        let out = self.drag.on_mouse_event(ev, hits);
        let eff = match out {
            O::Hover(t) => {
                self.hovered = t;
                None
            }
            O::Click(T::Scroll { row, delta }) => {
                let (v, n) = match row {
                    0 => (&mut self.workspace_scroll, self.workspaces.len()),
                    _ => (&mut self.page_scroll, self.pages.len()),
                };
                let max = n.saturating_sub(1);
                *v = v.saturating_add_signed(delta.into()).min(max);
                None
            }
            O::Click(t) => Some(match t {
                T::WorkspaceTab(i) => E::SelectWorkspace(i),
                T::CloseWorkspace(i) => E::CloseWorkspace(i),
                T::AddWorkspace => E::AddWorkspace,
                T::PageTab(i) => E::SelectPage(i),
                T::ClosePage(i) => E::ClosePage(i),
                T::AddPage => E::AddPage,
                T::ModeChip => E::CycleMode,
                T::ToggleRail => E::ToggleRail,
                T::OpenNavigator => E::OpenNavigator,
                T::Scroll { .. } => unreachable!(),
            }),
            O::DragDrop { source, over } => match (source, over) {
                (T::WorkspaceTab(f), Some(T::WorkspaceTab(t))) if f != t => {
                    Some(E::ReorderWorkspace { from: f, to: t })
                }
                (T::PageTab(f), Some(T::PageTab(t))) if f != t => {
                    Some(E::ReorderPage { from: f, to: t })
                }
                _ => None,
            },
            _ => None,
        };
        (out, eff)
    }
}
pub struct ChromeBar<'a>(&'a ChromeState, &'a TuiTheme);
impl<'a> ChromeBar<'a> {
    pub const fn new(state: &'a ChromeState, theme: &'a TuiTheme) -> Self {
        Self(state, theme)
    }
}
impl StatefulWidget for ChromeBar<'_> {
    type State = ChromeHitMap;
    fn render(self, area: Rect, buf: &mut Buffer, hits: &mut Self::State) {
        render_chrome(self.0, self.1, area, buf, hits);
    }
}
pub fn max_tab_scroll(widths: &[usize], budget: usize) -> usize {
    let (mut used, mut start) = (0, widths.len());
    for (i, &w) in widths.iter().enumerate().rev() {
        let step = w + usize::from(start != widths.len());
        if used + step > budget {
            break;
        }
        (used, start) = (used + step, i);
    }
    start.min(widths.len().saturating_sub(1))
}
pub fn centered_tab_scroll(widths: &[usize], active: usize, budget: usize) -> usize {
    if widths.is_empty() || budget == 0 {
        return 0;
    }
    let (act, mut best, mut best_d) = (active.min(widths.len() - 1), 0, usize::MAX);
    for start in 0..=max_tab_scroll(widths, budget).min(act) {
        let x: usize = widths[start..act].iter().map(|w| w + 1).sum();
        let w = widths[act];
        let d = (x + w / 2).abs_diff(budget / 2);
        if (x + w <= budget || start == act) && d < best_d {
            (best, best_d) = (start, d);
        }
    }
    best
}
pub fn truncate_end_width(text: &str, max_w: usize, unicode: bool) -> String {
    truncate_end(text, max_w).replace('…', [".", "…"][usize::from(unicode)])
}
pub fn truncate_start_width(text: &str, max_w: usize, unicode: bool) -> String {
    visible_path(text, max_w).replace('…', [".", "…"][usize::from(unicode)])
}
type Hit = ChromeHitTarget;
type Badge = (String, Style);
type Ren = Option<(String, usize)>;
type Pill = (Style, &'static str, Style, String, Vec<Badge>, bool, Ren);
fn ssh_badge(ws: &ChromeWorkspace, u: bool, w: bool, base: Style, t: &TuiTheme) -> Option<Badge> {
    use {BadgeKind as B, ConnectionPhase as P};
    let s = truncate_end_width(ws.ssh_host.as_deref()?, 12, u);
    let (ok, sb) = (base.patch(t.ok_style()), t.badge_style(B::Ssh));
    let cn = ["~ conn", "◐ conn"][usize::from(u)];
    let (tag, kind) = match ws.connection_phase {
        Some(P::Connected) => return (!s.is_empty()).then(|| (format!("· {s}"), ok)),
        None => return (!s.is_empty()).then(|| (format!("· {s}"), sb)),
        Some(P::Connecting | P::Handshaking) => return Some((cn.into(), sb)),
        Some(P::HostKeyPrompt) => ("! auth", B::Warn),
        Some(P::Reconnecting { .. }) => (["~ reconn", "◐ reconn"][usize::from(u)], B::Warn),
        Some(P::Failed | P::Disconnected) => ("! err", B::Error),
    };
    let mut lbl = tag.to_owned();
    if w && !s.is_empty() {
        lbl = format!("{s} {tag}");
    }
    Some((lbl, t.badge_style(kind)))
}
fn ren_for(s: &ChromeState, tgt: ChromeRenameTarget, lim: usize) -> Ren {
    let rn = s.rename.as_ref().filter(|r| r.target == tgt)?;
    let cw = rn.buffer[..rn.cursor_byte].width();
    if cw < lim || rn.buffer.width() <= lim {
        return Some((truncate_end_width(&rn.buffer, lim, s.unicode), cw));
    }
    let b = truncate_start_width(&rn.buffer[..rn.cursor_byte], lim, s.unicode);
    let w = b.width();
    Some((b, w))
}
fn pill_base(s: &ChromeState, t: &TuiTheme, tgt: Hit, act: bool, rail: bool) -> Style {
    let hov = s.hovered == Some(tgt);
    let mut st = t.tab_style(act, hov);
    if rail && !act && !hov && t.depth() != ColorDepth::Mono {
        st = st.bg(t.resolve_color(t.tokens().bg_rail));
    }
    if s.drag.dragging && s.drag.press.is_some_and(|p| p.0 == tgt) {
        st = st.add_modifier(Modifier::ITALIC | Modifier::UNDERLINED);
    }
    st
}
struct Ctx<'a>(
    &'a ChromeState,
    &'a TuiTheme,
    &'a mut Buffer,
    &'a mut ChromeHitMap,
);
impl Ctx<'_> {
    fn put(&mut self, x: &mut u16, y: u16, r: u16, txt: &str, st: Style) -> u16 {
        let (sx, rem) = (*x, usize::from(r.saturating_sub(*x)));
        if rem > 0 {
            *x = self.2.set_stringn(*x, y, txt, rem, st).0.min(r);
        }
        sx
    }
    fn rchip(&mut self, y: u16, min: u16, r: &mut u16, txt: &str, st: Style, hit: Option<Hit>) {
        let w = txt.width() as u16;
        if r.saturating_sub(min) < w {
            return;
        }
        let mut x = *r - w;
        self.put(&mut x, y, *r, txt, st);
        if let Some(tgt) = hit.filter(|_| self.0.mouse_capture) {
            self.3.push(tgt, *r - w, y, x - (*r - w));
        }
        *r = r.saturating_sub(w + 1);
    }
    fn cap(&mut self, row: u8, y: u16, mut x: u16, lim: u16, txt: &str, delta: i8) {
        let mc = self.0.mouse_capture;
        let (s, st) = if mc {
            (txt, self.1.badge_style(BadgeKind::Action))
        } else {
            ([".", "…"][usize::from(self.0.unicode)], self.1.dim_style())
        };
        let sx = self.put(&mut x, y, lim, s, st);
        if mc {
            self.3.push(Hit::Scroll { row, delta }, sx, y, x - sx);
        }
    }
    fn draw_row(&mut self, row: u8, y: u16, l: u16, mut r: u16, pills: &[Pill], add: &str) -> u16 {
        use {BadgeKind as B, ChromeRenameTarget as RT};
        let (s, t) = (self.0, self.1);
        let (mc, uni) = (s.mouse_capture, s.unicode);
        let (act, scr, add_t) = match row {
            0 => (s.active_workspace, s.workspace_scroll, Hit::AddWorkspace),
            _ => (s.active_page, s.page_scroll, Hit::AddPage),
        };
        if let Some(rn) = &s.rename
            && matches!((row, rn.target), (0, RT::Workspace(_)) | (1, RT::Page(_)))
            && let Some(err) = &rn.error
        {
            let lim = usize::from(r.saturating_sub(l) / 2).max(10);
            let msg = format!(" ! {} ", truncate_end_width(err, lim, uni));
            self.rchip(y, l + 6, &mut r, &msg, t.badge_style(B::Error), None);
        }
        let add_w = u16::from(mc) * add.width() as u16;
        let sr = r.saturating_sub(add_w + u16::from(add_w > 0));
        let pw = |p: &Pill| {
            let lw = p.6.as_ref().map_or_else(|| p.3.width(), |x| x.0.width());
            let bw: usize = p.4.iter().map(|b| 1 + b.0.width()).sum();
            3 + p.1.width() + lw + bw + usize::from(p.5 && mc) * 2
        };
        let ws: Vec<usize> = pills.iter().map(pw).collect();
        let tot = ws.iter().sum::<usize>() + ws.len().saturating_sub(1);
        let ov = tot > usize::from(sr.saturating_sub(l)) && pills.len() > 1;
        let pad = u16::from(ov) * (2 + u16::from(mc));
        let in_l = l.saturating_add(pad).min(sr);
        let in_r = sr.saturating_sub(pad).max(in_l);
        let bud = usize::from(in_r - in_l);
        let start = match (ov, scr) {
            (false, _) => 0,
            (true, 0) => centered_tab_scroll(&ws, act, bud),
            (true, k) => k.min(max_tab_scroll(&ws, bud)),
        };
        if ov && start > 0 {
            self.cap(row, y, l, in_l, " < ", -1);
        }
        let (gx, mut x, mut act_x, mut end_i) = (["x", "×"][usize::from(uni)], in_l, l, start);
        for (i, p) in pills.iter().enumerate().skip(start) {
            if in_r.saturating_sub(x) < 4 {
                break;
            }
            let (tab, cl) = match row {
                0 => (Hit::WorkspaceTab(i), Hit::CloseWorkspace(i)),
                _ => (Hit::PageTab(i), Hit::ClosePage(i)),
            };
            act_x = if i == act { x } else { act_x };
            let sx = x;
            self.put(&mut x, y, in_r, &format!(" {} ", p.1), p.2);
            if let Some((ref sh, off)) = p.6 {
                let tx = self.put(&mut x, y, in_r, sh, t.rename_input_style());
                self.3.rename_cursor_pos = Some((tx.saturating_add(off as u16).min(in_r - 1), y));
            } else {
                self.put(&mut x, y, in_r, &p.3, p.0);
            }
            for (bt, bs) in &p.4 {
                self.put(&mut x, y, in_r, " ", p.0);
                self.put(&mut x, y, in_r, bt, *bs);
            }
            let mut cx = None;
            if p.5 && mc && in_r.saturating_sub(x) >= 2 {
                self.put(&mut x, y, in_r, " ", p.0);
                let mut cs = p.0.fg(t.resolve_color(t.tokens().text_muted));
                if s.hovered == Some(cl) {
                    cs = t.badge_style(B::Error);
                }
                cx = Some(self.put(&mut x, y, in_r, gx, cs));
            }
            self.put(&mut x, y, in_r, " ", p.0);
            if mc {
                self.3.push(tab, sx, y, x - sx);
                if let Some(c) = cx {
                    self.3.push(cl, c, y, 1);
                }
            }
            (x, end_i) = (x + 1, i + 1);
        }
        if ov && end_i < pills.len() {
            self.cap(row, y, in_r, sr, " > ", 1);
        }
        let mut ax = if ov { sr + 1 } else { x }.min(r.saturating_sub(add_w));
        if mc && add_w > 0 && ax + add_w <= r {
            let mut st = t.badge_style(B::Action);
            if s.hovered == Some(add_t) {
                st = t.hover_style().add_modifier(Modifier::BOLD);
            }
            let sx = self.put(&mut ax, y, r, add, st);
            self.3.push(add_t, sx, y, ax - sx);
        }
        act_x
    }
}

pub fn render_chrome(s: &ChromeState, t: &TuiTheme, a: Rect, b: &mut Buffer, h: &mut ChromeHitMap) {
    use {BadgeKind as B, ChromeRenameTarget as RT};
    h.clear();
    let a = a.intersection(*b.area());
    if a.width == 0 || a.height == 0 {
        return;
    }
    let (r, wide, uni) = (a.x + a.width, a.width >= 100, s.unicode);
    let dot = ["*", "●"][usize::from(uni)];
    let bs = |k| t.badge_style(k);
    let tr = |x: &str, n| truncate_end_width(x, n, uni);
    for c in a.x..r {
        b[(c, a.y)].set_symbol(" ").set_style(t.rail_style());
    }
    let mut pills1 = Vec::with_capacity(s.workspaces.len());
    for (i, ws) in s.workspaces.iter().enumerate() {
        let base = pill_base(s, t, Hit::WorkspaceTab(i), i == s.active_workspace, true);
        let mut bd: Vec<Badge> = ssh_badge(ws, uni, wide, base, t).into_iter().collect();
        if let Some(e) = &ws.env_tag {
            bd.push((format!(" {} ", tr(e, 10)), bs(B::Env)));
        }
        if ws.attention_count > 0 {
            bd.push((format!("!{}", ws.attention_count), bs(B::Attention)));
        }
        let ic = base.fg(t.accent_color(ws.accent_index));
        let ren = ren_for(s, RT::Workspace(i), 22);
        pills1.push((base, dot, ic, tr(&ws.label, 22), bd, ws.closable, ren));
    }
    let mut ctx = Ctx(s, t, b, h);
    let add1 = if a.width >= 20 { " [+] " } else { "[+]" };
    let ws_x = ctx.draw_row(0, a.y, a.x.saturating_add(1).min(r), r, &pills1, add1);
    if a.height < 2 || s.desired_height() < 2 {
        return;
    }
    let (y2, mut tr2) = (a.y + 1, r);
    for c in a.x..r {
        ctx.2[(c, y2)].set_symbol(" ").set_style(t.l2_style());
    }
    let mut mst = bs(B::Mode);
    if s.hovered == Some(Hit::ModeChip) {
        mst = mst.add_modifier(Modifier::UNDERLINED);
    }
    let ml = format!(" {} ", s.mode.label());
    ctx.rchip(y2, a.x, &mut tr2, &ml, mst, Some(Hit::ModeChip));
    let r2e = matches!(&s.rename, Some(x) if matches!(x.target, RT::Page(_)) && x.error.is_some());
    let cap = usize::from(tr2.saturating_sub(a.x + 24));
    let lim = usize::from(a.width / 3).clamp(10, 32).min(cap);
    if !r2e && !s.cwd.is_empty() && a.width >= 60 && lim >= 8 {
        let txt = format!(" {} ", truncate_start_width(&s.cwd, lim, uni));
        ctx.rchip(y2, a.x, &mut tr2, &txt, bs(B::Cwd), None);
    }
    let mut sl = ws_x.min(a.x + a.width / 3).min(tr2.saturating_sub(2));
    let cn = ["\\ ", "└ "][usize::from(uni)];
    ctx.put(&mut sl, y2, tr2, cn, t.connector_style());
    let (br_g, dg) = [("br:", "*"), ("⎇ ", "•")][usize::from(uni)];
    let mut pills2 = Vec::with_capacity(s.pages.len());
    for (i, p) in s.pages.iter().enumerate() {
        let base = pill_base(s, t, Hit::PageTab(i), i == s.active_page, false);
        let (ag, ug) = match p.status {
            StatusTone::Running | StatusTone::Reconnecting => ("~", "◐"),
            StatusTone::WaitingApproval => ("!", "◆"),
            StatusTone::Warn => ("!", "●"),
            StatusTone::Error => ("x", "×"),
            StatusTone::Disconnected => ("x", "○"),
            _ => ("*", "●"),
        };
        let mut bd = Vec::new();
        if let Some(br) = &p.branch {
            let txt = format!("{br_g}{}{}", tr(br, 16), if p.dirty { dg } else { "" });
            bd.push((txt, bs(if p.dirty { B::BranchDirty } else { B::Branch })));
        }
        if p.attention_count > 0 {
            bd.push((format!("!{}", p.attention_count), bs(B::Attention)));
        }
        let lbl = [p.label.as_str(), p.kind.label()][usize::from(p.label.is_empty())];
        let d = [ag, ug][usize::from(uni)];
        let ic = base.patch(t.status_style(p.status));
        let ren = ren_for(s, RT::Page(i), 18);
        pills2.push((base, d, ic, tr(lbl, 18), bd, p.closable, ren));
    }
    ctx.draw_row(1, y2, sl, tr2, &pills2, "[+]");
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::ThemeMode;
    use ratatui::style::Color;
    fn draw(s: &ChromeState, t: &TuiTheme, w: u16) -> (Buffer, ChromeHitMap) {
        let mut b = Buffer::empty(Rect::new(0, 0, w, 4));
        let mut h = ChromeHitMap::default();
        ChromeBar::new(s, t).render(Rect::new(0, 0, w, s.desired_height()), &mut b, &mut h);
        (b, h)
    }
    fn row(b: &Buffer, y: u16) -> String {
        (0..b.area.width).map(|x| b[(x, y)].symbol()).collect()
    }
    #[test]
    fn chrome_v4_invariants() {
        use {ChromeEffect as E, ConnectionPhase as P, MouseEventKind as M};
        let mut w1 = ChromeWorkspace::local("ws-1", "zenpi", 0);
        (w1.env_tag, w1.attention_count, w1.closable) = (Some("DEV".into()), 2, false);
        let mut w2 = ChromeWorkspace::local("ws-2", "prod-node", 1);
        w2.ssh_host = Some("gpu-01".into());
        w2.connection_phase = Some(P::Connected);
        let p1 = ChromePage {
            id: "pg-1".into(),
            label: "Main".into(),
            kind: ChromePageKind::Main,
            branch: Some("feat/v4".into()),
            dirty: true,
            status: StatusTone::Running,
            attention_count: 0,
            closable: false,
        };
        let mut p2 = p1.clone();
        (p2.id, p2.label, p2.closable) = ("pg-2".into(), "Term".into(), true);
        let mut s = ChromeState::default();
        (s.workspaces, s.pages, s.cwd) = (vec![w1, w2], vec![p1, p2], "/Users/dev/zenpi".into());
        let lt = TuiTheme::new(ThemeMode::Light, ColorDepth::Ansi256);
        let (b2, h2) = draw(&s, &lt, 120);
        assert!(!matches!(b2[(0, 0)].bg, Color::Rgb(..)));
        let w0 = h2.find(Hit::WorkspaceTab(0)).unwrap();
        let w1 = h2.find(Hit::WorkspaceTab(1)).unwrap();
        let l = MouseButton::Left;
        let mv = |s: &mut ChromeState, kind, column, row| {
            let ev = MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };
            s.handle_mouse_effect(ev, &h2).1
        };
        mv(&mut s, M::Down(l), w1.col, w1.row);
        mv(&mut s, M::Drag(l), w1.col + 1, w1.row);
        let c1 = mv(&mut s, M::Up(l), w1.col + 1, w1.row);
        assert!(!s.drag.is_dragging() && c1 == Some(E::SelectWorkspace(1)));
        let dx = CHROME_DRAG_THRESHOLD_COLS;
        mv(&mut s, M::Down(l), w0.col, w0.row);
        mv(&mut s, M::Drag(l), w0.col + dx, w0.row);
        assert!(s.drag.is_dragging());
        let d1 = mv(&mut s, M::Up(l), w1.col, w1.row);
        assert_eq!(d1, Some(E::ReorderWorkspace { from: 0, to: 1 }));
        let t = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(s.start_rename(ChromeRenameTarget::Workspace(0)));
        s.rename.as_mut().unwrap().buffer = "PROD-NODE".into();
        let (out, eff) = s.handle_rename_key_effect(enter);
        assert!(matches!(out, Some(ChromeRenameOutcome::ValidationError(_))) && eff.is_none());
        let (buf, hits) = draw(&s, &t, 120);
        assert!(s.desired_height() == 2 && hits.rename_cursor_pos.is_some());
        assert!(row(&buf, 0).contains("Duplicate name") && row(&buf, 2).trim().is_empty());
        s.rename.as_mut().unwrap().buffer = "zenpi-v4".into();
        let e = s.handle_rename_key_effect(enter).1;
        assert!(matches!(e, Some(E::CommitRename { label, .. }) if label == "zenpi-v4"));
        assert_eq!(s.workspaces[0].label, "zenpi");
        s.pages.truncate(1);
        s.hide_tab_bar_when_single_tab = true;
        let b1 = draw(&s, &t, 120).0;
        assert!(s.desired_height() == 1 && row(&b1, 1).trim().is_empty());
        assert!(row(&b1, 0).contains("gpu-01") && !row(&b1, 0).to_lowercase().contains("online"));
        let mut chk = |ph, tag| {
            s.workspaces[1].connection_phase = Some(ph);
            assert!(row(&draw(&s, &t, 120).0, 0).contains(tag));
        };
        let rc = P::Reconnecting {
            attempt: 1,
            next_retry_ms: 500,
        };
        chk(P::HostKeyPrompt, "! auth");
        chk(rc, "◐ reconn");
        chk(P::Failed, "! err");
        let extra = (0..6).map(|i| ChromeWorkspace::local(format!("w{i}"), format!("p{i}"), i));
        s.workspaces.extend(extra);
        (s.active_workspace, s.mouse_capture) = (4, false);
        let (bo, ho) = draw(&s, &t, 56);
        let r = row(&bo, 0);
        assert!(!r.contains("[+]") && !r.contains(" < ") && !r.contains(" > "));
        assert!(ho.boxes().is_empty() && max_tab_scroll(&[12; 6], 38) == 3);
        assert!((2..=3).contains(&centered_tab_scroll(&[12; 6], 4, 38)));
        assert!(truncate_end_width("超长中文工作区", 7, true).width() <= 7);
    }
}
