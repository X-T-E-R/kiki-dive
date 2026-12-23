use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use zenpi::synergy::bento::{
    ColumnRatios, FocusDirection, LayoutModel, PaneCapabilities, PaneId, TabId, Visibility,
};
use zenpi::tui::{MessageRole, TuiAction, TuiState};

fn rendered(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn active_layout_edits_after_restore_replace_cached_project_layout() {
    let mut state = TuiState::new(32);
    state.focus_next_workspace_pane();
    assert!(state.adjust_workspace_split(FocusDirection::Right));
    let first = state.workspace_layout().clone();
    assert!(state.open_project_tab("second"));
    state.reset_workspace_layout();
    let second = state.workspace_layout().clone();
    assert!(state.select_project_tab(0));
    assert_eq!(state.workspace_layout(), &first);
    let mut restored = TuiState::new(32);
    assert!(restored.restore_project_checkpoint(&state.project_checkpoint()));
    assert_eq!(restored.workspace_layout(), &first);
    restored.reset_workspace_layout();
    restored.focus_next_workspace_pane();
    let edited = restored.workspace_layout().clone();
    assert_ne!(edited, first);
    let mut reopened = TuiState::new(32);
    assert!(reopened.restore_project_checkpoint(&restored.project_checkpoint()));
    assert_eq!(reopened.workspace_layout(), &edited);
    assert!(reopened.select_project_tab(1));
    assert_eq!(reopened.workspace_layout(), &second);
}

#[test]
fn layout_model_computes_non_overlapping_bounded_rectangles_and_optional_panes() {
    let model = LayoutModel::new(TabId::Project).with_capabilities(PaneCapabilities {
        browser: true,
        terminal: true,
    });
    let snap = model.compute(120, 30);
    assert_eq!(snap.breakpoint, zenpi::synergy::bento::Breakpoint::Standard);
    assert!(snap.visible_rects_non_overlapping());
    assert!(snap.visible_panes().all(|pane| {
        pane.rect.x.saturating_add(pane.rect.width) <= 120
            && pane.rect.y.saturating_add(pane.rect.height) <= 30
    }));

    let default_model = LayoutModel::new(TabId::Project);
    let default_snap = default_model.compute(180, 40);
    assert_eq!(
        default_snap.pane(PaneId::Browser).unwrap().visibility,
        Visibility::Unavailable
    );
    assert_eq!(
        default_snap.pane(PaneId::Terminal).unwrap().visibility,
        Visibility::Unavailable
    );
    assert!(
        default_snap
            .visible_panes()
            .all(|pane| pane.id != PaneId::Browser && pane.id != PaneId::Terminal)
    );
}

#[test]
fn production_workspace_renders_calm_default_shell_with_transcript_and_composer() {
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    let mut state = TuiState::default();
    state.push_message(MessageRole::Assistant, "# answer\n\nUse **bounded** panes.");
    terminal.draw(|frame| state.render(frame)).unwrap();
    let output = rendered(&terminal);
    assert!(output.contains("Agent"));
    assert!(output.contains("answer"));
    assert!(output.contains("bounded"));
    assert!(output.contains("›"));
    // Legacy deleted panes & retired commands must never clutter the calm default canvas.
    assert!(!output.contains("1:project"));
    assert!(!output.contains("Gantt"));
    assert!(!output.contains("Resources"));
    assert!(!output.contains("/goal"));
    assert!(!output.contains("/learn"));
    assert!(!output.contains("/synergy"));
}

#[test]
fn freeform_bento_split_focus_and_resize_preserve_prompt_draft() {
    let mut state = TuiState::default();
    state.set_input("keep draft");
    // Ctrl-B enters Navigate mode; `|` opens a live auxiliary split without mutating the draft.
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        TuiAction::Redraw
    );
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('|'), KeyModifiers::NONE)),
        TuiAction::Redraw
    );
    assert!(state.shell.bento.live_slot_ids().len() >= 2);
    assert_eq!(state.input(), "keep draft");

    // Ctrl-B -> r enters Resize mode; adjusting divider and Esc back to Normal leaves draft intact.
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        TuiAction::Redraw
    );
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
        TuiAction::Redraw
    );
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        TuiAction::Redraw
    );
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiAction::Redraw
    );
    assert_eq!(state.input(), "keep draft");

    // Closing the auxiliary split returns to a single borderless Chat pane.
    state.close_focused_auxiliary_pane();
    assert_eq!(state.shell.bento.live_slot_ids().len(), 1);
    assert_eq!(state.input(), "keep draft");
}

#[test]
fn production_workspace_is_resize_safe_at_tiny_viewports() {
    let mut terminal = Terminal::new(TestBackend::new(4, 3)).unwrap();
    let mut state = TuiState::default();
    state.push_message(MessageRole::Assistant, "wide 世界");
    for (width, height) in [(4, 3), (1, 1), (0, 0)] {
        terminal.backend_mut().resize(width, height);
        terminal.draw(|frame| state.render(frame)).unwrap();
    }
}

#[test]
fn tab_switch_keeps_independent_layout_state_and_dirty_bit() {
    let mut state = TuiState::default();
    assert!(!state.layout_dirty());

    assert!(state.adjust_workspace_split(FocusDirection::Right));
    assert!(state.layout_dirty());
    let project_ratios = state.workspace_layout().ratios;
    state.clear_layout_dirty();
    assert!(!state.layout_dirty());

    state.set_workspace_tab(TabId::Goal);
    assert_eq!(state.workspace_tab(), TabId::Goal);
    assert_eq!(
        state.workspace_layout().ratios,
        LayoutModel::new(TabId::Goal).ratios
    );
    assert!(!state.layout_dirty());
    assert!(state.adjust_workspace_split(FocusDirection::Right));
    let goal_ratios = state.workspace_layout().ratios;
    assert_ne!(goal_ratios, LayoutModel::new(TabId::Goal).ratios);

    state.set_workspace_tab(TabId::Project);
    assert_eq!(state.workspace_layout().ratios, project_ratios);
    state.reset_workspace_layout();
    assert!(state.layout_dirty());
    assert_eq!(
        state.workspace_layout().ratios,
        LayoutModel::new(TabId::Project).ratios
    );
}

#[test]
fn restoring_tab_models_preserves_each_tab_and_clears_dirty_state() {
    let mut project = LayoutModel::new(TabId::Project);
    project.set_ratios(ColumnRatios::new(40, 35, 25));
    let mut goal = LayoutModel::new(TabId::Goal);
    goal.set_ratios(ColumnRatios::new(25, 50, 25));
    let mut state = TuiState::default();
    state.restore_workspace_layouts([project.clone(), goal.clone()]);

    assert!(!state.layout_dirty());
    assert_eq!(state.workspace_layout().ratios, project.ratios);
    state.set_workspace_tab(TabId::Goal);
    assert_eq!(state.workspace_layout().ratios, goal.ratios);
    state.set_workspace_tab(TabId::Project);
    assert_eq!(state.workspace_layout().ratios, project.ratios);
}

#[test]
fn bentobox_focus_resize_collapse_persist_across_independent_restore() {
    let mut state = TuiState::default();
    assert!(state.focus_workspace_pane(PaneId::ProjectConversation));
    assert!(state.adjust_workspace_split(FocusDirection::Right));
    let resized = state.workspace_layout().ratios;
    assert_eq!(state.toggle_workspace_pane(PaneId::Resources), Some(true));
    assert!(state.focus_workspace_pane(PaneId::Gantt));
    let checkpoint = state.project_checkpoint();

    let mut restored = TuiState::new(32);
    assert!(restored.restore_project_checkpoint(&checkpoint));
    assert_eq!(restored.workspace_layout().ratios, resized);
    assert!(
        restored
            .workspace_layout()
            .collapsed
            .contains(&PaneId::Resources)
    );
    assert_eq!(restored.workspace_layout().focused, Some(PaneId::Gantt));

    assert_eq!(
        restored.toggle_workspace_pane(PaneId::Resources),
        Some(false)
    );
    restored.reset_workspace_layout();
    assert_eq!(
        restored.workspace_layout().ratios,
        LayoutModel::new(TabId::Project).ratios
    );
    assert!(restored.workspace_layout().collapsed.is_empty());
    assert_eq!(restored.workspace_layout().focused, None);

    let mut reopened = TuiState::new(32);
    assert!(reopened.restore_project_checkpoint(&restored.project_checkpoint()));
    assert_eq!(reopened.workspace_layout(), restored.workspace_layout());
}

#[test]
fn unavailable_pane_toggle_is_rejected_without_layout_mutation() {
    let mut state = TuiState::default();
    let before = state.workspace_layout().clone();
    assert_eq!(state.toggle_workspace_pane(PaneId::Browser), None);
    assert_eq!(state.toggle_workspace_pane(PaneId::Terminal), None);
    assert_eq!(state.workspace_layout(), &before);
}

#[test]
fn narrow_viewport_keeps_the_docked_composer_visible() {
    let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
    let mut state = TuiState::default();
    state.set_input("kept");
    terminal.draw(|frame| state.render(frame)).unwrap();
    let output = rendered(&terminal);
    assert!(output.contains("›"));
    assert!(output.contains("kept"));
}

#[test]
fn headless_master_route_maps_bash_and_steer_to_bounded_commands() {
    use zenpi::protocol::Command;

    match zenpi::headless::master_session_command("!echo hi", None).unwrap() {
        Command::UserShell(request) => assert_eq!(request.input, "!echo hi"),
        other => panic!("expected a user-shell command, got {other:?}"),
    }
    match zenpi::headless::master_session_command("pause the workers", Some("turn-7".into()))
        .unwrap()
    {
        Command::Steer {
            text,
            expected_turn_id,
        } => {
            assert_eq!(text, "pause the workers");
            assert_eq!(expected_turn_id.as_deref(), Some("turn-7"));
        }
        other => panic!("expected a steer command, got {other:?}"),
    }
    assert!(zenpi::headless::master_session_command("   ", None).is_err());
    assert!(zenpi::headless::master_session_command("!  ", None).is_err());
}
