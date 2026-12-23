//! Event-loop job helpers, external editor handoff, typed effect execution,
//! submission routing, and live pane refresh helpers (`ZPT-009`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event;
use ratatui::Terminal;

use crate::core::{Agent, AgentError, Turn, TurnInputRequest};
use crate::dag::{DAG_STORE_ENV, DagNode, DagStore, MAX_DAG_SNAPSHOT_BYTES};
use crate::input_queue::{InputQueue, InputQueueLimits};
use crate::protocol::{InputQueueAction, InputQueueRequest, PROTOCOL_VERSION, TurnMode};
use crate::pty_shell::PtyShell;
use crate::runtime::{BackgroundRunner, CancellationToken, JobId, JobOutcome, RuntimeEvent};
use crate::session::SessionStore;
use crate::slash::{self, InputRoute, ProjectAction, SessionAction, SlashCommand};
use crate::synergy::agent_graph::{AgentGraphSnapshot, AgentStatus};
use crate::synergy::bridge::AgentBridge;
use crate::trajectory::Trajectory;
use crate::tui::app::{
    ExternalEditToken, MessageRole, ToolRunStatus, TuiEffect, TuiError, TuiState, bound_text,
    terminal_clipboard_sequence,
};
use crate::tui::dashboard::DashboardEffect;
use crate::tui::files::{FileChangeStatus, WorkspaceFileEntry};
use crate::tui::host::{
    NewSessionControl, ProjectRuntimeHost, TuiInputControls, TuiJobResult, TuiPendingInputs,
    TuiProviderEventBuffer, TuiRequest, TuiRequestKind, drain_agent_tool_events,
    drain_tui_provider_events, finish_turn_reasoning, reload_state_from_agent,
};
use crate::tui::slash::{
    SlashDispatchAction, dispatch_reasoning_input, dispatch_slash_command, dispatch_tree_input,
    format_output_projection, format_resource_view, format_tree_projection,
};
use crate::tui::terminal::{LoopBackend, RenderScheduler, TerminalGuard};
use crate::tui::trajectory::{AgentSource, TrajectoryLevel, TrajectoryViewer, now_unix_ms};
use crate::tui::workspace::{ProjectIntent, TuiLayoutPersistence};

const DAG_POLL_INTERVAL: Duration = Duration::from_secs(1);
const MAX_TRAJECTORY_WORKERS: usize = 64;

/// Mtime/size-cached poller for `.zenpi/dag.json` (`ZPT-010`).
///
/// Guarantees zero idle disk reads or spurious redraws when the DAG file is
/// missing or unchanged, and strictly caps parsing at [`MAX_DAG_SNAPSHOT_BYTES`].
#[derive(Debug, Default)]
pub(crate) struct DagPollCache {
    last_checked: Option<Instant>,
    fingerprint: Option<(PathBuf, u64, Option<SystemTime>)>,
}

#[cfg(unix)]
struct RunningExternalEditor {
    token: ExternalEditToken,
    owner: Option<Arc<Mutex<Agent>>>,
    session: crate::external_editor::EditorSession,
}

pub(crate) struct ExternalEditorHost {
    #[cfg(unix)]
    command: Result<crate::config::EditorCommand, String>,
    #[cfg(unix)]
    current: Option<RunningExternalEditor>,
}

impl ExternalEditorHost {
    pub(crate) fn capture_startup() -> Self {
        Self {
            #[cfg(unix)]
            command: crate::config::resolve_editor_command(&std::env::vars_os().collect()),
            #[cfg(unix)]
            current: None,
        }
    }

    pub(crate) fn active(&self) -> bool {
        #[cfg(unix)]
        {
            self.current.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub(crate) fn start(
        &mut self,
        state: &mut TuiState,
        guard: &mut TerminalGuard,
        terminal: &mut Terminal<LoopBackend>,
        owner: Option<&Arc<Mutex<Agent>>>,
    ) -> Result<(), TuiError> {
        #[cfg(not(unix))]
        {
            let _ = (guard, terminal, owner);
            state.set_status("External editor is unavailable on this platform");
        }
        #[cfg(unix)]
        {
            if guard.original_terminal.is_none() {
                state.set_status("External editor requires the foreground terminal on stdin");
                return Ok(());
            }
            let token = match state.begin_external_edit() {
                Ok(t) => t,
                Err(err) => {
                    state.set_status(err);
                    return Ok(());
                }
            };
            let prepared = match self.command.as_ref().map_err(Clone::clone).and_then(|cmd| {
                crate::external_editor::PreparedEditor::new(
                    state.input(),
                    cmd,
                    &state.project_cwd(),
                )
            }) {
                Ok(p) => p,
                Err(err) => {
                    let msg = state.finish_external_edit(token, Err(err)).unwrap_err();
                    state.set_status(msg);
                    return Ok(());
                }
            };
            if let Err(err) = guard.suspend_editor(event::reset_event_reader) {
                let msg = prepared.reject(format!("Editor terminal suspension failed: {err}"));
                let _ = state.finish_external_edit(token, Err(msg.clone()));
                return Err(io::Error::other(msg).into());
            }
            match crate::external_editor::EditorSession::start(prepared) {
                Ok(session) => {
                    self.current = Some(RunningExternalEditor {
                        token,
                        session,
                        owner: owner.map(Arc::clone),
                    });
                }
                Err(err) => {
                    let msg = state.finish_external_edit(token, Err(err)).unwrap_err();
                    state.set_status(msg);
                    guard.resume_editor(event::reset_event_reader, terminal)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn poll(
        &mut self,
        state: &mut TuiState,
        guard: &mut TerminalGuard,
        terminal: &mut Terminal<LoopBackend>,
        owner: Option<&Arc<Mutex<Agent>>>,
    ) -> Result<bool, TuiError> {
        #[cfg(not(unix))]
        {
            let _ = (state, guard, terminal, owner);
            return Ok(false);
        }
        #[cfg(unix)]
        {
            if guard.termination_requested()
                && let Some(edit) = self.current.as_mut()
            {
                edit.session.cancel("External edit interrupted");
            }
            let Some(result) = self.current.as_mut().and_then(|e| e.session.poll()) else {
                return Ok(false);
            };
            let edit = self.current.take().unwrap();
            guard.resume_editor(event::reset_event_reader, terminal)?;
            if edit.session.fatal_failure() {
                let msg = result
                    .err()
                    .unwrap_or_else(|| "Editor cleanup failed".into());
                let _ = state.finish_external_edit(edit.token, Err(msg.clone()));
                return Err(io::Error::other(msg).into());
            }
            let same_owner = match (edit.owner.as_ref(), owner) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            let res = if same_owner {
                result
            } else {
                Err(
                    "External edit not applied: session owner changed; current draft retained"
                        .into(),
                )
            };
            match state.finish_external_edit(edit.token, res) {
                Ok(true) => state.set_status("External edit applied · Enter explicitly to send"),
                Ok(false) => state.set_status("External edit unchanged · draft preserved"),
                Err(err) => state.set_status(err),
            }
            Ok(true)
        }
    }

    pub(crate) fn shutdown(&mut self, state: &mut TuiState) {
        #[cfg(unix)]
        if let Some(mut edit) = self.current.take() {
            let err = edit
                .session
                .shutdown()
                .err()
                .unwrap_or_else(|| "External edit cancelled".into());
            let _ = state.finish_external_edit(edit.token, Err(err.clone()));
            eprintln!("{err}");
        }
        #[cfg(not(unix))]
        let _ = state;
    }
}

pub(crate) fn local_turn_input(
    agent: &mut Agent,
    text: String,
) -> Result<TurnInputRequest, AgentError> {
    let attachments = crate::slash_actions::prompt_attachments(agent, &text)?;
    Ok(TurnInputRequest::new(text)
        .with_mode(TurnMode::StartOrSteer)
        .with_attachments(attachments))
}

pub(crate) fn write_terminal_clipboard(text: &str) -> Result<(), String> {
    let seq = terminal_clipboard_sequence(text)?;
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

pub(crate) struct LoopJobState {
    pub active_job: Option<JobId>,
    pub active_kind: Option<TuiRequestKind>,
    pub active_project: Option<String>,
    pub active_owner: Option<Arc<Mutex<Agent>>>,
    pub submitted: HashMap<JobId, String>,
    pub streams: HashMap<JobId, Arc<Mutex<TuiProviderEventBuffer>>>,
    pub pending: TuiPendingInputs,
    pub controls: TuiInputControls,
    pub new_sessions: NewSessionControl,
}

impl LoopJobState {
    pub fn new() -> Self {
        Self {
            active_job: None,
            active_kind: None,
            active_project: None,
            active_owner: None,
            submitted: HashMap::new(),
            streams: HashMap::new(),
            pending: TuiPendingInputs::default(),
            controls: TuiInputControls::default(),
            new_sessions: NewSessionControl::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit<F>(
        &mut self,
        state: &mut TuiState,
        project_host: &mut ProjectRuntimeHost,
        shared: &Arc<Mutex<Agent>>,
        runner: &BackgroundRunner<TuiRequest, TuiJobResult, AgentError, F>,
        kind: TuiRequestKind,
        text: String,
        echo_user_on_non_model: bool,
    ) where
        F: Fn(TuiRequest, CancellationToken) -> Result<TuiJobResult, AgentError>
            + Send
            + Sync
            + 'static,
    {
        let (mut req, ev_buf) = TuiRequest::with_kind(text.clone(), kind);
        req.owner = Some(Arc::clone(shared));
        #[cfg(feature = "remote")]
        req.preview_local_model(state.active_project());
        if kind != TuiRequestKind::ResourceControl {
            req.execution = Some(
                project_host
                    .sync_subtab_view(state)
                    .and_then(|_| project_host.pool.subtab_execution(state.active_project())),
            );
        }
        if let Ok(ag) = shared.try_lock() {
            self.controls.remember_owner(state.active_project(), &ag);
        }
        match runner.try_submit(req) {
            Ok(id) => {
                self.submitted.insert(id, text.clone());
                self.streams.insert(id, ev_buf);
                state.begin_stream_for_job(id.get());
                if echo_user_on_non_model && kind != TuiRequestKind::Model {
                    state.push_message(MessageRole::User, text);
                }
                self.active_job = Some(id);
                self.active_project = Some(state.active_project().to_owned());
                self.active_owner = Some(Arc::clone(shared));
                self.active_kind = Some(kind);
                state.set_busy(true);
                state.set_status("Working");
            }
            Err(err) => {
                state.push_message(MessageRole::Error, err.to_string());
                state.set_rejected_input(text);
            }
        }
    }
}

pub(crate) fn flush_checkpoints(state: &mut TuiState, persistence: &mut TuiLayoutPersistence) {
    if state.layout_dirty() && !persistence.disabled {
        if let Err(err) = persistence.save(state) {
            state.checkpoint_result(Err(err));
            persistence.disable();
        }
        state.clear_layout_dirty();
        state.clear_layout_reset_tabs();
    }
    if state.project_checkpoint_dirty() && !persistence.disabled {
        state.checkpoint_result(persistence.save_project_checkpoint(state));
    }
}

pub(crate) fn drain_runner_event(
    ev: RuntimeEvent<TuiJobResult, AgentError>,
    state: &mut TuiState,
    shared: &Arc<Mutex<Agent>>,
    jobs: &mut LoopJobState,
    scheduler: &mut RenderScheduler,
) {
    match ev {
        RuntimeEvent::Completed { id, outcome } => {
            let rejected = jobs.submitted.remove(&id);
            let events_buf = jobs.streams.remove(&id);
            if Some(id) != jobs.active_job {
                return;
            }
            if let Some(buf) = events_buf
                && drain_tui_provider_events(state, id.get(), &buf)
            {
                scheduler.request();
            }
            state.clear_activity_approvals();
            (jobs.active_job, jobs.active_kind) = (None, None);
            state.set_busy(false);
            let owner = jobs.active_owner.as_ref().unwrap_or(shared);
            drain_agent_tool_events(owner, state);
            match outcome {
                JobOutcome::Succeeded(TuiJobResult::Model(res)) => {
                    if let Some(assistant) = res.assistant {
                        finish_turn_reasoning(state, id.get(), &assistant);
                        state.finish_stream_for_job(
                            id.get(),
                            MessageRole::Assistant,
                            assistant.content,
                        );
                    } else {
                        state.discard_stream();
                    }
                    if state.trajectory_open()
                        && let Ok(ag) = owner.try_lock()
                        && let Ok(turns) = ag.selected_history()
                    {
                        state.sync_trajectory_from_turns(&turns);
                    }
                    state.set_status("Ready");
                }
                JobOutcome::Succeeded(TuiJobResult::ResourceControl(res)) => {
                    let msg = if res["command"] == "tool_output" {
                        format_output_projection(&res)
                    } else if res["command"] == "tree" {
                        if res["tree_selection"] == true
                            && let Ok(ag) = owner.try_lock()
                        {
                            reload_state_from_agent(state, &ag);
                        }
                        format_tree_projection(&res)
                    } else {
                        format_resource_view(&res)
                    };
                    state.push_message(MessageRole::System, msg);
                    state.set_status("Ready");
                }
                JobOutcome::Succeeded(TuiJobResult::UserShell(res)) => {
                    state.discard_stream();
                    render_user_shell_result(state, &res);
                }
                JobOutcome::Failed(err) => {
                    if let Some(text) = rejected {
                        state.set_rejected_input(text);
                    }
                    state.discard_stream();
                    state.finish_running_tools(ToolRunStatus::Failed);
                    state.push_message(MessageRole::Error, err.to_string());
                    state.set_status("Request failed");
                }
                JobOutcome::Cancelled => {
                    state.discard_stream();
                    state.finish_running_tools(ToolRunStatus::Cancelled);
                    state.push_message(MessageRole::System, "Interrupted");
                    state.set_status("Interrupted");
                }
                JobOutcome::Panicked => {
                    state.discard_stream();
                    state.finish_running_tools(ToolRunStatus::Failed);
                    state.push_message(MessageRole::Error, "background job panicked");
                    state.set_status("Request failed");
                }
            }
            scheduler.request();
        }
        RuntimeEvent::Rejected { id, reason } => {
            let rejected = jobs.submitted.remove(&id);
            let _ = jobs.streams.remove(&id);
            if Some(id) != jobs.active_job {
                return;
            }
            state.clear_activity_approvals();
            (jobs.active_job, jobs.active_kind) = (None, None);
            state.discard_stream();
            state.set_busy(false);
            state.push_message(MessageRole::Error, reason.to_string());
            if let Some(text) = rejected {
                state.set_rejected_input(text);
            }
            scheduler.request();
        }
        RuntimeEvent::CancelRequested { id } if Some(id) == jobs.active_job => {
            state.clear_activity_approvals();
            state.set_status("Interrupt requested");
            scheduler.request();
        }
        _ => {}
    }
}

pub(crate) fn drain_tui_effects(
    state: &mut TuiState,
    project_host: &mut ProjectRuntimeHost,
    shared: &mut Arc<Mutex<Agent>>,
    scheduler: &mut RenderScheduler,
) -> bool {
    for eff in state.drain_effects() {
        match eff {
            TuiEffect::OpenPty => {
                if state.pty_shell.is_none()
                    && let Ok(shell) = PtyShell::spawn(state.project_cwd())
                {
                    let sid = state
                        .session_snapshot()
                        .map(|s| s.session_id().to_owned())
                        .unwrap_or_default();
                    state.pty_shell = Some(shell);
                    state.pty_scope = Some((state.active_project().to_owned(), sid));
                    scheduler.request();
                }
            }
            TuiEffect::ResizePty { rows, cols } => {
                if let Some(shell) = state.pty_shell.as_mut() {
                    shell.resize(rows, cols);
                }
            }
            TuiEffect::RefreshFiles => refresh_workspace_files(state),
            TuiEffect::RefreshSessions => {
                if let Ok(ag) = shared.try_lock() {
                    refresh_session_list(state, ag.session());
                }
            }
            TuiEffect::RefreshTrajectory => {
                if state.trajectory_open()
                    && let Ok(ag) = shared.try_lock()
                    && let Ok(turns) = ag.selected_history()
                {
                    state.sync_trajectory_from_turns(&turns);
                    scheduler.request();
                }
            }
            TuiEffect::AttachFile(path) => {
                if let Ok(mut ag) = shared.try_lock() {
                    match crate::slash_actions::attach_value(&mut ag, &path) {
                        Ok(_) => {
                            let _ = state.files.set_attached(&path, true);
                            state.set_status(format!("Attached {path}"));
                        }
                        Err(err) => {
                            state.push_message(MessageRole::Error, format!("attach failed: {err}"))
                        }
                    }
                }
            }
            TuiEffect::Dashboard(d) => execute_dashboard_effect(state, &d, None),
            TuiEffect::OpenDirectory(p) => {
                apply_project_intent(state, project_host, shared, ProjectIntent::Open(p))
            }
            TuiEffect::SelectWorkspace(i) => {
                apply_project_intent(state, project_host, shared, ProjectIntent::Select(i))
            }
            TuiEffect::CloseWorkspace(n) => {
                apply_project_intent(state, project_host, shared, ProjectIntent::Close(n))
            }
            TuiEffect::Quit => return true,
            _ => {}
        }
    }
    false
}

fn apply_project_intent(
    state: &mut TuiState,
    project_host: &mut ProjectRuntimeHost,
    shared: &mut Arc<Mutex<Agent>>,
    intent: ProjectIntent,
) {
    match project_host.apply(state, intent) {
        Ok(()) => *shared = project_host.active(state),
        Err(err) => state.push_message(MessageRole::Error, err),
    }
}

pub(crate) fn handle_submission<F>(
    state: &mut TuiState,
    project_host: &mut ProjectRuntimeHost,
    shared: &mut Arc<Mutex<Agent>>,
    runner: &BackgroundRunner<TuiRequest, TuiJobResult, AgentError, F>,
    jobs: &mut LoopJobState,
    text: String,
) -> SlashDispatchAction
where
    F: Fn(TuiRequest, CancellationToken) -> Result<TuiJobResult, AgentError>
        + Send
        + Sync
        + 'static,
{
    #[cfg(feature = "remote")]
    if project_host.dispatch_local_worktree_status(state, &text) {
        return SlashDispatchAction::Continue;
    }
    #[cfg(feature = "remote")]
    if project_host.remote_workers_busy(state.active_project()) {
        if project_host.dispatch_local_worktree_cancel(state, &text) {
            return SlashDispatchAction::Continue;
        }
        state.set_rejected_input(&text);
        state.set_status("Worktree tasks running; wait or cancel before submitting");
        return SlashDispatchAction::Continue;
    }
    if let Some(action) = slash::input_queue_control(&text) {
        state.push_message(MessageRole::User, &text);
        match action {
            Ok(act) => jobs.controls.submit(state, shared, act, text),
            Err(err) => {
                state.push_message(MessageRole::Error, err);
                state.set_rejected_input(text);
            }
        }
        return SlashDispatchAction::Continue;
    }
    if let Some(action) = slash::output_control(&text) {
        if !state.is_busy()
            && jobs.active_job.is_none()
            && jobs.pending.is_empty()
            && action.is_ok()
        {
            jobs.pending
                .admit(TuiRequestKind::ResourceControl, text, state);
        } else {
            state.push_message(
                MessageRole::Error,
                action
                    .err()
                    .unwrap_or_else(|| "output control requires an idle project".into()),
            );
            state.set_rejected_input(text);
        }
        return SlashDispatchAction::Continue;
    }
    if slash::tree_control(&text).is_some() {
        state.push_message(MessageRole::User, &text);
        let mut guard = shared.try_lock().ok();
        dispatch_tree_input(state, guard.as_deref_mut(), &text);
        return SlashDispatchAction::Continue;
    }
    if jobs.pending.scheduled_command(state, &text) {
        return SlashDispatchAction::Continue;
    }
    if matches!(
        slash::parse(&text),
        Ok(Some(SlashCommand::Reasoning { .. }))
            | Err(slash::SlashError::UnexpectedArgument {
                command: "reasoning"
            })
    ) {
        state.push_message(MessageRole::User, &text);
        let mut guard = shared.try_lock().ok();
        dispatch_reasoning_input(state, guard.as_deref_mut(), &text);
        return SlashDispatchAction::Continue;
    }
    if slash::resource_control(&text).is_some() || text.trim() == "/compact" {
        jobs.pending
            .admit(TuiRequestKind::ResourceControl, text, state);
        return SlashDispatchAction::Continue;
    }
    match state.route_catalog_input(&text) {
        Err(err) => {
            state.push_message(MessageRole::User, &text);
            state.push_message(MessageRole::Error, err.to_string());
            state.set_rejected_input(text);
            SlashDispatchAction::Continue
        }
        Ok(InputRoute::Slash(SlashCommand::Session {
            action: SessionAction::New,
        })) => {
            let proj = state.active_project().to_owned();
            if let Err(err) =
                cancel_pending_inputs_for_new_session(state, shared, &mut jobs.controls, &proj)
            {
                state.push_message(MessageRole::Error, err);
                state.set_status("New session aborted");
                return SlashDispatchAction::Continue;
            }
            let fp = format!(
                "tui-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            if let Err(err) = project_host
                .pool
                .new_session_plan(&proj, None, fp, 1)
                .and_then(|plan| {
                    jobs.new_sessions
                        .start(state, Arc::clone(shared), plan, &text)
                })
            {
                state.push_message(MessageRole::Error, err);
                state.set_rejected_input(text);
            }
            SlashDispatchAction::Continue
        }
        Ok(InputRoute::Slash(SlashCommand::Project { action })) => {
            state.push_message(MessageRole::User, &text);
            let intent = match &action {
                ProjectAction::Open { name } => Some(ProjectIntent::Open(name.into())),
                ProjectAction::Select { name } => {
                    state.project_index(name).map(ProjectIntent::Select)
                }
                ProjectAction::Close { name } => Some(ProjectIntent::Close(name.clone())),
                _ => None,
            };
            if let Some(intent) = intent {
                apply_project_intent(state, project_host, shared, intent);
            } else {
                let mut guard = shared.try_lock().ok();
                let _ = dispatch_slash_command(
                    SlashCommand::Project { action },
                    state,
                    guard.as_deref_mut(),
                );
            }
            SlashDispatchAction::Continue
        }
        Ok(InputRoute::Slash(command)) => {
            state.push_message(MessageRole::User, &text);
            let mut guard = shared.try_lock().ok();
            let act = dispatch_slash_command(command, state, guard.as_deref_mut());
            if act == SlashDispatchAction::Interrupt
                && let Some(id) = jobs.active_job
            {
                let _ = runner.try_cancel(id);
            }
            act
        }
        Ok(InputRoute::UserShell(raw)) => {
            if jobs
                .pending
                .should_queue(TuiRequestKind::UserShell, jobs.active_kind)
            {
                jobs.pending.admit(TuiRequestKind::UserShell, raw, state);
            } else {
                jobs.submit(
                    state,
                    project_host,
                    shared,
                    runner,
                    TuiRequestKind::UserShell,
                    raw,
                    true,
                );
            }
            SlashDispatchAction::Continue
        }
        Ok(InputRoute::Prompt(prompt)) => {
            if jobs.active_job.is_some()
                || jobs
                    .pending
                    .should_queue(TuiRequestKind::Model, jobs.active_kind)
            {
                jobs.pending.admit_prompt(prompt, state);
            } else {
                state.push_message(MessageRole::User, &prompt);
                jobs.submit(
                    state,
                    project_host,
                    shared,
                    runner,
                    TuiRequestKind::Model,
                    prompt,
                    false,
                );
            }
            SlashDispatchAction::Continue
        }
    }
}

/// Populate the live `FilesDiff` pane directly from `diff_value_at`.
pub(crate) fn refresh_workspace_files(state: &mut TuiState) {
    let Ok(val) = crate::slash_actions::diff_value_at(state.project_cwd(), None) else {
        return;
    };
    let (status_text, full_diff) = (
        val["status"].as_str().unwrap_or_default(),
        val["diff"].as_str().unwrap_or_default(),
    );
    let additions = full_diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .count();
    let deletions = full_diff
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .count();
    let entries = status_text
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.len() < 3 {
                return None;
            }
            let path = trimmed[1..].trim().to_owned();
            (!path.is_empty()).then(|| WorkspaceFileEntry {
                path,
                status: FileChangeStatus::from_git_code(trimmed.chars().next().unwrap_or('M')),
                attached: false,
                additions,
                deletions,
                diff: full_diff.to_owned(),
            })
        })
        .collect();
    state.files.set_entries(entries);
    state.dirty = true;
}

/// Populate the live `Sessions` pane from durable session summaries on disk.
pub(crate) fn refresh_session_list(state: &mut TuiState, session: &SessionStore) {
    if let Some(dir) = session.path().parent()
        && let Ok(summaries) = crate::session::list_sessions(dir)
    {
        state.set_session_summaries(summaries, Some(session.session_id()));
    }
}

/// Route a [`DashboardEffect`] into an optional [`AgentBridge`] or local state.
pub(crate) fn execute_dashboard_effect(
    state: &mut TuiState,
    effect: &DashboardEffect,
    bridge: Option<&mut dyn AgentBridge>,
) {
    if let Some(br) = bridge {
        match effect.dispatch_to_bridge(br, None) {
            Ok(Some(r)) => state.push_message(
                MessageRole::System,
                format!(
                    "dashboard command accepted: {} ({:?})",
                    r.command_type, r.phase
                ),
            ),
            Ok(None) => {}
            Err(err) => state.push_message(
                MessageRole::Error,
                format!("dashboard action failed: {err}"),
            ),
        }
    } else if let DashboardEffect::ReconnectHost(host) = effect {
        state.set_status(format!("Reconnect requested for {host}"));
    }
}

pub(crate) fn render_user_shell_result(state: &mut TuiState, result: &serde_json::Value) {
    if let Some(help) = result.get("help").and_then(serde_json::Value::as_str) {
        state.push_message(MessageRole::System, help);
        state.set_status("Ready");
        return;
    }
    let (cancelled, timed_out, exit_code) = (
        result["cancelled"].as_bool() == Some(true),
        result["timed_out"].as_bool() == Some(true),
        result["exit_code"].as_i64(),
    );
    let status = if cancelled {
        "Local shell cancelled".to_owned()
    } else if timed_out {
        "Local shell timed out".to_owned()
    } else {
        format!(
            "Local shell exit {}",
            exit_code.map_or_else(|| "unknown".into(), |c| c.to_string())
        )
    };
    let mut output = status.clone();
    for key in ["stdout", "stderr"] {
        if let Some(text) = result
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.is_empty())
        {
            output.push_str(&format!(
                "\n{key}:\n{}",
                crate::security::redact_text(text, &[])
            ));
        }
    }
    state.terminal_snapshot = bound_text(crate::security::redact_text(&output, &[]));
    state.push_message(
        if cancelled || timed_out || exit_code != Some(0) {
            MessageRole::Error
        } else {
            MessageRole::System
        },
        output,
    );
    state.set_status(status);
}

/// Inspect durable pending inputs and pending attachments under `owner.try_lock()`
/// when `/new` is blocked by pending input.
pub(crate) fn inspect_pending_for_new_session(
    owner: &Arc<Mutex<Agent>>,
) -> (Vec<(String, String)>, usize) {
    let Ok(ag) = owner.try_lock() else {
        return (Vec::new(), 0);
    };
    let inputs = InputQueue::recover(ag.session(), InputQueueLimits::default())
        .map(|q| {
            q.pending_received()
                .map(|item| (item.id.clone(), item.text.clone()))
                .collect()
        })
        .unwrap_or_default();
    (inputs, ag.pending_attachments().len())
}

/// Synchronously cancel user-confirmed pending inputs (and clear pending attachments
/// if confirmed) under `owner.try_lock()` before starting `/new`.
///
/// Never races asynchronously: returns `Err` on `WouldBlock`, lock poisoning, or
/// any failed cancel so `/new` aborts cleanly instead of competing with queued inputs.
pub fn cancel_pending_inputs_for_new_session(
    state: &mut TuiState,
    owner: &Arc<Mutex<Agent>>,
    controls: &mut TuiInputControls,
    project: &str,
) -> Result<usize, String> {
    let (ids, clear_attachments) = state.take_discard_before_new_with_attachments(project);
    if ids.is_empty() && !clear_attachments {
        return Ok(0);
    }
    let mut ag = match owner.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            return Err(
                "New session aborted: agent owner is busy; pending inputs were not discarded"
                    .into(),
            );
        }
        Err(_) => return Err("New session aborted: agent owner lock poisoned".into()),
    };
    controls.remember_owner(project, &ag);
    let session_id = ag.session().session_id().to_owned();
    let mut cancelled = 0usize;
    for (idx, id) in ids.iter().enumerate() {
        let req = InputQueueRequest {
            schema_version: PROTOCOL_VERSION,
            id: format!("tui-discard-new-{idx}-{id}"),
            kind: "input_queue".into(),
            session_id: session_id.clone(),
            input_queue: InputQueueAction::Cancel {
                input_id: id.clone(),
            },
        };
        let reply = ag.input_queue_request(req).map_err(|e| {
            format!("New session aborted: failed to cancel pending input {id}: {e}")
        })?;
        state.update_input_queue(&reply);
        cancelled += 1;
    }
    if clear_attachments {
        ag.clear_pending_attachments();
    }
    Ok(cancelled)
}

impl TuiState {
    /// Whether the 3-level Trajectory Viewer modal is currently open.
    pub fn trajectory_open(&self) -> bool {
        self.trajectory.is_some()
    }

    /// Active level of the Trajectory Viewer when open.
    pub fn trajectory_level(&self) -> Option<TrajectoryLevel> {
        self.trajectory.as_ref().map(TrajectoryViewer::level)
    }

    /// Close the Trajectory Viewer modal if open.
    pub fn close_trajectory_viewer(&mut self) {
        if self.trajectory.take().is_some() {
            self.dirty = true;
        }
    }

    /// Resolve the active `.zenpi/dag.json` path (honoring `ZENPI_DAG_STORE` if set).
    pub fn dag_store_path(&self) -> PathBuf {
        if let Ok(path) = std::env::var(DAG_STORE_ENV) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        self.project_cwd().join(".zenpi").join("dag.json")
    }

    /// Poll `.zenpi/dag.json` with mtime/size caching and 4 MiB cap into the live Dashboard.
    ///
    /// Returns `true` ONLY when the DAG snapshot actually changed (zero idle redraws).
    pub fn refresh_dag_if_due(&mut self, force: bool) -> bool {
        let now = Instant::now();
        if !force
            && self
                .dag_cache
                .last_checked
                .is_some_and(|t| now.saturating_duration_since(t) < DAG_POLL_INTERVAL)
        {
            return false;
        }
        self.dag_cache.last_checked = Some(now);
        let path = self.dag_store_path();
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                if self.dag_cache.fingerprint.take().is_some() {
                    self.shell.set_agent_graph(AgentGraphSnapshot {
                        project_root: self.project_cwd().display().to_string(),
                        generated_ms: now_unix_ms(),
                        ..AgentGraphSnapshot::default()
                    });
                    self.dirty = true;
                    return true;
                }
                return false;
            }
        };
        let fp = (path.clone(), meta.len(), meta.modified().ok());
        if !force && self.dag_cache.fingerprint.as_ref() == Some(&fp) {
            return false;
        }
        self.dag_cache.fingerprint = Some(fp);
        let cwd = self.project_cwd();
        match DagStore::at(&path).to_agent_graph_snapshot_bounded(
            &cwd,
            now_unix_ms(),
            MAX_DAG_SNAPSHOT_BYTES,
        ) {
            Ok(snap) => {
                self.shell.set_agent_graph(snap);
                self.dirty = true;
                true
            }
            Err(_) => false,
        }
    }

    /// Supply an explicit turn history for the Trajectory Viewer (used by tests & lazy hydration).
    pub fn set_trajectory_history(&mut self, turns: Vec<Turn>) {
        self.trajectory_revision = self.trajectory_revision.saturating_add(1);
        if self.trajectory.is_some() {
            self.sync_trajectory_from_turns(&turns);
        }
        self.trajectory_history_override = Some(turns);
    }

    /// Live-refresh the master trajectory while the Trajectory Viewer is open.
    pub fn sync_trajectory_from_turns(&mut self, turns: &[Turn]) {
        let root = self
            .is_busy()
            .then(|| crate::trajectory::open_root(turns))
            .flatten();
        let trajectory = Trajectory::from_turns(turns, root);
        self.trajectory_revision = self.trajectory_revision.saturating_add(1);
        let rev = self.trajectory_revision;
        let waiting = self.approval_waiting();
        if let Some(viewer) = self.trajectory.as_mut() {
            viewer.sync_master(rev, trajectory, waiting);
            self.dirty = true;
        }
    }

    /// Open the Trajectory Viewer lazily, jumping straight to L2 (`Records`) when
    /// only the local master has turns and opening L1 (`Agents`) when workers exist
    /// or no session turns are present yet.
    pub fn open_trajectory_viewer(&mut self) {
        let turns = self.trajectory_history_override.clone().unwrap_or_default();
        self.open_trajectory_viewer_with_turns(turns);
    }

    /// Open the Trajectory Viewer with an already-loaded master turn slice.
    pub fn open_trajectory_viewer_with_turns(&mut self, turns: Vec<Turn>) {
        let workers = self.collect_worker_sources();
        let open_records = workers.is_empty() && !turns.is_empty();
        self.open_trajectory_viewer_inner(&turns, workers, open_records);
    }

    /// Open the Trajectory Viewer explicitly at L1 (`open_records == false`) or L2.
    pub fn open_trajectory_viewer_at(&mut self, turns: &[Turn], open_records: bool) {
        let workers = self.collect_worker_sources();
        self.open_trajectory_viewer_inner(turns, workers, open_records);
    }

    fn open_trajectory_viewer_inner(
        &mut self,
        turns: &[Turn],
        workers: Vec<AgentSource>,
        open_records: bool,
    ) {
        let root = self
            .is_busy()
            .then(|| crate::trajectory::open_root(turns))
            .flatten();
        let master_traj = Trajectory::from_turns(turns, root);
        let mut sources = Vec::new();
        if !master_traj.is_empty() || !workers.is_empty() {
            let master_status = if self.approval_waiting() {
                AgentStatus::WaitingApproval
            } else if self.is_busy() || master_traj.in_progress() {
                AgentStatus::Running
            } else {
                AgentStatus::Idle
            };
            let (started_ms, updated_ms) = (master_traj.started_ms(), master_traj.ended_ms());
            sources.push(AgentSource {
                name: "master".into(),
                tree: String::new(),
                status: master_status,
                session: None,
                trajectory: Some(master_traj),
                started_ms,
                updated_ms,
            });
            sources.extend(workers);
        }
        let mut viewer = TrajectoryViewer::new(sources, self.trajectory_revision);
        if open_records {
            viewer = viewer.open_records();
        }
        self.trajectory = Some(viewer);
        self.dirty = true;
    }

    fn collect_worker_sources(&self) -> Vec<AgentSource> {
        let dag_path = self.dag_store_path();
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        if let Ok(snap) = DagStore::at(&dag_path).snapshot(MAX_DAG_SNAPSHOT_BYTES)
            && !snap.nodes.is_empty()
        {
            let by_id: BTreeMap<&str, &DagNode> =
                snap.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
            let roots: Vec<&str> = snap
                .nodes
                .iter()
                .filter(|n| n.parent.as_deref().is_none_or(|p| !by_id.contains_key(p)))
                .map(|n| n.id.as_str())
                .collect();
            let mut visited = BTreeSet::new();
            for (i, root_id) in roots.iter().enumerate() {
                let last = i + 1 == roots.len();
                push_dag_dfs(root_id, "", last, &by_id, &dag_path, &mut visited, &mut out);
            }
            for s in &out {
                seen.insert(s.name.clone());
            }
        }
        for ag in &self.shell.dashboard.snapshot().agents {
            if out.len() >= MAX_TRAJECTORY_WORKERS {
                break;
            }
            if ag.id == "master" || !seen.insert(ag.id.clone()) {
                continue;
            }
            let session = worker_journal_path(&dag_path, &ag.id).or_else(|| {
                ag.session_ref
                    .as_deref()
                    .map(PathBuf::from)
                    .filter(|p| p.is_file())
            });
            out.push(AgentSource {
                name: ag.id.clone(),
                tree: String::new(),
                status: ag.status,
                session,
                trajectory: None,
                started_ms: None,
                updated_ms: (ag.heartbeat_ms > 0).then_some(ag.heartbeat_ms),
            });
        }
        out
    }
}

fn push_dag_dfs(
    id: &str,
    prefix: &str,
    is_last: bool,
    by_id: &BTreeMap<&str, &DagNode>,
    dag_path: &Path,
    visited: &mut BTreeSet<String>,
    out: &mut Vec<AgentSource>,
) {
    if out.len() >= MAX_TRAJECTORY_WORKERS || !visited.insert(id.to_owned()) {
        return;
    }
    let Some(node) = by_id.get(id) else {
        return;
    };
    let branch = if prefix.is_empty()
        && !node
            .parent
            .as_deref()
            .is_some_and(|p| by_id.contains_key(p))
    {
        String::new()
    } else if is_last {
        format!("{prefix}└─ ")
    } else {
        format!("{prefix}├─ ")
    };
    let status = match node.status.as_str() {
        "green" => AgentStatus::Green,
        "red" => AgentStatus::Red,
        _ if node.worker_heartbeat_ms > 0 || node.worker.is_some() => AgentStatus::Running,
        _ => AgentStatus::Idle,
    };
    let updated_ms = [node.updated_ms, node.worker_heartbeat_ms]
        .into_iter()
        .filter(|&v| v > 0)
        .max();
    out.push(AgentSource {
        name: node.id.clone(),
        tree: branch,
        status,
        session: worker_journal_path(dag_path, &node.id),
        trajectory: None,
        started_ms: (node.updated_ms > 0).then_some(node.updated_ms),
        updated_ms,
    });
    let next_prefix = if prefix.is_empty() && node.parent.is_none() {
        "  ".to_owned()
    } else if is_last {
        format!("{prefix}   ")
    } else {
        format!("{prefix}│  ")
    };
    let children: Vec<&str> = node
        .children
        .iter()
        .map(String::as_str)
        .filter(|c| by_id.contains_key(c))
        .collect();
    for (idx, child) in children.iter().enumerate() {
        push_dag_dfs(
            child,
            &next_prefix,
            idx + 1 == children.len(),
            by_id,
            dag_path,
            visited,
            out,
        );
    }
}

fn worker_journal_path(dag_path: &Path, node_id: &str) -> Option<PathBuf> {
    let path = dag_path
        .parent()?
        .join("workers")
        .join(format!("{node_id}.jsonl"));
    path.is_file().then_some(path)
}
