//! Terminal lifecycle, safe panic/signal restoration, host probing, and the
//! shared production/harness TUI event loop (`ZPT-009`).
//!
//! Zero `unsafe` code: Unix signal ownership delegates safely to
//! [`crate::external_editor::SignalGuard`]. Emits non-blocking `OSC 10/11/4` and
//! `CSI ?996n`/`?2031h` host probes on terminal entry and unsubscribes on `Drop`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;

use crate::backend::BackendError;
use crate::core::{Agent, AgentError};
use crate::error::ZenpiError;
use crate::project_workspace::OwnerControl;
use crate::runtime::{BackgroundRunner, JobOutcome, RuntimeConfig, RuntimeEvent};
use crate::slash::SessionAction;
use crate::tui::app::{
    FileCompletionQuery, FileCompletionResult, MAX_TUI_PROVIDER_EVENTS, MessageRole, TuiAction,
    TuiConfig, TuiError, TuiState, complete_file_query,
};
use crate::tui::host::{
    ProjectRuntimeHost, TuiJobResult, TuiRequest, TuiRequestKind, drain_tui_provider_events,
    reload_state_from_agent,
};
use crate::tui::loop_ops::{
    ExternalEditorHost, LoopJobState, drain_runner_event, drain_tui_effects, flush_checkpoints,
    handle_submission, local_turn_input, refresh_session_list, write_terminal_clipboard,
};
use crate::tui::probe::{
    CSI_SUBSCRIBE_APPEARANCE, CSI_UNSUBSCRIBE_APPEARANCE, build_initial_probe,
};
use crate::tui::slash::{
    SlashDispatchAction, bounded_display, coordinator_holding, respond_tui_approval,
};
use crate::tui::workspace::{ProjectTabMetadata, TuiLayoutPersistence};

const MIN_LOOP_INTERVAL: Duration = Duration::from_millis(1);
const CHECKPOINT_QUIET: Duration = Duration::from_secs(1);
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(250);

/// Coalesces dirty notifications and caps redraws at one frame per interval.
#[derive(Debug, Clone)]
pub struct RenderScheduler {
    interval: Duration,
    dirty: bool,
    last_render: Option<Instant>,
    frames: u64,
}

impl RenderScheduler {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: interval.max(MIN_LOOP_INTERVAL),
            dirty: true,
            last_render: None,
            frames: 0,
        }
    }
    pub fn request(&mut self) {
        self.dirty = true;
    }
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    pub fn due(&self, now: Instant) -> bool {
        self.dirty
            && self
                .last_render
                .is_none_or(|last| now.saturating_duration_since(last) >= self.interval)
    }
    pub fn rendered(&mut self, now: Instant) {
        self.dirty = false;
        self.last_render = Some(now);
        self.frames = self.frames.saturating_add(1);
    }
    pub fn frame_count(&self) -> u64 {
        self.frames
    }
}

/// Scripted IO hook for [`run_async_with_harness`], sharing the exact same production loop.
#[doc(hidden)]
pub struct TuiHarness {
    pub events: mpsc::Receiver<Event>,
    pub screen: Arc<Mutex<ratatui::backend::TestBackend>>,
}

pub(crate) enum TuiIo {
    Terminal,
    Harness(TuiHarness),
}

pub(crate) enum LoopEvents {
    Terminal,
    Scripted {
        events: mpsc::Receiver<Event>,
        pending: Option<Event>,
    },
}

impl LoopEvents {
    pub(crate) fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        match self {
            Self::Terminal => event::poll(timeout),
            Self::Scripted { events, pending } => {
                if pending.is_some() {
                    return Ok(true);
                }
                match events.recv_timeout(timeout) {
                    Ok(ev) => {
                        *pending = Some(ev);
                        Ok(true)
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err(io::Error::other("scripted input closed"))
                    }
                }
            }
        }
    }

    pub(crate) fn read(&mut self) -> io::Result<Event> {
        match self {
            Self::Terminal => event::read(),
            Self::Scripted { events, pending } => match pending.take() {
                Some(ev) => Ok(ev),
                None => events
                    .recv()
                    .map_err(|_| io::Error::other("scripted input closed")),
            },
        }
    }
}

pub(crate) enum LoopBackend {
    Terminal(CrosstermBackend<io::Stdout>),
    Harness(Arc<Mutex<ratatui::backend::TestBackend>>),
}

impl LoopBackend {
    fn with_test<T>(
        screen: &Mutex<ratatui::backend::TestBackend>,
        f: impl FnOnce(&mut ratatui::backend::TestBackend) -> Result<T, std::convert::Infallible>,
    ) -> io::Result<T> {
        let mut backend = screen
            .lock()
            .map_err(|_| io::Error::other("test screen lock poisoned"))?;
        f(&mut backend).map_err(|never| match never {})
    }
}

macro_rules! loop_backend_call {
    ($self:expr, $b:ident => $call:expr) => {
        match $self {
            LoopBackend::Terminal($b) => $call,
            LoopBackend::Harness(screen) => LoopBackend::with_test(screen, |$b| $call),
        }
    };
}

impl ratatui::backend::Backend for LoopBackend {
    type Error = io::Error;
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        loop_backend_call!(self, b => b.draw(content))
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        loop_backend_call!(self, b => b.hide_cursor())
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        loop_backend_call!(self, b => b.show_cursor())
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        loop_backend_call!(self, b => b.get_cursor_position())
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, pos: P) -> io::Result<()> {
        loop_backend_call!(self, b => b.set_cursor_position(pos))
    }
    fn clear(&mut self) -> io::Result<()> {
        loop_backend_call!(self, b => b.clear())
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
        loop_backend_call!(self, b => b.clear_region(clear_type))
    }
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        loop_backend_call!(self, b => b.size())
    }
    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        loop_backend_call!(self, b => b.window_size())
    }
    fn flush(&mut self) -> io::Result<()> {
        loop_backend_call!(self, b => ratatui::backend::Backend::flush(b))
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;
static PANIC_RESTORE_PENDING: AtomicBool = AtomicBool::new(false);

fn restore_terminal_screen(#[cfg(unix)] original: Option<&crate::external_editor::TerminalState>) {
    let mut out = io::stdout();
    let _ = out.write_all(CSI_UNSUBSCRIBE_APPEARANCE);
    let _ = execute!(
        out,
        Show,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    #[cfg(unix)]
    if let Some(orig) = original {
        let _ = orig.reclaim();
        let _ = orig.restore(false);
    }
}

pub(crate) struct TerminalGuard {
    active: bool,
    #[cfg(unix)]
    pub(crate) original_terminal: Option<Arc<crate::external_editor::TerminalState>>,
    #[cfg(unix)]
    signals: Option<crate::external_editor::SignalGuard>,
    previous_panic_hook: Option<Arc<PanicHook>>,
}

impl TerminalGuard {
    fn detached() -> Self {
        Self {
            active: false,
            #[cfg(unix)]
            original_terminal: None,
            #[cfg(unix)]
            signals: None,
            previous_panic_hook: None,
        }
    }

    fn enter() -> Result<Self, TuiError> {
        #[cfg(unix)]
        let signals = crate::external_editor::SignalGuard::install()?;
        #[cfg(unix)]
        let original_terminal = crate::external_editor::TerminalState::capture()
            .ok()
            .map(Arc::new);
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        ) {
            let _ = execute!(
                stdout,
                Show,
                DisableMouseCapture,
                DisableBracketedPaste,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            return Err(TuiError::Io(err));
        }
        let _ = stdout.write_all(CSI_SUBSCRIBE_APPEARANCE);
        let _ = stdout.write_all(&build_initial_probe(true));
        let _ = stdout.flush();

        let previous: Arc<PanicHook> = Arc::new(std::panic::take_hook());
        let chained = Arc::clone(&previous);
        let owner = std::thread::current().id();
        #[cfg(unix)]
        let hook_orig = original_terminal.clone();
        PANIC_RESTORE_PENDING.store(true, Ordering::SeqCst);
        std::panic::set_hook(Box::new(move |info| {
            let restores = cfg!(panic = "abort") || std::thread::current().id() == owner;
            if restores && PANIC_RESTORE_PENDING.swap(false, Ordering::SeqCst) {
                restore_terminal_screen(
                    #[cfg(unix)]
                    hook_orig.as_deref(),
                );
            }
            chained(info);
        }));
        Ok(Self {
            active: true,
            #[cfg(unix)]
            original_terminal,
            #[cfg(unix)]
            signals: Some(signals),
            previous_panic_hook: Some(previous),
        })
    }

    #[cfg(unix)]
    pub(crate) fn suspend_editor(
        &mut self,
        reset_reader: fn() -> io::Result<()>,
    ) -> Result<(), TuiError> {
        let orig = self
            .original_terminal
            .as_ref()
            .ok_or_else(|| io::Error::other("External editor requires foreground stdin"))?;
        reset_reader()?;
        orig.flush()?;
        self.active = false;
        let screen = execute!(
            io::stdout(),
            Show,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let raw = disable_raw_mode();
        screen.and(raw).and(orig.restore(true))?;
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn resume_editor(
        &mut self,
        reset_reader: fn() -> io::Result<()>,
        terminal: &mut Terminal<LoopBackend>,
    ) -> Result<(), TuiError> {
        let orig = self
            .original_terminal
            .as_ref()
            .ok_or_else(|| io::Error::other("External editor requires foreground stdin"))?;
        orig.reclaim()?;
        reset_reader()?;
        orig.flush()?;
        orig.restore(false)?;
        enable_raw_mode()?;
        self.active = true;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        )?;
        terminal.resize(terminal.size()?.into())?;
        Ok(())
    }

    pub(crate) fn termination_requested(&self) -> bool {
        #[cfg(unix)]
        {
            self.signals
                .as_ref()
                .is_some_and(crate::external_editor::SignalGuard::requested)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn leave(&mut self) {
        let hook_restored = self.previous_panic_hook.is_some()
            && !PANIC_RESTORE_PENDING.swap(false, Ordering::SeqCst);
        if self.active && !hook_restored {
            restore_terminal_screen(
                #[cfg(unix)]
                self.original_terminal.as_deref(),
            );
        }
        self.active = false;
        #[cfg(unix)]
        drop(self.signals.take());
        if let Some(prev) = self.previous_panic_hook.take()
            && !std::thread::panicking()
        {
            drop(std::panic::take_hook());
            match Arc::try_unwrap(prev) {
                Ok(h) => std::panic::set_hook(h),
                Err(h) => std::panic::set_hook(Box::new(move |i| h(i))),
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.leave();
    }
}

impl TuiIo {
    fn open(self) -> Result<(TerminalGuard, Terminal<LoopBackend>, LoopEvents), TuiError> {
        match self {
            Self::Terminal => {
                let mut guard = TerminalGuard::enter()?;
                match Terminal::new(LoopBackend::Terminal(CrosstermBackend::new(io::stdout()))) {
                    Ok(term) => Ok((guard, term, LoopEvents::Terminal)),
                    Err(err) => {
                        guard.leave();
                        Err(err.into())
                    }
                }
            }
            Self::Harness(h) => Ok((
                TerminalGuard::detached(),
                Terminal::new(LoopBackend::Harness(h.screen))?,
                LoopEvents::Scripted {
                    events: h.events,
                    pending: None,
                },
            )),
        }
    }
}

/// Run the production TUI with default profile.
pub fn run_async(agent: Agent) -> Result<(), ZenpiError> {
    run_async_with_profile(agent, None)
}

/// Run the production TUI with an explicit CLI profile.
pub fn run_async_with_profile(agent: Agent, profile: Option<String>) -> Result<(), ZenpiError> {
    run_tui_loop(
        agent,
        profile,
        #[cfg(feature = "remote")]
        None,
        TuiIo::Terminal,
    )
}

/// Run the exact same production TUI loop against a scripted `TuiHarness`.
#[doc(hidden)]
pub fn run_async_with_harness(agent: Agent, harness: TuiHarness) -> Result<(), ZenpiError> {
    run_tui_loop(
        agent,
        None,
        #[cfg(feature = "remote")]
        None,
        TuiIo::Harness(harness),
    )
}

pub(crate) fn run_tui_loop(
    agent: Agent,
    profile: Option<String>,
    #[cfg(feature = "remote")] remote: Option<crate::host_pair::HostPairOptions>,
    io_mode: TuiIo,
) -> Result<(), ZenpiError> {
    let mut shared = Arc::new(Mutex::new(agent));
    let mut approvals: BTreeMap<String, OwnerControl> = BTreeMap::new();
    let worker_state = Arc::clone(&shared);
    #[cfg(feature = "remote")]
    let mut remote_bridge = crate::tui::remote::RemoteHostBridge::start(remote)?;
    #[cfg(feature = "remote")]
    let worker_progress = Arc::clone(&remote_bridge.progress);

    let runner = BackgroundRunner::spawn(
        move |mut req: TuiRequest, token| -> Result<TuiJobResult, AgentError> {
            #[cfg(feature = "remote")]
            let is_local = req.remote_identity.is_none();
            #[cfg(not(feature = "remote"))]
            let is_local = true;
            if token.is_cancelled() && is_local {
                return Err(AgentError::Backend(BackendError::Cancelled));
            }
            let mut ag = req
                .owner
                .as_ref()
                .unwrap_or(&worker_state)
                .lock()
                .map_err(|_| AgentError::InvalidTurn("agent lock poisoned".into()))?;
            #[cfg(feature = "remote")]
            if let Some((env, dev)) = &req.remote_identity {
                let _ = crate::remote::command::persist_progress(
                    &mut ag,
                    env,
                    dev,
                    crate::remote::protocol::ExecutionState::Running,
                );
                worker_progress.record(env, dev, crate::remote::protocol::ExecutionState::Running);
            }
            let tool_events = Arc::clone(&req.provider_events);
            #[cfg(feature = "remote")]
            let desktop_preview = req.local_preview_project.as_deref().map(|proj| {
                worker_progress
                    .desktop_text()
                    .begin(proj, ag.session().session_id())
            });
            let tool_sink = Arc::new(move |ev| {
                if let Ok(mut pending) = tool_events.lock() {
                    pending.push_agent(ev);
                }
            });
            let execution = req.execution.take();
            let run = |ag: &mut Agent| {
                ag.with_live_tool_events(tool_sink, |ag| -> Result<TuiJobResult, AgentError> {
                    Ok(match req.kind {
                        TuiRequestKind::Model => {
                            #[cfg(feature = "remote")]
                            let input = if req.remote_prompt {
                                crate::remote::command::prompt_input(ag, req.text)?
                            } else {
                                local_turn_input(ag, req.text)?
                            };
                            #[cfg(not(feature = "remote"))]
                            let input = local_turn_input(ag, req.text)?;
                            TuiJobResult::Model(ag.process_with_cancel_and_events(
                                input,
                                || token.is_cancelled(),
                                &mut |ev| {
                                    #[cfg(feature = "remote")]
                                    if let Some(p) = &desktop_preview {
                                        p.update(&ev);
                                    }
                                    #[cfg(feature = "remote")]
                                    if let Some((env, dev)) = &req.remote_identity {
                                        worker_progress.provider_event(env, dev, &ev);
                                    }
                                    if let Ok(mut pending) = req.provider_events.lock() {
                                        pending.push(ev, MAX_TUI_PROVIDER_EVENTS);
                                    }
                                    Ok(())
                                },
                            )?)
                        }
                        TuiRequestKind::ResourceControl => TuiJobResult::ResourceControl(
                            crate::slash_actions::resource_control_value(ag, &req.text, || {
                                token.is_cancelled()
                            })?
                            .ok_or_else(|| {
                                AgentError::InvalidTurn("unknown resource control".into())
                            })?,
                        ),
                        TuiRequestKind::UserShell => TuiJobResult::UserShell(
                            ag.run_user_shell_with_cancel(&req.text, || token.is_cancelled())?,
                        ),
                    })
                })
            };
            let result = match execution {
                Some(Ok(exec)) => exec
                    .run_cancelable(&mut ag, &|| token.is_cancelled(), run)
                    .and_then(|v| v),
                Some(Err(err)) => Err(AgentError::InvalidTurn(err)),
                None => run(&mut ag),
            };
            #[cfg(feature = "remote")]
            if let Some((env, dev)) = &req.remote_identity {
                crate::tui::remote::record_remote_completion(
                    &mut ag,
                    &worker_progress,
                    env,
                    dev,
                    &result,
                );
            }
            let result = result?;
            token.mark_completed();
            Ok(result)
        },
        RuntimeConfig::default(),
    );

    let completion_runner = BackgroundRunner::spawn(
        |query: FileCompletionQuery,
         token|
         -> Result<(FileCompletionQuery, FileCompletionResult), String> {
            let entries = complete_file_query(&query, || token.is_cancelled())?;
            token.mark_completed();
            Ok((query, entries))
        },
        RuntimeConfig::default(),
    );

    let mut state = TuiState::default();
    if let Ok(ag) = shared.lock() {
        state.set_active_project_metadata(ProjectTabMetadata::from_session(ag.session()));
        let _ = state.update_model_catalog(&ag);
        state.update_resource_catalog(&ag.resource_snapshot());
        reload_state_from_agent(&mut state, &ag);
        state.refresh_session_snapshot(ag.session());
        refresh_session_list(&mut state, ag.session());
    }
    let mut layout_persistence = TuiLayoutPersistence::discover(profile);
    if let Err(err) = layout_persistence.restore(&mut state) {
        state.push_message(
            MessageRole::Error,
            format!("layout preferences ignored; using defaults: {err}"),
        );
        layout_persistence.disable();
    }
    let mut project_host =
        ProjectRuntimeHost::new(&mut state, Arc::clone(&shared)).map_err(ZenpiError::Message)?;
    if let Err(err) = project_host.restore_shared_workspace(&mut state) {
        state.push_message(
            MessageRole::Error,
            format!("Shared project workspace could not be restored: {err}"),
        );
    }
    shared = project_host.active(&state);
    let _ = state.refresh_dag_if_due(true);

    let config = TuiConfig::default();
    let mut jobs = LoopJobState::new();
    let mut editor = ExternalEditorHost::capture_startup();
    let (mut guard, mut terminal, mut events) = match io_mode.open() {
        Ok(opened) => opened,
        Err(err) => {
            let _ = runner.shutdown_and_join();
            jobs.new_sessions.shutdown();
            let _ = completion_runner.shutdown_and_join();
            return Err(ZenpiError::Message(err.to_string()));
        }
    };

    let (frame_interval, poll_interval) = (
        config.frame_interval.max(MIN_LOOP_INTERVAL),
        config.poll_interval.max(MIN_LOOP_INTERVAL),
    );
    let mut scheduler = RenderScheduler::new(frame_interval);
    let (mut resize_pending, mut last_tick) = (false, Instant::now());
    let mut last_file_query: Option<FileCompletionQuery> = None;
    let mut last_traj_seq: Option<u64> = None;
    if let Ok(ag) = shared.try_lock() {
        jobs.controls.remember_owner(state.active_project(), &ag);
    }
    let (mut last_checkpoint, mut last_input) = (
        Instant::now() - CHECKPOINT_INTERVAL,
        Instant::now() - CHECKPOINT_QUIET,
    );

    let loop_result = (|| -> Result<(), ZenpiError> {
        'outer: loop {
            if editor
                .poll(&mut state, &mut guard, &mut terminal, Some(&shared))
                .map_err(|e| ZenpiError::Message(e.to_string()))?
            {
                scheduler.request();
            }
            if guard.termination_requested() {
                break;
            }
            if editor.active() {
                std::thread::sleep(poll_interval.min(Duration::from_millis(20)));
                continue;
            }
            #[cfg(feature = "remote")]
            {
                project_host.poll_remote_workers();
                if remote_bridge.step_pairing(&mut terminal, &mut events, &mut scheduler)? {
                    continue 'outer;
                }
                if remote_bridge.drain_mailbox(
                    &mut state,
                    &mut project_host,
                    &runner,
                    &mut jobs.active_job,
                    &mut jobs.active_kind,
                    &mut jobs.active_project,
                    &mut jobs.active_owner,
                    &mut jobs.streams,
                    &jobs.pending,
                    &jobs.new_sessions,
                    &jobs.controls,
                    &mut scheduler,
                ) {
                    shared = project_host.active(&state);
                    scheduler.request();
                }
            }
            if state.project_checkpoint_dirty()
                && let Err(err) = project_host.sync_subtab_view(&mut state)
            {
                state.set_status(format!("subtab checkpoint rejected: {err}"));
            }
            if jobs
                .new_sessions
                .poll(&mut state, &mut project_host, &mut jobs.controls)
                || jobs.controls.poll(&mut state)
            {
                scheduler.request();
            }
            while let Ok(ev) = completion_runner.try_next_event() {
                if let RuntimeEvent::Completed {
                    outcome: JobOutcome::Succeeded((q, res)),
                    ..
                } = ev
                    && state.file_completion_query().as_ref() == Some(&q)
                {
                    state.apply_file_completion(res);
                    scheduler.request();
                }
            }
            if let Some(q) = state.file_completion_query()
                && last_file_query.as_ref() != Some(&q)
            {
                last_file_query = Some(q.clone());
                let _ = completion_runner.try_submit(q);
            }

            approvals.clear();
            for (proj, control) in project_host.pool.control_handles() {
                if let Some(coord) = control.approval.as_ref() {
                    for req in coord.drain_pending() {
                        state.present_approval_for(proj.clone(), req);
                        state.set_status("Approval required");
                        scheduler.request();
                    }
                }
                approvals.insert(proj, control);
            }

            let visible_project = state.active_project().to_owned();
            if let Some(job_id) = jobs.active_job {
                if let Some(proj) = jobs.active_project.as_deref()
                    && let Some(idx) = state.project_index(proj)
                {
                    state.select_project_tab(idx);
                }
                if let Some(buf) = jobs.streams.get(&job_id)
                    && drain_tui_provider_events(&mut state, job_id.get(), buf)
                {
                    scheduler.request();
                }
            }
            while let Ok(ev) = runner.try_next_event() {
                drain_runner_event(ev, &mut state, &shared, &mut jobs, &mut scheduler);
            }
            if let Some(idx) = state.project_index(&visible_project) {
                state.select_project_tab(idx);
            }
            if jobs.active_job.is_none() {
                #[cfg(feature = "remote")]
                remote_bridge.clear_active_prompt();
                jobs.active_project = None;
                jobs.active_owner = None;
            }

            let queued_proj = jobs.pending.projects.front().cloned();
            if jobs.active_job.is_none()
                && !queued_proj.as_deref().is_some_and(|p| {
                    jobs.new_sessions.owns(p) || project_host.remote_workers_busy(p)
                })
                && let Some((kind, text)) = jobs.pending.pop()
            {
                jobs.pending.sync_projection(&mut state);
                if let Some(idx) = queued_proj.as_deref().and_then(|k| state.project_index(k)) {
                    state.select_project_tab(idx);
                    shared = project_host.active(&state);
                }
                jobs.submit(
                    &mut state,
                    &mut project_host,
                    &shared,
                    &runner,
                    kind,
                    text,
                    true,
                );
            }
            if let Some(idx) = state.project_index(&visible_project) {
                state.select_project_tab(idx);
                shared = project_host.active(&state);
            }

            if last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL
                && last_input.elapsed() >= CHECKPOINT_QUIET
            {
                flush_checkpoints(&mut state, &mut layout_persistence);
                last_checkpoint = Instant::now();
            }
            let now = Instant::now();
            if state.poll_appearance_hold(now) {
                scheduler.request();
            }
            if state.poll_ephemeral_toasts(now) {
                scheduler.request();
            }
            if state.refresh_dag_if_due(false) {
                scheduler.request();
            }
            if state.trajectory_open() {
                if let Ok(ag) = shared.try_lock() {
                    let seq = ag.session().next_sequence();
                    if last_traj_seq != Some(seq)
                        && let Ok(turns) = ag.selected_history()
                    {
                        state.sync_trajectory_from_turns(&turns);
                        last_traj_seq = Some(seq);
                        scheduler.request();
                    }
                }
            } else {
                last_traj_seq = None;
            }
            if state.is_busy() && now.saturating_duration_since(last_tick) >= poll_interval {
                state.tick();
                scheduler.request();
                last_tick = now;
            }
            if state.take_dirty() {
                scheduler.request();
            }
            if scheduler.due(now) {
                if resize_pending {
                    terminal
                        .autoresize()
                        .map_err(|e| ZenpiError::Message(e.to_string()))?;
                    resize_pending = false;
                }
                terminal
                    .draw(|frame| state.render_bentobox(frame, &config.title))
                    .map_err(|e| ZenpiError::Message(e.to_string()))?;
                scheduler.rendered(Instant::now());
            }

            let mut wait = if scheduler.is_dirty() {
                frame_interval.min(poll_interval)
            } else {
                poll_interval
            };
            if state.has_shell() {
                wait = wait.min(Duration::from_millis(16));
            }
            state.pump_shell();
            if !events
                .poll(wait)
                .map_err(|e| ZenpiError::Message(e.to_string()))?
            {
                state.pump_shell();
                continue;
            }
            last_input = Instant::now();
            for _ in 0..32 {
                let ev = events
                    .read()
                    .map_err(|e| ZenpiError::Message(e.to_string()))?;
                if matches!(ev, Event::Resize(_, _)) {
                    resize_pending = true;
                }
                if matches!(ev, Event::Key(k) if k.kind == KeyEventKind::Release) {
                    if !events.poll(Duration::ZERO).unwrap_or(false) {
                        break;
                    }
                    continue;
                }
                let action = state.handle_event(ev);
                if drain_tui_effects(&mut state, &mut project_host, &mut shared, &mut scheduler) {
                    break 'outer;
                }
                match action {
                    TuiAction::Quit => break 'outer,
                    TuiAction::Interrupt | TuiAction::ForceKill => {
                        if let Some(id) = jobs.active_job {
                            let _ = runner.try_cancel(id);
                            if let Some(proj) = jobs.active_project.as_deref()
                                && let Some(coord) =
                                    approvals.get(proj).and_then(|c| c.approval.as_ref())
                            {
                                coord.emergency_cancel();
                            }
                            state.set_status("Interrupt requested");
                        } else if !jobs.new_sessions.cancel_current(&mut state) {
                            jobs.pending.cancel(&mut state);
                        }
                        scheduler.request();
                    }
                    TuiAction::Copy(text) => {
                        let _ = write_terminal_clipboard(&text);
                        scheduler.request();
                    }
                    TuiAction::OpenExternalEditor => {
                        editor
                            .start(&mut state, &mut guard, &mut terminal, Some(&shared))
                            .map_err(|e| ZenpiError::Message(e.to_string()))?;
                        scheduler.request();
                    }
                    TuiAction::OpenSession(path) => {
                        match project_host.resume_session(&mut state, &SessionAction::Open { path })
                        {
                            Ok(d) => state.push_message(
                                MessageRole::System,
                                format!("session opened:\n{}", bounded_display(&d.to_string())),
                            ),
                            Err(err) => state.push_message(
                                MessageRole::Error,
                                format!("session open failed: {err}"),
                            ),
                        }
                        scheduler.request();
                    }
                    TuiAction::RespondApproval {
                        project,
                        request_id,
                        turn_id,
                        call_id,
                        allow,
                        remember,
                    } => {
                        let res = coordinator_holding(&approvals, &project, &request_id)
                            .ok_or(crate::approval::ApprovalError::UnknownRequest)
                            .and_then(|coord| {
                                respond_tui_approval(
                                    &mut state,
                                    &coord,
                                    jobs.active_project.as_deref(),
                                    (&project, &request_id, &turn_id, &call_id),
                                    (allow, remember),
                                )
                            });
                        if let Err(err) = res {
                            state.push_message(
                                MessageRole::Error,
                                format!("Approval unavailable: {err}"),
                            );
                        }
                        scheduler.request();
                    }
                    TuiAction::Submit(text) => {
                        if handle_submission(
                            &mut state,
                            &mut project_host,
                            &mut shared,
                            &runner,
                            &mut jobs,
                            text,
                        ) == SlashDispatchAction::Quit
                        {
                            break 'outer;
                        }
                        scheduler.request();
                    }
                    TuiAction::Redraw => scheduler.request(),
                    TuiAction::None | TuiAction::OpenPairing => {}
                }
                if !events.poll(Duration::ZERO).unwrap_or(false) {
                    break;
                }
            }
        }
        Ok(())
    })();

    editor.shutdown(&mut state);
    let _ = runner.shutdown_and_join();
    jobs.new_sessions.shutdown();
    let _ = completion_runner.shutdown_and_join();
    if !layout_persistence.disabled {
        let _ = layout_persistence.save_project_checkpoint(&state);
    }
    guard.leave();
    loop_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_scheduler_coalesces_dirty_frames_at_interval() {
        let mut sched = RenderScheduler::new(Duration::from_millis(16));
        let t0 = Instant::now();
        assert!(sched.due(t0));
        sched.rendered(t0);
        assert_eq!(sched.frame_count(), 1);
        assert!(!sched.due(t0));
        sched.request();
        assert!(!sched.due(t0 + Duration::from_millis(4)));
        assert!(sched.due(t0 + Duration::from_millis(20)));
    }
}
