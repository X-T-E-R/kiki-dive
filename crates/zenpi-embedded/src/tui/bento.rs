//! Dual BentoBox Ratatui renderer and interactive controller (`ZPT-007`).
//!
//! Renders Freeform split trees and 5 responsive Presets over [`crate::synergy::bento`],
//! delegating shared single-line borders + lone-pane borderless `Auto` to
//! [`crate::tui::cells`] and floating ephemeral overlays to [`crate::tui::overlay`].
//! Persisted preset bindings update only on explicit transitions (`sync_preset_bindings`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::StatefulWidget;

use crate::synergy::bento::{
    Axis, BentoError, BentoLayoutSpec, Breakpoint, DashboardLayoutSpec, Direction, Divider,
    FocusDirection, FreeformLayout, FreeformNode, GridOptions, LayoutModel, LayoutPreset,
    LivePaneFilter, NodeId, PageViewMode, PaneCapabilities, PaneId, PresetKind, PresetLayoutSpec,
    PresetMapping, Rect as BentoRect, TabId, Viewport, Visibility, optimize_grid_dims, snap,
    switch_preset_kind,
};
use crate::tui::cells::{
    PaneBorderItem, PaneBorderStyle, PaneBordersConfig, compose_border_lattice, pane_inner_rect,
    render_pane_borders,
};
use crate::tui::chrome::truncate_end_width;
use crate::tui::overlay::{OverlayKind, PopupSize, apply_backdrop_dim, resolve_popup_geometry};
use crate::tui::theme::{BadgeKind, StatusTone, TuiTheme};

pub const DRAG_THROTTLE_MS: u64 = 33;
pub const DIVIDER_DOUBLE_CLICK_MS: u64 = 350;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BentoSlotRecord {
    pub id: String,
    pub title: String,
    pub status: StatusTone,
    pub lines: Vec<String>,
}
impl BentoSlotRecord {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            status: StatusTone::Idle,
            lines: Vec::new(),
        }
    }
    pub fn with_status(mut self, s: StatusTone) -> Self {
        self.status = s;
        self
    }
    pub fn with_lines<I: IntoIterator<Item = S>, S: Into<String>>(mut self, ls: I) -> Self {
        self.lines = ls.into_iter().map(Into::into).collect();
        self
    }
}

pub fn preset_slot_names(kind: PresetKind) -> Vec<&'static str> {
    LayoutPreset::for_tab(kind).slot_names()
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DividerHit {
    pub node: NodeId,
    pub axis: Axis,
    pub gutter: Rect,
    pub logical_gutter: BentoRect,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DividerHitMap {
    pub dividers: Vec<DividerHit>,
    pub pane_rects: Vec<(String, Rect)>,
    pub overflow_chips: Vec<(String, Rect)>,
    pub ephemeral_rect: Option<(String, Rect)>,
    pub content_area: Rect,
    pub border_cell_count: usize,
}
pub type BentoHitMap = DividerHitMap;
impl DividerHitMap {
    pub const fn content_area(&self) -> Rect {
        self.content_area
    }
    pub fn hit_test_divider(&self, c: u16, r: u16) -> Option<DividerHit> {
        self.dividers
            .iter()
            .rev()
            .copied()
            .find(|h| has(h.gutter, c, r))
    }
    pub fn hit_test_pane(&self, c: u16, r: u16) -> Option<&str> {
        hit(&self.pane_rects, c, r)
    }
    pub fn hit_test_overflow(&self, c: u16, r: u16) -> Option<&str> {
        hit(&self.overflow_chips, c, r)
    }
}
fn hit(xs: &[(String, Rect)], c: u16, r: u16) -> Option<&str> {
    xs.iter()
        .rev()
        .find(|(_, b)| has(*b, c, r))
        .map(|x| x.0.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DividerDragState {
    pub node: NodeId,
    pub axis: Axis,
    pub topology_signature: u64,
    pub grab_offset: f32,
    pub current_ratio: f32,
    pub last_dispatch_ms: Option<u64>,
    pub pending_ratio: Option<f32>,
    pub snapped_line: Option<f32>,
    pub tooltip_anchor: (u16, u16),
}
#[derive(Clone, Debug, PartialEq)]
pub enum BentoMouseOutcome {
    None,
    HoverDivider(Option<NodeId>),
    FocusPane(String),
    FocusOverflow(String),
    DragStart(NodeId, Axis),
    DragUpdate(NodeId, f32, bool),
    DragEnd(NodeId, f32),
    DividerReset(NodeId, f32),
    Cancelled,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BentoKeyOutcome {
    Ignored,
    Focused(String),
    Resized,
    Magnified(bool),
    Balanced,
    Optimized(u8, u8),
    ModeSwitched(PageViewMode),
    EphemeralDismissed(String),
    DragCancelled,
}
#[derive(Clone, Debug)]
pub struct BentoController {
    mode: PageViewMode,
    pub freeform: FreeformLayout,
    pub preset: PresetLayoutSpec,
    pub dashboard: DashboardLayoutSpec,
    pub slots: BTreeMap<String, BentoSlotRecord>,
    ephemeral_only: Option<String>,
    pub last_mapping: PresetMapping,
    pub overflow_dock: Vec<String>,
    live_filter: LivePaneFilter,
    pub borders_config: PaneBordersConfig,
    focused_preset_pane: Option<PaneId>,
    pub gap: f32,
    pub unicode: bool,
    hovered_divider: Option<NodeId>,
    pub active_drag: Option<DividerDragState>,
    last_divider_click: Option<(NodeId, u64)>,
    clock_origin: Instant,
    last_hits: DividerHitMap,
    pub last_breakpoint: Breakpoint,
}
impl Default for BentoController {
    fn default() -> Self {
        Self::new(PageViewMode::Freeform, PresetKind::Project)
    }
}

impl BentoController {
    pub fn new(mode: PageViewMode, preset_kind: PresetKind) -> Self {
        let caps = PaneCapabilities {
            browser: true,
            terminal: true,
        };
        Self {
            mode,
            freeform: FreeformLayout::new(),
            preset: PresetLayoutSpec::new(preset_kind),
            dashboard: DashboardLayoutSpec::default(),
            slots: BTreeMap::new(),
            ephemeral_only: None,
            last_mapping: PresetMapping::default(),
            overflow_dock: Vec::new(),
            live_filter: LivePaneFilter::from_capabilities(caps),
            borders_config: PaneBordersConfig::Auto,
            focused_preset_pane: None,
            gap: 0.0,
            unicode: true,
            hovered_divider: None,
            active_drag: None,
            last_divider_click: None,
            clock_origin: Instant::now(),
            last_hits: DividerHitMap::default(),
            last_breakpoint: Breakpoint::Standard,
        }
    }
    pub fn to_spec(&self) -> Result<BentoLayoutSpec, BentoError> {
        let s = BentoLayoutSpec {
            schema_version: crate::synergy::bento::BENTO_SCHEMA_VERSION,
            mode: self.mode,
            preset: Some(self.preset.clone()),
            freeform: Some(self.freeform.to_spec()),
            dashboard: Some(self.dashboard.clone()),
        };
        s.validate()?;
        Ok(s)
    }

    pub const fn mode(&self) -> PageViewMode {
        self.mode
    }
    pub const fn preset_kind(&self) -> PresetKind {
        self.preset.kind
    }
    pub const fn last_hits(&self) -> &DividerHitMap {
        &self.last_hits
    }
    pub fn set_unicode(&mut self, u: bool) {
        self.unicode = u;
    }
    pub fn set_live_filter(&mut self, filter: Option<LivePaneFilter>) {
        let def = LivePaneFilter::from_capabilities(self.live_filter.capabilities);
        self.live_filter = filter.unwrap_or(def);
        if self.mode == PageViewMode::Preset {
            self.sync_preset_bindings();
        }
    }
    pub fn live_slot_ids(&self) -> Vec<String> {
        let (mut out, mut seen) = (Vec::with_capacity(self.slots.len()), BTreeSet::new());
        let (eph, mut all) = (self.ephemeral_only.as_deref(), self.freeform.slots());
        all.extend(self.slots.keys().cloned());
        for id in all {
            if eph != Some(id.as_str()) && self.slots.contains_key(&id) && seen.insert(id.clone()) {
                out.push(id);
            }
        }
        out
    }
    pub fn register_slot(&mut self, record: BentoSlotRecord) {
        self.slots.insert(record.id.clone(), record);
        if self.mode == PageViewMode::Preset {
            self.sync_preset_bindings();
        }
    }
    /// Synchronize persisted preset bindings. Runs ONLY on explicit transitions — never in render.
    pub fn sync_preset_bindings(&mut self) -> PresetMapping {
        let (slots, kind) = (self.live_slot_ids(), self.preset.kind);
        let names = LayoutPreset::for_tab(kind).live_slot_names(&self.live_filter);
        let arg = self
            .live_filter
            .enabled_panes
            .is_some()
            .then_some(names.as_slice());
        let m = switch_preset_kind(&mut self.preset, kind, &slots, arg);
        (self.last_mapping, self.overflow_dock) = (m.clone(), m.overflow.clone());
        m
    }
    pub fn set_preset_kind(&mut self, kind: PresetKind) -> PresetMapping {
        (self.preset.kind, self.focused_preset_pane) = (kind, None);
        self.sync_preset_bindings()
    }
    pub fn switch_mode(&mut self, next: PageViewMode) -> PresetMapping {
        (self.active_drag, self.hovered_divider) = (None, None);
        if next == self.mode {
            return self.last_mapping.clone();
        }
        self.mode = next;
        match next {
            PageViewMode::Preset => self.sync_preset_bindings(),
            PageViewMode::Freeform => {
                let ids = self.live_slot_ids();
                if self.freeform.root().is_none() && !ids.is_empty() {
                    let c = ids.len().clamp(1, 5) as u8;
                    let r = ids.len().div_ceil(usize::from(c)) as u8;
                    let _ = self.freeform.tile_grid(&ids, r, c);
                }
                let bound = self.preset.slot_bindings.clone();
                PresetMapping {
                    bound,
                    ..Default::default()
                }
            }
            PageViewMode::Dashboard => PresetMapping::default(),
        }
    }
    pub fn split_dir(&mut self, slot: &str, dir: Direction) -> Result<(), BentoError> {
        self.freeform.add_split(slot.to_owned(), None, dir)?;
        self.slots
            .entry(slot.to_owned())
            .or_insert_with(|| BentoSlotRecord::new(slot, slot));
        if self.mode == PageViewMode::Preset {
            self.sync_preset_bindings();
        }
        Ok(())
    }
    pub fn tile_grid(&mut self, r: u8, c: u8) -> Result<(), BentoError> {
        self.freeform.tile_grid(&self.live_slot_ids(), r, c)?;
        self.active_drag = None;
        Ok(())
    }
    pub fn set_ephemeral(&mut self, rec: BentoSlotRecord) -> Result<(), BentoError> {
        let id = rec.id.clone();
        self.freeform.set_ephemeral(id.clone())?;
        if !self.slots.contains_key(&id) {
            self.ephemeral_only = Some(id.clone());
        }
        self.slots.insert(id, rec);
        self.active_drag = None;
        Ok(())
    }
    pub fn clear_ephemeral(&mut self) -> Option<String> {
        let id = self.freeform.clear_ephemeral()?;
        if self.ephemeral_only.as_deref() == Some(id.as_str()) {
            self.slots.remove(&id);
            self.ephemeral_only = None;
        }
        Some(id)
    }

    pub fn resize_focused_divider(&mut self, dir: FocusDirection, step: f32) -> bool {
        if !step.is_finite() || step <= 0.0 {
            return false;
        }
        match self.mode {
            PageViewMode::Freeform => {
                let d = Direction::from_focus_direction(dir);
                self.freeform.resize_focused(d, step)
            }
            PageViewMode::Preset => {
                let a = self.last_hits.content_area;
                let (w, h) = if a.is_empty() {
                    (140, 40)
                } else {
                    (a.width, a.height)
                };
                let mut m = self.preset_model();
                if !m.adjust_focused_split(dir, w, h) {
                    return false;
                }
                self.preset.ratios = m.ratios.bounded();
                self.focused_preset_pane = m.focused_pane();
                true
            }
            PageViewMode::Dashboard => false,
        }
    }

    pub fn focus_direction(&mut self, dir: FocusDirection, area: Rect) -> Option<String> {
        match self.mode {
            PageViewMode::Freeform => {
                let ff = &mut self.freeform;
                if ff.magnified().is_some() {
                    return ff.focused().map(str::to_owned);
                }
                let d = Direction::from_focus_direction(dir);
                if let Some(n) = ff.focus_in_direction(d, to_br(area), self.gap) {
                    return Some(n);
                }
                let slots = ff.slots();
                let n = slots.len().max(1);
                let cur = ff
                    .focused()
                    .and_then(|c| slots.iter().position(|id| id == c));
                let idx = cur.map_or(0, |i| (i + if dir.is_forward() { 1 } else { n - 1 }) % n);
                let target = slots.get(idx)?.clone();
                let _ = ff.set_focus(&target);
                Some(target)
            }
            PageViewMode::Preset => {
                let mut m = self.preset_model();
                let next = m.focus_direction(dir, area.width, area.height)?;
                self.focused_preset_pane = Some(next);
                let b = self.last_mapping.bound.get(next.as_str()).cloned();
                Some(b.unwrap_or_else(|| next.as_str().into()))
            }
            PageViewMode::Dashboard => self.dashboard.selected_agent.clone(),
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent, area: Rect) -> BentoMouseOutcome {
        self.handle_mouse_at(ev, area, self.clock_origin.elapsed().as_millis() as u64)
    }

    /// `33 ms` throttled divider drag with `grab_offset`, `topology_signature` abort,
    /// final `MouseUp` flush, and `350 ms` double-click reset to `0.5`.
    pub fn handle_mouse_at(&mut self, ev: MouseEvent, area: Rect, now: u64) -> BentoMouseOutcome {
        use {BentoMouseOutcome as O, MouseButton as B, MouseEventKind as K};
        if area.width == 0 || area.height == 0 {
            return O::None;
        }
        let (c, r, alt) = (ev.column, ev.row, ev.modifiers.contains(KeyModifiers::ALT));
        let ax = |a: Axis| if a == Axis::Horizontal { c } else { r } as f32;
        match ev.kind {
            K::Down(B::Left) => {
                if let Some((id, er)) = &self.last_hits.ephemeral_rect
                    && has(*er, c, r)
                {
                    return O::FocusPane(id.clone());
                }
                if self.mode == PageViewMode::Freeform
                    && let Some(hit) = self.last_hits.hit_test_divider(c, r)
                {
                    if let Some((n, m)) = self.last_divider_click
                        && n == hit.node
                        && now.saturating_sub(m) <= DIVIDER_DOUBLE_CLICK_MS
                    {
                        (self.last_divider_click, self.active_drag) = (None, None);
                        let _ = self.freeform.set_ratio(hit.node, 0.5);
                        return O::DividerReset(hit.node, 0.5);
                    }
                    self.last_divider_click = Some((hit.node, now));
                    let ratio = split_ratio_of(self.freeform.root(), hit.node).unwrap_or(0.5);
                    let g = hit.logical_gutter;
                    let lp = if hit.axis == Axis::Horizontal {
                        g.x + g.w * 0.5
                    } else {
                        g.y + g.h * 0.5
                    };
                    self.active_drag = Some(DividerDragState {
                        node: hit.node,
                        axis: hit.axis,
                        topology_signature: self.freeform.topology_signature(),
                        grab_offset: lp - ax(hit.axis),
                        current_ratio: ratio,
                        last_dispatch_ms: None,
                        pending_ratio: None,
                        snapped_line: None,
                        tooltip_anchor: clamp_pt(c, r, area),
                    });
                    return O::DragStart(hit.node, hit.axis);
                }
                if let Some(chip) = self.last_hits.hit_test_overflow(c, r) {
                    return O::FocusOverflow(chip.to_owned());
                }
                let Some(id) = self.last_hits.hit_test_pane(c, r).map(str::to_owned) else {
                    return O::None;
                };
                match self.mode {
                    PageViewMode::Freeform => drop(self.freeform.focus(&id)),
                    PageViewMode::Preset => self.focused_preset_pane = self.preset_pane_for(&id),
                    PageViewMode::Dashboard => self.dashboard.selected_agent = Some(id.clone()),
                }
                O::FocusPane(id)
            }
            K::Drag(B::Left) => {
                let Some(mut d) = self.active_drag else {
                    return O::None;
                };
                let ff = &mut self.freeform;
                if ff.topology_signature() != d.topology_signature {
                    self.active_drag = None;
                    return O::Cancelled;
                }
                let (b, raw) = (to_br(area), ax(d.axis) + d.grab_offset);
                let pos = if alt {
                    raw
                } else {
                    snap(raw, &ff.snap_lines(d.node, b, self.gap), 1.5)
                };
                let snp = (!alt && (pos - raw).abs() > 1e-4).then_some(pos);
                let Some(rat) = ff.ratio_at(d.node, pos, b, self.gap, (8.0, 4.0)) else {
                    return O::None;
                };
                (d.snapped_line, d.tooltip_anchor) = (snp, clamp_pt(c, r, area));
                let wait = d
                    .last_dispatch_ms
                    .is_some_and(|p| now.saturating_sub(p) < DRAG_THROTTLE_MS);
                if wait {
                    d.pending_ratio = Some(rat);
                    self.active_drag = Some(d);
                    return O::None;
                }
                let _ = ff.set_ratio(d.node, rat);
                (d.current_ratio, d.last_dispatch_ms, d.pending_ratio) = (rat, Some(now), None);
                self.active_drag = Some(d);
                O::DragUpdate(d.node, rat, snp.is_some())
            }
            K::Up(B::Left) => {
                let Some(mut d) = self.active_drag.take() else {
                    return O::None;
                };
                if self.freeform.topology_signature() == d.topology_signature
                    && let Some(rat) = d.pending_ratio.take()
                {
                    let _ = self.freeform.set_ratio(d.node, rat);
                    d.current_ratio = rat;
                }
                O::DragEnd(d.node, d.current_ratio)
            }
            K::Moved => {
                if self.active_drag.take().is_some() {
                    return O::Cancelled;
                }
                let hit = self.last_hits.hit_test_divider(c, r).map(|h| h.node);
                let hov = (self.mode == PageViewMode::Freeform)
                    .then_some(hit)
                    .flatten();
                if hov != self.hovered_divider {
                    self.hovered_divider = hov;
                    return O::HoverDivider(hov);
                }
                O::None
            }
            _ => O::None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, area: Rect) -> BentoKeyOutcome {
        use {BentoKeyOutcome as O, FocusDirection as D, KeyCode as K};
        if key.code == K::Esc {
            return if self.active_drag.take().is_some() {
                O::DragCancelled
            } else {
                self.clear_ephemeral()
                    .map_or(O::Ignored, O::EphemeralDismissed)
            };
        }
        if !key.modifiers.contains(KeyModifiers::ALT) {
            return O::Ignored;
        }
        let dir = match key.code {
            K::Left | K::Char('h') => Some((D::Left, key.code == K::Left)),
            K::Right | K::Char('l') => Some((D::Right, key.code == K::Right)),
            K::Up | K::Char('k') => Some((D::Up, key.code == K::Up)),
            K::Down | K::Char('j') => Some((D::Down, key.code == K::Down)),
            _ => None,
        };
        if let Some((d, true)) = dir {
            return if self.resize_focused_divider(d, 0.05) {
                O::Resized
            } else {
                O::Ignored
            };
        }
        if let Some((d, false)) = dir {
            return self.focus_direction(d, area).map_or(O::Ignored, O::Focused);
        }
        match key.code {
            K::Char('z') => {
                let t = self.freeform.focused().map(str::to_owned);
                let res = t.and_then(|s| self.freeform.toggle_magnify(&s).ok());
                if res == Some(true) {
                    self.active_drag = None;
                }
                res.map_or(O::Ignored, O::Magnified)
            }
            K::Char('b') => self
                .freeform
                .balance(None)
                .map_or(O::Ignored, |()| O::Balanced),
            K::Char('g') => {
                let (ids, px) = (self.live_slot_ids(), (7.8f32, 16.0f32));
                let (w, h) = (
                    area.width.max(1) as f32 * px.0,
                    area.height.max(1) as f32 * px.1,
                );
                let p = optimize_grid_dims(ids.len().max(1), (w, h), px, GridOptions::default());
                let ok = !ids.is_empty() && self.freeform.tile_grid(&ids, p.rows, p.cols).is_ok();
                if ok {
                    O::Optimized(p.rows, p.cols)
                } else {
                    O::Ignored
                }
            }
            K::Char('m') => {
                let next = match self.mode {
                    PageViewMode::Freeform => PageViewMode::Preset,
                    PageViewMode::Preset => PageViewMode::Dashboard,
                    PageViewMode::Dashboard => PageViewMode::Freeform,
                };
                self.switch_mode(next);
                O::ModeSwitched(next)
            }
            _ => O::Ignored,
        }
    }

    fn preset_model(&self) -> LayoutModel {
        let caps = self.live_filter.capabilities;
        LayoutModel::from_preset_spec(&self.preset, caps, self.focused_preset_pane)
    }
    fn title_of<'a>(&'a self, id: &'a str) -> &'a str {
        self.slots.get(id).map_or(id, |s| s.title.as_str())
    }
    fn preset_pane_for(&self, target: &str) -> Option<PaneId> {
        let tab = TabId::from_preset_kind(self.preset.kind);
        let bound = &self.last_mapping.bound;
        LayoutPreset::for_tab(tab).panes.into_iter().find_map(|s| {
            let b = bound.get(s.id.as_str()).map(String::as_str);
            (s.id.as_str() == target || b == Some(target)).then_some(s.id)
        })
    }
}

pub struct BentoView<'a>(&'a TuiTheme);
impl<'a> BentoView<'a> {
    pub const fn new(theme: &'a TuiTheme) -> Self {
        Self(theme)
    }
}
impl StatefulWidget for BentoView<'_> {
    type State = BentoController;
    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        render_bento(state, self.0, area, buf);
    }
}
pub fn render_bento(ctrl: &mut BentoController, theme: &TuiTheme, area: Rect, buf: &mut Buffer) {
    let uni = ctrl.unicode;
    render_bento_with(ctrl, theme, area, buf, |rec, inner, th, foc, b| {
        let mut st = th.canvas_style();
        if !foc {
            st = st.fg(th.overlay1_color());
        }
        let w = usize::from(inner.width);
        for (i, line) in rec.lines.iter().take(usize::from(inner.height)).enumerate() {
            let s = truncate_end_width(line, w, uni);
            b.set_stringn(inner.x, inner.y + i as u16, s, w, st);
        }
    });
}
struct Canvas<'a> {
    th: &'a TuiTheme,
    buf: &'a mut Buffer,
    slot: &'a mut dyn FnMut(&BentoSlotRecord, Rect, &TuiTheme, bool, &mut Buffer),
}
impl Canvas<'_> {
    fn write(&mut self, x: u16, y: u16, right: u16, text: &str, st: Style) -> u16 {
        let rem = usize::from(right.saturating_sub(x));
        if rem == 0 {
            return x;
        }
        self.buf.set_stringn(x, y, text, rem, st).0.min(right)
    }
    fn fill(&mut self, area: Rect, st: Style) {
        let c = area.intersection(*self.buf.area());
        for y in c.y..c.bottom() {
            for x in c.x..c.right() {
                self.buf[(x, y)].set_symbol(" ").set_style(st);
            }
        }
    }
    fn tile(
        &mut self,
        c: &mut BentoController,
        ps: &[(String, Rect, bool, String)],
        b: Rect,
        g: bool,
    ) {
        let bs = pstyle(c.borders_config, g, c.unicode);
        let mk = |(_, r, f, t): &(String, Rect, bool, String)| PaneBorderItem {
            rect: *r,
            focused: *f,
            title: Some(t.clone()),
        };
        let items: Vec<_> = ps.iter().map(mk).collect();
        for (id, r, foc, _) in ps {
            let inner = pane_inner_rect(*r, b, &items, bs);
            if !inner.is_empty() {
                let fb = BentoSlotRecord::new(id, id);
                let rec = c.slots.get(id).unwrap_or(&fb);
                (self.slot)(rec, inner, self.th, *foc, self.buf);
            }
            c.last_hits.pane_rects.push((id.clone(), *r));
        }
        c.last_hits.border_cell_count = compose_border_lattice(b, &items, bs).len();
        render_pane_borders(b, &items, bs, self.th, self.buf);
    }
}

/// Render active BentoBox mode without ever mutating persisted layout specs.
pub fn render_bento_with<F: FnMut(&BentoSlotRecord, Rect, &TuiTheme, bool, &mut Buffer)>(
    ctrl: &mut BentoController,
    th: &TuiTheme,
    area: Rect,
    buf: &mut Buffer,
    mut slot_fn: F,
) {
    ctrl.last_hits = DividerHitMap::default();
    if area.width == 0 || area.height == 0 {
        ctrl.last_breakpoint = Breakpoint::Zero;
        return;
    }
    ctrl.last_breakpoint = Breakpoint::for_size(area.width, area.height);
    ctrl.last_hits.content_area = area;
    let mut cv = Canvas {
        th,
        buf,
        slot: &mut slot_fn,
    };
    cv.fill(area, th.canvas_style());
    match ctrl.mode {
        PageViewMode::Freeform => draw_freeform(ctrl, &mut cv, area),
        PageViewMode::Preset => draw_preset(ctrl, &mut cv, area),
        PageViewMode::Dashboard => {
            let hdr = format!("Dashboard (live slots: {})", ctrl.live_slot_ids().len());
            cv.write(area.x, area.y, area.right(), &hdr, th.canvas_style());
        }
    }
    if let Some(id) = ctrl.freeform.ephemeral().map(str::to_owned) {
        draw_ephemeral(ctrl, &mut cv, &id, area);
    }
    if ctrl.mode == PageViewMode::Freeform
        && let Some(drag) = ctrl.active_drag
    {
        draw_drag_overlays(ctrl.unicode, &mut cv, drag, area);
    }
}

fn draw_freeform(ctrl: &mut BentoController, cv: &mut Canvas<'_>, area: Rect) {
    let (b, eph) = (to_br(area), ctrl.freeform.ephemeral().map(str::to_owned));
    let foc = ctrl.freeform.focused().map(str::to_owned);
    let mag = ctrl.freeform.magnified().map(str::to_owned);
    let mut panes = Vec::new();
    for (id, lg) in ctrl.freeform.compute_rects(b, ctrl.gap) {
        let r = to_cr(lg, area);
        if eph.as_deref() == Some(id.as_str()) || r.width == 0 || r.height == 0 {
            continue;
        }
        let base = ctrl.title_of(&id);
        let t = if mag.as_deref() == Some(&id) {
            format!("{base} [ZOOM]")
        } else {
            base.into()
        };
        let is_f = foc.as_deref() == Some(id.as_str()) && eph.is_none();
        panes.push((id, r, is_f, t));
    }
    if panes.is_empty() {
        let txt = "No panes open";
        let x = area.x + area.width.saturating_sub(txt.len() as u16) / 2;
        cv.write(
            x,
            area.y + area.height / 2,
            area.right(),
            txt,
            cv.th.dim_style(),
        );
        return;
    }
    let gaps = ctrl.gap > 0.0;
    cv.tile(ctrl, &panes, area, gaps);
    for div in ctrl.freeform.dividers(b, ctrl.gap) {
        let g = div_rect(&div, area);
        ctrl.last_hits.dividers.push(DividerHit {
            node: div.node,
            axis: div.axis,
            gutter: g,
            logical_gutter: div.gutter,
        });
        let dg = ctrl.active_drag.is_some_and(|d| d.node == div.node);
        let act = dg || ctrl.hovered_divider == Some(div.node);
        if act || gaps {
            let fg = if act {
                cv.th.focus_accent_color()
            } else {
                cv.th.overlay0_color()
            };
            let mut st = Style::default().fg(fg);
            if act {
                st = st.add_modifier(Modifier::BOLD);
            }
            let gl = div_glyph(div.axis, dg, ctrl.unicode);
            for y in g.y..g.bottom() {
                for x in g.x..g.right() {
                    set_cell(cv.buf, x, y, gl, st);
                }
            }
        }
    }
}
fn preset_panes(c: &BentoController, a: Rect) -> (Breakpoint, Vec<(String, Rect, Visibility)>) {
    let vp = Viewport::new(a.width, a.height);
    let snap = c
        .preset_model()
        .compute_viewport_with_filter(vp, &c.live_filter);
    let mut ps = Vec::with_capacity(snap.panes.len());
    for p in snap.panes {
        let b = p.rect;
        let r = if p.visibility == Visibility::Visible && !b.is_empty() {
            Rect::new(a.x + b.x, a.y + b.y, b.width, b.height)
        } else {
            Rect::default()
        };
        ps.push((p.id.as_str().to_owned(), r, p.visibility));
    }
    (snap.breakpoint, ps)
}
fn draw_preset(ctrl: &mut BentoController, cv: &mut Canvas<'_>, area: Rect) {
    let map = ctrl.last_mapping.clone();
    let (mut bp, mut raw) = preset_panes(ctrl, area);
    let mut dock = map.overflow.clone();
    for (sn, bid) in &map.bound {
        if !raw.iter().any(|x| x.0 == *sn && x.2 == Visibility::Visible) && !dock.contains(bid) {
            dock.push(bid.clone());
        }
    }
    ctrl.overflow_dock = dock.clone();
    let show = !dock.is_empty() && area.height >= 2;
    let main = Rect::new(area.x, area.y, area.width, area.height - u16::from(show));
    if show {
        (bp, raw) = preset_panes(ctrl, main);
    }
    ctrl.last_breakpoint = bp;
    let (foc, eph) = (
        ctrl.focused_preset_pane.map(PaneId::as_str),
        ctrl.freeform.ephemeral().is_some(),
    );
    let mut panes = Vec::new();
    for (sn, r, v) in raw {
        if v == Visibility::Visible && !r.is_empty() {
            let id = map.bound.get(&sn).cloned().unwrap_or_else(|| sn.clone());
            panes.push((
                id.clone(),
                r,
                foc == Some(sn.as_str()) && !eph,
                ctrl.title_of(&id).to_owned(),
            ));
        }
    }
    cv.tile(ctrl, &panes, main, false);
    if !show {
        return;
    }
    let da = Rect::new(area.x, area.y + main.height, area.width, 1);
    cv.fill(da, cv.th.l2_style());
    let (y, r, uni) = (da.y, da.right(), ctrl.unicode);
    let hdr = format!(" Overflow ({}) ", dock.len());
    let mut x = cv
        .write(da.x, y, r, &hdr, cv.th.badge_style(BadgeKind::Mode))
        .saturating_add(1);
    let (dot, ch) = (if uni { "●" } else { "*" }, cv.th.chip_style());
    for id in &dock {
        let rem = usize::from(r.saturating_sub(x));
        if rem < 6 {
            break;
        }
        let lbl = truncate_end_width(ctrl.title_of(id), rem.saturating_sub(5).clamp(2, 16), uni);
        let nx = cv.write(x, y, r, &format!(" {dot} {lbl} "), ch);
        if nx > x {
            ctrl.last_hits
                .overflow_chips
                .push((id.clone(), Rect::new(x, y, nx - x, 1)));
        }
        x = nx.saturating_add(1);
    }
}
fn draw_ephemeral(ctrl: &mut BentoController, cv: &mut Canvas<'_>, id: &str, area: Rect) {
    apply_backdrop_dim(OverlayKind::BlockingModal, area, cv.buf);
    let p70 = Some(PopupSize::Percent(70));
    let Some(g) = resolve_popup_geometry(area, p70, p70) else {
        return;
    };
    cv.fill(g.outer, cv.th.elevated_style());
    let fb = BentoSlotRecord::new(id, id);
    let rec = ctrl.slots.get(id).unwrap_or(&fb);
    let item = PaneBorderItem {
        rect: g.outer,
        focused: true,
        title: Some(format!("{} [OVERLAY]", rec.title)),
    };
    render_pane_borders(
        g.outer,
        &[item],
        pstyle(PaneBordersConfig::Always, false, ctrl.unicode),
        cv.th,
        cv.buf,
    );
    if !g.inner.is_empty() {
        (cv.slot)(rec, g.inner, cv.th, true, cv.buf);
    }
    ctrl.last_hits.ephemeral_rect = Some((id.to_owned(), g.outer));
}
fn draw_drag_overlays(uni: bool, cv: &mut Canvas<'_>, d: DividerDragState, a: Rect) {
    if let Some(lp) = d.snapped_line {
        let st = Style::default()
            .fg(cv.th.focus_accent_color())
            .add_modifier(Modifier::DIM);
        if d.axis == Axis::Horizontal {
            let c = clamp_u16(lp, a.x, a.right() - 1);
            for y in a.y..a.bottom() {
                set_cell(cv.buf, c, y, if uni { "┊" } else { ":" }, st);
            }
        } else {
            let r = clamp_u16(lp, a.y, a.bottom() - 1);
            for x in a.x..a.right() {
                set_cell(cv.buf, x, r, if uni { "┈" } else { "." }, st);
            }
        }
    }
    let pct = (d.current_ratio * 100.0).round().clamp(0.0, 100.0) as u16;
    let txt = format!(" {pct}%{} ", d.snapped_line.map_or("", |_| " snap"));
    let (ax, ay) = d.tooltip_anchor;
    let x = ax
        .saturating_add(1)
        .min(a.right().saturating_sub(txt.len() as u16))
        .max(a.x);
    let st = cv.th.elevated_style().add_modifier(Modifier::BOLD);
    cv.write(x, ay.clamp(a.y, a.bottom() - 1), a.right(), &txt, st);
}

const fn pstyle(c: PaneBordersConfig, g: bool, u: bool) -> PaneBorderStyle {
    PaneBorderStyle {
        config: c,
        outer_borders: true,
        pane_gaps: g,
        unicode: u,
    }
}
fn div_glyph(a: Axis, dg: bool, uni: bool) -> &'static str {
    let s = if a == Axis::Horizontal {
        ["|", "│", "┃"]
    } else {
        ["-", "─", "━"]
    };
    s[if !uni {
        0
    } else if dg {
        2
    } else {
        1
    }]
}
fn set_cell(buf: &mut Buffer, x: u16, y: u16, sym: &str, st: Style) {
    if let Some(c) = buf.cell_mut((x, y)) {
        c.set_symbol(sym).set_style(st);
    }
}
fn clamp_u16(v: f32, lo: u16, hi: u16) -> u16 {
    v.round().clamp(f32::from(lo), f32::from(hi)) as u16
}
fn to_br(r: Rect) -> BentoRect {
    BentoRect::new(r.x as f32, r.y as f32, r.width as f32, r.height as f32)
}
fn to_cr(r: BentoRect, b: Rect) -> Rect {
    let (x0, y0) = (
        clamp_u16(r.x, b.x, b.right()),
        clamp_u16(r.y, b.y, b.bottom()),
    );
    let (x1, y1) = (
        clamp_u16(r.x + r.w, b.x, b.right()),
        clamp_u16(r.y + r.h, b.y, b.bottom()),
    );
    Rect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
}
fn div_rect(d: &Divider, b: Rect) -> Rect {
    let mut r = to_cr(d.gutter, b);
    if d.axis == Axis::Horizontal && r.width == 0 {
        r.x = clamp_u16(d.gutter.x, b.x, b.right().saturating_sub(1));
        r.width = 1.min(b.width);
    } else if d.axis == Axis::Vertical && r.height == 0 {
        r.y = clamp_u16(d.gutter.y, b.y, b.bottom().saturating_sub(1));
        r.height = 1.min(b.height);
    }
    r
}
const fn has(r: Rect, c: u16, y: u16) -> bool {
    c >= r.x && c < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)
}
fn clamp_pt(c: u16, r: u16, a: Rect) -> (u16, u16) {
    (
        c.clamp(a.x, a.right().saturating_sub(1)),
        r.clamp(a.y, a.bottom().saturating_sub(1)),
    )
}
fn split_ratio_of(root: Option<&FreeformNode>, target: NodeId) -> Option<f32> {
    match root? {
        FreeformNode::Split { id, ratio, .. } if *id == target => Some(*ratio),
        FreeformNode::Split { first, second, .. } => {
            split_ratio_of(Some(first), target).or_else(|| split_ratio_of(Some(second), target))
        }
        FreeformNode::Leaf { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    fn draw(c: &mut BentoController, t: &TuiTheme, w: u16, h: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
        render_bento(c, t, buf.area, &mut buf);
        buf
    }
    fn btxt(b: &Buffer) -> String {
        let w = usize::from(b.area.width.max(1));
        let row = |r: &[ratatui::buffer::Cell]| r.iter().map(|c| c.symbol()).collect::<String>();
        b.content()
            .chunks(w)
            .map(row)
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn seeded(n: usize) -> BentoController {
        let mut c = BentoController::new(PageViewMode::Freeform, PresetKind::Project);
        for i in 1..=n {
            let rec = BentoSlotRecord::new(format!("b{i}"), format!("P{i}"));
            c.register_slot(rec.with_lines([format!("l{i}")]));
        }
        c.split_dir("b1", Direction::Right).unwrap();
        for i in 2..=n {
            c.freeform.place(format!("b{i}")).unwrap();
        }
        c
    }
    #[test]
    fn lone_pane_borderless_and_multi_pane_shared_lattice() {
        let t = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut solo = BentoController::new(PageViewMode::Freeform, PresetKind::Project);
        solo.register_slot(BentoSlotRecord::new("chat", "Chat").with_lines(["edge"]));
        solo.split_dir("chat", Direction::Right).unwrap();
        let (area, mut seen) = (Rect::new(0, 0, 80, 20), Rect::default());
        let mut buf = Buffer::empty(area);
        render_bento_with(&mut solo, &t, area, &mut buf, |_, r, _, _, _| seen = r);
        assert_eq!((seen, solo.last_hits().border_cell_count), (area, 0));
        let mut quad = seeded(4);
        quad.tile_grid(2, 2).unwrap();
        let txt = btxt(&draw(&mut quad, &t, 80, 20));
        assert!(quad.last_hits().border_cell_count > 0 && !txt.contains("││") && txt.contains('┼'));
    }

    #[test]
    fn throttled_33ms_drag_flush_grab_offset_topology_abort_and_350ms_reset() {
        use {BentoMouseOutcome as O, MouseButton as B, MouseEventKind as K};
        let t = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let (a, mut c) = (Rect::new(0, 0, 120, 36), seeded(2));
        let _ = draw(&mut c, &t, 120, 36);
        let d = c.last_hits().dividers[0];
        let (r, n, alt) = (d.gutter.y + 4, KeyModifiers::NONE, KeyModifiers::ALT);
        let tap = |c: &mut BentoController, kind, column, modifiers, ms| {
            c.handle_mouse_at(
                MouseEvent {
                    kind,
                    column,
                    row: r,
                    modifiers,
                },
                a,
                ms,
            )
        };
        assert_eq!(
            tap(&mut c, K::Down(B::Left), d.gutter.x, n, 1000),
            O::DragStart(d.node, d.axis)
        );
        let O::DragUpdate(_, r1, _) = tap(&mut c, K::Drag(B::Left), 40, alt, 1005) else {
            panic!()
        };
        assert_eq!(tap(&mut c, K::Drag(B::Left), 84, alt, 1020), O::None);
        assert_eq!(split_ratio_of(c.freeform.root(), d.node).unwrap(), r1);
        let O::DragEnd(_, rf) = tap(&mut c, K::Up(B::Left), 84, alt, 1025) else {
            panic!()
        };
        assert!(rf > r1 + 0.1);
        let _ = draw(&mut c, &t, 120, 36);
        let x2 = c.last_hits().dividers[0].gutter.x;
        let _ = tap(&mut c, K::Down(B::Left), x2, n, 2000);
        let _ = tap(&mut c, K::Up(B::Left), x2, n, 2050);
        assert_eq!(
            tap(&mut c, K::Down(B::Left), x2, n, 2250),
            O::DividerReset(d.node, 0.5)
        );
        assert!((split_ratio_of(c.freeform.root(), d.node).unwrap() - 0.5).abs() < 1e-4);
        let _ = tap(&mut c, K::Down(B::Left), x2, n, 3000);
        c.split_dir("concurrent", Direction::Down).unwrap();
        assert_eq!(tap(&mut c, K::Drag(B::Left), x2 + 5, n, 3050), O::Cancelled);
    }

    #[test]
    fn render_never_mutates_spec_and_live_filter_plus_mode_switch_work() {
        let t = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut c = BentoController::new(PageViewMode::Preset, PresetKind::Goal);
        let caps = PaneCapabilities {
            browser: false,
            terminal: true,
        };
        c.set_live_filter(Some(LivePaneFilter::only(caps, [PaneId::GoalConversation])));
        c.register_slot(BentoSlotRecord::new("chat", "Chat").with_lines(["goal chat"]));
        let before = c.to_spec().unwrap();
        let buf = draw(&mut c, &t, 140, 40);
        assert_eq!(before, c.to_spec().unwrap());
        let h = c.last_hits();
        assert_eq!((h.pane_rects.len(), h.border_cell_count), (1, 0));
        assert!(btxt(&buf).contains("goal chat"));
        let mut ff = seeded(8);
        let saved = ff.freeform.to_spec();
        ff.switch_mode(PageViewMode::Preset);
        assert!(btxt(&draw(&mut ff, &t, 140, 40)).contains("Overflow ("));
        ff.switch_mode(PageViewMode::Dashboard);
        ff.switch_mode(PageViewMode::Freeform);
        assert_eq!(ff.freeform.to_spec(), saved);
        let ov = BentoSlotRecord::new("peek", "Peek").with_lines(["ov"]);
        ff.set_ephemeral(ov).unwrap();
        let eb = draw(&mut ff, &t, 120, 36);
        assert!(eb[(0, 0)].modifier.contains(Modifier::DIM) && btxt(&eb).contains("[OVERLAY]"));
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let out = ff.handle_key(esc, Rect::new(0, 0, 120, 36));
        assert_eq!(out, BentoKeyOutcome::EphemeralDismissed("peek".into()));
    }
}
