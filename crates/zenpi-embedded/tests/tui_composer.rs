use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use zenpi::tui::{
    MAX_MESSAGE_BYTES, TuiAction, TuiState, composer::LARGE_PASTE_CHARS, navigator::NavigatorMode,
};

fn key(s: &mut TuiState, code: KeyCode, modifiers: KeyModifiers) -> TuiAction {
    s.handle_key(KeyEvent::new(code, modifiers))
}
fn ctrl(s: &mut TuiState, c: char) -> TuiAction {
    key(s, KeyCode::Char(c), KeyModifiers::CONTROL)
}
fn seed(s: &mut TuiState, text: &str) {
    s.set_input(text);
    assert!(matches!(
        key(s, KeyCode::Enter, KeyModifiers::NONE),
        TuiAction::Submit(_)
    ));
}
fn composer_screen(s: &mut TuiState, width: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 40)).unwrap();
    terminal.draw(|frame| s.render(frame)).unwrap();
    (0..40)
        .map(|y| {
            (0..width)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn pairing_shortcut_is_explicit_preserves_draft_and_cannot_escape_modal() {
    let mut state = TuiState::default();
    state.set_input("unsent pairing draft");
    key(&mut state, KeyCode::Left, KeyModifiers::NONE);
    let cursor = state.cursor();
    assert_eq!(
        key(&mut state, KeyCode::F(3), KeyModifiers::NONE),
        TuiAction::OpenPairing
    );
    assert_eq!(state.input(), "unsent pairing draft");
    assert_eq!(state.cursor(), cursor);
    assert_ne!(
        key(&mut state, KeyCode::F(3), KeyModifiers::CONTROL),
        TuiAction::OpenPairing
    );
    let release = KeyEvent {
        kind: KeyEventKind::Release,
        ..KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)
    };
    assert_ne!(
        state.handle_event(Event::Key(release)),
        TuiAction::OpenPairing
    );
    state.open_navigator(NavigatorMode::Directory);
    assert_ne!(
        key(&mut state, KeyCode::F(3), KeyModifiers::NONE),
        TuiAction::OpenPairing
    );
    key(&mut state, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        state.handle_event(Event::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE))),
        TuiAction::OpenPairing
    );
    assert_eq!(state.input(), "unsent pairing draft");
}

#[test]
fn grapheme_cursor_and_deletion_keep_combining_emoji_and_flags_whole() {
    let mut s = TuiState::default();
    s.set_input("a👨‍👩‍👧‍👦e\u{301}🇯🇵z");
    key(&mut s, KeyCode::Left, KeyModifiers::NONE);
    key(&mut s, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(s.input(), "a👨‍👩‍👧‍👦e\u{301}z");
    key(&mut s, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(s.input(), "a👨‍👩‍👧‍👦z");
    key(&mut s, KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(s.cursor(), 1);
    key(&mut s, KeyCode::Delete, KeyModifiers::NONE);
    assert_eq!(s.input(), "az");
}

#[test]
fn multiline_word_and_line_commands_keep_wide_columns() {
    let mut s = TuiState::default();
    s.set_input("alpha 世界 beta\n中ab\n12345");
    ctrl(&mut s, 'a');
    assert_eq!(s.cursor(), "alpha 世界 beta\n中ab\n".len());
    key(&mut s, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(s.cursor(), "alpha 世界 beta\n".len());
    ctrl(&mut s, 'e');
    key(&mut s, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(&s.input()[..s.cursor()], "alph");
    key(&mut s, KeyCode::Right, KeyModifiers::CONTROL);
    assert_eq!(&s.input()[..s.cursor()], "alpha ");
    key(&mut s, KeyCode::Delete, KeyModifiers::CONTROL);
    assert!(s.input().starts_with("alpha beta"));
    ctrl(&mut s, 'k');
    assert!(s.input().starts_with("alpha \n"));
}

#[test]
fn history_navigation_restores_original_draft_and_cursor() {
    let mut s = TuiState::default();
    seed(&mut s, "first");
    seed(&mut s, "second");
    s.set_input("unsent 世界 draft");
    key(&mut s, KeyCode::Left, KeyModifiers::NONE);
    let cursor = s.cursor();
    ctrl(&mut s, 'p');
    assert_eq!(s.input(), "second");
    key(&mut s, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(s.input(), "first");
    key(&mut s, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(s.input(), "second");
    ctrl(&mut s, 'n');
    assert_eq!(s.input(), "unsent 世界 draft");
    assert_eq!(s.cursor(), cursor);
    ctrl(&mut s, 'p');
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.input(), "unsent 世界 draft");
}

#[test]
fn search_accept_never_submits_and_cancel_restores_persisted_draft() {
    let mut s = TuiState::default();
    seed(&mut s, "alpha old");
    seed(&mut s, "beta");
    seed(&mut s, "alpha new");
    s.set_input("saved draft");
    ctrl(&mut s, 'r');
    s.handle_event(Event::Paste("alpha".into()));
    assert_eq!(s.input(), "alpha new");
    ctrl(&mut s, 'r');
    assert_eq!(s.input(), "alpha old");
    let checkpoint = s.project_checkpoint();
    let mut restored = TuiState::default();
    assert!(restored.restore_project_checkpoint(&checkpoint));
    assert_eq!(restored.input(), "saved draft");
    assert!(matches!(
        key(&mut s, KeyCode::Enter, KeyModifiers::NONE),
        TuiAction::Redraw
    ));
    assert_eq!(s.input(), "alpha old");
    assert!(matches!(
        key(&mut s, KeyCode::Enter, KeyModifiers::NONE),
        TuiAction::Submit(_)
    ));
    s.set_input("keep me");
    ctrl(&mut s, 'r');
    s.handle_event(Event::Paste("missing value".into()));
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.input(), "keep me");
}

#[test]
fn history_preview_cannot_leak_across_projects() {
    let mut s = TuiState::default();
    seed(&mut s, "first project secret");
    s.set_input("original draft");
    ctrl(&mut s, 'r');
    assert_eq!(s.input(), "first project secret");
    s.open_project_tab("second");
    ctrl(&mut s, 'p');
    assert_eq!(s.input(), "");
    s.select_project_tab(0);
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.input(), "original draft");
}

#[test]
fn paste_is_literal_and_limit_failure_is_atomic() {
    let mut s = TuiState::default();
    assert!(matches!(
        s.handle_event(Event::Paste("/exit\r\n!touch forbidden\u{1b}[A".into())),
        TuiAction::Redraw | TuiAction::None
    ));
    assert_eq!(s.input(), "/exit\n!touch forbidden?[A");
    assert!(s.slash_choices().is_empty());
    s.set_input("draft");
    s.handle_event(Event::Paste("界".repeat(MAX_MESSAGE_BYTES)));
    assert_eq!(s.input(), "draft");
    assert!(s.status().contains("draft unchanged"));
    s.set_input("a".repeat(MAX_MESSAGE_BYTES - 1));
    s.handle_event(Event::Paste("界".into()));
    assert_eq!(s.input().len(), MAX_MESSAGE_BYTES - 1);
}

#[test]
fn escape_keeps_draft_and_key_release_never_types_or_submits() {
    let mut s = TuiState::default();
    s.set_input("keep this");
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.input(), "keep this");
    let mut event = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    event.kind = KeyEventKind::Release;
    assert!(matches!(s.handle_key(event), TuiAction::None));
    assert_eq!(s.input(), "keep this");
    ctrl(&mut s, 'j');
    assert_eq!(s.input(), "keep this\n");
}

#[test]
fn scheduled_fifo_edit_cancel_and_revision_use_actual_project_bound_entries() {
    use zenpi::tui::TuiPendingInputs;
    let mut s = TuiState::default();
    let first_project = s.active_project().to_owned();
    let mut queue = TuiPendingInputs::default();
    queue.admit_prompt("original text".into(), &mut s);
    let entry = s.project_checkpoint()["scheduled_inputs"][0].clone();
    let id = entry["id"].as_str().unwrap();
    assert!(!entry["interrupted"].as_bool().unwrap());
    queue.scheduled_command(&mut s, &format!("/scheduled edit {id} 0   changed\ntext\n"));
    let entry = s.project_checkpoint()["scheduled_inputs"][0].clone();
    assert_eq!(entry["text"], "  changed\ntext\n");
    assert_eq!(entry["revision"], 1);
    let stale = format!("/scheduled edit {id} 0 wrong");
    queue.scheduled_command(&mut s, &stale);
    assert_eq!(s.input(), stale);
    assert_eq!(s.project_checkpoint()["scheduled_inputs"][0], entry);
    s.open_project_tab("other");
    queue.scheduled_command(&mut s, &format!("/scheduled cancel {id}"));
    assert_eq!(s.project_checkpoint()["scheduled_inputs"][0], entry);
    s.select_project_tab(s.project_index(&first_project).unwrap());
    queue.scheduled_command(&mut s, &format!("/scheduled cancel {id}"));
    assert!(
        s.project_checkpoint()["scheduled_inputs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    queue.scheduled_command(&mut s, &format!("/scheduled edit {id} 1 too late"));
    assert!(s.input().ends_with("too late"));
}

#[test]
fn scheduled_restart_is_explicitly_unconfirmed_and_never_automatically_readmitted() {
    use zenpi::tui::TuiPendingInputs;
    let mut s = TuiState::default();
    let mut queue = TuiPendingInputs::default();
    queue.admit_prompt("retained future work".into(), &mut s);
    let checkpoint = s.project_checkpoint();
    let id = checkpoint["scheduled_inputs"][0]["id"].as_str().unwrap();
    let mut restored = TuiState::default();
    assert!(restored.restore_project_checkpoint(&checkpoint));
    assert_eq!(
        restored.project_checkpoint()["scheduled_inputs"][0]["interrupted"],
        true
    );
    let mut new_queue = TuiPendingInputs::default();
    new_queue.scheduled_command(&mut restored, "/scheduled list");
    assert!(
        restored
            .messages()
            .any(|message| message.text.contains("execution unconfirmed"))
    );
    new_queue.scheduled_command(&mut restored, &format!("/scheduled retry {id}"));
    let rows = restored.project_checkpoint()["scheduled_inputs"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["text"], "retained future work");
    assert_eq!(rows[0]["interrupted"], false);
    assert_ne!(rows[0]["id"], id);
}

#[test]
fn actual_owner_receipts_drive_queue_menu_and_lossless_edits() {
    use std::sync::{Arc, Mutex};
    use zenpi::{
        core::Agent, input_queue::InputKind, protocol::InputQueueAction as Action,
        session::SessionStore, tui::TuiInputControls,
    };
    let temp = tempfile::tempdir().unwrap();
    let session =
        SessionStore::open_in_workspace(temp.path().join("inputs.jsonl"), temp.path()).unwrap();
    let owner = Arc::new(Mutex::new(Agent::with_echo(session)));
    let mut state = TuiState::default();
    let mut controls = TuiInputControls::default();
    controls.submit(
        &mut state,
        &owner,
        Action::Enqueue {
            input_id: "real-input".into(),
            kind: InputKind::FollowUp,
            text: "  original\n".into(),
        },
        "/input follow-up real-input   original\n".into(),
    );
    assert!(
        state
            .messages()
            .any(|message| message.text.contains("Input owner confirmed")
                && message.text.contains("real-input"))
    );
    let command = "/input edit real-input 0   edited\r\n";
    let action = zenpi::slash::input_queue_control(command).unwrap().unwrap();
    controls.submit(&mut state, &owner, action, command.into());
    let before = std::fs::read(owner.lock().unwrap().session().path()).unwrap();
    controls.submit(
        &mut state,
        &owner,
        Action::Edit {
            input_id: "real-input".into(),
            expected_revision: 0,
            text: "stale".into(),
        },
        "invalid revision".into(),
    );
    assert_eq!(
        std::fs::read(owner.lock().unwrap().session().path()).unwrap(),
        before
    );
    controls.submit(
        &mut state,
        &owner,
        Action::Cancel {
            input_id: "real-input".into(),
        },
        "/input cancel real-input".into(),
    );
}

#[test]
fn text_only_input_owner_rejects_commands_without_catalog_and_restores_original_draft() {
    use std::sync::{Arc, Mutex};
    use zenpi::{
        core::Agent, input_queue::InputKind, protocol::InputQueueAction, session::SessionStore,
        tui::TuiInputControls,
    };
    let temp = tempfile::tempdir().unwrap();
    let owner = Arc::new(Mutex::new(Agent::with_echo(
        SessionStore::open_in_workspace(temp.path().join("inputs.jsonl"), temp.path()).unwrap(),
    )));
    let mut state = TuiState::default();
    let mut controls = TuiInputControls::default();
    let before = std::fs::read(owner.lock().unwrap().session().path()).unwrap();
    for text in [
        "/skill:research",
        " /review literal",
        "\u{85}/unknown",
        "/help",
        "!command",
    ] {
        for action in [
            InputQueueAction::Enqueue {
                input_id: "refused".into(),
                kind: InputKind::Steer,
                text: text.into(),
            },
            InputQueueAction::Edit {
                input_id: "refused".into(),
                expected_revision: 0,
                text: text.into(),
            },
        ] {
            let original = format!("/input steer refused {text}");
            state.set_input(original.clone());
            let displayed = state.input().to_owned();
            controls.submit(&mut state, &owner, action, original.clone());
            assert_eq!(state.input(), displayed);
            assert_eq!(
                std::fs::read(owner.lock().unwrap().session().path()).unwrap(),
                before
            );
        }
    }
}

#[test]
fn text_only_input_owner_never_silently_loses_file_attachments() {
    use std::sync::{Arc, Mutex};
    use zenpi::{
        core::Agent, input_queue::InputKind, protocol::InputQueueAction, session::SessionStore,
        tui::TuiInputControls,
    };
    let temp = tempfile::tempdir().unwrap();
    let session =
        SessionStore::open_in_workspace(temp.path().join("inputs.jsonl"), temp.path()).unwrap();
    let owner = Arc::new(Mutex::new(Agent::with_echo(session)));
    let before = std::fs::read(owner.lock().unwrap().session().path()).unwrap();
    let mut state = TuiState::default();
    let mut controls = TuiInputControls::default();
    let original = "/input steer files inspect @file.txt";
    controls.submit(
        &mut state,
        &owner,
        InputQueueAction::Enqueue {
            input_id: "files".into(),
            kind: InputKind::Steer,
            text: "inspect @file.txt".into(),
        },
        original.into(),
    );
    assert_eq!(state.input(), original);
    assert_eq!(
        std::fs::read(owner.lock().unwrap().session().path()).unwrap(),
        before
    );
    assert!(
        state
            .messages()
            .any(|message| message.text.contains("text-only"))
    );
}

#[test]
fn legacy_checkpoint_cursor_inside_combined_glyph_is_normalized() {
    let mut state = TuiState::default();
    state.set_input("a👨‍👩‍👧‍👦z");
    let mut checkpoint = state.project_checkpoint();
    checkpoint["project_state"][0]["draft"]["cursor"] = serde_json::json!(5);
    let mut restored = TuiState::default();
    assert!(restored.restore_project_checkpoint(&checkpoint));
    assert_eq!(restored.cursor(), 1);
    key(&mut restored, KeyCode::Delete, KeyModifiers::NONE);
    assert_eq!(restored.input(), "az");
}

#[test]
fn maximum_size_single_word_navigation_is_bounded_and_complete() {
    let mut state = TuiState::default();
    state.set_input("a".repeat(MAX_MESSAGE_BYTES));
    key(&mut state, KeyCode::Left, KeyModifiers::CONTROL);
    assert_eq!(state.cursor(), 0);
    key(&mut state, KeyCode::Right, KeyModifiers::CONTROL);
    assert_eq!(state.cursor(), MAX_MESSAGE_BYTES);
}

#[test]
fn interrupted_and_live_scheduled_jobs_share_one_byte_budget() {
    use zenpi::tui::TuiPendingInputs;
    const CAP: usize = 256 * 1024;
    let mut state = TuiState::default();
    let mut queue = TuiPendingInputs::default();
    queue.admit_prompt("r".repeat(CAP - 8), &mut state);
    let mut restored = TuiState::default();
    assert!(restored.restore_project_checkpoint(&state.project_checkpoint()));
    let mut live = TuiPendingInputs::default();
    live.admit_prompt("live".into(), &mut restored);
    let before = restored.project_checkpoint()["scheduled_inputs"].clone();
    assert_eq!(before.as_array().unwrap().len(), 2);
    let id = before[1]["id"].as_str().unwrap();
    live.admit_prompt("too large".into(), &mut restored);
    assert_eq!(restored.project_checkpoint()["scheduled_inputs"], before);
    let edit = format!("/scheduled edit {id} 0 oversized");
    live.scheduled_command(&mut restored, &edit);
    assert_eq!(restored.project_checkpoint()["scheduled_inputs"], before);
    assert_eq!(restored.input(), edit);
    live.scheduled_command(&mut restored, &format!("/scheduled edit {id} 0 12345678"));
    let full = restored.project_checkpoint()["scheduled_inputs"].clone();
    assert_eq!(full[1]["revision"], 1);
    let mut reopened = TuiState::default();
    assert!(reopened.restore_project_checkpoint(&restored.project_checkpoint()));
    let retained = reopened.project_checkpoint()["scheduled_inputs"].clone();
    assert_eq!(retained.as_array().unwrap().len(), 2);
    assert_eq!(retained[0]["text"], full[0]["text"]);
    assert_eq!(retained[1]["text"], full[1]["text"]);
}

#[test]
fn large_paste_threshold_and_atomic_identity_keep_full_payload() {
    let mut s = TuiState::default();
    s.handle_event(Event::Paste("a".repeat(LARGE_PASTE_CHARS - 1)));
    assert!(s.composer.folds().is_empty());
    s.set_input("");
    let first = "界".repeat(LARGE_PASTE_CHARS + 1);
    s.handle_event(Event::Paste(first.clone()));
    assert_eq!(s.composer.folds().len(), 1);
    assert_eq!(s.composer.folds()[0].char_count, LARGE_PASTE_CHARS + 1);
    assert_eq!(s.composer.folds()[0].end_byte, first.len());
    assert_eq!(s.input(), first);
    s.handle_event(Event::Paste("b".repeat(LARGE_PASTE_CHARS + 1)));
    let second_id = s.composer.folds()[1].id;
    key(&mut s, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(s.input(), first);
    s.handle_event(Event::Paste("c".repeat(LARGE_PASTE_CHARS + 1)));
    assert!(s.composer.folds()[1].id > second_id);
    let whole = s.input().to_owned();
    assert!(
        matches!(key(&mut s, KeyCode::Enter, KeyModifiers::NONE), TuiAction::Submit(text) if text == whole)
    );
}

#[test]
fn folded_projection_resize_and_visible_line_navigation_never_enter_hidden_lines() {
    let mut s = TuiState::default();
    s.set_input("head\n");
    let payload = "HIDDEN_LINE\n".repeat(100);
    s.handle_event(Event::Paste(payload.clone()));
    s.handle_event(Event::Paste("tail".into()));
    for width in [140, 32, 1, 140] {
        let screen = composer_screen(&mut s, width);
        if width == 140 {
            assert!(
                screen.contains("[Pasted #1 · 1200 chars, 100L]"),
                "{screen}"
            );
        }
        assert!(!screen.contains("HIDDEN_LINE"));
        assert_eq!(s.input(), format!("head\n{payload}tail"));
    }
    key(&mut s, KeyCode::Home, KeyModifiers::NONE);
    assert_eq!(s.cursor(), 5);
    key(&mut s, KeyCode::Right, KeyModifiers::NONE);
    assert_eq!(s.cursor(), 5 + payload.len());
    key(&mut s, KeyCode::Left, KeyModifiers::NONE);
    assert_eq!(s.cursor(), 5);
    ctrl(&mut s, 'k');
    assert_eq!(s.input(), "head\n");
    assert!(s.composer.folds().is_empty());
}

#[test]
fn normalized_paste_batches_fold_but_normal_keys_never_do() {
    let mut s = TuiState::default();
    s.handle_event(Event::Paste("x\r\n".repeat(250)));
    assert_eq!(s.input(), "x\n".repeat(250));
    assert_eq!(s.composer.folds()[0].char_count, 500);
    s.set_input("");
    for _ in 0..500 {
        key(&mut s, KeyCode::Char('x'), KeyModifiers::NONE);
    }
    assert!(s.composer.folds().is_empty());
}

#[test]
fn kill_yank_is_single_nonempty_buffer_and_plain_deletion_does_not_replace_it() {
    let mut s = TuiState::default();
    s.set_input("alpha beta");
    ctrl(&mut s, 'w');
    assert_eq!(s.input(), "alpha ");
    ctrl(&mut s, 'y');
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "alpha betabeta");
    s.set_input("fresh word");
    key(&mut s, KeyCode::Backspace, KeyModifiers::CONTROL);
    s.set_input("x");
    key(&mut s, KeyCode::Backspace, KeyModifiers::NONE);
    ctrl(&mut s, 'u'); // Empty kill must keep "word".
    key(&mut s, KeyCode::Delete, KeyModifiers::NONE);
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "word");
    s.set_input("left right end");
    key(&mut s, KeyCode::Home, KeyModifiers::CONTROL);
    key(&mut s, KeyCode::Delete, KeyModifiers::CONTROL);
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "left right end");
    assert_eq!(s.cursor(), 5);
}

#[test]
fn ctrl_u_and_k_use_logical_lines_and_newlines_even_when_soft_wrapped() {
    let mut s = TuiState::default();
    s.set_input("first\nbeta");
    ctrl(&mut s, 'a');
    key(&mut s, KeyCode::Right, KeyModifiers::NONE);
    ctrl(&mut s, 'u');
    assert_eq!(s.input(), "first\neta");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "first\nbeta");
    key(&mut s, KeyCode::Home, KeyModifiers::CONTROL);
    ctrl(&mut s, 'e');
    ctrl(&mut s, 'k');
    assert_eq!(s.input(), "firstbeta");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "first\nbeta");
    s.set_input(format!("first\n{}", "界".repeat(100)));
    composer_screen(&mut s, 20);
    ctrl(&mut s, 'u');
    assert_eq!(s.input(), "first\n");
}

#[test]
fn yank_buffer_survives_submission_slash_history_but_is_project_local_and_ephemeral() {
    let mut s = TuiState::default();
    s.set_input("project A kill");
    ctrl(&mut s, 'u');
    seed(&mut s, "other prompt");
    seed(&mut s, "/status");
    s.set_input("draft");
    ctrl(&mut s, 'r');
    ctrl(&mut s, 'y'); // Search owns focus; this is not a composer yank.
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(s.input(), "draft");
    s.set_input("");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "project A kill");
    s.open_project_tab("B");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "");
    s.set_input("project B kill");
    ctrl(&mut s, 'u');
    s.select_project_tab(0);
    s.set_input("");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "project A kill");
    let checkpoint = s.project_checkpoint();
    assert!(!checkpoint.to_string().contains("kill_buffer"));
    let mut restarted = TuiState::default();
    assert!(restarted.restore_project_checkpoint(&checkpoint));
    ctrl(&mut restarted, 'y');
    assert_eq!(restarted.input(), "project A kill");
    s.close_project_tab("B");
    s.open_project_tab("B");
    ctrl(&mut s, 'y');
    assert_eq!(s.input(), "");
}

#[test]
fn external_edit_changes_are_plain_exact_and_keep_kill_buffer() {
    let mut s = TuiState::default();
    s.set_input("kill");
    ctrl(&mut s, 'u');
    s.handle_event(Event::Paste("界".repeat(500)));
    let token = s.begin_external_edit().unwrap();
    assert!(s.begin_external_edit().is_err());
    assert!(
        s.finish_external_edit(token, Ok("/exit\n!touch never-run  \n".into()))
            .unwrap()
    );
    assert_eq!(s.input(), "/exit\n!touch never-run  \n");
    assert!(s.composer.folds().is_empty());
    ctrl(&mut s, 'y');
    assert!(s.input().ends_with("\nkill"));
}

#[test]
fn external_edit_noop_cancel_empty_and_capacity_failure_are_atomic() {
    let mut s = TuiState::default();
    s.handle_event(Event::Paste("x".repeat(500)));
    key(&mut s, KeyCode::Left, KeyModifiers::NONE);
    let before_input = s.input().to_owned();
    let before_cursor = s.cursor();
    let token = s.begin_external_edit().unwrap();
    assert!(
        !s.finish_external_edit(token.clone(), Ok("x".repeat(500)))
            .unwrap()
    );
    assert_eq!(
        (s.input(), s.cursor()),
        (before_input.as_str(), before_cursor)
    );
    assert!(
        s.finish_external_edit(token, Ok("stale duplicate".into()))
            .is_err()
    );
    for outcome in [
        Err("cancelled".into()),
        Ok("x".repeat(MAX_MESSAGE_BYTES + 1)),
    ] {
        let token = s.begin_external_edit().unwrap();
        assert!(s.finish_external_edit(token, outcome).is_err());
        assert_eq!(s.input(), before_input);
    }
    let token = s.begin_external_edit().unwrap();
    assert!(s.finish_external_edit(token, Ok(String::new())).unwrap());
    assert_eq!(s.input(), "");
}

#[test]
fn external_edit_revision_rejects_new_text_and_project_switch() {
    let mut s = TuiState::default();
    s.set_input("initial");
    let token = s.begin_external_edit().unwrap();
    s.set_input("newer draft");
    assert!(
        s.finish_external_edit(token, Ok("old external result".into()))
            .is_err()
    );
    assert_eq!(s.input(), "newer draft");

    s.open_project_tab("other");
    s.select_project_tab(0);
    let token = s.begin_external_edit().unwrap();
    s.select_project_tab(1);
    assert!(
        s.finish_external_edit(token, Ok("wrong project".into()))
            .is_err()
    );
    assert_eq!(s.input(), "");
}

#[test]
fn external_edit_owner_revision_survives_unrelated_background_projection() {
    let mut s = TuiState::default();
    s.open_project_tab("background");
    s.select_project_tab(0);
    s.set_input("original");
    s.set_project_session_cursor(s.active_project().to_owned(), "session", 1);
    let token = s.begin_external_edit().unwrap();
    s.select_project_tab(1);
    s.push_message(zenpi::tui::MessageRole::Assistant, "background reply");
    s.select_project_tab(0);
    s.set_project_session_cursor(s.active_project().to_owned(), "session", 2);
    assert!(s.finish_external_edit(token, Ok("edited".into())).unwrap());
    assert_eq!(s.input(), "edited");
}

#[test]
fn external_editor_shortcut_respects_focus_and_explicit_popup_dismissal() {
    let mut s = TuiState::default();
    s.set_input("/mo");
    assert_ne!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
    s.set_input("normal draft");
    s.set_busy(true);
    assert_eq!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
    ctrl(&mut s, 'r');
    assert_ne!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    s.open_navigator(NavigatorMode::Directory);
    assert_ne!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
    key(&mut s, KeyCode::Esc, KeyModifiers::NONE);
    // Ephemeral Copy mode also owns Ctrl-G so it never spawns an external editor while browsing.
    ctrl(&mut s, 'b');
    key(&mut s, KeyCode::Char('c'), KeyModifiers::NONE);
    assert_ne!(ctrl(&mut s, 'g'), TuiAction::OpenExternalEditor);
}

#[test]
fn terminal_shortcut_modified_characters_never_become_draft_text() {
    for modifiers in [
        KeyModifiers::SUPER,
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
        KeyModifiers::CONTROL,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ] {
        for kind in [
            KeyEventKind::Press,
            KeyEventKind::Repeat,
            KeyEventKind::Release,
        ] {
            for character in ['x', '界'] {
                let mut s = TuiState::default();
                s.set_input("keep 世界");
                let before = (s.input().to_owned(), s.cursor());
                let mut event = KeyEvent::new(KeyCode::Char(character), modifiers);
                event.kind = kind;
                let action = s.handle_event(Event::Key(event));
                assert!(!matches!(action, TuiAction::Submit(_) | TuiAction::Quit));
                assert_eq!(
                    (s.input().to_owned(), s.cursor()),
                    before,
                    "{modifiers:?} {kind:?} {character:?} must not insert shortcut text"
                );
            }
        }
    }
}

#[test]
fn terminal_shortcut_plain_unicode_keeps_press_repeat_and_release_semantics() {
    for kind in [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ] {
        for character in ['界', 'é', '🙂'] {
            let mut s = TuiState::default();
            s.set_input("draft ");
            let mut event = KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE);
            event.kind = kind;
            let action = s.handle_event(Event::Key(event));
            assert!(!matches!(action, TuiAction::Submit(_) | TuiAction::Quit));
            let expected = if kind == KeyEventKind::Release {
                "draft ".to_owned()
            } else {
                format!("draft {character}")
            };
            assert_eq!((s.input(), s.cursor()), (expected.as_str(), expected.len()));
        }
    }
}

#[test]
fn terminal_shortcut_existing_control_and_alt_editing_still_dispatch() {
    for (code, modifiers, expected, cursor) in [
        (KeyCode::Char('a'), KeyModifiers::CONTROL, "one two", 0),
        (KeyCode::Char('j'), KeyModifiers::CONTROL, "one two\n", 8),
        (
            KeyCode::Char('j'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            "one two\n",
            8,
        ),
        (KeyCode::Left, KeyModifiers::ALT, "one two", 4),
    ] {
        let mut s = TuiState::default();
        s.set_input("one two");
        let action = s.handle_event(Event::Key(KeyEvent::new(code, modifiers)));
        assert!(!matches!(action, TuiAction::Submit(_) | TuiAction::Quit));
        assert_eq!(
            (s.input(), s.cursor()),
            (expected, cursor),
            "{code:?} {modifiers:?}"
        );
    }
}

fn history_super_fixture() -> TuiState {
    let mut state = TuiState::default();
    for text in ["alpha old", "alpha new", "界A old", "界A new"] {
        state.set_input(text);
        assert!(matches!(
            state.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE
            ))),
            TuiAction::Submit(_)
        ));
    }
    state.handle_event(Event::Paste("未发送".repeat(200)));
    state.handle_event(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
    assert_eq!(state.cursor(), 0);
    assert_eq!(state.composer.folds().len(), 1);
    state
}

#[test]
fn history_super_shortcuts_preserve_query_preview_and_original_fold() {
    let mut failures = Vec::new();
    for direct in [false, true] {
        for modifiers in [
            KeyModifiers::SUPER,
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        ] {
            for character in ['x', '界'] {
                for kind in [
                    KeyEventKind::Press,
                    KeyEventKind::Repeat,
                    KeyEventKind::Release,
                ] {
                    let mut state = history_super_fixture();
                    state.handle_event(Event::Key(KeyEvent::new(
                        KeyCode::Char('r'),
                        KeyModifiers::CONTROL,
                    )));
                    state.handle_event(Event::Paste("alpha".into()));
                    state.handle_event(Event::Key(KeyEvent::new(
                        KeyCode::Char('r'),
                        KeyModifiers::CONTROL,
                    )));
                    assert_eq!(state.input(), "alpha old");
                    let before = (state.input().to_owned(), state.cursor());
                    let mut event = KeyEvent::new(KeyCode::Char(character), modifiers);
                    event.kind = kind;
                    let action = if direct {
                        state.handle_key(event)
                    } else {
                        state.handle_event(Event::Key(event))
                    };
                    let screen = composer_screen(&mut state, 200);
                    if (state.input().to_owned(), state.cursor()) != before
                        || !screen.contains("(reverse-i-search) 'alpha'")
                        || matches!(action, TuiAction::Submit(_) | TuiAction::Quit)
                    {
                        failures.push(format!(
                            "direct={direct} {modifiers:?} {kind:?} {character:?}: input_bytes={}",
                            state.input().len()
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "modified history text changed:\n{}",
        failures.join("\n")
    );
}

#[test]
fn history_super_controls_keep_unicode_shift_cycle_and_explicit_accept() {
    let mut state = history_super_fixture();
    let event = |state: &mut TuiState, code, modifiers| {
        state.handle_event(Event::Key(KeyEvent::new(code, modifiers)))
    };
    event(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL);
    event(&mut state, KeyCode::Char('界'), KeyModifiers::NONE);
    event(&mut state, KeyCode::Char('A'), KeyModifiers::SHIFT);
    assert_eq!(state.input(), "界A new");
    let screen = composer_screen(&mut state, 200);
    assert!(screen.contains("reverse-i-search"), "{screen}");
    event(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(state.input(), "界A old");
    assert_eq!(
        event(&mut state, KeyCode::Enter, KeyModifiers::NONE),
        TuiAction::Redraw
    );
    assert_eq!(state.input(), "界A old");
    assert!(!composer_screen(&mut state, 200).contains("reverse-i-search"));
    assert!(state.composer.folds().is_empty());
    assert_eq!(
        event(&mut state, KeyCode::Enter, KeyModifiers::NONE),
        TuiAction::Submit("界A old".into())
    );
}

#[test]
fn history_super_escape_restores_exact_fold_cursor_after_ignored_shortcut() {
    let mut state = history_super_fixture();
    state.handle_event(Event::Key(KeyEvent::new(
        KeyCode::Char('r'),
        KeyModifiers::CONTROL,
    )));
    state.handle_event(Event::Paste("alpha".into()));
    state.handle_event(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    )));
    state.handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(state.cursor(), 0);
    assert_eq!(state.input(), "未发送".repeat(200));
    assert!(composer_screen(&mut state, 200).contains("[Pasted #1 · 600 chars"));
}
