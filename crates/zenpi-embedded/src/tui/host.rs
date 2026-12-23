//! Per-project runtime owner pool adapter, input-queue controls, background
//! streaming buffers, and agent synchronization (`ZPT-009`).
//!
//! Zero LAN ARP probing, zero Gantt worker, zero 5-second CPU/RAM auto-polling,
//! zero `/synergy` command, and zero sibling-leaf SSH imports.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::approval::ApprovalMode;
use crate::backend::ProviderEvent;
use crate::core::{Agent, AgentError, AgentEvent, AgentPhase, ProcessResult, Turn, TurnRole};
use crate::input_queue::{InputPort, InputQueueReply, InputStatus, InputTicket};
use crate::project_workspace::{
    NewSessionCommit, NewSessionPlan, ProjectOwnerPool, ProjectWorkspace,
};
use crate::protocol::{InputQueueAction, InputQueueRequest, PROTOCOL_VERSION};
use crate::runtime::{
    BackgroundRunner, CancellationToken, JobId, JobOutcome, RuntimeConfig, RuntimeEvent,
};
use crate::session::SessionStore;
use crate::slash::SessionAction;
#[cfg(feature = "remote")]
use crate::slash::{self, SlashCommand};
use crate::tui::app::{
    MAX_TUI_PROVIDER_BYTES, MAX_TUI_PROVIDER_EVENTS, MessageRole, ToolRunStatus, TuiScheduledInput,
    TuiState, bound_text,
};
use crate::tui::slash::bounded_display;
use crate::tui::workspace::{ProjectIntent, ProjectTabMetadata, inline_token};
use crate::view_model::ViewEvent;
use crate::worktree::subtab::SubtabState;

const MAX_TUI_PENDING_INPUTS: usize = 16;
const MAX_TUI_PENDING_INPUT_BYTES: usize = 256 * 1024;

/// Authoritative per-project runtime owner pool adapter (`tests/remote_workspace.rs` compatible).
pub struct ProjectRuntimeHost {
    pub(crate) pool: ProjectOwnerPool,
    #[cfg(feature = "remote")]
    pub(crate) worktrees: crate::worktree::worktree_host::WorktreeHost,
}

impl ProjectRuntimeHost {
    pub fn new(state: &mut TuiState, agent: Arc<Mutex<Agent>>) -> Result<Self, String> {
        let owner = agent.lock().map_err(|_| "agent lock poisoned")?;
        state.initialize_project_workspace(&owner)?;
        let cwd = owner
            .attachment_workspace_root()
            .unwrap_or_else(|| std::path::Path::new(&owner.session().header().cwd))
            .to_path_buf();
        let actual = ProjectWorkspace::default()
            .with_directory(Some(&cwd), &cwd)
            .map_err(|e| e.to_string())?
            .0;
        let actual_id = actual.active().unwrap().id().as_str().to_owned();
        let wanted = state.active_project().to_owned();
        let metadata = ProjectTabMetadata::from_session(owner.session());
        drop(owner);
        let mut host = Self {
            pool: ProjectOwnerPool::new(Arc::clone(&agent))?,
            #[cfg(feature = "remote")]
            worktrees: crate::worktree::worktree_host::WorktreeHost::default(),
        };
        state.set_auto_approve(host.pool.auto_approve());
        if state.project_index(&actual_id).is_none() {
            let ws = state
                .workspace
                .project_workspace
                .as_ref()
                .unwrap()
                .with_directory(Some(&cwd), &cwd)
                .map_err(|e| e.to_string())?
                .0;
            state.workspace.project_workspace = Some(ws);
            state.open_project_tab(actual_id.clone());
        }
        state
            .workspace
            .project_metadata
            .insert(actual_id.clone(), metadata);
        if wanted != actual_id {
            let index = state.project_index(&wanted).unwrap();
            if let Err(err) = host.apply(state, ProjectIntent::Select(index)) {
                state.select_project_tab(state.project_index(&actual_id).unwrap());
                let w = state.workspace.project_workspace.as_ref().unwrap();
                let id = w
                    .tabs()
                    .iter()
                    .find(|t| t.id().as_str() == actual_id)
                    .unwrap()
                    .id();
                state.workspace.project_workspace =
                    Some(w.with_active(id).map_err(|e| e.to_string())?);
                state.push_message(
                    MessageRole::Error,
                    format!("Saved project could not be restored: {err}"),
                );
            }
        }
        let saved = saved_session_paths(state);
        host.pool.publish(
            state
                .workspace
                .project_workspace
                .clone()
                .ok_or("missing project workspace")?,
            &saved,
        )?;
        Ok(host)
    }

    pub fn restore_shared_workspace(&mut self, state: &mut TuiState) -> Result<(), String> {
        if self.pool.restore_checkpoint()? {
            let prev_paths = saved_session_paths(state);
            let workspace = self.pool.workspace().clone();
            let wanted = workspace
                .active()
                .ok_or("no saved active project")?
                .id()
                .as_str()
                .to_owned();
            reconcile_workspace_tabs(state, &workspace, self.pool.sessions());
            state.select_project_tab(
                state
                    .project_index(&wanted)
                    .ok_or("missing restored project")?,
            );
            state.workspace.project_workspace = Some(workspace);
            if let Ok(ag) = self.pool.active().lock() {
                sync_state_from_owner(state, &ag, &prev_paths);
            }
        } else {
            self.pool
                .publish(self.pool.workspace().clone(), &Default::default())?;
        }
        for tab in self.pool.workspace().tabs().to_vec() {
            let id = tab.id().as_str();
            if !self.pool.has_subtab_state(id) {
                let (legacy, active) = state.workspace.legacy_subtabs_for(id);
                self.pool.migrate_legacy_subtabs(id, &legacy, active)?;
            }
            self.restore_subtab_view(state, id)?;
        }
        state.workspace.checkpoint_dirty = true;
        state.sync_synergy_chrome();
        Ok(())
    }

    pub(crate) fn restore_subtab_view(
        &self,
        state: &mut TuiState,
        project: &str,
    ) -> Result<(), String> {
        state
            .workspace
            .set_host_subtabs(project, self.pool.subtab_state(project)?);
        state.sync_synergy_chrome();
        Ok(())
    }

    pub fn sync_subtab_view(&mut self, state: &mut TuiState) -> Result<(), String> {
        for tab in self.pool.workspace().tabs().to_vec() {
            let id = tab.id().as_str();
            let before = self.pool.subtab_state(id)?;
            let mut next = if let Some(h) = state.workspace.host_subtabs.get(id).cloned() {
                h
            } else {
                let (legacy, active) = state.workspace.legacy_subtabs_for(id);
                let mut m = SubtabState::migrate(id, tab.cwd(), &legacy, active)?;
                m.revision = before.revision;
                m
            };
            if next == before {
                continue;
            }
            next.revision = before
                .revision
                .checked_add(1)
                .ok_or("subtab revision exhausted")?;
            if let Err(err) = self.pool.commit_subtabs(id, before.revision, next) {
                self.restore_subtab_view(state, id)?;
                return Err(err);
            }
            self.restore_subtab_view(state, id)?;
        }
        Ok(())
    }

    pub fn host_subtab_state(&self, project: &str) -> Result<SubtabState, String> {
        self.pool.subtab_state(project)
    }
    pub fn active(&self, state: &TuiState) -> Arc<Mutex<Agent>> {
        self.pool
            .owner(state.active_project())
            .expect("committed project owner")
    }

    #[cfg(feature = "remote")]
    pub fn remote_workspace_identity(&self) -> (&str, u64) {
        (self.pool.workspace_owner(), self.pool.workspace_revision())
    }
    #[cfg(feature = "remote")]
    pub fn poll_remote_workers(&mut self) {
        self.worktrees.poll(&mut self.pool);
    }
    #[cfg(feature = "remote")]
    pub fn remote_workers_busy(&self, project: &str) -> bool {
        self.worktrees.busy(project)
    }
    #[cfg(not(feature = "remote"))]
    pub fn remote_workers_busy(&self, _project: &str) -> bool {
        false
    }
    #[cfg(feature = "remote")]
    pub fn shutdown_remote_workers(&mut self, deadline: Instant) {
        std::mem::take(&mut self.worktrees).shutdown(&self.pool, deadline);
    }

    #[cfg(feature = "remote")]
    fn selected_host_subtab(&self, state: &TuiState) -> Result<String, ()> {
        use crate::worktree::subtab::SubtabKind;
        let tabs = self
            .pool
            .subtab_state(state.active_project())
            .map_err(|_| ())?;
        let subtabs = state.subtabs();
        let sel = subtabs.get(state.active_subtab()).ok_or(())?;
        let act = tabs
            .tabs
            .iter()
            .find(|t| t.id == tabs.active_id)
            .ok_or(())?;
        if std::path::Path::new(&sel.root) != act.root
            || SubtabKind::from(&sel.kind) != act.kind
            || sel.name != act.name
        {
            return Err(());
        }
        Ok(tabs.active_id)
    }

    #[cfg(feature = "remote")]
    pub fn dispatch_local_worktree_status(&self, state: &mut TuiState, input: &str) -> bool {
        if !matches!(slash::parse(input), Ok(Some(SlashCommand::Status))) {
            return false;
        }
        let result = self.selected_host_subtab(state).and_then(|tab| {
            self.worktrees
                .local_status(&self.pool, state.active_project(), &tab)
                .map_err(|_| ())
        });
        match result {
            Ok(tasks) if tasks.is_empty() => return false,
            Ok(tasks) => {
                let mut lines = vec![format!("Worktree tasks ({}):", tasks.len())];
                for t in tasks {
                    let phase = serde_json::to_value(t.state)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown_outcome".into());
                    let suffix = if t.runtime_active {
                        " (runtime active)"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "{} / {}: {phase}{suffix}",
                        t.device,
                        crate::security::redact_text(&t.request, &[]),
                    ));
                }
                state.push_message(MessageRole::System, lines.join("\n"));
                state.set_status("Worktree status inspected");
            }
            Err(_) => state.set_status("Worktree status unavailable; no task outcome inferred"),
        }
        true
    }

    #[cfg(feature = "remote")]
    pub fn cancel_active_worktree_tasks(&mut self, state: &mut TuiState) -> bool {
        let project = state.active_project().to_owned();
        if !self.worktrees.busy(&project) {
            return false;
        }
        let result = self.selected_host_subtab(state).and_then(|tab| {
            self.worktrees
                .cancel_local(&self.pool, &project, &tab)
                .map_err(|_| ())
        });
        match result {
            Ok(r) if r.requested == 0 && r.deferred == 0 => return false,
            Ok(r) => state.set_status(format!(
                "Worktree interrupt requested for {} task(s); {} not admitted; waiting for task exit",
                r.requested, r.deferred
            )),
            Err(_) => state.set_status("Worktree interrupt unavailable; task ownership retained"),
        }
        true
    }

    #[cfg(feature = "remote")]
    pub fn dispatch_local_worktree_cancel(&mut self, state: &mut TuiState, input: &str) -> bool {
        if !self.remote_workers_busy(state.active_project())
            || !matches!(slash::parse(input), Ok(Some(SlashCommand::Cancel)))
        {
            return false;
        }
        state.push_message(MessageRole::User, input);
        if !self.cancel_active_worktree_tasks(state) {
            state.set_status("No running worktree task in the selected tab");
        }
        true
    }

    #[cfg(feature = "remote")]
    pub(crate) fn cancel_remote_worker(
        &mut self,
        registry: &crate::remote::auth::DeviceRegistry,
        device: &crate::remote::auth::AuthenticatedDevice,
        request: &crate::remote::protocol::Envelope,
    ) -> Option<crate::remote::protocol::Envelope> {
        self.worktrees
            .cancel(&mut self.pool, registry, device, request)
    }

    #[cfg(feature = "remote")]
    pub fn dispatch_remote(
        &mut self,
        state: &mut TuiState,
        registry: &crate::remote::auth::DeviceRegistry,
        device: &crate::remote::auth::AuthenticatedDevice,
        request: crate::remote::protocol::Envelope,
        admitted: &std::collections::BTreeSet<String>,
    ) -> crate::remote::protocol::Envelope {
        crate::tui::remote::dispatch_remote_request(
            self, state, registry, device, request, admitted,
        )
    }

    pub fn resume_session(
        &mut self,
        state: &mut TuiState,
        action: &SessionAction,
    ) -> Result<serde_json::Value, String> {
        if state.is_busy() {
            return Err("session cannot be opened while the project is busy".into());
        }
        let id = state.active_project().to_owned();
        let owner = self.pool.owner(&id).ok_or("project not found")?;
        let mut ag = owner
            .try_lock()
            .map_err(|_| "session cannot be opened while the agent is busy")?;
        let commit = |s: &SessionStore| {
            self.pool
                .commit_resumed_session(&id, s)
                .map_err(AgentError::InvalidTurn)
        };
        let data = match action {
            SessionAction::Open { path } => {
                crate::headless::open_session_path_with_commit(&mut ag, path, commit)?
            }
            SessionAction::ResumeLast => {
                crate::headless::resume_last_session_view_with_commit(&mut ag, commit)?
            }
            _ => return Err("expected session open or resume-last".into()),
        };
        self.pool.refresh_owner_control(&id, &ag);
        let mode = state
            .project_metadata(&id)
            .map(|m| m.approval_mode)
            .unwrap_or_default();
        let mut meta = ProjectTabMetadata::from_session(ag.session());
        meta.approval_mode = mode;
        state.set_active_project_metadata(meta);
        reload_state_from_agent(state, &ag);
        state.refresh_transcript_status(&ag);
        Ok(data)
    }

    pub fn apply(&mut self, state: &mut TuiState, intent: ProjectIntent) -> Result<(), String> {
        let current = state
            .workspace
            .project_workspace
            .as_ref()
            .ok_or("project host is not initialized")?;
        let base = current.active().ok_or("no active project")?.cwd();
        let workspace = match &intent {
            ProjectIntent::Open(path) => {
                current
                    .with_directory(Some(path), base)
                    .map_err(|e| e.to_string())?
                    .0
            }
            ProjectIntent::Select(index) => {
                let key = state
                    .project_tabs()
                    .get(*index)
                    .ok_or("project not found")?;
                let tab = current
                    .tabs()
                    .iter()
                    .find(|t| t.id().as_str() == key)
                    .ok_or("project not found")?;
                current.with_active(tab.id()).map_err(|e| e.to_string())?
            }
            ProjectIntent::Close(key) => {
                if let Some(owner) = self.pool.owner(key) {
                    let guard = owner
                        .try_lock()
                        .map_err(|_| "Project is running; wait or cancel before closing.")?;
                    if guard.phase() == AgentPhase::Running {
                        return Err("Project is running".into());
                    }
                }
                let tab = current
                    .tabs()
                    .iter()
                    .find(|t| t.id().as_str() == key)
                    .ok_or("project not found")?;
                current
                    .without_project(tab.id())
                    .map_err(|e| e.to_string())?
            }
        };
        let id = workspace
            .active()
            .ok_or("no active project")?
            .id()
            .as_str()
            .to_owned();
        let saved = saved_session_paths(state);
        self.pool.publish(workspace.clone(), &saved)?;
        if let Ok(ag) = self.pool.active().try_lock() {
            state
                .workspace
                .project_metadata
                .insert(id.clone(), ProjectTabMetadata::from_session(ag.session()));
        }
        if let Some(index) = state.project_index(&id) {
            state.select_project_tab(index);
        } else {
            state.open_project_tab(id);
        }
        if let ProjectIntent::Close(key) = &intent {
            state.close_project_tab(key);
        }
        state.workspace.project_workspace = Some(workspace);
        state.workspace.checkpoint_dirty = true;
        if let Ok(ag) = self.active(state).try_lock() {
            sync_state_from_owner(state, &ag, &saved);
        }
        state.sync_synergy_chrome();
        Ok(())
    }
}

#[cfg(feature = "remote")]
impl Drop for ProjectRuntimeHost {
    fn drop(&mut self) {
        self.shutdown_remote_workers(Instant::now() + crate::runtime::DEFAULT_SHUTDOWN_GRACE);
    }
}

fn sync_state_from_owner(
    state: &mut TuiState,
    agent: &Agent,
    prev_paths: &BTreeMap<String, PathBuf>,
) {
    let changed = state
        .project_session_cursor(state.active_project())
        .map_or_else(
            || {
                prev_paths
                    .get(state.active_project())
                    .is_some_and(|p| p.as_path() != agent.session().path())
            },
            |(sid, _)| sid != agent.session().session_id(),
        );
    state.set_active_project_metadata(ProjectTabMetadata::from_session(agent.session()));
    state.refresh_session_snapshot(agent.session());
    state.refresh_transcript_status(agent);
    if changed || state.messages.is_empty() {
        reload_state_from_agent(state, agent);
    }
}

pub(crate) fn saved_session_paths(state: &TuiState) -> BTreeMap<String, PathBuf> {
    state
        .workspace
        .project_metadata
        .iter()
        .filter_map(|(id, m)| {
            m.session_path
                .as_ref()
                .map(|p| (id.clone(), PathBuf::from(p)))
        })
        .collect()
}

pub(crate) fn reconcile_workspace_tabs(
    state: &mut TuiState,
    workspace: &ProjectWorkspace,
    sessions: &BTreeMap<String, PathBuf>,
) {
    for tab in workspace.tabs() {
        let id = tab.id().as_str().to_owned();
        if state.project_index(&id).is_none() {
            state.open_project_tab(id.clone());
        }
        let meta = state
            .workspace
            .project_metadata
            .entry(id.clone())
            .or_default();
        meta.cwd = tab.cwd().display().to_string();
        meta.session_path = sessions.get(&id).map(|p| p.display().to_string());
    }
    for id in state.project_tabs().to_vec() {
        if !workspace.tabs().iter().any(|t| t.id().as_str() == id) {
            state.close_project_tab(&id);
        }
    }
}

/// Outstanding input-queue control tickets (Agent owns durable queue).
#[derive(Default)]
pub struct TuiInputControls {
    pub(crate) ports: HashMap<String, InputPort>,
    pub(crate) pending: Vec<(String, String, InputTicket)>,
    serial: u64,
}

impl TuiInputControls {
    pub fn remember_owner(&mut self, project: &str, agent: &Agent) {
        self.ports.insert(project.to_owned(), agent.input_port());
    }

    #[cfg(feature = "remote")]
    pub(crate) fn has_pending(&self, project: &str) -> bool {
        self.pending.iter().any(|(p, _, _)| p == project)
    }

    fn next_id(&mut self) -> String {
        self.serial = self.serial.saturating_add(1);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("tui-{now}-{}", self.serial)
    }

    pub fn submit(
        &mut self,
        state: &mut TuiState,
        owner: &Arc<Mutex<Agent>>,
        action: InputQueueAction,
        original: String,
    ) {
        if let InputQueueAction::Enqueue { text, .. } | InputQueueAction::Edit { text, .. } =
            &action
            && let Err(err) = crate::slash_actions::plain_queue_input(text)
        {
            Self::show_result(state, Err(err), original);
            return;
        }
        let (project, id) = (state.active_project().to_owned(), self.next_id());
        let result = match owner.try_lock() {
            Ok(mut ag) => {
                self.remember_owner(&project, &ag);
                let req = InputQueueRequest {
                    schema_version: PROTOCOL_VERSION,
                    id,
                    kind: "input_queue".into(),
                    session_id: ag.session().session_id().to_owned(),
                    input_queue: action,
                };
                Some(ag.input_queue_request(req).map_err(|e| e.to_string()))
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if self.pending.len() >= 32 {
                    Some(Err(
                        "Input control capacity exceeded; draft unchanged".into()
                    ))
                } else if let Some(port) = self.ports.get(&project) {
                    let req = InputQueueRequest {
                        schema_version: PROTOCOL_VERSION,
                        id,
                        kind: "input_queue".into(),
                        session_id: port.session_id(),
                        input_queue: action,
                    };
                    match port.submit(req) {
                        Ok(ticket) => {
                            self.pending.push((project, original.clone(), ticket));
                            state.push_message(
                                MessageRole::System,
                                "Input update pending; awaiting durable owner receipt",
                            );
                            None
                        }
                        Err(err) => Some(Err(err)),
                    }
                } else {
                    Some(Err(
                        "Current project input owner unavailable; draft unchanged".into(),
                    ))
                }
            }
            Err(_) => Some(Err("Input owner lock poisoned".into())),
        };
        if let Some(res) = result {
            Self::show_result(state, res, original);
        }
    }

    fn show_result(
        state: &mut TuiState,
        result: Result<InputQueueReply, String>,
        original: String,
    ) {
        match result {
            Ok(reply) => {
                state.update_input_queue(&reply);
                let line = |input: &crate::input_queue::QueuedInput| {
                    let st = match input.status {
                        InputStatus::Received => "received",
                        InputStatus::Applied => "applied",
                        InputStatus::Cancelled => "cancelled",
                    };
                    format!(
                        "{} · {} · rev {} · {:?}\n{}",
                        input.id,
                        st,
                        input.revision,
                        input.kind,
                        inline_token(&input.text, 120)
                    )
                };
                let desc = match &reply {
                    InputQueueReply::Input { input, duplicate } => format!(
                        "{}{}",
                        line(input),
                        if *duplicate {
                            "\nDuplicate receipt; no second enqueue"
                        } else {
                            ""
                        }
                    ),
                    InputQueueReply::Page {
                        inputs,
                        next_sequence,
                    } => {
                        let mut text = if inputs.is_empty() {
                            "Queue empty".to_owned()
                        } else {
                            inputs.iter().map(line).collect::<Vec<_>>().join("\n")
                        };
                        if let Some(cur) = next_sequence {
                            text.push_str(&format!("\nNext: /input list {cur}"));
                        }
                        text
                    }
                    InputQueueReply::Modes { steer, follow_up } => {
                        format!("Modes: steer {steer:?}; follow-up {follow_up:?}")
                    }
                };
                state.push_message(
                    MessageRole::System,
                    format!("Input owner confirmed:\n{desc}"),
                );
            }
            Err(err) => {
                state.push_message(MessageRole::Error, format!("Input update rejected: {err}"));
                state.set_rejected_input(original);
            }
        }
    }

    pub fn poll(&mut self, state: &mut TuiState) -> bool {
        self.ports.retain(|p, _| state.project_index(p).is_some());
        let visible = state.active_project().to_owned();
        let (mut changed, mut i) = (false, 0);
        while i < self.pending.len() {
            let res = match self.pending[i].2.try_recv() {
                Ok(res) => res,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(_) => Err("Input owner disconnected before confirmation".into()),
            };
            let (project, original, _) = self.pending.remove(i);
            if let Some(idx) = state.project_index(&project) {
                state.select_project_tab(idx);
                Self::show_result(state, res, original);
                changed = true;
            }
        }
        if let Some(idx) = state.project_index(&visible) {
            state.select_project_tab(idx);
        }
        changed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TuiRequestKind {
    Model,
    UserShell,
    ResourceControl,
}

pub(crate) enum TuiJobResult {
    Model(ProcessResult),
    UserShell(serde_json::Value),
    ResourceControl(serde_json::Value),
}

pub(crate) struct TuiRequest {
    pub owner: Option<Arc<Mutex<Agent>>>,
    pub text: String,
    pub kind: TuiRequestKind,
    #[cfg(feature = "remote")]
    pub remote_prompt: bool,
    #[cfg(feature = "remote")]
    pub remote_identity: Option<(crate::remote::protocol::Envelope, String)>,
    #[cfg(feature = "remote")]
    pub local_preview_project: Option<String>,
    pub execution: Option<Result<crate::worktree::subtab::SubtabExecution, String>>,
    pub provider_events: Arc<Mutex<TuiProviderEventBuffer>>,
}

impl TuiRequest {
    pub fn with_kind(
        text: String,
        kind: TuiRequestKind,
    ) -> (Self, Arc<Mutex<TuiProviderEventBuffer>>) {
        let provider_events = Arc::new(Mutex::new(TuiProviderEventBuffer::default()));
        (
            Self {
                owner: None,
                text,
                kind,
                #[cfg(feature = "remote")]
                remote_prompt: false,
                #[cfg(feature = "remote")]
                remote_identity: None,
                #[cfg(feature = "remote")]
                local_preview_project: None,
                execution: None,
                provider_events: Arc::clone(&provider_events),
            },
            provider_events,
        )
    }

    #[cfg(feature = "remote")]
    pub fn new(text: String) -> (Self, Arc<Mutex<TuiProviderEventBuffer>>) {
        Self::with_kind(text, TuiRequestKind::Model)
    }

    #[cfg(feature = "remote")]
    pub fn preview_local_model(&mut self, project: &str) {
        if self.kind == TuiRequestKind::Model && self.remote_identity.is_none() {
            self.local_preview_project = Some(project.to_owned());
        }
    }
}

/// Bounded FIFO for future TUI jobs scheduled behind an active request.
#[derive(Default)]
pub struct TuiPendingInputs {
    pub(crate) inputs: VecDeque<(TuiRequestKind, String)>,
    pub(crate) projects: VecDeque<String>,
    identities: VecDeque<(String, u64)>,
    serial: u64,
    bytes: usize,
}

impl TuiPendingInputs {
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
    }
    pub(crate) fn should_queue(
        &self,
        kind: TuiRequestKind,
        active: Option<TuiRequestKind>,
    ) -> bool {
        (kind != TuiRequestKind::Model && active.is_some())
            || active.is_some_and(|k| k != TuiRequestKind::Model)
            || !self.inputs.is_empty()
    }
    pub fn admit_prompt(&mut self, text: String, state: &mut TuiState) {
        self.admit(TuiRequestKind::Model, text, state);
    }

    pub(crate) fn admit(&mut self, kind: TuiRequestKind, text: String, state: &mut TuiState) {
        let total_bytes: usize = state.scheduled_inputs.iter().map(|e| e.text.len()).sum();
        if text.trim().is_empty()
            || self.inputs.len() >= MAX_TUI_PENDING_INPUTS
            || state.scheduled_inputs.len() >= MAX_TUI_PENDING_INPUTS
            || self.bytes.saturating_add(text.len()) > MAX_TUI_PENDING_INPUT_BYTES
            || total_bytes.saturating_add(text.len()) > MAX_TUI_PENDING_INPUT_BYTES
        {
            state.push_message(
                MessageRole::Error,
                "Input queue full or empty input; input was not submitted",
            );
            state.set_rejected_input(text);
            return;
        }
        self.serial = self.serial.saturating_add(1);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = format!("scheduled-{now}-{}", self.serial);
        self.bytes += text.len();
        self.inputs.push_back((kind, text));
        self.projects.push_back(state.active_project().to_owned());
        self.identities.push_back((id.clone(), 0));
        self.sync_projection(state);
        state.push_message(
            MessageRole::System,
            format!(
                "Input queued ({}) · scheduled {id} revision 0 · project {} · /scheduled list",
                self.inputs.len(),
                state.active_project()
            ),
        );
    }

    pub(crate) fn pop(&mut self) -> Option<(TuiRequestKind, String)> {
        let item = self.inputs.pop_front()?;
        self.projects.pop_front();
        self.identities.pop_front();
        self.bytes = self.bytes.saturating_sub(item.1.len());
        Some(item)
    }

    pub(crate) fn sync_projection(&self, state: &mut TuiState) {
        let tabs: Vec<String> = state.project_tabs().to_vec();
        state
            .scheduled_inputs
            .retain(|e| e.interrupted && tabs.contains(&e.project));
        for ((kind, text), (project, (id, revision))) in self
            .inputs
            .iter()
            .zip(self.projects.iter().zip(&self.identities))
        {
            state.scheduled_inputs.push(TuiScheduledInput {
                id: id.clone(),
                revision: *revision,
                project: project.clone(),
                kind: *kind,
                text: text.clone(),
                interrupted: false,
            });
        }
        state.workspace.checkpoint_dirty = true;
        state.dirty = true;
    }

    pub(crate) fn cancel(&mut self, state: &mut TuiState) {
        let mut count = 0;
        for i in (0..self.inputs.len()).rev() {
            if self.projects[i].is_empty() || self.projects[i] == state.active_project() {
                if let Some((_, t)) = self.inputs.remove(i) {
                    self.bytes = self.bytes.saturating_sub(t.len());
                }
                self.projects.remove(i);
                self.identities.remove(i);
                count += 1;
            }
        }
        self.sync_projection(state);
        if count > 0 {
            state.push_message(
                MessageRole::System,
                format!("Cancelled {count} queued input(s)"),
            );
        }
    }

    pub fn scheduled_command(&mut self, state: &mut TuiState, input: &str) -> bool {
        let (name, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        if name != "/scheduled" {
            return false;
        }
        let rest = rest.trim_start();
        let (verb, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        match verb {
            "" | "list" => {
                let entries: Vec<_> = state
                    .scheduled_inputs
                    .iter()
                    .filter(|e| e.project == state.active_project())
                    .collect();
                let has_unconfirmed = entries.iter().any(|e| e.interrupted);
                let note = if has_unconfirmed {
                    " (execution unconfirmed)"
                } else {
                    ""
                };
                state.push_message(
                    MessageRole::System,
                    format!(
                        "scheduled{note}:\n{}",
                        bounded_display(&serde_json::to_string(&entries).unwrap_or_default())
                    ),
                );
            }
            "cancel" => {
                let id = tail.trim();
                if let Some(pos) = self
                    .identities
                    .iter()
                    .enumerate()
                    .find(|&(i, (eid, _))| eid == id && self.projects[i] == state.active_project())
                    .map(|(i, _)| i)
                {
                    if let Some((_, t)) = self.inputs.remove(pos) {
                        self.bytes = self.bytes.saturating_sub(t.len());
                    }
                    self.projects.remove(pos);
                    self.identities.remove(pos);
                    self.sync_projection(state);
                    state.push_message(
                        MessageRole::System,
                        format!("Scheduled input cancelled: {id}"),
                    );
                } else {
                    state
                        .push_message(MessageRole::Error, format!("Unknown scheduled input: {id}"));
                }
            }
            "edit" => {
                let (id, after_id) = tail.split_once(char::is_whitespace).unwrap_or((tail, ""));
                let after_id = after_id.trim_start();
                let (rev_s, new_text) = after_id.split_once(' ').unwrap_or((after_id, ""));
                let parsed_rev = rev_s.parse::<u64>().ok();
                let pos = self
                    .identities
                    .iter()
                    .enumerate()
                    .find(|&(i, (eid, _))| eid == id && self.projects[i] == state.active_project())
                    .map(|(i, _)| i);
                if let (Some(pos), Some(expected_rev)) = (pos, parsed_rev)
                    && self.identities[pos].1 == expected_rev
                    && !new_text.trim().is_empty()
                {
                    let total_bytes: usize = state
                        .scheduled_inputs
                        .iter()
                        .map(|e| e.text.len())
                        .sum::<usize>()
                        .saturating_sub(self.inputs[pos].1.len());
                    if total_bytes.saturating_add(new_text.len()) <= MAX_TUI_PENDING_INPUT_BYTES {
                        self.bytes =
                            self.bytes.saturating_sub(self.inputs[pos].1.len()) + new_text.len();
                        self.inputs[pos].1 = new_text.to_owned();
                        self.identities[pos].1 += 1;
                        self.sync_projection(state);
                        state.push_message(
                            MessageRole::System,
                            format!("Scheduled input updated: {id}"),
                        );
                        return true;
                    }
                }
                state.push_message(
                    MessageRole::Error,
                    "Scheduled edit rejected; stale revision, unknown id, or budget exceeded",
                );
                state.set_rejected_input(input);
            }
            "retry" => {
                let id = tail.trim();
                if let Some(pos) = state.scheduled_inputs.iter().position(|e| {
                    e.id == id && e.interrupted && e.project == state.active_project()
                }) {
                    let entry = state.scheduled_inputs.remove(pos);
                    self.admit(entry.kind, entry.text, state);
                } else {
                    state.push_message(
                        MessageRole::Error,
                        format!("Unknown interrupted scheduled input: {id}"),
                    );
                }
            }
            _ => state.push_message(
                MessageRole::Error,
                "Use /scheduled list|edit|cancel|retry ...",
            ),
        }
        true
    }
}

type NewSessionResult = Result<NewSessionCommit, AgentError>;
type NewSessionResultCell = Arc<Mutex<Option<NewSessionResult>>>;
type NewSessionRequest = (Arc<Mutex<Agent>>, NewSessionPlan, NewSessionResultCell);
type NewSessionWorker = BackgroundRunner<
    NewSessionRequest,
    (),
    (),
    fn(NewSessionRequest, CancellationToken) -> Result<(), ()>,
>;

pub(crate) struct ActiveNewSession {
    id: JobId,
    project: String,
    owner: Arc<Mutex<Agent>>,
    text: String,
    cell: NewSessionResultCell,
}

pub(crate) struct NewSessionControl {
    pub worker: NewSessionWorker,
    pub active: Option<ActiveNewSession>,
}

impl NewSessionControl {
    fn run((owner, plan, cell): NewSessionRequest, token: CancellationToken) -> Result<(), ()> {
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut res = loop {
            if token.is_cancelled() {
                break Err(AgentError::Backend(crate::backend::BackendError::Cancelled));
            }
            match owner.try_lock() {
                Ok(mut ag) => break plan.execute(&mut ag, &|| token.is_cancelled()),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => break Err(AgentError::InvalidTurn("new session owner is busy".into())),
            }
        };
        if res.is_ok() {
            token.mark_completed();
        }
        if token.is_cancelled() {
            res = Err(AgentError::Backend(crate::backend::BackendError::Cancelled));
        }
        *cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        Ok(())
    }

    pub fn new() -> Self {
        Self {
            worker: BackgroundRunner::spawn(
                Self::run as fn(NewSessionRequest, CancellationToken) -> Result<(), ()>,
                RuntimeConfig {
                    max_pending: 0,
                    ..Default::default()
                },
            ),
            active: None,
        }
    }

    pub fn owns(&self, project: &str) -> bool {
        self.active.as_ref().is_some_and(|a| a.project == project)
    }

    pub fn start(
        &mut self,
        state: &mut TuiState,
        owner: Arc<Mutex<Agent>>,
        plan: NewSessionPlan,
        text: &str,
    ) -> Result<(), String> {
        if self.active.is_some() {
            return Err("another new session is being prepared".into());
        }
        let cell = Arc::new(Mutex::new(None));
        let id = self
            .worker
            .try_submit((Arc::clone(&owner), plan, Arc::clone(&cell)))
            .map_err(|e| e.to_string())?;
        self.active = Some(ActiveNewSession {
            id,
            project: state.active_project().to_owned(),
            owner,
            text: text.to_owned(),
            cell,
        });
        state.set_busy(true);
        state.set_status("Preparing new session");
        Ok(())
    }

    pub fn cancel_current(&self, state: &mut TuiState) -> bool {
        let Some(act) = self
            .active
            .as_ref()
            .filter(|a| a.project == state.active_project())
        else {
            return false;
        };
        let _ = self.worker.try_cancel(act.id);
        state.set_status("Interrupt requested");
        true
    }

    pub fn poll(
        &mut self,
        state: &mut TuiState,
        host: &mut ProjectRuntimeHost,
        inputs: &mut TuiInputControls,
    ) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.worker.try_next_event() {
            let (id, runtime_outcome) = match ev {
                RuntimeEvent::Completed { id, outcome } => (id, outcome),
                RuntimeEvent::Rejected { id, .. } => (id, JobOutcome::Failed(())),
                _ => continue,
            };
            if self.active.as_ref().is_none_or(|a| a.id != id) {
                continue;
            }
            let act = self.active.take().unwrap();
            let result = act.cell.lock().unwrap_or_else(|e| e.into_inner()).take();
            let visible = state.active_project().to_owned();
            if let Some(Ok(ref committed)) = result {
                host.pool.accept_new_session(committed);
            }
            if let Some(idx) = state.project_index(&act.project) {
                state.select_project_tab(idx);
                state.set_busy(false);
                drain_agent_tool_events(&act.owner, state);
                match (result, runtime_outcome) {
                    (Some(Ok(_)), _) => {
                        if let Ok(ag) = act.owner.try_lock() {
                            let mode = state
                                .project_metadata(&act.project)
                                .map(|m| m.approval_mode)
                                .unwrap_or_default();
                            let mut meta = ProjectTabMetadata::from_session(ag.session());
                            meta.approval_mode = mode;
                            state.set_active_project_metadata(meta);
                            reload_state_from_agent(state, &ag);
                            state.refresh_transcript_status(&ag);
                            inputs.remember_owner(&act.project, &ag);
                        }
                        state.set_status("New session ready");
                    }
                    (Some(Err(err)), _) => {
                        let msg = err.to_string();
                        if msg.contains("pending input") {
                            let (pending, attachments) =
                                crate::tui::loop_ops::inspect_pending_for_new_session(&act.owner);
                            if !pending.is_empty() || attachments > 0 {
                                state.offer_new_session_choice_with_attachments(
                                    act.project.clone(),
                                    pending,
                                    attachments,
                                );
                                state.set_status("New session needs a decision");
                            } else {
                                state.set_rejected_input(act.text);
                                state.push_message(MessageRole::Error, msg);
                                state.set_status("Request failed");
                            }
                        } else {
                            state.set_rejected_input(act.text);
                            state.push_message(MessageRole::Error, msg);
                            state.set_status("Request failed");
                        }
                    }
                    _ => {
                        state.set_rejected_input(act.text);
                        state.set_status("Interrupted");
                    }
                }
            }
            if let Some(idx) = state.project_index(&visible) {
                state.select_project_tab(idx);
            }
            changed = true;
        }
        changed
    }

    pub fn shutdown(self) {
        let _ = self.worker.shutdown_and_join();
    }
}

#[derive(Debug)]
pub(crate) enum TuiStreamEvent {
    Provider(ProviderEvent),
    Agent(AgentEvent),
}

#[derive(Debug, Default)]
pub(crate) struct TuiProviderEventBuffer {
    events: VecDeque<TuiStreamEvent>,
    bytes: usize,
    dropped: u64,
}

impl TuiProviderEventBuffer {
    pub fn push(&mut self, event: ProviderEvent, limit: usize) {
        let bytes = serialized_event_bytes(&event);
        self.push_inner(
            TuiStreamEvent::Provider(event),
            bytes,
            limit,
            MAX_TUI_PROVIDER_BYTES,
        );
    }
    pub fn push_agent(&mut self, event: AgentEvent) {
        let bytes = serialized_event_bytes(&event);
        self.push_inner(
            TuiStreamEvent::Agent(event),
            bytes,
            MAX_TUI_PROVIDER_EVENTS,
            MAX_TUI_PROVIDER_BYTES,
        );
    }
    fn push_inner(&mut self, event: TuiStreamEvent, bytes: usize, max_ev: usize, max_b: usize) {
        if max_ev > 0 && self.events.len() < max_ev && self.bytes.saturating_add(bytes) <= max_b {
            self.bytes += bytes;
            self.events.push_back(event);
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }
    pub fn take(&mut self) -> (VecDeque<TuiStreamEvent>, u64) {
        self.bytes = 0;
        (
            std::mem::take(&mut self.events),
            std::mem::take(&mut self.dropped),
        )
    }
}

fn serialized_event_bytes(event: &impl Serialize) -> usize {
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(b.len());
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut c = Counter(0);
    serde_json::to_writer(&mut c, event).map_or(usize::MAX, |()| c.0)
}

pub(crate) fn drain_agent_tool_events(shared: &Arc<Mutex<Agent>>, state: &mut TuiState) {
    let Ok(mut ag) = shared.try_lock() else {
        return;
    };
    for event in ag.take_events() {
        match event {
            AgentEvent::ToolCall { call_id, tool, .. } => state.tool_call_started(call_id, tool),
            AgentEvent::ToolResult {
                call_id, success, ..
            } => state.tool_call_finished(
                call_id,
                if success {
                    ToolRunStatus::Succeeded
                } else {
                    ToolRunStatus::Failed
                },
            ),
            _ => {}
        }
    }
    let req = InputQueueRequest {
        schema_version: PROTOCOL_VERSION,
        id: "tui-refresh-inputs".into(),
        kind: "input_queue".into(),
        session_id: ag.session().session_id().to_owned(),
        input_queue: InputQueueAction::List {
            after_sequence: None,
            limit: 32,
        },
    };
    if let Ok(reply) = ag.input_queue_request(req) {
        state.update_input_queue(&reply);
    }
    state.refresh_session_snapshot(ag.session());
    state.refresh_transcript_status(&ag);
}

pub(crate) fn drain_tui_provider_events(
    state: &mut TuiState,
    job_id: u64,
    events: &Arc<Mutex<TuiProviderEventBuffer>>,
) -> bool {
    let Ok(mut buf) = events.lock() else {
        return false;
    };
    let (events, dropped) = buf.take();
    let (mut changed, mut seq) = (false, 0u64);
    for event in events {
        changed = true;
        match event {
            TuiStreamEvent::Agent(ev) => {
                if let Ok(v) = ViewEvent::from_agent_event(seq, None, &ev) {
                    seq += 1;
                    state.apply_view_event_for_job(job_id, &v);
                }
            }
            TuiStreamEvent::Provider(ev) => {
                if matches!(ev, ProviderEvent::Completed { .. }) {
                    continue;
                }
                if let Ok(v) = ViewEvent::from_provider_event(
                    seq,
                    None,
                    Some(&format!("job-{job_id}")),
                    None,
                    &ev,
                ) {
                    seq += 1;
                    state.apply_view_event_for_job(job_id, &v);
                }
                if let ProviderEvent::Warning { message } = ev {
                    state.push_message(MessageRole::System, message);
                }
            }
        }
    }
    if dropped > 0 {
        state.push_message(MessageRole::Error, format!("Provider stream truncated: {dropped} event(s) dropped; final response remains authoritative"));
        changed = true;
    }
    changed
}

pub(crate) fn reload_state_from_agent(state: &mut TuiState, agent: &Agent) {
    let turns = match agent.selected_history() {
        Ok(turns) => turns,
        Err(err) => {
            state.push_message(MessageRole::Error, err.to_string());
            return;
        }
    };
    state.clear_messages();
    for turn in &turns {
        let role = match turn.role {
            TurnRole::User => MessageRole::User,
            TurnRole::Assistant => MessageRole::Assistant,
            TurnRole::Tool => MessageRole::Tool,
            TurnRole::System => MessageRole::System,
        };
        for text in turn_reasoning(turn) {
            state.push_message(MessageRole::Reasoning, text);
        }
        state.push_message(role, &turn.content);
    }
    state.refresh_session_snapshot(agent.session());
}

pub(crate) fn finish_turn_reasoning(state: &mut TuiState, job: u64, turn: &Turn) {
    let text = turn_reasoning(turn).join("\n");
    if text.is_empty() {
        return;
    }
    if state.reasoning_job_id == Some(job) {
        if let Some(m) = state
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.role == MessageRole::Reasoning)
        {
            m.text = bound_text(text);
            state.dirty = true;
        }
    } else {
        state.push_message(MessageRole::Reasoning, text);
        state.reasoning_job_id = Some(job);
    }
}

fn turn_reasoning(turn: &Turn) -> Vec<&str> {
    turn.metadata
        .as_ref()
        .and_then(|m| m.get("annotations"))
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter(|a| a.get("type").and_then(|v| v.as_str()) == Some("reasoning"))
        .filter_map(|a| a.get("text").and_then(|v| v.as_str()))
        .collect()
}

pub(crate) fn bind_agent_to_active_project(state: &mut TuiState, agent: &mut Agent) {
    let meta = state
        .project_metadata(state.active_project())
        .cloned()
        .unwrap_or_default();
    if let Some(path) = meta.session_path.as_deref()
        && let Err(err) = agent.resume_session(path.to_owned())
    {
        state.push_message(
            MessageRole::Error,
            format!("project session switch failed: {err}"),
        );
    }
    if !meta.cwd.trim().is_empty()
        && let Ok(ctx) = crate::tools::ToolContext::new(&meta.cwd)
    {
        agent.set_attachment_workspace(ctx);
    }
    let mode = if state.auto_approve() {
        ApprovalMode::Never
    } else {
        meta.approval_mode
    };
    agent.set_approval_policy(crate::approval::ApprovalPolicy {
        mode,
        ..Default::default()
    });
    state.refresh_session_snapshot(agent.session());
}
