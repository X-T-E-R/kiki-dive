//! Viewport-bounded Sugiyama relation DAG renderer and structural topology cache (`ZPT-008`).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Widget};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use unicode_width::UnicodeWidthStr;

use crate::synergy::agent_graph::{
    AgentEdgeKind, AgentGraphSnapshot, AgentKind, AgentNodeDto, DagClusterLayout, DagNodeLayout,
    MAX_GRAPH_EDGES, MAX_GRAPH_NODES, PartitionOptions, PartitionedAgentGraph,
    is_host_membership_edge, is_infra_host_node_id, partition_agent_graph_with_options,
};
use crate::synergy::tokens::ColorDepth;
use crate::tui::chrome::truncate_end_width;
use crate::tui::theme::{Attention, AttentionGlyphSet, BadgeKind, TuiTheme, badge_glyph};

pub const EDGE_LEGEND_KINDS: [AgentEdgeKind; 5] = [
    AgentEdgeKind::Spawn,
    AgentEdgeKind::DependsOn,
    AgentEdgeKind::Handoff,
    AgentEdgeKind::WorktreeOf,
    AgentEdgeKind::SharedGoal,
];
const NODE_H: usize = 4;
const GAP_X: usize = 4;

fn topo_sig(snap: &AgentGraphSnapshot, o: &PartitionOptions) -> (u64, usize, usize) {
    let mut nodes: BTreeSet<&str> = BTreeSet::new();
    for a in snap.agents.iter().take(MAX_GRAPH_NODES) {
        if !a.id.is_empty() && !(o.exclude_infra_host_nodes && is_infra_host_node_id(&a.id)) {
            nodes.insert(a.id.as_str());
        }
    }
    let mut edges: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    for e in snap.edges.iter().take(MAX_GRAPH_EDGES) {
        let allow_k = o
            .include_edge_kinds
            .as_ref()
            .is_none_or(|k| k.contains(&e.kind));
        let ok = allow_k && !(o.separate_host_membership && is_host_membership_edge(e));
        if ok && e.from != e.to && nodes.contains(e.from.as_str()) && nodes.contains(e.to.as_str())
        {
            edges.insert((e.from.as_str(), e.to.as_str(), e.kind.as_str()));
        }
    }
    let mut h = DefaultHasher::new();
    nodes.hash(&mut h);
    edges.hash(&mut h);
    (h.finish(), nodes.len(), edges.len())
}

/// Structural topology cache avoiding Sugiyama re-solves on heartbeats/status/step updates.
#[derive(Clone, Debug, PartialEq)]
pub struct DagTopologyCache {
    options: PartitionOptions,
    sig: Option<(u64, usize, usize)>,
    partitioned: PartitionedAgentGraph,
    recompute_count: u64,
}
impl Default for DagTopologyCache {
    fn default() -> Self {
        Self::new()
    }
}
impl DagTopologyCache {
    pub fn new() -> Self {
        Self {
            options: PartitionOptions::logical_only(),
            sig: None,
            partitioned: PartitionedAgentGraph::default(),
            recompute_count: 0,
        }
    }
    pub const fn partitioned(&self) -> &PartitionedAgentGraph {
        &self.partitioned
    }
    pub const fn layout_recompute_count(&self) -> u64 {
        self.recompute_count
    }
    pub fn update(&mut self, snap: &AgentGraphSnapshot) -> &PartitionedAgentGraph {
        let sig = topo_sig(snap, &self.options);
        if self.sig == Some(sig) {
            self.refresh_in_place(snap);
        } else {
            self.partitioned = partition_agent_graph_with_options(snap, &self.options);
            self.sig = Some(sig);
            self.recompute_count = self.recompute_count.saturating_add(1);
        }
        &self.partitioned
    }
    fn refresh_in_place(&mut self, snap: &AgentGraphSnapshot) {
        self.partitioned.project_root.clone_from(&snap.project_root);
        self.partitioned.generated_ms = snap.generated_ms;
        let mut nmap = HashMap::new();
        for a in snap.agents.iter().take(MAX_GRAPH_NODES) {
            if !a.id.is_empty() {
                nmap.entry(a.id.as_str()).or_insert(a);
            }
        }
        let mut emap = HashMap::new();
        for e in snap.edges.iter().take(MAX_GRAPH_EDGES) {
            emap.entry((e.from.as_str(), e.to.as_str(), e.kind))
                .or_insert(e);
        }
        for c in &mut self.partitioned.independent_cards {
            if let Some(n) = nmap.get(c.id.as_str()) {
                *c = (*n).clone();
            }
        }
        fn card_key(a: &AgentNodeDto) -> (Reverse<u32>, u8, &str, &str) {
            (
                Reverse(a.attention),
                a.status.urgency_rank(),
                &a.label,
                &a.id,
            )
        }
        self.partitioned
            .independent_cards
            .sort_by(|a, b| card_key(a).cmp(&card_key(b)));
        for cl in &mut self.partitioned.dag_clusters {
            for n in &mut cl.nodes {
                if let Some(f) = nmap.get(n.agent.id.as_str()) {
                    n.agent = (*f).clone();
                }
            }
            for e in &mut cl.edges {
                let k = (e.edge.from.as_str(), e.edge.to.as_str(), e.edge.kind);
                if let Some(f) = emap.get(&k) {
                    e.edge = (*f).clone();
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DagHitRect {
    pub rect: Rect,
    pub agent_id: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DagRenderOutput {
    pub viewport: Option<Rect>,
    pub hits: Vec<DagHitRect>,
    pub viewport_cells: usize,
    pub drawn_nodes: usize,
    pub drawn_edges: usize,
    pub clusters_rendered: usize,
}
pub struct DagRenderConfig<'a> {
    pub selected_agent: Option<&'a str>,
    pub pan_x: u16,
    pub pan_y: u16,
    pub unicode: bool,
    pub glyph_set: AttentionGlyphSet,
    pub is_dimmed: &'a dyn Fn(&AgentNodeDto) -> bool,
    pub attention_of: &'a dyn Fn(&AgentNodeDto) -> Attention,
}
type Cell = (u8, Option<char>, Option<Style>, bool);
struct VpCanvas(usize, usize, usize, usize, Vec<Cell>);
impl VpCanvas {
    fn idx(&self, x: usize, y: usize) -> Option<usize> {
        let (lx, ly) = (x.checked_sub(self.0)?, y.checked_sub(self.1)?);
        (lx < self.2 && ly < self.3).then_some(ly * self.2 + lx)
    }
    fn mark(&mut self, x0: usize, y0: usize, bw: usize, bh: usize) {
        for y in y0.max(self.1)..(y0 + bh).min(self.1 + self.3) {
            let row = (y - self.1) * self.2;
            for x in x0.max(self.0)..(x0 + bw).min(self.0 + self.2) {
                self.4[row + x - self.0].3 = true;
            }
        }
    }
    fn seg(&mut self, h: bool, a0: usize, a1: usize, fixed: usize, st: Style) -> bool {
        let (pf, vf, pa, va) = if h {
            (self.1, self.3, self.0, self.2)
        } else {
            (self.0, self.2, self.1, self.3)
        };
        if fixed < pf || fixed >= pf + vf || va == 0 {
            return false;
        }
        let (lo, hi) = (a0.min(a1), a0.max(a1));
        let (b0, b1) = ([1u8, 4][usize::from(h)], [2u8, 8][usize::from(h)]);
        let (mut hit, bold) = (false, st.add_modifier.contains(Modifier::BOLD));
        for c in lo.max(pa)..=hi.min(pa + va - 1) {
            let (x, y) = if h { (c, fixed) } else { (fixed, c) };
            let Some(i) = self.idx(x, y).filter(|&i| !self.4[i].3) else {
                continue;
            };
            let m = [0, b0][usize::from(c > lo)] | [0, b1][usize::from(c < hi)];
            self.4[i].0 |= if m == 0 { b0 | b1 } else { m };
            let prev = self.4[i].2;
            if prev.is_none_or(|p| bold && !p.add_modifier.contains(Modifier::BOLD)) {
                self.4[i].2 = Some(st);
            }
            hit = true;
        }
        hit
    }
    fn ch(&mut self, x: usize, y: usize, g: char, st: Style) -> bool {
        let Some(i) = self.idx(x, y).filter(|&i| !self.4[i].3) else {
            return false;
        };
        (self.4[i].1, self.4[i].2) = (Some(g), Some(st));
        true
    }
    fn label(&mut self, x: usize, y: usize, txt: &str, st: Style) {
        let cols = txt.chars().count();
        if cols == 0
            || y < self.1
            || y >= self.1 + self.3
            || x + cols <= self.0
            || x >= self.0 + self.2
        {
            return;
        }
        let busy = (x.max(self.0)..(x + cols).min(self.0 + self.2)).any(|c| {
            self.idx(c, y)
                .is_some_and(|i| self.4[i].3 || self.4[i].1.is_some())
        });
        if !busy {
            for (k, c) in txt.chars().enumerate() {
                self.ch(x + k, y, c, st);
            }
        }
    }
    fn blit(&self, buf: &mut Buffer, vp: Rect, uni: bool) {
        for ly in 0..self.3 {
            let (sy, row) = (vp.y + ly as u16, ly * self.2);
            for lx in 0..self.2 {
                let (mask, ch, st, occ) = self.4[row + lx];
                if occ {
                    continue;
                }
                let (Some(st), Some(c)) = (st, buf.cell_mut((vp.x + lx as u16, sy))) else {
                    continue;
                };
                if let Some(ch) = ch {
                    c.set_char(ch).set_style(st);
                } else if mask != 0 {
                    c.set_char(mask_glyph(mask, uni)).set_style(st);
                }
            }
        }
    }
}

/// Render visible Sugiyama DAG clusters into `area` in `O(nodes + edges + vw * vh)`.
pub fn render_dag_viewport(
    clusters: &[&DagClusterLayout],
    cfg: &DagRenderConfig<'_>,
    t: &TuiTheme,
    area: Rect,
    buf: &mut Buffer,
) -> DagRenderOutput {
    if area.width < 12 || area.height < 4 {
        return DagRenderOutput::default();
    }
    render_legend(clusters.len(), cfg, t, area, buf);
    let vp = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    let (px, py) = (usize::from(cfg.pan_x), usize::from(cfg.pan_y));
    let (vw, vh) = (usize::from(vp.width), usize::from(vp.height));
    let nw = [24, 18][usize::from(vp.width < 92)];
    let cells = vec![(0, None, None, false); vw.saturating_mul(vh)];
    let (mut cv, mut hdrs, mut nodes) = (VpCanvas(px, py, vw, vh, cells), Vec::new(), Vec::new());
    let (mut cy, mut drawn_edges, mut clusters_rendered) = (0usize, 0usize, 0usize);
    for cl in clusters {
        if cy >= py && cy < py + vh {
            let mk = [">", "▸"][usize::from(cfg.unicode)];
            let ex = ["", " [CYCLE]"][usize::from(cl.has_cycle)];
            let (id, nc, rks) = (&cl.cluster_id, cl.nodes.len(), cl.ranks);
            let h = format!("{mk} cluster: {id} ({nc} nodes · {rks} ranks){ex}");
            let s: String = h.chars().skip(px).take(vw).collect();
            hdrs.push((vp.y + (cy - py) as u16, s, cl.has_cycle));
        }
        cy += 1;
        let (ch, ed) = route_cluster(cl, cy, nw, cfg, t, &mut cv, &mut nodes);
        if cy + ch > py && cy < py + vh {
            (clusters_rendered, drawn_edges) = (clusters_rendered + 1, drawn_edges + ed);
        }
        cy += ch + 1;
    }
    cv.blit(buf, vp, cfg.unicode);
    let wst = t.warn_style().add_modifier(Modifier::BOLD);
    for (sy, txt, cyc) in hdrs {
        let st = [t.pane_title_style(true), wst][usize::from(cyc)];
        write_span(buf, vp.x, sy, vp.right(), &txt, st);
    }
    let mut hits = Vec::with_capacity(nodes.len());
    for (nl, x0, y0, bw, bh) in nodes {
        let (ag, xl, yl) = (&nl.agent, x0.max(px), y0.max(py));
        let (xh, yh) = ((x0 + bw).min(px + vw), (y0 + bh).min(py + vh));
        if xl >= xh || yl >= yh {
            continue;
        }
        let (rx, ry) = (vp.x + (xl - px) as u16, vp.y + (yl - py) as u16);
        let sr = Rect::new(rx, ry, (xh - xl) as u16, (yh - yl) as u16);
        let sel = cfg.selected_agent == Some(ag.id.as_str());
        let flags = (sel, (cfg.is_dimmed)(ag), cfg.unicode);
        let att = (cfg.attention_of)(ag);
        if (xl, yl, xh, yh) == (x0, y0, x0 + bw, y0 + bh) {
            draw_agent_card(buf, sr, ag, att, flags, cfg.glyph_set, t);
        } else {
            let sa = Rect::new(0, 0, bw as u16, bh as u16);
            let mut sc = Buffer::empty(sa);
            draw_agent_card(&mut sc, sa, ag, att, flags, cfg.glyph_set, t);
            for vy in yl..yh {
                for vx in xl..xh {
                    let src = sc.cell(((vx - x0) as u16, (vy - y0) as u16));
                    let dst = buf.cell_mut((vp.x + (vx - px) as u16, vp.y + (vy - py) as u16));
                    if let (Some(s), Some(d)) = (src, dst) {
                        *d = s.clone();
                    }
                }
            }
        }
        hits.push(DagHitRect {
            rect: sr,
            agent_id: ag.id.clone(),
        });
    }
    let (drawn_nodes, viewport_cells) = (hits.len(), cv.4.len());
    DagRenderOutput {
        viewport: Some(vp),
        hits,
        viewport_cells,
        drawn_nodes,
        drawn_edges,
        clusters_rendered,
    }
}

type Placed<'a> = (&'a DagNodeLayout, usize, usize, usize, usize);
fn route_cluster<'a>(
    cl: &'a DagClusterLayout,
    oy: usize,
    nw: usize,
    cfg: &DagRenderConfig<'_>,
    t: &TuiTheme,
    cv: &mut VpCanvas,
    vis: &mut Vec<Placed<'a>>,
) -> (usize, usize) {
    let ranks = cl.ranks.max(1);
    let (mut layers, mut r_of) = (
        vec![Vec::new(); ranks],
        HashMap::with_capacity(cl.nodes.len()),
    );
    for n in &cl.nodes {
        let r = n.rank.min(ranks - 1);
        layers[r].push(n);
        r_of.insert(n.agent.id.as_str(), r);
    }
    for l in &mut layers {
        l.sort_by_key(|n| (n.order, n.agent.id.as_str()));
    }
    let (mut cross, mut same_b) = (vec![0usize; ranks - 1], false);
    for e in &cl.edges {
        let sr = r_of.get(e.edge.from.as_str()).copied().unwrap_or(0);
        let tr = r_of.get(e.edge.to.as_str()).copied().unwrap_or(0);
        if e.is_back_edge {
            same_b |= sr == tr;
        } else if sr < cross.len() && tr > sr {
            cross[sr] += 1;
        }
    }
    let gaps: Vec<usize> = cross
        .into_iter()
        .map(|c| [3, 4][usize::from(c >= 3)])
        .collect();
    let mut ry = vec![0usize; ranks];
    for r in 1..ranks {
        ry[r] = ry[r - 1] + NODE_H + gaps[r - 1];
    }
    let ch = ry[ranks - 1] + NODE_H + [0, 2][usize::from(same_b)];
    if oy + ch <= cv.1 || oy >= cv.1 + cv.3 {
        return (ch, 0);
    }
    let cols = layers.iter().map(Vec::len).max().unwrap_or(1);
    let cw = cols * nw + cols.saturating_sub(1) * GAP_X;
    let mut pos = HashMap::with_capacity(cl.nodes.len());
    for (r, l) in layers.iter().enumerate() {
        let rw = l.len() * nw + l.len().saturating_sub(1) * GAP_X;
        let (x0, vy) = (cw.saturating_sub(rw) / 2, oy + ry[r]);
        for (o, n) in l.iter().enumerate() {
            let vx = x0 + o * (nw + GAP_X);
            pos.insert(n.agent.id.as_str(), (vx, vy, r));
            cv.mark(vx, vy, nw, NODE_H);
            if vx + nw > cv.0 && vx < cv.0 + cv.2 && vy + NODE_H > cv.1 && vy < cv.1 + cv.3 {
                vis.push((n, vx, vy, nw, NODE_H));
            }
        }
    }
    let (u, sel) = (usize::from(cfg.unicode), cfg.selected_agent);
    let (dn, up, lt) = (['v', '▼'][u], ['^', '▲'][u], ['<', '◀'][u]);
    let (mut bus, mut lx, mut drawn) = (BTreeMap::<usize, usize>::new(), cw + 2, 0usize);
    for el in &cl.edges {
        let (Some(&(sx, sy, sr)), Some(&(tx, ty, tr))) =
            (pos.get(el.edge.from.as_str()), pos.get(el.edge.to.as_str()))
        else {
            continue;
        };
        let hi = sel.is_some_and(|i| i == el.edge.from || i == el.edge.to);
        let st = edge_style(el.edge.kind, el.is_back_edge, hi, t);
        let hit = if !el.is_back_edge && tr == sr + 1 {
            let (scx, dcx, ys, ye) = (sx + nw / 2, tx + nw / 2, sy + NODE_H, ty.saturating_sub(1));
            let pm = el.edge.pending_messages;
            let tag = if pm > 0 {
                format!("{}·{pm}m", el.edge.kind.as_str())
            } else {
                el.edge.kind.as_str().into()
            };
            let sl = bus.entry(sr).or_insert(0);
            let by = (ys + if gaps[sr] >= 4 { *sl % 2 } else { 0 }).min(ye.saturating_sub(1));
            if scx == dcx {
                if ye > ys {
                    cv.label(scx + 1, ys, &tag, st);
                }
                cv.seg(false, ys, ye, scx, st) | cv.ch(dcx, ye, dn, st)
            } else {
                *sl += 1;
                let (lo, hx, wt) = (scx.min(dcx), scx.max(dcx), tag.chars().count());
                if hx - lo > wt + 1 {
                    cv.label(lo + (hx - lo - wt) / 2, (by + 1).min(ty - 1), &tag, st);
                }
                let a = cv.seg(false, ys, by, scx, st) | cv.seg(true, scx, dcx, by, st);
                a | cv.seg(false, by, ye, dcx, st) | cv.ch(dcx, ye, dn, st)
            }
        } else if el.is_back_edge || tr > sr + 1 {
            let (gx, syc, tyc) = (lx, sy + NODE_H / 2, ty + NODE_H / 2);
            lx += [3, 11][usize::from(el.is_back_edge)];
            let (ex, ey, arr) = if el.is_back_edge && sr == tr {
                cv.label(gx + 1, syc, "[CYCLE]", st);
                (tx + nw / 2, (sy + NODE_H).min(oy + ch - 1), up)
            } else {
                if el.is_back_edge {
                    cv.label(gx + 1, (syc + tyc) / 2, "[CYCLE]", st);
                }
                (tx + nw, tyc, lt)
            };
            let a = cv.seg(true, sx + nw, gx, syc, st) | cv.seg(false, syc, ey, gx, st);
            a | cv.seg(true, ex, gx, ey, st) | cv.ch(ex, ey, arr, st)
        } else {
            false
        };
        drawn += usize::from(hit);
    }
    (ch, drawn)
}

fn render_legend(n: usize, cfg: &DagRenderConfig<'_>, t: &TuiTheme, a: Rect, buf: &mut Buffer) {
    let (r, arr) = (a.right(), ["-->", "──▶"][usize::from(cfg.unicode)]);
    fill_row(buf, a.x, a.y, a.width, t.l2_style());
    let (ttl, st) = (format!(" DAG ({n}) "), t.pane_title_style(true));
    let mut x = write_span(buf, a.x, a.y, r, &ttl, st);
    for k in EDGE_LEGEND_KINDS {
        if x + 4 >= r {
            break;
        }
        x = write_span(buf, x, a.y, r, " ", t.l2_style());
        x = write_span(buf, x, a.y, r, arr, edge_style(k, false, false, t));
        x = write_span(buf, x, a.y, r, &format!(" {}", k.as_str()), t.dim_style());
    }
    if x + 9 < r {
        let ws = t.warn_style().add_modifier(Modifier::BOLD);
        x = write_span(buf, x, a.y, r, " [CYCLE]", ws);
    }
    if cfg.pan_x > 0 || cfg.pan_y > 0 {
        let p = format!("pan:{},{} ", cfg.pan_x, cfg.pan_y);
        let pw = p.width() as u16;
        if x + pw < r {
            write_span(buf, r - pw, a.y, r, &p, t.chip_style());
        }
    }
}
pub(crate) const fn attention_glyph(
    att: Attention,
    set: AttentionGlyphSet,
    uni: bool,
) -> &'static str {
    if !uni {
        ["!", "+", "*", "o", "."][att as usize]
    } else {
        badge_glyph(att, set)
    }
}
pub(crate) fn draw_agent_card(
    buf: &mut Buffer,
    rect: Rect,
    ag: &AgentNodeDto,
    att: Attention,
    flags: (bool, bool, bool),
    gs: AttentionGlyphSet,
    t: &TuiTheme,
) {
    if rect.width < 4 || rect.height < 3 {
        return;
    }
    let (sel, dim, uni) = flags;
    let d = dim && !sel;
    let bg = (t.depth() != ColorDepth::Mono).then(|| t.resolve_color(t.tokens().bg_surface));
    let (mut bst, mut body) = [
        (t.border_style(sel), t.surface_style()),
        (t.dim_style(), t.dim_style()),
    ][usize::from(d)];
    if let Some(bg) = bg.filter(|_| d) {
        (bst, body) = (bst.bg(bg), body.bg(bg));
    }
    let blk = Block::bordered().border_set(TuiTheme::pane_border_set(sel, uni));
    blk.border_style(bst).style(body).render(rect, buf);
    let (ix, ir, y1) = (rect.x + 1, rect.right() - 1, rect.y + 1);
    let iw = usize::from(ir - ix);
    let attn = (ag.attention > 0).then(|| format!("!{}", ag.attention));
    let lr = match &attn {
        Some(at) if iw > at.width() + 3 => {
            let (aw, ast) = (at.width() as u16, t.badge_style(BadgeKind::Attention));
            write_span(buf, ir - aw, y1, ir, at, ast);
            ir - aw - 1
        }
        _ => ir,
    };
    let dst = [t.attention_style(att), t.dim_style()][usize::from(d)];
    let lx = write_span(buf, ix, y1, lr, attention_glyph(att, gs, uni), dst) + 1;
    let ttl = truncate_end_width(&ag.label, usize::from(lr.saturating_sub(lx)), uni);
    let tst = [t.pane_title_style(sel), body][usize::from(d)];
    write_span(buf, lx, y1, lr, &ttl, tst);
    if rect.height >= 4 {
        let sep = ["/", "·"][usize::from(uni)];
        let meta = format!("{} {sep} {}/{}", kind_short(ag.kind), ag.host, ag.worktree);
        let mst = bg.map_or_else(|| t.dim_style(), |c| t.dim_style().bg(c));
        let m = truncate_end_width(&meta, iw, uni);
        write_span(buf, ix, rect.y + 2, ir, &m, mst);
    }
    if rect.height >= 5 {
        let raw = [ag.summary.as_str(), att.label()][usize::from(ag.summary.is_empty())];
        let s = truncate_end_width(raw, iw, uni);
        write_span(buf, ix, rect.y + 3, ir, &s, body);
    }
}

pub(crate) const fn kind_short(k: AgentKind) -> &'static str {
    ["zenpi", "job", "claude", "codex", "shell"][k as usize]
}
fn edge_style(k: AgentEdgeKind, back: bool, hi: bool, t: &TuiTheme) -> Style {
    let fg = Style::default().fg(t.accent_color([1, 2, 4, 0, 3][k as usize]));
    let s = [fg, t.warn_style()][usize::from(back)];
    [s, s.add_modifier(Modifier::BOLD)][usize::from(hi)]
}
fn mask_glyph(m: u8, uni: bool) -> char {
    let s = if uni {
        " │││─╯╮┤─╰╭├─┴┬┼"
    } else {
        " |||-+++-+++-+++"
    };
    s.chars().nth(usize::from(m & 15)).unwrap_or(' ')
}
pub(crate) const fn contains_point(r: Rect, c: u16, row: u16) -> bool {
    c >= r.x && c < r.x.saturating_add(r.width) && row >= r.y && row < r.y.saturating_add(r.height)
}
pub(crate) fn fill_row(buf: &mut Buffer, x: u16, y: u16, w: u16, st: Style) {
    let r = Rect::new(x, y, w, 1);
    Block::default().style(st).render(r, buf);
}
pub(crate) fn write_span(buf: &mut Buffer, x: u16, y: u16, r: u16, txt: &str, st: Style) -> u16 {
    let rem = usize::from(r.saturating_sub(x));
    if rem == 0 {
        return x;
    }
    buf.set_stringn(x, y, txt, rem, st).0.min(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::agent_graph::{AGENT_GRAPH_SCHEMA_VERSION, AgentEdgeDto, AgentStatus};

    fn snap0() -> AgentGraphSnapshot {
        AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            ..Default::default()
        }
    }
    fn nd(id: &str, status: AgentStatus, summary: &str) -> AgentNodeDto {
        let mut n = AgentNodeDto::default();
        (n.id, n.label, n.status, n.summary) = (id.into(), id.into(), status, summary.into());
        n
    }
    fn ed(from: &str, to: &str, kind: AgentEdgeKind) -> AgentEdgeDto {
        let mut e = AgentEdgeDto::default();
        (e.from, e.to, e.kind) = (from.into(), to.into(), kind);
        e
    }

    #[test]
    fn heartbeat_updates_do_zero_sugiyama_recomputes_and_exclude_infra_hosts() {
        use {AgentEdgeKind as K, AgentStatus as S};
        let mut snap = snap0();
        for (id, st) in [
            ("ssh-host:gpu", S::Idle),
            ("s1", S::Running),
            ("s2", S::Idle),
            ("r0", S::Running),
            ("r1", S::Idle),
        ] {
            snap.agents.push(nd(id, st, "x"));
        }
        snap.edges = vec![
            ed("ssh-host:gpu", "s1", K::SharedGoal),
            ed("ssh-host:gpu", "s2", K::SharedGoal),
            ed("r0", "r1", K::Spawn),
        ];
        let mut cache = DagTopologyCache::new();
        let p = cache.update(&snap);
        assert_eq!((p.independent_cards.len(), p.dag_clusters.len()), (2, 1));
        assert_eq!(p.dag_clusters[0].nodes.len(), 2);
        assert_eq!(cache.layout_recompute_count(), 1);
        for tick in 2..=26u64 {
            snap.agents[3].heartbeat_ms = tick * 100;
            snap.agents[3].summary = format!("hb {tick}");
            snap.agents[4].status = [S::Green, S::Running][(tick % 2) as usize];
            let s = &cache.update(&snap).dag_clusters[0].nodes[0].agent.summary;
            assert_eq!(s, &format!("hb {tick}"));
            assert_eq!(cache.layout_recompute_count(), 1);
        }
        snap.edges.push(ed("r1", "s1", K::Handoff));
        let n = cache.update(&snap).dag_clusters[0].nodes.len();
        assert_eq!((cache.layout_recompute_count(), n), (2, 3));
    }
    #[test]
    fn large_sparse_dag_renders_in_80x24_with_bounded_memory_and_cycle_badge() {
        use {AgentEdgeKind as K, AgentStatus as S};
        let mut snap = snap0();
        for r in 0..40usize {
            let (a, b) = (format!("n{r:02}a"), format!("n{r:02}b"));
            snap.agents.push(nd(&a, S::Running, "w"));
            snap.agents.push(nd(&b, S::Green, "d"));
            if r > 0 {
                let p = format!("n{:02}a", r - 1);
                snap.edges.push(ed(&p, &a, K::Spawn));
                snap.edges.push(ed(&p, &b, K::DependsOn));
            }
        }
        snap.edges.push(ed("n01a", "n00a", K::Handoff));
        let mut cache = DagTopologyCache::new();
        let cls: Vec<&DagClusterLayout> = cache.update(&snap).dag_clusters.iter().collect();
        let (area, t) = (Rect::new(0, 0, 80, 24), TuiTheme::default());
        let mut buf = Buffer::empty(area);
        let cfg = DagRenderConfig {
            selected_agent: Some("n00a"),
            pan_x: 0,
            pan_y: 0,
            unicode: true,
            glyph_set: AttentionGlyphSet::Symbols,
            is_dimmed: &|_| false,
            attention_of: &|n| Attention::from_agent_status(n.status, false),
        };
        let out = render_dag_viewport(&cls, &cfg, &t, area, &mut buf);
        let vp = out.viewport.expect("vp");
        let want = usize::from(vp.width) * usize::from(vp.height);
        assert!(out.viewport_cells == want && want <= 80 * 24);
        assert!(out.drawn_nodes > 0 && out.drawn_nodes < 20 && out.drawn_edges > 0);
        let txt: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(txt.contains('╭') && txt.contains('╰') && txt.contains('▼'));
        assert!(txt.contains("[CYCLE]") && txt.contains('◐') && txt.contains('✓'));
        let (mut pbuf, cfg2) = (Buffer::empty(area), DagRenderConfig { pan_y: 70, ..cfg });
        let out2 = render_dag_viewport(&cls, &cfg2, &t, area, &mut pbuf);
        assert_eq!(out2.viewport_cells, out.viewport_cells);
        assert!(out2.hits.iter().any(|h| h.agent_id.starts_with("n1")));
    }
}
