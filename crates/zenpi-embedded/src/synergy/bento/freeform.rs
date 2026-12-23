//! Pure Freeform BSP split-tree engine, grid optimizer, and `herdr` BSP ergonomics.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::preset::FocusDirection;
use super::spec::FreeformLayoutSpec;
use super::{BentoError, MAX_FREEFORM_DEPTH, MAX_FREEFORM_NODES, MAX_GRID_BLOCKS, NodeId};

pub const MIN_RATIO: f32 = 0.1;
pub const MAX_RATIO: f32 = 0.9;
pub const PLACE_MAX_COLUMNS: usize = 5;
pub const EPHEMERAL_SCALE: f32 = 0.7;

pub fn sanitize_ratio(r: f32) -> f32 {
    if r.is_finite() {
        r.clamp(MIN_RATIO, MAX_RATIO)
    } else {
        0.5
    }
}
fn pos_or(v: f32, def: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { def }
}
fn fnv1a(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h = (*h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
}
fn fnv_str(h: &mut u64, tag: u8, s: &str) {
    fnv1a(h, &[tag]);
    fnv1a(h, &(s.len() as u64).to_le_bytes());
    fnv1a(h, s.as_bytes());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Horizontal,
    Vertical,
}
impl Axis {
    const fn perp(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}
impl Direction {
    pub const fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Up | Self::Down => Axis::Vertical,
        }
    }
    pub const fn is_leading(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }
    pub const fn from_focus_direction(dir: FocusDirection) -> Self {
        match dir {
            FocusDirection::Left => Self::Left,
            FocusDirection::Right => Self::Right,
            FocusDirection::Up => Self::Up,
            FocusDirection::Down => Self::Down,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn center_x(&self) -> f32 {
        self.x + self.w * 0.5
    }
    pub fn center_y(&self) -> f32 {
        self.y + self.h * 0.5
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
    fn along(self, axis: Axis) -> (f32, f32) {
        if axis == Axis::Horizontal {
            (self.x, self.w)
        } else {
            (self.y, self.h)
        }
    }
    pub fn split(&self, axis: Axis, ratio: f32, gap: f32) -> (Rect, Rect) {
        let ext = self.along(axis).1;
        let g = gap.max(0.0).min(ext);
        let (a, b) = ((ext - g) * ratio, ext - g - (ext - g) * ratio);
        if axis == Axis::Horizontal {
            (
                Rect::new(self.x, self.y, a, self.h),
                Rect::new(self.x + a + g, self.y, b, self.h),
            )
        } else {
            (
                Rect::new(self.x, self.y, self.w, a),
                Rect::new(self.x, self.y + a + g, self.w, b),
            )
        }
    }
    pub fn centered(&self, scale: f32) -> Rect {
        let (w, h) = (self.w * scale, self.h * scale);
        Rect::new(
            self.x + (self.w - w) * 0.5,
            self.y + (self.h - h) * 0.5,
            w,
            h,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneChromeInsets {
    pub border_x: u16,
    pub border_y: u16,
    pub reserve_scrollbar_gutter: bool,
}
impl Default for PaneChromeInsets {
    fn default() -> Self {
        Self {
            border_x: 1,
            border_y: 1,
            reserve_scrollbar_gutter: true,
        }
    }
}

pub fn inner_terminal_size(outer: Rect, insets: PaneChromeInsets) -> (u16, u16) {
    let (ow, oh) = (
        outer.w.round().clamp(0.0, 65535.0) as u16,
        outer.h.round().clamp(0.0, 65535.0) as u16,
    );
    if ow == 0 || oh == 0 {
        return (0, 0);
    }
    let mut iw = ow.saturating_sub(insets.border_x.saturating_mul(2));
    let ih = oh.saturating_sub(insets.border_y.saturating_mul(2));
    if insets.reserve_scrollbar_gutter && iw > 4 {
        iw -= 1;
    }
    (iw.max(1), ih.max(1))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Divider {
    pub node: NodeId,
    pub axis: Axis,
    pub gutter: Rect,
    pub span: Rect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FreeformNode {
    Leaf {
        slot_id: String,
    },
    Split {
        #[serde(default)]
        id: NodeId,
        axis: Axis,
        ratio: f32,
        first: Box<FreeformNode>,
        second: Box<FreeformNode>,
    },
}

impl Drop for FreeformNode {
    fn drop(&mut self) {
        let mut stack = Vec::new();
        let peel = |n: &mut Self, out: &mut Vec<Self>| {
            if let Self::Split { first, second, .. } = n {
                out.push(std::mem::replace(first.as_mut(), Self::leaf("")));
                out.push(std::mem::replace(second.as_mut(), Self::leaf("")));
            }
        };
        peel(self, &mut stack);
        while let Some(mut n) = stack.pop() {
            peel(&mut n, &mut stack);
        }
    }
}

type Res<T = ()> = Result<T, BentoError>;
type Anc = (NodeId, Axis, bool);
type SplitRef<'a> = (NodeId, Axis, f32, &'a FreeformNode, &'a FreeformNode);
type SplitMut<'a> = (
    NodeId,
    Axis,
    &'a mut f32,
    &'a mut FreeformNode,
    &'a mut FreeformNode,
);

impl FreeformNode {
    pub fn leaf(slot_id: impl Into<String>) -> Self {
        Self::Leaf {
            slot_id: slot_id.into(),
        }
    }
    fn as_split(&self) -> Option<SplitRef<'_>> {
        let Self::Split {
            id,
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return None;
        };
        Some((*id, *axis, *ratio, first, second))
    }
    fn as_split_mut(&mut self) -> Option<SplitMut<'_>> {
        let Self::Split {
            id,
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return None;
        };
        Some((*id, *axis, ratio, first, second))
    }
    pub fn leaf_count(&self) -> usize {
        self.as_split()
            .map_or(1, |(_, _, _, l, r)| l.leaf_count() + r.leaf_count())
    }
    pub fn for_each_slot<'a>(&'a self, f: &mut impl FnMut(&'a str)) {
        match self {
            Self::Leaf { slot_id } => f(slot_id),
            Self::Split { first, second, .. } => {
                first.for_each_slot(f);
                second.for_each_slot(f);
            }
        }
    }
    pub fn contains(&self, slot_id: &str) -> bool {
        match self {
            Self::Leaf { slot_id: s } => s == slot_id,
            Self::Split { first, second, .. } => {
                first.contains(slot_id) || second.contains(slot_id)
            }
        }
    }
    fn key(&self) -> String {
        match self {
            Self::Leaf { slot_id } => format!("L:{slot_id}"),
            Self::Split { id, .. } => format!("S:{id}"),
        }
    }
    fn split_with(&mut self, slot_id: String, dir: Direction, id: NodeId) {
        let old = Box::new(std::mem::replace(self, Self::leaf("")));
        let leaf = Box::new(Self::Leaf { slot_id });
        let (first, second) = if dir.is_leading() {
            (leaf, old)
        } else {
            (old, leaf)
        };
        *self = Self::Split {
            id,
            axis: dir.axis(),
            ratio: 0.5,
            first,
            second,
        };
    }
    fn find_split(&self, id: NodeId) -> Option<&Self> {
        let (nid, _, _, l, r) = self.as_split()?;
        if nid == id {
            Some(self)
        } else {
            l.find_split(id).or_else(|| r.find_split(id))
        }
    }
    fn find_mut(&mut self, pred: &mut impl FnMut(&Self) -> bool) -> Option<&mut Self> {
        if pred(self) {
            return Some(self);
        }
        let (_, _, _, l, r) = self.as_split_mut()?;
        l.find_mut(pred).or_else(|| r.find_mut(pred))
    }
    fn find_split_mut(&mut self, id: NodeId) -> Option<&mut Self> {
        self.find_mut(&mut |n| matches!(n, Self::Split { id: nid, .. } if *nid == id))
    }
    fn find_leaf_mut(&mut self, slot_id: &str) -> Option<&mut Self> {
        self.find_mut(&mut |n| matches!(n, Self::Leaf { slot_id: s } if s == slot_id))
    }
    fn remove_descendant(&mut self, slot_id: &str) -> bool {
        let Self::Split { first, second, .. } = self else {
            return false;
        };
        if matches!(first.as_ref(), Self::Leaf { slot_id: s } if s == slot_id) {
            *self = std::mem::replace(second.as_mut(), Self::leaf(""));
            return true;
        }
        if matches!(second.as_ref(), Self::Leaf { slot_id: s } if s == slot_id) {
            *self = std::mem::replace(first.as_mut(), Self::leaf(""));
            return true;
        }
        first.remove_descendant(slot_id) || second.remove_descendant(slot_id)
    }
    fn axis_cells(&self, ax: Axis) -> usize {
        self.as_split()
            .filter(|s| s.1 == ax)
            .map_or(1, |(_, _, _, l, r)| l.axis_cells(ax) + r.axis_cells(ax))
    }
    fn min_extent(&self, ax: Axis, min: (f32, f32), gap: f32) -> f32 {
        let Some((_, a, _, l, r)) = self.as_split() else {
            return if ax == Axis::Horizontal { min.0 } else { min.1 };
        };
        let (f, s) = (l.min_extent(ax, min, gap), r.min_extent(ax, min, gap));
        if a == ax { f + gap + s } else { f.max(s) }
    }
    fn walk_rects(
        &self,
        rect: Rect,
        gap: f32,
        on_split: &mut impl FnMut(NodeId, Axis, Rect, Rect, Rect),
        on_leaf: &mut impl FnMut(&str, Rect),
    ) {
        let Some((id, ax, ratio, l, r)) = self.as_split() else {
            if let Self::Leaf { slot_id } = self {
                on_leaf(slot_id, rect);
            }
            return;
        };
        let (ca, cb) = (l.axis_cells(ax), r.axis_cells(ax));
        let (rat, g) = (sanitize_ratio(ratio), gap.max(0.0));
        let avail = rect.along(ax).1 - g.min(rect.along(ax).1);
        let inner = (ca + cb).saturating_sub(2) as f32 * g;
        let adj = if avail <= inner || avail <= 0.0 {
            rat
        } else {
            let lead = ca.saturating_sub(1) as f32 * g;
            (((avail - inner) * rat + lead) / avail).clamp(0.0, 1.0)
        };
        let (a, b) = rect.split(ax, adj, g);
        on_split(id, ax, rect, a, b);
        l.walk_rects(a, g, on_split, on_leaf);
        r.walk_rects(b, g, on_split, on_leaf);
    }
    fn collect_shares(&self, ax: Axis, scale: f32, out: &mut HashMap<String, f32>) {
        if let Some((_, a, ratio, l, r)) = self.as_split()
            && a == ax
        {
            let rat = sanitize_ratio(ratio);
            l.collect_shares(ax, scale * rat, out);
            r.collect_shares(ax, scale * (1.0 - rat), out);
        } else {
            out.insert(self.key(), scale);
        }
    }
    fn set_shares(&mut self, ax: Axis, share: &HashMap<String, f32>) -> f32 {
        let k = self.key();
        if let Some((_, a, ratio, l, r)) = self.as_split_mut()
            && a == ax
        {
            let (f, s) = (l.set_shares(ax, share), r.set_shares(ax, share));
            if f + s > 0.0 {
                *ratio = (f / (f + s)).clamp(MIN_RATIO, MAX_RATIO);
            }
            return f + s;
        }
        share.get(&k).copied().unwrap_or(0.0)
    }
    fn balance(&mut self, only: Option<Axis>) {
        let Some((_, ax, ratio, l, r)) = self.as_split_mut() else {
            return;
        };
        if only.is_some_and(|w| w != ax) {
            return;
        }
        let (ca, cb) = (l.axis_cells(ax) as f32, r.axis_cells(ax) as f32);
        *ratio = (ca / (ca + cb)).clamp(MIN_RATIO, MAX_RATIO);
        l.balance(only);
        r.balance(only);
    }
    fn assign_ids(&mut self, next: &mut NodeId) {
        if let Self::Split {
            id, first, second, ..
        } = self
        {
            if *id == 0 {
                *id = *next;
                *next = next.saturating_add(1);
            }
            first.assign_ids(next);
            second.assign_ids(next);
        }
    }
    fn max_id(&self) -> NodeId {
        self.as_split()
            .map_or(0, |(id, _, _, l, r)| id.max(l.max_id()).max(r.max_id()))
    }
    fn ancestors(&self, lf: Option<&str>, sp: Option<NodeId>, out: &mut Vec<Anc>) -> bool {
        let Some((id, ax, _, l, r)) = self.as_split() else {
            return matches!(self, Self::Leaf { slot_id } if lf == Some(slot_id.as_str()));
        };
        if sp == Some(id) {
            return true;
        }
        out.push((id, ax, true));
        if l.ancestors(lf, sp, out) {
            return true;
        }
        out.last_mut().unwrap().2 = false;
        if r.ancestors(lf, sp, out) {
            return true;
        }
        out.pop();
        false
    }
    fn hash_topology(&self, h: &mut u64) {
        match self {
            Self::Leaf { slot_id } => fnv_str(h, 1, slot_id),
            Self::Split {
                id,
                axis,
                first,
                second,
                ..
            } => {
                fnv1a(h, &[2, u8::from(*axis == Axis::Vertical)]);
                fnv1a(h, &id.to_le_bytes());
                first.hash_topology(h);
                second.hash_topology(h);
            }
        }
    }
    pub(super) fn validate_tree(&self) -> Res<HashSet<String>> {
        let (mut slots, mut ids, mut total) = (HashSet::new(), HashSet::new(), 0usize);
        let mut stack = vec![(self, 1usize)];
        while let Some((node, depth)) = stack.pop() {
            total += 1;
            if depth > MAX_FREEFORM_DEPTH {
                return Err(BentoError::MaxDepthExceeded(MAX_FREEFORM_DEPTH));
            }
            if total > MAX_FREEFORM_NODES {
                return Err(BentoError::MaxNodesExceeded(MAX_FREEFORM_NODES));
            }
            match node {
                Self::Leaf { slot_id } if slot_id.is_empty() => {
                    return Err(BentoError::EmptySlotId);
                }
                Self::Leaf { slot_id } if !slots.insert(slot_id.clone()) => {
                    return Err(BentoError::DuplicateSlot(slot_id.clone()));
                }
                Self::Leaf { .. } => {}
                Self::Split {
                    id,
                    ratio,
                    first,
                    second,
                    ..
                } => {
                    if !ratio.is_finite() || !(MIN_RATIO..=MAX_RATIO).contains(ratio) {
                        return Err(BentoError::InvalidRatio(*ratio));
                    }
                    if *id != 0 && !ids.insert(*id) {
                        return Err(BentoError::Invalid(format!("duplicate split id {id}")));
                    }
                    stack.extend([(second.as_ref(), depth + 1), (first.as_ref(), depth + 1)]);
                }
            }
        }
        Ok(slots)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GridOptions {
    pub min_cols: u16,
    pub min_rows: u16,
    pub target_aspect: f32,
    pub gap_px: f32,
    pub header_px: f32,
    pub pad_x_px: f32,
    pub pad_y_px: f32,
    pub rows: Option<u8>,
    pub cols: Option<u8>,
}
impl Default for GridOptions {
    fn default() -> Self {
        Self {
            min_cols: 40,
            min_rows: 12,
            target_aspect: 1.6,
            gap_px: 4.0,
            header_px: 24.0,
            pad_x_px: 28.0,
            pad_y_px: 16.0,
            rows: None,
            cols: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridPlan {
    pub rows: u8,
    pub cols: u8,
    pub pane_w: f32,
    pub pane_h: f32,
    pub pane_cols: u16,
    pub pane_rows: u16,
    pub empty_slots: usize,
    pub meets_minimums: bool,
    pub score: f64,
}

pub fn optimize_grid_dims(n: usize, vp: (f32, f32), cell: (f32, f32), o: GridOptions) -> GridPlan {
    let n = n.clamp(1, MAX_GRID_BLOCKS);
    let (vw, vh) = (vp.0.max(1.0), vp.1.max(1.0));
    let (cw, ch) = (pos_or(cell.0, 7.8), pos_or(cell.1, 16.0));
    let (gap, hdr) = (o.gap_px.max(0.0), o.header_px.max(0.0));
    let (px, py) = (o.pad_x_px.max(0.0), o.pad_y_px.max(0.0));
    let tgt = f64::from(if o.target_aspect.is_finite() && o.target_aspect > 0.05 {
        o.target_aspect
    } else {
        1.6
    });
    let mut cands = BTreeSet::new();
    let r_opt = o.rows.map(|v| usize::from(v.max(1)));
    let c_opt = o.cols.map(|v| usize::from(v.max(1)));
    match (r_opt, c_opt) {
        (Some(r), c) => {
            cands.insert((r, c.unwrap_or(1).max(n.div_ceil(r))));
        }
        (None, Some(c)) => {
            cands.insert((n.div_ceil(c).max(1), c));
        }
        (None, None) => {
            (1..=n).for_each(|k| cands.extend([(k, n.div_ceil(k)), (n.div_ceil(k), k)]))
        }
    }
    let eval = |(r, c): (usize, usize)| {
        let pane_w = ((vw - (c - 1) as f32 * gap) / c as f32).max(1.0);
        let pane_h = ((vh - (r - 1) as f32 * gap) / r as f32).max(1.0);
        let pane_cols = ((pane_w - px).max(0.0) / cw).floor().min(65535.0) as u16;
        let pane_rows = ((pane_h - hdr - py).max(0.0) / ch).floor().min(65535.0) as u16;
        let empty_slots = (r * c).saturating_sub(n);
        let meets_minimums = pane_cols >= o.min_cols && pane_rows >= o.min_rows;
        let (fc, fr) = (f64::from(pane_cols.max(1)), f64::from(pane_rows.max(1)));
        let asp = ((fc / fr) / tgt).min(tgt / (fc / fr)).clamp(0.0, 1.0);
        let base = fc * fr * asp * (n as f64 / (r * c) as f64);
        let mc = f64::from(o.min_cols.saturating_sub(pane_cols)) / f64::from(o.min_cols.max(1));
        let mr = f64::from(o.min_rows.saturating_sub(pane_rows)) / f64::from(o.min_rows.max(1));
        let score = if meets_minimums {
            1_000_000.0 + base
        } else {
            base / (1.0 + 10.0 * (mc + mr))
        };
        let (rows, cols) = (r.min(255) as u8, c.min(255) as u8);
        GridPlan {
            rows,
            cols,
            pane_w,
            pane_h,
            pane_cols,
            pane_rows,
            empty_slots,
            meets_minimums,
            score,
        }
    };
    let key = |p: &GridPlan| (p.empty_slots, Reverse(p.pane_cols), p.rows);
    cands
        .into_iter()
        .map(eval)
        .reduce(|b, p| {
            let d = p.score - b.score;
            if (d.abs() > 1e-6 && d > 0.0) || (d.abs() <= 1e-6 && key(&p) < key(&b)) {
                p
            } else {
                b
            }
        })
        .unwrap_or_else(|| eval((1, 1)))
}

pub fn snap(pos: f32, lines: &[f32], dist: f32) -> f32 {
    lines
        .iter()
        .copied()
        .map(|l| (l, (l - pos).abs()))
        .filter(|(_, d)| *d <= dist)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(pos, |(l, _)| l)
}

fn chain(mut ns: Vec<FreeformNode>, ax: Axis, id: &mut impl FnMut() -> NodeId) -> FreeformNode {
    if ns.len() == 1 {
        return ns.pop().expect("single node");
    }
    let r = ns.split_off(ns.len() / 2);
    let ratio = (ns.len() as f32 / (ns.len() + r.len()) as f32).clamp(MIN_RATIO, MAX_RATIO);
    let (first, second) = (Box::new(chain(ns, ax, id)), Box::new(chain(r, ax, id)));
    FreeformNode::Split {
        id: id(),
        axis: ax,
        ratio,
        first,
        second,
    }
}

/// Complete Freeform BentoBox layout engine with `herdr` BSP ergonomics.
#[derive(Clone, Debug, PartialEq)]
pub struct FreeformLayout {
    root: Option<FreeformNode>,
    focus: Option<String>,
    prev_focus: Option<String>,
    magnified: Option<String>,
    ephemeral: Option<String>,
    next_node_id: NodeId,
}
impl Default for FreeformLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl FreeformLayout {
    pub fn new() -> Self {
        Self {
            root: None,
            focus: None,
            prev_focus: None,
            magnified: None,
            ephemeral: None,
            next_node_id: 1,
        }
    }
    pub fn root(&self) -> Option<&FreeformNode> {
        self.root.as_ref()
    }
    pub fn focused(&self) -> Option<&str> {
        self.focus.as_deref()
    }
    pub fn prev_focus(&self) -> Option<&str> {
        self.prev_focus.as_deref()
    }
    pub fn magnified(&self) -> Option<&str> {
        self.magnified.as_deref()
    }
    pub fn ephemeral(&self) -> Option<&str> {
        self.ephemeral.as_deref()
    }
    pub fn clear_ephemeral(&mut self) -> Option<String> {
        self.ephemeral.take()
    }
    pub fn contains(&self, slot: &str) -> bool {
        self.root.as_ref().is_some_and(|r| r.contains(slot))
    }
    pub fn slots(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(r) = &self.root {
            r.for_each_slot(&mut |s| out.push(s.to_owned()));
        }
        out
    }
    pub fn topology_signature(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        match &self.magnified {
            Some(m) => fnv_str(&mut h, 1, m),
            None => fnv1a(&mut h, &[0]),
        }
        match &self.root {
            Some(r) => r.hash_topology(&mut h),
            None => fnv1a(&mut h, &[0]),
        }
        h
    }
    fn alloc_id(&mut self) -> NodeId {
        let id = self.next_node_id;
        self.next_node_id = self.next_node_id.saturating_add(1);
        id
    }
    fn split_ref(&self, id: NodeId) -> Option<SplitRef<'_>> {
        self.root.as_ref()?.find_split(id)?.as_split()
    }
    fn split_mut(&mut self, id: NodeId) -> Option<SplitMut<'_>> {
        self.root.as_mut()?.find_split_mut(id)?.as_split_mut()
    }
    fn ancestors_of(&self, lf: Option<&str>, sp: Option<NodeId>) -> Option<Vec<Anc>> {
        let mut anc = Vec::new();
        self.root
            .as_ref()?
            .ancestors(lf, sp, &mut anc)
            .then_some(anc)
    }
    fn ensure_slot_available(&self, slot: &str) -> Res {
        if slot.is_empty() {
            Err(BentoError::EmptySlotId)
        } else if self.contains(slot) || self.ephemeral.as_deref() == Some(slot) {
            Err(BentoError::DuplicateSlot(slot.to_owned()))
        } else {
            Ok(())
        }
    }

    /// Explicitly move focus to `slot_id` (the ONLY operation that updates `prev_focus`).
    pub fn set_focus(&mut self, slot: &str) -> Res {
        if !self.contains(slot) {
            return Err(BentoError::UnknownSlot(slot.to_owned()));
        }
        if self.focus.as_deref() != Some(slot) {
            if let Some(old) = self.focus.take()
                && self.contains(&old)
            {
                self.prev_focus = Some(old);
            }
            self.focus = Some(slot.to_owned());
        }
        Ok(())
    }
    pub fn focus(&mut self, slot: &str) -> Res {
        self.set_focus(slot)
    }

    pub fn toggle_magnify(&mut self, slot: &str) -> Res<bool> {
        if !self.contains(slot) {
            return Err(BentoError::UnknownSlot(slot.to_owned()));
        }
        if self.magnified.as_deref() == Some(slot) {
            self.magnified = None;
            return Ok(false);
        }
        self.magnified = Some(slot.to_owned());
        self.set_focus(slot)?;
        Ok(true)
    }
    pub fn set_ephemeral(&mut self, slot: impl Into<String>) -> Res {
        let id = slot.into();
        if id.is_empty() {
            return Err(BentoError::EmptySlotId);
        }
        if self.contains(&id) {
            return Err(BentoError::DuplicateSlot(id));
        }
        self.ephemeral = Some(id);
        Ok(())
    }
    pub fn promote_ephemeral(&mut self, dir: Direction) -> Res<String> {
        let id = self.ephemeral.take().ok_or(BentoError::NoEphemeral)?;
        self.add_split(id.clone(), None, dir)?;
        Ok(id)
    }
    pub fn parent_split(&self, slot: &str) -> Option<NodeId> {
        self.ancestors_of(Some(slot), None)?.last().map(|a| a.0)
    }
    fn chain_top(&self, id: NodeId, axis: Axis) -> Option<NodeId> {
        let anc = self.ancestors_of(None, Some(id))?;
        let top = anc.iter().rev().take_while(|a| a.1 == axis).last();
        Some(top.map_or(id, |a| a.0))
    }
    fn chain_shares(&self, top: NodeId, axis: Axis) -> HashMap<String, f32> {
        let mut m = HashMap::new();
        if let Some(n) = self.root.as_ref().and_then(|r| r.find_split(top)) {
            n.collect_shares(axis, 1.0, &mut m);
        }
        m
    }
    fn shares_before_leaf(&self, tgt: &str, axis: Axis) -> HashMap<String, f32> {
        if let Some(p) = self.parent_split(tgt)
            && self.split_ref(p).is_some_and(|s| s.1 == axis)
            && let Some(top) = self.chain_top(p, axis)
        {
            return self.chain_shares(top, axis);
        }
        HashMap::from([(format!("L:{tgt}"), 1.0)])
    }
    fn proportion_new_cell(&mut self, slot: &str, axis: Axis, before: &HashMap<String, f32>) {
        let Some(top) = self
            .parent_split(slot)
            .and_then(|p| self.chain_top(p, axis))
        else {
            return;
        };
        let cur = self.chain_shares(top, axis);
        let n = cur.len() as f32;
        if n <= 1.0 {
            return;
        }
        let (nk, scale) = (format!("L:{slot}"), (n - 1.0) / n);
        let tot: f32 = cur
            .keys()
            .filter(|k| **k != nk)
            .filter_map(|k| before.get(k))
            .sum();
        let denom = tot.max(f32::EPSILON);
        let mut want = HashMap::with_capacity(cur.len());
        for k in cur.into_keys() {
            let s = (k != nk).then(|| before.get(&k)).flatten();
            want.insert(k, s.map_or(1.0 / n, |v| v / denom * scale));
        }
        if let Some(node) = self.root.as_mut().and_then(|r| r.find_split_mut(top)) {
            node.set_shares(axis, &want);
        }
    }
    fn apply_split(
        &mut self,
        slot: String,
        dir: Direction,
        before: HashMap<String, f32>,
        foc: bool,
        pick: impl FnOnce(&mut FreeformNode) -> Option<&mut FreeformNode>,
    ) -> Res {
        let id = self.alloc_id();
        let err = || BentoError::Invalid("split target missing".into());
        let node = self.root.as_mut().and_then(pick).ok_or_else(err)?;
        node.split_with(slot.clone(), dir, id);
        self.proportion_new_cell(&slot, dir.axis(), &before);
        if foc {
            self.focus = Some(slot);
        }
        Ok(())
    }
    fn insert_split(&mut self, slot: String, tgt: Option<&str>, dir: Direction, foc: bool) -> Res {
        self.ensure_slot_available(&slot)?;
        if self.root.is_none() {
            if let Some(t) = tgt {
                return Err(BentoError::UnknownSlot(t.to_owned()));
            }
            self.root = Some(FreeformNode::leaf(slot.clone()));
            self.focus = Some(slot);
            return Ok(());
        }
        let fb = self.slots().pop();
        let picked = tgt.or_else(|| self.focused()).or(fb.as_deref());
        let t = picked
            .ok_or_else(|| BentoError::UnknownSlot(String::new()))?
            .to_owned();
        if !self.contains(&t) {
            return Err(BentoError::UnknownSlot(t));
        }
        let before = self.shares_before_leaf(&t, dir.axis());
        self.apply_split(slot, dir, before, foc, |r| r.find_leaf_mut(&t))
    }

    pub fn split_pane(&mut self, tgt: &str, slot: impl Into<String>, dir: Direction) -> Res {
        self.insert_split(slot.into(), Some(tgt), dir, false)
    }
    pub fn add_split(&mut self, slot: impl Into<String>, tgt: Option<&str>, dir: Direction) -> Res {
        self.insert_split(slot.into(), tgt, dir, true)
    }

    /// Predictive post-split pane rectangles without mutating `self`.
    pub fn panes_after_split(
        &self,
        tgt: Option<&str>,
        slot: impl Into<String>,
        dir: Direction,
        bounds: Rect,
        gap: f32,
    ) -> Res<Vec<(String, Rect)>> {
        let mut p = self.clone();
        (p.magnified, p.ephemeral) = (None, None);
        p.insert_split(slot.into(), tgt, dir, false)?;
        Ok(p.compute_rects(bounds, gap))
    }
    pub fn predict_split_terminal_size(
        &self,
        tgt: Option<&str>,
        slot: &str,
        dir: Direction,
        bounds: Rect,
        gap: f32,
        insets: PaneChromeInsets,
    ) -> Res<(u16, u16)> {
        let panes = self.panes_after_split(tgt, slot, dir, bounds, gap)?;
        let hit = panes.into_iter().find(|(id, _)| id == slot);
        let (_, r) = hit.ok_or_else(|| BentoError::UnknownSlot(slot.to_owned()))?;
        Ok(inner_terminal_size(r, insets))
    }

    pub fn close_slot(&mut self, slot: &str) -> Res {
        if self.ephemeral.as_deref() == Some(slot) {
            self.ephemeral = None;
            return Ok(());
        }
        if matches!(&self.root, Some(FreeformNode::Leaf { slot_id: s }) if s == slot) {
            return Err(BentoError::LastSlot(slot.to_owned()));
        }
        let old_idx = self.slots().iter().position(|s| s == slot);
        let plan = self.parent_split(slot).and_then(|p| {
            let ax = self.split_ref(p)?.1;
            let top = self.chain_top(p, ax)?;
            (top != p).then(|| {
                let mut m = self.chain_shares(top, ax);
                m.remove(&format!("L:{slot}"));
                (top, ax, m)
            })
        });
        if !self
            .root
            .as_mut()
            .is_some_and(|r| r.remove_descendant(slot))
        {
            return Err(BentoError::UnknownSlot(slot.to_owned()));
        }
        if let Some((top, ax, shares)) = plan
            && let Some(n) = self.root.as_mut().and_then(|r| r.find_split_mut(top))
        {
            n.set_shares(ax, &shares);
        }
        if self.magnified.as_deref() == Some(slot) {
            self.magnified = None;
        }
        if self.focus.as_deref() == Some(slot) {
            let mru = self
                .prev_focus
                .take()
                .filter(|p| p != slot && self.contains(p));
            self.focus = mru.or_else(|| {
                let rem = self.slots();
                let next = old_idx.and_then(|i| rem.get(i).or_else(|| rem.last()));
                next.or_else(|| rem.first()).cloned()
            });
        } else if self.prev_focus.as_deref() == Some(slot) {
            self.prev_focus = None;
        }
        Ok(())
    }
    pub fn close_focused(&mut self) -> Res<String> {
        let t = self
            .focus
            .clone()
            .ok_or_else(|| BentoError::UnknownSlot(String::new()))?;
        self.close_slot(&t)?;
        Ok(t)
    }

    /// Overlap-first directional lookup ranked by `(edge_dist, Reverse(overlap), center_dist, layout_idx)`.
    pub fn find_in_direction(
        &self,
        from: &str,
        dir: Direction,
        b: Rect,
        gap: f32,
    ) -> Option<String> {
        if self.magnified.as_deref().is_some_and(|m| self.contains(m)) {
            return None;
        }
        let eph = self.ephemeral.as_deref();
        let mut rects = self.compute_rects(b, gap);
        rects.retain(|(id, _)| Some(id.as_str()) != eph);
        let (_, src) = rects.iter().find(|(id, _)| id == from)?;
        if src.w <= 0.0 || src.h <= 0.0 {
            return None;
        }
        const EPS: f32 = 1e-3;
        let q = |v: f32| (v.max(0.0) * 100.0).round() as u64;
        let d2 = |a: f32, b: f32| {
            let d = ((a - b).abs() * 100.0).round() as u128;
            d * d
        };
        let (ax, perp) = (dir.axis(), dir.axis().perp());
        let ((s0, se), (sp0, spe)) = (src.along(ax), src.along(perp));
        let (s1, sm) = (s0 + se, s0 + se * 0.5);
        let score = |(idx, (id, c)): (usize, &(String, Rect))| {
            if id == from || c.w <= 0.0 || c.h <= 0.0 {
                return None;
            }
            let ((c0, ce), (cp0, cpe)) = (c.along(ax), c.along(perp));
            let (c1, cm) = (c0 + ce, c0 + ce * 0.5);
            let edge = if dir.is_leading() {
                (c1 <= s0 + EPS && cm < sm).then(|| (s0 - c1).max(0.0))?
            } else {
                (c0 >= s1 - EPS && cm > sm).then(|| (c0 - s1).max(0.0))?
            };
            let ov = (sp0 + spe).min(cp0 + cpe) - sp0.max(cp0);
            let cd = d2(c.center_x(), src.center_x()) + d2(c.center_y(), src.center_y());
            (ov > EPS).then_some(((q(edge), Reverse(q(ov)), cd, idx), idx))
        };
        rects
            .iter()
            .enumerate()
            .filter_map(score)
            .min_by_key(|(k, _)| *k)
            .map(|(_, idx)| rects[idx].0.clone())
    }
    pub fn focus_in_direction(&mut self, dir: Direction, bounds: Rect, gap: f32) -> Option<String> {
        let next = self.find_in_direction(&self.focus.clone()?, dir, bounds, gap)?;
        let _ = self.set_focus(&next);
        Some(next)
    }

    /// Keyboard resize with outer-edge fallback and `NaN`/`Inf` ratio sanitization.
    pub fn resize_focused(&mut self, dir: Direction, delta: f32) -> bool {
        if self.magnified.is_some() || !delta.is_finite() || delta == 0.0 {
            return false;
        }
        let Some(anc) = self
            .focus
            .as_deref()
            .and_then(|f| self.ancestors_of(Some(f), None))
        else {
            return false;
        };
        let (ax, want_first) = (dir.axis(), !dir.is_leading());
        let pri = anc.iter().rev().find(|a| a.1 == ax && a.2 == want_first);
        let Some(id) = pri
            .or_else(|| anc.iter().rev().find(|a| a.1 == ax))
            .map(|a| a.0)
        else {
            return false;
        };
        let Some((_, _, ratio, _, _)) = self.split_mut(id) else {
            return false;
        };
        let finite = ratio.is_finite();
        let next =
            sanitize_ratio(sanitize_ratio(*ratio) + if dir.is_leading() { -delta } else { delta });
        if finite && (next - *ratio).abs() < 1e-6 {
            return false;
        }
        *ratio = next;
        true
    }

    pub fn place(&mut self, slot: impl Into<String>) -> Res {
        let slot_id = slot.into();
        self.ensure_slot_available(&slot_id)?;
        let Some(root) = self.root.as_ref() else {
            return self.add_split(slot_id, None, Direction::Right);
        };
        let (mut cols, mut stack) = (Vec::new(), vec![root]);
        while let Some(n) = stack.pop() {
            if let Some((_, Axis::Horizontal, _, l, r)) = n.as_split() {
                stack.extend([r, l]);
            } else {
                cols.push(n);
            }
        }
        let (pick, dir) = if cols.len() < PLACE_MAX_COLUMNS {
            (*cols.last().unwrap(), Direction::Right)
        } else {
            let best = *cols
                .iter()
                .rev()
                .min_by_key(|n| n.axis_cells(Axis::Vertical))
                .unwrap();
            (best, Direction::Down)
        };
        match pick {
            FreeformNode::Leaf { slot_id: s } => {
                let s = s.clone();
                let before = self.shares_before_leaf(&s, dir.axis());
                self.apply_split(slot_id, dir, before, true, |r| r.find_leaf_mut(&s))
            }
            FreeformNode::Split { id, .. } => {
                let sid = *id;
                let before = self
                    .chain_top(sid, dir.axis())
                    .map(|t| self.chain_shares(t, dir.axis()))
                    .unwrap_or_default();
                self.apply_split(slot_id, dir, before, true, |r| r.find_split_mut(sid))
            }
        }
    }
    pub fn add_root(&mut self, slot: impl Into<String>, dir: Direction) -> Res {
        let slot_id = slot.into();
        self.ensure_slot_available(&slot_id)?;
        let Some(root) = self.root.as_ref() else {
            return self.add_split(slot_id, None, dir);
        };
        let mut before = HashMap::new();
        root.collect_shares(dir.axis(), 1.0, &mut before);
        self.apply_split(slot_id, dir, before, true, |r| Some(r))
    }

    pub fn tile_grid(&mut self, slots: &[String], rows: u8, cols: u8) -> Res {
        let cap = usize::from(rows) * usize::from(cols);
        if rows == 0 || cols == 0 || slots.is_empty() || slots.len() > cap {
            let msg = format!("invalid {rows}x{cols} grid for {} slots", slots.len());
            return Err(BentoError::Invalid(msg));
        }
        if slots.len() > MAX_FREEFORM_NODES {
            return Err(BentoError::MaxNodesExceeded(MAX_FREEFORM_NODES));
        }
        let mut seen = HashSet::with_capacity(slots.len());
        for s in slots {
            if s.is_empty() {
                return Err(BentoError::EmptySlotId);
            }
            if !seen.insert(s.as_str()) || self.ephemeral.as_deref() == Some(s.as_str()) {
                return Err(BentoError::DuplicateSlot(s.clone()));
            }
        }
        let mut next = self.next_node_id;
        let mut alloc = || {
            let id = next;
            next = next.saturating_add(1);
            id
        };
        let mut row_nodes = Vec::new();
        for c in slots.chunks(usize::from(cols)) {
            row_nodes.push(chain(
                c.iter().map(FreeformNode::leaf).collect(),
                Axis::Horizontal,
                &mut alloc,
            ));
        }
        self.root = Some(chain(row_nodes, Axis::Vertical, &mut alloc));
        self.next_node_id = next;
        if self.focus.as_deref().is_none_or(|f| !seen.contains(f)) {
            self.focus = Some(slots[0].clone());
        }
        let foc = self.focus.as_deref();
        if self
            .prev_focus
            .as_deref()
            .is_some_and(|p| !seen.contains(p) || foc == Some(p))
        {
            self.prev_focus = None;
        }
        if self.magnified.as_deref().is_some_and(|m| !seen.contains(m)) {
            self.magnified = None;
        }
        Ok(())
    }

    pub fn balance(&mut self, split_id: Option<NodeId>) -> Res {
        let Some(id) = split_id else {
            if let Some(r) = self.root.as_mut() {
                r.balance(None);
            }
            return Ok(());
        };
        let ax = self.split_ref(id).ok_or(BentoError::UnknownNode(id))?.1;
        let top = self.chain_top(id, ax).ok_or(BentoError::UnknownNode(id))?;
        if let Some(n) = self.root.as_mut().and_then(|r| r.find_split_mut(top)) {
            n.balance(Some(ax));
        }
        Ok(())
    }
    pub fn set_ratio(&mut self, id: NodeId, ratio: f32) -> Res {
        if !ratio.is_finite() {
            return Err(BentoError::InvalidRatio(ratio));
        }
        let r = self.split_mut(id).ok_or(BentoError::UnknownNode(id))?.2;
        *r = ratio.clamp(MIN_RATIO, MAX_RATIO);
        Ok(())
    }
    pub fn swap(&mut self, a: &str, b: &str) -> Res {
        if !self.contains(a) {
            return Err(BentoError::UnknownSlot(a.to_owned()));
        }
        if a == b {
            return Ok(());
        }
        if !self.contains(b) {
            return Err(BentoError::UnknownSlot(b.to_owned()));
        }
        fn rec(n: &mut FreeformNode, a: &str, b: &str) {
            match n {
                FreeformNode::Leaf { slot_id } if slot_id == a => *slot_id = b.to_owned(),
                FreeformNode::Leaf { slot_id } if slot_id == b => *slot_id = a.to_owned(),
                FreeformNode::Split { first, second, .. } => {
                    rec(first, a, b);
                    rec(second, a, b);
                }
                _ => {}
            }
        }
        if let Some(r) = self.root.as_mut() {
            rec(r, a, b);
        }
        Ok(())
    }

    pub fn compute_rects(&self, bounds: Rect, gap: f32) -> Vec<(String, Rect)> {
        let mut out = Vec::new();
        if let Some(m) = self.magnified.as_deref()
            && self.contains(m)
        {
            out.push((m.to_owned(), bounds));
        } else if let Some(r) = &self.root {
            r.walk_rects(bounds, gap, &mut |_, _, _, _, _| {}, &mut |id, rc| {
                out.push((id.to_owned(), rc))
            });
        }
        if let Some(e) = &self.ephemeral {
            out.push((e.clone(), bounds.centered(EPHEMERAL_SCALE)));
        }
        out
    }
    pub fn dividers(&self, bounds: Rect, gap: f32) -> Vec<Divider> {
        let mut out = Vec::new();
        if self.magnified.as_deref().is_some_and(|m| self.contains(m)) {
            return out;
        }
        if let Some(r) = &self.root {
            let mut push = |node, axis, span: Rect, a: Rect, b: Rect| {
                let gutter = if axis == Axis::Horizontal {
                    Rect::new(a.x + a.w, span.y, b.x - a.x - a.w, span.h)
                } else {
                    Rect::new(span.x, a.y + a.h, span.w, b.y - a.y - a.h)
                };
                out.push(Divider {
                    node,
                    axis,
                    gutter,
                    span,
                });
            };
            r.walk_rects(bounds, gap, &mut push, &mut |_, _| {});
        }
        out
    }
    fn split_span(&self, bounds: Rect, gap: f32, target: NodeId) -> Option<Rect> {
        let mut found = None;
        let mut on = |id, _, sp, _, _| {
            if id == target {
                found = Some(sp);
            }
        };
        self.root
            .as_ref()?
            .walk_rects(bounds, gap, &mut on, &mut |_, _| {});
        found
    }
    pub fn ratio_at(&self, id: NodeId, pos: f32, b: Rect, g: f32, min: (f32, f32)) -> Option<f32> {
        let span = self.split_span(b, g, id)?;
        let (_, ax, _, first, second) = self.split_ref(id)?;
        let (start, ext) = span.along(ax);
        let (ca, cb) = (first.axis_cells(ax) as f32, second.axis_cells(ax) as f32);
        let (avail, inner) = (ext - g.min(ext), (ca + cb - 2.0) * g);
        let (content, lead) = if avail > inner && avail > 0.0 {
            (avail - inner, (ca - 1.0) * g)
        } else {
            (avail.max(f32::EPSILON), 0.0)
        };
        let raw = (pos - start - g / 2.0 - lead) / content;
        let lo = ((first.min_extent(ax, min, g) - lead) / content).max(MIN_RATIO);
        let smin = second.min_extent(ax, min, g) - (cb - 1.0) * g;
        let hi = (1.0 - smin / content).min(MAX_RATIO);
        let r = if lo <= hi {
            raw.clamp(lo, hi)
        } else {
            raw.clamp(MIN_RATIO, MAX_RATIO)
        };
        r.is_finite().then_some(r)
    }
    pub fn snap_lines(&self, id: NodeId, bounds: Rect, gap: f32) -> Vec<f32> {
        let Some(ax) = self.split_ref(id).map(|s| s.1) else {
            return Vec::new();
        };
        let Some(top_id) = self.chain_top(id, ax) else {
            return Vec::new();
        };
        let top = self.root.as_ref().and_then(|r| r.find_split(top_id));
        let (Some(top), Some(chain), Some(span)) = (
            top,
            self.split_span(bounds, gap, top_id),
            self.split_span(bounds, gap, id),
        ) else {
            return Vec::new();
        };
        let ((c0, ce), (s0, se), n) = (chain.along(ax), span.along(ax), top.axis_cells(ax));
        let mut lines: Vec<f32> = (1..n)
            .map(|k| c0 + k as f32 * (ce + gap) / n as f32 - gap / 2.0)
            .filter(|p| *p > s0 + gap && *p < s0 + se - gap)
            .collect();
        lines.push(s0 + se / 2.0);
        lines.sort_by(f32::total_cmp);
        lines.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        lines
    }
    pub fn validate(&self) -> Res {
        let slots = self
            .root
            .as_ref()
            .map_or(Ok(HashSet::new()), FreeformNode::validate_tree)?;
        if let Some(m) = &self.magnified
            && !slots.contains(m)
        {
            return Err(BentoError::UnknownSlot(m.clone()));
        }
        if let Some(e) = &self.ephemeral
            && slots.contains(e)
        {
            return Err(BentoError::DuplicateSlot(e.clone()));
        }
        Ok(())
    }
    pub fn to_spec(&self) -> FreeformLayoutSpec {
        FreeformLayoutSpec {
            root: self.root.clone(),
            magnified: self.magnified.clone(),
        }
    }
    pub fn from_spec(spec: &FreeformLayoutSpec) -> Res<Self> {
        spec.validate()?;
        let mut l = Self::new();
        l.root = spec.root.clone();
        l.magnified = spec.magnified.clone();
        l.next_node_id = l.root.as_ref().map_or(1, |r| r.max_id().saturating_add(1));
        if let Some(r) = l.root.as_mut() {
            r.assign_ids(&mut l.next_node_id);
        }
        if let Some(r) = &l.root {
            r.for_each_slot(&mut |s| {
                if l.focus.is_none() {
                    l.focus = Some(s.to_owned());
                }
            });
        }
        l.validate()?;
        Ok(l)
    }

    #[cfg(test)]
    pub(super) fn set_raw_ratio_for_test(&mut self, id: NodeId, raw: f32) {
        if let Some((_, _, r, _, _)) = self.split_mut(id) {
            *r = raw;
        }
    }
}
