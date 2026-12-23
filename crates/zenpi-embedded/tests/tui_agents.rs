mod support;

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, layout::Rect};
use serde_json::json;
use tempfile::tempdir;
use zenpi::{
    approval::ApprovalRequest,
    backend::{
        AttachmentKind, Backend, BackendError, Completion, CompletionRequest, InputAttachment,
    },
    core::Agent,
    dag::{DagStore, MAX_DAG_SNAPSHOT_BYTES},
    input_queue::{InputKind, InputQueue, InputQueueLimits},
    protocol::{InputQueueAction, InputQueueRequest, PROTOCOL_VERSION},
    session::SessionStore,
    tools::{ToolOrigin, ToolPreview, ToolSideEffect},
    tui::{
        ProjectTabMetadata, TuiAction, TuiInputControls, TuiState, approvals::ApprovalOption,
        cancel_pending_inputs_for_new_session, composer::BusyState,
        shell::render_live_shell_to_buffer,
    },
};

fn key(state: &mut TuiState, code: KeyCode) -> TuiAction {
    state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn approval_request(id: &str) -> ApprovalRequest {
    ApprovalRequest {
        request_id: id.into(),
        turn_id: format!("turn-{id}"),
        call_id: format!("call-{id}"),
        tool: "write_file".into(),
        side_effect: ToolSideEffect::WorkspaceWrite,
        arguments: json!({"path": "src/main.rs"}),
        preview: Some(ToolPreview::Diff {
            path: "src/main.rs".into(),
            patch: "+line\n".into(),
            changed: true,
            truncated: false,
            before_bytes: 0,
            after_bytes: 5,
            source_sha256: "a".repeat(64),
        }),
        origin: ToolOrigin::AgentTool,
        policy_digest: None,
        lease_id: None,
    }
}

fn render_text(state: &mut TuiState, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|frame| state.render_bentobox(frame, "zenpi"))
        .unwrap();
    let buf = terminal.backend().buffer();
    (0..h)
        .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

struct StubBackend;

impl Backend for StubBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Ok(Completion::text("ok"))
    }
}

#[test]
fn waiting_approval_replaces_thinking_spinner_and_resumes_on_retire() {
    let mut state = TuiState::default();
    state.set_busy(true);
    let thinking = render_text(&mut state, 100, 24);
    assert!(thinking.contains("thinking"), "{thinking}");
    assert!(!state.approval_waiting());

    state.present_approval(approval_request("wait-1"));
    assert!(state.approval_waiting());
    assert_eq!(state.composer.busy(), Some(&BusyState::waiting_approval()));

    // Dismissing the modal keeps the calm waiting-for-approval banner (NOT thinking spinner).
    key(&mut state, KeyCode::Esc);
    assert!(!state.approval_modal_open);
    state.tick();
    let waiting = render_text(&mut state, 100, 24);
    assert!(waiting.contains("waiting for approval"), "{waiting}");
    assert!(!waiting.contains("thinking"), "{waiting}");

    // Retiring the approval resumes thinking while still busy.
    state.retire_approval("wait-1");
    assert!(!state.approval_waiting());
    let resumed = render_text(&mut state, 100, 24);
    assert!(resumed.contains("thinking"), "{resumed}");
    assert!(!resumed.contains("waiting for approval"), "{resumed}");

    state.set_busy(false);
    assert_eq!(state.composer.busy(), None);
}

#[test]
fn bare_yes_no_composer_shorthand_opens_approval_modal_safely_never_auto_approving() {
    let mut state = TuiState::default();
    state.present_approval(approval_request("short-1"));
    // Dismiss the modal so the composer owns keys while approval stays pending.
    key(&mut state, KeyCode::Esc);
    assert!(!state.approval_modal_open);

    // Typing bare `y` + Enter opens the modal with Yes preselected — NEVER submits or auto-approves.
    state.set_input("y");
    let act = key(&mut state, KeyCode::Enter);
    assert_eq!(act, TuiAction::Redraw);
    assert!(state.approval_modal_open);
    assert_eq!(
        state.approvals.selected_option(),
        ApprovalOption::ApproveOnce
    );

    // Dismiss, type `no` + Enter -> opens modal with Deny preselected.
    key(&mut state, KeyCode::Esc);
    state.set_input("no");
    assert_eq!(key(&mut state, KeyCode::Enter), TuiAction::Redraw);
    assert!(state.approval_modal_open);
    assert_eq!(state.approvals.selected_option(), ApprovalOption::Deny);

    // Mark preview stale, dismiss, type `yes` + Enter -> preselects RefreshStale, NEVER ApproveOnce.
    assert!(state.approvals.mark_stale("short-1"));
    key(&mut state, KeyCode::Esc);
    state.set_input("yes");
    assert_eq!(key(&mut state, KeyCode::Enter), TuiAction::Redraw);
    assert!(state.approval_modal_open);
    assert_eq!(
        state.approvals.selected_option(),
        ApprovalOption::RefreshStale
    );
    assert!(state.status().contains("stale"), "{}", state.status());

    // Longer prompts like "yes please fix src/lib.rs" pass through normally without intercept.
    key(&mut state, KeyCode::Esc);
    state.set_input("yes please fix src/lib.rs");
    assert_eq!(
        key(&mut state, KeyCode::Enter),
        TuiAction::Submit("yes please fix src/lib.rs".into())
    );
    assert!(!state.approval_modal_open);

    // A pasted multiline fold containing text never triggers the bare shorthand intercept.
    let paste = (0..12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.handle_event(Event::Paste(paste.clone()));
    assert!(!state.composer.folds().is_empty());
    let pasted_act = key(&mut state, KeyCode::Enter);
    assert_eq!(pasted_act, TuiAction::Submit(paste));
    assert!(!state.approval_modal_open);
}

#[test]
fn new_session_pending_input_choice_defaults_fail_closed_and_cancels_synchronously() {
    let mut state = TuiState::default();
    let proj = state.active_project().to_owned();
    state.offer_new_session_choice_with_attachments(
        proj.clone(),
        vec![("in-1".into(), "remember to check cargo.toml".into())],
        2,
    );
    assert!(state.new_session_choice_open());
    assert!(!state.new_session_choice().unwrap().discard);

    let rendered = render_text(&mut state, 100, 26);
    assert!(rendered.contains("New session"), "{rendered}");
    assert!(
        rendered.contains("remember to check cargo.toml"),
        "{rendered}"
    );
    assert!(rendered.contains("2 pending attachment(s)"), "{rendered}");
    assert!(
        rendered.contains("❯ 2. Keep them and cancel /new"),
        "{rendered}"
    );

    // Fail-closed default: bare Enter keeps inputs and does NOT emit /new.
    assert_eq!(key(&mut state, KeyCode::Enter), TuiAction::Redraw);
    assert!(!state.new_session_choice_open());
    assert!(state.take_discard_before_new(&proj).is_empty());

    // `2`, `Esc`, and `Ctrl-C` all fail closed to Keep.
    for cancel_key in [
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        state.offer_new_session_choice(proj.clone(), vec![("in-1".into(), "queued".into())]);
        assert_eq!(state.handle_key(cancel_key), TuiAction::Redraw);
        assert!(!state.new_session_choice_open());
        assert!(state.take_discard_before_new(&proj).is_empty());
    }

    // Explicit `1` discards and submits `/new`.
    state.offer_new_session_choice(proj.clone(), vec![("in-1".into(), "queued".into())]);
    assert_eq!(
        key(&mut state, KeyCode::Char('1')),
        TuiAction::Submit("/new".into())
    );
    assert_eq!(
        state.take_discard_before_new(&proj),
        vec!["in-1".to_owned()]
    );

    // Explicit `Up` + `Enter` also selects Discard and preserves attachment clearing flag.
    state.offer_new_session_choice_with_attachments(
        proj.clone(),
        vec![("in-2".into(), "second".into())],
        1,
    );
    key(&mut state, KeyCode::Up);
    assert!(state.new_session_choice().unwrap().discard);
    assert_eq!(
        key(&mut state, KeyCode::Enter),
        TuiAction::Submit("/new".into())
    );
    let (ids, clear_att) = state.take_discard_before_new_with_attachments(&proj);
    assert_eq!(ids, vec!["in-2".to_owned()]);
    assert!(clear_att);

    // Synchronous locked cancel against a real Agent: WouldBlock aborts cleanly, idle cancels & unblocks /new.
    let dir = tempdir().unwrap();
    let sess = SessionStore::open(dir.path().join("sess.jsonl")).unwrap();
    let mut agent = Agent::new(sess, Box::new(StubBackend));
    let session_id = agent.session().session_id().to_owned();
    let reply = agent
        .input_queue_request(InputQueueRequest {
            schema_version: PROTOCOL_VERSION,
            id: "enq-1".into(),
            kind: "input_queue".into(),
            session_id: session_id.clone(),
            input_queue: InputQueueAction::Enqueue {
                input_id: "in-1".into(),
                kind: InputKind::FollowUp,
                text: "pending work".into(),
            },
        })
        .unwrap();
    let queued_id = match reply {
        zenpi::input_queue::InputQueueReply::Input { input, .. } => input.id,
        other => panic!("unexpected reply: {other:?}"),
    };
    agent
        .stage_attachment(InputAttachment {
            kind: AttachmentKind::File,
            mime_type: "text/plain".into(),
            path: None,
            url: None,
            file_id: Some("file-1".into()),
        })
        .unwrap();
    assert_eq!(agent.pending_attachments().len(), 1);

    let owner = Arc::new(Mutex::new(agent));
    let mut controls = TuiInputControls::default();

    // 1) Busy lock (WouldBlock) aborts cleanly without racing or mutating pending inputs.
    {
        let _held = owner.lock().unwrap();
        state.offer_new_session_choice_with_attachments(
            proj.clone(),
            vec![(queued_id.clone(), "pending work".into())],
            1,
        );
        key(&mut state, KeyCode::Char('1'));
        let err = cancel_pending_inputs_for_new_session(&mut state, &owner, &mut controls, &proj)
            .unwrap_err();
        assert!(err.contains("busy"), "{err}");
    }
    assert_eq!(owner.lock().unwrap().pending_attachments().len(), 1);

    // 2) Idle lock cancels queued input synchronously and clears attachments so /new is unblocked.
    state.offer_new_session_choice_with_attachments(
        proj.clone(),
        vec![(queued_id.clone(), "pending work".into())],
        1,
    );
    key(&mut state, KeyCode::Char('1'));
    let cancelled =
        cancel_pending_inputs_for_new_session(&mut state, &owner, &mut controls, &proj).unwrap();
    assert_eq!(cancelled, 1);
    let ag = owner.lock().unwrap();
    assert!(ag.pending_attachments().is_empty());
    let recovered = InputQueue::recover(ag.session(), InputQueueLimits::default()).unwrap();
    assert!(!recovered.has_pending());
}

#[test]
fn set_status_surfaces_ephemeral_toast_with_zero_permanent_footer() {
    let mut state = TuiState::default();
    let area = Rect::new(0, 0, 100, 28);
    let mut buf = Buffer::empty(area);

    // Default startup has zero toasts and zero permanent bottom footer.
    let initial = render_live_shell_to_buffer(&mut state, area, &mut buf);
    assert!(state.toasts.is_empty());
    assert!(initial.placed_toasts.is_empty());
    assert!(initial.mode_bar_area.is_none());

    // Setting a status surfaces an ephemeral TopRight toast inside body_area (never Chrome row 0).
    state.set_status("Approval required");
    let with_toast = render_live_shell_to_buffer(&mut state, area, &mut buf);
    assert!(with_toast.mode_bar_area.is_none());
    assert_eq!(with_toast.placed_toasts.len(), 1);
    assert_eq!(
        with_toast.placed_toasts[0].item.message,
        "Approval required"
    );
    assert!(with_toast.placed_toasts[0].rect.y >= with_toast.body_area.y);

    // Repeated set_status updates replace in-place rather than stacking.
    state.set_status("Working");
    assert_eq!(state.toasts.notifications().len(), 1);
    assert_eq!(state.toasts.notifications()[0].message, "Working");

    // TTL expiry clears the toast cleanly.
    assert!(state.poll_ephemeral_toasts(Instant::now() + Duration::from_secs(10)));
    assert!(state.toasts.is_empty());

    // "Ready" clears any active status toast immediately.
    state.set_status("Working");
    assert!(!state.toasts.is_empty());
    state.set_status("Ready");
    assert!(state.toasts.is_empty());
}

#[test]
fn dag_poll_cache_updates_dashboard_lazily_and_enforces_4mib_cap() {
    let dir = tempdir().unwrap();
    let dag_path = dir.path().join(".zenpi").join("dag.json");
    let store = DagStore::at(&dag_path);
    store.upsert("root", None).unwrap();
    store.upsert("worker-a", Some("root")).unwrap();

    let mut state = TuiState::default();
    state.set_active_project_metadata(ProjectTabMetadata {
        cwd: dir.path().display().to_string(),
        ..Default::default()
    });

    // Forced poll reads .zenpi/dag.json and populates the Dashboard agent graph.
    assert!(state.refresh_dag_if_due(true));
    let ids: Vec<&str> = state
        .shell
        .dashboard
        .snapshot()
        .agents
        .iter()
        .map(|a| a.id.as_str())
        .collect();
    assert!(
        ids.contains(&"root") && ids.contains(&"worker-a"),
        "{ids:?}"
    );

    // Immediate non-forced poll returns false (throttled / unchanged, zero idle redraws).
    assert!(!state.refresh_dag_if_due(false));

    // Oversized > 4 MiB dag.json is rejected safely without panicking or losing previous graph.
    let huge = vec![b' '; (MAX_DAG_SNAPSHOT_BYTES + 256) as usize];
    fs::write(&dag_path, huge).unwrap();
    assert!(!state.refresh_dag_if_due(true));
    assert_eq!(state.shell.dashboard.snapshot().agents.len(), 2);
}
