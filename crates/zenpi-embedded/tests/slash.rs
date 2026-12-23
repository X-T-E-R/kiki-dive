#[path = "support/sequential_host.rs"]
mod sequential_host;
use sequential_host::run_headless_sequential;
use tempfile::tempdir;
use zenpi::approval::ApprovalMode;
use zenpi::core::{Agent, Turn, TurnRole};
use zenpi::session::SessionStore;
use zenpi::slash::{
    ApproveDecision, InputRoute, RETIRED_COMMANDS, SessionAction, SlashCommand, SlashError,
    complete, help, parse, route_input, spec,
};
use zenpi::tui::{SlashDispatchAction, TuiState, dispatch_slash_command};

#[test]
fn core_slash_commands_parse_to_typed_values() {
    assert_eq!(
        parse("  /model gpt-test").unwrap(),
        Some(SlashCommand::Model {
            name: Some("gpt-test".into()),
        })
    );
    assert_eq!(parse("/models").unwrap(), Some(SlashCommand::Models));
    assert_eq!(
        parse("/session search mailbox").unwrap(),
        Some(SlashCommand::Session {
            action: SessionAction::Search {
                query: "mailbox".into()
            }
        })
    );
    assert_eq!(parse("/doctor").unwrap(), Some(SlashCommand::Doctor));
    assert!(parse("/model gpt-test").unwrap().unwrap().is_first_class());
    assert!(!parse("/status").unwrap().unwrap().is_first_class());
    assert_eq!(
        parse("/yolo").unwrap(),
        Some(SlashCommand::Yolo { enabled: None })
    );
    assert_eq!(
        parse("/yolo off").unwrap(),
        Some(SlashCommand::Yolo {
            enabled: Some(false)
        })
    );
    assert_eq!(
        parse("/approval never").unwrap(),
        Some(SlashCommand::Approval {
            mode: Some("never".into())
        })
    );
    assert_eq!(
        parse("/approval").unwrap(),
        Some(SlashCommand::Approval { mode: None })
    );
    assert_eq!(
        parse("/reasoning high").unwrap(),
        Some(SlashCommand::Reasoning {
            level: Some("high".into())
        })
    );
    assert_eq!(
        parse("/reasoning").unwrap(),
        Some(SlashCommand::Reasoning { level: None })
    );
    assert!(parse("/approval invalid").is_err());
    assert_eq!(
        parse("/project open api").unwrap(),
        Some(SlashCommand::Project {
            action: zenpi::slash::ProjectAction::Open { name: "api".into() }
        })
    );
    // `/review` was an undocumented Diff alias; `/diff` is the one spelling.
    assert_eq!(
        parse("/review"),
        Err(SlashError::UnknownCommand("review".into()))
    );
    assert_eq!(
        parse("/diff src/lib.rs").unwrap(),
        Some(SlashCommand::Diff {
            path: Some("src/lib.rs".into())
        })
    );
}

#[test]
fn every_parsable_command_name_has_a_spec_entry() {
    // The parser dispatches through COMMAND_SPECS, so every spec name and
    // alias must be recognized, and nothing outside the catalog is.
    for command in zenpi::slash::COMMAND_SPECS {
        for name in std::iter::once(command.name).chain(command.aliases.iter().copied()) {
            assert!(
                !matches!(
                    parse(&format!("/{name}")),
                    Err(SlashError::UnknownCommand(_))
                ),
                "spec name /{name} is not parsable"
            );
            assert!(complete(name).contains(&command.name), "/{name} completes");
        }
    }
    // Commands that used to be parsed outside the table now complete and
    // have help, including the `resource` alias.
    for name in [
        "reasoning",
        "tree",
        "output",
        "input",
        "reload",
        "skills",
        "templates",
        "resource",
        "scheduled",
    ] {
        assert!(spec(name).is_some(), "missing spec for /{name}");
        assert!(help(Some(name)).is_some(), "missing help for /{name}");
        assert!(!complete(name).is_empty(), "/{name} does not complete");
    }
    let all = help(None).unwrap();
    assert!(all.contains("/reasoning"));
    assert!(!all.contains("/review"));
    for name in ["review", "not-a-command", "foo"] {
        assert!(spec(name).is_none());
        assert_eq!(
            parse(&format!("/{name}")),
            Err(SlashError::UnknownCommand(name.into()))
        );
    }
    // Host-routed controls never parse as typed commands or prompts.
    for input in [
        "/tree",
        "/output",
        "/input list",
        "/reload",
        "/skills",
        "/templates",
    ] {
        assert!(parse(input).is_err(), "{input}");
        assert!(!zenpi::slash::resource_input_candidate(input), "{input}");
    }
}

#[test]
fn every_command_spec_has_help_and_completion_entry() {
    for command in zenpi::slash::COMMAND_SPECS {
        assert!(
            spec(command.name).is_some(),
            "missing spec for {}",
            command.name
        );
        assert!(
            help(Some(command.name)).is_some(),
            "missing help for {}",
            command.name
        );
        assert!(!command.name.is_empty());
    }
}

#[test]
fn slash_help_explains_posture_controls() {
    assert!(help(Some("yolo")).unwrap().contains("/yolo"));
    assert!(help(Some("approval")).unwrap().contains("ask|always|never"));
    assert!(help(Some("resources")).unwrap().contains("/resources"));
}

#[test]
fn retired_commands_fail_deterministically_and_never_route_to_resources_or_prompts() {
    for name in RETIRED_COMMANDS {
        let bare = format!("/{name}");
        let with_args = format!("/{name} run-a");
        assert_eq!(parse(&bare), Err(SlashError::RetiredCommand(name)));
        assert_eq!(parse(&with_args), Err(SlashError::RetiredCommand(name)));
        assert_eq!(
            route_input(&with_args),
            Err(SlashError::RetiredCommand(name))
        );
        assert!(!zenpi::slash::resource_input_candidate(&with_args));
        assert!(spec(name).is_none(), "retired /{name} must not have a spec");
        assert!(
            help(Some(name)).is_none(),
            "retired /{name} must not have help"
        );
        assert!(
            !complete(name).contains(name),
            "retired /{name} must not autocomplete"
        );
    }
}

#[test]
fn recovery_commands_require_explicit_confirmation() {
    use zenpi::slash::RecoveryAction;
    assert_eq!(
        parse("/recovery").unwrap(),
        Some(SlashCommand::Recovery {
            action: RecoveryAction::Inspect,
        })
    );
    assert_eq!(
        parse("/recovery retry operation-1 --yes").unwrap(),
        Some(SlashCommand::Recovery {
            action: RecoveryAction::Retry {
                operation_id: "operation-1".into()
            },
        })
    );
    assert_eq!(
        parse("/recovery abandon-all --yes").unwrap(),
        Some(SlashCommand::Recovery {
            action: RecoveryAction::AbandonAll,
        })
    );
    assert!(spec("recovery").is_some());
    for invalid in [
        "/recovery retry operation-1",
        "/recovery abandon operation-1",
        "/recovery abandon-all",
        "/recovery abandon-all operation-1 --yes",
        "/recovery retry operation-1 --yes extra",
        "/recovery abandon '' --yes",
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn malformed_commands_fail_closed() {
    assert_eq!(parse("/").unwrap_err(), SlashError::Empty);
    assert!(matches!(
        parse("/attach").unwrap_err(),
        SlashError::MissingArgument { .. }
    ));
    assert!(matches!(
        parse("/approve").unwrap_err(),
        SlashError::MissingArgument { .. }
    ));
    assert!(matches!(
        parse("/does-not-exist").unwrap_err(),
        SlashError::UnknownCommand(_)
    ));
    assert!(matches!(
        parse("/models extra").unwrap_err(),
        SlashError::UnexpectedArgument { command: "models" }
    ));
    assert_eq!(
        parse("/attach 'unfinished").unwrap_err(),
        SlashError::UnterminatedQuote
    );
}

#[test]
fn history_default_and_completion_are_bounded() {
    assert_eq!(
        parse("/history").unwrap(),
        Some(SlashCommand::History { limit: None })
    );
    assert_eq!(
        parse("/history 20").unwrap(),
        Some(SlashCommand::History { limit: Some(20) })
    );
    assert!(matches!(
        parse("/history 0").unwrap_err(),
        SlashError::InvalidHistoryLimit
    ));
    assert!(complete("/re").contains(&"resources"));
    assert!(help(Some("missing")).is_none());
    assert!(help(Some("doctor")).unwrap().contains("redacted"));
    assert!(complete("/mo").contains(&"models"));
}

#[test]
fn oversized_slash_input_is_rejected_before_tokenization() {
    let input = format!(
        "/attach {}",
        "x".repeat(zenpi::slash::MAX_SLASH_INPUT_BYTES)
    );
    assert_eq!(parse(&input).unwrap_err(), SlashError::TooLong);
}

#[test]
fn typed_commands_round_trip_for_journal_events() {
    let command = parse("/attach 'Docs/Guide v2.md'").unwrap().unwrap();
    let wire = serde_json::to_string(&command).unwrap();
    let decoded: SlashCommand = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded, command);
}

#[test]
fn route_input_keeps_slash_commands_out_of_prompt_path() {
    assert_eq!(
        route_input(" ordinary text ").unwrap(),
        InputRoute::Prompt(" ordinary text ".into())
    );
    assert!(matches!(
        route_input("/status").unwrap(),
        InputRoute::Slash(SlashCommand::Status)
    ));
    assert!(route_input("/unknown").is_err());
}

#[test]
fn route_input_classifies_explicit_user_shell_before_provider() {
    assert_eq!(
        route_input("  !echo 'hello' | wc -c  \n").unwrap(),
        InputRoute::UserShell("!echo 'hello' | wc -c".into())
    );
    assert_eq!(route_input("!").unwrap(), InputRoute::UserShell("!".into()));
    assert!(matches!(
        route_input("!!echo hidden"),
        Err(SlashError::UnsupportedUserShellExtension)
    ));
    assert!(matches!(
        route_input("!echo \u{0}"),
        Err(SlashError::UserShellControlCharacter)
    ));
    assert!(matches!(
        route_input(&format!(
            "!{}",
            "x".repeat(zenpi::slash::MAX_USER_SHELL_INPUT_BYTES)
        )),
        Err(SlashError::UserShellTooLong)
    ));
    // Shell-looking ordinary prompt text remains a prompt when it does not
    // begin with the explicit bang escape.
    assert_eq!(
        route_input("please run !echo hi").unwrap(),
        InputRoute::Prompt("please run !echo hi".into())
    );
}

#[test]
fn common_workflow_commands_have_typed_arguments_and_metadata() {
    assert_eq!(
        parse("/session fork source.jsonl fork.jsonl").unwrap(),
        Some(SlashCommand::Session {
            action: SessionAction::Fork {
                source: "source.jsonl".into(),
                destination: "fork.jsonl".into(),
            },
        })
    );
    assert_eq!(
        parse("/session export source.jsonl 'tmp/session.jsonl'").unwrap(),
        Some(SlashCommand::Session {
            action: SessionAction::Export {
                source: "source.jsonl".into(),
                destination: "tmp/session.jsonl".into(),
            },
        })
    );
    assert_eq!(
        parse("/resume 42").unwrap(),
        Some(SlashCommand::Resume { sequence: Some(42) })
    );
    assert_eq!(parse("/compact").unwrap(), Some(SlashCommand::Compact));
    assert_eq!(
        parse("/session retire-mailbox inactive.jsonl --yes").unwrap(),
        Some(SlashCommand::Session {
            action: SessionAction::RetireMailbox {
                path: "inactive.jsonl".into(),
                confirmed: true,
            },
        })
    );
    assert_eq!(
        parse("/diff src/main.rs").unwrap(),
        Some(SlashCommand::Diff {
            path: Some("src/main.rs".into()),
        })
    );
    assert_eq!(
        parse("/attach assets/input.png").unwrap(),
        Some(SlashCommand::Attach {
            path: "assets/input.png".into(),
        })
    );
    assert_eq!(
        parse("/approve req-1 always").unwrap(),
        Some(SlashCommand::Approve {
            id: "req-1".into(),
            decision: ApproveDecision::Always,
        })
    );
    assert_eq!(
        parse("/approve req-1 once").unwrap(),
        Some(SlashCommand::Approve {
            id: "req-1".into(),
            decision: ApproveDecision::Once,
        })
    );
    assert_eq!(
        parse("/approve req-1 deny").unwrap(),
        Some(SlashCommand::Approve {
            id: "req-1".into(),
            decision: ApproveDecision::Deny,
        })
    );
    for command in [
        "session",
        "resume",
        "compact",
        "diff",
        "attach",
        "approve",
        "resources",
    ] {
        assert!(spec(command).is_some(), "missing /{command} metadata");
    }
}

#[test]
fn common_workflow_commands_fail_closed_on_invalid_arguments() {
    for input in [
        "/session retire-mailbox",
        "/session retire-mailbox inactive.jsonl",
        "/session retire-mailbox inactive.jsonl --yes extra",
    ] {
        assert!(
            parse(input).is_err(),
            "unexpected retirement acceptance: {input}"
        );
    }
    assert!(matches!(
        parse("/resume nope").unwrap_err(),
        SlashError::InvalidResumeSequence
    ));
    assert!(matches!(
        parse("/session open").unwrap_err(),
        SlashError::MissingSessionPath { .. }
    ));
    assert!(matches!(
        parse("/session what").unwrap_err(),
        SlashError::UnknownSessionAction { .. }
    ));
    assert!(matches!(
        parse("/attach").unwrap_err(),
        SlashError::MissingArgument { .. }
    ));
    assert!(matches!(
        parse("/approve req-1 maybe").unwrap_err(),
        SlashError::InvalidApproveDecision
    ));
    assert!(matches!(
        parse("/approve req-1 once extra").unwrap_err(),
        SlashError::UnexpectedArgument { .. }
    ));
}

#[test]
fn local_dispatch_updates_view_without_creating_a_turn() {
    let directory = tempdir().unwrap();
    let session = SessionStore::open(directory.path().join("session.jsonl")).unwrap();
    let mut agent = Agent::with_echo(session);
    let mut state = TuiState::default();

    assert_eq!(
        dispatch_slash_command(
            SlashCommand::Model { name: None },
            &mut state,
            Some(&mut agent)
        ),
        SlashDispatchAction::Continue
    );
    assert_eq!(
        dispatch_slash_command(SlashCommand::Status, &mut state, Some(&mut agent)),
        SlashDispatchAction::Continue
    );
    assert_eq!(agent.history().len(), 0);
}

#[test]
fn tui_mailbox_receive_labels_correlated_replies() {
    use zenpi::session::SessionMailbox;
    let dir = tempdir().unwrap();
    let sender = SessionStore::open(dir.path().join("sender.jsonl")).unwrap();
    let recipient = SessionStore::open(dir.path().join("recipient.jsonl")).unwrap();
    let mailbox = SessionMailbox::open(sender.path()).unwrap();
    mailbox
        .enqueue(
            &recipient,
            "reply-1",
            serde_json::json!({"in_reply_to":"request-1","succeeded":true,"result":{"ok":true}}),
            1000,
            1,
        )
        .unwrap();
    let mut agent = Agent::with_echo(sender);
    let mut state = TuiState::default();
    dispatch_slash_command(
        SlashCommand::Mailbox {
            action: zenpi::slash::MailboxAction::List {
                after_sequence: 0,
                limit: 10,
            },
        },
        &mut state,
        Some(&mut agent),
    );
    assert!(
        state
            .messages()
            .any(|message| message.text.contains("correlated result received"))
    );
}

#[test]
fn dispatch_cancel_and_exit_are_control_actions() {
    let mut state = TuiState::default();
    assert_eq!(
        dispatch_slash_command(SlashCommand::Cancel, &mut state, None),
        SlashDispatchAction::Interrupt
    );
    assert_eq!(
        dispatch_slash_command(SlashCommand::Exit, &mut state, None),
        SlashDispatchAction::Quit
    );
}

#[test]
fn session_open_replaces_tui_transcript_from_existing_journal() {
    let directory = tempdir().unwrap();
    let source_path = directory.path().join("source.jsonl");
    let mut source = SessionStore::open(&source_path).unwrap();
    source
        .append_turn(Turn::new("source-user", TurnRole::User, "remember this"))
        .unwrap();
    source
        .append_turn(Turn::with_parent(
            "source-assistant",
            "source-user",
            TurnRole::Assistant,
            "loaded from session",
        ))
        .unwrap();

    let active = SessionStore::open(directory.path().join("active.jsonl")).unwrap();
    let mut agent = Agent::with_echo(active);
    let mut state = TuiState::default();
    state.push_message(zenpi::tui::MessageRole::User, "old transcript");

    let action = dispatch_slash_command(
        SlashCommand::Session {
            action: SessionAction::Open {
                path: source_path.display().to_string(),
            },
        },
        &mut state,
        Some(&mut agent),
    );

    assert_eq!(action, SlashDispatchAction::Continue);
    assert_eq!(agent.session().path(), source_path.canonicalize().unwrap());
    assert!(
        agent
            .history()
            .iter()
            .any(|turn| turn.content == "loaded from session")
    );
    assert!(
        !state
            .messages()
            .any(|message| message.text == "old transcript")
    );
    assert!(
        state
            .messages()
            .any(|message| message.text.contains("loaded from session"))
    );
}

#[test]
fn session_open_rejects_missing_target_without_creating_a_journal() {
    let directory = tempdir().unwrap();
    let missing = directory.path().join("missing.jsonl");
    let active = SessionStore::open(directory.path().join("active.jsonl")).unwrap();
    let mut agent = Agent::with_echo(active);
    let mut state = TuiState::default();

    dispatch_slash_command(
        SlashCommand::Session {
            action: SessionAction::Open {
                path: missing.display().to_string(),
            },
        },
        &mut state,
        Some(&mut agent),
    );

    assert!(!missing.exists());
    assert!(
        state
            .messages()
            .any(|message| message.text.contains("session open failed"))
    );
    assert_eq!(
        agent.session().path(),
        directory.path().join("active.jsonl")
    );
}

#[test]
fn approval_slash_commands_mutate_configured_agent_policy() {
    let directory = tempdir().unwrap();
    let active = SessionStore::open(directory.path().join("active.jsonl")).unwrap();
    let mut agent = Agent::with_echo(active);
    agent.set_attachment_workspace(zenpi::tools::ToolContext::new(directory.path()).unwrap());
    let mut state = TuiState::default();
    dispatch_slash_command(
        SlashCommand::Yolo {
            enabled: Some(true),
        },
        &mut state,
        Some(&mut agent),
    );
    assert_eq!(agent.approval_policy().unwrap().mode, ApprovalMode::Never);
    dispatch_slash_command(
        SlashCommand::Approval {
            mode: Some("always".into()),
        },
        &mut state,
        Some(&mut agent),
    );
    assert_eq!(agent.approval_policy().unwrap().mode, ApprovalMode::Always);
    // `/approval` with no argument only displays the mode.
    dispatch_slash_command(
        parse("/approval").unwrap().unwrap(),
        &mut state,
        Some(&mut agent),
    );
    assert_eq!(agent.approval_policy().unwrap().mode, ApprovalMode::Always);
    assert!(
        state
            .messages()
            .last()
            .unwrap()
            .text
            .contains("approval mode: always")
    );
    // `/yolo` with no argument toggles.
    let yolo = parse("/yolo").unwrap().unwrap();
    dispatch_slash_command(yolo.clone(), &mut state, Some(&mut agent));
    assert_eq!(agent.approval_policy().unwrap().mode, ApprovalMode::Never);
    dispatch_slash_command(yolo, &mut state, Some(&mut agent));
    assert_eq!(
        agent.approval_policy().unwrap().mode,
        ApprovalMode::ReadOnly
    );
}

fn headless_responses(agent: Agent, frames: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let input = frames
        .iter()
        .map(|frame| frame.to_string() + "\n")
        .collect::<String>();
    let mut output = Vec::new();
    run_headless_sequential(agent, input, &mut output).unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|value| value["type"] == "response")
        .collect()
}

#[test]
fn headless_approval_without_argument_leaves_mode_unchanged_and_yolo_toggles() {
    let directory = tempdir().unwrap();
    let mut agent =
        Agent::with_echo(SessionStore::open(directory.path().join("active.jsonl")).unwrap());
    agent.set_attachment_workspace(zenpi::tools::ToolContext::new(directory.path()).unwrap());
    let mut policy = agent.configured_approval_policy().unwrap_or_default();
    policy.mode = ApprovalMode::Always;
    agent.set_approval_policy(policy);
    let responses = headless_responses(
        agent,
        &[
            serde_json::json!({"type":"command","id":"show","text":"/approval"}),
            serde_json::json!({"type":"command","id":"toggle-on","text":"/yolo"}),
            serde_json::json!({"type":"command","id":"toggle-off","text":"/yolo"}),
            serde_json::json!({"type":"command","id":"final","text":"/approval"}),
            serde_json::json!({"type":"shutdown","id":"shutdown"}),
        ],
    );
    let response = |id: &str| responses.iter().find(|r| r["id"] == id).unwrap().clone();
    let show = response("show");
    assert_eq!(show["success"], true, "{show}");
    assert_eq!(show["data"]["mode"], "always");
    assert_eq!(show["data"]["changed"], false);
    assert_eq!(response("toggle-on")["data"]["enabled"], true);
    assert_eq!(response("toggle-off")["data"]["enabled"], false);
    // Toggling yolo off lands on the interactive (read-only) mode.
    assert_eq!(response("final")["data"]["mode"], "ask");
}

/// Minimal Responses-API server that records each request body.
fn recording_server(
    count: usize,
) -> (
    String,
    std::sync::mpsc::Receiver<serde_json::Value>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (send, recv) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            let end = loop {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let length: usize = String::from_utf8_lossy(&bytes[..end])
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse().unwrap())
                })
                .unwrap();
            while bytes.len() < end + length {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let request: serde_json::Value =
                serde_json::from_slice(&bytes[end..end + length]).unwrap();
            let body = format!(
                "data: {}\n\ndata: {}\n\n",
                serde_json::json!({"type":"response.output_text.delta","delta":"ok"}),
                serde_json::json!({"type":"response.completed","response":{"id":"r","model":request["model"],"status":"completed"}})
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            stream.flush().unwrap();
            send.send(request).unwrap();
        }
    });
    (url, recv, handle)
}

#[test]
fn headless_reasoning_command_changes_the_next_provider_request() {
    use zenpi::backend::{OpenAiCompatibleBackend, OpenAiWireApi};
    let directory = tempdir().unwrap();
    let (url, requests, server) = recording_server(2);
    let backend = OpenAiCompatibleBackend::new_with_settings(
        &url,
        None,
        "gpt-5.2",
        OpenAiWireApi::Responses,
        None,
        None,
    )
    .unwrap()
    .with_model_registry(
        "openai".into(),
        zenpi::providers::registry::ModelRegistry::default(),
    )
    .unwrap();
    let agent = Agent::new(
        SessionStore::open(directory.path().join("active.jsonl")).unwrap(),
        Box::new(backend),
    );
    let responses = headless_responses(
        agent,
        &[
            serde_json::json!({"type":"prompt","id":"before","text":"first"}),
            serde_json::json!({"type":"command","id":"reasoning","text":"/reasoning high"}),
            serde_json::json!({"type":"prompt","id":"after","text":"second"}),
            serde_json::json!({"type":"command","id":"effort","text":"/reasoning"}),
            serde_json::json!({"type":"shutdown","id":"shutdown"}),
        ],
    );
    let reasoning = responses.iter().find(|r| r["id"] == "reasoning").unwrap();
    assert_eq!(reasoning["success"], true, "{reasoning}");
    assert_eq!(reasoning["data"]["reasoning_effort"], "high");
    let timeout = std::time::Duration::from_secs(10);
    let before = requests.recv_timeout(timeout).unwrap();
    let after = requests.recv_timeout(timeout).unwrap();
    server.join().unwrap();
    assert!(before["reasoning"]["effort"].is_null(), "{before}");
    assert_eq!(after["reasoning"]["effort"], "high", "{after}");
    let effort = responses.iter().find(|r| r["id"] == "effort").unwrap();
    assert_eq!(effort["data"]["reasoning_effort"], "high", "{effort}");
}

#[test]
fn retired_command_never_falls_through_to_matching_prompt_template() {
    let dir = tempdir().unwrap();
    let templates_dir = dir.path().join("prompts");
    std::fs::create_dir_all(&templates_dir).unwrap();
    std::fs::write(templates_dir.join("goal.md"), "shadow goal template $1").unwrap();
    std::fs::write(templates_dir.join("custom.md"), "ordinary custom template").unwrap();

    let mut agent = Agent::with_echo(
        SessionStore::open_in_workspace(dir.path().join("session.jsonl"), dir.path()).unwrap(),
    );
    let paths = zenpi::resource_loader::ResourcePaths {
        user_skills: dir.path().join("no-user-skills"),
        project_skills: dir.path().join("no-project-skills"),
        skill_paths: Vec::new(),
        user_templates: dir.path().join("no-user-templates"),
        project_templates: templates_dir,
        template_paths: Vec::new(),
        text_resources: Vec::new(),
    };
    agent.restore_resources(paths, || false).unwrap();

    assert_eq!(
        zenpi::slash_actions::route_input_for_agent(&agent, "/goal shadow"),
        Err(SlashError::RetiredCommand("goal"))
    );
    assert_eq!(
        zenpi::slash_actions::route_input_for_agent(&agent, "/custom"),
        Ok(InputRoute::Prompt("/custom".into()))
    );
}
