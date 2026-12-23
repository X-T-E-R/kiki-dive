use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend};
use zenpi::{
    core::Agent,
    session::SessionStore,
    slash::{self, RETIRED_COMMANDS},
    synergy::bento::{Direction, PageViewMode, TabId},
    tui::{
        MessageRole, ProjectTabMetadata, SlashDispatchAction, TuiAction, TuiState,
        chrome::ChromeRenameTarget, dispatch_slash_command, navigator::NavigatorMode,
        overlay::InteractionMode,
    },
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn screen_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    let mut rows = vec![String::new()];
    for (index, cell) in buffer.content().iter().enumerate() {
        if index > 0 && index % width == 0 {
            rows.push(String::new());
        }
        rows.last_mut().unwrap().push_str(cell.symbol());
    }
    rows
}

fn rendered_screen(state: &mut TuiState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| state.render(f)).unwrap();
    screen_rows(&terminal).join("\n")
}

#[test]
fn palette_excludes_retired_commands_and_renders_non_dimmed_popover() {
    let mut state = TuiState::default();
    state.set_input("/");
    let choices = state.slash_choices();
    assert!(choices.contains(&"/approval".into()));
    assert!(choices.contains(&"/diff".into()));
    for retired in RETIRED_COMMANDS {
        assert!(!choices.contains(&format!("/{retired}")));
    }
    let text = rendered_screen(&mut state, 120, 30);
    assert!(text.contains("Commands"), "{text}");
    state.handle_key(key(KeyCode::Esc));
    assert!(state.slash_choices().is_empty());
    assert_eq!(state.input(), "/");
}

#[test]
fn conversation_renders_calm_headings_and_rejects_retired_persona() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let _agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let mut state = TuiState::default();
    assert_eq!(
        slash::parse("/personas ENFP"),
        Err(slash::SlashError::RetiredCommand("personas"))
    );
    assert_eq!(
        slash::parse("/persona nope"),
        Err(slash::SlashError::RetiredCommand("persona"))
    );
    state.push_message(MessageRole::User, "hello");
    state.push_message(MessageRole::Assistant, "world");
    let text = rendered_screen(&mut state, 120, 30);
    assert!(text.contains("You"), "{text}");
    assert!(text.contains("Agent"), "{text}");
    assert!(text.contains("hello"), "{text}");
    assert!(text.contains("world"), "{text}");
    assert!(!text.contains("you:"));
    assert!(!text.contains("zenpi:"));
}

#[test]
fn project_commands_create_select_and_close_tabs() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    state.push_message(MessageRole::User, "api-only");
    assert!(state.select_project_tab(0));
    assert!(state.select_project_tab(1));
    assert_eq!(state.active_project(), "api");
    assert!(state.messages().any(|m| m.text == "api-only"));
    assert!(state.close_project_tab("api"));
    assert_eq!(state.project_tabs(), &["default"]);
}

#[test]
fn project_select_binds_real_agent_session_and_workspace() {
    use std::path::Path;

    let dir = tempfile::tempdir().unwrap();
    let default_path = dir.path().join("default.jsonl");
    let api_path = dir.path().join("api.jsonl");
    let default = SessionStore::open(&default_path).unwrap();
    SessionStore::open(&api_path).unwrap();
    let mut agent = Agent::with_echo(default);
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    state.set_project_metadata(
        "api",
        ProjectTabMetadata {
            display_name: None,
            approval_mode: Default::default(),
            style: None,
            source: None,
            cwd: dir.path().display().to_string(),
            session_path: Some(api_path.display().to_string()),
        },
    );
    let action = dispatch_slash_command(
        slash::SlashCommand::Project {
            action: slash::ProjectAction::Select { name: "api".into() },
        },
        &mut state,
        Some(&mut agent),
    );
    assert!(matches!(action, SlashDispatchAction::Continue));
    assert_eq!(agent.session().path(), Path::new(&api_path));
    assert_eq!(
        agent.attachment_workspace_root(),
        Some(dir.path().canonicalize().unwrap().as_path())
    );
}

#[test]
fn closing_active_project_rebinds_agent_to_remaining_project() {
    let dir = tempfile::tempdir().unwrap();
    let default_path = dir.path().join("default.jsonl");
    let api_path = dir.path().join("api.jsonl");
    let default = SessionStore::open(&default_path).unwrap();
    SessionStore::open(&api_path).unwrap();
    let mut agent = Agent::with_echo(default);
    let mut state = TuiState::default();
    state.set_project_metadata(
        "default",
        ProjectTabMetadata {
            display_name: None,
            approval_mode: Default::default(),
            style: None,
            source: None,
            cwd: dir.path().display().to_string(),
            session_path: Some(default_path.display().to_string()),
        },
    );
    assert!(state.open_project_tab("api"));
    state.set_project_metadata(
        "api",
        ProjectTabMetadata {
            display_name: None,
            approval_mode: Default::default(),
            style: None,
            source: None,
            cwd: dir.path().display().to_string(),
            session_path: Some(api_path.display().to_string()),
        },
    );
    assert!(state.select_project_tab(1));
    let action = dispatch_slash_command(
        slash::SlashCommand::Project {
            action: slash::ProjectAction::Close { name: "api".into() },
        },
        &mut state,
        Some(&mut agent),
    );
    assert!(matches!(action, SlashDispatchAction::Continue));
    assert_eq!(state.active_project(), "default");
    assert_eq!(agent.session().path(), default_path.as_path());
}

#[test]
fn project_tab_state_isolated_from_feature_tab_selector() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    state.set_workspace_tab(TabId::Goal);
    assert_eq!(state.active_project(), "api");
    assert_eq!(state.workspace_tab(), TabId::Goal);
    assert!(state.select_project_tab(0));
    assert_eq!(state.active_project(), "default");
    assert_eq!(state.workspace_tab(), TabId::Project);
}

#[test]
fn closing_project_before_active_keeps_active_identity() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    assert!(state.open_project_tab("web"));
    assert!(state.select_project_tab(2));
    assert!(state.close_project_tab("default"));
    assert_eq!(state.active_project(), "web");
    assert_eq!(state.project_tabs(), &["api", "web"]);
}

#[test]
fn closing_project_removes_its_runtime_metadata_projection() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    state.set_active_project_metadata(ProjectTabMetadata {
        display_name: None,
        approval_mode: Default::default(),
        style: None,
        source: None,
        cwd: "/work/api".into(),
        session_path: Some("/sessions/api.jsonl".into()),
    });
    assert!(state.close_project_tab("api"));
    assert!(state.project_metadata("api").is_none());
    assert!(state.project_index("api").is_none());
}

#[test]
fn project_checkpoint_round_trips_clamps_active_index_and_excludes_transcript() {
    let mut state = TuiState::default();
    state.push_message(MessageRole::User, "default message");
    assert!(state.open_project_tab("api"));
    state.push_message(MessageRole::Assistant, "api message");
    state.set_active_project_metadata(ProjectTabMetadata {
        display_name: None,
        approval_mode: Default::default(),
        style: None,
        source: None,
        cwd: "/work/api".into(),
        session_path: Some("/work/api/session.jsonl".into()),
    });
    state.set_project_session_cursor("api", "session-api", 42);
    let mut checkpoint = state.project_checkpoint();
    checkpoint["active"] = serde_json::json!(99);

    let mut restored = TuiState::default();
    assert!(restored.restore_project_checkpoint(&checkpoint));
    assert_eq!(restored.project_tabs(), &["default", "api"]);
    assert_eq!(restored.active_project(), "api");
    // ZE-309: the session journal owns the transcript; the checkpoint does not.
    assert_eq!(restored.message_count(), 0);
    assert_eq!(restored.project_metadata("api").unwrap().cwd, "/work/api");
    assert_eq!(
        restored.project_session_cursor("api"),
        Some(("session-api", 42))
    );
    assert!(
        checkpoint["project_state"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item.get("messages").is_none())
    );
    assert!(!checkpoint.to_string().contains("api message"));
}

#[test]
fn project_view_reports_identity_and_empty_new_project_context() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("api"));
    state.set_active_project_metadata(ProjectTabMetadata {
        display_name: None,
        approval_mode: Default::default(),
        style: None,
        source: None,
        cwd: "/work/api".into(),
        session_path: Some("/work/api/session.jsonl".into()),
    });
    assert_eq!(state.active_project(), "api");
    assert_eq!(state.project_metadata("api").unwrap().cwd, "/work/api");
    assert_eq!(state.workspace_tab(), TabId::Project);

    assert!(state.open_project_tab("docs"));
    let metadata = state.project_metadata("docs").unwrap();
    assert!(metadata.cwd.is_empty());
    assert!(metadata.session_path.is_none());
    assert!(state.select_project_tab(0));
    assert_eq!(state.project_metadata("default").unwrap().cwd, "");
}

#[test]
fn worker_concurrency_tracks_and_clamps_active_subtab() {
    let mut state = TuiState::default();
    assert_eq!(state.worker_concurrency(), 1);
    assert!(state.subtab_concurrency(0, 3));
    assert_eq!(state.worker_concurrency(), 4);
    assert!(state.set_subtab_concurrency(0, 999));
    assert_eq!(state.worker_concurrency(), 64);
    assert!(state.set_subtab_concurrency(0, 0));
    assert_eq!(state.worker_concurrency(), 1);
}

#[cfg(unix)]
#[test]
fn pty_shell_pane_forwards_keys_and_ctrl_c_without_touching_composer_draft() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = TuiState::default();
    state.set_input("draft stays");
    state.open_auxiliary_split(Direction::Right);
    state.pty_shell = Some(zenpi::pty_shell::PtyShell::spawn(dir.path().to_path_buf()).unwrap());
    assert!(state.has_shell());
    assert!(state.shell.bento.freeform.set_focus("pty_shell").is_ok());

    let action = state.handle_key(key(KeyCode::Char('x')));
    assert!(matches!(action, TuiAction::Redraw));
    assert_eq!(
        state.input(),
        "draft stays",
        "PTY keystroke must not mutate the composer draft"
    );
    let _ = state.handle_event(Event::Paste("echo hi\n".into()));
    assert_eq!(state.input(), "draft stays");

    // First Ctrl-C inside focused PTY forwards SIGINT to the shell rather than quitting/killing.
    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        TuiAction::Redraw
    );
    assert_eq!(state.input(), "draft stays");
}

#[test]
fn a_key_sweep_leaves_drafts_alone_in_contextual_modes_and_overlays() {
    let mut ordinary = Vec::new();
    for ch in "abcdefghijklmnopqrstuvwxyz0123456789 /?-_.,;:'\"!@#$%^&*()[]{}<>|\\`~+=".chars() {
        ordinary.push(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    for code in [
        KeyCode::Enter,
        KeyCode::Backspace,
        KeyCode::Delete,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Tab,
        KeyCode::BackTab,
    ] {
        ordinary.push(KeyEvent::new(code, KeyModifiers::NONE));
    }

    let mut leaks = Vec::new();
    for mode_name in ["navigate", "resize", "copy", "dashboard", "navigator"] {
        for event in &ordinary {
            let mut state = TuiState::default();
            state.set_input("discussion draft");
            let cursor = state.cursor();
            match mode_name {
                "navigate" => {
                    state.interaction_mode = InteractionMode::Navigate {
                        update_ready: false,
                    }
                }
                "resize" => state.interaction_mode = InteractionMode::Resize,
                "copy" => {
                    state.interaction_mode = InteractionMode::Copy {
                        search: None,
                        matches: None,
                    }
                }
                "dashboard" => state.shell.switch_mode(PageViewMode::Dashboard),
                "navigator" => state.open_navigator(NavigatorMode::All),
                _ => unreachable!(),
            }
            let _ = state.handle_key(*event);
            if state.input() != "discussion draft" || state.cursor() != cursor {
                leaks.push(format!(
                    "{mode_name} {event:?} -> draft={:?} cursor={} (was {cursor})",
                    state.input(),
                    state.cursor()
                ));
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "{} keys leaked into composer draft from contextual mode:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
}

#[test]
fn busy_thinking_indicator_appears_and_clears_without_permanent_footer() {
    let mut state = TuiState::default();
    let idle = rendered_screen(&mut state, 140, 32);
    assert!(!idle.contains("thinking"), "idle shows no busy indicator");
    assert!(
        state.hits.mode_bar_area.is_none(),
        "default normal mode must have zero permanent bottom footer"
    );

    state.set_busy(true);
    let busy = rendered_screen(&mut state, 140, 32);
    assert!(busy.contains("thinking"), "{busy}");
    assert!(busy.contains("Ctrl-C"), "{busy}");

    state.tick();
    assert!(state.is_busy());
    state.set_busy(false);
    let after = rendered_screen(&mut state, 140, 32);
    assert!(!after.contains("thinking"));
}

#[test]
fn chrome_inline_rename_rejects_duplicates_and_commits_cleanly() {
    let mut state = TuiState::default();
    assert!(state.open_project_tab("alpha"));
    assert!(state.open_project_tab("beta"));
    let _ = rendered_screen(&mut state, 140, 30);

    assert!(
        state
            .shell
            .chrome
            .start_rename(ChromeRenameTarget::Workspace(2))
    );
    for _ in 0..16 {
        let _ = state.handle_key(key(KeyCode::Backspace));
    }
    for ch in "alpha".chars() {
        let _ = state.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = state.handle_key(key(KeyCode::Enter));
    assert!(
        state.shell.chrome.rename.is_some(),
        "duplicate workspace name must keep inline rename open"
    );
    let screen = rendered_screen(&mut state, 140, 30);
    assert!(screen.contains("Duplicate name"), "{screen}");

    for _ in 0..16 {
        let _ = state.handle_key(key(KeyCode::Backspace));
    }
    for ch in "gamma".chars() {
        let _ = state.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = state.handle_key(key(KeyCode::Enter));
    assert!(state.shell.chrome.rename.is_none());
    assert!(
        (0..state.project_tab_count()).any(|i| state.project_label(i) == "gamma"),
        "committed rename must update workspace label"
    );
}

#[test]
fn mouse_divider_drag_in_multi_pane_freeform_preserves_draft() {
    let mut state = TuiState::default();
    state.set_input("draft");
    state.open_auxiliary_split(Direction::Right);
    let mut terminal = Terminal::new(TestBackend::new(140, 36)).unwrap();
    terminal.draw(|f| state.render(f)).unwrap();
    assert_eq!(state.shell.bento.live_slot_ids().len(), 2);
    let _ = state.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 70,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: 82,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 82,
        row: 12,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.input(), "draft");
}
