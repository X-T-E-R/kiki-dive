//! Single unified default v4 TUI compositor (`herdr × zenterm`, `ZPT-009`).
//!
//! Composes strictly:
//! 1. Optional Left Rail (`rail.rs`: default `Hidden`, toggleable `Compact`/`Expanded`),
//! 2. Top Chrome (`chrome.rs`: max 2 rows, auto-hides Row 2 on single-tab startup),
//! 3. Optional 1-row reconnect/recovery banner (ONLY from `src/synergy` snapshots),
//! 4. Main Body (`PageViewMode::Freeform`/`Preset` via `bento::render_bento_with`
//!    dispatching live panes via `panes::render_live_pane` with `PaneBordersConfig::Auto`,
//!    OR `PageViewMode::Dashboard` via `dashboard::DashboardWidget`),
//! 5. Active overlays in Z-order: `"Go to"` `Navigator`, focused `BlockingModal`
//!    `ApprovalInspector`, collision-aware `ToastStack`, and the Ephemeral 1-Row
//!    `ModeBar` (`0` rows in `InteractionMode::Normal` — ZERO permanent bottom footer!).

use crossterm::event::{KeyEvent, MouseEvent};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::widgets::StatefulWidget;

use crate::synergy::agent_graph::AgentGraphSnapshot;
use crate::synergy::bento::{PageViewMode, PresetKind};
use crate::synergy::tokens::{ColorDepth, ThemeMode};
use crate::synergy::{ConnectionPhase, RemoteHostSummary, SessionRecoverySnapshot};
use crate::tui::app::TuiState;
use crate::tui::approvals::ApprovalPresentation;
use crate::tui::bento::{self, BentoController};
use crate::tui::chrome::{self, ChromeBar, ChromeHitMap, ChromeModeBadge, ChromeState};
use crate::tui::dashboard::{DashboardAction, DashboardHitMap, DashboardState, DashboardWidget};
use crate::tui::navigator::{NavigatorHitMap, render_navigator};
use crate::tui::overlay::{InteractionMode, PlacedToast, render_mode_bar};
use crate::tui::panes::{LivePaneKind, LivePaneStates, render_live_pane};
use crate::tui::rail::{RailHitMap, render_rail};
use crate::tui::sessions::render_new_session_choice;
use crate::tui::theme::{BadgeKind, TuiTheme};
use crate::tui::trajectory::now_unix_ms;
use crate::view_model::SynergyViewProjection;

/// Unified hit-test surfaces written during one shell render pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellHitState {
    pub screen_area: Rect,
    pub rail_area: Rect,
    pub chrome_area: Rect,
    pub banner_area: Option<Rect>,
    pub body_area: Rect,
    pub mode_bar_area: Option<Rect>,
    pub approval_modal_area: Option<Rect>,
    pub new_session_modal_area: Option<Rect>,
    pub trajectory_modal_area: Option<Rect>,
    pub chrome_hits: ChromeHitMap,
    pub rail_hits: RailHitMap,
    pub navigator_hits: NavigatorHitMap,
    pub dashboard_hits: DashboardHitMap,
}

impl ShellHitState {
    pub fn clear(&mut self) {
        self.screen_area = Rect::default();
        self.rail_area = Rect::default();
        self.chrome_area = Rect::default();
        self.banner_area = None;
        self.body_area = Rect::default();
        self.mode_bar_area = None;
        self.approval_modal_area = None;
        self.new_session_modal_area = None;
        self.trajectory_modal_area = None;
        self.chrome_hits.clear();
        self.rail_hits.clear();
        self.navigator_hits.clear();
        self.dashboard_hits.clear();
    }
}

/// Cursor and overlay geometry emitted by a compositor pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellRenderOutcome {
    pub cursor_position: Option<(u16, u16)>,
    pub body_area: Rect,
    pub mode_bar_area: Option<Rect>,
    pub placed_toasts: Vec<PlacedToast>,
}

/// Standalone & embedded Synergy v4 shell state (theme, chrome, dual BentoBox,
/// Dashboard+DAG, remote-host & recovery snapshots). Zero permanent footer bar.
#[derive(Clone, Debug)]
pub struct SynergyTuiShell {
    theme: TuiTheme,
    pub chrome: ChromeState,
    pub chrome_hits: ChromeHitMap,
    pub bento: BentoController,
    pub dashboard: DashboardState,
    pub dashboard_hits: DashboardHitMap,
    remote_hosts: Vec<RemoteHostSummary>,
    recovery_snapshot: Option<SessionRecoverySnapshot>,
    active_cwd: String,
    hot_cwd_preview: Option<String>,
    unicode: bool,
}

impl Default for SynergyTuiShell {
    fn default() -> Self {
        Self::new(
            PageViewMode::Freeform,
            PresetKind::Project,
            TuiTheme::default(),
        )
    }
}

impl SynergyTuiShell {
    pub fn new(mode: PageViewMode, preset: PresetKind, theme: TuiTheme) -> Self {
        let mut chrome = ChromeState {
            mode: ChromeModeBadge::from_page_view(mode, Some(preset)),
            hide_tab_bar_when_single_tab: true,
            ..ChromeState::default()
        };
        chrome.unicode = true;
        let bento = BentoController::new(mode, preset);
        let dashboard = DashboardState::default();
        Self {
            theme,
            chrome,
            chrome_hits: ChromeHitMap::default(),
            bento,
            dashboard,
            dashboard_hits: DashboardHitMap::default(),
            remote_hosts: Vec::new(),
            recovery_snapshot: None,
            active_cwd: String::new(),
            hot_cwd_preview: None,
            unicode: true,
        }
    }

    pub fn from_projection(proj: &SynergyViewProjection, theme: TuiTheme) -> Self {
        let mut shell = Self::new(proj.mode, proj.preset, theme);
        shell.set_agent_graph(proj.agent_graph.clone());
        shell.set_remote_hosts(proj.remote_hosts.clone());
        shell.set_recovery_snapshot(proj.recovery_snapshot.clone());
        shell.active_cwd = proj.active_cwd.clone();
        shell.chrome.cwd = proj.active_cwd.clone();
        shell.hot_cwd_preview = proj.hot_cwd_preview.clone();
        shell
    }

    pub fn to_projection(&self) -> SynergyViewProjection {
        SynergyViewProjection {
            mode: self.mode(),
            preset: self.preset_kind(),
            agent_graph: self.dashboard.snapshot().clone(),
            remote_hosts: self.remote_hosts.clone(),
            recovery_snapshot: self.recovery_snapshot.clone(),
            active_cwd: self.active_cwd.clone(),
            hot_cwd_preview: self.hot_cwd_preview.clone(),
        }
    }

    pub const fn theme(&self) -> &TuiTheme {
        &self.theme
    }

    pub fn theme_mut(&mut self) -> &mut TuiTheme {
        &mut self.theme
    }

    pub fn set_theme(&mut self, theme: TuiTheme) {
        self.theme = theme;
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme.set_mode(mode);
    }

    pub fn toggle_theme_mode(&mut self) -> ThemeMode {
        self.theme.toggle_mode()
    }

    pub fn set_color_depth(&mut self, depth: ColorDepth) {
        self.theme = self.theme.with_depth(depth);
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
        self.chrome.unicode = unicode;
        self.bento.set_unicode(unicode);
        self.dashboard.set_unicode(unicode);
    }

    pub const fn unicode(&self) -> bool {
        self.unicode
    }

    pub const fn mode(&self) -> PageViewMode {
        self.bento.mode()
    }

    pub const fn preset_kind(&self) -> PresetKind {
        self.bento.preset_kind()
    }

    pub fn switch_mode(&mut self, next: PageViewMode) {
        self.bento.switch_mode(next);
        self.chrome.mode = ChromeModeBadge::from_page_view(next, Some(self.bento.preset_kind()));
    }

    pub fn set_preset_kind(&mut self, kind: PresetKind) {
        self.bento.set_preset_kind(kind);
        self.chrome.mode = ChromeModeBadge::from_page_view(self.bento.mode(), Some(kind));
    }

    pub fn cycle_mode(&mut self) -> PageViewMode {
        let next = match self.mode() {
            PageViewMode::Freeform => PageViewMode::Preset,
            PageViewMode::Preset => PageViewMode::Dashboard,
            PageViewMode::Dashboard => PageViewMode::Freeform,
        };
        self.switch_mode(next);
        next
    }

    pub fn set_agent_graph(&mut self, snapshot: AgentGraphSnapshot) {
        self.dashboard.set_snapshot(snapshot);
    }

    pub fn set_remote_hosts(&mut self, hosts: Vec<RemoteHostSummary>) {
        self.dashboard.set_remote_hosts(hosts.clone());
        self.remote_hosts = hosts;
    }

    pub fn remote_hosts(&self) -> &[RemoteHostSummary] {
        &self.remote_hosts
    }

    pub fn set_recovery_snapshot(&mut self, snapshot: Option<SessionRecoverySnapshot>) {
        self.recovery_snapshot = snapshot;
    }

    pub const fn recovery_snapshot(&self) -> Option<&SessionRecoverySnapshot> {
        self.recovery_snapshot.as_ref()
    }

    pub fn set_active_cwd(&mut self, cwd: impl Into<String>) -> bool {
        let next = cwd.into();
        if self.active_cwd == next {
            return false;
        }
        self.active_cwd = next.clone();
        self.chrome.cwd = next.clone();
        if !next.is_empty() {
            self.hot_cwd_preview = Some(next);
            true
        } else {
            self.hot_cwd_preview = None;
            false
        }
    }

    pub fn active_cwd(&self) -> &str {
        &self.active_cwd
    }

    pub fn hot_cwd_preview(&self) -> Option<&str> {
        self.hot_cwd_preview.as_deref()
    }

    pub fn take_hot_cwd_preview(&mut self) -> Option<String> {
        self.hot_cwd_preview.take()
    }

    pub fn sync_chrome_from_tui(&mut self, state: &TuiState) {
        let (workspaces, active_workspace, pages, active_page, cwd) = state
            .workspace
            .project_chrome_parts(&self.remote_hosts, |idx| state.project_approval_count(idx));
        self.chrome.workspaces = workspaces;
        self.chrome.active_workspace =
            active_workspace.min(self.chrome.workspaces.len().saturating_sub(1));
        self.chrome.pages = pages;
        self.chrome.active_page = active_page.min(self.chrome.pages.len().saturating_sub(1));
        self.chrome.mode = ChromeModeBadge::from_page_view(self.mode(), Some(self.preset_kind()));
        if !cwd.is_empty() {
            self.set_active_cwd(cwd);
        }
    }

    /// Build a compact transport-agnostic reconnect/recovery banner strictly from
    /// [`RemoteHostSummary`] and [`SessionRecoverySnapshot`]. Healthy connected hosts stay quiet.
    pub fn reconnect_banner(&self) -> Option<(BadgeKind, String)> {
        let mut parts: Vec<String> = Vec::new();
        let mut severity = BadgeKind::Info;
        for host in &self.remote_hosts {
            let entry = match host.phase {
                ConnectionPhase::Connected => continue,
                ConnectionPhase::Reconnecting {
                    attempt,
                    next_retry_ms,
                } => {
                    if !matches!(severity, BadgeKind::Error) {
                        severity = BadgeKind::Warn;
                    }
                    format!(
                        "SSH {} reconnecting (#{}, {}ms)",
                        host.alias, attempt, next_retry_ms
                    )
                }
                ConnectionPhase::HostKeyPrompt => {
                    if !matches!(severity, BadgeKind::Error) {
                        severity = BadgeKind::Warn;
                    }
                    format!("SSH {} host key verification required", host.alias)
                }
                ConnectionPhase::Failed => {
                    severity = BadgeKind::Error;
                    match host.last_error.as_deref() {
                        Some(err) if !err.trim().is_empty() => {
                            format!("SSH {} failed: {err}", host.alias)
                        }
                        _ => format!("SSH {} failed", host.alias),
                    }
                }
                ConnectionPhase::Disconnected => {
                    if !matches!(severity, BadgeKind::Error) {
                        severity = BadgeKind::Warn;
                    }
                    format!("SSH {} disconnected", host.alias)
                }
                ConnectionPhase::Connecting | ConnectionPhase::Handshaking => {
                    format!("SSH {} connecting", host.alias)
                }
            };
            parts.push(entry);
        }
        if let Some(recovery) = self.recovery_snapshot.as_ref() {
            parts.push(format!(
                "Recovery ready: {}/{} ({} pty, cwd {})",
                recovery.workspace_id,
                recovery.page_id,
                recovery.pty_ids.len(),
                recovery.cwd
            ));
        }
        if parts.is_empty() {
            None
        } else {
            let sep = if self.unicode { " · " } else { " | " };
            Some((severity, parts.join(sep)))
        }
    }

    /// Render the standalone shell (Chrome + optional banner + Bento/Dashboard, zero footer).
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        self.render_to_buffer(area, frame.buffer_mut());
        if let Some((col, row)) = self.chrome_hits.rename_cursor_pos {
            frame.set_cursor_position(Position::new(col, row));
        }
    }

    /// Render standalone shell into a Ratatui [`Buffer`] with ZERO permanent bottom footer.
    pub fn render_to_buffer(&mut self, area: Rect, buf: &mut Buffer) {
        self.chrome_hits.clear();
        self.dashboard_hits.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        fill_canvas(area, &self.theme, buf);

        let chrome_h = self.chrome.desired_height().min(area.height);
        let chrome_area = Rect::new(area.x, area.y, area.width, chrome_h);
        ChromeBar::new(&self.chrome, &self.theme).render(chrome_area, buf, &mut self.chrome_hits);

        let mut cursor_y = area.y.saturating_add(chrome_h);
        let mut remaining_h = area.bottom().saturating_sub(cursor_y);

        if let Some((badge_kind, banner_text)) = self.reconnect_banner()
            && remaining_h >= 1
        {
            let row_area = Rect::new(area.x, cursor_y, area.width, 1);
            paint_banner(
                row_area,
                badge_kind,
                &banner_text,
                self.unicode,
                &self.theme,
                buf,
            );
            cursor_y = cursor_y.saturating_add(1);
            remaining_h = remaining_h.saturating_sub(1);
        }

        if remaining_h == 0 {
            return;
        }
        let body_area = Rect::new(area.x, cursor_y, area.width, remaining_h);
        match self.mode() {
            PageViewMode::Freeform | PageViewMode::Preset => {
                bento::BentoView::new(&self.theme).render(body_area, buf, &mut self.bento);
            }
            PageViewMode::Dashboard => {
                DashboardWidget::new(&self.dashboard, &self.theme).render(
                    body_area,
                    buf,
                    &mut self.dashboard_hits,
                );
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.chrome.rename.is_some() {
            return self.chrome.handle_rename_key(key).is_some();
        }
        match self.mode() {
            PageViewMode::Freeform | PageViewMode::Preset => {
                let viewport = self.bento.last_hits().content_area();
                !matches!(
                    self.bento.handle_key(key, viewport),
                    bento::BentoKeyOutcome::Ignored
                )
            }
            PageViewMode::Dashboard => {
                !matches!(self.dashboard.handle_key(key), DashboardAction::None)
            }
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> bool {
        let (outcome, _) = self.chrome.handle_mouse_effect(event, &self.chrome_hits);
        match outcome {
            chrome::ChromeMouseOutcome::Click(chrome::ChromeHitTarget::ModeChip) => {
                self.cycle_mode();
                return true;
            }
            chrome::ChromeMouseOutcome::Click(chrome::ChromeHitTarget::WorkspaceTab(idx)) => {
                if idx < self.chrome.workspaces.len() {
                    self.chrome.active_workspace = idx;
                    return true;
                }
            }
            chrome::ChromeMouseOutcome::Click(chrome::ChromeHitTarget::PageTab(idx)) => {
                if idx < self.chrome.pages.len() {
                    self.chrome.active_page = idx;
                    return true;
                }
            }
            chrome::ChromeMouseOutcome::Hover(_) => {}
            chrome::ChromeMouseOutcome::DragStart { .. }
            | chrome::ChromeMouseOutcome::DragMove { .. }
            | chrome::ChromeMouseOutcome::DragDrop { .. }
            | chrome::ChromeMouseOutcome::Click(_)
            | chrome::ChromeMouseOutcome::Cancelled => return true,
            chrome::ChromeMouseOutcome::None => {}
        }
        match self.mode() {
            PageViewMode::Freeform | PageViewMode::Preset => {
                let viewport = self.bento.last_hits().content_area();
                !matches!(
                    self.bento.handle_mouse(event, viewport),
                    bento::BentoMouseOutcome::None
                )
            }
            PageViewMode::Dashboard => !matches!(
                self.dashboard.handle_mouse(event, &self.dashboard_hits),
                DashboardAction::None
            ),
        }
    }
}

/// THE ONE AND ONLY default live TUI compositor for [`TuiState`].
pub fn render_live_shell(state: &mut TuiState, frame: &mut Frame<'_>) -> ShellRenderOutcome {
    let area = frame.area();
    let outcome = render_live_shell_to_buffer(state, area, frame.buffer_mut());
    if let Some((col, row)) = outcome.cursor_position {
        frame.set_cursor_position(Position::new(col, row));
    }
    outcome
}

/// Buffer-level live shell compositor (also directly testable with `TestBackend`).
pub fn render_live_shell_to_buffer(
    state: &mut TuiState,
    area: Rect,
    buf: &mut Buffer,
) -> ShellRenderOutcome {
    state.sync_chrome_and_rail();
    state.hits.clear();
    let mut outcome = ShellRenderOutcome::default();
    if area.width == 0 || area.height == 0 {
        return outcome;
    }
    state.hits.screen_area = area;
    let theme = state.shell.theme().clone();
    fill_canvas(area, &theme, buf);

    // 1. Optional Left Rail (default `Hidden` -> 0 cols).
    let rail_w = state.rail.width().min(area.width.saturating_sub(20));
    let (rail_area, main_area) = if rail_w > 0 && area.width >= rail_w + 16 {
        (
            Rect::new(area.x, area.y, rail_w, area.height),
            Rect::new(area.x + rail_w, area.y, area.width - rail_w, area.height),
        )
    } else {
        (Rect::default(), area)
    };
    if !rail_area.is_empty() {
        state.hits.rail_area = rail_area;
        render_rail(
            &state.rail,
            &theme,
            rail_area,
            buf,
            &mut state.hits.rail_hits,
        );
    }

    // 2. Top Chrome (max 2 rows; 1 calm row when single tab and `hide_tab_bar_when_single_tab`).
    let chrome_h = state.shell.chrome.desired_height().min(main_area.height);
    let chrome_area = Rect::new(main_area.x, main_area.y, main_area.width, chrome_h);
    state.hits.chrome_area = chrome_area;
    ChromeBar::new(&state.shell.chrome, &theme).render(
        chrome_area,
        buf,
        &mut state.hits.chrome_hits,
    );
    state.shell.chrome_hits = state.hits.chrome_hits.clone();

    let mut cursor_y = main_area.y.saturating_add(chrome_h);
    let mut remaining_h = main_area.bottom().saturating_sub(cursor_y);

    // 3. Optional 1-row reconnect/recovery banner (ONLY on non-connected hosts or recovery ready).
    if let Some((badge_kind, banner_text)) = state.shell.reconnect_banner()
        && remaining_h >= 1
    {
        let row_area = Rect::new(main_area.x, cursor_y, main_area.width, 1);
        paint_banner(
            row_area,
            badge_kind,
            &banner_text,
            state.shell.unicode(),
            &theme,
            buf,
        );
        state.hits.banner_area = Some(row_area);
        cursor_y = cursor_y.saturating_add(1);
        remaining_h = remaining_h.saturating_sub(1);
    }

    // 4. Main Body (BentoBox live panes OR Dashboard + Sugiyama DAG).
    let mode_bar_rows = u16::from(!matches!(state.interaction_mode, InteractionMode::Normal));
    let body_h = remaining_h.saturating_sub(mode_bar_rows);
    let body_area = Rect::new(main_area.x, cursor_y, main_area.width, body_h);
    state.hits.body_area = body_area;
    outcome.body_area = body_area;
    state.last_viewport = (body_area.width, body_area.height);

    let mut pane_cursor: Option<(u16, u16)> = None;
    if !body_area.is_empty() {
        match state.shell.mode() {
            PageViewMode::Freeform | PageViewMode::Preset => {
                let panes = &state.panes;
                let transcript = &mut state.transcript;
                let composer = &mut state.composer;
                let palette = &mut state.palette;
                let files = &mut state.files;
                let approvals = &mut state.approvals;
                let sessions = &mut state.sessions;
                let pty_state = &mut state.pty_state;
                let pty_shell = state.pty_shell.as_ref();
                let bento = &mut state.shell.bento;
                bento::render_bento_with(
                    bento,
                    &theme,
                    body_area,
                    buf,
                    |rec, inner, th, foc, b| {
                        let kind = panes.kind_of(&rec.id).unwrap_or(LivePaneKind::Chat);
                        let mut live_states = LivePaneStates {
                            transcript,
                            composer,
                            palette,
                            files,
                            approvals,
                            sessions,
                            pty_state,
                            pty_shell,
                            pty_snapshot: None,
                        };
                        let out = render_live_pane(kind, inner, th, foc, &mut live_states, b);
                        if foc && out.cursor_position.is_some() {
                            pane_cursor = out.cursor_position;
                        }
                    },
                );
            }
            PageViewMode::Dashboard => {
                DashboardWidget::new(&state.shell.dashboard, &theme).render(
                    body_area,
                    buf,
                    &mut state.hits.dashboard_hits,
                );
                state.shell.dashboard_hits = state.hits.dashboard_hits.clone();
            }
        }
    }

    // 5. Overlays in strict Z-order:
    //    (a) Non-dimmed "Go to" Navigator,
    //    (b) BlockingModal Approval Inspector,
    //    (c) Collision-aware ToastStack,
    //    (d) Ephemeral 1-row ModeBar (0 rows in Normal mode!).
    let mut overlay_cursor = None;
    if let Some(nav) = state.navigator.as_mut() {
        let nav_surface = if main_area.width >= 48 {
            main_area
        } else {
            area
        };
        render_navigator(
            nav,
            &theme,
            nav_surface,
            buf,
            &mut state.hits.navigator_hits,
        );
        overlay_cursor = state.hits.navigator_hits.cursor_pos;
    }

    if state.approval_modal_open && !state.approvals.queue().is_empty() {
        let modal_rect =
            state
                .approvals
                .render(area, ApprovalPresentation::BlockingModal, &theme, true, buf);
        state.hits.approval_modal_area = modal_rect;
        overlay_cursor = None;
    }

    if let Some(choice) = state.new_session_choice() {
        let modal_rect =
            render_new_session_choice(choice, area, &theme, state.shell.unicode(), buf);
        state.hits.new_session_modal_area = modal_rect;
        overlay_cursor = None;
    }

    if let Some(viewer) = state.trajectory.as_mut() {
        let now_ms = now_unix_ms();
        let modal_rect = viewer.render(area, &theme, state.shell.unicode(), now_ms, buf);
        state.hits.trajectory_modal_area = modal_rect;
        overlay_cursor = None;
    }

    if !state.toasts.is_empty() {
        outcome.placed_toasts = state.toasts.render(body_area, &theme, buf);
    }

    if mode_bar_rows > 0 {
        outcome.mode_bar_area = render_mode_bar(&state.interaction_mode, main_area, &theme, buf);
        state.hits.mode_bar_area = outcome.mode_bar_area;
    }

    outcome.cursor_position = state
        .hits
        .chrome_hits
        .rename_cursor_pos
        .or(overlay_cursor)
        .or(pane_cursor);
    outcome
}

fn fill_canvas(area: Rect, theme: &TuiTheme, buf: &mut Buffer) {
    let clipped = area.intersection(*buf.area());
    let canvas_style = theme.canvas_style();
    for y in clipped.y..clipped.bottom() {
        for x in clipped.x..clipped.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(canvas_style);
            }
        }
    }
}

fn paint_banner(
    row_area: Rect,
    badge_kind: BadgeKind,
    banner_text: &str,
    unicode: bool,
    theme: &TuiTheme,
    buf: &mut Buffer,
) {
    let banner_style = theme.badge_style(badge_kind);
    for x in row_area.x..row_area.right() {
        if let Some(cell) = buf.cell_mut((x, row_area.y)) {
            cell.set_symbol(" ");
            cell.set_style(banner_style);
        }
    }
    let prefix = if unicode { "↻ " } else { "! " };
    let shown = chrome::truncate_end_width(
        &format!(" {prefix}{banner_text}"),
        usize::from(row_area.width),
        unicode,
    );
    buf.set_string(row_area.x, row_area.y, shown, banner_style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::MessageRole;

    #[test]
    fn default_shell_renders_single_calm_chrome_row_zero_footer_and_borderless_chat() {
        let mut state = TuiState::default();
        state.push_message(MessageRole::User, "Hello v4");
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let outcome = render_live_shell_to_buffer(&mut state, area, &mut buf);

        assert_eq!(state.hits.chrome_area.height, 1);
        assert!(state.hits.rail_area.is_empty());
        assert!(state.hits.banner_area.is_none());
        assert!(outcome.mode_bar_area.is_none());
        assert_eq!(outcome.body_area.height, 29);
        // Single lone Chat pane renders 100% borderless edge-to-edge under Auto.
        assert_eq!(state.shell.bento.last_hits().border_cell_count, 0);
        assert!(outcome.cursor_position.is_some());
    }

    #[test]
    fn mode_bar_appears_only_outside_normal_mode() {
        let mut state = TuiState {
            interaction_mode: InteractionMode::Navigate {
                update_ready: false,
            },
            ..TuiState::default()
        };
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let outcome = render_live_shell_to_buffer(&mut state, area, &mut buf);
        assert_eq!(outcome.mode_bar_area, Some(Rect::new(0, 29, 100, 1)));
        assert_eq!(outcome.body_area.height, 28);
    }
}
