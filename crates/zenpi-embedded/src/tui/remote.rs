//! Remote Android/desktop host adapter for the v4 TUI (`#[cfg(feature = "remote")]`, `ZPT-009`).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEventKind};
use ratatui::Terminal;

use crate::backend::BackendError;
use crate::core::{Agent, AgentError};
use crate::error::ZenpiError;
use crate::host_pair::{HostPairOptions, PairingHost, QrColorGuard};
use crate::pty_shell::PtyShell;
use crate::remote::auth::{AuthenticatedDevice, DeviceRegistry};
use crate::remote::command::{CancelAdmissions, PromptProgress, SteerAdmissions};
use crate::remote::host_adapter::{HostAdapter, HostReadMailbox};
use crate::remote::protocol::{Envelope, ErrorCode, ExecutionState, Message, Operation};
use crate::runtime::{BackgroundRunner, CancellationToken, JobId};
use crate::tui::app::{MessageRole, TuiState};
use crate::tui::host::{
    NewSessionControl, ProjectRuntimeHost, TuiInputControls, TuiJobResult, TuiPendingInputs,
    TuiProviderEventBuffer, TuiRequest, TuiRequestKind, reconcile_workspace_tabs,
    reload_state_from_agent,
};
use crate::tui::terminal::{LoopBackend, LoopEvents, RenderScheduler, TuiIo, run_tui_loop};
use crate::tui::workspace::ProjectTabMetadata;

const PAIRING_REDRAW: Duration = Duration::from_secs(1);

/// Launch the interactive TUI with optional remote pairing & control host.
pub fn run_async_with_remote(
    agent: Agent,
    profile: Option<String>,
    remote: Option<HostPairOptions>,
) -> Result<(), ZenpiError> {
    run_tui_loop(agent, profile, remote, TuiIo::Terminal)
}

pub(crate) struct RemoteHostBridge {
    options: Option<HostPairOptions>,
    host: Option<PairingHost>,
    mailbox: Option<HostReadMailbox>,
    pairing_visible: bool,
    pairing_drawn: Option<Instant>,
    pub progress: Arc<PromptProgress>,
    cancel_admissions: CancelAdmissions,
    steer_admissions: SteerAdmissions,
    active_remote_prompt: Option<(Envelope, String)>,
}

impl RemoteHostBridge {
    pub fn start(options: Option<HostPairOptions>) -> Result<Self, ZenpiError> {
        let mut bridge = Self {
            options: options.clone(),
            host: None,
            mailbox: None,
            pairing_visible: false,
            pairing_drawn: None,
            progress: Arc::new(PromptProgress::default()),
            cancel_admissions: CancelAdmissions,
            steer_admissions: SteerAdmissions::default(),
            active_remote_prompt: None,
        };
        if let Some(opts) = options.as_ref() {
            let (adapter, mailbox) = HostAdapter::owner_thread();
            bridge.host = Some(PairingHost::start(opts, Arc::new(adapter))?);
            bridge.mailbox = Some(mailbox);
            bridge.pairing_visible = true;
        }
        Ok(bridge)
    }

    pub fn clear_active_prompt(&mut self) {
        self.active_remote_prompt = None;
    }

    pub fn step_pairing(
        &mut self,
        terminal: &mut Terminal<LoopBackend>,
        events: &mut LoopEvents,
        scheduler: &mut RenderScheduler,
    ) -> Result<bool, ZenpiError> {
        if !self.pairing_visible {
            return Ok(false);
        }
        let host = self.host.as_mut().expect("pairing host");
        if self
            .pairing_drawn
            .is_none_or(|at| at.elapsed() >= PAIRING_REDRAW)
        {
            let _qr = QrColorGuard::enter();
            let mut render_res = Ok(());
            terminal
                .draw(|frame| render_res = host.render(frame))
                .map_err(|e| ZenpiError::Message(e.to_string()))?;
            render_res?;
            self.pairing_drawn = Some(Instant::now());
        }
        if events
            .poll(Duration::from_millis(20))
            .map_err(|e| ZenpiError::Message(e.to_string()))?
            && let Event::Key(key) = events
                .read()
                .map_err(|e| ZenpiError::Message(e.to_string()))?
            && key.kind == KeyEventKind::Press
        {
            self.pairing_drawn = None;
            match key.code {
                KeyCode::Esc => {
                    host.cancel_invite()?;
                    self.pairing_visible = false;
                    scheduler.request();
                }
                KeyCode::Char('r') => {
                    if let Some(opts) = self.options.as_ref() {
                        host.refresh(Duration::from_secs(opts.duration_seconds))?;
                    }
                }
                _ => {}
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn drain_mailbox<F>(
        &mut self,
        state: &mut TuiState,
        project_host: &mut ProjectRuntimeHost,
        runner: &BackgroundRunner<TuiRequest, TuiJobResult, AgentError, F>,
        active_job: &mut Option<JobId>,
        active_job_kind: &mut Option<TuiRequestKind>,
        active_job_project: &mut Option<String>,
        active_job_owner: &mut Option<Arc<Mutex<Agent>>>,
        stream_buffers: &mut HashMap<JobId, Arc<Mutex<TuiProviderEventBuffer>>>,
        pending_inputs: &TuiPendingInputs,
        new_sessions: &NewSessionControl,
        input_controls: &TuiInputControls,
        scheduler: &mut RenderScheduler,
    ) -> bool
    where
        F: Fn(TuiRequest, CancellationToken) -> Result<TuiJobResult, AgentError>
            + Send
            + Sync
            + 'static,
    {
        let Some(mailbox) = self.mailbox.as_ref() else {
            return false;
        };
        self.steer_admissions.poll(&mut project_host.pool);
        let mut admitted: BTreeSet<String> = pending_inputs.projects.iter().cloned().collect();
        admitted.extend(active_job_project.iter().cloned());
        for tab in project_host.pool.workspace().tabs() {
            let id = tab.id().as_str();
            if new_sessions.owns(id) || input_controls.has_pending(id) {
                admitted.insert(id.into());
            }
        }
        let rev_before = project_host.pool.workspace_revision();
        let (pairing_visible, progress) = (self.pairing_visible, Arc::clone(&self.progress));

        mailbox.drain_with(|registry, device, request| match &request.payload {
            Message::Request {
                operation: Operation::Steer,
                ..
            } => {
                let active = self
                    .active_remote_prompt
                    .as_ref()
                    .filter(|_| active_job.is_some())
                    .map(|(r, d)| (r, d.as_str()));
                self.steer_admissions.dispatch(
                    &mut project_host.pool,
                    registry,
                    device,
                    &request,
                    active,
                )
            }
            Message::Request {
                operation: Operation::Approve,
                ..
            } => crate::remote::approval::dispatch_routed(
                &mut project_host.pool,
                registry,
                device,
                &request,
            ),
            Message::Request {
                operation: Operation::Cancel,
                ..
            } => {
                if let Some(resp) = project_host.cancel_remote_worker(registry, device, &request) {
                    return resp;
                }
                let active = self
                    .active_remote_prompt
                    .as_ref()
                    .filter(|_| active_job.is_some())
                    .map(|(r, d)| (r, d.as_str()));
                let approval = request
                    .project_id
                    .as_deref()
                    .and_then(|p| project_host.pool.control(p))
                    .and_then(|c| c.approval);
                self.cancel_admissions.dispatch(
                    &mut project_host.pool,
                    registry,
                    device,
                    &request,
                    active,
                    || {
                        runner
                            .try_cancel(active_job.ok_or(ErrorCode::InvalidRequest)?)
                            .map_err(|_| ErrorCode::Busy)?;
                        if let Some(coord) = approval {
                            coord.emergency_cancel();
                        }
                        Ok(())
                    },
                )
            }
            Message::Request {
                operation: Operation::Prompt,
                ..
            } => {
                let project = request.project_id.clone().unwrap_or_default();
                let busy = pairing_visible
                    || active_job.is_some()
                    || !pending_inputs.is_empty()
                    || admitted.contains(&project);
                if crate::worktree::worktree_host::WorktreeHost::is_worker_prompt(&request) {
                    let mut wa = admitted.clone();
                    if busy {
                        wa.insert(project);
                    }
                    return project_host.dispatch_remote(state, registry, device, request, &wa);
                }
                let busy = busy || project_host.remote_workers_busy(&project);
                crate::remote::command::dispatch_prompt(
                    &mut project_host.pool,
                    registry,
                    device,
                    &request,
                    busy,
                    |owner, text, execution| {
                        let (mut input, events) = TuiRequest::new(text.clone());
                        input.remote_prompt = true;
                        input.execution = Some(Ok(execution));
                        input.remote_identity = Some((request.clone(), device.id().to_owned()));
                        input.owner = Some(Arc::clone(&owner));
                        let id = runner.try_submit(input).map_err(|_| ErrorCode::Busy)?;
                        stream_buffers.insert(id, events);
                        *active_job = Some(id);
                        self.active_remote_prompt = Some((request.clone(), device.id().to_owned()));
                        *active_job_project = Some(project.clone());
                        *active_job_owner = Some(owner);
                        *active_job_kind = Some(TuiRequestKind::Model);
                        let visible = state.active_project().to_owned();
                        if let Some(idx) = state.project_index(&project) {
                            state.select_project_tab(idx);
                            state.push_message(MessageRole::User, text);
                            state.begin_stream_for_job(id.get());
                            state.set_busy(true);
                            state.set_status("Working");
                        }
                        if let Some(idx) = state.project_index(&visible) {
                            state.select_project_tab(idx);
                        }
                        scheduler.request();
                        progress.record(&request, device.id(), ExecutionState::Accepted);
                        Ok(id.get().to_string())
                    },
                )
            }
            _ => {
                let mut local_admitted = admitted.clone();
                if (pairing_visible || active_job.is_some() || !pending_inputs.is_empty())
                    && let Some(p) = request.project_id.clone()
                {
                    local_admitted.insert(p);
                }
                project_host.dispatch_remote(state, registry, device, request, &local_admitted)
            }
        });
        rev_before != project_host.pool.workspace_revision()
    }
}

pub(crate) fn record_remote_completion(
    agent: &mut Agent,
    progress: &PromptProgress,
    env: &Envelope,
    dev: &str,
    result: &Result<TuiJobResult, AgentError>,
) {
    let status = match result {
        Ok(TuiJobResult::Model(v)) if v.submission.accepted() => ExecutionState::Succeeded,
        Err(AgentError::Backend(BackendError::Cancelled)) => ExecutionState::Cancelled,
        _ => ExecutionState::Failed,
    };
    let code = (status == ExecutionState::Failed).then(|| {
        result
            .as_ref()
            .err()
            .map(crate::remote::command::failure_code)
            .unwrap_or(ErrorCode::InvalidRequest)
    });
    let saved = crate::remote::command::persist_progress_with_code(agent, env, dev, status, code);
    let final_st = if saved.is_ok() {
        status
    } else {
        ExecutionState::UnknownOutcome
    };
    progress.record_with_code(env, dev, final_st, saved.is_ok().then_some(code).flatten());
}

pub(crate) fn dispatch_remote_request(
    host: &mut ProjectRuntimeHost,
    state: &mut TuiState,
    registry: &DeviceRegistry,
    device: &AuthenticatedDevice,
    request: Envelope,
    admitted: &BTreeSet<String>,
) -> Envelope {
    let project = request.project_id.as_deref().unwrap_or_default();
    let op = match &request.payload {
        Message::Request { operation, .. } => Some(*operation),
        _ => None,
    };
    let busy = admitted.contains(project) || host.worktrees.busy(project) || state.modal_active();
    if let Some(resp) = dispatch_direct_op(
        host, state, registry, device, &request, project, op, admitted, busy,
    ) {
        return resp;
    }
    if let Some(resp) = host
        .worktrees
        .status_page(&host.pool, registry, device, &request)
    {
        return resp;
    }
    if crate::worktree::worktree_host::WorktreeHost::is_worker_prompt(&request) {
        return host.worktrees.dispatch_prompt(
            &mut host.pool,
            registry,
            device,
            &request,
            admitted.contains(project),
        );
    }
    if op == Some(Operation::Cancel) {
        return host
            .cancel_remote_worker(registry, device, &request)
            .unwrap_or_else(|| {
                CancelAdmissions.dispatch(&mut host.pool, registry, device, &request, None, || {
                    Err(ErrorCode::InvalidRequest)
                })
            });
    }

    if matches!(
        op,
        Some(
            Operation::WorkspaceClose
                | Operation::SubtabAdd
                | Operation::SubtabClose
                | Operation::SubtabSelect
                | Operation::SubtabRename
                | Operation::SubtabMove
                | Operation::SetConcurrency
        )
    ) && request
        .project_id
        .as_ref()
        .is_some_and(|id| admitted.contains(id))
    {
        return HostAdapter::failure(&request, ErrorCode::Busy);
    }

    let before_ws = host.pool.workspace().clone();
    let subtab_proj = request.project_id.clone();
    let before_sub = subtab_proj
        .as_deref()
        .and_then(|id| host.pool.subtab_state(id).ok());
    let mut resp = host
        .worktrees
        .dispatch_quota(
            &mut host.pool,
            registry,
            device,
            &request,
            admitted.contains(project),
        )
        .unwrap_or_else(|| HostAdapter::dispatch_owned(&mut host.pool, registry, device, request));

    if op == Some(Operation::WorkspaceList) {
        annotate_workspace_list(host, state, registry, device, &mut resp);
    }
    if let Some(p) = subtab_proj.as_deref()
        && host.pool.subtab_state(p).ok() != before_sub
    {
        let _ = host.restore_subtab_view(state, p);
        state.workspace.checkpoint_dirty = true;
    }
    if host.pool.workspace() != &before_ws {
        sync_remote_workspace(host, state);
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn dispatch_direct_op(
    host: &mut ProjectRuntimeHost,
    state: &mut TuiState,
    registry: &DeviceRegistry,
    device: &AuthenticatedDevice,
    request: &Envelope,
    project: &str,
    op: Option<Operation>,
    admitted: &BTreeSet<String>,
    busy: bool,
) -> Option<Envelope> {
    let lock_active = |h: &ProjectRuntimeHost| {
        (project == state.active_project())
            .then(|| h.pool.owner(project))
            .flatten()
    };
    Some(match op? {
        Operation::ModelSelect | Operation::ReasoningSelect => {
            let r = crate::remote::model::select(&mut host.pool, registry, device, request, busy);
            if r.execution_state == Some(ExecutionState::Succeeded)
                && let Some(o) = lock_active(host)
                && let Ok(ag) = o.try_lock()
            {
                state.refresh_transcript_status(&ag);
                let _ = state.update_model_catalog(&ag);
            }
            r
        }
        Operation::SessionRename => {
            let r =
                crate::remote::sessions::rename(&mut host.pool, registry, device, request, busy);
            if r.execution_state == Some(ExecutionState::Succeeded)
                && let Some(o) = lock_active(host)
                && let Ok(ag) = o.try_lock()
            {
                state.session_name = ag.session().session_name().map(str::to_owned);
                state.dirty = true;
            }
            r
        }
        Operation::SessionNew | Operation::SessionResume => {
            let prev = host.pool.context(project).map(|c| c.session_id.clone());
            let r = crate::remote::sessions::new_session(
                &mut host.pool,
                registry,
                device,
                request,
                busy,
            );
            if r.execution_state == Some(ExecutionState::Succeeded)
                && host.pool.context(project).map(|c| &c.session_id) != prev.as_ref()
                && let Some(o) = host.pool.owner(project)
                && let Ok(ag) = o.try_lock()
            {
                let vis = state.active_project().to_owned();
                if let Some(idx) = state.project_index(project) {
                    state.select_project_tab(idx);
                    let mode = state
                        .project_metadata(project)
                        .map(|m| m.approval_mode)
                        .unwrap_or_default();
                    let mut meta = ProjectTabMetadata::from_session(ag.session());
                    meta.approval_mode = mode;
                    state.set_active_project_metadata(meta);
                    reload_state_from_agent(state, &ag);
                    state.refresh_transcript_status(&ag);
                }
                if let Some(idx) = state.project_index(&vis) {
                    state.select_project_tab(idx);
                }
            }
            r
        }
        Operation::TerminalOpen => {
            let matched = state.remote_terminal(&host.pool, project).is_some();
            let eligible =
                state.active_project() == project && (matched || state.pty_shell.is_none());
            let scope = (
                project.to_owned(),
                request.session_id.clone().unwrap_or_default(),
            );
            crate::remote::terminal::open(
                &mut host.pool,
                registry,
                device,
                request,
                !eligible || busy,
                |cwd| {
                    if matched
                        && let Some(sh) = state.pty_shell.as_ref()
                        && sh.is_running()
                    {
                        return Ok(sh.instance_id());
                    }
                    let sh =
                        PtyShell::spawn(cwd.to_path_buf()).map_err(|_| ErrorCode::InternalError)?;
                    let id = sh.instance_id();
                    state.pty_shell = Some(sh);
                    state.pty_scope = Some(scope);
                    state.dirty = true;
                    Ok(id)
                },
            )
        }
        Operation::TerminalRead => {
            let sh = state
                .remote_terminal(&host.pool, project)
                .and(state.pty_shell.as_ref());
            crate::remote::terminal::read(&host.pool, registry, device, request, sh)
        }
        Operation::TerminalInput | Operation::TerminalResize => {
            let matched = state.remote_terminal(&host.pool, project).is_some();
            let term_busy = admitted.contains(project) || state.modal_active();
            let sh = matched.then_some(()).and(state.pty_shell.as_mut());
            let r = crate::remote::terminal::dispatch(
                &mut host.pool,
                registry,
                device,
                request,
                sh,
                term_busy,
            );
            state.dirty = true;
            r
        }
        Operation::ResourcesReload => {
            let r =
                crate::remote::resources::reload(&mut host.pool, registry, device, request, busy);
            if r.execution_state == Some(ExecutionState::Succeeded)
                && let Some(o) = lock_active(host)
                && let Ok(ag) = o.try_lock()
            {
                state.update_resource_catalog(&ag.resource_snapshot());
            }
            r
        }
        _ => return None,
    })
}

fn annotate_workspace_list(
    host: &mut ProjectRuntimeHost,
    state: &TuiState,
    registry: &DeviceRegistry,
    device: &AuthenticatedDevice,
    resp: &mut Envelope,
) {
    let Message::Response { result } = &mut resp.payload else {
        return;
    };
    let Some(projects) = result["projects"].as_array_mut() else {
        return;
    };
    let has_cp = host.pool.has_workspace_checkpoint();
    for entry in projects {
        let Some(id) = entry["id"].as_str().map(str::to_owned) else {
            continue;
        };
        let auth = |op| has_cp && registry.authorize(device, &id, op).is_ok();
        entry["worker_control"] = serde_json::json!(auth(Operation::Prompt));
        entry["worker_statuses"] = host.worktrees.listing(&host.pool, device.id(), &id);
        let term = state
            .remote_terminal(&host.pool, &id)
            .unwrap_or(serde_json::Value::Null);
        let running = term.is_object() && term["running"] == true;
        entry["terminal_control"] = serde_json::json!(running && auth(Operation::TerminalInput));
        entry["terminal_open_control"] = serde_json::json!(
            id == state.active_project()
                && (term.is_object() || state.pty_shell.is_none())
                && auth(Operation::TerminalOpen)
        );
        entry["desktop_terminal"] = term;
    }
}

fn sync_remote_workspace(host: &mut ProjectRuntimeHost, state: &mut TuiState) {
    let ws = host.pool.workspace().clone();
    let wanted = ws.active().unwrap().id().as_str().to_owned();
    reconcile_workspace_tabs(state, &ws, host.pool.sessions());
    if let Some(idx) = state.project_index(&wanted) {
        state.select_project_tab(idx);
    }
    state.workspace.project_workspace = Some(ws);
    state.workspace.checkpoint_dirty = true;
    if let Ok(ag) = host.pool.active().try_lock() {
        state.set_active_project_metadata(ProjectTabMetadata::from_session(ag.session()));
        state.refresh_session_snapshot(ag.session());
        state.refresh_transcript_status(&ag);
        if state.messages.is_empty() {
            reload_state_from_agent(state, &ag);
        }
    }
    state.set_status("Remote workspace updated");
}
