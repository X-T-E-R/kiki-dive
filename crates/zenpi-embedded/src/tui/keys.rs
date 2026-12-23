//! Contextual keyboard routing (`ZPT-009`).
//!
//! Resolves all legacy `Alt-*` Composer vs Bento conflicts by keeping normal
//! typing bound directly to the active focus context (`Composer`, `Pty`,
//! `Dashboard`, `Files`, `Sessions`, `ApprovalsPane`) and entering explicit
//! `Navigate` / `Resize` / `Copy` modes via `Ctrl-B` / `F6` (`Esc` returns
//! cleanly to `Normal`). `Ctrl-W` ALWAYS erases the previous word in the
//! composer and NEVER quits `zenpi`.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::synergy::bento::{Direction, FocusDirection, PageViewMode};
use crate::tui::app::{MessageRole, TuiAction, TuiEffect, TuiState};
use crate::tui::approvals::ApprovalUiAction;
use crate::tui::chrome::{ChromeEffect, ChromeRenameOutcome, ChromeRenameTarget};
use crate::tui::composer::{ComposerAction, ComposerSubmission};
use crate::tui::files::FilesUiAction;
use crate::tui::navigator::{NavigatorAction, NavigatorMode};
use crate::tui::overlay::{InteractionMode, ToastAnchor, ToastItem, ToastTone};
use crate::tui::palette::PaletteAction;
use crate::tui::panes::LivePaneKind;
use crate::tui::pty::pty_key_to_bytes;
use crate::tui::rail::RailMode;
use crate::tui::sessions::{NewSessionChoiceAction, SessionUiAction};
use crate::tui::trajectory::ViewerKey;
use crate::tui::transcript::TranscriptAction;

const INTERRUPT_ESCALATION_WINDOW: Duration = Duration::from_millis(1200);

/// Active keyboard ownership target inside [`TuiState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FocusContext {
    TrajectoryModal,
    NewSessionChoice,
    ApprovalModal,
    Navigator,
    ChromeRename,
    Palette,
    Dashboard,
    Pty,
    Files,
    Sessions,
    ApprovalsPane,
    Composer,
}

/// Determine the current keyboard ownership context from authoritative state.
pub fn active_focus_context(state: &TuiState) -> FocusContext {
    if state.trajectory.is_some() {
        return FocusContext::TrajectoryModal;
    }
    if state.new_session_choice_open() {
        return FocusContext::NewSessionChoice;
    }
    if state.navigator.is_some() {
        return FocusContext::Navigator;
    }
    if state.approval_modal_open && !state.approvals.queue().is_empty() {
        return FocusContext::ApprovalModal;
    }
    if state.shell.chrome.rename.is_some() {
        return FocusContext::ChromeRename;
    }
    if state.shell.mode() == PageViewMode::Dashboard {
        return FocusContext::Dashboard;
    }
    match state.focused_live_pane_kind() {
        LivePaneKind::PtyShell => FocusContext::Pty,
        LivePaneKind::FilesDiff => FocusContext::Files,
        LivePaneKind::Sessions => FocusContext::Sessions,
        LivePaneKind::Approvals => FocusContext::ApprovalsPane,
        LivePaneKind::Chat if state.palette.is_open() => FocusContext::Palette,
        LivePaneKind::Chat => FocusContext::Composer,
    }
}

/// Top-level contextual key dispatcher.
pub fn handle_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    if matches!(key.kind, KeyEventKind::Release) {
        return TuiAction::None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if state.trajectory.is_some() {
        return handle_trajectory_key(state, key);
    }
    if state.new_session_choice_open() {
        return handle_new_session_choice_key(state, key);
    }
    if state.navigator.is_some() {
        return handle_navigator_key(state, key);
    }
    if state.approval_modal_open && !state.approvals.queue().is_empty() {
        return handle_approval_key(state, key, true);
    }
    if state.shell.chrome.rename.is_some() {
        return handle_chrome_rename_key(state, key);
    }
    if !matches!(state.interaction_mode, InteractionMode::Normal) {
        return handle_interaction_mode_key(state, key);
    }
    if (ctrl && matches!(key.code, KeyCode::Char('b' | 'B'))) || key.code == KeyCode::F(6) {
        state.interaction_mode = InteractionMode::Navigate {
            update_ready: false,
        };
        state.dirty = true;
        return TuiAction::Redraw;
    }

    let focus = active_focus_context(state);
    if focus == FocusContext::Pty {
        return handle_pty_key(state, key);
    }
    if let Some(act) = handle_global_shortcut(state, key, ctrl, alt) {
        return act;
    }
    match focus {
        FocusContext::Dashboard => handle_dashboard_key(state, key),
        FocusContext::Files => handle_files_key(state, key),
        FocusContext::Sessions => handle_sessions_key(state, key),
        FocusContext::ApprovalsPane => handle_approval_key(state, key, false),
        FocusContext::Palette | FocusContext::Composer => handle_chat_key(state, key),
        _ => TuiAction::None,
    }
}

fn handle_global_shortcut(
    state: &mut TuiState,
    key: KeyEvent,
    ctrl: bool,
    alt: bool,
) -> Option<TuiAction> {
    match key.code {
        KeyCode::Char('t' | 'T') if ctrl => state.open_navigator(NavigatorMode::Directory),
        KeyCode::Char('t' | 'T') if alt => {
            state.open_trajectory_viewer();
            state.push_effect(TuiEffect::RefreshTrajectory);
        }
        KeyCode::Char('p' | 'P') if alt => state.open_navigator(NavigatorMode::All),
        KeyCode::F(2) => state.open_navigator(NavigatorMode::All),
        KeyCode::F(3) if !ctrl && !alt && key.modifiers == KeyModifiers::NONE => {
            state.push_effect(TuiEffect::OpenPairing);
            return Some(TuiAction::OpenPairing);
        }
        KeyCode::Char('a' | 'A') if alt => {
            if !state.approvals.queue().is_empty() {
                state.approval_modal_open = !state.approval_modal_open;
                state.dirty = true;
            }
        }
        KeyCode::Char('r' | 'R') if alt => {
            let _ = state.toggle_reasoning();
        }
        KeyCode::Char('o' | 'O') if ctrl => {
            let _ = state.toggle_tool_logs();
        }
        KeyCode::Char('c' | 'C') if alt => return Some(copy_latest_reply(state)),
        KeyCode::F(4) => {
            state.shell.cycle_mode();
            state.dirty = true;
        }
        KeyCode::Char('\\') if ctrl => cycle_rail_mode(state),
        _ => return None,
    }
    Some(TuiAction::Redraw)
}

fn handle_interaction_mode_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    match state.interaction_mode.clone() {
        InteractionMode::Normal => TuiAction::None,
        InteractionMode::Error(_) => {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                state.interaction_mode = InteractionMode::Normal;
                state.dirty = true;
            }
            TuiAction::Redraw
        }
        InteractionMode::Navigate { .. } => handle_navigate_mode_key(state, key),
        InteractionMode::Resize => handle_resize_mode_key(state, key),
        InteractionMode::Copy { search, matches } => {
            handle_copy_mode_key(state, key, search, matches)
        }
    }
}

fn handle_navigate_mode_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let area = state.hits.body_area;
    let mut exit = false;
    match key.code {
        KeyCode::Esc => exit = true,
        KeyCode::Left | KeyCode::Char('h') => {
            let _ = state
                .shell
                .bento
                .focus_direction(FocusDirection::Left, area);
        }
        KeyCode::Right | KeyCode::Char('l') => {
            let _ = state
                .shell
                .bento
                .focus_direction(FocusDirection::Right, area);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            let _ = state.shell.bento.focus_direction(FocusDirection::Up, area);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            let _ = state
                .shell
                .bento
                .focus_direction(FocusDirection::Down, area);
        }
        KeyCode::Char('r') => state.interaction_mode = InteractionMode::Resize,
        KeyCode::Char('c') => {
            state.interaction_mode = InteractionMode::Copy {
                search: None,
                matches: None,
            }
        }
        KeyCode::Char('s' | '|') => {
            state.open_auxiliary_split(Direction::Right);
            exit = true;
        }
        KeyCode::Char('v' | '-') => {
            state.open_auxiliary_split(Direction::Down);
            exit = true;
        }
        KeyCode::Char('z') => {
            if let Some(id) = state.shell.bento.freeform.focused().map(str::to_owned) {
                let _ = state.shell.bento.freeform.toggle_magnify(&id);
            }
            exit = true;
        }
        KeyCode::Char('b' | '=') => {
            let _ = state.shell.bento.freeform.balance(None);
        }
        KeyCode::Char('m') => {
            state.shell.cycle_mode();
            exit = true;
        }
        KeyCode::Char('w') => {
            cycle_rail_mode(state);
            exit = true;
        }
        KeyCode::Char('x') => {
            state.close_focused_auxiliary_pane();
            exit = true;
        }
        _ => return TuiAction::Redraw,
    }
    if exit {
        state.interaction_mode = InteractionMode::Normal;
    }
    state.dirty = true;
    TuiAction::Redraw
}

fn handle_resize_mode_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => state.interaction_mode = InteractionMode::Normal,
        KeyCode::Left | KeyCode::Char('h') => {
            let _ = state
                .shell
                .bento
                .resize_focused_divider(FocusDirection::Left, 0.05);
        }
        KeyCode::Right | KeyCode::Char('l') => {
            let _ = state
                .shell
                .bento
                .resize_focused_divider(FocusDirection::Right, 0.05);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            let _ = state
                .shell
                .bento
                .resize_focused_divider(FocusDirection::Up, 0.05);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            let _ = state
                .shell
                .bento
                .resize_focused_divider(FocusDirection::Down, 0.05);
        }
        KeyCode::Char('=') => {
            let _ = state.shell.bento.freeform.balance(None);
        }
        _ => return TuiAction::Redraw,
    }
    state.dirty = true;
    TuiAction::Redraw
}

fn handle_copy_mode_key(
    state: &mut TuiState,
    key: KeyEvent,
    mut search: Option<String>,
    matches: Option<(usize, usize)>,
) -> TuiAction {
    if let Some(ref mut query) = search {
        let next = match key.code {
            KeyCode::Esc => InteractionMode::Copy {
                search: None,
                matches: None,
            },
            KeyCode::Enter => {
                let count = state
                    .transcript
                    .messages()
                    .iter()
                    .filter(|m| !query.is_empty() && m.body.contains(query.as_str()))
                    .count();
                InteractionMode::Copy {
                    search: Some(query.clone()),
                    matches: (count > 0).then_some((1, count)),
                }
            }
            KeyCode::Backspace => {
                query.pop();
                InteractionMode::Copy {
                    search: Some(query.clone()),
                    matches,
                }
            }
            KeyCode::Char(c) if !c.is_control() => {
                query.push(c);
                InteractionMode::Copy {
                    search: Some(query.clone()),
                    matches,
                }
            }
            _ => return TuiAction::None,
        };
        state.interaction_mode = next;
        state.dirty = true;
        return TuiAction::Redraw;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            state.interaction_mode = InteractionMode::Normal;
            state.dirty = true;
        }
        KeyCode::Up | KeyCode::Char('k') => state.scroll_up(1),
        KeyCode::Down | KeyCode::Char('j') => state.scroll_down(1),
        KeyCode::PageUp => state.scroll_up(8),
        KeyCode::PageDown => state.scroll_down(8),
        KeyCode::Char('/') => {
            state.interaction_mode = InteractionMode::Copy {
                search: Some(String::new()),
                matches: None,
            };
            state.dirty = true;
        }
        KeyCode::Char('y') => {
            state.interaction_mode = InteractionMode::Normal;
            return copy_latest_reply(state);
        }
        _ => return TuiAction::None,
    }
    TuiAction::Redraw
}

fn handle_trajectory_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let Some(viewer) = state.trajectory.as_mut() else {
        return TuiAction::None;
    };
    let outcome = viewer.handle_key(key);
    state.dirty = true;
    match outcome {
        ViewerKey::Stay => TuiAction::Redraw,
        ViewerKey::Close { interrupt_if_busy } => {
            state.trajectory = None;
            if interrupt_if_busy && state.is_busy() {
                state.push_effect(TuiEffect::Cancel);
                TuiAction::Interrupt
            } else {
                TuiAction::Redraw
            }
        }
        ViewerKey::Action(TuiAction::Copy(text)) => {
            let toast_id = state.next_toast_id();
            state.toasts.set_copy_feedback(Some(ToastItem {
                id: toast_id,
                message: format!("Copied {} bytes", text.len()),
                tone: ToastTone::Success,
                anchor: ToastAnchor::BottomRight,
                bordered: true,
            }));
            state.push_effect(TuiEffect::CopyText(text.clone()));
            TuiAction::Copy(text)
        }
        ViewerKey::Action(other) => other,
    }
}

fn handle_new_session_choice_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let action = {
        let Some(choice) = state.new_session_choice.as_mut() else {
            return TuiAction::None;
        };
        choice.handle_key(key)
    };
    state.dirty = true;
    match action {
        NewSessionChoiceAction::None => TuiAction::Redraw,
        NewSessionChoiceAction::Discard => {
            let Some(choice) = state.new_session_choice.take() else {
                return TuiAction::Redraw;
            };
            let ids: Vec<String> = choice.inputs.into_iter().map(|(id, _)| id).collect();
            let clear_attachments = choice.pending_attachments > 0;
            state.discard_before_new = Some((choice.project, ids, clear_attachments));
            state.set_status("Discarding pending inputs for /new");
            state.push_effect(TuiEffect::NewSession);
            TuiAction::Submit("/new".into())
        }
        NewSessionChoiceAction::Keep => {
            if let Some(choice) = state.new_session_choice.take() {
                let n = choice.inputs.len();
                let a = choice.pending_attachments;
                let detail = match (n, a) {
                    (0, att) => format!("{att} pending attachment(s)"),
                    (inp, 0) => format!("{inp} pending input(s)"),
                    (inp, att) => format!("{inp} pending input(s) and {att} attachment(s)"),
                };
                state.push_message(
                    MessageRole::System,
                    format!("Kept {detail}; no new session was started."),
                );
            }
            state.set_status("Ready");
            TuiAction::Redraw
        }
    }
}

fn handle_approval_key(state: &mut TuiState, key: KeyEvent, is_modal: bool) -> TuiAction {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        state.push_effect(TuiEffect::Cancel);
        return TuiAction::Interrupt;
    }
    let action = state.approvals.handle_key(key);
    state.dirty = true;
    match action {
        ApprovalUiAction::None => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                TuiAction::None
            } else {
                TuiAction::Redraw
            }
        }
        ApprovalUiAction::Dismiss => {
            if is_modal {
                state.approval_modal_open = false;
            }
            TuiAction::Redraw
        }
        ApprovalUiAction::RefreshStale { request_id } => {
            state.push_effect(TuiEffect::RefreshStaleApproval { request_id });
            TuiAction::Redraw
        }
        ApprovalUiAction::ApproveOnce {
            request_id,
            turn_id,
            call_id,
            ..
        } => emit_approval_decision(state, request_id, turn_id, call_id, true, false, None),
        ApprovalUiAction::ApproveRemember {
            request_id,
            turn_id,
            call_id,
            ..
        } => emit_approval_decision(state, request_id, turn_id, call_id, true, true, None),
        ApprovalUiAction::Deny {
            request_id,
            turn_id,
            call_id,
            feedback,
            ..
        } => emit_approval_decision(state, request_id, turn_id, call_id, false, false, feedback),
    }
}

fn emit_approval_decision(
    state: &mut TuiState,
    request_id: String,
    turn_id: String,
    call_id: String,
    allow: bool,
    remember: bool,
    feedback: Option<String>,
) -> TuiAction {
    let project = state.active_project().to_owned();
    state.last_approval_feedback = feedback.clone().map(|f| (request_id.clone(), f));
    state.push_effect(TuiEffect::RespondApproval {
        project: project.clone(),
        request_id: request_id.clone(),
        turn_id: turn_id.clone(),
        call_id: call_id.clone(),
        allow,
        remember,
        feedback,
    });
    TuiAction::RespondApproval {
        project,
        request_id,
        turn_id,
        call_id,
        allow,
        remember,
    }
}

fn handle_navigator_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let Some(nav) = state.navigator.as_mut() else {
        return TuiAction::None;
    };
    let action = nav.handle_key(key);
    apply_navigator_action(state, action)
}

pub(crate) fn apply_navigator_action(state: &mut TuiState, action: NavigatorAction) -> TuiAction {
    state.dirty = true;
    match action {
        NavigatorAction::None => {}
        NavigatorAction::Dismiss => state.navigator = None,
        NavigatorAction::JumpWorkspace { workspace_id } => {
            state.navigator = None;
            if let Some(idx) = state.project_index(&workspace_id) {
                state.select_project_tab(idx);
                state.push_effect(TuiEffect::SelectWorkspace(idx));
            }
        }
        NavigatorAction::JumpPage {
            workspace_id,
            page_id,
        } => {
            state.navigator = None;
            if let Some(idx) = state.project_index(&workspace_id) {
                state.select_project_tab(idx);
                state.push_effect(TuiEffect::SelectWorkspace(idx));
            }
            if let Some(sidx) = page_id.strip_prefix("subtab-").and_then(|s| s.parse().ok()) {
                state.subtab_select(sidx);
                state.push_effect(TuiEffect::SelectPage(sidx));
            }
        }
        NavigatorAction::JumpPane {
            workspace_id,
            pane_id,
            ..
        } => {
            state.navigator = None;
            if let Some(idx) = state.project_index(&workspace_id) {
                state.select_project_tab(idx);
            }
            let _ = state.shell.bento.freeform.set_focus(&pane_id);
        }
        NavigatorAction::JumpAgent { agent_id } => {
            state.navigator = None;
            state.shell.switch_mode(PageViewMode::Dashboard);
            let _ = state.shell.dashboard.select_agent(agent_id);
        }
        NavigatorAction::OpenDirectory(path) => {
            state.navigator = None;
            state.pending_project_intent =
                Some(crate::tui::workspace::ProjectIntent::Open(path.clone()));
            state.push_effect(TuiEffect::OpenDirectory(path));
        }
    }
    TuiAction::Redraw
}

fn handle_chrome_rename_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let (outcome, effect) = state.shell.chrome.handle_rename_key_effect(key);
    if let Some(ChromeEffect::CommitRename { target, label }) = effect {
        match target {
            ChromeRenameTarget::Workspace(idx) => {
                state.rename_project_display(idx, &label);
                state.push_effect(TuiEffect::RenameWorkspace { index: idx, label });
            }
            ChromeRenameTarget::Page(idx) => {
                state.subtab_rename(idx, &label);
                state.push_effect(TuiEffect::RenamePage { index: idx, label });
            }
        }
    }
    if outcome.is_some() || matches!(outcome, Some(ChromeRenameOutcome::ValidationError(_))) {
        state.dirty = true;
    }
    TuiAction::Redraw
}

fn handle_dashboard_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let action = state.shell.dashboard.handle_key(key);
    state.dirty = true;
    if let Some(effect) = action.to_effect() {
        state.apply_dashboard_effect(effect);
    }
    TuiAction::Redraw
}

fn handle_pty_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let Some(bytes) = pty_key_to_bytes(key) else {
        return TuiAction::None;
    };
    if let Some(shell) = state.pty_shell.as_mut() {
        shell.write_input(&bytes);
    }
    state.push_effect(TuiEffect::WritePty(bytes));
    state.dirty = true;
    TuiAction::Redraw
}

fn handle_files_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    match state.files.handle_key(key) {
        FilesUiAction::None | FilesUiAction::SelectFile(_) => {}
        FilesUiAction::ToggleAttach(path) => state.push_effect(TuiEffect::AttachFile(path)),
        FilesUiAction::Refresh => state.push_effect(TuiEffect::RefreshFiles),
    }
    state.dirty = true;
    TuiAction::Redraw
}

fn handle_sessions_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    match state.sessions.handle_key(key) {
        SessionUiAction::None => {}
        SessionUiAction::Resume(id) => {
            state.push_effect(TuiEffect::ResumeSession(id.clone()));
            if let Some(path) = state
                .sessions
                .rows()
                .iter()
                .find(|r| r.summary.session_id == id)
                .map(|r| r.summary.path.clone())
            {
                state.dirty = true;
                return TuiAction::OpenSession(path);
            }
        }
        SessionUiAction::NewSession => {
            state.push_effect(TuiEffect::NewSession);
            state.dirty = true;
            return TuiAction::Submit("/new".into());
        }
        SessionUiAction::Fork(id) => state.push_effect(TuiEffect::ForkSession(id)),
        SessionUiAction::Refresh => state.push_effect(TuiEffect::RefreshSessions),
    }
    state.dirty = true;
    TuiAction::Redraw
}

fn handle_chat_key(state: &mut TuiState, key: KeyEvent) -> TuiAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if state.palette.is_open()
        && !state.palette.items().is_empty()
        && matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter | KeyCode::Esc
        )
    {
        let action = state.palette.handle_key(key);
        state.dirty = true;
        return match action {
            PaletteAction::None | PaletteAction::Dismiss => TuiAction::Redraw,
            PaletteAction::Insert(text) => {
                apply_palette_completion(state, &text);
                TuiAction::Redraw
            }
            PaletteAction::Submit(text) => {
                apply_palette_completion(state, &text);
                let had_folds = !state.composer.folds().is_empty();
                state.composer.submit().map_or(TuiAction::Redraw, |sub| {
                    finish_composer_submission(state, sub, had_folds)
                })
            }
        };
    }
    if ctrl && matches!(key.code, KeyCode::Char('g' | 'G')) {
        if state.palette.is_open() || state.composer.is_searching_history() {
            return TuiAction::None;
        }
        state.push_effect(TuiEffect::OpenExternalEditor);
        return TuiAction::OpenExternalEditor;
    }
    if ctrl && matches!(key.code, KeyCode::Char('d' | 'D')) {
        if state.composer.text().is_empty() && !state.composer.is_searching_history() {
            state.push_effect(TuiEffect::Quit);
            return TuiAction::Quit;
        }
        return TuiAction::None;
    }
    if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
        let now = Instant::now();
        if state
            .last_ctrl_c
            .is_some_and(|p| now.saturating_duration_since(p) <= INTERRUPT_ESCALATION_WINDOW)
        {
            state.last_ctrl_c = None;
            state.push_effect(TuiEffect::ForceKill);
            return TuiAction::ForceKill;
        }
        state.last_ctrl_c = Some(now);
        if state.is_busy() {
            state.push_effect(TuiEffect::Cancel);
            return TuiAction::Interrupt;
        }
        return TuiAction::None;
    }
    if key.code == KeyCode::Esc && !state.composer.is_searching_history() {
        if state.is_busy() {
            state.push_effect(TuiEffect::Cancel);
            return TuiAction::Interrupt;
        }
        let _ = state.composer.handle_key(key);
        return TuiAction::None;
    }
    if key.code == KeyCode::End
        && key.modifiers == KeyModifiers::NONE
        && state.composer.text().is_empty()
        && state.transcript.offset_from_bottom() > 0
    {
        state.follow_latest();
        return TuiAction::Redraw;
    }
    if (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        || (ctrl && key.code == KeyCode::End))
        && state.transcript.handle_key(key) != TranscriptAction::None
    {
        state.dirty = true;
        return TuiAction::Redraw;
    }

    let before_text = state.composer.text().to_owned();
    let before_cursor = state.composer.cursor_byte();
    let had_folds = !state.composer.folds().is_empty();
    let action = state.composer.handle_key(key);
    let text_changed = state.composer.text() != before_text;
    let cursor_changed = state.composer.cursor_byte() != before_cursor;
    if text_changed {
        state.draft_epoch = state.draft_epoch.saturating_add(1);
        state.workspace.checkpoint_dirty = true;
        state.sync_palette_from_composer();
    } else if cursor_changed {
        state.draft_epoch = state.draft_epoch.saturating_add(1);
    }
    if text_changed || cursor_changed || action != ComposerAction::None {
        state.dirty = true;
    }
    match action {
        ComposerAction::None => TuiAction::None,
        ComposerAction::Changed | ComposerAction::ExpandedFold(_) => TuiAction::Redraw,
        ComposerAction::OpenPalette => {
            if let Some(s) = state.composer.active_slash_trigger() {
                state.palette.open_slash(s.query);
            } else if let Some(a) = state.composer.active_at_trigger() {
                state.palette.open_at_file(a.query);
            } else {
                state.palette.open_slash("");
            }
            TuiAction::Redraw
        }
        ComposerAction::CancelTurn => {
            state.push_effect(TuiEffect::Cancel);
            TuiAction::Interrupt
        }
        ComposerAction::Submit(sub) => {
            state.workspace.checkpoint_dirty = true;
            finish_composer_submission(state, sub, had_folds)
        }
    }
}

fn finish_composer_submission(
    state: &mut TuiState,
    sub: ComposerSubmission,
    had_folds: bool,
) -> TuiAction {
    state.palette.close();
    if !had_folds
        && !state.approval_modal_open
        && !state.approvals.queue().is_empty()
        && let ComposerSubmission::Prompt(ref text) = sub
    {
        let trimmed = text.trim();
        let shorthand = if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes")
        {
            Some(true)
        } else if trimmed.eq_ignore_ascii_case("n") || trimmed.eq_ignore_ascii_case("no") {
            Some(false)
        } else {
            None
        };
        if let Some(allow) = shorthand {
            let stale = state.approvals.preselect_from_shorthand(allow);
            state.approval_modal_open = true;
            if stale {
                state.set_status("Approval preview is stale; press R to refresh or n to deny");
            } else if allow {
                state.set_status("Approval review opened (Yes selected; Enter or y to confirm)");
            } else {
                state.set_status("Approval review opened (No selected; Enter or n to deny)");
            }
            state.dirty = true;
            return TuiAction::Redraw;
        }
    }
    let raw = match sub {
        ComposerSubmission::Prompt(text) | ComposerSubmission::SlashCommand(text) => {
            state.push_effect(TuiEffect::SubmitPrompt(text.clone()));
            text
        }
        ComposerSubmission::ShellCommand { raw, command } => {
            state.push_effect(TuiEffect::SubmitShell(command));
            raw
        }
    };
    TuiAction::Submit(raw)
}

fn apply_palette_completion(state: &mut TuiState, replacement: &str) {
    if let Some(slash) = state.composer.active_slash_trigger() {
        state
            .composer
            .apply_completion(slash.start_byte, slash.end_byte, replacement);
    } else if let Some(at) = state.composer.active_at_trigger() {
        state
            .composer
            .apply_completion(at.start_byte, at.end_byte, replacement);
    } else {
        state.set_input(replacement);
    }
}

fn copy_latest_reply(state: &mut TuiState) -> TuiAction {
    let Some(text) = state.copy_latest_answer() else {
        state.push_message(MessageRole::System, "No assistant reply available to copy");
        return TuiAction::Redraw;
    };
    let toast_id = state.next_toast_id();
    state.toasts.set_copy_feedback(Some(ToastItem {
        id: toast_id,
        message: format!("Copied {} bytes", text.len()),
        tone: ToastTone::Success,
        anchor: ToastAnchor::BottomRight,
        bordered: true,
    }));
    state.push_effect(TuiEffect::CopyText(text.clone()));
    state.dirty = true;
    TuiAction::Copy(text)
}

pub(crate) fn cycle_rail_mode(state: &mut TuiState) {
    state.rail.mode = match state.rail.mode {
        RailMode::Hidden => RailMode::Expanded,
        RailMode::Expanded => RailMode::Compact,
        RailMode::Compact => RailMode::Hidden,
    };
    state.dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::SYNERGY_SCHEMA_VERSION;
    use crate::synergy::agent_graph::{
        AgentGraphSnapshot, AgentKind, AgentNodeDto, AgentRuntimeMode, AgentStatus,
    };
    use crate::tui::dashboard::DashboardEffect;

    #[test]
    fn ctrl_w_erases_word_in_composer_and_never_quits() {
        let mut state = TuiState::default();
        state.set_input("hello world");
        let act = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_ne!(act, TuiAction::Quit);
        assert_eq!(state.input(), "hello ");
    }

    #[test]
    fn alt_b_moves_word_in_composer_while_ctrl_b_enters_navigate_mode() {
        let mut state = TuiState::default();
        state.set_input("alpha beta");
        let _ = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert_eq!(state.interaction_mode, InteractionMode::Normal);
        assert_eq!(state.cursor(), 6);
        let _ = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        );
        assert!(matches!(
            state.interaction_mode,
            InteractionMode::Navigate { .. }
        ));
        let _ = handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(state.interaction_mode, InteractionMode::Normal);
    }

    #[test]
    fn dashboard_drawer_keys_emit_real_typed_effects_without_swallowing() {
        let mut state = TuiState::default();
        state.shell.set_agent_graph(AgentGraphSnapshot {
            schema_version: SYNERGY_SCHEMA_VERSION,
            project_root: "/tmp/demo".into(),
            generated_ms: 1,
            agents: vec![AgentNodeDto {
                id: "ag-1".into(),
                label: "Worker".into(),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::Headless,
                host: "local".into(),
                cwd: "/tmp/demo".into(),
                worktree: "main".into(),
                status: AgentStatus::Running,
                summary: "running".into(),
                attention: 0,
                heartbeat_ms: 1,
                session_ref: Some("sess-1".into()),
                block_id: None,
            }],
            edges: Vec::new(),
        });
        state.shell.switch_mode(PageViewMode::Dashboard);
        let _ = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(state.shell.dashboard.drawer_open());
        let _ = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        );
        let effs = state.drain_effects();
        assert!(
            effs.iter()
                .any(|e| matches!(e, TuiEffect::Dashboard(DashboardEffect::Cancel(_))))
        );
    }
}
