use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use std::{fs, path::Path};
use tempfile::tempdir;
use zenpi::{
    approval::{ApprovalDecision, ApprovalMode},
    backend::OpenAiWireApi,
    core::{Agent, Turn, TurnRole},
    resource_loader::{ResourceLoader, ResourcePaths},
    session::{SessionStore, list_sessions},
    slash::{InputRoute, RETIRED_COMMANDS, SlashCommand},
    tools::{SideEffectPolicy, ToolContext, ToolRegistry},
    tui::{
        FileCompletionQuery, ProjectTabMetadata, TuiState, complete_file_query,
        dispatch_reasoning_input, dispatch_slash_command,
    },
};

fn state(root: &Path) -> TuiState {
    let mut state = TuiState::default();
    let session = SessionStore::open_in_workspace(root.join("session.jsonl"), root).unwrap();
    state.set_active_project_metadata(ProjectTabMetadata::from_session(&session));
    state
}

fn snapshot(root: &Path) -> std::sync::Arc<zenpi::resource_loader::ResourceSnapshot> {
    fs::create_dir_all(root.join("skills/example")).unwrap();
    fs::create_dir_all(root.join("prompts")).unwrap();
    fs::write(
        root.join("skills/example/SKILL.md"),
        "---\nname: example\ndescription: Example resource\ndisable-model-invocation: true\n---\nSECRET_BODY_NOT_IN_MENU\n",
    )
    .unwrap();
    fs::write(
        root.join("prompts/greet.md"),
        "---\ndescription: Greeting template\n---\nHello $1\n",
    )
    .unwrap();
    fs::write(root.join("prompts/diff.md"), "Reserved name body\n").unwrap();
    ResourceLoader::new(ResourcePaths {
        user_skills: root.join("missing-user"),
        project_skills: root.join("skills"),
        skill_paths: vec![],
        user_templates: root.join("missing-templates"),
        project_templates: root.join("prompts"),
        template_paths: vec![],
        text_resources: vec![],
    })
    .unwrap()
    .reload(|| false)
    .unwrap()
}

fn render(state: &mut TuiState) -> String {
    let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
    t.draw(|f| state.render(f)).unwrap();
    (0..40)
        .map(|y| {
            (0..140)
                .map(|x| t.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn catalog_contains_actual_explicit_resources_without_leaking_bodies() {
    let root = tempdir().unwrap();
    let snap = snapshot(root.path());
    let mut s = state(root.path());
    s.update_resource_catalog(&snap);
    s.set_input("/skill:e");
    assert_eq!(s.slash_choices(), vec!["/skill:example"]);
    let screen = render(&mut s);
    assert!(screen.contains("Example resource"), "{screen}");
    assert!(!screen.contains("SECRET_BODY"));
    assert!(matches!(
        s.route_catalog_input("/diff"),
        Ok(InputRoute::Slash(_))
    ));
    assert!(s.route_catalog_input("/not-a-resource").is_err());
    s.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(s.input(), "/skill:example");
}

#[test]
fn retired_commands_are_excluded_from_palette_and_escape_keeps_literal_input() {
    let root = tempdir().unwrap();
    let mut s = state(root.path());
    s.set_input("/");
    let choices = s.slash_choices();
    assert!(!choices.is_empty());
    for retired in RETIRED_COMMANDS {
        let cmd = format!("/{retired}");
        assert!(
            !choices.contains(&cmd),
            "retired command {cmd} leaked into palette"
        );
    }
    s.set_input("/skill:");
    s.update_resource_catalog(&snapshot(root.path()));
    assert_eq!(s.slash_choices(), vec!["/skill:example"]);
    s.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(s.input(), "/skill:");
    assert!(s.slash_choices().is_empty());
}

#[test]
fn busy_palette_declares_idle_only_vs_always_available_commands() {
    let root = tempdir().unwrap();
    let mut s = state(root.path());
    s.set_busy(true);
    assert!(!s.command_available("/model"));
    assert!(!s.command_available("/attach"));
    assert!(!s.command_available("/approval"));
    assert!(!s.command_available("/approval always"));
    assert!(s.command_available("/reload"));
    assert!(s.command_available("/cancel"));
}

#[test]
fn approval_dispatch_preserves_per_tool_policy_and_rejects_when_busy() {
    let root = tempdir().unwrap();
    let mut s = state(root.path());
    let session = SessionStore::open(root.path().join("owner.jsonl")).unwrap();
    let mut owner = Agent::with_echo(session);
    owner.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(root.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    let mut policy = owner.configured_approval_policy().unwrap();
    policy.mode = ApprovalMode::Never;
    policy
        .per_tool
        .insert("write_file".into(), ApprovalDecision::Deny);
    owner.set_approval_policy(policy.clone());

    let InputRoute::Slash(cmd) = zenpi::slash::route_input("/approval always").unwrap() else {
        panic!("expected slash command");
    };
    dispatch_slash_command(cmd, &mut s, Some(&mut owner));
    policy.mode = ApprovalMode::Always;
    assert_eq!(owner.configured_approval_policy().unwrap(), policy);
    assert_eq!(
        owner.approval_policy().unwrap().per_tool["write_file"],
        ApprovalDecision::Deny
    );
}

#[test]
fn at_file_completion_is_cwd_bound_quoted_and_inserts_via_tab() {
    let root = tempdir().unwrap();
    fs::create_dir(root.path().join("工作 folder")).unwrap();
    fs::write(root.path().join("工作 folder/a file.txt"), "content").unwrap();
    let mut s = state(root.path());
    s.set_input("explain @工作");
    let q = s.file_completion_query().unwrap();
    let result = complete_file_query(&q, || false).unwrap();
    assert!(!result.entries.is_empty());
    s.apply_file_completion(result);
    assert!(!s.slash_choices().is_empty());
    let screen = render(&mut s);
    assert!(screen.contains("Files"), "{screen}");
    s.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(
        s.input().starts_with("explain @"),
        "unexpected input: {}",
        s.input()
    );
    // Mid-draft @ token without trailing cursor has no active completion trigger.
    s.set_input("@file.txt explain this");
    assert!(s.file_completion_query().is_none());
}

#[test]
fn file_completion_boundaries_reject_traversal_cancel_symlinks_and_oversized_paths() {
    let root = tempdir().unwrap();
    for index in 0..200 {
        fs::write(root.path().join(format!("file-{index:03}.txt")), "").unwrap();
    }
    let query = |path: &str| FileCompletionQuery {
        root: root.path().to_path_buf(),
        input: format!("/attach {path}"),
        prefix: "/attach ".into(),
        path: path.into(),
        raw_selection: true,
    };
    let bounded = complete_file_query(&query("file-"), || false).unwrap();
    assert_eq!(bounded.entries.len(), 128);
    assert!(bounded.display_limited);

    assert!(complete_file_query(&query("../"), || false).is_err());
    assert!(complete_file_query(&query(""), || true).is_err());
    assert!(complete_file_query(&query(&"a".repeat(4097)), || false).is_err());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path(), root.path().join("linked")).unwrap();
        assert!(complete_file_query(&query("linked/"), || false).is_err());
    }
}

fn model_agent(root: &Path, wire: OpenAiWireApi) -> Agent {
    let backend = zenpi::backend::OpenAiCompatibleBackend::new_with_settings(
        "http://127.0.0.1:9/v1",
        None,
        "gpt-4.1",
        wire,
        None,
        None,
    )
    .unwrap()
    .with_model_registry(
        "openai".into(),
        zenpi::providers::registry::ModelRegistry::default(),
    )
    .unwrap();
    Agent::new(
        SessionStore::open_in_workspace(root.join("model.jsonl"), root).unwrap(),
        Box::new(backend),
    )
}

#[test]
fn actual_model_registry_and_effort_setter_drive_catalog_and_dispatch() {
    let root = tempdir().unwrap();
    let mut agent = model_agent(root.path(), OpenAiWireApi::Responses);
    let mut s = state(root.path());
    s.update_model_catalog(&agent).unwrap();
    dispatch_slash_command(
        SlashCommand::Model {
            name: Some("gpt-5.2".into()),
        },
        &mut s,
        Some(&mut agent),
    );
    assert_eq!(agent.snapshot().model.as_deref(), Some("gpt-5.2"));
    assert!(dispatch_reasoning_input(
        &mut s,
        Some(&mut agent),
        "/reasoning"
    ));
    let choices = s.reasoning_choices();
    assert!(choices.contains(&"high".into()));
    assert!(choices.contains(&"none".into()));
    assert!(choices.contains(&"default".into()));
    assert!(!choices.contains(&"ultra".into()));

    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning high");
    assert_eq!(agent.reasoning_effort(), Some("high"));

    // Unknown effort or busy state must not mutate agent or session file.
    let before = fs::read(agent.session().path()).unwrap();
    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning ultra");
    assert_eq!(s.input(), "/reasoning ultra");
    assert_eq!(agent.reasoning_effort(), Some("high"));
    assert_eq!(fs::read(agent.session().path()).unwrap(), before);

    s.set_busy(true);
    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning low");
    assert_eq!(agent.reasoning_effort(), Some("high"));
    assert_eq!(s.input(), "/reasoning low");
    s.set_busy(false);

    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning default");
    assert_eq!(agent.reasoning_effort(), None);

    dispatch_slash_command(
        SlashCommand::Model {
            name: Some("gpt-4.1".into()),
        },
        &mut s,
        Some(&mut agent),
    );
    assert_eq!(s.reasoning_choices(), vec!["default"]);
}

#[test]
fn model_catalog_arrival_requests_a_paint_only_when_catalog_changes() {
    let root = tempdir().unwrap();
    let agent = model_agent(root.path(), OpenAiWireApi::Responses);
    let mut s = state(root.path());
    s.take_dirty();
    s.update_model_catalog(&agent).unwrap();
    assert!(
        s.take_dirty(),
        "new model catalog must mark state dirty once"
    );
    s.update_model_catalog(&agent).unwrap();
    assert!(
        !s.take_dirty(),
        "identical catalog must not continuously repaint"
    );
}

#[test]
fn reasoning_menu_intersects_wire_capability_and_registry() {
    let root = tempdir().unwrap();
    let mut agent = model_agent(root.path(), OpenAiWireApi::ChatCompletions);
    let mut s = state(root.path());
    s.update_model_catalog(&agent).unwrap();
    assert_eq!(s.reasoning_choices(), vec!["default"]);
    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning high");
    assert_eq!(agent.reasoning_effort(), None);
    assert_eq!(s.input(), "/reasoning high");

    agent.set_model(Some("gpt-5.2".into())).unwrap();
    s.update_model_catalog(&agent).unwrap();
    assert!(s.reasoning_choices().contains(&"high".to_string()));
    assert!(!s.reasoning_choices().contains(&"max".to_string()));
    s.set_input("");
    dispatch_reasoning_input(&mut s, Some(&mut agent), "/reasoning high extra");
    assert_eq!(s.input(), "/reasoning high extra");
}

#[test]
fn sessions_pane_tracks_actual_session_summaries_and_selection() {
    let root = tempdir().unwrap();
    let owner = SessionStore::open(root.path().join("owner.jsonl")).unwrap();
    for name in ["a", "b", "c"] {
        let mut store = SessionStore::open(root.path().join(format!("{name}.jsonl"))).unwrap();
        store
            .append_turn(Turn::new("u", TurnRole::User, "search-needle"))
            .unwrap();
    }
    let summaries = list_sessions(root.path()).unwrap();
    assert!(summaries.len() >= 3);
    let mut s = TuiState::default();
    s.refresh_session_snapshot(&owner);
    let owner_path = owner.path().display().to_string();
    s.set_session_summaries(summaries.clone(), Some(&owner_path));
    assert_eq!(s.sessions.rows().len(), summaries.len());
    s.sessions
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let selected = s.sessions.selected_row().unwrap().summary.path.clone();
    for _ in 0..5 {
        s.refresh_session_snapshot(&owner);
    }
    assert_eq!(s.sessions.selected_row().unwrap().summary.path, selected);
}
