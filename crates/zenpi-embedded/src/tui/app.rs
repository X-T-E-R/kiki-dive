//! Slim root [`TuiState`], typed [`TuiEffect`] queue, streaming projection, and
//! bounded file/clipboard helpers (`ZPT-009`).
//!
//! Unifies all modular v4 panes (`transcript`, `composer`, `palette`, `approvals`,
//! `files`, `sessions`, `pty`), `ChromeState`, `RailState`, `NavigatorState`,
//! `BentoController`, `DashboardState`, `TuiTheme` + `AppearanceSyncHold`, and
//! `ToastStack` behind ONE single renderer (`shell::render_live_shell`).

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::Event;
use ratatui::Frame;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::approval::ApprovalRequest;
use crate::backend::Usage;
use crate::input_queue::{InputQueueReply, QueuedInput};
use crate::pty_shell::PtyShell;
use crate::resource_loader::ResourceSnapshot;
use crate::session::{SessionStore, SessionSummary};
use crate::slash::{self, InputRoute, SlashError};
use crate::synergy::bento::{
    Direction, LayoutModel, PageViewMode, PaneCapabilities, PaneId, PresetKind, TabId,
};
use crate::synergy::tokens::ThemeMode;
use crate::tui::approvals::{ApprovalInspectorState, ApprovalItem};
use crate::tui::bento::BentoSlotRecord;
use crate::tui::chrome::ChromeHitTarget;
use crate::tui::composer::{BusyState, ComposerState};
use crate::tui::dashboard::DashboardEffect;
use crate::tui::files::FilesPaneState;
use crate::tui::navigator::NavigatorState;
use crate::tui::overlay::{InteractionMode, ToastStack};
use crate::tui::palette::PaletteState;
use crate::tui::panes::{
    LivePaneKind, LivePaneRegistry, live_filter_for_preset, preset_live_panes,
};
use crate::tui::probe::{
    AppearanceSyncHold, HostTerminalPalette, ProbeResponse, TerminalProbeParser,
};
use crate::tui::pty::PtyPaneState;
use crate::tui::rail::{RailMode, RailState};
use crate::tui::sessions::{NewSessionChoice, SessionRow, SessionRowMeta, SessionsPaneState};
use crate::tui::shell::{ShellHitState, SynergyTuiShell, render_live_shell};
use crate::tui::trajectory::TrajectoryViewer;
use crate::tui::transcript::{ToolCard, ToolCardStatus, TranscriptRole, TranscriptState};
use crate::tui::workspace::{
    ProjectIntent, SessionPaneSnapshot, WorkspaceStore, inline_token, truncate_bytes,
};
use crate::view_model::{
    StreamingBlock, SynergyViewProjection, ToolStatus, ViewBlock, ViewEvent, ViewEventKind,
};

pub const DEFAULT_MAX_MESSAGES: usize = 2_048;
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
pub const MAX_RENDER_LINES: usize = 8_192;
pub const MAX_TUI_PROVIDER_EVENTS: usize = 4_096;
pub const MAX_TUI_PROVIDER_BYTES: usize = 1024 * 1024;
pub const MAX_INPUT_LINES: usize = 8;
pub const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_millis(16);
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageRole {
    User,
    Assistant,
    Reasoning,
    Tool,
    System,
    Error,
}

impl MessageRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Reasoning => "reasoning",
            Self::Tool => "tool",
            Self::System => "system",
            Self::Error => "error",
        }
    }

    pub const fn to_transcript_role(self) -> TranscriptRole {
        match self {
            Self::User => TranscriptRole::User,
            Self::Assistant => TranscriptRole::Assistant,
            Self::Reasoning => TranscriptRole::Reasoning,
            Self::Tool => TranscriptRole::Tool,
            Self::System => TranscriptRole::System,
            Self::Error => TranscriptRole::Error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiMessage {
    pub role: MessageRole,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ViewBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
}

impl TuiMessage {
    pub fn new(role: MessageRole, text: impl Into<String>) -> Self {
        Self {
            role,
            text: bound_text(text.into()),
            blocks: Vec::new(),
            block_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRunStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ToolRunStatus {
    pub const fn to_card_status(self) -> ToolCardStatus {
        match self {
            Self::Running => ToolCardStatus::Running,
            Self::Succeeded => ToolCardStatus::Success,
            Self::Failed => ToolCardStatus::Failed,
            Self::Cancelled => ToolCardStatus::Denied,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    Submit(String),
    RespondApproval {
        project: String,
        request_id: String,
        turn_id: String,
        call_id: String,
        allow: bool,
        remember: bool,
    },
    OpenSession(String),
    Copy(String),
    OpenExternalEditor,
    OpenPairing,
    Quit,
    Interrupt,
    ForceKill,
    Redraw,
}

/// Typed host side-effects queued by view/key/mouse handlers and drained by `terminal.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiEffect {
    SubmitPrompt(String),
    SubmitShell(String),
    Steer {
        text: String,
    },
    Cancel,
    ForceKill,
    RespondApproval {
        project: String,
        request_id: String,
        turn_id: String,
        call_id: String,
        allow: bool,
        remember: bool,
        feedback: Option<String>,
    },
    RefreshStaleApproval {
        request_id: String,
    },
    SelectWorkspace(usize),
    CloseWorkspace(String),
    OpenDirectory(PathBuf),
    ReorderWorkspace {
        from: usize,
        to: usize,
    },
    SelectPage(usize),
    ClosePage(usize),
    AddPage,
    ReorderPage {
        from: usize,
        to: usize,
    },
    RenameWorkspace {
        index: usize,
        label: String,
    },
    RenamePage {
        index: usize,
        label: String,
    },
    CommitWorkspaceMutation,
    OpenPty,
    ResizePty {
        rows: u16,
        cols: u16,
    },
    WritePty(Vec<u8>),
    Dashboard(DashboardEffect),
    RefreshFiles,
    AttachFile(String),
    ResumeSession(String),
    NewSession,
    ForkSession(String),
    RefreshSessions,
    RefreshTrajectory,
    CopyText(String),
    SaveLayout,
    SaveCheckpoint,
    OpenExternalEditor,
    OpenPairing,
    Quit,
}

#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub title: String,
    pub max_messages: usize,
    pub poll_interval: Duration,
    pub frame_interval: Duration,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            title: "zenpi".into(),
            max_messages: DEFAULT_MAX_MESSAGES,
            poll_interval: DEFAULT_POLL_INTERVAL,
            frame_interval: DEFAULT_FRAME_INTERVAL,
        }
    }
}

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("terminal I/O failed: {0}")]
    Io(#[from] io::Error),
}

pub use crate::tui::app_workspace::{
    ExternalEditToken, FileCompletion, FileCompletionQuery, FileCompletionResult,
    FileCompletionScan, complete_file_query, terminal_clipboard_sequence,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TuiScheduledInput {
    pub id: String,
    pub revision: u64,
    pub project: String,
    pub kind: crate::tui::host::TuiRequestKind,
    pub text: String,
    #[serde(default)]
    pub interrupted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelCatalogView {
    pub entries: Vec<crate::providers::registry::ModelDescriptor>,
    pub active: Option<crate::providers::registry::ModelDescriptor>,
    pub reasoning_supported: bool,
    pub effort: Option<String>,
}

/// Clean slim root state for the v4 `herdr × zenterm` TUI.
pub struct TuiState {
    pub shell: SynergyTuiShell,
    pub rail: RailState,
    pub navigator: Option<NavigatorState>,
    pub panes: LivePaneRegistry,
    pub transcript: TranscriptState,
    pub composer: ComposerState,
    pub palette: PaletteState,
    pub approvals: ApprovalInspectorState,
    pub files: FilesPaneState,
    pub sessions: SessionsPaneState,
    pub pty_state: PtyPaneState,
    pub pty_shell: Option<PtyShell>,
    pub(crate) pty_scope: Option<(String, String)>,
    pub(crate) workspace: WorkspaceStore,
    pub interaction_mode: InteractionMode,
    pub toasts: ToastStack,
    pub hits: ShellHitState,
    pub approval_modal_open: bool,
    pub dirty: bool,
    pub(crate) messages: VecDeque<TuiMessage>,
    pub(crate) max_messages: usize,
    pub(crate) busy: bool,
    pub(crate) busy_since: Option<Instant>,
    pub(crate) status: String,
    pub(crate) streaming_job_id: Option<u64>,
    pub(crate) streaming_role: Option<MessageRole>,
    pub(crate) streaming_block: Option<StreamingBlock>,
    pub(crate) reasoning_job_id: Option<u64>,
    pub(crate) usage: Option<Usage>,
    pub(crate) session_snapshot: Option<SessionPaneSnapshot>,
    pub(crate) session_name: Option<String>,
    pub(crate) project_approvals: BTreeMap<String, Vec<ApprovalRequest>>,
    pub(crate) last_approval_feedback: Option<(String, String)>,
    pub(crate) queued_inputs: Vec<QueuedInput>,
    pub(crate) scheduled_inputs: Vec<TuiScheduledInput>,
    pub(crate) model_catalog: ModelCatalogView,
    pub(crate) auto_approve: bool,
    pub(crate) workspace_layout: LayoutModel,
    pub(crate) workspace_layouts: BTreeMap<TabId, LayoutModel>,
    pub(crate) layout_dirty: bool,
    pub(crate) layout_reset_tabs: Vec<TabId>,
    pub(crate) last_viewport: (u16, u16),
    pub(crate) pending_project_intent: Option<ProjectIntent>,
    pub(crate) probe_parser: TerminalProbeParser,
    pub(crate) host_palette: HostTerminalPalette,
    pub(crate) appearance_hold: AppearanceSyncHold,
    pub(crate) native_canvas: bool,
    pub(crate) effects: VecDeque<TuiEffect>,
    pub(crate) last_ctrl_c: Option<Instant>,
    pub(crate) last_chrome_click: Option<(ChromeHitTarget, u64)>,
    pub(crate) clock_origin: Instant,
    pub(crate) next_toast_seq: u64,
    pub(crate) draft_epoch: u64,
    pub(crate) next_edit_token: u64,
    pub(crate) active_edit_token: Option<ExternalEditToken>,
    pub(crate) terminal_snapshot: String,
    pub(crate) trajectory: Option<TrajectoryViewer>,
    pub(crate) trajectory_history_override: Option<Vec<crate::core::Turn>>,
    pub(crate) trajectory_revision: u64,
    pub(crate) new_session_choice: Option<NewSessionChoice>,
    pub(crate) discard_before_new: Option<(String, Vec<String>, bool)>,
    pub(crate) status_toast_expires: Option<Instant>,
    pub(crate) dag_cache: crate::tui::loop_ops::DagPollCache,
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MESSAGES)
    }
}

impl TuiState {
    /// Construct the default live v4 TUI: single borderless `Chat` pane ready on frame 0,
    /// `RailMode::Hidden`, 1-row auto-hiding Chrome, zero permanent bottom footer.
    pub fn new(max_messages: usize) -> Self {
        let mut shell = SynergyTuiShell::default();
        shell
            .bento
            .register_slot(BentoSlotRecord::new("chat", "Chat"));
        let _ = shell.bento.freeform.tile_grid(&["chat".into()], 1, 1);
        let _ = shell.bento.freeform.set_focus("chat");
        let caps = PaneCapabilities {
            browser: false,
            terminal: true,
        };
        shell
            .bento
            .set_live_filter(Some(live_filter_for_preset(PresetKind::Project, caps)));

        let mut panes = LivePaneRegistry::new();
        panes.register("chat", LivePaneKind::Chat);
        for &(pane_id, kind) in preset_live_panes(PresetKind::Project) {
            panes.register(pane_id.as_str(), kind);
        }
        let initial_mode = shell.theme().mode();
        let workspace_layout = LayoutModel::new(TabId::Project);
        let mut workspace_layouts = BTreeMap::new();
        workspace_layouts.insert(TabId::Project, workspace_layout.clone());

        let mut transcript = TranscriptState::new();
        transcript.set_max_messages(max_messages.max(1));

        Self {
            shell,
            rail: RailState {
                mode: RailMode::Hidden,
                ..RailState::default()
            },
            navigator: None,
            panes,
            transcript,
            composer: ComposerState::new("default"),
            palette: PaletteState::new(),
            approvals: ApprovalInspectorState::new(),
            files: FilesPaneState::new(),
            sessions: SessionsPaneState::new(),
            pty_state: PtyPaneState::new(),
            pty_shell: None,
            pty_scope: None,
            workspace: WorkspaceStore::default(),
            interaction_mode: InteractionMode::Normal,
            toasts: ToastStack::new(),
            hits: ShellHitState::default(),
            approval_modal_open: false,
            dirty: true,
            messages: VecDeque::new(),
            max_messages: max_messages.max(1),
            busy: false,
            busy_since: None,
            status: "Ready".into(),
            streaming_job_id: None,
            streaming_role: None,
            streaming_block: None,
            reasoning_job_id: None,
            usage: None,
            session_snapshot: None,
            session_name: None,
            project_approvals: BTreeMap::new(),
            last_approval_feedback: None,
            queued_inputs: Vec::new(),
            scheduled_inputs: Vec::new(),
            model_catalog: ModelCatalogView::default(),
            auto_approve: false,
            workspace_layout,
            workspace_layouts,
            layout_dirty: false,
            layout_reset_tabs: Vec::new(),
            last_viewport: (120, 40),
            pending_project_intent: None,
            probe_parser: TerminalProbeParser::new(),
            host_palette: HostTerminalPalette::default(),
            appearance_hold: AppearanceSyncHold::new(initial_mode),
            native_canvas: false,
            effects: VecDeque::new(),
            last_ctrl_c: None,
            last_chrome_click: None,
            clock_origin: Instant::now(),
            next_toast_seq: 1,
            draft_epoch: 1,
            next_edit_token: 1,
            active_edit_token: None,
            terminal_snapshot: String::new(),
            trajectory: None,
            trajectory_history_override: None,
            trajectory_revision: 0,
            new_session_choice: None,
            discard_before_new: None,
            status_toast_expires: None,
            dag_cache: crate::tui::loop_ops::DagPollCache::default(),
        }
    }

    /// Render through the ONE AND ONLY v4 live shell compositor.
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let _ = render_live_shell(self, frame);
    }

    /// Alias kept for harness/caller parity — routes straight through `shell::render_live_shell`.
    pub fn render_bentobox(&mut self, frame: &mut Frame<'_>, _title: &str) {
        self.render(frame);
    }

    /// Route any crossterm terminal event cleanly into keys, mouse, paste, or resize.
    pub fn handle_event(&mut self, event: Event) -> TuiAction {
        match event {
            Event::Key(key) => crate::tui::keys::handle_key(self, key),
            Event::Mouse(mouse) => crate::tui::mouse::handle_mouse(self, mouse),
            Event::Paste(text) => {
                if self.trajectory.is_some() || self.new_session_choice_open() {
                    return TuiAction::None;
                }
                if self.navigator.is_some() {
                    if let Some(nav) = self.navigator.as_mut() {
                        for ch in crate::tui::composer::sanitize_composer_text(&text)
                            .replace('\n', " ")
                            .chars()
                        {
                            let _ = nav.handle_key(crossterm::event::KeyEvent::new(
                                crossterm::event::KeyCode::Char(ch),
                                crossterm::event::KeyModifiers::NONE,
                            ));
                        }
                    }
                    self.dirty = true;
                    return TuiAction::Redraw;
                }
                if self.composer.is_searching_history() {
                    self.composer.paste_into_search(&text);
                    self.dirty = true;
                    return TuiAction::Redraw;
                }
                if self.focused_live_pane_kind() == LivePaneKind::PtyShell
                    && let Some(shell) = self.pty_shell.as_mut()
                {
                    shell.write_input(text.as_bytes());
                    self.push_effect(TuiEffect::WritePty(text.into_bytes()));
                } else {
                    match self.composer.try_insert_paste(&text) {
                        Ok(_) => {
                            self.draft_epoch = self.draft_epoch.saturating_add(1);
                            self.workspace.checkpoint_dirty = true;
                            self.palette.close();
                        }
                        Err(msg) => self.set_status(msg),
                    }
                }
                self.dirty = true;
                TuiAction::Redraw
            }
            Event::Resize(w, h) => {
                self.last_viewport = (w, h);
                self.dirty = true;
                TuiAction::Redraw
            }
            _ => TuiAction::None,
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.clock_origin.elapsed().as_millis() as u64
    }
    pub(crate) fn next_toast_id(&mut self) -> u64 {
        let id = self.next_toast_seq;
        self.next_toast_seq = self.next_toast_seq.saturating_add(1);
        id
    }
    pub fn push_effect(&mut self, effect: TuiEffect) {
        self.effects.push_back(effect);
    }
    pub fn drain_effects(&mut self) -> Vec<TuiEffect> {
        self.effects.drain(..).collect()
    }
    pub fn synergy_shell(&self) -> &SynergyTuiShell {
        &self.shell
    }
    pub fn synergy_shell_mut(&mut self) -> &mut SynergyTuiShell {
        &mut self.shell
    }
    pub fn synergy_projection(&self) -> SynergyViewProjection {
        self.shell.to_projection()
    }
    pub fn apply_synergy_projection(&mut self, proj: &SynergyViewProjection) {
        self.shell = SynergyTuiShell::from_projection(proj, self.shell.theme().clone());
        self.dirty = true;
    }

    /// Feed raw OSC 10/11/4 & CSI `?997` probe responses without blocking startup.
    pub fn ingest_probe_bytes(&mut self, bytes: &[u8], now: Instant) -> bool {
        let responses = self.probe_parser.feed(bytes);
        let mut changed = false;
        for resp in responses {
            match resp {
                ProbeResponse::Appearance(mode) => {
                    if let Some(c) =
                        self.appearance_hold
                            .on_appearance_signal(mode, self.host_palette.bg, now)
                    {
                        self.apply_host_theme(c);
                        changed = true;
                    }
                }
                ProbeResponse::Background(rgb) => {
                    self.host_palette.apply_response(resp);
                    if let Some(c) = self.appearance_hold.on_background_rgb(rgb, now) {
                        self.apply_host_theme(c);
                        changed = true;
                    } else if !self.appearance_hold.is_holding() {
                        self.apply_host_theme(self.appearance_hold.committed_mode());
                        changed = true;
                    }
                }
                ProbeResponse::Foreground(_) | ProbeResponse::PaletteColor { .. } => {
                    self.host_palette.apply_response(resp);
                    if !self.appearance_hold.is_holding() {
                        self.apply_host_theme(self.appearance_hold.committed_mode());
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// Release any held dark/light transition after the 750 ms anti-flicker window.
    pub fn poll_appearance_hold(&mut self, now: Instant) -> bool {
        let Some(committed) = self.appearance_hold.poll(now) else {
            return false;
        };
        self.apply_host_theme(committed);
        self.dirty = true;
        true
    }

    fn apply_host_theme(&mut self, mode: ThemeMode) {
        let mut base = self.shell.theme().clone();
        base.set_mode(mode);
        let adapted = base.adapt_to_host(&self.host_palette, self.native_canvas);
        self.shell.set_theme(adapted);
    }

    /// Synchronize Chrome L1/L2 and Left Rail directly from authoritative `WorkspaceStore`.
    pub fn sync_chrome_and_rail(&mut self) {
        self.sync_synergy_chrome();
        let busy_proj = self.busy.then(|| self.active_project().to_owned());
        let (machines, workspaces) = self.workspace.project_rail_parts(
            self.shell.remote_hosts(),
            |id| self.project_approvals.get(id).map_or(0, Vec::len),
            busy_proj.as_deref(),
        );
        self.rail.machines = machines;
        self.rail.workspaces = workspaces;
    }

    pub fn sync_synergy_chrome(&mut self) {
        let (workspaces, active_ws, pages, active_pg, cwd) = self
            .workspace
            .project_chrome_parts(self.shell.remote_hosts(), |i| {
                self.project_approval_count(i)
            });
        self.shell.chrome.workspaces = workspaces;
        self.shell.chrome.active_workspace =
            active_ws.min(self.shell.chrome.workspaces.len().saturating_sub(1));
        self.shell.chrome.pages = pages;
        self.shell.chrome.active_page =
            active_pg.min(self.shell.chrome.pages.len().saturating_sub(1));
        self.shell.chrome.mode = crate::tui::chrome::ChromeModeBadge::from_page_view(
            self.shell.mode(),
            Some(self.shell.preset_kind()),
        );
        if !cwd.is_empty() {
            self.shell.set_active_cwd(cwd);
        }
    }

    pub fn focused_live_pane_kind(&self) -> LivePaneKind {
        let id = if self.shell.mode() == PageViewMode::Freeform {
            self.shell.bento.freeform.focused()
        } else {
            self.workspace_layout.focused_pane().map(PaneId::as_str)
        };
        id.and_then(|s| self.panes.kind_of(s))
            .unwrap_or(LivePaneKind::Chat)
    }

    pub fn open_auxiliary_split(&mut self, dir: Direction) {
        let existing = self.shell.bento.live_slot_ids();
        let (slot_id, kind) = if !existing.iter().any(|s| s == "pty_shell") {
            ("pty_shell", LivePaneKind::PtyShell)
        } else if !existing.iter().any(|s| s == "files_diff") {
            ("files_diff", LivePaneKind::FilesDiff)
        } else if !existing.iter().any(|s| s == "sessions") {
            ("sessions", LivePaneKind::Sessions)
        } else {
            ("approvals", LivePaneKind::Approvals)
        };
        self.panes.register(slot_id, kind);
        self.shell
            .bento
            .register_slot(BentoSlotRecord::new(slot_id, kind.title()));
        let _ = self.shell.bento.split_dir(slot_id, dir);
        match kind {
            LivePaneKind::PtyShell if self.pty_shell.is_none() => {
                self.push_effect(TuiEffect::OpenPty)
            }
            LivePaneKind::FilesDiff => self.push_effect(TuiEffect::RefreshFiles),
            LivePaneKind::Sessions => self.push_effect(TuiEffect::RefreshSessions),
            _ => {}
        }
        self.dirty = true;
    }

    pub fn close_focused_auxiliary_pane(&mut self) {
        if self.shell.bento.freeform.slots().len() <= 1 {
            return;
        }
        if let Some(id) = self.shell.bento.freeform.focused().map(str::to_owned)
            && id != "chat"
        {
            let _ = self.shell.bento.freeform.close_slot(&id);
            self.shell.bento.slots.remove(&id);
            self.dirty = true;
        }
    }

    pub fn apply_dashboard_effect(&mut self, effect: DashboardEffect) {
        if let DashboardEffect::OpenApprovalInspector { ref agent_id, .. } = effect {
            let prompt = self
                .shell
                .dashboard
                .previews
                .get(agent_id)
                .and_then(|p| p.pending_approval.as_ref())
                .map_or("Pending approval", |a| a.prompt.as_str());
            if effect.route_to_inspector("tool", prompt, &mut self.approvals) {
                self.approval_modal_open = true;
            }
        }
        self.push_effect(TuiEffect::Dashboard(effect));
        self.dirty = true;
    }

    pub fn sync_palette_from_composer(&mut self) {
        if self.composer.is_searching_history() {
            self.palette.close();
            return;
        }
        if let Some(s) = self.composer.active_slash_trigger() {
            self.palette.open_slash(s.query);
        } else if let Some(a) = self.composer.active_at_trigger() {
            self.palette.open_at_file(a.query);
        } else {
            self.palette.close();
        }
    }

    // --- Transcript & Streaming API ---

    pub fn messages(&self) -> impl Iterator<Item = &TuiMessage> {
        self.messages.iter()
    }
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    pub fn clear_messages(&mut self) {
        self.messages.clear();
        self.transcript.clear();
        (
            self.streaming_job_id,
            self.streaming_role,
            self.streaming_block,
            self.reasoning_job_id,
        ) = (None, None, None, None);
        self.dirty = true;
    }

    pub fn push_message(&mut self, role: MessageRole, text: impl Into<String>) {
        let body = bound_text(text.into());
        self.messages.push_back(TuiMessage::new(role, body.clone()));
        while self.messages.len() > self.max_messages {
            self.messages.pop_front();
        }
        let _ = self
            .transcript
            .push_message(role.to_transcript_role(), body);
        self.dirty = true;
    }

    pub fn push_message_block(
        &mut self,
        role: MessageRole,
        text: impl Into<String>,
        block: ViewBlock,
    ) {
        let body = bound_text(text.into());
        let mut msg = TuiMessage::new(role, body.clone());
        msg.blocks.push(block);
        self.messages.push_back(msg);
        while self.messages.len() > self.max_messages {
            self.messages.pop_front();
        }
        let _ = self
            .transcript
            .push_message(role.to_transcript_role(), body);
        self.dirty = true;
    }

    pub fn begin_stream_for_job(&mut self, job_id: u64) {
        self.streaming_job_id = Some(job_id);
        self.streaming_role = None;
        self.streaming_block = StreamingBlock::new(format!("job-{job_id}")).ok();
        self.reasoning_job_id = None;
        self.dirty = true;
    }

    pub fn append_stream_for_job(
        &mut self,
        job_id: u64,
        role: MessageRole,
        chunk: impl AsRef<str>,
    ) {
        let delta = chunk.as_ref();
        if self.streaming_job_id != Some(job_id) || delta.is_empty() {
            return;
        }
        if let Some(block) = self.streaming_block.as_mut() {
            let _ = block.append(delta);
        }
        if self.streaming_role == Some(role)
            && let Some(last) = self.messages.back_mut()
            && last.role == role
        {
            if last.text.len().saturating_add(delta.len()) <= MAX_MESSAGE_BYTES {
                last.text.push_str(delta);
            }
        } else {
            self.messages.push_back(TuiMessage::new(role, delta));
            self.streaming_role = Some(role);
        }
        let _ = self
            .transcript
            .append_delta(role.to_transcript_role(), delta);
        self.dirty = true;
    }

    pub fn finish_stream_for_job(
        &mut self,
        job_id: u64,
        role: MessageRole,
        content: impl Into<String>,
    ) {
        if self.streaming_job_id != Some(job_id) {
            return;
        }
        let final_text = bound_text(content.into());
        if self.streaming_role == Some(role) {
            if let Some(last) = self.messages.back_mut()
                && last.role == role
            {
                last.text = final_text.clone();
            }
            self.transcript
                .finalize_last(role.to_transcript_role(), final_text);
        } else {
            self.push_message(role, final_text);
        }
        self.discard_stream();
    }

    pub fn discard_stream(&mut self) {
        (
            self.streaming_job_id,
            self.streaming_role,
            self.streaming_block,
        ) = (None, None, None);
        self.dirty = true;
    }

    pub fn apply_view_event_for_job(&mut self, job_id: u64, event: &ViewEvent) {
        if self.streaming_job_id != Some(job_id) {
            return;
        }
        match &event.event {
            ViewEventKind::TextDelta { delta } => {
                self.append_stream_for_job(job_id, MessageRole::Assistant, delta)
            }
            ViewEventKind::ReasoningDelta { delta } => self.append_reasoning_for_job(job_id, delta),
            ViewEventKind::ToolStarted { call_id, name } => self.tool_call_started(call_id, name),
            ViewEventKind::ToolFinished {
                call_id, status, ..
            } => {
                let st = match status {
                    ToolStatus::Succeeded => ToolRunStatus::Succeeded,
                    ToolStatus::Failed => ToolRunStatus::Failed,
                    ToolStatus::Cancelled => ToolRunStatus::Cancelled,
                    ToolStatus::Queued | ToolStatus::Running => ToolRunStatus::Running,
                };
                self.tool_call_finished(call_id, st);
            }
            ViewEventKind::Usage {
                input_tokens,
                output_tokens,
                total_tokens,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
            } => {
                self.usage = Some(Usage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    total_tokens: *total_tokens,
                    cache_read_tokens: *cache_read_tokens,
                    cache_write_tokens: *cache_write_tokens,
                    reasoning_tokens: *reasoning_tokens,
                });
                self.dirty = true;
            }
            ViewEventKind::TurnCancelled { .. } | ViewEventKind::TurnCompleted { .. } => {
                self.clear_activity_approvals();
            }
            ViewEventKind::TurnFailed { message, .. } => {
                self.clear_activity_approvals();
                self.push_message(MessageRole::Error, message);
            }
            ViewEventKind::Warning { message } => self.push_message(MessageRole::System, message),
            _ => {}
        }
    }

    pub fn append_reasoning_for_job(&mut self, job_id: u64, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if self.reasoning_job_id == Some(job_id)
            && let Some(last) = self
                .messages
                .iter_mut()
                .rev()
                .find(|m| m.role == MessageRole::Reasoning)
        {
            if last.text.len().saturating_add(delta.len()) <= MAX_MESSAGE_BYTES {
                last.text.push_str(delta);
            }
        } else {
            self.messages
                .push_back(TuiMessage::new(MessageRole::Reasoning, delta));
            self.reasoning_job_id = Some(job_id);
        }
        let _ = self
            .transcript
            .append_delta(TranscriptRole::Reasoning, delta);
        self.dirty = true;
    }

    pub fn tool_call_started(&mut self, call_id: impl AsRef<str>, name: impl AsRef<str>) {
        let (cid, tname) = (call_id.as_ref().to_owned(), name.as_ref().to_owned());
        self.streaming_role = None;
        let label = format!("{tname} [running]");
        if let Some(existing) =
            self.messages.iter_mut().rev().find(|m| {
                m.role == MessageRole::Tool && m.block_id.as_deref() == Some(cid.as_str())
            })
        {
            existing.text = label;
        } else {
            let mut msg = TuiMessage::new(MessageRole::Tool, label);
            msg.block_id = Some(cid.clone());
            self.messages.push_back(msg);
            while self.messages.len() > self.max_messages {
                self.messages.pop_front();
            }
        }
        let _ = self.transcript.push_tool_card(ToolCard {
            call_id: cid,
            tool_name: tname,
            target: String::new(),
            status: ToolCardStatus::Running,
            output: String::new(),
        });
        self.dirty = true;
    }

    pub fn tool_call_finished(&mut self, call_id: impl AsRef<str>, status: ToolRunStatus) {
        let cid = call_id.as_ref();
        let tag = match status {
            ToolRunStatus::Running => "[running]",
            ToolRunStatus::Succeeded => "[ok]",
            ToolRunStatus::Failed => "[failed]",
            ToolRunStatus::Cancelled => "[cancelled]",
        };
        if let Some(existing) = self
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.role == MessageRole::Tool && m.block_id.as_deref() == Some(cid))
        {
            let name = existing
                .text
                .split_once(" [")
                .map_or(existing.text.as_str(), |(n, _)| n)
                .to_owned();
            existing.text = format!("{name} {tag}");
        }
        let _ = self
            .transcript
            .update_tool_card(cid, status.to_card_status(), None);
        self.dirty = true;
    }

    pub fn finish_running_tools(&mut self, status: ToolRunStatus) {
        let ids: Vec<String> = self
            .transcript
            .messages()
            .iter()
            .filter_map(|m| {
                m.tool
                    .as_ref()
                    .filter(|t| t.status == ToolCardStatus::Running)
                    .map(|t| t.call_id.clone())
            })
            .collect();
        for id in ids {
            self.tool_call_finished(&id, status);
        }
    }

    pub fn toggle_reasoning(&mut self) -> bool {
        self.dirty = true;
        self.transcript.toggle_reasoning()
    }
    pub fn toggle_tool_logs(&mut self) -> bool {
        self.dirty = true;
        self.transcript.toggle_tool_logs()
    }
    pub fn tool_logs_folded(&self) -> bool {
        !self.transcript.expand_tools()
    }
    pub fn set_tool_logs_folded(&mut self, folded: bool) {
        if self.transcript.expand_tools() == folded {
            let _ = self.transcript.toggle_tool_logs();
            self.dirty = true;
        }
    }
    pub fn scroll(&self) -> usize {
        self.transcript.offset_from_bottom()
    }
    pub fn scroll_up(&mut self, amount: usize) {
        self.transcript.scroll_up(amount);
        self.dirty = true;
    }
    pub fn scroll_down(&mut self, amount: usize) {
        self.transcript.scroll_down(amount);
        self.dirty = true;
    }
    pub fn follow_latest(&mut self) {
        self.transcript.jump_to_latest();
        self.dirty = true;
    }

    pub fn copy_latest_answer(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant && !m.text.trim().is_empty())
            .map(|m| m.text.clone())
    }

    // --- Composer / Input / Status API ---

    pub fn input(&self) -> &str {
        self.composer.text()
    }
    pub fn cursor(&self) -> usize {
        self.composer.cursor_byte()
    }
    pub fn set_input(&mut self, input: impl Into<String>) {
        let text = crate::tui::composer::sanitize_composer_text(&input.into());
        let cursor = text.len();
        self.composer.set_text_and_cursor(text, cursor);
        self.draft_epoch = self.draft_epoch.saturating_add(1);
        self.workspace.checkpoint_dirty = true;
        self.sync_palette_from_composer();
        self.dirty = true;
    }
    pub fn set_rejected_input(&mut self, input: impl Into<String>) {
        self.set_input(input);
    }
    pub fn status(&self) -> &str {
        &self.status
    }
    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = inline_token(&status.into(), 160);
        self.sync_status_toast();
        self.dirty = true;
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
        if busy {
            let _ = self.busy_since.get_or_insert_with(Instant::now);
        } else {
            self.busy_since = None;
        }
        self.sync_composer_busy();
        self.dirty = true;
    }
    pub fn tick(&mut self) {
        if self.busy {
            let was_waiting = self.composer.busy() == Some(&BusyState::waiting_approval());
            self.sync_composer_busy();
            if !(was_waiting && self.approval_waiting()) {
                self.dirty = true;
            }
        }
    }
    pub fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }
    pub fn tracked_usage(&self) -> Option<Usage> {
        self.usage
    }
    pub fn auto_approve(&self) -> bool {
        self.auto_approve
    }
    pub fn set_auto_approve(&mut self, enabled: bool) {
        self.auto_approve = enabled;
        self.dirty = true;
    }
    pub fn modal_active(&self) -> bool {
        self.trajectory.is_some()
            || self.new_session_choice_open()
            || self.approval_modal_open
            || self.navigator.is_some()
            || self.shell.chrome.rename.is_some()
    }
    pub fn route_catalog_input(&self, input: &str) -> Result<InputRoute, SlashError> {
        slash::route_input(input)
    }

    pub fn file_completion_query(&self) -> Option<FileCompletionQuery> {
        let at = self.composer.active_at_trigger()?;
        Some(FileCompletionQuery {
            root: self.workspace.project_cwd(),
            input: self.composer.text().to_owned(),
            prefix: "@".into(),
            path: at.query,
            raw_selection: !at.quoted,
        })
    }

    pub fn apply_file_completion(&mut self, result: FileCompletionResult) {
        self.palette
            .set_workspace_files(result.entries.into_iter().map(|e| e.input).collect());
        self.dirty = true;
    }

    pub fn update_resource_catalog(&mut self, snapshot: &ResourceSnapshot) {
        self.palette.set_resources_from_snapshot(snapshot);
        self.dirty = true;
    }

    pub fn update_input_queue(&mut self, reply: &InputQueueReply) {
        match reply {
            InputQueueReply::Page { inputs, .. } => self.queued_inputs = inputs.clone(),
            InputQueueReply::Input { input, .. } => {
                if let Some(slot) = self.queued_inputs.iter_mut().find(|q| q.id == input.id) {
                    *slot = input.clone();
                } else {
                    self.queued_inputs.push(input.clone());
                }
            }
            InputQueueReply::Modes { .. } => {}
        }
        self.dirty = true;
    }

    pub fn update_model_catalog(
        &mut self,
        agent: &crate::core::Agent,
    ) -> Result<(), crate::core::AgentError> {
        let status = agent.model_status()?;
        let mut next = ModelCatalogView {
            entries: serde_json::from_value(status["catalog"].clone()).unwrap_or_default(),
            active: serde_json::from_value(status["active"].clone()).ok(),
            reasoning_supported: status["capabilities"]["reasoning"].as_bool() == Some(true),
            effort: agent.reasoning_effort().map(str::to_owned),
        };
        if let Some(active) = &next.active
            && !next.entries.iter().any(|m| m.id == active.id)
        {
            next.entries.push(active.clone());
        }
        if next != self.model_catalog {
            self.model_catalog = next;
            self.dirty = true;
        }
        Ok(())
    }

    pub fn reasoning_choices(&self) -> Vec<String> {
        let Some(active) = self.model_catalog.active.as_ref() else {
            return Vec::new();
        };
        let mut choices = vec!["default".to_owned()];
        if self.model_catalog.reasoning_supported {
            choices.extend(
                active
                    .reasoning_levels
                    .iter()
                    .filter_map(|l| serde_json::to_value(l).ok()?.as_str().map(str::to_owned)),
            );
        }
        choices
    }

    pub fn refresh_transcript_status(&mut self, agent: &crate::core::Agent) {
        self.session_name = agent.session().session_name().map(str::to_owned);
        self.model_catalog.effort = agent.reasoning_effort().map(str::to_owned);
        self.dirty = true;
    }

    pub fn refresh_session_snapshot(&mut self, session: &SessionStore) {
        let snap = SessionPaneSnapshot::from_session(session);
        self.set_project_session_cursor(
            self.active_project().to_owned(),
            snap.session_id(),
            snap.journal_next_sequence(),
        );
        self.session_snapshot = Some(snap);
        self.dirty = true;
    }

    pub fn session_snapshot(&self) -> Option<&SessionPaneSnapshot> {
        self.session_snapshot.as_ref()
    }

    pub fn set_session_summaries(
        &mut self,
        summaries: Vec<SessionSummary>,
        current_id: Option<&str>,
    ) {
        let rows = summaries
            .into_iter()
            .map(|summary| {
                let is_current = current_id == Some(summary.session_id.as_str());
                SessionRow {
                    summary,
                    meta: SessionRowMeta {
                        is_current,
                        ..SessionRowMeta::default()
                    },
                }
            })
            .collect();
        self.sessions.set_rows(rows);
        self.dirty = true;
    }

    // --- Approvals ---

    pub fn present_approval(&mut self, request: ApprovalRequest) {
        self.present_approval_for(self.active_project().to_owned(), request);
    }

    pub fn present_approval_for(&mut self, project: String, request: ApprovalRequest) {
        if request.validate().is_err() {
            return;
        }
        let item = ApprovalItem::from_request(&request, Some(project.clone()));
        let list = self.project_approvals.entry(project.clone()).or_default();
        let dup = list.iter().any(|r| {
            r.request_id == request.request_id
                && r.turn_id == request.turn_id
                && r.call_id == request.call_id
        });
        if dup || list.len() >= 128 {
            return;
        }
        list.push(request);
        if project == self.active_project() {
            self.approvals.push_item(item);
            if self.navigator.is_none() {
                self.approval_modal_open = true;
            }
        }
        self.refresh_background_approval_count();
        self.sync_composer_busy();
        self.dirty = true;
    }

    pub fn retire_approval(&mut self, id: &str) {
        for reqs in self.project_approvals.values_mut() {
            reqs.retain(|r| r.request_id != id);
        }
        self.approvals.remove_request(id);
        if self.approvals.queue().is_empty() {
            self.approval_modal_open = false;
        }
        self.refresh_background_approval_count();
        self.sync_composer_busy();
        self.dirty = true;
    }

    pub fn clear_activity_approvals(&mut self) {
        let active = self.active_project().to_owned();
        if let Some(reqs) = self.project_approvals.get_mut(&active) {
            for id in reqs.drain(..).map(|r| r.request_id) {
                self.approvals.remove_request(&id);
            }
        }
        if self.approvals.queue().is_empty() {
            self.approval_modal_open = false;
        }
        self.refresh_background_approval_count();
        self.sync_composer_busy();
        self.dirty = true;
    }

    pub fn approval_count(&self) -> usize {
        self.project_approvals
            .get(self.active_project())
            .map_or(0, Vec::len)
    }

    pub fn project_approval_count(&self, index: usize) -> usize {
        self.workspace
            .project_tabs
            .get(index)
            .and_then(|id| self.project_approvals.get(id))
            .map_or(0, Vec::len)
    }

    pub(crate) fn refresh_background_approval_count(&mut self) {
        let active = self.active_project();
        let bg: usize = self
            .project_approvals
            .iter()
            .filter(|(k, _)| k.as_str() != active)
            .map(|(_, v)| v.len())
            .sum();
        self.approvals.set_background_pending_count(bg);
    }
}

pub(crate) fn bound_text(text: String) -> String {
    truncate_bytes(&text, MAX_MESSAGE_BYTES).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::Rgb;

    #[test]
    fn probe_ingestion_adapts_host_theme_and_respects_750ms_hold() {
        let mut state = TuiState::default();
        let t0 = Instant::now();
        assert!(!state.ingest_probe_bytes(b"\x1b[?997;2n", t0));
        assert!(state.appearance_hold.is_holding());
        assert_eq!(state.shell.theme().mode(), ThemeMode::Dark);
        assert!(state.ingest_probe_bytes(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\", t0));
        assert!(!state.appearance_hold.is_holding());
        assert_eq!(state.shell.theme().mode(), ThemeMode::Light);
        assert_eq!(state.host_palette.bg, Some(Rgb(255, 255, 255)));
    }

    #[test]
    fn project_switch_preserves_composer_drafts_and_transcripts() {
        let mut state = TuiState::default();
        state.set_input("draft-a");
        state.push_message(MessageRole::User, "msg-a");
        assert!(state.open_project_tab("proj-b"));
        assert_eq!(state.input(), "");
        state.set_input("draft-b");
        assert!(state.select_project_tab(0));
        assert_eq!(state.input(), "draft-a");
        assert_eq!(state.message_count(), 1);
    }

    #[test]
    fn clipboard_sequence_is_base64_encoded_and_bounded() {
        let seq = terminal_clipboard_sequence("hello\x1b[31m").unwrap();
        assert!(seq.starts_with("\x1b]52;c;") && seq.ends_with('\x07'));
        assert!(!seq[7..seq.len() - 1].contains('\x1b'));
        assert!(
            terminal_clipboard_sequence(
                &"x".repeat(crate::tui::app_workspace::MAX_CLIPBOARD_BYTES + 1)
            )
            .is_err()
        );
    }
}
