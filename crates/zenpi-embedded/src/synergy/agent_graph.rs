//! Project agent-relation graph ingestion & deterministic Sugiyama layered DAG solver.
//!
//! Mirrors `zenterm-view-api::synergy` and `zenterm-layout::agent_graph` 1:1 so
//! `AgentGraphSnapshot` v1 JSON payloads and partitioned layouts match byte-for-byte.
//!
//! Pure computation + bounded read-only file discovery; zero UI or transport deps.
//!
//! Visual partition contract:
//! * Isolated agents (`deg == 0`, no incident edges) -> `independent_cards`.
//! * Connected components (`|V| >= 2`) -> `dag_clusters`, laid out by iterative
//!   cycle-safe longest-path layering + 4-sweep barycenter crossing reduction +
//!   deterministic `(x, y)` coordinates and orthogonal polyline waypoints.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::dag::{DagMessage, DagNode};

/// Schema version for [`AgentGraphSnapshot`].
pub const AGENT_GRAPH_SCHEMA_VERSION: u32 = 1;
/// Maximum JSON document size read from `.zenpi/dag.json` or `blueprints/stack_ir.json`.
pub const MAX_AGENT_GRAPH_BYTES: usize = 1024 * 1024;
/// Maximum nodes retained in a merged or partitioned graph snapshot.
pub const MAX_GRAPH_NODES: usize = 1024;
/// Maximum edges retained in a merged or partitioned graph snapshot.
pub const MAX_GRAPH_EDGES: usize = 4096;
/// Node-ID prefix used for infrastructural remote-host anchor nodes.
pub const INFRA_HOST_NODE_PREFIX: &str = "ssh-host:";

/// Canonical logical geometry constants for layered DAG rendering.
pub const DAG_CARD_W: f32 = 220.0;
pub const DAG_CARD_H: f32 = 74.0;
pub const DAG_NODE_GAP_X: f32 = 28.0;
pub const DAG_RANK_GAP_Y: f32 = 54.0;
pub const DAG_CLUSTER_PAD: f32 = 16.0;

/// Producer classification of an agent node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    ZenpiHeadless,
    #[default]
    ZentermJob,
    Claude,
    Codex,
    Shell,
}

impl AgentKind {
    /// Wire-format snake_case label matching serde serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ZenpiHeadless => "zenpi_headless",
            Self::ZentermJob => "zenterm_job",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Shell => "shell",
        }
    }
}

/// How the agent is currently attached or executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeMode {
    #[default]
    Headless,
    AttachedPty,
    RemoteSsh,
}

/// Live operational status of an agent node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Running,
    #[default]
    Idle,
    WaitingApproval,
    Green,
    Red,
    Disconnected,
}

impl AgentStatus {
    /// Display priority for sorting cards (lower rank means higher urgency).
    pub const fn urgency_rank(self) -> u8 {
        match self {
            Self::WaitingApproval => 0,
            Self::Red => 1,
            Self::Disconnected => 2,
            Self::Running => 3,
            Self::Idle => 4,
            Self::Green => 5,
        }
    }

    /// Short status label shared by CLI and dashboards.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::WaitingApproval => "waiting_approval",
            Self::Green => "green",
            Self::Red => "red",
            Self::Disconnected => "disconnected",
        }
    }
}

/// Semantic kind of a directed edge in [`AgentGraphSnapshot`].
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentEdgeKind {
    #[default]
    Spawn,
    DependsOn,
    Handoff,
    WorktreeOf,
    SharedGoal,
}

impl AgentEdgeKind {
    /// Short label used in DAG edge tags.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::DependsOn => "depends_on",
            Self::Handoff => "handoff",
            Self::WorktreeOf => "worktree_of",
            Self::SharedGoal => "shared_goal",
        }
    }
}

/// One node in [`AgentGraphSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNodeDto {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub kind: AgentKind,
    #[serde(default)]
    pub runtime_mode: AgentRuntimeMode,
    #[serde(default = "default_local")]
    pub host: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default = "default_main")]
    pub worktree: String,
    #[serde(default)]
    pub status: AgentStatus,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub attention: u32,
    #[serde(default)]
    pub heartbeat_ms: u64,
    #[serde(default)]
    pub session_ref: Option<String>,
    #[serde(default)]
    pub block_id: Option<String>,
}

fn default_local() -> String {
    "local".to_owned()
}

fn default_main() -> String {
    "main".to_owned()
}

/// One directed edge in [`AgentGraphSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEdgeDto {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub kind: AgentEdgeKind,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub pending_messages: u32,
}

/// Cross-project agent relation snapshot (`schema_version = 1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentGraphSnapshot {
    pub schema_version: u32,
    #[serde(default)]
    pub project_root: String,
    #[serde(default)]
    pub generated_ms: u64,
    #[serde(default)]
    pub agents: Vec<AgentNodeDto>,
    #[serde(default)]
    pub edges: Vec<AgentEdgeDto>,
}

impl Default for AgentGraphSnapshot {
    fn default() -> Self {
        Self {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            project_root: String::new(),
            generated_ms: 0,
            agents: Vec::new(),
            edges: Vec::new(),
        }
    }
}

/// Errors when encoding or decoding graph snapshots fail-closed.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AgentGraphError {
    #[error("agent graph exceeds max size ({len} > {max} bytes)")]
    Oversize { len: usize, max: usize },
    #[error("unsupported agent graph schema_version {found} (expected {expected})")]
    SchemaVersion { found: u32, expected: u32 },
    #[error("agent graph JSON error: {0}")]
    Json(String),
}

/// Positioned node inside a connected DAG cluster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DagNodeLayout {
    pub agent: AgentNodeDto,
    pub rank: usize,
    pub order: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Positioned directed edge inside a connected DAG cluster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DagEdgeLayout {
    pub edge: AgentEdgeDto,
    /// `true` when the edge breaks a cycle and routes upward/sideways.
    pub is_back_edge: bool,
    /// Polyline waypoints from source anchor to target anchor.
    pub points: Vec<(f32, f32)>,
}

/// One connected component (`|V| >= 2`) laid out via Sugiyama layering.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DagClusterLayout {
    pub cluster_id: String,
    pub nodes: Vec<DagNodeLayout>,
    pub edges: Vec<DagEdgeLayout>,
    pub width: f32,
    pub height: f32,
    pub ranks: usize,
    pub has_cycle: bool,
}

/// Partitioned topology ready for dashboards, CLI, or TUI renderers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartitionedAgentGraph {
    pub project_root: String,
    pub generated_ms: u64,
    /// Isolated nodes (`deg == 0`) rendered as standalone Bento cards.
    pub independent_cards: Vec<AgentNodeDto>,
    /// Connected components (`|V| >= 2`) rendered as layered DAGs.
    pub dag_clusters: Vec<DagClusterLayout>,
}

/// Options controlling how [`partition_agent_graph_with_options`] separates
/// infrastructural host-membership edges from logical agent-relation clusters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartitionOptions {
    /// When `true`, exclude host-membership edges incident to `ssh-host:*`
    /// infrastructure nodes so unrelated agents on the same host stay in
    /// `independent_cards` instead of collapsing into one DAG cluster.
    pub separate_host_membership: bool,
    /// When `true`, omit `ssh-host:*` infrastructure anchor nodes from the
    /// partitioned agent cards/clusters (their host identity remains on each
    /// agent's `host` field).
    pub exclude_infra_host_nodes: bool,
    /// Optional allowlist of edge kinds participating in DAG clustering.
    /// `None` keeps all five [`AgentEdgeKind`] variants.
    pub include_edge_kinds: Option<BTreeSet<AgentEdgeKind>>,
}

impl PartitionOptions {
    /// Preset separating purely infrastructural host-membership nodes/edges
    /// from logical agent-relation DAG clusters.
    pub fn logical_only() -> Self {
        Self {
            separate_host_membership: true,
            exclude_infra_host_nodes: true,
            include_edge_kinds: None,
        }
    }
}

/// Returns `true` if `id` is an infrastructural host anchor (`ssh-host:*`).
pub fn is_infra_host_node_id(id: &str) -> bool {
    id.starts_with(INFRA_HOST_NODE_PREFIX)
}

/// Returns `true` if `edge` connects an infrastructural host anchor to an agent.
pub fn is_host_membership_edge(edge: &AgentEdgeDto) -> bool {
    is_infra_host_node_id(&edge.from) || is_infra_host_node_id(&edge.to)
}

/// Produce a filtered [`AgentGraphSnapshot`] v1 containing only logical agent
/// nodes and logical agent-to-agent relation edges (dropping `ssh-host:*`
/// infrastructure anchors and host-membership edges).
pub fn filter_logical_agent_graph(snapshot: &AgentGraphSnapshot) -> AgentGraphSnapshot {
    let agents: Vec<AgentNodeDto> = snapshot
        .agents
        .iter()
        .filter(|node| !is_infra_host_node_id(&node.id))
        .cloned()
        .collect();
    let edges: Vec<AgentEdgeDto> = snapshot
        .edges
        .iter()
        .filter(|edge| !is_host_membership_edge(edge))
        .cloned()
        .collect();
    AgentGraphSnapshot {
        schema_version: snapshot.schema_version,
        project_root: snapshot.project_root.clone(),
        generated_ms: snapshot.generated_ms,
        agents,
        edges,
    }
}

/// Project a bounded [`AgentGraphSnapshot`] v1 window from a host [`AgentRegistry`].
pub fn from_registry_window(
    registry: &crate::synergy::bridge::AgentRegistry,
    project_root: &str,
    generated_ms: u64,
    offset: usize,
    limit: usize,
) -> crate::synergy::bridge::AgentWindowProjection {
    registry.project_window(project_root, generated_ms, offset, limit)
}

/// Project a bounded filtered/sorted [`AgentGraphSnapshot`] v1 window from a
/// host [`AgentRegistry`].
pub fn from_registry_query(
    registry: &crate::synergy::bridge::AgentRegistry,
    project_root: &str,
    generated_ms: u64,
    query: &crate::synergy::bridge::AgentViewQuery,
    context: &crate::synergy::bridge::AgentQueryContext,
    offset: usize,
    limit: usize,
) -> Result<
    crate::synergy::bridge::AgentWindowProjection,
    crate::synergy::bridge::QueryValidationError,
> {
    registry.project_window_with_query(project_root, generated_ms, query, context, offset, limit)
}

/// Partition `snapshot` into standalone cards vs deterministic layered Sugiyama DAG clusters.
pub fn partition_agent_graph(snapshot: &AgentGraphSnapshot) -> PartitionedAgentGraph {
    partition_agent_graph_with_options(snapshot, &PartitionOptions::default())
}

/// Partition `snapshot` into standalone cards vs deterministic layered Sugiyama
/// DAG clusters according to `options`.
pub fn partition_agent_graph_with_options(
    snapshot: &AgentGraphSnapshot,
    options: &PartitionOptions,
) -> PartitionedAgentGraph {
    let mut node_map: BTreeMap<&str, &AgentNodeDto> = BTreeMap::new();
    for a in snapshot.agents.iter().take(MAX_GRAPH_NODES) {
        if a.id.is_empty() {
            continue;
        }
        if options.exclude_infra_host_nodes && is_infra_host_node_id(&a.id) {
            continue;
        }
        node_map.entry(a.id.as_str()).or_insert(a);
    }

    // Deduplicate valid edges whose endpoints both exist and drop self-loops for clustering.
    let mut seen_edges = BTreeSet::new();
    let mut edges: Vec<&AgentEdgeDto> = Vec::new();
    let mut undir: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for id in node_map.keys() {
        undir.entry(*id).or_default();
    }
    for e in snapshot.edges.iter().take(MAX_GRAPH_EDGES) {
        if options.separate_host_membership && is_host_membership_edge(e) {
            continue;
        }
        if let Some(allowed) = &options.include_edge_kinds
            && !allowed.contains(&e.kind)
        {
            continue;
        }
        if e.from == e.to
            || !node_map.contains_key(e.from.as_str())
            || !node_map.contains_key(e.to.as_str())
        {
            continue;
        }
        let key = (e.from.as_str(), e.to.as_str(), e.kind);
        if seen_edges.insert(key) {
            edges.push(e);
            undir
                .entry(e.from.as_str())
                .or_default()
                .insert(e.to.as_str());
            undir
                .entry(e.to.as_str())
                .or_default()
                .insert(e.from.as_str());
        }
    }

    // Find connected components deterministically.
    let mut visited = BTreeSet::new();
    let mut independent_cards = Vec::new();
    let mut dag_clusters = Vec::new();

    for &start in node_map.keys() {
        if !visited.insert(start) {
            continue;
        }
        let mut comp = vec![start];
        let mut q = VecDeque::from([start]);
        while let Some(u) = q.pop_front() {
            if let Some(nbrs) = undir.get(u) {
                for &v in nbrs {
                    if visited.insert(v) {
                        comp.push(v);
                        q.push_back(v);
                    }
                }
            }
        }
        comp.sort_unstable();
        if comp.len() == 1 {
            independent_cards.push(node_map[comp[0]].clone());
        } else {
            let comp_set: BTreeSet<&str> = comp.iter().copied().collect();
            let comp_edges: Vec<&AgentEdgeDto> = edges
                .iter()
                .copied()
                .filter(|e| comp_set.contains(e.from.as_str()) && comp_set.contains(e.to.as_str()))
                .collect();
            dag_clusters.push(layout_sugiyama_cluster(&comp, &node_map, &comp_edges));
        }
    }

    // Sort standalone cards: attention desc, urgency rank asc, label, id.
    independent_cards.sort_by(|a, b| {
        b.attention
            .cmp(&a.attention)
            .then_with(|| a.status.urgency_rank().cmp(&b.status.urgency_rank()))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    dag_clusters.sort_by(|a, b| a.cluster_id.cmp(&b.cluster_id));

    PartitionedAgentGraph {
        project_root: snapshot.project_root.clone(),
        generated_ms: snapshot.generated_ms,
        independent_cards,
        dag_clusters,
    }
}

/// Deterministic cycle-safe Sugiyama layered layout for one connected component.
fn layout_sugiyama_cluster(
    comp: &[&str],
    node_map: &BTreeMap<&str, &AgentNodeDto>,
    comp_edges: &[&AgentEdgeDto],
) -> DagClusterLayout {
    let mut adj: BTreeMap<&str, Vec<&str>> = comp.iter().map(|&id| (id, Vec::new())).collect();
    let mut indeg: BTreeMap<&str, usize> = comp.iter().map(|&id| (id, 0)).collect();
    for e in comp_edges {
        adj.entry(e.from.as_str()).or_default().push(e.to.as_str());
        *indeg.entry(e.to.as_str()).or_default() += 1;
    }
    for nbrs in adj.values_mut() {
        nbrs.sort_unstable();
        nbrs.dedup();
    }

    // Kahn topological ordering with cycle-breaking fallback (pick lowest-id unplaced node).
    let mut topo: Vec<&str> = Vec::with_capacity(comp.len());
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut indeg_work = indeg.clone();
    while topo.len() < comp.len() {
        let next = comp
            .iter()
            .copied()
            .find(|id| !placed.contains(id) && indeg_work.get(id).copied().unwrap_or(0) == 0)
            .or_else(|| comp.iter().copied().find(|id| !placed.contains(id)));
        let Some(u) = next else { break };
        placed.insert(u);
        topo.push(u);
        for &v in adj.get(u).map(Vec::as_slice).unwrap_or(&[]) {
            if let Some(d) = indeg_work.get_mut(v) {
                *d = d.saturating_sub(1);
            }
        }
    }

    let topo_idx: BTreeMap<&str, usize> = topo.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let mut has_cycle = false;
    let mut fwd_adj: BTreeMap<&str, Vec<&str>> = comp.iter().map(|&id| (id, Vec::new())).collect();
    let mut fwd_rev: BTreeMap<&str, Vec<&str>> = comp.iter().map(|&id| (id, Vec::new())).collect();
    let mut back_edges: BTreeSet<(&str, &str)> = BTreeSet::new();

    for e in comp_edges {
        let u = e.from.as_str();
        let v = e.to.as_str();
        if topo_idx[u] >= topo_idx[v] {
            has_cycle = true;
            back_edges.insert((u, v));
        } else {
            fwd_adj.entry(u).or_default().push(v);
            fwd_rev.entry(v).or_default().push(u);
        }
    }

    // Longest-path rank assignment along the acyclic forward subgraph.
    let mut rank_of: BTreeMap<&str, usize> = comp.iter().map(|&id| (id, 0)).collect();
    for &u in &topo {
        let ru = rank_of[u];
        for &v in fwd_adj.get(u).map(Vec::as_slice).unwrap_or(&[]) {
            let rv = rank_of.entry(v).or_insert(0);
            if ru + 1 > *rv {
                *rv = ru + 1;
            }
        }
    }
    let max_rank = rank_of.values().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<&str>> = vec![Vec::new(); max_rank + 1];
    for &id in comp {
        layers[rank_of[id]].push(id);
    }
    for layer in &mut layers {
        layer.sort_unstable();
    }

    // Barycenter crossing minimization (4 alternating sweeps).
    for sweep in 0..4 {
        if sweep % 2 == 0 {
            for r in 1..layers.len() {
                let prev_pos: BTreeMap<&str, usize> = layers[r - 1]
                    .iter()
                    .enumerate()
                    .map(|(i, &id)| (id, i))
                    .collect();
                layers[r].sort_by(|a, b| {
                    let ba =
                        barycenter(fwd_rev.get(a).map(Vec::as_slice).unwrap_or(&[]), &prev_pos);
                    let bb =
                        barycenter(fwd_rev.get(b).map(Vec::as_slice).unwrap_or(&[]), &prev_pos);
                    ba.total_cmp(&bb).then_with(|| a.cmp(b))
                });
            }
        } else {
            for r in (0..layers.len().saturating_sub(1)).rev() {
                let next_pos: BTreeMap<&str, usize> = layers[r + 1]
                    .iter()
                    .enumerate()
                    .map(|(i, &id)| (id, i))
                    .collect();
                layers[r].sort_by(|a, b| {
                    let ba =
                        barycenter(fwd_adj.get(a).map(Vec::as_slice).unwrap_or(&[]), &next_pos);
                    let bb =
                        barycenter(fwd_adj.get(b).map(Vec::as_slice).unwrap_or(&[]), &next_pos);
                    ba.total_cmp(&bb).then_with(|| a.cmp(b))
                });
            }
        }
    }

    let max_cols = layers.iter().map(Vec::len).max().unwrap_or(1);
    let width = DAG_CLUSTER_PAD * 2.0
        + max_cols as f32 * DAG_CARD_W
        + max_cols.saturating_sub(1) as f32 * DAG_NODE_GAP_X;
    let height = DAG_CLUSTER_PAD * 2.0
        + layers.len() as f32 * DAG_CARD_H
        + layers.len().saturating_sub(1) as f32 * DAG_RANK_GAP_Y;

    let mut nodes = Vec::with_capacity(comp.len());
    let mut node_rect: BTreeMap<&str, (f32, f32)> = BTreeMap::new();
    for (r, layer) in layers.iter().enumerate() {
        let row_w =
            layer.len() as f32 * DAG_CARD_W + layer.len().saturating_sub(1) as f32 * DAG_NODE_GAP_X;
        let x0 = (width - row_w) * 0.5;
        let y = DAG_CLUSTER_PAD + r as f32 * (DAG_CARD_H + DAG_RANK_GAP_Y);
        for (ord, &id) in layer.iter().enumerate() {
            let x = x0 + ord as f32 * (DAG_CARD_W + DAG_NODE_GAP_X);
            node_rect.insert(id, (x, y));
            nodes.push(DagNodeLayout {
                agent: node_map[id].clone(),
                rank: r,
                order: ord,
                x,
                y,
                w: DAG_CARD_W,
                h: DAG_CARD_H,
            });
        }
    }

    let mut edges = Vec::with_capacity(comp_edges.len());
    for e in comp_edges {
        let (sx, sy) = node_rect[e.from.as_str()];
        let (tx, ty) = node_rect[e.to.as_str()];
        let is_back_edge = back_edges.contains(&(e.from.as_str(), e.to.as_str()));
        let points = if is_back_edge {
            let gutter_x = (sx.max(tx) + DAG_CARD_W + 18.0).min(width - 4.0);
            vec![
                (sx + DAG_CARD_W, sy + DAG_CARD_H * 0.5),
                (gutter_x, sy + DAG_CARD_H * 0.5),
                (gutter_x, ty + DAG_CARD_H * 0.5),
                (tx + DAG_CARD_W, ty + DAG_CARD_H * 0.5),
            ]
        } else {
            let p0 = (sx + DAG_CARD_W * 0.5, sy + DAG_CARD_H);
            let p3 = (tx + DAG_CARD_W * 0.5, ty);
            let mid_y = (p0.1 + p3.1) * 0.5;
            vec![p0, (p0.0, mid_y), (p3.0, mid_y), p3]
        };
        edges.push(DagEdgeLayout {
            edge: (*e).clone(),
            is_back_edge,
            points,
        });
    }

    DagClusterLayout {
        cluster_id: comp[0].to_owned(),
        nodes,
        edges,
        width,
        height,
        ranks: layers.len(),
        has_cycle,
    }
}

fn barycenter(neighbors: &[&str], pos: &BTreeMap<&str, usize>) -> f32 {
    let mut sum = 0.0_f32;
    let mut count = 0usize;
    for n in neighbors {
        if let Some(&p) = pos.get(n) {
            sum += p as f32;
            count += 1;
        }
    }
    if count == 0 {
        f32::MAX
    } else {
        sum / count as f32
    }
}

/// Fail-closed decode of an [`AgentGraphSnapshot`] v1 document.
pub fn parse_agent_graph_bytes(bytes: &[u8]) -> Result<AgentGraphSnapshot, AgentGraphError> {
    if bytes.len() > MAX_AGENT_GRAPH_BYTES {
        return Err(AgentGraphError::Oversize {
            len: bytes.len(),
            max: MAX_AGENT_GRAPH_BYTES,
        });
    }
    let snap: AgentGraphSnapshot =
        serde_json::from_slice(bytes).map_err(|e| AgentGraphError::Json(e.to_string()))?;
    if snap.schema_version != AGENT_GRAPH_SCHEMA_VERSION {
        return Err(AgentGraphError::SchemaVersion {
            found: snap.schema_version,
            expected: AGENT_GRAPH_SCHEMA_VERSION,
        });
    }
    Ok(snap)
}

/// Bounded fail-closed encode of an [`AgentGraphSnapshot`] v1 document.
pub fn to_json_bytes(snapshot: &AgentGraphSnapshot) -> Result<Vec<u8>, AgentGraphError> {
    if snapshot.schema_version != AGENT_GRAPH_SCHEMA_VERSION {
        return Err(AgentGraphError::SchemaVersion {
            found: snapshot.schema_version,
            expected: AGENT_GRAPH_SCHEMA_VERSION,
        });
    }
    let bytes = serde_json::to_vec(snapshot).map_err(|e| AgentGraphError::Json(e.to_string()))?;
    if bytes.len() > MAX_AGENT_GRAPH_BYTES {
        return Err(AgentGraphError::Oversize {
            len: bytes.len(),
            max: MAX_AGENT_GRAPH_BYTES,
        });
    }
    Ok(bytes)
}

/// Build an [`AgentGraphSnapshot`] v1 from live `DagStore` nodes and messages.
pub fn from_dag_store(
    nodes: &[DagNode],
    messages: &[DagMessage],
    project_root: &str,
    generated_ms: u64,
) -> AgentGraphSnapshot {
    let mut ordered: BTreeMap<&str, &DagNode> = BTreeMap::new();
    for node in nodes {
        if !node.id.is_empty() {
            ordered.entry(node.id.as_str()).or_insert(node);
        }
    }

    let mut agents = Vec::with_capacity(ordered.len().min(MAX_GRAPH_NODES));
    let mut edges = Vec::new();
    let mut seen_spawn = BTreeSet::new();

    for (&id, n) in ordered.iter().take(MAX_GRAPH_NODES) {
        let status = match n.status.as_str() {
            "green" => AgentStatus::Green,
            "red" => AgentStatus::Red,
            "waiting_approval" => AgentStatus::WaitingApproval,
            "disconnected" => AgentStatus::Disconnected,
            _ if n.worker.is_some() => AgentStatus::Running,
            _ => AgentStatus::Idle,
        };
        agents.push(AgentNodeDto {
            id: id.to_owned(),
            label: n.worker.clone().unwrap_or_else(|| id.to_owned()),
            kind: AgentKind::ZenpiHeadless,
            runtime_mode: AgentRuntimeMode::Headless,
            host: default_local(),
            cwd: project_root.to_owned(),
            worktree: default_main(),
            status,
            summary: n.summary.clone().unwrap_or_default(),
            attention: u32::from(matches!(
                status,
                AgentStatus::Red | AgentStatus::WaitingApproval
            )),
            heartbeat_ms: n.worker_heartbeat_ms,
            session_ref: n.worker.clone(),
            block_id: None,
        });
        if let Some(parent) = &n.parent
            && !parent.is_empty()
            && edges.len() < MAX_GRAPH_EDGES
            && seen_spawn.insert((parent.clone(), id.to_owned()))
        {
            edges.push(AgentEdgeDto {
                from: parent.clone(),
                to: id.to_owned(),
                kind: AgentEdgeKind::Spawn,
                label: String::new(),
                pending_messages: 0,
            });
        }
        for child in &n.children {
            if edges.len() >= MAX_GRAPH_EDGES {
                break;
            }
            if !child.is_empty() && seen_spawn.insert((id.to_owned(), child.clone())) {
                edges.push(AgentEdgeDto {
                    from: id.to_owned(),
                    to: child.clone(),
                    kind: AgentEdgeKind::Spawn,
                    label: String::new(),
                    pending_messages: 0,
                });
            }
        }
    }

    let mut handoff_counts: BTreeMap<(String, String), u32> = BTreeMap::new();
    for m in messages {
        if m.from.is_empty() || m.to.is_empty() || m.from == m.to {
            continue;
        }
        let pending = u32::from(m.claimed_by.is_none());
        let entry = handoff_counts
            .entry((m.from.clone(), m.to.clone()))
            .or_insert(0);
        *entry = entry.saturating_add(pending);
    }
    for ((from, to), pending) in handoff_counts {
        if edges.len() >= MAX_GRAPH_EDGES {
            break;
        }
        edges.push(AgentEdgeDto {
            from,
            to,
            kind: AgentEdgeKind::Handoff,
            label: if pending > 0 {
                format!("{pending} msg")
            } else {
                String::new()
            },
            pending_messages: pending,
        });
    }

    AgentGraphSnapshot {
        schema_version: AGENT_GRAPH_SCHEMA_VERSION,
        project_root: project_root.to_owned(),
        generated_ms,
        agents,
        edges,
    }
}

#[derive(Deserialize)]
struct RawZenpiDagStore {
    #[serde(default)]
    nodes: BTreeMap<String, RawZenpiDagNode>,
    #[serde(default)]
    messages: Vec<RawZenpiDagMessage>,
}

#[derive(Deserialize)]
struct RawZenpiDagNode {
    #[serde(default)]
    id: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    children: Vec<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    worker: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    worker_heartbeat_ms: u64,
}

#[derive(Deserialize)]
struct RawZenpiDagMessage {
    from: String,
    to: String,
    #[serde(default)]
    claimed_by: Option<String>,
}

/// Read-only ingest of `<project>/.zenpi/dag.json` into [`AgentGraphSnapshot`] v1.
pub fn ingest_zenpi_dag_json(
    bytes: &[u8],
    project_root: &str,
) -> Result<AgentGraphSnapshot, AgentGraphError> {
    if bytes.len() > MAX_AGENT_GRAPH_BYTES {
        return Err(AgentGraphError::Oversize {
            len: bytes.len(),
            max: MAX_AGENT_GRAPH_BYTES,
        });
    }
    let raw: RawZenpiDagStore =
        serde_json::from_slice(bytes).map_err(|e| AgentGraphError::Json(e.to_string()))?;
    let nodes: Vec<DagNode> = raw
        .nodes
        .into_iter()
        .take(MAX_GRAPH_NODES)
        .map(|(key, n)| DagNode {
            id: if n.id.is_empty() { key } else { n.id },
            parent: n.parent,
            children: n.children,
            status: n.status,
            worker: n.worker,
            summary: n.summary,
            updated_ms: 0,
            worker_heartbeat_ms: n.worker_heartbeat_ms,
        })
        .collect();
    let messages: Vec<DagMessage> = raw
        .messages
        .into_iter()
        .map(|m| DagMessage {
            id: 0,
            from: m.from,
            to: m.to,
            body: String::new(),
            ts_ms: 0,
            claimed_by: m.claimed_by,
            claimed_ms: 0,
        })
        .collect();
    Ok(from_dag_store(&nodes, &messages, project_root, 0))
}

#[derive(Deserialize)]
struct RawStackIr {
    #[serde(default)]
    nodes: Vec<RawStackIrNode>,
    #[serde(default)]
    edges: Vec<RawStackIrEdge>,
}

#[derive(Deserialize)]
struct RawStackIrNode {
    blueprint_id: String,
    item_id: String,
    #[serde(default)]
    state: String,
}

#[derive(Deserialize)]
struct RawStackIrEdge {
    from: String,
    to: String,
}

/// Read-only ingest of `b3ehive` `blueprints/stack_ir.json` `depends_on` edges for active items.
pub fn ingest_stack_ir_edges(
    bytes: &[u8],
    known_agent_ids: &BTreeSet<String>,
) -> Result<Vec<AgentEdgeDto>, AgentGraphError> {
    if bytes.len() > MAX_AGENT_GRAPH_BYTES {
        return Err(AgentGraphError::Oversize {
            len: bytes.len(),
            max: MAX_AGENT_GRAPH_BYTES,
        });
    }
    let ir: RawStackIr =
        serde_json::from_slice(bytes).map_err(|e| AgentGraphError::Json(e.to_string()))?;
    let mut item_to_key: BTreeMap<String, String> = BTreeMap::new();
    for n in ir.nodes {
        let fq = format!("{}#{}", n.blueprint_id, n.item_id);
        if known_agent_ids.contains(&fq) {
            item_to_key.insert(fq.clone(), fq);
        } else if known_agent_ids.contains(&n.item_id) {
            item_to_key.insert(fq, n.item_id);
        } else if n.state == "submitted" && known_agent_ids.contains(&n.blueprint_id) {
            item_to_key.insert(fq, n.blueprint_id);
        }
    }
    let mut out = Vec::new();
    for e in ir.edges {
        if out.len() >= MAX_GRAPH_EDGES {
            break;
        }
        if let (Some(u), Some(v)) = (item_to_key.get(&e.from), item_to_key.get(&e.to))
            && u != v
        {
            out.push(AgentEdgeDto {
                from: u.clone(),
                to: v.clone(),
                kind: AgentEdgeKind::DependsOn,
                label: e.to.split('#').next_back().unwrap_or_default().to_owned(),
                pending_messages: 0,
            });
        }
    }
    Ok(out)
}

/// Merge multiple [`AgentGraphSnapshot`] sources deterministically, deduping nodes and edges.
pub fn merge_agent_snapshots(
    project_root: &str,
    generated_ms: u64,
    sources: &[AgentGraphSnapshot],
) -> AgentGraphSnapshot {
    let mut agents: BTreeMap<String, AgentNodeDto> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String, AgentEdgeKind), AgentEdgeDto> = BTreeMap::new();

    for src in sources {
        for a in &src.agents {
            if agents.len() >= MAX_GRAPH_NODES && !agents.contains_key(&a.id) {
                break;
            }
            agents
                .entry(a.id.clone())
                .and_modify(|prev| {
                    if a.heartbeat_ms >= prev.heartbeat_ms {
                        *prev = a.clone();
                    }
                })
                .or_insert_with(|| a.clone());
        }
        for e in &src.edges {
            let key = (e.from.clone(), e.to.clone(), e.kind);
            if edges.len() >= MAX_GRAPH_EDGES && !edges.contains_key(&key) {
                break;
            }
            edges
                .entry(key)
                .and_modify(|prev| {
                    prev.pending_messages = prev.pending_messages.max(e.pending_messages);
                    if prev.label.is_empty() && !e.label.is_empty() {
                        prev.label = e.label.clone();
                    }
                })
                .or_insert_with(|| e.clone());
        }
    }

    AgentGraphSnapshot {
        schema_version: AGENT_GRAPH_SCHEMA_VERSION,
        project_root: project_root.to_owned(),
        generated_ms,
        agents: agents.into_values().collect(),
        edges: edges.into_values().collect(),
    }
}

/// Discover and merge read-only project agent graph state from `<project_root>/.zenpi/dag.json`
/// and `<project_root>/blueprints/stack_ir.json`, combined with live runtime agents/edges.
pub fn discover_project_agent_graph(
    project_root: &Path,
    generated_ms: u64,
    runtime_agents: Vec<AgentNodeDto>,
    runtime_edges: Vec<AgentEdgeDto>,
) -> AgentGraphSnapshot {
    let root_str = project_root.display().to_string();
    let mut sources = vec![AgentGraphSnapshot {
        schema_version: AGENT_GRAPH_SCHEMA_VERSION,
        project_root: root_str.clone(),
        generated_ms,
        agents: runtime_agents,
        edges: runtime_edges,
    }];

    let dag_path = project_root.join(".zenpi").join("dag.json");
    if let Some(bytes) = read_bounded_file(&dag_path)
        && let Ok(snap) = ingest_zenpi_dag_json(&bytes, &root_str)
    {
        sources.push(snap);
    }

    let mut merged = merge_agent_snapshots(&root_str, generated_ms, &sources);
    let known: BTreeSet<String> = merged.agents.iter().map(|a| a.id.clone()).collect();
    let ir_path = project_root.join("blueprints").join("stack_ir.json");
    if !known.is_empty()
        && let Some(bytes) = read_bounded_file(&ir_path)
        && let Ok(ir_edges) = ingest_stack_ir_edges(&bytes, &known)
    {
        merged.edges.extend(ir_edges);
        merged = merge_agent_snapshots(&root_str, generated_ms, &[merged]);
    }
    merged
}

fn read_bounded_file(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_AGENT_GRAPH_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_AGENT_GRAPH_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_AGENT_GRAPH_BYTES).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, status: AgentStatus, attention: u32) -> AgentNodeDto {
        AgentNodeDto {
            id: id.into(),
            label: id.into(),
            status,
            attention,
            ..Default::default()
        }
    }

    fn dag_node(id: &str, parent: Option<&str>, children: &[&str], status: &str) -> DagNode {
        DagNode {
            id: id.into(),
            parent: parent.map(str::to_owned),
            children: children.iter().map(|c| (*c).to_owned()).collect(),
            status: status.into(),
            worker: None,
            summary: None,
            updated_ms: 0,
            worker_heartbeat_ms: 0,
        }
    }

    #[test]
    fn partitions_isolated_cards_and_sugiyama_dag_deterministically() {
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            project_root: "/proj".into(),
            generated_ms: 100,
            agents: vec![
                agent("solo-a", AgentStatus::Running, 0),
                agent("solo-b", AgentStatus::WaitingApproval, 2),
                agent("root", AgentStatus::Running, 0),
                agent("child-1", AgentStatus::Green, 0),
                agent("child-2", AgentStatus::Running, 0),
                agent("leaf", AgentStatus::Idle, 0),
            ],
            edges: vec![
                AgentEdgeDto {
                    from: "root".into(),
                    to: "child-1".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "root".into(),
                    to: "child-2".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "child-1".into(),
                    to: "leaf".into(),
                    kind: AgentEdgeKind::DependsOn,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "child-2".into(),
                    to: "leaf".into(),
                    kind: AgentEdgeKind::Handoff,
                    pending_messages: 3,
                    label: "3 msg".into(),
                },
            ],
        };
        let p = partition_agent_graph(&snap);
        assert_eq!(p.independent_cards.len(), 2);
        assert_eq!(p.independent_cards[0].id, "solo-b");
        assert_eq!(p.independent_cards[1].id, "solo-a");
        assert_eq!(p.dag_clusters.len(), 1);
        let c = &p.dag_clusters[0];
        assert_eq!(c.cluster_id, "child-1");
        assert_eq!(c.ranks, 3);
        assert!(!c.has_cycle);
        assert_eq!(c.width, 500.0);
        assert_eq!(c.height, 362.0);
        let find_node = |id: &str| c.nodes.iter().find(|n| n.agent.id == id).unwrap();
        assert_eq!(
            (
                find_node("root").rank,
                find_node("root").x,
                find_node("root").y
            ),
            (0, 140.0, 16.0)
        );
        assert_eq!(
            (
                find_node("child-1").rank,
                find_node("child-1").order,
                find_node("child-1").x,
                find_node("child-1").y
            ),
            (1, 0, 16.0, 144.0)
        );
        assert_eq!(
            (
                find_node("child-2").rank,
                find_node("child-2").order,
                find_node("child-2").x,
                find_node("child-2").y
            ),
            (1, 1, 264.0, 144.0)
        );
        assert_eq!(
            (
                find_node("leaf").rank,
                find_node("leaf").x,
                find_node("leaf").y
            ),
            (2, 140.0, 272.0)
        );
        assert_eq!(c.edges.len(), 4);
        assert_eq!(
            c.edges[0].points,
            vec![
                (250.0, 90.0),
                (250.0, 117.0),
                (126.0, 117.0),
                (126.0, 144.0)
            ]
        );
        assert_eq!(
            c.edges[3].points,
            vec![
                (374.0, 218.0),
                (374.0, 245.0),
                (250.0, 245.0),
                (250.0, 272.0)
            ]
        );
    }

    #[test]
    fn barycenter_crossing_minimization_reorders_rank_one() {
        // Rank 0: a -> z, b -> m (lex order in rank 1 is [m, z], which crosses).
        // Downward barycenter places z (avg 0) before m (avg 1).
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            agents: vec![
                agent("a", AgentStatus::Idle, 0),
                agent("b", AgentStatus::Idle, 0),
                agent("m", AgentStatus::Idle, 0),
                agent("z", AgentStatus::Idle, 0),
            ],
            edges: vec![
                AgentEdgeDto {
                    from: "a".into(),
                    to: "z".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "b".into(),
                    to: "m".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let p = partition_agent_graph(&snap);
        assert_eq!(p.dag_clusters.len(), 2);
        // Connected crossing example: add root -> a, b so all belong to one cluster.
        let mut connected = snap;
        connected.agents.push(agent("r", AgentStatus::Idle, 0));
        connected.edges.push(AgentEdgeDto {
            from: "r".into(),
            to: "a".into(),
            kind: AgentEdgeKind::Spawn,
            ..Default::default()
        });
        connected.edges.push(AgentEdgeDto {
            from: "r".into(),
            to: "b".into(),
            kind: AgentEdgeKind::Spawn,
            ..Default::default()
        });
        let p2 = partition_agent_graph(&connected);
        assert_eq!(p2.dag_clusters.len(), 1);
        let c = &p2.dag_clusters[0];
        let mut r2: Vec<_> = c.nodes.iter().filter(|n| n.rank == 2).collect();
        r2.sort_by_key(|n| n.order);
        assert_eq!(r2[0].agent.id, "z");
        assert_eq!(r2[1].agent.id, "m");
    }

    #[test]
    fn cyclic_graph_terminates_and_marks_back_edge() {
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            agents: vec![
                agent("a", AgentStatus::Running, 0),
                agent("b", AgentStatus::Running, 0),
            ],
            edges: vec![
                AgentEdgeDto {
                    from: "a".into(),
                    to: "b".into(),
                    kind: AgentEdgeKind::Handoff,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "b".into(),
                    to: "a".into(),
                    kind: AgentEdgeKind::Handoff,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let p = partition_agent_graph(&snap);
        assert_eq!(p.dag_clusters.len(), 1);
        assert!(p.dag_clusters[0].has_cycle);
        let back = p.dag_clusters[0]
            .edges
            .iter()
            .find(|e| e.is_back_edge)
            .expect("back edge");
        assert_eq!(back.edge.from, "b");
        assert_eq!(back.edge.to, "a");
        assert_eq!(back.points.len(), 4);
    }

    #[test]
    fn ingests_zenpi_dag_store_json_and_matches_from_dag_store() {
        let raw = br#"{
          "nodes": {
            "master": { "id": "master", "children": ["w1"], "status": "open", "worker": "m-1", "summary": "coord", "worker_heartbeat_ms": 50 },
            "w1": { "id": "w1", "parent": "master", "status": "green", "summary": null },
            "solo": { "id": "solo", "status": "red", "summary": "blocked" }
          },
          "messages": [
            { "from": "master", "to": "w1" },
            { "from": "master", "to": "w1", "claimed_by": "w1" }
          ]
        }"#;
        let from_json = ingest_zenpi_dag_json(raw, "/repo").expect("ingest");
        let mut master = dag_node("master", None, &["w1"], "open");
        master.worker = Some("m-1".into());
        master.summary = Some("coord".into());
        master.worker_heartbeat_ms = 50;
        let w1 = dag_node("w1", Some("master"), &[], "green");
        let mut solo = dag_node("solo", None, &[], "red");
        solo.summary = Some("blocked".into());
        let messages = vec![
            DagMessage {
                id: 1,
                from: "master".into(),
                to: "w1".into(),
                body: "go".into(),
                ts_ms: 1,
                claimed_by: None,
                claimed_ms: 0,
            },
            DagMessage {
                id: 2,
                from: "master".into(),
                to: "w1".into(),
                body: "ack".into(),
                ts_ms: 2,
                claimed_by: Some("w1".into()),
                claimed_ms: 3,
            },
        ];
        // Intentionally shuffled input order proves determinism.
        let from_mem = from_dag_store(&[w1, solo, master], &messages, "/repo", 0);
        assert_eq!(from_json, from_mem);

        let p = partition_agent_graph(&from_json);
        assert_eq!(p.independent_cards.len(), 1);
        assert_eq!(p.independent_cards[0].id, "solo");
        assert_eq!(p.independent_cards[0].status, AgentStatus::Red);
        assert_eq!(p.independent_cards[0].attention, 1);
        assert_eq!(p.dag_clusters.len(), 1);
        assert_eq!(p.dag_clusters[0].edges.len(), 2);
        let handoff = p.dag_clusters[0]
            .edges
            .iter()
            .find(|e| e.edge.kind == AgentEdgeKind::Handoff)
            .unwrap();
        assert_eq!(handoff.edge.pending_messages, 1);
        assert_eq!(handoff.edge.label, "1 msg");
    }

    #[test]
    fn parse_and_encode_fail_closed_and_roundtrip() {
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            project_root: "/proj".into(),
            generated_ms: 42,
            agents: vec![AgentNodeDto {
                id: "n1".into(),
                label: "worker-1".into(),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::RemoteSsh,
                host: "prod".into(),
                cwd: "/proj".into(),
                worktree: "wt-a".into(),
                status: AgentStatus::WaitingApproval,
                summary: "needs ok".into(),
                attention: 1,
                heartbeat_ms: 99,
                session_ref: Some("s1".into()),
                block_id: Some("b1".into()),
            }],
            edges: vec![AgentEdgeDto {
                from: "n1".into(),
                to: "n2".into(),
                kind: AgentEdgeKind::WorktreeOf,
                label: "wt".into(),
                pending_messages: 0,
            }],
        };
        let encoded = to_json_bytes(&snap).expect("encode");
        let decoded = parse_agent_graph_bytes(&encoded).expect("decode");
        assert_eq!(decoded, snap);

        let expected_json = r#"{"schema_version":1,"project_root":"/proj","generated_ms":42,"agents":[{"id":"n1","label":"worker-1","kind":"zenpi_headless","runtime_mode":"remote_ssh","host":"prod","cwd":"/proj","worktree":"wt-a","status":"waiting_approval","summary":"needs ok","attention":1,"heartbeat_ms":99,"session_ref":"s1","block_id":"b1"}],"edges":[{"from":"n1","to":"n2","kind":"worktree_of","label":"wt","pending_messages":0}]}"#;
        assert_eq!(std::str::from_utf8(&encoded).unwrap(), expected_json);

        let bad_version = br#"{"schema_version":2}"#;
        assert_eq!(
            parse_agent_graph_bytes(bad_version),
            Err(AgentGraphError::SchemaVersion {
                found: 2,
                expected: 1
            })
        );
        let oversize = vec![b' '; MAX_AGENT_GRAPH_BYTES + 1];
        assert_eq!(
            parse_agent_graph_bytes(&oversize),
            Err(AgentGraphError::Oversize {
                len: MAX_AGENT_GRAPH_BYTES + 1,
                max: MAX_AGENT_GRAPH_BYTES
            })
        );
        assert!(matches!(
            parse_agent_graph_bytes(b"{"),
            Err(AgentGraphError::Json(_))
        ));

        let mut bad_snap = snap;
        bad_snap.schema_version = 9;
        assert_eq!(
            to_json_bytes(&bad_snap),
            Err(AgentGraphError::SchemaVersion {
                found: 9,
                expected: 1
            })
        );
    }

    #[test]
    fn stack_ir_merge_and_discover_project_graph() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".zenpi")).unwrap();
        std::fs::create_dir_all(dir.path().join("blueprints")).unwrap();
        std::fs::write(
            dir.path().join(".zenpi/dag.json"),
            r#"{"nodes":{"ZPP-002":{"id":"ZPP-002","status":"open","worker":"w","worker_heartbeat_ms":10},"zpt":{"id":"zpt","status":"open","worker_heartbeat_ms":5}},"messages":[]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("blueprints/stack_ir.json"),
            r#"{
              "nodes":[
                {"blueprint_id":"zpp","item_id":"ZPP-001","state":"submitted"},
                {"blueprint_id":"zpp","item_id":"ZPP-002","state":"open"},
                {"blueprint_id":"zpt","item_id":"ZPT-001","state":"submitted"}
              ],
              "edges":[
                {"from":"zpp#ZPP-001","to":"zpp#ZPP-002"},
                {"from":"zpp#ZPP-002","to":"zpt#ZPT-001"}
              ]
            }"#,
        )
        .unwrap();
        let runtime = vec![AgentNodeDto {
            id: "zpp#ZPP-001".into(),
            label: "zpp#ZPP-001".into(),
            status: AgentStatus::Green,
            heartbeat_ms: 20,
            ..Default::default()
        }];
        let merged = discover_project_agent_graph(dir.path(), 777, runtime, Vec::new());
        assert_eq!(merged.generated_ms, 777);
        assert_eq!(merged.agents.len(), 3);
        assert_eq!(merged.edges.len(), 2);
        assert!(
            merged
                .edges
                .iter()
                .all(|e| e.kind == AgentEdgeKind::DependsOn)
        );
        assert!(
            merged
                .edges
                .iter()
                .any(|e| e.from == "zpp#ZPP-001" && e.to == "ZPP-002" && e.label == "ZPP-002")
        );
        assert!(
            merged
                .edges
                .iter()
                .any(|e| e.from == "ZPP-002" && e.to == "zpt" && e.label == "ZPT-001")
        );

        let a = AgentGraphSnapshot {
            agents: vec![AgentNodeDto {
                id: "n".into(),
                label: "old".into(),
                heartbeat_ms: 1,
                ..Default::default()
            }],
            edges: vec![AgentEdgeDto {
                from: "n".into(),
                to: "m".into(),
                kind: AgentEdgeKind::Handoff,
                label: String::new(),
                pending_messages: 1,
            }],
            ..Default::default()
        };
        let b = AgentGraphSnapshot {
            agents: vec![AgentNodeDto {
                id: "n".into(),
                label: "new".into(),
                heartbeat_ms: 2,
                ..Default::default()
            }],
            edges: vec![AgentEdgeDto {
                from: "n".into(),
                to: "m".into(),
                kind: AgentEdgeKind::Handoff,
                label: "3 msg".into(),
                pending_messages: 3,
            }],
            ..Default::default()
        };
        let m = merge_agent_snapshots("/r", 5, &[a, b]);
        assert_eq!(m.agents[0].label, "new");
        assert_eq!(m.edges[0].pending_messages, 3);
        assert_eq!(m.edges[0].label, "3 msg");
    }

    #[test]
    fn self_loops_unknown_endpoints_and_status_urgency() {
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            agents: vec![
                agent("a", AgentStatus::Green, 0),
                agent("b", AgentStatus::Disconnected, 0),
                agent("c", AgentStatus::Red, 0),
                agent("d", AgentStatus::WaitingApproval, 0),
            ],
            edges: vec![
                AgentEdgeDto {
                    from: "a".into(),
                    to: "a".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "a".into(),
                    to: "missing".into(),
                    kind: AgentEdgeKind::DependsOn,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let p = partition_agent_graph(&snap);
        assert!(p.dag_clusters.is_empty());
        let ids: Vec<&str> = p.independent_cards.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["d", "c", "b", "a"]);
        assert_eq!(AgentEdgeKind::SharedGoal.as_str(), "shared_goal");
        assert_eq!(AgentStatus::WaitingApproval.as_str(), "waiting_approval");
    }

    #[test]
    fn dag_store_to_agent_graph_snapshot_exports_live_store() {
        use crate::dag::{DagRelation, DagStore};

        let dir = tempfile::tempdir().unwrap();
        let store = DagStore::at(dir.path().join(".zenpi/dag.json"));
        store.upsert("root", None).unwrap();
        store.upsert("child", Some("root")).unwrap();
        store.upsert("solo", None).unwrap();
        store.assign_worker("root", "w-root").unwrap();
        store.set_status("child", "green", Some("ok")).unwrap();
        store.set_status("solo", "red", Some("err")).unwrap();
        store.send("root", "child", "ship it").unwrap();

        let snap = store.to_agent_graph_snapshot(dir.path()).unwrap();
        assert_eq!(snap.schema_version, AGENT_GRAPH_SCHEMA_VERSION);
        assert_eq!(snap.project_root, dir.path().display().to_string());
        assert_eq!(snap.agents.len(), 3);
        let p = partition_agent_graph(&snap);
        assert_eq!(p.independent_cards.len(), 1);
        assert_eq!(p.independent_cards[0].id, "solo");
        assert_eq!(p.independent_cards[0].status, AgentStatus::Red);
        assert_eq!(p.dag_clusters.len(), 1);
        let c = &p.dag_clusters[0];
        assert_eq!(c.edges.len(), 2);
        let handoff = c
            .edges
            .iter()
            .find(|e| e.edge.kind == AgentEdgeKind::Handoff)
            .unwrap();
        assert_eq!(handoff.edge.pending_messages, 1);
        assert_eq!(DagRelation::Parent.edge_kind(), AgentEdgeKind::Spawn);
        assert_eq!(
            DagRelation::Grandparent.edge_kind(),
            AgentEdgeKind::DependsOn
        );
        assert_eq!(DagRelation::Sibling.edge_kind(), AgentEdgeKind::SharedGoal);
        assert_eq!(DagRelation::All.edge_kind(), AgentEdgeKind::Handoff);
    }

    #[test]
    fn logical_partition_separates_infra_host_membership_from_agent_clusters() {
        let snap = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            project_root: "/proj".into(),
            generated_ms: 500,
            agents: vec![
                agent("ssh-host:gpu-1", AgentStatus::Running, 0),
                agent("solo-1", AgentStatus::Running, 0),
                agent("solo-2", AgentStatus::Idle, 0),
                agent("lead", AgentStatus::Running, 0),
                agent("sub", AgentStatus::Green, 0),
            ],
            edges: vec![
                AgentEdgeDto {
                    from: "ssh-host:gpu-1".into(),
                    to: "solo-1".into(),
                    kind: AgentEdgeKind::SharedGoal,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "ssh-host:gpu-1".into(),
                    to: "solo-2".into(),
                    kind: AgentEdgeKind::SharedGoal,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "ssh-host:gpu-1".into(),
                    to: "lead".into(),
                    kind: AgentEdgeKind::SharedGoal,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "ssh-host:gpu-1".into(),
                    to: "sub".into(),
                    kind: AgentEdgeKind::SharedGoal,
                    ..Default::default()
                },
                AgentEdgeDto {
                    from: "lead".into(),
                    to: "sub".into(),
                    kind: AgentEdgeKind::Spawn,
                    ..Default::default()
                },
            ],
        };

        // Default partition preserves backward-compatible connected-component behavior.
        let legacy = partition_agent_graph(&snap);
        assert!(legacy.independent_cards.is_empty());
        assert_eq!(legacy.dag_clusters.len(), 1);
        assert_eq!(legacy.dag_clusters[0].nodes.len(), 5);

        // Logical-only partition keeps solo-1 and solo-2 as standalone cards and
        // isolates lead -> sub into a clean 2-node DAG cluster.
        let logical = partition_agent_graph_with_options(&snap, &PartitionOptions::logical_only());
        let solo_ids: Vec<&str> = logical
            .independent_cards
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(solo_ids, vec!["solo-1", "solo-2"]);
        assert_eq!(logical.dag_clusters.len(), 1);
        assert_eq!(logical.dag_clusters[0].nodes.len(), 2);
        assert_eq!(logical.dag_clusters[0].edges.len(), 1);
        assert_eq!(
            logical.dag_clusters[0].edges[0].edge.kind,
            AgentEdgeKind::Spawn
        );

        let filtered = filter_logical_agent_graph(&snap);
        assert_eq!(filtered.agents.len(), 4);
        assert_eq!(filtered.edges.len(), 1);
    }

    #[test]
    fn registry_window_helper_projects_valid_v1_snapshot() {
        use crate::synergy::bridge::AgentRegistry;

        let mut reg = AgentRegistry::new();
        for i in 0..1_200_usize {
            reg.upsert_agent(
                "ws-main",
                agent(&format!("ag-{i:04}"), AgentStatus::Running, 0),
            );
        }
        let proj = from_registry_window(&reg, "/repo", 42, 0, 128);
        assert_eq!(proj.total_agents, 1_200);
        assert_eq!(proj.snapshot.schema_version, AGENT_GRAPH_SCHEMA_VERSION);
        assert_eq!(proj.snapshot.agents.len(), 128);
        assert!(proj.truncated);
        let bytes = to_json_bytes(&proj.snapshot).unwrap();
        assert_eq!(parse_agent_graph_bytes(&bytes).unwrap(), proj.snapshot);
    }
}
