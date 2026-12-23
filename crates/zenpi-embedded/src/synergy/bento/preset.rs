//! Responsive 3-column preset layouts, live-capability filtering, and pure
//! zero-restart mode/preset transitions.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use super::freeform::{FreeformLayout, PLACE_MAX_COLUMNS};
use super::legacy::{LayoutError, PersistedTabLayout, validate_tab_state};
use super::spec::{
    BentoLayoutSpec, ColumnRatios, DashboardLayoutSpec, PresetLayoutSpec, RowWeights, preset_slots,
};
use super::{PageViewMode, PaneId, PresetKind, TabId};

pub const COMPACT_WIDTH: u16 = 80;
pub const STANDARD_WIDTH: u16 = 100;
pub const WIDE_WIDTH: u16 = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Breakpoint {
    Wide,
    Standard,
    Compact,
    Narrow,
    Zero,
}
impl Breakpoint {
    pub const fn for_size(w: u16, h: u16) -> Self {
        match (w, h) {
            (0, _) | (_, 0) => Self::Zero,
            (w, _) if w < COMPACT_WIDTH => Self::Narrow,
            (w, _) if w < STANDARD_WIDTH => Self::Compact,
            (w, _) if w < WIDE_WIDTH => Self::Standard,
            _ => Self::Wide,
        }
    }
    pub const fn for_width(width: u16) -> Self {
        Self::for_size(width, 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u16,
    pub height: u16,
}
impl Viewport {
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PaneRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}
impl PaneRect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.width)
    }
    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.height)
    }
    pub const fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub const fn intersects(self, o: Self) -> bool {
        let h = self.x < o.right() && o.x < self.right();
        let v = self.y < o.bottom() && o.y < self.bottom();
        !self.is_empty() && !o.is_empty() && h && v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinSize {
    pub width: u16,
    pub height: u16,
}
impl MinSize {
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}
impl FocusDirection {
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
    pub const fn is_forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSpec {
    pub id: PaneId,
    pub column: Column,
    pub row: u8,
    pub row_weight: u16,
    pub min_size: MinSize,
    pub optional: bool,
}
impl PaneSpec {
    pub const fn new(id: PaneId, col: Column, row: u8, rw: u16, min: MinSize, opt: bool) -> Self {
        Self {
            id,
            column: col,
            row,
            row_weight: if rw == 0 { 1 } else { rw },
            min_size: min,
            optional: opt,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutPreset {
    pub tab: TabId,
    pub ratios: ColumnRatios,
    pub panes: Vec<PaneSpec>,
}

type RowDef = (PaneId, Column, u8, u16, u16, u16, bool);

fn tab_defs(tab: TabId) -> &'static [RowDef] {
    use Column::{Center as C, Left as L, Right as R};
    use PaneId::*;
    match tab {
        TabId::Project => &[
            (ProjectConversation, L, 0, 55, 24, 4, false),
            (Resources, L, 1, 45, 22, 3, false),
            (Arch, L, 2, 40, 24, 4, false),
            (Gantt, C, 0, 100, 36, 6, false),
            (Execution, C, 1, 30, 36, 4, false),
            (Browser, R, 0, 55, 32, 6, true),
            (Terminal, R, 1, 45, 32, 6, true),
        ],
        TabId::Goal => &[
            (GoalConversation, L, 0, 50, 24, 4, false),
            (Resources, L, 1, 25, 22, 3, false),
            (ProjectConversation, L, 2, 25, 24, 4, false),
            (Arch, L, 3, 20, 24, 4, false),
            (Gantt, C, 0, 70, 36, 6, false),
            (Execution, C, 1, 30, 36, 4, false),
            (EventTimeline, C, 2, 30, 36, 4, false),
            (Browser, R, 0, 55, 32, 6, true),
            (Terminal, R, 1, 45, 32, 6, true),
        ],
        TabId::Learn => &[
            (LearnConversation, L, 0, 45, 26, 4, false),
            (LearnResources, L, 1, 35, 22, 3, false),
            (LearnQueue, L, 2, 20, 22, 3, false),
            (LearnMapping, C, 0, 65, 36, 6, false),
            (Evidence, C, 1, 35, 36, 4, false),
            (Browser, R, 0, 55, 32, 6, true),
            (Terminal, R, 1, 45, 32, 6, true),
        ],
        TabId::Review => &[
            (ReviewConversation, L, 0, 45, 26, 4, false),
            (Checks, L, 1, 35, 22, 3, false),
            (ApprovalQueue, L, 2, 20, 22, 3, false),
            (Diff, C, 0, 100, 44, 8, false),
            (Terminal, R, 0, 55, 32, 6, true),
            (Browser, R, 1, 45, 32, 6, true),
        ],
        TabId::Session => &[
            (SessionList, L, 0, 45, 24, 4, false),
            (SessionConversation, L, 1, 35, 26, 4, false),
            (ReplayControls, L, 2, 20, 24, 3, false),
            (EventTimeline, C, 0, 65, 36, 6, false),
            (Gantt, C, 1, 35, 36, 4, false),
            (Browser, R, 0, 55, 32, 6, true),
            (Terminal, R, 1, 45, 32, 6, true),
        ],
    }
}

impl LayoutPreset {
    pub fn for_tab(tab: TabId) -> Self {
        let mk =
            |&(id, c, r, w, mw, mh, opt)| PaneSpec::new(id, c, r, w, MinSize::new(mw, mh), opt);
        Self {
            tab,
            ratios: ColumnRatios::default(),
            panes: tab_defs(tab).iter().map(mk).collect(),
        }
    }
    pub fn project() -> Self {
        Self::for_tab(TabId::Project)
    }
    pub fn goal() -> Self {
        Self::for_tab(TabId::Goal)
    }
    pub fn learn() -> Self {
        Self::for_tab(TabId::Learn)
    }
    pub fn review() -> Self {
        Self::for_tab(TabId::Review)
    }
    pub fn session() -> Self {
        Self::for_tab(TabId::Session)
    }
    pub fn slot_names(&self) -> Vec<&'static str> {
        self.panes.iter().map(|s| s.id.as_str()).collect()
    }
    pub fn live_slot_names(&self, f: &LivePaneFilter) -> Vec<&'static str> {
        self.panes
            .iter()
            .filter(|s| f.is_live(**s))
            .map(|s| s.id.as_str())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCapabilities {
    pub browser: bool,
    pub terminal: bool,
}
impl PaneCapabilities {
    pub const fn supports_optional(self, pane: PaneId) -> bool {
        match pane {
            PaneId::Browser => self.browser,
            PaneId::Terminal => self.terminal,
            _ => true,
        }
    }
}

/// Separates v1 serialized preset slot IDs from panes with live runtime owners.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LivePaneFilter {
    pub capabilities: PaneCapabilities,
    pub enabled_panes: Option<BTreeSet<PaneId>>,
}
impl LivePaneFilter {
    pub const fn from_capabilities(capabilities: PaneCapabilities) -> Self {
        Self {
            capabilities,
            enabled_panes: None,
        }
    }
    pub fn only(caps: PaneCapabilities, panes: impl IntoIterator<Item = PaneId>) -> Self {
        Self {
            capabilities: caps,
            enabled_panes: Some(panes.into_iter().collect()),
        }
    }
    pub fn is_live(&self, s: PaneSpec) -> bool {
        let cap_ok = !s.optional || self.capabilities.supports_optional(s.id);
        cap_ok
            && self
                .enabled_panes
                .as_ref()
                .is_none_or(|set| set.contains(&s.id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutModel {
    pub tab: TabId,
    pub ratios: ColumnRatios,
    #[serde(default)]
    pub row_weights: BTreeMap<PaneId, u16>,
    pub collapsed: BTreeSet<PaneId>,
    pub focused: Option<PaneId>,
    pub capabilities: PaneCapabilities,
}

impl LayoutModel {
    pub fn new(tab: TabId) -> Self {
        Self {
            tab,
            ratios: ColumnRatios::default(),
            row_weights: BTreeMap::new(),
            collapsed: BTreeSet::new(),
            focused: None,
            capabilities: PaneCapabilities::default(),
        }
    }
    pub fn preset(&self) -> LayoutPreset {
        LayoutPreset::for_tab(self.tab)
    }

    pub fn from_preset_spec(p: &PresetLayoutSpec, c: PaneCapabilities, f: Option<PaneId>) -> Self {
        let panes = LayoutPreset::for_tab(p.kind).panes;
        let valid: BTreeSet<_> = panes.into_iter().map(|s| s.id).collect();
        let mut m = Self::new(p.kind).with_capabilities(c);
        m.ratios = p.ratios;
        let rows = [
            (PaneId::Gantt, p.row_weights.gantt),
            (PaneId::Execution, p.row_weights.execution),
        ];
        for (id, w) in rows {
            if valid.contains(&id) {
                m.row_weights.insert(id, w.clamp(1, 1000));
            }
        }
        let ok = |n: &String| PaneId::from_slot_name(n).filter(|id| valid.contains(id));
        m.collapsed = p.collapsed.iter().filter_map(ok).collect();
        m.focused = f.filter(|id| valid.contains(id));
        m
    }

    pub fn to_bento_spec(&self) -> BentoLayoutSpec {
        let mut spec = BentoLayoutSpec::preset_default(self.tab);
        let p = spec.preset.as_mut().expect("preset");
        p.ratios = self.ratios.bounded();
        p.row_weights = RowWeights {
            gantt: self.row_weights.get(&PaneId::Gantt).copied().unwrap_or(70),
            execution: self
                .row_weights
                .get(&PaneId::Execution)
                .copied()
                .unwrap_or(30),
        };
        p.collapsed = self
            .collapsed
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        normalize_collapsed_slots(self.tab, &mut p.collapsed);
        spec
    }

    pub fn from_bento_spec(spec: &BentoLayoutSpec) -> Result<Self, LayoutError> {
        spec.validate()
            .map_err(|e| LayoutError::Json(e.to_string()))?;
        let preset = spec
            .preset
            .as_ref()
            .ok_or_else(|| LayoutError::Json("missing `preset` section".into()))?;
        let model = Self::from_preset_spec(preset, PaneCapabilities::default(), None);
        validate_tab_state(preset.kind, &PersistedTabLayout::from_model(&model))?;
        Ok(model)
    }

    pub fn with_capabilities(mut self, caps: PaneCapabilities) -> Self {
        self.capabilities = caps;
        self
    }
    pub fn set_capabilities(&mut self, caps: PaneCapabilities) {
        self.capabilities = caps;
    }
    pub fn set_ratios(&mut self, ratios: ColumnRatios) {
        self.ratios = ratios;
    }
    pub fn set_focused(&mut self, pane: Option<PaneId>) {
        self.focused = pane;
    }
    pub const fn focused_pane(&self) -> Option<PaneId> {
        self.focused
    }
    pub fn reset(&mut self) {
        self.reset_layout();
    }
    pub fn reset_layout(&mut self) {
        (self.ratios, self.focused) = (ColumnRatios::default(), None);
        self.row_weights.clear();
        self.collapsed.clear();
    }
    pub fn set_collapsed(&mut self, pane: PaneId, collapsed: bool) {
        if collapsed {
            self.collapsed.insert(pane);
        } else {
            self.collapsed.remove(&pane);
        }
    }
    pub fn toggle_collapsed(&mut self, pane: PaneId) -> bool {
        if self.collapsed.insert(pane) {
            true
        } else {
            self.collapsed.remove(&pane);
            false
        }
    }
    pub fn focus_next(&mut self, w: u16, h: u16) -> Option<PaneId> {
        self.focus_cycle(w, h, true)
    }
    pub fn focus_previous(&mut self, w: u16, h: u16) -> Option<PaneId> {
        self.focus_cycle(w, h, false)
    }
    pub fn compute(&self, w: u16, h: u16) -> LayoutSnapshot {
        self.compute_viewport(Viewport::new(w, h))
    }
    pub fn compute_viewport(&self, vp: Viewport) -> LayoutSnapshot {
        self.compute_viewport_with_filter(vp, &LivePaneFilter::from_capabilities(self.capabilities))
    }
    pub fn focusable_panes(&self, w: u16, h: u16) -> Vec<PaneId> {
        let f = LivePaneFilter::from_capabilities(self.capabilities);
        self.focusable_panes_with_filter(w, h, &f)
    }
    pub fn focusable_panes_with_filter(&self, w: u16, h: u16, f: &LivePaneFilter) -> Vec<PaneId> {
        let snap = self.compute_viewport_with_filter(Viewport::new(w, h), f);
        let narrow = snap.breakpoint == Breakpoint::Narrow;
        let mut out = Vec::new();
        for s in self.preset().panes {
            let shown = narrow
                || snap
                    .pane(s.id)
                    .is_some_and(|p| p.visibility == Visibility::Visible && !p.rect.is_empty());
            if f.is_live(s) && !self.collapsed.contains(&s.id) && shown {
                out.push(s.id);
            }
        }
        out
    }

    pub fn focus_direction(&mut self, dir: FocusDirection, w: u16, h: u16) -> Option<PaneId> {
        let cands = self.focusable_panes(w, h);
        if cands.is_empty() {
            return None;
        }
        let Some(cur_id) = self.focused.filter(|p| cands.contains(p)) else {
            self.focused = cands.first().copied();
            return self.focused;
        };
        let snap = self.compute(w, h);
        let rect_of = |id| snap.pane(id).map(|p| p.rect).filter(|r| !r.is_empty());
        let ctr = |r: PaneRect| {
            (
                i32::from(r.x) + i32::from(r.width) / 2,
                i32::from(r.y) + i32::from(r.height) / 2,
            )
        };
        if let Some(cur) = rect_of(cur_id) {
            let (cx, cy) = ctr(cur);
            let mut best = None;
            for &id in &cands {
                let Some(r) = (id != cur_id).then(|| rect_of(id)).flatten() else {
                    continue;
                };
                let (tx, ty) = ctr(r);
                let (pri, sec) = match dir {
                    FocusDirection::Left if tx < cx => (cx - tx, (ty - cy).unsigned_abs()),
                    FocusDirection::Right if tx > cx => (tx - cx, (ty - cy).unsigned_abs()),
                    FocusDirection::Up if ty < cy => (cy - ty, (tx - cx).unsigned_abs()),
                    FocusDirection::Down if ty > cy => (ty - cy, (tx - cx).unsigned_abs()),
                    _ => continue,
                };
                let ov = if dir.is_horizontal() {
                    cur.y < r.bottom() && r.y < cur.bottom()
                } else {
                    cur.x < r.right() && r.x < cur.right()
                };
                let score = (u8::from(!ov), u32::try_from(pri).unwrap_or(u32::MAX), sec);
                if best.is_none_or(|(b, _)| score < b) {
                    best = Some((score, id));
                }
            }
            if let Some((_, pane)) = best {
                self.focused = Some(pane);
                return self.focused;
            }
        }
        self.focus_cycle(w, h, dir.is_forward())
    }

    fn focus_cycle(&mut self, w: u16, h: u16, forward: bool) -> Option<PaneId> {
        let cands = self.focusable_panes(w, h);
        if cands.is_empty() {
            return None;
        }
        let pos = self
            .focused
            .and_then(|p| cands.iter().position(|id| *id == p));
        let idx = match pos {
            Some(i) if forward => (i + 1) % cands.len(),
            Some(i) => (i + cands.len() - 1) % cands.len(),
            None if forward => 0,
            None => cands.len() - 1,
        };
        self.focused = Some(cands[idx]);
        self.focused
    }
    pub fn adjust_ratio(&mut self, column: Column, delta: i16) -> bool {
        let adj = self.ratios.adjust_column(column, delta);
        let changed = adj != self.ratios;
        self.ratios = adj;
        changed
    }
    pub fn adjust_focused_split(&mut self, dir: FocusDirection, w: u16, h: u16) -> bool {
        if !dir.is_horizontal() {
            return false;
        }
        let cands = self.focusable_panes(w, h);
        let pick = self
            .focused
            .filter(|p| cands.contains(p))
            .or_else(|| cands.first().copied());
        let Some(pane) = pick else { return false };
        let Some(spec) = self.preset().panes.into_iter().find(|s| s.id == pane) else {
            return false;
        };
        self.focused = Some(pane);
        let step = if dir == FocusDirection::Right {
            ColumnRatios::STEP
        } else {
            -ColumnRatios::STEP
        };
        self.adjust_ratio(spec.column, step)
    }

    pub fn compute_viewport_with_filter(&self, vp: Viewport, f: &LivePaneFilter) -> LayoutSnapshot {
        let bp = Breakpoint::for_size(vp.width, vp.height);
        let mut st = Vec::new();
        for s in self.preset().panes {
            let v = if f.is_live(s) {
                Visibility::Visible
            } else {
                Visibility::Unavailable
            };
            st.push((s, v));
        }
        if bp == Breakpoint::Narrow {
            let open = |x: &(PaneSpec, Visibility)| {
                x.1 != Visibility::Unavailable && !self.collapsed.contains(&x.0.id)
            };
            let foc = self
                .focused
                .filter(|p| st.iter().any(|x| x.0.id == *p && open(x)))
                .or_else(|| st.iter().find(|x| open(x) && !x.0.optional).map(|x| x.0.id))
                .or_else(|| st.iter().find(|x| open(x)).map(|x| x.0.id));
            for (s, v) in &mut st {
                if *v != Visibility::Unavailable {
                    *v = if Some(s.id) == foc {
                        Visibility::Visible
                    } else {
                        Visibility::Collapsed
                    };
                }
            }
        } else {
            for (s, v) in &mut st {
                if *v == Visibility::Unavailable {
                    continue;
                }
                let hide_r = bp == Breakpoint::Compact && s.column == Column::Right;
                if bp == Breakpoint::Zero {
                    *v = Visibility::Hidden;
                } else if hide_r || self.collapsed.contains(&s.id) {
                    *v = Visibility::Collapsed;
                }
            }
            if bp != Breakpoint::Zero {
                collapse_optional_for_width(&mut st, vp.width, self.ratios);
            }
        }
        let mut cols = [Vec::new(), Vec::new(), Vec::new()];
        let mut panes = Vec::with_capacity(st.len());
        for (idx, &(s, visibility)) in st.iter().enumerate() {
            if visibility == Visibility::Visible {
                cols[s.column as usize].push((idx, s));
            }
            panes.push(PaneLayout {
                id: s.id,
                rect: PaneRect::default(),
                visibility,
                min_size: s.min_size,
            });
        }
        cols.iter_mut().for_each(|c| c.sort_by_key(|(_, s)| s.row));
        let wt = [
            self.ratios.left.max(1),
            self.ratios.center.max(1),
            self.ratios.right.max(1),
        ];
        let mut cspecs = Vec::new();
        for (i, e) in cols.iter().enumerate() {
            if !e.is_empty() {
                cspecs.push((
                    wt[i],
                    e.iter().map(|(_, s)| s.min_size.width).max().unwrap_or(0),
                ));
            }
        }
        let widths = allocate_lengths(vp.width, &cspecs);
        let mut x = 0_u16;
        for (entries, &width) in cols.iter().filter(|e| !e.is_empty()).zip(&widths) {
            let mut rspecs = Vec::with_capacity(entries.len());
            for &(_, s) in entries {
                let w = self
                    .row_weights
                    .get(&s.id)
                    .copied()
                    .unwrap_or(s.row_weight)
                    .clamp(1, 1000);
                rspecs.push((w, s.min_size.height));
            }
            let mut y = 0_u16;
            for (&(idx, _), h) in entries.iter().zip(allocate_lengths(vp.height, &rspecs)) {
                panes[idx].rect = PaneRect::new(x, y, width, h);
                y = y.saturating_add(h);
            }
            x = x.saturating_add(width);
        }
        LayoutSnapshot {
            tab: self.tab,
            viewport: vp,
            breakpoint: bp,
            panes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Visible,
    Collapsed,
    Unavailable,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLayout {
    pub id: PaneId,
    pub rect: PaneRect,
    pub visibility: Visibility,
    pub min_size: MinSize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub tab: TabId,
    pub viewport: Viewport,
    pub breakpoint: Breakpoint,
    pub panes: Vec<PaneLayout>,
}
impl LayoutSnapshot {
    pub fn pane(&self, id: PaneId) -> Option<&PaneLayout> {
        self.panes.iter().find(|p| p.id == id)
    }
    pub fn visible_panes(&self) -> impl Iterator<Item = &PaneLayout> {
        self.panes
            .iter()
            .filter(|p| p.visibility == Visibility::Visible)
    }
    pub fn visible_rects_non_overlapping(&self) -> bool {
        let v: Vec<_> = self.visible_panes().collect();
        v.iter()
            .enumerate()
            .all(|(i, p)| v[i + 1..].iter().all(|o| !p.rect.intersects(o.rect)))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresetMapping {
    pub bound: BTreeMap<String, String>,
    pub overflow: Vec<String>,
}

pub fn map_blocks_to_preset(
    blks: &[String],
    slots: &[&str],
    cur: &BTreeMap<String, String>,
) -> PresetMapping {
    let avail: HashSet<&str> = blks.iter().map(String::as_str).collect();
    let valid: HashSet<&str> = slots.iter().copied().collect();
    let (mut bound, mut used) = (BTreeMap::new(), HashSet::new());
    for (s, b) in cur {
        if valid.contains(s.as_str()) && avail.contains(b.as_str()) && used.insert(b.as_str()) {
            bound.insert(s.clone(), b.clone());
        }
    }
    for &s in slots {
        if !bound.contains_key(s) && avail.contains(s) && used.insert(s) {
            bound.insert(s.to_owned(), s.to_owned());
        }
    }
    let free: Vec<&str> = slots
        .iter()
        .copied()
        .filter(|s| !bound.contains_key(*s))
        .collect();
    let (mut free, mut overflow) = (free.into_iter(), Vec::new());
    for b in blks {
        if !used.insert(b.as_str()) {
            continue;
        }
        if let Some(s) = free.next() {
            bound.insert(s.to_owned(), b.clone());
        } else {
            overflow.push(b.clone());
        }
    }
    PresetMapping { bound, overflow }
}

/// Retain only unique collapsed slot names legal for `kind`, preserving order.
pub fn normalize_collapsed_slots(kind: PresetKind, collapsed: &mut Vec<String>) {
    let valid: BTreeSet<&str> = preset_slots(kind).iter().copied().collect();
    let mut seen = BTreeSet::new();
    collapsed.retain(|s| valid.contains(s.as_str()) && seen.insert(s.clone()));
}

/// Switch `preset` to `kind`, normalizing `collapsed` and routing extra live blocks to `overflow`.
pub fn switch_preset_kind(
    preset: &mut PresetLayoutSpec,
    kind: PresetKind,
    blocks: &[String],
    live_slots: Option<&[&str]>,
) -> PresetMapping {
    preset.kind = kind;
    normalize_collapsed_slots(kind, &mut preset.collapsed);
    let canon = preset_slots(kind);
    let valid: BTreeSet<&str> = canon.iter().copied().collect();
    let mut seen = BTreeSet::new();
    let mut cands = Vec::new();
    for &s in live_slots.unwrap_or(canon) {
        if valid.contains(s) && seen.insert(s) {
            cands.push(s);
        }
    }
    let mapping = map_blocks_to_preset(blocks, &cands, &preset.slot_bindings);
    preset.slot_bindings = mapping.bound.clone();
    mapping
}

/// Pure, zero-restart transition across `Freeform`, `Preset(kind)`, and `Dashboard`.
pub fn transition_bento_spec(
    spec: &mut BentoLayoutSpec,
    mode: PageViewMode,
    preset_kind: Option<PresetKind>,
    blocks: Option<&[String]>,
    live_slots: Option<&[&str]>,
) -> PresetMapping {
    spec.mode = mode;
    match mode {
        PageViewMode::Preset => {
            let def_kind = spec.preset.as_ref().map_or(PresetKind::Project, |p| p.kind);
            let kind = preset_kind.unwrap_or(def_kind);
            let mut preset = spec
                .preset
                .take()
                .unwrap_or_else(|| PresetLayoutSpec::new(kind));
            let source: Vec<String> = match blocks {
                Some(b) => b.to_vec(),
                None => {
                    let mut out = Vec::new();
                    if let Some(root) = spec.freeform.as_ref().and_then(|f| f.root.as_ref()) {
                        root.for_each_slot(&mut |s| out.push(s.to_owned()));
                    } else {
                        out.extend(preset.slot_bindings.values().cloned());
                    }
                    out
                }
            };
            let map = switch_preset_kind(&mut preset, kind, &source, live_slots);
            spec.preset = Some(preset);
            map
        }
        PageViewMode::Freeform => {
            let mut ff = spec.freeform.take().unwrap_or_default();
            let bound = spec
                .preset
                .as_ref()
                .map(|p| p.slot_bindings.clone())
                .unwrap_or_default();
            if ff.root.is_none() {
                let seed: Vec<String> = match blocks.filter(|b| !b.is_empty()) {
                    Some(b) => b.to_vec(),
                    None => bound.values().cloned().collect(),
                };
                if !seed.is_empty() {
                    let cols = seed.len().clamp(1, PLACE_MAX_COLUMNS) as u8;
                    let rows = seed.len().div_ceil(cols as usize).max(1) as u8;
                    let mut l = FreeformLayout::new();
                    if l.tile_grid(&seed, rows, cols).is_ok() {
                        ff = l.to_spec();
                    }
                }
            }
            spec.freeform = Some(ff);
            PresetMapping {
                bound,
                overflow: Vec::new(),
            }
        }
        PageViewMode::Dashboard => {
            spec.dashboard
                .get_or_insert_with(DashboardLayoutSpec::default);
            PresetMapping::default()
        }
    }
}

pub fn conversation_prompt_group(pane: PaneRect, prompt_h: u16) -> (PaneRect, PaneRect) {
    if pane.height <= 1 {
        return (pane, PaneRect::new(pane.x, pane.y, pane.width, 0));
    }
    let ph = prompt_h.min(pane.height - 1);
    let th = pane.height - ph;
    let top = PaneRect::new(pane.x, pane.y, pane.width, th);
    (
        top,
        PaneRect::new(pane.x, pane.y.saturating_add(th), pane.width, ph),
    )
}
pub fn arch_prompt_group(pane: PaneRect, prompt_h: u16) -> (PaneRect, PaneRect) {
    conversation_prompt_group(pane, prompt_h)
}

fn collapse_optional_for_width(st: &mut [(PaneSpec, Visibility)], vw: u16, r: ColumnRatios) {
    let w = [r.left.max(1), r.center.max(1), r.right.max(1)];
    loop {
        let (mut active, mut mins) = ([false; 3], [0_u16; 3]);
        for &(s, v) in st.iter() {
            if v == Visibility::Visible {
                active[s.column as usize] = true;
                mins[s.column as usize] = mins[s.column as usize].max(s.min_size.width);
            }
        }
        let (mut specs, mut wts) = (Vec::new(), Vec::new());
        for i in 0..3 {
            if active[i] {
                specs.push((w[i], mins[i]));
                wts.push(w[i]);
            }
        }
        let raw = weighted_partition(u32::from(vw), &wts);
        let alloc = allocate_lengths(vw, &specs);
        let (mut li, mut drop_id) = (0, None);
        for i in 0..3 {
            if !active[i] {
                continue;
            }
            let min_w = mins[i];
            let narrow = raw.get(li).copied().unwrap_or(0) < min_w
                || alloc.get(li).copied().unwrap_or(0) < min_w;
            li += 1;
            if narrow {
                drop_id = st
                    .iter()
                    .filter(|&&(s, v)| {
                        v == Visibility::Visible && s.column as usize == i && s.optional
                    })
                    .max_by_key(|&&(s, _)| s.min_size.width)
                    .map(|&(s, _)| s.id);
                if drop_id.is_some() {
                    break;
                }
            }
        }
        let Some(id) = drop_id else { break };
        if let Some((_, v)) = st.iter_mut().find(|(s, _)| s.id == id) {
            *v = Visibility::Collapsed;
        }
    }
}

fn allocate_lengths(total: u16, specs: &[(u16, u16)]) -> Vec<u16> {
    if specs.is_empty() {
        return Vec::new();
    }
    let tot = u32::from(total);
    let min_sum: u32 = specs.iter().map(|(_, m)| u32::from(*m)).sum();
    let weights: Vec<u16> = specs.iter().map(|&(w, _)| w).collect();
    if min_sum > tot {
        return weighted_partition(tot, &weights);
    }
    let extra = weighted_partition(tot - min_sum, &weights);
    specs
        .iter()
        .zip(extra)
        .map(|(&(_, m), add)| m.saturating_add(add))
        .collect()
}

pub(super) fn weighted_partition(total: u32, weights: &[u16]) -> Vec<u16> {
    if weights.is_empty() {
        return Vec::new();
    }
    let sum: u32 = weights.iter().map(|w| u32::from((*w).max(1))).sum();
    let (mut res, mut rem, mut used) = (
        Vec::with_capacity(weights.len()),
        Vec::with_capacity(weights.len()),
        0_u32,
    );
    for (i, &w) in weights.iter().enumerate() {
        let num = total * u32::from(w.max(1));
        res.push((num / sum).min(u32::from(u16::MAX)) as u16);
        used += num / sum;
        rem.push((num % sum, i));
    }
    rem.sort_by(|a, b| b.cmp(a));
    for i in 0..(total.saturating_sub(used) as usize) {
        res[rem[i % rem.len()].1] += 1;
    }
    res
}
