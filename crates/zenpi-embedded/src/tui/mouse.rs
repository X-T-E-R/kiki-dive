//! Unified Z-order mouse dispatch (`ZPT-009`).
//!
//! Dispatches pointer events strictly in front-to-back Z-order:
//! 1. Blocking `ApprovalModal`,
//! 2. `"Go to"` `Navigator` overlay,
//! 3. Top `Chrome` (press+drag threshold >= 2 cols, double-click inline rename,
//!    click selects real workspace/page, mode chip cycle, rail toggle),
//! 4. Optional Left `Rail` (resize drag + 350ms double-click reset + select
//!    workspace/worktree/agent),
//! 5. Main Body (`Dashboard` + action drawer OR `BentoBox` 33ms throttled
//!    topology-guarded divider drag + 350ms reset + pane focus + inner pane
//!    scrollbar drag & wheel scroll).

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::synergy::bento::PageViewMode;
use crate::tui::app::{TuiAction, TuiEffect, TuiState};
use crate::tui::bento::BentoMouseOutcome;
use crate::tui::chrome::{ChromeEffect, ChromeHitTarget, ChromeMouseOutcome, ChromeRenameTarget};
use crate::tui::files::FilesUiAction;
use crate::tui::keys::{apply_navigator_action, cycle_rail_mode};
use crate::tui::navigator::NavigatorMode;
use crate::tui::panes::LivePaneKind;
use crate::tui::rail::{RAIL_DEFAULT_WIDTH, RAIL_DOUBLE_CLICK_MS, RailEffect};
use crate::tui::sessions::SessionUiAction;
use crate::tui::transcript::TranscriptAction;

/// Dispatch one pointer event through strict Z-order hit surfaces.
pub fn handle_mouse(state: &mut TuiState, ev: MouseEvent) -> TuiAction {
    let now_ms = state.elapsed_ms();

    // 0a. Blocking Trajectory Viewer modal absorbs pointer events & forwards wheel scroll.
    if let Some(viewer) = state.trajectory.as_mut() {
        viewer.handle_mouse(ev);
        state.dirty = true;
        return TuiAction::Redraw;
    }

    // 0b. Blocking /new pending-input discard choice modal absorbs pointer events.
    if state.new_session_choice_open() {
        return TuiAction::None;
    }

    // 1. Blocking approval modal absorbs all pointer events.
    if state.approval_modal_open && !state.approvals.queue().is_empty() {
        state.approvals.handle_mouse(ev);
        state.dirty = true;
        return TuiAction::Redraw;
    }

    // 2. Open "Go to" Navigator overlay.
    if let Some(nav) = state.navigator.as_mut() {
        let action = nav.handle_mouse(ev, &state.hits.navigator_hits);
        return apply_navigator_action(state, action);
    }

    // 3. Top Chrome (active drag or pointer within chrome_area).
    let in_chrome = contains(state.hits.chrome_area, ev.column, ev.row);
    if (state.shell.chrome.drag.is_dragging() || in_chrome)
        && let Some(action) = handle_chrome_mouse(state, ev, now_ms)
    {
        return action;
    }

    // 4. Optional Left Rail.
    if !state.hits.rail_area.is_empty() {
        let hits = state.hits.rail_hits.clone();
        if let Some(eff) = state.rail.handle_mouse(ev, now_ms, &hits) {
            return apply_rail_effect(state, eff);
        }
        if contains(state.hits.rail_area, ev.column, ev.row) {
            return TuiAction::None;
        }
    }

    // 5. Main Body: Dashboard OR BentoBox + live inner panes.
    let body = state.hits.body_area;
    if !contains(body, ev.column, ev.row) && state.shell.bento.active_drag.is_none() {
        return TuiAction::None;
    }

    if state.shell.mode() == PageViewMode::Dashboard {
        let action = state
            .shell
            .dashboard
            .handle_mouse(ev, &state.hits.dashboard_hits);
        if let Some(eff) = action.to_effect() {
            state.apply_dashboard_effect(eff);
        }
        if !matches!(action, crate::tui::dashboard::DashboardAction::None) {
            state.dirty = true;
            return TuiAction::Redraw;
        }
        return TuiAction::None;
    }

    handle_bento_and_pane_mouse(state, ev, body, now_ms)
}

fn handle_chrome_mouse(state: &mut TuiState, ev: MouseEvent, now_ms: u64) -> Option<TuiAction> {
    let hits = state.hits.chrome_hits.clone();
    let (outcome, effect) = state.shell.chrome.handle_mouse_effect(ev, &hits);

    // Double-click on an active workspace or page pill opens inline rename.
    if let ChromeMouseOutcome::Click(
        target @ (ChromeHitTarget::WorkspaceTab(_) | ChromeHitTarget::PageTab(_)),
    ) = outcome
    {
        if let Some((prev_t, prev_ms)) = state.last_chrome_click
            && prev_t == target
            && now_ms.saturating_sub(prev_ms) <= RAIL_DOUBLE_CLICK_MS
        {
            state.last_chrome_click = None;
            let rename_target = match target {
                ChromeHitTarget::WorkspaceTab(i) => ChromeRenameTarget::Workspace(i),
                ChromeHitTarget::PageTab(i) => ChromeRenameTarget::Page(i),
                _ => unreachable!(),
            };
            if state.shell.chrome.start_rename(rename_target) {
                state.dirty = true;
                return Some(TuiAction::Redraw);
            }
        }
        state.last_chrome_click = Some((target, now_ms));
    }

    if let Some(eff) = effect {
        apply_chrome_effect(state, eff);
        state.dirty = true;
        return Some(TuiAction::Redraw);
    }

    match outcome {
        ChromeMouseOutcome::None => None,
        _ => {
            state.dirty = true;
            Some(TuiAction::Redraw)
        }
    }
}

fn apply_chrome_effect(state: &mut TuiState, effect: ChromeEffect) {
    match effect {
        ChromeEffect::SelectWorkspace(idx) => {
            if state.select_project_tab(idx) {
                state.push_effect(TuiEffect::SelectWorkspace(idx));
            }
        }
        ChromeEffect::CloseWorkspace(idx) => {
            if let Some(name) = state.project_tabs().get(idx).cloned() {
                state.pending_project_intent =
                    Some(crate::tui::workspace::ProjectIntent::Close(name.clone()));
                state.push_effect(TuiEffect::CloseWorkspace(name));
            }
        }
        ChromeEffect::ReorderWorkspace { from, to } => {
            if let Some(name) = state.project_tabs().get(from).cloned() {
                state.move_project_tab(&name, to);
                state.push_effect(TuiEffect::ReorderWorkspace { from, to });
            }
        }
        ChromeEffect::SelectPage(idx) => {
            if state.subtab_select(idx) {
                state.push_effect(TuiEffect::SelectPage(idx));
            }
        }
        ChromeEffect::ClosePage(idx) => {
            if state.subtab_close(idx) {
                state.push_effect(TuiEffect::ClosePage(idx));
            }
        }
        ChromeEffect::ReorderPage { from, to } => {
            if state.subtab_move(from, to) {
                state.push_effect(TuiEffect::ReorderPage { from, to });
            }
        }
        ChromeEffect::CommitRename { target, label } => match target {
            ChromeRenameTarget::Workspace(idx) => {
                state.rename_project_display(idx, &label);
                state.push_effect(TuiEffect::RenameWorkspace { index: idx, label });
            }
            ChromeRenameTarget::Page(idx) => {
                state.subtab_rename(idx, &label);
                state.push_effect(TuiEffect::RenamePage { index: idx, label });
            }
        },
        ChromeEffect::CycleMode => {
            state.shell.cycle_mode();
        }
        ChromeEffect::AddWorkspace => {
            state.open_navigator(NavigatorMode::Directory);
        }
        ChromeEffect::AddPage => {
            let _ = state.subtab_add_in_place(None);
            state.push_effect(TuiEffect::AddPage);
        }
        ChromeEffect::ToggleRail => cycle_rail_mode(state),
        ChromeEffect::OpenNavigator => state.open_navigator(NavigatorMode::All),
    }
}

fn apply_rail_effect(state: &mut TuiState, effect: RailEffect) -> TuiAction {
    state.dirty = true;
    match effect {
        RailEffect::SelectWorkspace(id) => {
            if let Some(idx) = state.project_index(&id) {
                state.select_project_tab(idx);
                state.push_effect(TuiEffect::SelectWorkspace(idx));
            }
        }
        RailEffect::SelectWorktree(id) => {
            if let Some((proj, rest)) = id.split_once("::subtab::") {
                if let Some(idx) = state.project_index(proj) {
                    state.select_project_tab(idx);
                    state.push_effect(TuiEffect::SelectWorkspace(idx));
                }
                if let Ok(sidx) = rest.parse::<usize>() {
                    state.subtab_select(sidx);
                    state.push_effect(TuiEffect::SelectPage(sidx));
                }
            }
        }
        RailEffect::SelectAgent(agent_id) => {
            state.shell.switch_mode(PageViewMode::Dashboard);
            let _ = state.shell.dashboard.select_agent(agent_id);
        }
        RailEffect::ToggleGroup(group_id) => {
            for m in &mut state.rail.machines {
                if m.id == group_id {
                    m.collapsed = !m.collapsed;
                }
            }
            for w in &mut state.rail.workspaces {
                if w.id == group_id {
                    w.collapsed = !w.collapsed;
                }
            }
        }
        RailEffect::ToggleCollapse => cycle_rail_mode(state),
        RailEffect::ResizeWidth(w) => state.rail.expanded_width = w,
        RailEffect::ResizeSplit(ratio) => state.rail.section_split = ratio,
        RailEffect::ResetWidth => state.rail.expanded_width = RAIL_DEFAULT_WIDTH,
        RailEffect::NewWorkspace => state.open_navigator(NavigatorMode::Directory),
    }
    TuiAction::Redraw
}

fn handle_bento_and_pane_mouse(
    state: &mut TuiState,
    ev: MouseEvent,
    body: Rect,
    now_ms: u64,
) -> TuiAction {
    let outcome = state.shell.bento.handle_mouse_at(ev, body, now_ms);
    let bento_handled = !matches!(outcome, BentoMouseOutcome::None);
    if matches!(
        outcome,
        BentoMouseOutcome::DragStart(..)
            | BentoMouseOutcome::DragUpdate(..)
            | BentoMouseOutcome::DragEnd(..)
            | BentoMouseOutcome::DividerReset(..)
            | BentoMouseOutcome::Cancelled
    ) {
        state.dirty = true;
        return TuiAction::Redraw;
    }

    // Forward click/drag/scroll to the hovered live pane.
    let target_slot = state
        .shell
        .bento
        .last_hits()
        .hit_test_pane(ev.column, ev.row)
        .map(str::to_owned);
    let kind = target_slot
        .as_deref()
        .and_then(|s| state.panes.kind_of(s))
        .unwrap_or_else(|| state.focused_live_pane_kind());

    let inner_action = match kind {
        LivePaneKind::Chat => {
            if state.transcript.handle_mouse(ev) != TranscriptAction::None {
                state.dirty = true;
                Some(TuiAction::Redraw)
            } else {
                None
            }
        }
        LivePaneKind::FilesDiff => match state.files.handle_mouse(ev) {
            FilesUiAction::None => None,
            FilesUiAction::SelectFile(_) => {
                state.dirty = true;
                Some(TuiAction::Redraw)
            }
            FilesUiAction::ToggleAttach(p) => {
                state.push_effect(TuiEffect::AttachFile(p));
                state.dirty = true;
                Some(TuiAction::Redraw)
            }
            FilesUiAction::Refresh => {
                state.push_effect(TuiEffect::RefreshFiles);
                state.dirty = true;
                Some(TuiAction::Redraw)
            }
        },
        LivePaneKind::Sessions => match state.sessions.handle_mouse(ev) {
            SessionUiAction::None => None,
            SessionUiAction::Resume(id) => {
                state.push_effect(TuiEffect::ResumeSession(id.clone()));
                state.dirty = true;
                if let Some(path) = state
                    .sessions
                    .rows()
                    .iter()
                    .find(|r| r.summary.session_id == id)
                    .map(|r| r.summary.path.clone())
                {
                    Some(TuiAction::OpenSession(path))
                } else {
                    Some(TuiAction::Redraw)
                }
            }
            SessionUiAction::NewSession => Some(TuiAction::Submit("/new".into())),
            SessionUiAction::Fork(id) => {
                state.push_effect(TuiEffect::ForkSession(id));
                Some(TuiAction::Redraw)
            }
            SessionUiAction::Refresh => {
                state.push_effect(TuiEffect::RefreshSessions);
                Some(TuiAction::Redraw)
            }
        },
        LivePaneKind::Approvals => {
            if matches!(
                ev.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                state.approvals.handle_mouse(ev);
                state.dirty = true;
                Some(TuiAction::Redraw)
            } else {
                None
            }
        }
        LivePaneKind::PtyShell => {
            if state.pty_state.handle_mouse(ev) {
                state.dirty = true;
                Some(TuiAction::Redraw)
            } else {
                None
            }
        }
    };

    if let Some(act) = inner_action {
        return act;
    }
    if bento_handled || matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
        state.dirty = true;
        return TuiAction::Redraw;
    }
    TuiAction::None
}

const fn contains(r: Rect, col: u16, row: u16) -> bool {
    r.width > 0
        && r.height > 0
        && col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::shell::render_live_shell_to_buffer;
    use crossterm::event::KeyModifiers;
    use ratatui::buffer::Buffer;

    #[test]
    fn clicking_chrome_mode_chip_cycles_shell_mode_without_spurious_drag() {
        let mut state = TuiState::default();
        // Single-tab startup intentionally hides row 2 (calm 1-row chrome);
        // opening a second subtab reveals row 2 with the ModeChip.
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let _ = render_live_shell_to_buffer(&mut state, area, &mut buf);
        assert!(
            state
                .hits
                .chrome_hits
                .find(ChromeHitTarget::ModeChip)
                .is_none()
        );

        state.subtab_add_in_place(Some("review".into()));
        let _ = render_live_shell_to_buffer(&mut state, area, &mut buf);
        let chip = state
            .hits
            .chrome_hits
            .find(ChromeHitTarget::ModeChip)
            .expect("mode chip on multi-tab chrome");
        let before = state.shell.mode();
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: chip.col,
            row: chip.row,
            modifiers: KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: chip.col,
            row: chip.row,
            modifiers: KeyModifiers::NONE,
        };
        let _ = handle_mouse(&mut state, down);
        let _ = handle_mouse(&mut state, up);
        assert_ne!(state.shell.mode(), before);
    }
}
