//! Authoritative workspace, project tab, and worktree/subtab state (`ZPT-009`).
//!
//! Backed directly by [`ProjectWorkspace`] and [`SubtabState`] as the single source of truth.
//! Projects Chrome L1/L2 tabs and Left Rail trees directly and manages bounded checkpoints.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::approval::ApprovalMode;
use crate::project_workspace::{
    MAX_PROJECT_SUBTABS, MAX_PROJECT_TABS, ProjectWorkspace, add_worktree, remove_worktree,
    validate_worktree_removal,
};
use crate::session::SessionStore;
use crate::synergy::bento::{LayoutModel, TabId};
use crate::synergy::{ConnectionPhase, RemoteHostSummary};
use crate::tui::app::{MAX_MESSAGE_BYTES, TuiMessage};
use crate::tui::chrome::{ChromePage, ChromePageKind, ChromeWorkspace};
use crate::tui::rail::{RailMachine, RailMachineHealth, RailWorkspace};
use crate::tui::theme::{Attention, StatusTone};
use crate::worktree::subtab::{LegacySubtab, SubtabKind, SubtabState};

pub const MAX_PROJECT_CHECKPOINT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SESSION_PANE_RECORDS: usize = 32;
pub const PROJECT_STYLES: [&str; 7] =
    ["cyan", "green", "yellow", "magenta", "blue", "red", "white"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubTabKind {
    Main,
    Worktree,
    InPlace,
}

impl From<SubtabKind> for SubTabKind {
    fn from(kind: SubtabKind) -> Self {
        match kind {
            SubtabKind::Main => Self::Main,
            SubtabKind::Worktree => Self::Worktree,
            SubtabKind::InPlace => Self::InPlace,
        }
    }
}

impl From<&SubTabKind> for SubtabKind {
    fn from(kind: &SubTabKind) -> Self {
        match kind {
            SubTabKind::Main => Self::Main,
            SubTabKind::Worktree => Self::Worktree,
            SubTabKind::InPlace => Self::InPlace,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubTab {
    pub name: String,
    pub root: String,
    pub kind: SubTabKind,
    #[serde(default = "default_subtab_concurrency")]
    pub concurrency: u16,
}

fn default_subtab_concurrency() -> u16 {
    1
}

impl SubTab {
    pub fn is_isolated(&self) -> bool {
        !matches!(self.kind, SubTabKind::Main)
    }

    pub fn workspace_root(&self) -> PathBuf {
        PathBuf::from(&self.root)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectTabMetadata {
    pub cwd: String,
    pub session_path: Option<String>,
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl ProjectTabMetadata {
    pub fn from_session(session: &SessionStore) -> Self {
        Self {
            cwd: session.header().cwd.clone(),
            session_path: Some(session.path().display().to_string()),
            ..Self::default()
        }
    }
}

impl Default for ProjectTabMetadata {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            session_path: None,
            approval_mode: ApprovalMode::Always,
            style: None,
            source: None,
            display_name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPaneSnapshot {
    session_id: String,
    journal_next_sequence: u64,
    active_leaf: Option<String>,
    turn_count: usize,
    warning_count: usize,
    timeline: Vec<String>,
    earlier_records: usize,
}

impl SessionPaneSnapshot {
    pub fn from_session(session: &SessionStore) -> Self {
        let records = session.records();
        let start = records.len().saturating_sub(MAX_SESSION_PANE_RECORDS);
        let timeline = records[start..]
            .iter()
            .map(|r| {
                let value = r.value();
                let label = match r.kind.as_str() {
                    "event" => value
                        .get("event")
                        .and_then(|v| v.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("event"),
                    kind => kind,
                };
                format!("{} {}", r.sequence, inline_token(label, 64))
            })
            .collect();
        Self {
            session_id: inline_token(session.session_id(), 128),
            journal_next_sequence: session.next_sequence(),
            active_leaf: session.active_tree_leaf().map(str::to_owned),
            turn_count: session.turns().len(),
            warning_count: session.recovery_warnings().len(),
            timeline,
            earlier_records: start,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    pub fn active_leaf(&self) -> Option<&str> {
        self.active_leaf.as_deref()
    }
    pub const fn journal_next_sequence(&self) -> u64 {
        self.journal_next_sequence
    }
    pub fn timeline(&self) -> &[String] {
        &self.timeline
    }
    pub const fn earlier_records(&self) -> usize {
        self.earlier_records
    }
    pub const fn turn_count(&self) -> usize {
        self.turn_count
    }
    pub const fn warning_count(&self) -> usize {
        self.warning_count
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectIntent {
    Open(PathBuf),
    Select(usize),
    Close(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ProjectSessionCursor {
    pub session_id: String,
    pub next_sequence: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectSavedDraft {
    pub input: String,
    pub cursor: usize,
    pub messages: VecDeque<TuiMessage>,
    pub scroll: usize,
    pub busy: bool,
    pub status: String,
    pub reasoning_folded: bool,
    pub session_snapshot: Option<SessionPaneSnapshot>,
    pub layout: Option<LayoutModel>,
    pub presets: BTreeMap<TabId, LayoutModel>,
}

impl Default for ProjectSavedDraft {
    fn default() -> Self {
        Self {
            input: String::new(),
            cursor: 0,
            messages: VecDeque::new(),
            scroll: 0,
            busy: false,
            status: String::new(),
            reasoning_folded: true,
            session_snapshot: None,
            layout: None,
            presets: BTreeMap::new(),
        }
    }
}

/// Authoritative workspace & subtab projection owned by [`crate::tui::TuiState`].
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceStore {
    pub project_workspace: Option<ProjectWorkspace>,
    pub project_tabs: Vec<String>,
    pub active_project: usize,
    pub project_metadata: BTreeMap<String, ProjectTabMetadata>,
    pub project_session_cursors: BTreeMap<String, ProjectSessionCursor>,
    pub host_subtabs: BTreeMap<String, SubtabState>,
    pub fallback_subtabs: BTreeMap<String, (Vec<SubTab>, usize)>,
    pub drafts: BTreeMap<String, ProjectSavedDraft>,
    pub checkpoint_dirty: bool,
    pub checkpoint_error: Option<String>,
}

impl Default for WorkspaceStore {
    fn default() -> Self {
        let default_name = "default".to_owned();
        let mut metadata = BTreeMap::new();
        metadata.insert(default_name.clone(), ProjectTabMetadata::default());
        Self {
            project_workspace: None,
            project_tabs: vec![default_name],
            active_project: 0,
            project_metadata: metadata,
            project_session_cursors: BTreeMap::new(),
            host_subtabs: BTreeMap::new(),
            fallback_subtabs: BTreeMap::new(),
            drafts: BTreeMap::new(),
            checkpoint_dirty: false,
            checkpoint_error: None,
        }
    }
}

impl WorkspaceStore {
    pub fn active_project(&self) -> &str {
        self.project_tabs
            .get(self.active_project)
            .map(String::as_str)
            .unwrap_or("default")
    }

    pub fn project_index(&self, name: &str) -> Option<usize> {
        self.project_tabs.iter().position(|tab| tab == name)
    }

    pub fn project_cwd(&self) -> PathBuf {
        let key = self.active_project();
        if let Some(root) = self.active_subtab_root_path(key)
            && !root.as_os_str().is_empty()
        {
            return root;
        }
        self.project_metadata
            .get(key)
            .filter(|m| !m.cwd.trim().is_empty())
            .map(|m| PathBuf::from(&m.cwd))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    pub fn project_label(&self, index: usize) -> String {
        let Some(id) = self.project_tabs.get(index) else {
            return "default".into();
        };
        if let Some(meta) = self.project_metadata.get(id) {
            if let Some(d) = meta
                .display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                return d.to_owned();
            }
            if let Some(remote) = meta.source.as_deref().and_then(|s| s.strip_prefix("ssh:")) {
                return remote.trim().to_owned();
            }
            if !meta.cwd.trim().is_empty()
                && let Some(name) = Path::new(&meta.cwd).file_name().and_then(|s| s.to_str())
                && !name.is_empty()
            {
                let dup = self
                    .project_tabs
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != index)
                    .any(|(_, other)| {
                        self.project_metadata
                            .get(other)
                            .and_then(|m| Path::new(&m.cwd).file_name())
                            .and_then(|s| s.to_str())
                            == Some(name)
                    });
                if dup
                    && let Some(parent) = Path::new(&meta.cwd)
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                {
                    return format!("{name} ({parent})");
                }
                return name.to_owned();
            }
        }
        self.project_workspace
            .as_ref()
            .and_then(|ws| ws.tabs().iter().find(|t| t.id().as_str() == id))
            .map(|t| t.title().to_owned())
            .unwrap_or_else(|| id.clone())
    }

    pub fn open_project_tab(&mut self, name: String) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 256
            || self.project_tabs.len() >= MAX_PROJECT_TABS
            || self.project_tabs.iter().any(|t| t == trimmed)
        {
            return false;
        }
        let id = trimmed.to_owned();
        let insert_at = (self.active_project + 1).min(self.project_tabs.len());
        self.project_tabs.insert(insert_at, id.clone());
        self.project_metadata.entry(id.clone()).or_default();
        self.drafts.entry(id).or_default();
        self.active_project = insert_at;
        self.checkpoint_dirty = true;
        true
    }

    pub fn close_project_tab(&mut self, name: &str) -> bool {
        if self.project_tabs.len() <= 1 {
            return false;
        }
        let Some(index) = self.project_index(name) else {
            return false;
        };
        let removed = self.project_tabs.remove(index);
        self.project_metadata.remove(&removed);
        self.project_session_cursors.remove(&removed);
        self.host_subtabs.remove(&removed);
        self.fallback_subtabs.remove(&removed);
        self.drafts.remove(&removed);
        if index < self.active_project {
            self.active_project -= 1;
        } else if self.active_project >= self.project_tabs.len() {
            self.active_project = self.project_tabs.len() - 1;
        }
        self.checkpoint_dirty = true;
        true
    }

    pub fn move_project_tab(&mut self, name: &str, target: usize) -> bool {
        let Some(from) = self.project_index(name) else {
            return false;
        };
        let to = target.min(self.project_tabs.len().saturating_sub(1));
        if from == to {
            return true;
        }
        let active_name = self.active_project().to_owned();
        let tab = self.project_tabs.remove(from);
        self.project_tabs.insert(to, tab);
        if let Some(next_active) = self.project_index(&active_name) {
            self.active_project = next_active;
        }
        self.checkpoint_dirty = true;
        true
    }

    pub fn rename_project_tab(&mut self, old: &str, new_name: String) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || self.project_tabs.iter().any(|t| t == trimmed)
        {
            return false;
        }
        let Some(index) = self.project_index(old) else {
            return false;
        };
        let new_id = trimmed.to_owned();
        self.project_tabs[index] = new_id.clone();
        macro_rules! rekey {
            ($map:expr) => {
                if let Some(v) = $map.remove(old) {
                    $map.insert(new_id.clone(), v);
                }
            };
        }
        rekey!(self.project_metadata);
        rekey!(self.project_session_cursors);
        rekey!(self.host_subtabs);
        rekey!(self.fallback_subtabs);
        rekey!(self.drafts);
        self.checkpoint_dirty = true;
        true
    }

    pub fn rename_project_display(&mut self, index: usize, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return false;
        }
        let Some(key) = self.project_tabs.get(index).cloned() else {
            return false;
        };
        self.project_metadata.entry(key).or_default().display_name = Some(trimmed.to_owned());
        self.checkpoint_dirty = true;
        true
    }

    pub fn style_project_tab(&mut self, name: &str, style: &str) -> bool {
        let lower = style.to_ascii_lowercase();
        if self.project_index(name).is_none() || !PROJECT_STYLES.contains(&lower.as_str()) {
            return false;
        }
        self.project_metadata
            .entry(name.to_owned())
            .or_default()
            .style = Some(lower);
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtabs_for(&self, project: &str) -> Vec<SubTab> {
        if let Some(st) = self.host_subtabs.get(project) {
            return st
                .tabs
                .iter()
                .map(|t| SubTab {
                    name: t.name.clone(),
                    root: t.root.display().to_string(),
                    kind: SubTabKind::from(t.kind.clone()),
                    concurrency: t.concurrency,
                })
                .collect();
        }
        if let Some((tabs, _)) = self.fallback_subtabs.get(project)
            && !tabs.is_empty()
        {
            return tabs.clone();
        }
        let root = self
            .project_metadata
            .get(project)
            .map(|m| m.cwd.clone())
            .unwrap_or_default();
        vec![SubTab {
            name: "main".into(),
            root,
            kind: SubTabKind::Main,
            concurrency: 1,
        }]
    }

    pub fn active_subtab_index(&self, project: &str) -> usize {
        if let Some(st) = self.host_subtabs.get(project) {
            return st
                .tabs
                .iter()
                .position(|t| t.id == st.active_id)
                .unwrap_or(0);
        }
        self.fallback_subtabs
            .get(project)
            .map(|(tabs, active)| (*active).min(tabs.len().saturating_sub(1)))
            .unwrap_or(0)
    }

    pub fn active_subtab_root_path(&self, project: &str) -> Option<PathBuf> {
        let tabs = self.subtabs_for(project);
        tabs.get(self.active_subtab_index(project))
            .map(SubTab::workspace_root)
    }

    pub fn set_host_subtabs(&mut self, project: &str, state: SubtabState) {
        self.fallback_subtabs.remove(project);
        self.host_subtabs.insert(project.to_owned(), state);
    }

    pub fn legacy_subtabs_for(&self, project: &str) -> (Vec<LegacySubtab>, usize) {
        let tabs = self
            .subtabs_for(project)
            .into_iter()
            .map(|t| LegacySubtab {
                name: t.name,
                root: t.root,
                concurrency: t.concurrency,
                kind: SubtabKind::from(&t.kind),
            })
            .collect();
        (tabs, self.active_subtab_index(project))
    }

    fn mutate_host_subtab(
        &mut self,
        project: &str,
        index: usize,
        op: impl FnOnce(SubtabState, &str) -> Result<SubtabState, String>,
    ) -> Option<bool> {
        let st = self.host_subtabs.get(project).cloned()?;
        let Some(id) = st.tabs.get(index).map(|t| t.id.clone()) else {
            return Some(false);
        };
        let ok = op(st, &id).is_ok_and(|next| {
            self.host_subtabs.insert(project.to_owned(), next);
            self.checkpoint_dirty = true;
            true
        });
        Some(ok)
    }

    pub fn subtab_select(&mut self, project: &str, index: usize) -> bool {
        if let Some(ok) = self.mutate_host_subtab(project, index, |s, id| s.select(id)) {
            return ok;
        }
        let (tabs, active) = self.ensure_fallback_subtabs(project);
        if index >= tabs.len() {
            return false;
        }
        *active = index;
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtab_rename(&mut self, project: &str, index: usize, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return false;
        }
        if let Some(ok) = self.mutate_host_subtab(project, index, |s, id| s.rename(id, trimmed)) {
            return ok;
        }
        let (tabs, _) = self.ensure_fallback_subtabs(project);
        if index >= tabs.len()
            || tabs
                .iter()
                .enumerate()
                .any(|(i, t)| i != index && t.name == trimmed)
        {
            return false;
        }
        tabs[index].name = trimmed.to_owned();
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtab_move(&mut self, project: &str, index: usize, target: usize) -> bool {
        if index == 0 || target == 0 {
            return false;
        }
        if let Some(st) = self.host_subtabs.get(project).cloned() {
            if index >= st.tabs.len() || target >= st.tabs.len() {
                return false;
            }
            if index == target {
                return true;
            }
            let id = st.tabs[index].id.clone();
            let before = st
                .tabs
                .get(if target > index { target + 1 } else { target })
                .map(|t| t.id.as_str());
            return st.move_before(&id, before).is_ok_and(|next| {
                self.host_subtabs.insert(project.to_owned(), next);
                self.checkpoint_dirty = true;
                true
            });
        }
        let (tabs, active) = self.ensure_fallback_subtabs(project);
        if index >= tabs.len() || target >= tabs.len() {
            return false;
        }
        if index == target {
            return true;
        }
        let active_name = tabs[*active].name.clone();
        let tab = tabs.remove(index);
        tabs.insert(target, tab);
        if let Some(pos) = tabs.iter().position(|t| t.name == active_name) {
            *active = pos;
        }
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtab_concurrency(&mut self, project: &str, index: usize, delta: isize) -> bool {
        let tabs = self.subtabs_for(project);
        let Some(cur) = tabs.get(index) else {
            return false;
        };
        let next = (isize::from(cur.concurrency as i16) + delta).clamp(1, 64) as u16;
        self.set_subtab_concurrency(project, index, next)
    }

    pub fn set_subtab_concurrency(&mut self, project: &str, index: usize, value: u16) -> bool {
        let clamped = value.clamp(1, 64);
        if let Some(ok) =
            self.mutate_host_subtab(project, index, |s, id| s.set_concurrency(id, clamped))
        {
            return ok;
        }
        let (tabs, _) = self.ensure_fallback_subtabs(project);
        let Some(tab) = tabs.get_mut(index) else {
            return false;
        };
        tab.concurrency = clamped;
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtab_add_in_place(&mut self, project: &str, name: Option<String>) -> bool {
        let existing = self.subtabs_for(project);
        if existing.len() >= MAX_PROJECT_SUBTABS {
            return false;
        }
        let base_str = self
            .project_metadata
            .get(project)
            .map(|m| m.cwd.clone())
            .unwrap_or_default();
        let label = next_unique_name(
            name.as_deref().unwrap_or("tab"),
            &existing.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        );
        let base_path = PathBuf::from(&base_str);
        let root = isolated_subtab_root(&base_path, &existing, &label);
        if let Some(st) = self.host_subtabs.get(project).cloned() {
            let _ = std::fs::create_dir_all(&root);
            let canon_base = base_path.canonicalize().unwrap_or(base_path);
            let canon_root = root.canonicalize().unwrap_or(root);
            return st
                .add_directory(project, &canon_base, &canon_root, &label)
                .is_ok_and(|next| {
                    self.host_subtabs.insert(project.to_owned(), next);
                    self.checkpoint_dirty = true;
                    true
                });
        }
        let (tabs, active) = self.ensure_fallback_subtabs(project);
        tabs.push(SubTab {
            name: label,
            root: root.display().to_string(),
            kind: SubTabKind::InPlace,
            concurrency: 1,
        });
        *active = tabs.len() - 1;
        self.checkpoint_dirty = true;
        true
    }

    pub fn subtab_add_worktree(
        &mut self,
        project: &str,
        name: Option<String>,
    ) -> Result<String, String> {
        let existing = self.subtabs_for(project);
        if existing.len() >= MAX_PROJECT_SUBTABS {
            return Err("sub-tab limit reached".into());
        }
        let base_str = self
            .project_metadata
            .get(project)
            .map(|m| m.cwd.clone())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "worktree requires a project directory".to_owned())?;
        let base = PathBuf::from(&base_str)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let label = next_unique_name(
            name.as_deref().unwrap_or("wt"),
            &existing.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        );
        let wt_root = base.join(".zenpi-worktrees").join(&label);
        add_worktree(&base, &wt_root, &label)?;
        if let Some(st) = self.host_subtabs.get(project).cloned() {
            let next = st.plan_worktree(project, &base, &wt_root, &label)?;
            self.host_subtabs.insert(project.to_owned(), next);
        } else {
            let (tabs, active) = self.ensure_fallback_subtabs(project);
            tabs.push(SubTab {
                name: label.clone(),
                root: wt_root.display().to_string(),
                kind: SubTabKind::Worktree,
                concurrency: 1,
            });
            *active = tabs.len() - 1;
        }
        self.checkpoint_dirty = true;
        Ok(label)
    }

    pub fn subtab_close(&mut self, project: &str, index: usize) -> Result<(), String> {
        if index == 0 {
            return Err("main tab cannot be closed".into());
        }
        let tab = self
            .subtabs_for(project)
            .get(index)
            .cloned()
            .ok_or_else(|| "sub-tab not found".to_owned())?;
        if matches!(tab.kind, SubTabKind::Worktree)
            && let Some(meta) = self.project_metadata.get(project)
            && !meta.cwd.trim().is_empty()
        {
            let (base, wt_path) = (PathBuf::from(&meta.cwd), tab.workspace_root());
            validate_worktree_removal(&base, &wt_path)?;
            remove_worktree(&base, &wt_path)?;
        }
        if let Some(st) = self.host_subtabs.get(project).cloned() {
            let id = st
                .tabs
                .get(index)
                .map(|t| t.id.clone())
                .ok_or_else(|| "sub-tab not found".to_owned())?;
            let next = st.close_secondary(&id)?;
            self.host_subtabs.insert(project.to_owned(), next);
            self.checkpoint_dirty = true;
            return Ok(());
        }
        let (tabs, active) = self.ensure_fallback_subtabs(project);
        if index >= tabs.len() {
            return Err("sub-tab not found".into());
        }
        tabs.remove(index);
        if *active >= tabs.len() {
            *active = tabs.len().saturating_sub(1);
        }
        self.checkpoint_dirty = true;
        Ok(())
    }

    fn ensure_fallback_subtabs(&mut self, project: &str) -> (&mut Vec<SubTab>, &mut usize) {
        let root = self
            .project_metadata
            .get(project)
            .map(|m| m.cwd.clone())
            .unwrap_or_default();
        let entry = self
            .fallback_subtabs
            .entry(project.to_owned())
            .or_insert_with(|| {
                (
                    vec![SubTab {
                        name: "main".into(),
                        root,
                        kind: SubTabKind::Main,
                        concurrency: 1,
                    }],
                    0,
                )
            });
        (&mut entry.0, &mut entry.1)
    }

    /// Project Chrome L1 workspaces and L2 pages directly from authoritative state.
    pub fn project_chrome_parts(
        &self,
        remote_hosts: &[RemoteHostSummary],
        approval_counts: impl Fn(usize) -> usize,
    ) -> (Vec<ChromeWorkspace>, usize, Vec<ChromePage>, usize, String) {
        let workspaces = self
            .project_tabs
            .iter()
            .enumerate()
            .map(|(idx, id)| {
                let ssh_host = self.project_ssh_host(id);
                let connection_phase = ssh_host.as_deref().and_then(|host| {
                    remote_hosts
                        .iter()
                        .find(|r| r.alias == host || r.host == host || r.id == host)
                        .map(|r| r.phase)
                });
                ChromeWorkspace {
                    id: id.clone(),
                    label: self.project_label(idx),
                    accent_index: idx,
                    ssh_host,
                    connection_phase,
                    env_tag: None,
                    attention_count: approval_counts(idx),
                    closable: self.project_tabs.len() > 1,
                }
            })
            .collect();
        let active_id = self.active_project();
        let pages = self
            .subtabs_for(active_id)
            .into_iter()
            .enumerate()
            .map(|(idx, tab)| ChromePage {
                id: format!("subtab-{idx}"),
                label: tab.name.clone(),
                kind: match tab.kind {
                    SubTabKind::Main => ChromePageKind::Main,
                    SubTabKind::Worktree => ChromePageKind::Worktree,
                    SubTabKind::InPlace => ChromePageKind::Term,
                },
                branch: matches!(tab.kind, SubTabKind::Worktree).then_some(tab.name),
                dirty: false,
                status: StatusTone::Idle,
                attention_count: 0,
                closable: !matches!(tab.kind, SubTabKind::Main),
            })
            .collect();
        let cwd = self
            .project_metadata
            .get(active_id)
            .map(|m| m.cwd.clone())
            .unwrap_or_default();
        (
            workspaces,
            self.active_project,
            pages,
            self.active_subtab_index(active_id),
            cwd,
        )
    }

    /// Project Left Rail machines & workspaces (with worktree children) directly.
    pub fn project_rail_parts(
        &self,
        remote_hosts: &[RemoteHostSummary],
        approval_counts: impl Fn(&str) -> usize,
        busy_project: Option<&str>,
    ) -> (Vec<RailMachine>, Vec<RailWorkspace>) {
        let mut machines = vec![RailMachine {
            id: "local".into(),
            label: "Local".into(),
            health: RailMachineHealth::Online,
            collapsed: false,
        }];
        for host in remote_hosts {
            let health = match host.phase {
                ConnectionPhase::Connected => RailMachineHealth::Online,
                ConnectionPhase::Connecting
                | ConnectionPhase::Handshaking
                | ConnectionPhase::Reconnecting { .. } => RailMachineHealth::Reconnecting,
                ConnectionPhase::HostKeyPrompt => RailMachineHealth::AuthRequired,
                ConnectionPhase::Failed => RailMachineHealth::Error,
                ConnectionPhase::Disconnected => RailMachineHealth::Offline,
            };
            machines.push(RailMachine {
                id: host.alias.clone(),
                label: host.alias.clone(),
                health,
                collapsed: false,
            });
        }
        let mut workspaces = Vec::new();
        let active_proj = self.active_project();
        for (idx, id) in self.project_tabs.iter().enumerate() {
            let machine_id = self.project_ssh_host(id).unwrap_or_else(|| "local".into());
            let att = if approval_counts(id) > 0 {
                Attention::Blocked
            } else if busy_project == Some(id.as_str()) {
                Attention::Working
            } else {
                Attention::IdleSeen
            };
            let subtabs = self.subtabs_for(id);
            let active_sub = self.active_subtab_index(id);
            let wt_key = (subtabs.len() > 1).then(|| id.clone());
            workspaces.push(RailWorkspace {
                id: id.clone(),
                machine_id: machine_id.clone(),
                label: self.project_label(idx),
                branch: None,
                ahead: 0,
                behind: 0,
                dirty: false,
                attention: att,
                worktree_key: wt_key.clone(),
                is_linked_worktree: false,
                active: id == active_proj && active_sub == 0,
                collapsed: false,
            });
            for (sidx, sub) in subtabs.iter().enumerate().skip(1) {
                workspaces.push(RailWorkspace {
                    id: format!("{id}::subtab::{sidx}"),
                    machine_id: machine_id.clone(),
                    label: sub.name.clone(),
                    branch: matches!(sub.kind, SubTabKind::Worktree).then(|| sub.name.clone()),
                    ahead: 0,
                    behind: 0,
                    dirty: false,
                    attention: Attention::IdleSeen,
                    worktree_key: wt_key.clone(),
                    is_linked_worktree: true,
                    active: id == active_proj && active_sub == sidx,
                    collapsed: false,
                });
            }
        }
        (machines, workspaces)
    }

    fn project_ssh_host(&self, id: &str) -> Option<String> {
        self.project_metadata
            .get(id)
            .and_then(|m| m.source.as_deref())
            .and_then(|s| s.strip_prefix("ssh:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub fn checkpoint_json(
        &self,
        active_input: &str,
        active_cursor: usize,
        active_scroll: usize,
        active_reasoning_folded: bool,
        active_layout: &LayoutModel,
        scheduled_inputs: &serde_json::Value,
    ) -> serde_json::Value {
        let active_id = self.active_project();
        let projects: Vec<serde_json::Value> = self
            .project_tabs
            .iter()
            .map(|name| {
                let draft = if name == active_id {
                    serde_json::json!({
                        "input": active_input, "cursor": active_cursor,
                        "scroll": active_scroll, "reasoning_folded": active_reasoning_folded,
                    })
                } else {
                    self.drafts
                        .get(name)
                        .map(|d| {
                            serde_json::json!({
                                "input": d.input, "cursor": d.cursor,
                                "scroll": d.scroll, "reasoning_folded": d.reasoning_folded,
                            })
                        })
                        .unwrap_or_default()
                };
                let layout = if name == active_id {
                    Some(active_layout.clone())
                } else {
                    self.drafts.get(name).and_then(|d| d.layout.clone())
                };
                let subtabs = self.subtabs_for(name);
                let is_default_main =
                    subtabs.len() == 1 && subtabs[0].kind == SubTabKind::Main && subtabs[0].concurrency == 1;
                serde_json::json!({
                    "name": name, "draft": draft, "metadata": self.project_metadata.get(name), "layout": layout,
                    "subtabs": (!is_default_main).then_some(&subtabs),
                    "active_subtab": (!is_default_main).then(|| self.active_subtab_index(name)),
                })
            })
            .collect();
        serde_json::json!({
            "schema_version": 3, "scheduled_inputs": scheduled_inputs, "workspace": self.project_workspace,
            "projects": self.project_tabs, "active": self.active_project, "project_name": active_id,
            "metadata": self.project_metadata, "session_cursors": self.project_session_cursors,
            "project_state": projects,
        })
    }

    pub fn restore_checkpoint(
        &mut self,
        value: &serde_json::Value,
    ) -> Option<(String, usize, bool)> {
        if serde_json::to_vec(value).ok()?.len() > MAX_PROJECT_CHECKPOINT_BYTES {
            return None;
        }
        let workspace = match value.get("workspace").filter(|v| !v.is_null()) {
            Some(v) => Some(ProjectWorkspace::from_json_bytes(&serde_json::to_vec(v).ok()?).ok()?),
            None => None,
        };
        let mut names = Vec::new();
        for name in value
            .get("projects")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str())
        {
            let t = name.trim();
            if !t.is_empty() && !names.iter().any(|n: &String| n == t) {
                names.push(t.to_owned());
            }
        }
        if names.is_empty() || names.len() > MAX_PROJECT_TABS {
            return None;
        }
        let active = value.get("active").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if let Some(w) = workspace.as_ref() {
            let mismatch = names.len() != w.tabs().len()
                || names
                    .iter()
                    .any(|id| !w.tabs().iter().any(|t| t.id().as_str() == id))
                || names.get(active).map(String::as_str) != w.active().map(|t| t.id().as_str())
                || w.tabs().iter().any(|t| {
                    value["metadata"][t.id().as_str()]["cwd"].as_str() != t.cwd().to_str()
                });
            if mismatch {
                return None;
            }
        }
        self.project_workspace = workspace;
        self.project_tabs = names;
        self.active_project = active.min(self.project_tabs.len() - 1);
        self.project_metadata = value
            .get("metadata")
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .unwrap_or_default();
        self.project_session_cursors = value
            .get("session_cursors")
            .and_then(|c| serde_json::from_value(c.clone()).ok())
            .unwrap_or_default();
        self.project_session_cursors.retain(|k, c| {
            self.project_tabs.iter().any(|p| p == k)
                && !c.session_id.is_empty()
                && c.session_id.len() <= 128
        });
        self.host_subtabs.clear();
        self.fallback_subtabs.clear();
        self.drafts.clear();
        for name in &self.project_tabs {
            self.project_metadata.entry(name.clone()).or_default();
            self.drafts.entry(name.clone()).or_default();
        }
        let mut active_draft = (String::new(), 0usize, true);
        let active_name = self.active_project().to_owned();
        for entry in value
            .get("project_state")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let Some(name) = entry.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if !self.project_tabs.iter().any(|p| p == name) {
                continue;
            }
            if let Some(d) = entry.get("draft") {
                let (input, folded, scroll) = (
                    d["input"].as_str().unwrap_or_default(),
                    d["reasoning_folded"].as_bool().unwrap_or(true),
                    d["scroll"].as_u64().unwrap_or(0) as usize,
                );
                let cursor = (d["cursor"].as_u64().unwrap_or(0) as usize).min(input.len());
                if let Some(saved) = self.drafts.get_mut(name) {
                    (saved.scroll, saved.reasoning_folded) = (scroll, folded);
                    if input.len() <= MAX_MESSAGE_BYTES {
                        saved.input = input.to_owned();
                        saved.cursor = cursor;
                    }
                }
                if name == active_name && input.len() <= MAX_MESSAGE_BYTES {
                    active_draft = (input.to_owned(), cursor, folded);
                }
            }
            let schema_ver = value
                .get("schema_version")
                .and_then(|v| v.as_u64())
                .unwrap_or(3);
            if schema_ver >= 3
                && let Some(layout) = entry
                    .get("layout")
                    .and_then(|l| serde_json::from_value::<LayoutModel>(l.clone()).ok())
                && let Some(saved) = self.drafts.get_mut(name)
            {
                saved.layout = Some(layout);
            }
            if self.project_workspace.is_none()
                && let Some(meta) = entry
                    .get("metadata")
                    .and_then(|m| serde_json::from_value::<ProjectTabMetadata>(m.clone()).ok())
            {
                self.project_metadata.insert(name.to_owned(), meta);
            }
            if let Some(subtabs) = entry
                .get("subtabs")
                .and_then(|s| serde_json::from_value::<Vec<SubTab>>(s.clone()).ok())
            {
                let bounded: Vec<SubTab> = subtabs
                    .into_iter()
                    .take(MAX_PROJECT_SUBTABS)
                    .filter(|t| !t.name.is_empty() && t.name.len() <= 128)
                    .collect();
                if !bounded.is_empty() {
                    let act = (entry
                        .get("active_subtab")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize)
                        .min(bounded.len() - 1);
                    self.fallback_subtabs
                        .insert(name.to_owned(), (bounded, act));
                }
            }
        }
        Some(active_draft)
    }
}

/// Optional config-owned layout & project checkpoint bridge.
#[derive(Debug, Default)]
pub(crate) struct TuiLayoutPersistence {
    paths: Option<crate::config::ConfigPaths>,
    profile: Option<String>,
    pub disabled: bool,
}

impl TuiLayoutPersistence {
    pub fn discover(requested_profile: Option<String>) -> Self {
        let Ok(paths) = crate::config::ConfigPaths::discover() else {
            return Self::default();
        };
        let profile = requested_profile.or_else(|| active_layout_profile(&paths));
        Self {
            paths: Some(paths),
            profile,
            disabled: false,
        }
    }

    pub fn restore(&self, state: &mut crate::tui::TuiState) -> Result<(), String> {
        let Some(paths) = self.paths.as_ref() else {
            return Ok(());
        };
        let prefs = crate::config::load_layout_preferences(paths).map_err(|e| e.to_string())?;
        let model = prefs
            .model_for(self.profile.as_deref(), TabId::Project)
            .map_err(|e| e.to_string())?;
        state.restore_workspace_layouts([model]);
        let project_path = paths.project_tabs_path();
        if project_path.try_exists().map_err(|e| e.to_string())? {
            use std::io::Read;
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(&project_path).map_err(|e| e.to_string())?;
            if !file.metadata().map_err(|e| e.to_string())?.is_file() {
                return Err("project checkpoint must be a regular file".into());
            }
            let mut bytes = Vec::new();
            file.take((MAX_PROJECT_CHECKPOINT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > MAX_PROJECT_CHECKPOINT_BYTES {
                return Err("project checkpoint too large".into());
            }
            let value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid project checkpoint: {e}"))?;
            if !state.restore_project_checkpoint(&value) {
                return Err("invalid project checkpoint".into());
            }
        }
        Ok(())
    }

    pub fn save(&mut self, state: &crate::tui::TuiState) -> Result<(), String> {
        if self.disabled {
            return Ok(());
        }
        let Some(paths) = self.paths.as_ref() else {
            return Ok(());
        };
        let mut prefs = crate::config::load_layout_preferences(paths).map_err(|e| e.to_string())?;
        let mut changed = false;
        let reset_tabs = state.layout_reset_tabs();
        for tab in reset_tabs.iter().copied() {
            changed |= prefs
                .reset_tab(self.profile.as_deref(), tab)
                .map_err(|e| e.to_string())?;
        }
        let active_layout = state.active_project_workspace().clone();
        if !reset_tabs.contains(&active_layout.tab) {
            changed |= prefs
                .set_model(self.profile.as_deref(), &active_layout)
                .map_err(|e| e.to_string())?;
        }
        if changed {
            crate::config::save_layout_preferences(paths, &prefs).map_err(|e| e.to_string())?;
        }
        self.save_project_checkpoint(state)
    }

    pub fn save_project_checkpoint(&self, state: &crate::tui::TuiState) -> Result<(), String> {
        let Some(paths) = self.paths.as_ref() else {
            return Ok(());
        };
        let bytes =
            serde_json::to_vec_pretty(&state.project_checkpoint()).map_err(|e| e.to_string())?;
        atomic_project_checkpoint_write(&paths.project_tabs_path(), &bytes)
    }

    pub fn disable(&mut self) {
        self.disabled = true;
    }
}

pub(crate) fn atomic_project_checkpoint_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_PROJECT_CHECKPOINT_BYTES {
        return Err(format!(
            "project checkpoint exceeds {MAX_PROJECT_CHECKPOINT_BYTES} bytes"
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::config::atomic_write_if_changed(path, bytes)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn active_layout_profile(paths: &crate::config::ConfigPaths) -> Option<String> {
    let candidate = std::env::var("ZENPI_PROFILE").ok().or_else(|| {
        crate::config::load_config(paths)
            .ok()
            .and_then(|c| c.default_profile)
    })?;
    let valid = !candidate.is_empty()
        && candidate.len() <= 128
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    valid.then_some(candidate)
}

fn next_unique_name(base: &str, existing: &[&str]) -> String {
    let stem = match base.trim() {
        "" => "tab",
        s => s,
    };
    if !existing.contains(&stem) {
        return stem.to_owned();
    }
    (2..1024)
        .map(|n| format!("{stem}-{n}"))
        .find(|c| !existing.iter().any(|e| *e == c))
        .unwrap_or_else(|| format!("{stem}-next"))
}

fn isolated_subtab_root(base: &Path, tabs: &[SubTab], name: &str) -> PathBuf {
    let parent = base.join(".zenpi-workspaces");
    let mut candidate = parent.join(name);
    let mut suffix = 1u32;
    while candidate.as_path() == base || tabs.iter().any(|tab| tab.workspace_root() == candidate) {
        candidate = parent.join(format!("{name}-{suffix}"));
        suffix += 1;
    }
    candidate
}

pub(crate) fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn inline_token(value: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        let next = if ch.is_control() { ' ' } else { ch };
        if out.len() + next.len_utf8() > max_bytes {
            break;
        }
        out.push(next);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_store_projects_chrome_and_rail_from_single_source() {
        let mut store = WorkspaceStore::default();
        assert!(store.open_project_tab("alpha".into()));
        assert!(store.rename_project_display(1, "Alpha Core"));
        assert!(store.subtab_add_in_place("alpha", Some("scratch".into())));
        let (ws, act_ws, pages, act_pg, _) = store.project_chrome_parts(&[], |_| 0);
        assert_eq!(
            (ws.len(), act_ws, ws[1].label.as_str()),
            (2, 1, "Alpha Core")
        );
        assert_eq!(
            (pages.len(), act_pg, pages[1].label.as_str()),
            (2, 1, "scratch")
        );
        let (machines, rail_ws) = store.project_rail_parts(&[], |_| 0, Some("alpha"));
        assert_eq!(machines.len(), 1);
        assert!(
            rail_ws
                .iter()
                .any(|w| w.is_linked_worktree && w.label == "scratch")
        );
    }

    #[test]
    fn workspace_checkpoint_round_trips_projects_and_subtabs() {
        let mut store = WorkspaceStore::default();
        assert!(store.open_project_tab("beta".into()));
        assert!(store.subtab_add_in_place("beta", Some("review".into())));
        let json = store.checkpoint_json(
            "draft text",
            5,
            3,
            false,
            &LayoutModel::new(TabId::Project),
            &serde_json::json!([]),
        );
        let mut restored = WorkspaceStore::default();
        let (input, cursor, folded) = restored.restore_checkpoint(&json).expect("restore");
        assert_eq!((input.as_str(), cursor, folded), ("draft text", 5, false));
        assert_eq!(
            (
                restored.active_project(),
                restored.subtabs_for("beta").len()
            ),
            ("beta", 2)
        );
    }
}
