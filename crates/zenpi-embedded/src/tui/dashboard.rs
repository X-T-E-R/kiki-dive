//! Headless Agent Dashboard: virtualized 2,000-agent Bento cards grid, calm 5-state
//! summary bar, bounded filter AST, and [`crate::tui::dag`]/[`crate::tui::drawer`] (`ZPT-008`).

use crate::synergy::agent_graph::{
    AgentGraphSnapshot, AgentNodeDto, AgentStatus, DagClusterLayout, MAX_GRAPH_NODES,
    PartitionedAgentGraph, is_infra_host_node_id,
};
use crate::synergy::bento::DashboardFilter;
use crate::synergy::bridge::{
    AgentQueryContext, AgentRegistry, AgentViewQuery, AttentionCounts, QueryValidationError,
};
use crate::synergy::{ConnectionPhase, RemoteHostSummary};
use crate::tui::cells::{ScrollbarMetrics, render_slim_scrollbar};
use crate::tui::chrome::truncate_end_width;
use crate::tui::dag::{
    DagRenderConfig, attention_glyph, contains_point, draw_agent_card, fill_row,
    render_dag_viewport, write_span,
};
use crate::tui::drawer::{render_agent_drawer, split_for_drawer};
use crate::tui::theme::{Attention, AttentionGlyphSet, BadgeKind, TuiTheme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, StatefulWidget, Widget};
use std::collections::{BTreeMap, HashMap, HashSet};
use unicode_width::UnicodeWidthStr;

pub use crate::tui::dag::{DagHitRect, DagRenderOutput, DagTopologyCache, EDGE_LEGEND_KINDS};
pub use crate::tui::drawer::{
    AgentPreview, DashboardEffect, DrawerAction, DrawerApprovalGuardError, PendingApproval,
    build_drawer_effect, try_direct_approve,
};

pub const DASHBOARD_FILTERS: [DashboardFilter; 5] = {
    use DashboardFilter as F;
    [F::All, F::Running, F::Attention, F::Linked, F::Standalone]
};
const FILTER_NAMES: [&str; 5] = ["All", "Running", "Attention", "Linked", "Standalone"];
type DrawCtx<'a> = (Rect, &'a TuiTheme, &'a mut Buffer, &'a mut DashboardHitMap);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DashboardTelemetry {
    pub rss_mib: Option<f64>,
    pub tokens: Option<u64>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DashboardSummary {
    pub attention: AttentionCounts,
    pub filtered: usize,
    pub remote_disconnected: usize,
    pub cards: usize,
    pub dag_clusters: usize,
}
impl DashboardSummary {
    pub fn compute(p: &PartitionedAgentGraph, hosts: &[RemoteHostSummary]) -> Self {
        let mut s = tally(&p.independent_cards, &p.dag_clusters, hosts, |n| {
            Attention::from_agent_status(n.status, !matches!(n.status, AgentStatus::Green))
        });
        s.filtered = s.attention.total;
        s
    }
}
fn tally(
    cards: &[AgentNodeDto],
    cls: &[DagClusterLayout],
    hosts: &[RemoteHostSummary],
    att: impl Fn(&AgentNodeDto) -> Attention,
) -> DashboardSummary {
    let mut s = DashboardSummary::default();
    (s.cards, s.dag_clusters) = (cards.len(), cls.len());
    for h in hosts {
        s.remote_disconnected += usize::from(h.phase != ConnectionPhase::Connected);
    }
    let mut c = [0usize; 5];
    let dag = cls.iter().flat_map(|cl| &cl.nodes).map(|d| &d.agent);
    for n in cards.iter().chain(dag) {
        c[att(n) as usize] += 1;
    }
    let a = &mut s.attention;
    (a.total, a.blocked, a.done_unseen) = (c.iter().sum(), c[0], c[1]);
    (a.working, a.idle_seen, a.unknown) = (c[2], c[3], c[4]);
    s
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DashboardAction {
    #[default]
    None,
    FilterChanged(DashboardFilter),
    SelectionChanged(String),
    DrawerOpened(String),
    DrawerClosed,
    Effect(DashboardEffect),
}
impl DashboardAction {
    pub fn to_effect(&self) -> Option<DashboardEffect> {
        match self {
            Self::Effect(e) => Some(e.clone()),
            _ => None,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardHitTarget {
    FilterChip(DashboardFilter),
    AgentCard(String),
    DagNode(String),
    DrawerAction(DrawerAction),
    DrawerClose,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DashboardHitMap {
    pub items: Vec<(Rect, DashboardHitTarget)>,
    pub drawer_rect: Option<Rect>,
    pub dag_viewport: Option<Rect>,
    pub cards_viewport: Option<Rect>,
}
impl DashboardHitMap {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn hit_test(&self, col: u16, row: u16) -> Option<DashboardHitTarget> {
        use DashboardHitTarget as T;
        let hit = |r: Rect| contains_point(r, col, row);
        let in_dr = self.drawer_rect.is_some_and(hit);
        self.items.iter().rev().find_map(|(r, t)| {
            let ok = matches!(t, T::DrawerClose | T::DrawerAction(_)) || !in_dr;
            (ok && hit(*r)).then(|| t.clone())
        })
    }
    pub fn rect_for_agent(&self, id: &str) -> Option<Rect> {
        use DashboardHitTarget as T;
        self.items.iter().find_map(|(r, t)| {
            matches!(t, T::AgentCard(a) | T::DagNode(a) if a == id).then_some(*r)
        })
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DashboardState {
    snapshot: AgentGraphSnapshot,
    dag_cache: DagTopologyCache,
    cards: Vec<AgentNodeDto>,
    meta: HashMap<String, (bool, u64)>,
    reg: Option<(usize, AttentionCounts, Option<String>)>,
    pub remote_hosts: Vec<RemoteHostSummary>,
    pub telemetry: Option<DashboardTelemetry>,
    pub previews: BTreeMap<String, AgentPreview>,
    pub filter: DashboardFilter,
    selected_agent: Option<String>,
    drawer_open: bool,
    focused_action: DrawerAction,
    scroll: (u16, u16),
    pub card_scroll_row: usize,
    ascii_only: bool,
    pub glyph_set: AttentionGlyphSet,
}
impl DashboardState {
    pub fn new(snap: AgentGraphSnapshot) -> Self {
        let mut s = Self::default();
        s.set_snapshot(snap);
        s
    }
    pub fn snapshot(&self) -> &AgentGraphSnapshot {
        &self.snapshot
    }
    pub const fn dag_layout_recompute_count(&self) -> u64 {
        self.dag_cache.layout_recompute_count()
    }
    pub fn selected_agent(&self) -> Option<&str> {
        self.selected_agent.as_deref()
    }
    pub const fn drawer_open(&self) -> bool {
        self.drawer_open
    }
    pub fn set_remote_hosts(&mut self, h: Vec<RemoteHostSummary>) {
        self.remote_hosts = h;
    }
    pub fn set_unicode(&mut self, u: bool) {
        self.ascii_only = !u;
    }
    pub fn toggle_glyph_set(&mut self) -> AttentionGlyphSet {
        let sym = self.glyph_set == AttentionGlyphSet::Symbols;
        self.glyph_set = [AttentionGlyphSet::Symbols, AttentionGlyphSet::Dots][usize::from(sym)];
        self.glyph_set
    }
    fn att_of(&self, a: &AgentNodeDto) -> Attention {
        let def = !matches!(a.status, AgentStatus::Green);
        Attention::from_agent_status(a.status, self.meta.get(&a.id).map_or(def, |m| m.0))
    }
    pub fn agent_attention(&self, id: &str) -> Attention {
        self.find_agent(id)
            .map_or(Attention::Unknown, |a| self.att_of(a))
    }
    pub fn set_snapshot(&mut self, snap: AgentGraphSnapshot) {
        self.reg = None;
        self.cards = self.dag_cache.update(&snap).independent_cards.clone();
        let m = &mut self.meta;
        m.retain(|id, _| snap.agents.iter().any(|a| a.id == *id));
        for a in &snap.agents {
            let seen = !matches!(a.status, AgentStatus::Green);
            m.entry(a.id.clone()).or_insert((seen, u64::from(!seen)));
        }
        self.snapshot = snap;
        self.ensure_sel();
    }
    pub fn apply_registry(
        &mut self,
        reg: &AgentRegistry,
        q: Option<&AgentViewQuery>,
    ) -> Result<(), QueryValidationError> {
        let (def, ctx) = (AgentViewQuery::default(), AgentQueryContext::default());
        let q = q.unwrap_or(&def);
        let matched = reg.query(q, &ctx)?;
        let (r, ms) = (&self.snapshot.project_root, self.snapshot.generated_ms);
        let p = reg.project_window_with_query(r, ms, q, &ctx, 0, MAX_GRAPH_NODES)?;
        let cls = &self.dag_cache.update(&p.snapshot).dag_clusters;
        let mut dag = HashSet::new();
        for c in cls {
            dag.extend(c.nodes.iter().map(|n| n.agent.id.as_str()));
        }
        let (cards, m) = (&mut self.cards, &mut self.meta);
        cards.clear();
        m.clear();
        for e in matched {
            let id = e.node.id.as_str();
            if !is_infra_host_node_id(id) {
                m.insert(id.into(), (e.is_seen(), e.completion_seq));
                if !dag.contains(id) {
                    cards.push(e.node.clone());
                }
            }
        }
        self.reg = Some((p.filtered_agents, p.global_attention, q.label.clone()));
        self.snapshot = p.snapshot;
        self.ensure_sel();
        Ok(())
    }
    pub fn acknowledge_done(&mut self, id: &str) -> Option<DashboardEffect> {
        (self.agent_attention(id) == Attention::DoneUnseen).then(|| {
            let (seen, seq) = self.meta.entry(id.into()).or_insert((true, 1));
            *seen = true;
            if let Some((_, g, _)) = &mut self.reg {
                (g.done_unseen, g.idle_seen) = (g.done_unseen.saturating_sub(1), g.idle_seen + 1);
            }
            DashboardEffect::AcknowledgeDone {
                agent_id: id.into(),
                completion_seq: *seq,
            }
        })
    }
    pub fn set_filter(&mut self, f: DashboardFilter) {
        (self.filter, self.card_scroll_row) = (f, 0);
        self.ensure_sel();
    }
    pub fn summary(&self) -> DashboardSummary {
        let cls = &self.dag_cache.partitioned().dag_clusters;
        let mut s = tally(&self.cards, cls, &self.remote_hosts, |a| self.att_of(a));
        match &self.reg {
            Some((flt, g, _)) => (s.filtered, s.attention) = (*flt, *g),
            None => s.filtered = self.visible_ids().len(),
        }
        s
    }
    fn ok(&self, n: &AgentNodeDto) -> bool {
        node_ok(n, self.att_of(n), self.filter)
    }
    pub fn visible_cards(&self) -> Vec<&AgentNodeDto> {
        use DashboardFilter as F;
        match self.filter {
            F::Linked => Vec::new(),
            F::Standalone | F::All => self.cards.iter().collect(),
            _ => self.cards.iter().filter(|n| self.ok(n)).collect(),
        }
    }
    pub fn visible_clusters(&self) -> Vec<&DagClusterLayout> {
        use DashboardFilter as F;
        let cls = &self.dag_cache.partitioned().dag_clusters;
        let has = |c: &&DagClusterLayout| c.nodes.iter().any(|n| self.ok(&n.agent));
        match self.filter {
            F::Standalone => Vec::new(),
            F::Linked | F::All => cls.iter().collect(),
            _ => cls.iter().filter(has).collect(),
        }
    }
    pub fn find_agent(&self, id: &str) -> Option<&AgentNodeDto> {
        let cls = &self.dag_cache.partitioned().dag_clusters;
        let dag = cls.iter().flat_map(|c| &c.nodes).map(|n| &n.agent);
        self.cards.iter().chain(dag).find(|a| a.id == id)
    }
    pub fn select_agent(&mut self, id: impl Into<String>) -> bool {
        let t = id.into();
        let ok = self.find_agent(&t).is_some();
        if ok {
            self.selected_agent = Some(t);
        }
        ok
    }
    pub fn open_drawer(&mut self) -> DashboardAction {
        self.ensure_sel();
        let Some(id) = self.selected_agent.clone() else {
            return DashboardAction::None;
        };
        self.drawer_open = true;
        DashboardAction::DrawerOpened(id)
    }
    pub fn close_drawer(&mut self) -> DashboardAction {
        if std::mem::replace(&mut self.drawer_open, false) {
            DashboardAction::DrawerClosed
        } else {
            DashboardAction::None
        }
    }
    pub fn handle_key(&mut self, key: KeyEvent) -> DashboardAction {
        use {DashboardAction as A, KeyCode as K};
        let sh = key.modifiers.contains(KeyModifiers::SHIFT);
        match (self.drawer_open, key.code, sh) {
            (_, K::Down | K::Char('j'), _) => return self.move_sel(1, true),
            (_, K::Up | K::Char('k'), _) => return self.move_sel(-1, true),
            (true, K::Esc | K::Char('q'), _) => return self.close_drawer(),
            (true, K::Tab | K::Right | K::Char('l'), _) => self.step_action(1),
            (true, K::BackTab | K::Left | K::Char('h'), _) => self.step_action(-1),
            (true, K::Char('d'), _) => {
                let s = self.selected_agent.clone();
                return s
                    .and_then(|i| self.acknowledge_done(&i))
                    .map_or(A::None, A::Effect);
            }
            (true, K::Enter, _) => return self.run_drawer(self.focused_action),
            (true, K::Char(c), _) => {
                return DrawerAction::from_hotkey(c).map_or(A::None, |a| self.run_drawer(a));
            }
            (false, K::Right, true) | (false, K::Char('L'), _) => self.pan(4, 0),
            (false, K::Left, true) | (false, K::Char('H'), _) => self.pan(-4, 0),
            (false, K::Char('J'), _) => self.pan(0, 2),
            (false, K::Char('K'), _) => self.pan(0, -2),
            (false, K::Tab | K::Right | K::Char('l'), _) => return self.move_sel(1, true),
            (false, K::BackTab | K::Left | K::Char('h'), _) => return self.move_sel(-1, true),
            (false, K::PageDown, _) => return self.move_sel(12, false),
            (false, K::PageUp, _) => return self.move_sel(-12, false),
            (false, K::End, _) => return self.move_sel(isize::MAX / 2, false),
            (false, K::Home, _) => (self.scroll, self.card_scroll_row) = ((0, 0), 0),
            (false, K::Char('g'), _) => _ = self.toggle_glyph_set(),
            (false, K::Enter, _) => return self.open_drawer(),
            (false, K::Char(c @ '1'..='5'), _) => {
                return self.pick_filter(DASHBOARD_FILTERS[(c as usize) - 49]);
            }
            _ => {}
        }
        A::None
    }
    pub fn handle_mouse(&mut self, m: MouseEvent, hits: &DashboardHitMap) -> DashboardAction {
        use {DashboardAction as A, DashboardHitTarget as T, MouseEventKind as M};
        let on = |r: Option<Rect>| r.is_some_and(|x| contains_point(x, m.column, m.row));
        match m.kind {
            M::Down(MouseButton::Left) => match hits.hit_test(m.column, m.row) {
                Some(T::FilterChip(f)) => return self.pick_filter(f),
                Some(T::AgentCard(id) | T::DagNode(id)) => {
                    if self.selected_agent() == Some(id.as_str()) {
                        return self.open_drawer();
                    }
                    self.selected_agent = Some(id.clone());
                    return A::SelectionChanged(id);
                }
                Some(T::DrawerAction(a)) => return self.run_drawer(a),
                Some(T::DrawerClose) => return self.close_drawer(),
                None => {}
            },
            M::ScrollDown if on(hits.cards_viewport) => self.card_scroll_row += 1,
            M::ScrollUp if on(hits.cards_viewport) => {
                self.card_scroll_row = self.card_scroll_row.saturating_sub(1);
            }
            M::ScrollDown | M::ScrollUp if on(hits.dag_viewport) => {
                self.pan(0, [-2, 2][usize::from(m.kind == M::ScrollDown)])
            }
            M::ScrollRight | M::ScrollLeft if on(hits.dag_viewport) => {
                self.pan([-4, 4][usize::from(m.kind == M::ScrollRight)], 0)
            }
            _ => {}
        }
        A::None
    }
    fn pick_filter(&mut self, f: DashboardFilter) -> DashboardAction {
        self.set_filter(f);
        DashboardAction::FilterChanged(f)
    }
    fn step_action(&mut self, d: isize) {
        self.focused_action = self.focused_action.step(d);
    }
    fn pan(&mut self, dx: i32, dy: i32) {
        self.scroll.0 = (i32::from(self.scroll.0) + dx).clamp(0, 4096) as u16;
        self.scroll.1 = (i32::from(self.scroll.1) + dy).clamp(0, 4096) as u16;
    }
    fn run_drawer(&mut self, act: DrawerAction) -> DashboardAction {
        self.focused_action = act;
        let Some(ag) = self.selected_agent().and_then(|id| self.find_agent(id)) else {
            return DashboardAction::None;
        };
        let pv = self.previews.get(&ag.id);
        DashboardAction::Effect(build_drawer_effect(act, ag, pv, None))
    }
    fn visible_ids(&self) -> Vec<&str> {
        use DashboardFilter as F;
        let st = matches!(self.filter, F::Running | F::Attention);
        let cards = self.visible_cards();
        let mut ids: Vec<_> = cards.iter().map(|a| a.id.as_str()).collect();
        for n in self.visible_clusters().into_iter().flat_map(|c| &c.nodes) {
            if !st || self.ok(&n.agent) {
                ids.push(n.agent.id.as_str());
            }
        }
        ids
    }
    fn move_sel(&mut self, delta: isize, wrap: bool) -> DashboardAction {
        let ids = self.visible_ids();
        if ids.is_empty() {
            self.selected_agent = None;
            return DashboardAction::None;
        }
        let sel = self.selected_agent();
        let cur = sel.and_then(|c| ids.iter().position(|&x| x == c));
        let (len, last) = (ids.len() as isize, (ids.len() - 1) as isize);
        let idx = match (cur, wrap) {
            (Some(i), true) => (i as isize + delta).rem_euclid(len) as usize,
            (Some(i), false) => (i as isize).saturating_add(delta).clamp(0, last) as usize,
            (None, true) => 0,
            (None, false) => delta.clamp(0, last) as usize,
        };
        let id = ids[idx].to_owned();
        self.selected_agent = Some(id.clone());
        DashboardAction::SelectionChanged(id)
    }
    fn ensure_sel(&mut self) {
        let ids = self.visible_ids();
        let sel = self.selected_agent();
        if ids.is_empty() {
            (self.selected_agent, self.drawer_open) = (None, false);
        } else if !sel.is_some_and(|c| ids.contains(&c)) {
            self.selected_agent = Some(ids[0].into());
        }
    }
}

pub struct DashboardWidget<'a> {
    pub state: &'a DashboardState,
    pub theme: &'a TuiTheme,
}
impl<'a> DashboardWidget<'a> {
    pub const fn new(state: &'a DashboardState, theme: &'a TuiTheme) -> Self {
        Self { state, theme }
    }
}
impl StatefulWidget for DashboardWidget<'_> {
    type State = DashboardHitMap;
    fn render(self, area: Rect, buf: &mut Buffer, hits: &mut Self::State) {
        render_dashboard(self.state, self.theme, area, buf, hits);
    }
}

pub fn render_dashboard(
    s: &DashboardState,
    t: &TuiTheme,
    area: Rect,
    buf: &mut Buffer,
    hits: &mut DashboardHitMap,
) {
    use {DashboardFilter as F, DashboardHitTarget as T};
    hits.clear();
    if area.width == 0 || area.height == 0 {
        return;
    }
    Block::default().style(t.canvas_style()).render(area, buf);
    let (uni, mut shown, hdr_h) = (!s.ascii_only, 0usize, area.height.min(2));
    if hdr_h >= area.height {
        render_header(s, 0, (area, t, buf, hits));
        return;
    }
    let body = Rect::new(area.x, area.y + hdr_h, area.width, area.height - hdr_h);
    let open = s.drawer_open && s.selected_agent.is_some() && body.width >= 32 && body.height >= 8;
    let (cv, dr) = if open {
        split_for_drawer(body)
    } else {
        (body, None)
    };
    let (cards, cls) = (s.visible_cards(), s.visible_clusters());
    if cards.is_empty() && cls.is_empty() {
        let msg = format!("No matching agents [{}]", FILTER_NAMES[s.filter as usize]);
        write_span(buf, cv.x + 1, cv.y, cv.right(), &msg, t.dim_style());
    } else {
        let (cr, drg) = split_cards_dag(cv, cards.len(), !cls.is_empty());
        if let Some(r) = cr {
            shown += render_cards(s, &cards, (r, t, buf, hits));
        }
        if let Some(r) = drg {
            let st = matches!(s.filter, F::Running | F::Attention);
            let dim = |n: &AgentNodeDto| st && !s.ok(n);
            let att = |n: &AgentNodeDto| s.att_of(n);
            let cfg = DagRenderConfig {
                selected_agent: s.selected_agent(),
                pan_x: s.scroll.0,
                pan_y: s.scroll.1,
                unicode: uni,
                glyph_set: s.glyph_set,
                is_dimmed: &dim,
                attention_of: &att,
            };
            let out = render_dag_viewport(&cls, &cfg, t, r, buf);
            (hits.dag_viewport, shown) = (out.viewport, shown + out.hits.len());
            for i in out.hits {
                hits.items.push((i.rect, T::DagNode(i.agent_id)));
            }
        }
    }
    let sel = s.selected_agent().and_then(|i| s.find_agent(i));
    if let (Some(dr), Some(ag)) = (dr, sel) {
        let h = ag.host.as_str();
        let f = |x: &&RemoteHostSummary| x.alias == h || x.host == h || x.id == h;
        let conn = s.remote_hosts.iter().find(f).map(|x| x.phase);
        let m = (s.att_of(ag), conn, s.focused_action, uni, s.glyph_set);
        let dh = render_agent_drawer(ag, s.previews.get(&ag.id), m, t, dr, buf);
        hits.drawer_rect = dh.rect;
        hits.items
            .extend(dh.actions.into_iter().map(|(r, a)| (r, T::DrawerAction(a))));
        hits.items.extend(dh.close.map(|c| (c, T::DrawerClose)));
    }
    render_header(s, shown, (area, t, buf, hits));
}

fn split_cards_dag(cv: Rect, n: usize, dag: bool) -> (Option<Rect>, Option<Rect>) {
    match (n == 0, !dag) {
        (false, true) => (Some(cv), None),
        (true, false) => (None, Some(cv)),
        _ => {
            let (ch, c) = ([4, 5][usize::from(cv.height >= 6)], grid_cols(cv.width, n));
            let rows = n.div_ceil(c).min(usize::from(u16::MAX)) as u16;
            let cap = (cv.height * 45 / 100).max(ch + 1);
            let lim = cv.height.saturating_sub(6);
            let gh = (1 + rows.saturating_mul(ch)).min(cap).min(lim);
            let top = Rect::new(cv.x, cv.y, cv.width, gh);
            let bot = Rect::new(cv.x, cv.y + gh, cv.width, cv.height - gh);
            [(None, Some(cv)), (Some(top), Some(bot))][usize::from(gh >= 4)]
        }
    }
}

fn render_header(s: &DashboardState, shown: usize, (a, t, buf, hits): DrawCtx<'_>) {
    use {Attention as At, BadgeKind as B, DashboardHitTarget as T};
    let (sum, r, uni) = (s.summary(), a.right(), !s.ascii_only);
    let (att, tel) = (sum.attention, s.telemetry.unwrap_or_default());
    fill_row(buf, a.x, a.y, a.width, t.rail_style());
    let mut x = write_span(buf, a.x, a.y, r, " AGENTS ", t.badge_style(B::Mode)) + 1;
    let mut p = Vec::new();
    let trunc = att.total > 0 && (shown < att.total || sum.filtered < att.total);
    let (sh, tot) = (fmt_num(shown), fmt_num(att.total));
    p.extend(trunc.then(|| format!("showing {sh} of {tot}")));
    let disc = sum.remote_disconnected;
    p.extend((disc > 0).then(|| format!("ssh:!{disc}")));
    p.extend(tel.rss_mib.map(|m| format!("rss:{m:.1}MiB")));
    p.extend(tel.tokens.map(|k| format!("tok:{k}")));
    let rtxt = p.join(" ");
    let (rw, mut lim) = (rtxt.width() as u16, r);
    if rw > 0 && x + rw + 2 < r {
        write_span(buf, r - rw - 1, a.y, r, &rtxt, t.chip_style());
        lim = r - rw - 2;
    }
    for (k, nm, cnt) in [
        (At::Blocked, "blocked", att.blocked),
        (At::DoneUnseen, "done", att.done_unseen),
        (At::Working, "working", att.working),
        (At::IdleSeen, "idle", att.idle_seen),
    ] {
        if x >= lim {
            break;
        }
        let g = attention_glyph(k, s.glyph_set, uni);
        let st = [t.dim_style(), t.attention_style(k)][usize::from(cnt > 0)];
        x = write_span(buf, x, a.y, lim, &format!("{g}{nm}:{cnt}"), st) + 1;
    }
    if a.height < 2 {
        return;
    }
    let (y1, mut cx) = (a.y + 1, a.x + 1);
    fill_row(buf, a.x, y1, a.width, t.l2_style());
    for (i, f) in DASHBOARD_FILTERS.into_iter().enumerate() {
        let lbl = format!(" {} ", FILTER_NAMES[i]);
        if cx + lbl.width() as u16 > r {
            break;
        }
        let end = write_span(buf, cx, y1, r, &lbl, t.tab_style(s.filter == f, false));
        let fr = Rect::new(cx, y1, end - cx, 1);
        hits.items.push((fr, T::FilterChip(f)));
        cx = end + 1;
    }
    if let Some((_, _, Some(ql))) = &s.reg {
        let chip = format!(" [{ql}] ");
        if cx + chip.width() as u16 <= r {
            cx = write_span(buf, cx, y1, r, &chip, t.badge_style(B::Info));
        }
    }
    let gt = ["dots ", "sym "][usize::from(s.glyph_set == AttentionGlyphSet::Symbols)];
    if cx + (gt.width() as u16) < r {
        write_span(buf, r - gt.width() as u16, y1, r, gt, t.dim_style());
    }
}

fn render_cards(s: &DashboardState, cs: &[&AgentNodeDto], (a, t, buf, hits): DrawCtx<'_>) -> usize {
    use DashboardHitTarget::AgentCard;
    if a.width < 10 || a.height < 4 {
        return 0;
    }
    let grid = Rect::new(a.x, a.y + 1, a.width, a.height - 1);
    hits.cards_viewport = Some(grid);
    let ch = [4, 5][usize::from(grid.height >= 5)].min(grid.height);
    let vr = usize::from((grid.height / ch).max(1));
    let sb = cs.len().div_ceil(grid_cols(grid.width, cs.len())) > vr && grid.width > 12;
    let cw = grid.width - u16::from(sb);
    let (cols, sel) = (grid_cols(cw, cs.len()), s.selected_agent());
    let tr = cs.len().div_ceil(cols);
    let max_sc = tr.saturating_sub(vr);
    let mut start = s.card_scroll_row.min(max_sc);
    if let Some(si) = sel.and_then(|id| cs.iter().position(|c| c.id == id)) {
        let sr = si / cols;
        start = start.clamp(sr.saturating_add(1).saturating_sub(vr), sr);
    }
    let (si, tot) = (start * cols, fmt_num(cs.len()));
    let (ei, gs, uni) = ((si + vr * cols).min(cs.len()), s.glyph_set, !s.ascii_only);
    let hdr = format!(" Standalone ({}..{} of {tot})", si + 1, ei);
    let htxt = truncate_end_width(&hdr, usize::from(a.width), uni);
    let hst = t.pane_title_style(false);
    write_span(buf, a.x, a.y, a.right(), &htxt, hst);
    let card_w = cw.saturating_sub(cols.saturating_sub(1) as u16) / cols as u16;
    if card_w < 10 {
        return 0;
    }
    let mut count = 0;
    for (vi, ag) in cs[si..ei].iter().enumerate() {
        let y = grid.y + (vi / cols) as u16 * ch;
        if y + ch > grid.bottom() {
            break;
        }
        let r = Rect::new(grid.x + (vi % cols) as u16 * (card_w + 1), y, card_w, ch);
        let fl = (sel == Some(ag.id.as_str()), false, uni);
        draw_agent_card(buf, r, ag, s.att_of(ag), fl, gs, t);
        hits.items.push((r, AgentCard(ag.id.clone())));
        count += 1;
    }
    if sb {
        let off = max_sc.saturating_sub(start);
        let m = ScrollbarMetrics::compute(vr, tr, off, grid.height);
        let sr = Rect::new(grid.right() - 1, grid.y, 1, grid.height);
        render_slim_scrollbar(sr, m.as_ref(), !s.drawer_open, t, buf);
    }
    count
}

const fn node_ok(n: &AgentNodeDto, att: Attention, f: DashboardFilter) -> bool {
    use {AgentStatus as S, DashboardFilter as F};
    match f {
        F::All | F::Linked | F::Standalone => true,
        F::Running => matches!(n.status, S::Running),
        F::Attention => {
            n.attention > 0
                || matches!(att, Attention::Blocked | Attention::DoneUnseen)
                || matches!(n.status, S::WaitingApproval | S::Red | S::Disconnected)
        }
    }
}
fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    s.chars().enumerate().fold(String::new(), |mut a, (i, c)| {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            a.push(',');
        }
        a.push(c);
        a
    })
}
fn grid_cols(w: u16, n: usize) -> usize {
    usize::from((w + 1) / 25).max(1).min(n.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::agent_graph::{AGENT_GRAPH_SCHEMA_VERSION, AgentEdgeDto, AgentEdgeKind};
    use crate::synergy::bridge::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    fn nd(id: &str, lbl: &str, st: AgentStatus) -> AgentNodeDto {
        use AgentStatus as S;
        let mut n = AgentNodeDto::default();
        (n.id, n.label, n.status) = (id.into(), lbl.into(), st);
        n.attention = u32::from(matches!(st, S::WaitingApproval | S::Red));
        n.session_ref = Some(format!("sess-{id}"));
        n
    }
    fn draw(s: &DashboardState, t: &TuiTheme, w: u16, h: u16) -> (String, DashboardHitMap) {
        let (a, mut hits) = (Rect::new(0, 0, w, h), DashboardHitMap::default());
        let mut buf = Buffer::empty(a);
        DashboardWidget::new(s, t).render(a, &mut buf, &mut hits);
        (buf.content().iter().map(|c| c.symbol()).collect(), hits)
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    #[test]
    fn virtualized_2000_agent_registry_navigates_filters_and_renders_agent_1999() {
        use AgentStatus as S;
        let mut reg = AgentRegistry::new();
        for i in 0..2_000usize {
            let k = usize::from(i > 0) + usize::from(i > 1) + usize::from(i > 50);
            let st = [S::WaitingApproval, S::Green, S::Running, S::Idle][k];
            let mut n = nd(&format!("agent-{i:04}"), &format!("worker-{i:04}"), st);
            if i == 1_999 {
                n.host = "gpu-tail".into();
            }
            reg.upsert_agent_with_seen("ws-main", n, st == S::Idle);
        }
        let mut q = AgentViewQuery::default();
        q.sort.push(SortSpec {
            field: SortField::AgentId,
            direction: SortDirection::Asc,
        });
        let (mut s, theme) = (DashboardState::default(), TuiTheme::default());
        s.apply_registry(&reg, Some(&q)).unwrap();
        assert_eq!(s.visible_cards().len(), 2_000);
        assert_eq!(s.summary().attention.total, 2_000);
        let (t0, h0) = draw(&s, &theme, 80, 24);
        assert!(t0.contains("showing ") && t0.contains("of 2,000") && h0.items.len() < 40);
        assert!(t0.contains('▕') || t0.contains('▐'));
        let act = s.handle_key(key(KeyCode::End));
        assert_eq!(act, DashboardAction::SelectionChanged("agent-1999".into()));
        let (t1, h1) = draw(&s, &theme, 80, 24);
        assert!(t1.contains("worker-1999") && h1.rect_for_agent("agent-1999").is_some());
        q.label = Some("gpu-tail".into());
        let value = AgentFilterValue::Text("gpu-tail".into());
        q.filter = Some(AgentFilterExpr::Eq {
            field: AgentField::Host,
            value,
        });
        q.sort.clear();
        s.apply_registry(&reg, Some(&q)).unwrap();
        assert_eq!(s.visible_cards().len(), 1);
        assert_eq!(s.selected_agent(), Some("agent-1999"));
        let t2 = draw(&s, &theme, 100, 24).0;
        assert!(t2.contains("[gpu-tail]") && t2.contains("showing 1 of 2,000"));
    }

    #[test]
    fn five_state_attention_ack_done_symbols_ascii_heartbeat_and_effects() {
        use {AgentStatus as S, Attention as At, DashboardEffect as E};
        let (mut e, mut snap) = (AgentEdgeDto::default(), AgentGraphSnapshot::default());
        (e.from, e.to, e.kind) = ("a-blk".into(), "a-wrk".into(), AgentEdgeKind::Spawn);
        snap.schema_version = AGENT_GRAPH_SCHEMA_VERSION;
        for (id, st) in [
            ("a-done", S::Green),
            ("a-idle", S::Idle),
            ("a-blk", S::WaitingApproval),
            ("a-wrk", S::Running),
        ] {
            snap.agents.push(nd(id, id, st));
        }
        snap.edges.push(e);
        let mut s = DashboardState::new(snap.clone());
        let (mut pv, mut ap) = (AgentPreview::default(), PendingApproval::default());
        (ap.request_id, ap.preview_hash, ap.stale_preview) = ("r1".into(), "abc012".into(), true);
        pv.pending_approval = Some(ap);
        s.previews.insert("a-blk".into(), pv);
        let got = ["a-done", "a-idle", "a-blk", "a-wrk"].map(|i| s.agent_attention(i));
        let exp = [At::DoneUnseen, At::IdleSeen, At::Blocked, At::Working];
        assert_eq!(got, exp);
        let t = TuiTheme::default();
        assert!(draw(&s, &t, 120, 30).0.contains('●') && s.dag_layout_recompute_count() == 1);
        s.handle_key(key(KeyCode::Char('g')));
        let stxt = draw(&s, &t, 120, 30).0;
        assert!(['✓', '×', '◐', '○'].into_iter().all(|c| stxt.contains(c)));
        s.select_agent("a-done");
        s.open_drawer();
        let eff = s.handle_key(key(KeyCode::Char('d'))).to_effect();
        assert!(
            matches!(eff, Some(E::AcknowledgeDone { ref agent_id, completion_seq: 1 }) if agent_id == "a-done")
        );
        assert_eq!(s.agent_attention("a-done"), At::IdleSeen);
        s.select_agent("a-blk");
        let ae = s.handle_key(key(KeyCode::Char('y'))).to_effect();
        let stale = matches!(ae, Some(E::OpenApprovalInspector { stale: true, .. }));
        assert!(stale);
        (snap.agents[3].heartbeat_ms, snap.agents[3].summary) = (500, "still running".into());
        s.set_snapshot(snap);
        assert_eq!(s.dag_layout_recompute_count(), 1);
        s.set_unicode(false);
        let mono = TuiTheme::new(ThemeMode::Dark, ColorDepth::Mono);
        let at = draw(&s, &mono, 120, 30).0;
        assert!(at.contains('+') && at.contains("-->"));
        let uni_chars = ['╭', '╰', '┏', '▼', '●', '✓', '◐', '×'];
        assert!(!uni_chars.iter().any(|&c| at.contains(c)));
    }
}
