use serde_json::Value;
use std::io::Cursor;
#[path = "support/sequential_host.rs"]
mod sequential_host;
mod support;
use sequential_host::run_headless_sequential;

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tempfile::tempdir;
use zenpi::{
    approval::{ApprovalDecision, ApprovalMode, ApprovalPolicy},
    backend::{Backend, BackendError, Completion, CompletionRequest, ProviderEvent},
    core::{Agent, Turn, TurnRole},
    protocol::parse_line,
    session::{InterruptedOperation, OperationKind, SessionStore},
    tools::{SideEffectPolicy, ToolCall, ToolContext, ToolRegistry},
};

fn json_lines(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[cfg(unix)]
#[test]
fn mailbox_retirement_is_confirmed_and_owned_in_both_hosts() {
    use zenpi::{
        session::SessionMailbox,
        tui::{TuiState, dispatch_slash_command},
    };
    let dir = tempdir().unwrap();
    let active = dir.path().join("active.jsonl");
    let recipient_path = dir.path().join("recipient.jsonl");
    let sender = SessionStore::open(&active).unwrap();
    let recipient = SessionStore::open(&recipient_path).unwrap();
    let mailbox = SessionMailbox::open(&recipient_path).unwrap();
    mailbox
        .enqueue(
            &sender,
            "pending",
            serde_json::json!({"work":true}),
            1000,
            1,
        )
        .unwrap();
    let command = format!(
        "/session retire-mailbox '{}' --yes",
        recipient_path.display()
    );
    let agent = Agent::new(sender, Box::new(NoControlProvider));
    let mut state = TuiState::default();
    let parsed = zenpi::slash::parse(&command).unwrap().unwrap();
    dispatch_slash_command(parsed.clone(), &mut state, None);
    assert!(
        mailbox.path().exists(),
        "an unowned TUI cannot retire mailboxes"
    );
    let input = [
        serde_json::json!({"type":"command","id":"unconfirmed","text":command.trim_end_matches(" --yes")}),
        serde_json::json!({"type":"command","id":"retire","text":command}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input, &mut output).unwrap();
    let records = json_lines(&output);
    assert_eq!(
        records.iter().find(|r| r["id"] == "unconfirmed").unwrap()["success"],
        false
    );
    assert_eq!(
        records.iter().find(|r| r["id"] == "retire").unwrap()["success"],
        true
    );
    assert!(!mailbox.path().exists());
    // The host released the session on EOF; the TUI owner reopens it.
    let mut agent = Agent::new(
        SessionStore::open(&active).unwrap(),
        Box::new(NoControlProvider),
    );
    dispatch_slash_command(parsed, &mut state, Some(&mut agent));
    assert!(!mailbox.path().exists());
    assert_eq!(
        SessionStore::open_existing(recipient.path())
            .unwrap()
            .events()
            .iter()
            .filter(|e| e["type"] == "mailbox_retired")
            .count(),
        1
    );
    assert!(agent.session().turns().is_empty());
}

#[test]
fn resumed_session_replays_old_status_ids_but_fresh_ids_inspect_current_history() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("source.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&source).unwrap());
    let mut first_output = Vec::new();
    run_headless_sequential(
        agent,
        concat!(
            "{\"type\":\"status\",\"id\":\"old-status\"}\n",
            "{\"type\":\"prompt\",\"id\":\"prompt\",\"text\":\"persist once\"}\n"
        ),
        &mut first_output,
    )
    .unwrap();
    let first = json_lines(&first_output);
    let old_status = first.iter().find(|r| r["id"] == "old-status").unwrap();
    assert_eq!(old_status["data"]["session"]["turn_count"], 0);

    let agent = Agent::new(
        SessionStore::open(dir.path().join("new.jsonl")).unwrap(),
        Box::new(NoControlProvider),
    );
    let input = [
        serde_json::json!({"type":"resume", "id":"resume", "path":source}),
        serde_json::json!({"type":"status", "id":"old-status"}),
        serde_json::json!({"type":"status", "id":"fresh-status"}),
        serde_json::json!({"type":"shutdown", "id":"stop-after-resume"}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let output = SharedWriter::default();
    let captured = output.clone();
    zenpi::headless::run_async_streams(agent, Cursor::new(input), output).unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    let response = |id| {
        records
            .iter()
            .find(|r| r["type"] == "response" && r["id"] == id)
            .unwrap()
    };
    assert_eq!(response("old-status"), old_status);
    assert_eq!(response("fresh-status")["data"]["session"]["turn_count"], 2);
    assert_eq!(
        response("fresh-status")["data"]["session"],
        response("resume")["data"]["session"]
    );
    assert_eq!(
        SessionStore::open_existing(&source).unwrap().turns().len(),
        2
    );
}

#[test]
fn recovery_slash_is_durable_confirmed_and_never_dispatches_retry() {
    for decision in ["retry", "abandon"] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("recovery.jsonl");
        let mut store = SessionStore::open(&path).unwrap();
        store
            .begin_operation(&InterruptedOperation {
                operation_id: "uncertain-request".into(),
                kind: OperationKind::Provider,
                turn_id: "old-turn".into(),
                retry_requires_confirmation: true,
            })
            .unwrap();
        let agent = Agent::with_echo(store);
        let requests = [
            serde_json::json!({"type":"command","id":"inspect","text":"/recovery inspect"}),
            serde_json::json!({"type":"command","id":"refuse","text":format!("/recovery {decision} uncertain-request")}),
            serde_json::json!({"type":"command","id":"decide","text":format!("/recovery {decision} uncertain-request --yes")}),
            serde_json::json!({"type":"command","id":"duplicate","text":format!("/recovery {decision} uncertain-request --yes")}),
            serde_json::json!({"type":"command","id":"after","text":"/recovery inspect"}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
        let mut output = Vec::new();
        run_headless_sequential(agent, requests, &mut output).unwrap();
        let records = json_lines(&output);
        let response = |id| {
            records
                .iter()
                .find(|value| value["type"] == "response" && value["id"] == id)
                .unwrap()
        };
        assert_eq!(response("inspect")["data"]["pending_count"], 1);
        assert_eq!(response("refuse")["success"], false);
        assert_eq!(response("decide")["success"], true);
        assert_eq!(response("decide")["data"]["execution_started"], false);
        assert_eq!(response("duplicate")["success"], true);
        assert_eq!(response("after")["data"]["pending_count"], 0);
        let restored = SessionStore::open_existing(&path).unwrap();
        assert!(
            restored.turns().is_empty(),
            "retry decision must not submit a prompt"
        );
        assert!(restored.operation_recovery().is_empty());
        assert_eq!(
            restored
                .events()
                .iter()
                .filter(|e| e["type"] == "operation_recovery_decided")
                .count(),
            1
        );
    }
}

#[test]
fn user_shell_echo_is_explicit_and_does_not_call_provider() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("user-shell.jsonl");
    let mut agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Always,
        per_tool: [("user_shell".to_owned(), ApprovalDecision::Allow)]
            .into_iter()
            .collect(),
        ..ApprovalPolicy::default()
    });
    let mut output = Vec::new();
    run_headless_sequential(agent,
            b"{\"schema_version\":2,\"type\":\"user_shell\",\"id\":\"echo\",\"text\":\"!echo hello\"}\n",
        &mut output,
    )
    .unwrap();
    let records = json_lines(&output);
    let response = records
        .iter()
        .find(|record| record["type"] == "response")
        .unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["origin"], "user_shell");
    assert_eq!(response["data"]["exit_code"], 0);
    assert!(
        response["data"]["stdout"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
    assert!(
        !records
            .iter()
            .any(|record| record["type"] == "provider_request")
    );
}

#[test]
fn async_user_shell_runs_through_bounded_runtime_and_shutdown() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("async-user-shell.jsonl");
    let mut agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Always,
        per_tool: [("user_shell".to_owned(), ApprovalDecision::Allow)]
            .into_iter()
            .collect(),
        ..ApprovalPolicy::default()
    });
    let output = SharedWriter::default();
    let captured = output.clone();
    zenpi::headless::run_async_streams(
        agent,
        Cursor::new(
            b"{\"schema_version\":2,\"type\":\"user_shell\",\"id\":\"echo\",\"text\":\"!echo async\"}\n",
        ),
        output,
    )
    .unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    let response = records
        .iter()
        .find(|record| record["id"] == "echo")
        .unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["origin"], "user_shell");
    assert!(
        response["data"]["stdout"]
            .as_str()
            .unwrap()
            .contains("async")
    );
}

#[test]
fn reconnect_restores_terminal_events_ack_and_monotonic_sequence() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("durable.jsonl");
    let prompt = b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"once\",\"text\":\"hello\"}\n";
    let mut original = Vec::new();
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    run_headless_sequential(agent, prompt, &mut original).unwrap();
    let original = json_lines(&original);
    let terminal = original
        .iter()
        .find(|record| record["type"] == "response")
        .unwrap();
    let events: Vec<_> = original
        .iter()
        .filter(|record| record["type"] == "event")
        .cloned()
        .collect();
    let store = SessionStore::open(&path).unwrap();
    let cursor = serde_json::json!({"session_id": store.session_id(), "next_sequence": store.next_sequence()});
    drop(store);
    let before = fs::read(&path).unwrap();
    let ack = serde_json::json!({"schema_version":2,"type":"checkpoint","id":"ack","checkpoint":{"action":"acknowledge","cursor":cursor}});
    let mut input = prompt.to_vec();
    input.extend_from_slice(
        b"{\"schema_version\":2,\"type\":\"resume\",\"id\":\"replay\",\"from_sequence\":0}\n",
    );
    input.extend_from_slice(format!("{ack}\n").as_bytes());
    let agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(NoControlProvider),
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input, &mut output).unwrap();
    let records = json_lines(&output);
    assert_eq!(&records[0], terminal);
    assert_eq!(
        records
            .iter()
            .filter(|record| record["type"] == "event")
            .cloned()
            .collect::<Vec<_>>(),
        events
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(NoControlProvider),
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, b"{\"schema_version\":2,\"type\":\"checkpoint\",\"id\":\"inspect\",\"checkpoint\":{\"action\":\"inspect\"}}\n", &mut output).unwrap();
    let record = &json_lines(&output)[0];
    assert_eq!(
        record["data"]["acknowledged_next_sequence"],
        cursor["next_sequence"]
    );
    assert_eq!(record["data"]["transport"]["owner_epoch"], 3);
    assert_eq!(
        record["data"]["transport"]["next_sequence"]
            .as_u64()
            .unwrap(),
        events.last().unwrap()["sequence"].as_u64().unwrap() + 1
    );
}

struct FailWire {
    terminal_only: bool,
}
impl Write for FailWire {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.terminal_only
            || serde_json::from_slice::<Value>(bytes).unwrap()["type"] == "response"
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "fixture disconnected",
            ))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn disconnected_wire_preserves_unknown_or_completed_outcome_without_retry() {
    for terminal_only in [false, true] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("disconnect.jsonl");
        let input =
            b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"once\",\"text\":\"hello\"}\n";
        let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
        assert!(
            zenpi::headless::run_async_streams(
                agent,
                Cursor::new(input),
                FailWire { terminal_only }
            )
            .is_err()
        );
        let before = fs::read(&path).unwrap();
        let agent = Agent::new(
            SessionStore::open(&path).unwrap(),
            Box::new(NoControlProvider),
        );
        let mut output = Vec::new();
        run_headless_sequential(agent, input, &mut output).unwrap();
        let record = &json_lines(&output)[0];
        if terminal_only {
            assert_eq!(record["success"], true);
        } else {
            assert_eq!(record["code"], "unknown_outcome");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[test]
fn stale_session_writers_are_rejected_without_duplicate_sequences() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("writers.jsonl");
    let mut first = SessionStore::open(&path).unwrap();
    let mut stale = SessionStore::open(&path).unwrap();
    first
        .append_event(serde_json::json!({"type":"first"}))
        .unwrap();
    let before = fs::read(&path).unwrap();
    assert!(
        stale
            .append_event(serde_json::json!({"type":"stale"}))
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let mut fresh = SessionStore::open(&path).unwrap();
    fresh
        .append_event(serde_json::json!({"type":"fresh"}))
        .unwrap();
    assert_eq!(fresh.next_sequence(), 3);
    assert!(
        SessionStore::open_existing(path)
            .unwrap()
            .recovery_warnings()
            .is_empty()
    );
}

struct ReconnectCrashBackend {
    marker: PathBuf,
}
impl Backend for ReconnectCrashBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        fs::write(&self.marker, b"provider entered").unwrap();
        thread::sleep(Duration::from_secs(30));
        panic!("parent failed to kill reconnect fixture")
    }
    fn name(&self) -> &str {
        "reconnect-crash-fixture"
    }
}

#[test]
fn reconnect_process_fixture() {
    let Some(path) = std::env::var_os("ZENPI_TEST_RECONNECT_CHILD_PATH") else {
        return;
    };
    let path = PathBuf::from(path);
    let mode = std::env::var("ZENPI_TEST_RECONNECT_CHILD_MODE").unwrap();
    if mode == "probe" {
        let mut store = SessionStore::open(&path).unwrap();
        assert!(
            store
                .append_event(serde_json::json!({"type":"must-not-write"}))
                .is_err()
        );
        let agent = Agent::new(store, Box::new(NoControlProvider));
        assert!(zenpi::headless::run_async_streams(agent, Cursor::new(b""), Vec::new()).is_err());
    } else {
        let backend = ReconnectCrashBackend {
            marker: path.with_extension("ready"),
        };
        let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(backend));
        run_headless_sequential(
            agent,
            b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"killed\",\"text\":\"once\"}\n",
            &mut Vec::new(),
        )
        .unwrap();
    }
}

#[test]
fn cross_process_owner_lock_survives_contention_and_releases_after_kill() {
    use std::process::{Command, Stdio};
    let directory = tempdir().unwrap();
    let path = directory.path().join("kill.jsonl");
    let command = |mode: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "reconnect_process_fixture", "--nocapture"])
            .env("ZENPI_TEST_RECONNECT_CHILD_PATH", &path)
            .env("ZENPI_TEST_RECONNECT_CHILD_MODE", mode);
        command
    };
    let mut child = command("hold")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !path.with_extension("ready").exists() && started.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    let ready = path.with_extension("ready").exists();
    let probe = if ready {
        Some(command("probe").output().unwrap())
    } else {
        None
    };
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ready, "child did not reach the reserved provider boundary");
    let probe = probe.unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(NoControlProvider),
    );
    let mut output = Vec::new();
    run_headless_sequential(
        agent,
        b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"killed\",\"text\":\"once\"}\n",
        &mut output,
    )
    .unwrap();
    assert_eq!(json_lines(&output)[0]["code"], "unknown_outcome");
    assert!(
        SessionStore::open(&path)
            .unwrap()
            .recovery_warnings()
            .is_empty()
    );
}

#[test]
fn checkpoint_pages_and_mailbox_are_local_durable_and_addressed() {
    let directory = tempdir().unwrap();
    let source_path = directory.path().join("sender.jsonl");
    let recipient_path = directory.path().join("recipient.jsonl");
    let mut recipient = SessionStore::open(&recipient_path).unwrap();
    recipient
        .append_event(serde_json::json!({"type":"fixture"}))
        .unwrap();
    let recipient_id = recipient.session_id().to_owned();
    drop(recipient);
    let send = serde_json::json!({"schema_version":2,"type":"mailbox","id":"send","mailbox":{"action":"send","recipient_session_id":recipient_id,"message_id":"work","text":"inspect this","ttl_ms":60000}});
    let sender = Agent::new(
        SessionStore::open(&source_path).unwrap(),
        Box::new(NoControlProvider),
    );
    let mut output = Vec::new();
    run_headless_sequential(sender, format!("{send}\n"), &mut output).unwrap();
    let send_response = &json_lines(&output)[0];
    assert_eq!(send_response["success"], true, "{send_response}");
    let message_id = send_response["data"]["message_id"].as_str().unwrap();
    let requests = [
        serde_json::json!({"schema_version":2,"type":"mailbox","id":"receive","mailbox":{"action":"receive","after_sequence":0,"limit":128}}),
        serde_json::json!({"schema_version":2,"type":"mailbox","id":"claim","mailbox":{"action":"claim","message_id":message_id}}),
        serde_json::json!({"schema_version":2,"type":"mailbox","id":"complete","mailbox":{"action":"complete","message_id":message_id,"outcome":"succeeded","result":"reviewed"}}),
        serde_json::json!({"schema_version":2,"type":"checkpoint","id":"page","checkpoint":{"action":"replay","cursor":{"session_id":recipient_id,"next_sequence":0},"limit":1}}),
    ];
    let recipient = Agent::new(
        SessionStore::open(&recipient_path).unwrap(),
        Box::new(NoControlProvider),
    );
    let input = requests
        .iter()
        .map(|request| format!("{request}\n"))
        .collect::<String>();
    let mut output = Vec::new();
    run_headless_sequential(recipient, input, &mut output).unwrap();
    let records = json_lines(&output);
    assert!(
        records.iter().all(|record| record["success"] == true),
        "{records:?}"
    );
    assert_eq!(records[0]["data"]["messages"][0]["message_id"], message_id);
    assert_eq!(records[2]["data"]["message"]["status"], "succeeded");
    assert_eq!(records[3]["data"]["records"].as_array().unwrap().len(), 1);
    assert_eq!(records[3]["data"]["cursor"]["next_sequence"], 1);
    assert_eq!(records[3]["data"]["has_more"], true);

    let sender = Agent::new(
        SessionStore::open_existing(&source_path).unwrap(),
        Box::new(NoControlProvider),
    );
    let mut reply_output = Vec::new();
    run_headless_sequential(sender,
            b"{\"schema_version\":2,\"type\":\"mailbox\",\"id\":\"reply\",\"mailbox\":{\"action\":\"receive\",\"after_sequence\":0,\"limit\":128}}\n",
        &mut reply_output,
    )
    .unwrap();
    let reply_records = json_lines(&reply_output);
    assert_eq!(reply_records[0]["success"], true);
    assert_eq!(
        reply_records[0]["data"]["messages"][0]["message"]["payload"]["in_reply_to"],
        message_id
    );
}

/// Keep the first provider call open until the host sends a cancellation. The
/// deterministic boundary lets the burst shutdown regression prove that an
/// already-admitted steer is promoted before runtime shutdown is submitted.
struct BurstSteerBackend {
    calls: AtomicUsize,
    first_started: mpsc::SyncSender<()>,
    cancellation_seen: mpsc::SyncSender<()>,
}

struct SlowEofBackend;

impl Backend for SlowEofBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        thread::sleep(Duration::from_millis(400));
        Ok(Completion::text("drained after eof"))
    }

    fn name(&self) -> &str {
        "slow-eof-fixture"
    }
}

struct EofApprovalBackend {
    calls: AtomicUsize,
}

impl Backend for EofApprovalBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Completion {
                content: String::new(),
                usage: None,
                model: None,
                tool_calls: vec![ToolCall {
                    id: "eof-write".into(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({
                        "path": "must-not-exist.txt",
                        "content": "denied after EOF",
                    }),
                }],
                response_id: None,
                refusal: None,
                annotations: Vec::new(),
                ..Completion::default()
            })
        } else {
            Ok(Completion::text("write denied safely"))
        }
    }

    fn name(&self) -> &str {
        "eof-approval-fixture"
    }
}

impl Backend for BurstSteerBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Ok(Completion::text("unused"))
    }

    fn complete_with_control(
        &self,
        _: CompletionRequest<'_>,
        cancelled: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        if call == 0 {
            let _ = self.first_started.send(());
            loop {
                if cancelled() {
                    let _ = self.cancellation_seen.send(());
                    return Err(BackendError::Cancelled);
                }
                thread::yield_now();
            }
        }
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        sink(ProviderEvent::TextDelta {
            delta: "steered answer".into(),
        })?;
        sink(ProviderEvent::Completed {
            response_id: None,
            model: None,
        })?;
        Ok(Completion::text("steered answer"))
    }

    fn name(&self) -> &str {
        "burst-steer-fixture"
    }
}

#[test]
fn malformed_frame_isolated_from_all_commands() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("wire.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let input = b"{bad}\n{\"type\":\"prompt\",\"id\":\"p\",\"text\":\"a\\u2028b\",\"mode\":\"start_if_idle\"}\n{\"type\":\"status\",\"id\":\"s\"}\n{\"type\":\"handoff\",\"id\":\"h\",\"to\":\"worker\",\"summary\":\"ready\",\"artifacts\":[\"Docs/plan.md\"]}\n{\"type\":\"shutdown\",\"id\":\"q\"}\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input, &mut output).unwrap();
    let records = json_lines(&output);
    assert!(records.iter().any(|v| v["success"] == false));
    for id in ["p", "s", "h", "q"] {
        assert!(
            records
                .iter()
                .any(|v| v["id"] == id && v["success"] == true)
        );
    }
    let journal = json_lines(&std::fs::read(&path).unwrap());
    assert!(journal.iter().any(|v| v["kind"] == "handoff_record"));
    let seq: Vec<u64> = journal.iter().map(|v| v["seq"].as_u64().unwrap()).collect();
    assert!(seq.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn status_snapshots_redact_session_paths_in_sync_and_async_hosts() {
    let dir = tempdir().unwrap();

    let sync_path = dir.path().join("sync-status.jsonl");
    let sync_agent = Agent::with_echo(SessionStore::open(&sync_path).unwrap());
    let mut sync_output = Vec::new();
    run_headless_sequential(sync_agent,
            b"{\"type\":\"status\",\"id\":\"sync-status\"}\n{\"type\":\"shutdown\",\"id\":\"sync-stop\"}\n",
        &mut sync_output,
    )
    .unwrap();
    let sync_records = json_lines(&sync_output);
    let sync_status = sync_records
        .iter()
        .find(|record| record["id"] == "sync-status")
        .unwrap();
    assert_eq!(
        sync_status["data"]["session"]["path"],
        "<session:sync-status.jsonl>"
    );
    assert!(
        !sync_status
            .to_string()
            .contains(dir.path().to_string_lossy().as_ref())
    );

    let async_path = dir.path().join("async-status.jsonl");
    let async_agent = Agent::with_echo(SessionStore::open(&async_path).unwrap());
    let async_input = Cursor::new(
        b"{\"type\":\"status\",\"id\":\"async-status\"}\n{\"type\":\"shutdown\",\"id\":\"async-stop\"}\n",
    );
    let async_output = SharedWriter::default();
    let captured = async_output.clone();
    zenpi::headless::run_async_streams(async_agent, async_input, async_output).unwrap();
    let async_records = json_lines(&captured.0.lock().unwrap());
    let async_status = async_records
        .iter()
        .find(|record| record["id"] == "async-status")
        .unwrap();
    assert_eq!(
        async_status["data"]["session"]["path"],
        "<session:async-status.jsonl>"
    );
    assert!(
        !async_status
            .to_string()
            .contains(dir.path().to_string_lossy().as_ref())
    );
}

#[test]
fn async_eof_drains_an_admitted_slow_prompt_instead_of_cancelling_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("slow-eof.jsonl");
    let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(SlowEofBackend));
    let output = SharedWriter::default();
    let captured = output.clone();

    zenpi::headless::run_async_streams(
        agent,
        Cursor::new(
            b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"slow\",\"text\":\"finish me\"}\n",
        ),
        output,
    )
    .unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    let response = records
        .iter()
        .find(|record| record["type"] == "response" && record["id"] == "slow")
        .unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(
        response["data"]["assistant"]["content"],
        "drained after eof"
    );
    assert!(!records.iter().any(|record| {
        record["event"]["type"] == "cancel_requested" || record["code"] == "backend_cancelled"
    }));
    let journal = json_lines(&fs::read(path).unwrap());
    assert!(journal.iter().any(|record| {
        record["kind"] == "turn"
            && record["turn"]["role"] == "assistant"
            && record["turn"]["content"] == "drained after eof"
    }));
}

#[test]
fn async_eof_denies_unanswerable_side_effect_approval_without_hanging() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("eof-approval.jsonl");
    let mut agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(EofApprovalBackend {
            calls: AtomicUsize::new(0),
        }),
    );
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Always,
        ..ApprovalPolicy::default()
    });
    let output = SharedWriter::default();
    let captured = output.clone();

    zenpi::headless::run_async_streams(
        agent,
        Cursor::new(
            b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"approval\",\"text\":\"write it\"}\n",
        ),
        output,
    )
    .unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    let approval_event = records
        .iter()
        .find(|record| record["type"] == "event" && record["event"]["type"] == "approval_request")
        .expect("missing approval request event");
    assert_eq!(approval_event["event"]["block"]["kind"], "approval");
    assert_eq!(approval_event["event"]["block"]["state"], "pending");
    assert_eq!(
        approval_event["event"]["block"]["approval_id"],
        approval_event["event"]["approval"]["request_id"]
    );
    assert_eq!(
        approval_event["event"]["block"]["tool"],
        approval_event["event"]["approval"]["tool"]
    );
    let response = records
        .iter()
        .find(|record| record["type"] == "response" && record["id"] == "approval")
        .unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(
        response["data"]["assistant"]["content"],
        "write denied safely"
    );
    assert!(!dir.path().join("must-not-exist.txt").exists());
    let journal = json_lines(&fs::read(path).unwrap());
    assert!(journal.iter().any(|record| {
        record["kind"] == "turn"
            && record["turn"]["role"] == "tool"
            && record["turn"]["content"].as_str().is_some_and(|content| {
                content.contains("policy_denied")
                    && content.contains("approval denied or cancelled")
            })
    }));
}

#[test]
fn resume_path_rejects_missing_journals_without_creating_them() {
    let dir = tempdir().unwrap();
    let missing_sync = dir.path().join("missing-sync.jsonl");
    let active_sync = dir.path().join("active-sync.jsonl");
    let sync_agent = Agent::with_echo(SessionStore::open(&active_sync).unwrap());
    let sync_input = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "resume",
            "id": "resume-sync",
            "path": missing_sync.display().to_string(),
        }),
        serde_json::json!({"type":"shutdown","id":"shutdown-sync"}),
    );
    let mut sync_output = Vec::new();
    run_headless_sequential(sync_agent, sync_input.into_bytes(), &mut sync_output).unwrap();
    let sync_records = json_lines(&sync_output);
    let sync_resume = sync_records
        .iter()
        .find(|record| record["id"] == "resume-sync")
        .unwrap();
    assert_eq!(sync_resume["success"], false);
    assert_eq!(sync_resume["code"], "session_path_denied");
    assert!(!missing_sync.exists());

    let missing_async = dir.path().join("missing-async.jsonl");
    let active_async = dir.path().join("active-async.jsonl");
    let async_agent = Agent::with_echo(SessionStore::open(&active_async).unwrap());
    let async_input = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "resume",
            "id": "resume-async",
            "path": missing_async.display().to_string(),
        }),
        serde_json::json!({"type":"shutdown","id":"shutdown-async"}),
    );
    let async_output = SharedWriter::default();
    let captured = async_output.clone();
    zenpi::headless::run_async_streams(
        async_agent,
        Cursor::new(async_input.into_bytes()),
        async_output,
    )
    .unwrap();
    let async_records = json_lines(&captured.0.lock().unwrap());
    let async_resume = async_records
        .iter()
        .find(|record| record["id"] == "resume-async")
        .unwrap();
    assert_eq!(async_resume["success"], false);
    assert_eq!(async_resume["code"], "session_path_denied");
    assert!(!missing_async.exists());

    for (name, contents) in [("plain.txt", "not a zenpi journal\n"), ("empty.jsonl", "")] {
        let path = dir.path().join(name);
        fs::write(&path, contents).unwrap();
        let before = fs::read(&path).unwrap();
        let active = dir.path().join(format!("active-{name}.jsonl"));
        let agent = Agent::with_echo(SessionStore::open(&active).unwrap());
        let input = format!(
            "{}\n{}\n",
            serde_json::json!({"type":"resume","id":"bad-existing","path":path}),
            serde_json::json!({"type":"shutdown","id":"done"}),
        );
        let mut output = Vec::new();
        run_headless_sequential(agent, input.into_bytes(), &mut output).unwrap();
        let response = json_lines(&output)
            .into_iter()
            .find(|record| record["id"] == "bad-existing")
            .unwrap();
        assert_eq!(response["success"], false);
        assert!(matches!(
            response["code"].as_str(),
            Some("agent_error") | Some("session_error")
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[cfg(unix)]
#[test]
fn shutdown_promotes_a_steer_admitted_before_the_shutdown_frame() {
    let (first_started_tx, first_started_rx) = mpsc::sync_channel(1);
    let (cancellation_seen_tx, cancellation_seen_rx) = mpsc::sync_channel(1);
    let backend = BurstSteerBackend {
        calls: AtomicUsize::new(0),
        first_started: first_started_tx,
        cancellation_seen: cancellation_seen_tx,
    };
    let dir = tempdir().unwrap();
    let path = dir.path().join("burst-steer.jsonl");
    let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(backend));
    let (mut input_writer, input_reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, input_reader, output).unwrap();
    });

    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"type":"prompt","id":"burst-prompt","text":"first"})
    )
    .unwrap();
    first_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first provider call did not start");
    // These frames intentionally arrive back-to-back. The steer is accepted
    // into the host's deferred queue, then shutdown establishes its boundary
    // before the scheduler can finish the cancel/reissue pair.
    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"type":"steer","id":"burst-steer","text":"second"})
    )
    .unwrap();
    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"type":"shutdown","id":"burst-shutdown"})
    )
    .unwrap();
    cancellation_seen_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("accepted steer never cancelled the active request");
    drop(input_writer);
    host.join().unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    let prompt = records
        .iter()
        .find(|record| record["id"] == "burst-prompt" && record["type"] == "response")
        .unwrap();
    assert_eq!(prompt["success"], false);
    assert_eq!(prompt["code"], "backend_cancelled");
    let steer = records
        .iter()
        .find(|record| record["id"] == "burst-steer" && record["type"] == "response")
        .unwrap();
    assert_eq!(steer["success"], true);
    assert_eq!(steer["data"]["assistant"]["content"], "steered answer");
    assert!(
        !records
            .iter()
            .any(|record| { record["id"] == "burst-steer" && record["code"] == "runtime_closed" })
    );
    let shutdown = records
        .iter()
        .find(|record| record["id"] == "burst-shutdown" && record["type"] == "response")
        .unwrap();
    assert_eq!(shutdown["success"], true);
    assert_eq!(shutdown["data"]["drained"], true);

    let session = SessionStore::open(path).unwrap();
    assert_eq!(
        session
            .turns()
            .iter()
            .filter(|turn| turn.role == zenpi::core::TurnRole::User)
            .count(),
        2
    );
    assert!(session.turns().iter().any(|turn| {
        turn.role == zenpi::core::TurnRole::Assistant && turn.content == "steered answer"
    }));
}

#[test]
#[cfg(unix)]
fn async_reader_bounds_overlong_and_invalid_frames_without_stopping() {
    use zenpi::protocol::MAX_LINE_BYTES;

    let dir = tempdir().unwrap();
    let path = dir.path().join("async-bounds.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, reader, output).unwrap();
    });

    let mut oversized = vec![b'x'; MAX_LINE_BYTES + 1];
    oversized.push(b'\n');
    writer.write_all(&oversized).unwrap();
    writer.write_all(b"\xff\n").unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"status","id":"status-after-invalid"})
    )
    .unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"shutdown","id":"shutdown-after-invalid"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    assert!(
        records
            .iter()
            .any(|record| { record["code"] == "line_too_long" && record["success"] == false })
    );
    assert!(
        records
            .iter()
            .any(|record| { record["code"] == "invalid_utf8" && record["success"] == false })
    );
    assert!(
        records
            .iter()
            .any(|record| { record["id"] == "status-after-invalid" && record["success"] == true })
    );
    assert!(
        records.iter().any(|record| {
            record["id"] == "shutdown-after-invalid" && record["success"] == true
        })
    );
}

#[test]
#[cfg(unix)]
fn async_recovery_event_does_not_overtake_turn_admission() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("recovery-order.jsonl");
    let mut store = SessionStore::open(&path).unwrap();
    store
        .begin_operation(&InterruptedOperation {
            operation_id: "tool-recovery-order".into(),
            kind: OperationKind::Tool,
            turn_id: "turn-recovery-order".into(),
            retry_requires_confirmation: true,
        })
        .unwrap();
    drop(store);
    // Preserve the startup warning, but explicitly abandon the interrupted
    // effect before requesting another model turn. A warning is not consent.
    let mut agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    agent
        .resolve_operation_recovery(
            "tool-recovery-order",
            zenpi::core::ToolRecoveryDecision::Abandon,
        )
        .unwrap();
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, reader, output).unwrap();
    });
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"prompt","id":"recovery-prompt","text":"hello"})
    )
    .unwrap();
    // EOF drains the admitted turn. Explicit shutdown is cancellation and
    // may legitimately prevent *any* provider event under parallel load.
    drop(writer);
    host.join().unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    let accepted = records
        .iter()
        .position(|record| record["type"] == "event" && record["event"]["type"] == "turn_accepted")
        .expect("missing turn admission event");
    let provider = records
        .iter()
        .position(|record| record["type"] == "event" && record["event"]["type"] == "text_delta")
        .expect("missing provider event");
    assert!(
        accepted < provider,
        "provider event overtook admission: {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|record| { record["type"] == "event" && record["event"]["type"] == "error" })
    );
    let provider_record = records
        .iter()
        .find(|record| record["type"] == "event" && record["event"]["type"] == "text_delta")
        .expect("provider event record");
    assert_eq!(provider_record["event"]["view"]["type"], "text_delta");
    assert_eq!(provider_record["event"]["view"]["schema_version"], 1);
    assert!(provider_record["event"]["view"]["turn_id"].is_string());
}

#[test]
fn unsupported_version_and_missing_id_are_rejected() {
    assert!(
        parse_line(r#"{"schema_version":3,"type":"status","id":"x"}"#)
            .unwrap()
            .into_command()
            .is_err()
    );
    assert!(
        parse_line(r#"{"type":"status"}"#)
            .unwrap()
            .into_command()
            .is_err()
    );
}

#[test]
fn approval_command_is_typed_and_bounded() {
    let command = parse_line(
        r#"{"type":"approve","id":"a","approval_id":"approval-call-1","decision":"allow","remember":true}"#,
    )
    .unwrap()
    .into_command()
    .unwrap();
    assert!(matches!(
        command,
        zenpi::protocol::Command::Approve {
            approval_id,
            decision: ApprovalDecision::Allow,
            remember: true,
        } if approval_id == "approval-call-1"
    ));
}

#[test]
fn sequential_steer_and_eof_are_safe_terminal_paths() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("steer-eof.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let input = b"{\"type\":\"prompt\",\"id\":\"p\",\"text\":\"hello\",\"mode\":\"start_if_idle\"}\n{\"type\":\"steer\",\"id\":\"s\",\"text\":\"follow-up\"}\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input, &mut output).unwrap();
    let records = json_lines(&output);
    assert!(
        records
            .iter()
            .any(|value| value["id"] == "p" && value["success"] == true)
    );
    assert!(
        records
            .iter()
            .any(|value| value["id"] == "s" && value["success"] == true)
    );
    // EOF closed the owner: a new writer can take the session lock.
    SessionStore::open(&path).unwrap();
}

#[test]
fn protocol_v2_accepts_resume_sequence_and_v1_remains_supported() {
    let v2 = parse_line(r#"{"schema_version":2,"type":"resume","id":"r2","from_sequence":7}"#)
        .unwrap()
        .into_command()
        .unwrap();
    assert!(matches!(
        v2,
        zenpi::protocol::Command::Resume {
            path: None,
            from_sequence: Some(7)
        }
    ));
    let v1 = parse_line(r#"{"schema_version":1,"type":"status","id":"r1"}"#)
        .unwrap()
        .into_command();
    assert!(v1.is_ok());
    let response =
        zenpi::protocol::StdioResponse::success(Some("r2".into()), "status", None).for_version(2);
    assert_eq!(response.schema_version, 2);
    assert!(parse_line(
        r#"{"schema_version":2,"type":"resume","id":"both","path":"other.jsonl","from_sequence":7}"#
    )
    .unwrap()
    .into_command()
    .is_err());
}

#[test]
fn session_control_requests_roundtrip_into_typed_commands() {
    use zenpi::protocol::{CheckpointRequest, Command, MailboxRequest};
    let payloads = [
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"inspect"}}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"acknowledge","cursor":{"session_id":"session-a","next_sequence":8}}}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"replay","cursor":{"session_id":"session-a","next_sequence":8},"limit":128}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"send","recipient_session_id":"session-b","message_id":"m1","text":"line one\nline two","ttl_ms":1000}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"receive","after_sequence":0,"limit":32}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"acknowledge","message_id":"m1"}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"claim","message_id":"m1"}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"complete","message_id":"m1","outcome":"succeeded","result":"done"}}),
        serde_json::json!({"type":"user_shell","text":"!echo 'hello' | wc -c"}),
        serde_json::json!({"type":"user_shell","text":"!"}),
    ];
    for (index, mut payload) in payloads.into_iter().enumerate() {
        payload["id"] = Value::String(format!("typed-{index}"));
        payload["schema_version"] = Value::from(2);
        let request = parse_line(&payload.to_string()).unwrap();
        let roundtrip = serde_json::to_string(&request).unwrap();
        assert_eq!(request, parse_line(&roundtrip).unwrap());
        let command = request.into_command().unwrap();
        match (index, command) {
            (0, Command::Checkpoint(CheckpointRequest::Inspect)) => {}
            (1, Command::Checkpoint(CheckpointRequest::Acknowledge { cursor })) => {
                assert_eq!(cursor.next_sequence, 8);
            }
            (2, Command::Checkpoint(CheckpointRequest::Replay { limit, .. })) => {
                assert_eq!(limit, 128);
            }
            (3, Command::Mailbox(MailboxRequest::Send { text, .. })) => {
                assert_eq!(text, "line one\nline two");
            }
            (4..=7, Command::Mailbox(_)) => {}
            (8..=9, Command::UserShell(shell)) => assert!(shell.input.starts_with('!')),
            (index, command) => panic!("unexpected typed command {index}: {command:?}"),
        }
    }
}

#[test]
fn session_control_validation_is_bounded_and_rejects_origin_confusion() {
    let payloads = [
        serde_json::json!({"type":"checkpoint"}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"replay","cursor":{"session_id":"s","next_sequence":0},"limit":0}}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"replay","cursor":{"session_id":"s","next_sequence":0},"limit":129}}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"acknowledge","cursor":{"session_id":"s\n","next_sequence":0}}}),
        serde_json::json!({"type":"checkpoint","checkpoint":{"action":"acknowledge","cursor":{"session_id":"s","next_sequence":u64::MAX}}}),
        serde_json::json!({"type":"mailbox"}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"send","recipient_session_id":"s","message_id":"m","text":"test","ttl_ms":0}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"send","recipient_session_id":"s","message_id":"m","text":"test","ttl_ms":zenpi::protocol::MAX_MAILBOX_TTL_MS + 1}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"send","recipient_session_id":"s","sender_session_id":"forged","message_id":"m","text":"test","ttl_ms":1}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"send","recipient_session_id":"s","message_id":"m","text":"x".repeat(zenpi::protocol::MAX_MAILBOX_TEXT_BYTES + 1),"ttl_ms":1}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"complete","message_id":"m","outcome":"success"}}),
        serde_json::json!({"type":"mailbox","mailbox":{"action":"claim","message_id":"\u{0}"}}),
        serde_json::json!({"type":"user_shell","text":"echo hello"}),
        serde_json::json!({"type":"user_shell","text":"!!echo hello"}),
        serde_json::json!({"type":"user_shell","text":"!echo \u{0}"}),
        serde_json::json!({"type":"user_shell","text":format!("!{}", "x".repeat(zenpi::protocol::MAX_USER_SHELL_BYTES))}),
        serde_json::json!({"type":"user_shell","text":"!echo hello","mode":"steer"}),
        serde_json::json!({"type":"user_shell","text":"!echo hello","expected_turn_id":"provider-turn"}),
    ];
    for (index, mut payload) in payloads.into_iter().enumerate() {
        payload["id"] = Value::String(format!("invalid-{index}"));
        payload["schema_version"] = Value::from(2);
        assert!(
            parse_line(&payload.to_string())
                .and_then(|request| request.into_command())
                .is_err(),
            "invalid control request was admitted: {payload}"
        );
    }
}

struct NoControlProvider;

impl Backend for NoControlProvider {
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        panic!("a session control request reached the provider")
    }

    fn name(&self) -> &str {
        "no-control-provider"
    }
}

#[test]
fn checkpoint_inspection_uses_persisted_journal_identity_not_transport_sequence() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("cursor.jsonl");
    let mut session = SessionStore::open(&path).unwrap();
    session
        .append_event(serde_json::json!({"type":"checkpoint-fixture"}))
        .unwrap();
    let expected_id = session.session_id().to_owned();
    let expected_sequence = session.next_sequence();
    drop(session);
    let agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(NoControlProvider),
    );
    let before = fs::read(&path).unwrap();
    let mut output = Vec::new();
    run_headless_sequential(agent, b"{\"schema_version\":2,\"type\":\"checkpoint\",\"id\":\"cursor\",\"checkpoint\":{\"action\":\"inspect\"}}\n",
        &mut output,
    ).unwrap();
    let records = json_lines(&output);
    let response = records
        .iter()
        .find(|record| record["id"] == "cursor")
        .unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["cursor"]["session_id"], expected_id);
    assert_eq!(
        response["data"]["cursor"]["next_sequence"],
        expected_sequence
    );
    assert_eq!(response["data"]["cursor_scope"], "session_journal");
    assert_eq!(response["data"]["reconnect_supported"], true);
    assert_eq!(response["data"]["acknowledgement_supported"], true);
    assert_eq!(
        response["data"]["transport"]["cursor_scope"],
        "outbound_events"
    );
    assert_eq!(response["data"]["transport"]["owner_epoch"], 1);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn unowned_session_controls_are_fail_closed_without_session_or_provider_effects() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("unowned.jsonl");
    let agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(NoControlProvider),
    );
    let before = fs::read(&path).unwrap();
    let input = concat!(
        "{\"schema_version\":2,\"type\":\"mailbox\",\"id\":\"mail\",\"mailbox\":{\"action\":\"send\",\"recipient_session_id\":\"other\",\"message_id\":\"m\",\"text\":\"private mail content\",\"ttl_ms\":1000}}\n",
        "{\"schema_version\":2,\"type\":\"checkpoint\",\"id\":\"ack\",\"checkpoint\":{\"action\":\"acknowledge\",\"cursor\":{\"session_id\":\"session\",\"next_sequence\":1}}}\n",
        "{\"schema_version\":2,\"type\":\"user_shell\",\"id\":\"shell\",\"text\":\"!echo private shell content\"}\n",
        "{\"schema_version\":1,\"type\":\"user_shell\",\"id\":\"shell-v1\",\"text\":\"!\"}\n",
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    {
        let (id, version) = ("shell", 2);
        let responses: Vec<_> = records
            .iter()
            .filter(|record| record["id"] == id && record["type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1);
        let response = responses[0];
        assert_eq!(response["schema_version"], version);
        assert_eq!(response["success"], false);
        assert_eq!(response["code"], "invalid_turn");
        assert!(response.get("data").is_none());
    }
    let help = records
        .iter()
        .find(|record| record["id"] == "shell-v1" && record["type"] == "response")
        .unwrap();
    assert_eq!(help["schema_version"], 1);
    assert_eq!(help["success"], true);
    assert_eq!(help["data"]["status"], "help");
    assert_eq!(help["data"]["execution_started"], false);
    let mail = records
        .iter()
        .find(|record| record["id"] == "mail")
        .unwrap();
    assert_eq!(mail["code"], "mailbox_error");
    let ack = records.iter().find(|record| record["id"] == "ack").unwrap();
    assert_eq!(ack["code"], "checkpoint_cursor_invalid");
    assert!(!String::from_utf8(output).unwrap().contains("private "));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(
        SessionStore::open_existing(&path)
            .unwrap()
            .turns()
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn session_controls_remain_readable_while_provider_is_in_flight() {
    let (first_started_tx, first_started_rx) = mpsc::sync_channel(1);
    let (cancellation_seen_tx, cancellation_seen_rx) = mpsc::sync_channel(1);
    let backend = BurstSteerBackend {
        calls: AtomicUsize::new(0),
        first_started: first_started_tx,
        cancellation_seen: cancellation_seen_tx,
    };
    let directory = tempdir().unwrap();
    let path = directory.path().join("inflight-controls.jsonl");
    let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(backend));
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host =
        thread::spawn(move || zenpi::headless::run_async_streams(agent, reader, output).unwrap());
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"provider","text":"wait"})
    )
    .unwrap();
    first_started_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    for value in [
        serde_json::json!({"schema_version":2,"type":"checkpoint","id":"inspect","checkpoint":{"action":"inspect"}}),
        serde_json::json!({"schema_version":2,"type":"mailbox","id":"mailbox","mailbox":{"action":"receive","after_sequence":0,"limit":1}}),
        serde_json::json!({"schema_version":2,"type":"user_shell","id":"shell","text":"!echo hi"}),
    ] {
        writeln!(writer, "{value}").unwrap();
    }
    wait_for_output(&captured, "\"type\":\"request_queued\"");
    let records = json_lines(&captured.0.lock().unwrap());
    for (id, code) in [("inspect", "agent_busy"), ("mailbox", "agent_busy")] {
        let responses: Vec<_> = records
            .iter()
            .filter(|record| record["id"] == id && record["type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["code"], code);
        assert_eq!(responses[0]["success"], false);
    }
    assert!(
        cancellation_seen_rx.try_recv().is_err(),
        "shell control steered/cancelled the provider"
    );
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"cancel","id":"cancel","target_id":"provider"})
    )
    .unwrap();
    cancellation_seen_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"stop"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    let shell = records
        .iter()
        .find(|record| record["id"] == "shell" && record["type"] == "response")
        .expect("queued shell must reach a terminal response");
    assert_eq!(shell["success"], false);
    assert_eq!(shell["code"], "invalid_turn");
}

#[test]
fn headless_slash_commands_are_control_plane_only() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("slash-command.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let input = concat!(
        "{\"type\":\"command\",\"id\":\"m\",\"text\":\"/model fixture\"}\n",
        "{\"type\":\"command\",\"id\":\"g\",\"text\":\"/goal keep bounded\"}\n",
        "{\"type\":\"command\",\"id\":\"s\",\"text\":\"/status\"}\n",
        "{\"type\":\"command\",\"id\":\"h\",\"text\":\"/history 3\"}\n",
        "{\"type\":\"command\",\"id\":\"c\",\"text\":\"/clear\"}\n",
        "{\"type\":\"command\",\"id\":\"r\",\"text\":\"/compete run-a\"}\n",
        "{\"type\":\"command\",\"id\":\"l\",\"text\":\"/loop repair item-a\"}\n",
        "{\"type\":\"command\",\"id\":\"e\",\"text\":\"/session export /private/secret.jsonl\"}\n",
        "{\"type\":\"command\",\"id\":\"bad\",\"text\":\"/does-not-exist\"}\n",
        "{\"type\":\"status\",\"id\":\"after\"}\n",
        "{\"type\":\"shutdown\",\"id\":\"q\"}\n",
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    for id in ["m", "s", "h", "c", "after", "q"] {
        assert!(
            records.iter().any(|record| {
                record["id"] == id && record["type"] == "response" && record["success"] == true
            }),
            "missing successful response for {id}"
        );
    }
    for id in ["g", "r", "l"] {
        let response = records.iter().find(|record| record["id"] == id).unwrap();
        assert_eq!(
            response["success"], false,
            "retired {id} was reported as success"
        );
        assert_eq!(response["code"], "retired_command");
    }
    let unsupported_session = records.iter().find(|record| record["id"] == "e").unwrap();
    assert_eq!(unsupported_session["success"], false);
    assert_eq!(unsupported_session["code"], "unsupported_command");
    assert!(records.iter().any(|record| {
        record["id"] == "bad"
            && record["type"] == "response"
            && record["success"] == false
            // Unknown names are resolved against templates/skills by the
            // runtime owner, which refuses them before any provider call.
            && record["code"] == "invalid_turn"
            && record["error"]
                .as_str()
                .is_some_and(|error| error.contains("unknown resource slash command"))
    }));
    assert!(
        unsupported_session["error"]
            .as_str()
            .unwrap()
            .contains("session export")
    );
    assert!(
        !unsupported_session
            .to_string()
            .contains("/private/secret.jsonl")
    );
    let session = SessionStore::open_existing(&path).unwrap();
    assert_eq!(session.turns().len(), 0, "slash input reached the model");
    assert_eq!(session.runtime_intents().len(), 0);
    let status = records.iter().find(|record| record["id"] == "s").unwrap();
    assert_eq!(status["data"]["model"], "fixture");
}

#[test]
fn headless_common_model_and_doctor_commands_are_redacted_and_local() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("common-slash.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let input = concat!(
        "{\"type\":\"command\",\"id\":\"models\",\"text\":\"/models\"}\n",
        "{\"type\":\"command\",\"id\":\"doctor\",\"text\":\"/doctor\"}\n",
        "{\"type\":\"command\",\"id\":\"help\",\"text\":\"/help model\"}\n",
        "{\"type\":\"shutdown\",\"id\":\"shutdown\"}\n",
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    let models = records
        .iter()
        .find(|record| record["id"] == "models")
        .unwrap();
    assert_eq!(models["success"], true);
    assert_eq!(models["data"]["command"], "models");
    assert_eq!(models["data"]["route"], "local");
    assert!(models["data"]["models"].is_array());
    let doctor = records
        .iter()
        .find(|record| record["id"] == "doctor")
        .unwrap();
    assert_eq!(doctor["success"], true);
    assert_eq!(doctor["data"]["command"], "doctor");
    assert_eq!(doctor["data"]["accepted"], true);
    assert!(doctor["data"]["checks"].is_object());
    assert!(!doctor.to_string().contains("OPENAI_API_KEY"));
    assert!(!doctor.to_string().contains("sk-"));
    let help = records
        .iter()
        .find(|record| record["id"] == "help")
        .unwrap();
    assert_eq!(help["success"], true);
    assert!(help["data"]["text"].as_str().unwrap().contains("/model"));
    assert_eq!(
        SessionStore::open_existing(&path).unwrap().turns().len(),
        0,
        "common slash commands reached model"
    );
}

#[test]
fn session_slash_list_and_open_use_real_session_owner_paths() {
    let dir = tempdir().unwrap();
    let source_path = dir.path().join("source.jsonl");
    let mut source = SessionStore::open(&source_path).unwrap();
    source
        .append_turn(Turn::new("source-user", TurnRole::User, "persisted"))
        .unwrap();
    drop(source);

    let active_path = dir.path().join("active.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&active_path).unwrap());
    let input = [
        serde_json::json!({"type":"command","id":"list","text":"/session list"}),
        serde_json::json!({
            "type":"command",
            "id":"open",
            "text":format!("/session open {}", source_path.display()),
        }),
        serde_json::json!({"type":"status","id":"status"}),
        serde_json::json!({"type":"shutdown","id":"shutdown"}),
    ]
    .into_iter()
    .map(|value| serde_json::to_string(&value).unwrap())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input.into_bytes(), &mut output).unwrap();
    let records = json_lines(&output);

    let listed = records
        .iter()
        .find(|record| record["id"] == "list")
        .unwrap();
    assert_eq!(listed["success"], true);
    assert_eq!(listed["data"]["action"], "list");
    assert!(listed["data"]["sessions"].is_array());

    let opened = records
        .iter()
        .find(|record| record["id"] == "open")
        .unwrap();
    assert_eq!(opened["success"], true);
    assert_eq!(opened["data"]["action"], "open");
    assert_eq!(opened["data"]["session"]["path"], "<session:source.jsonl>");
    assert!(
        !opened
            .to_string()
            .contains(dir.path().to_string_lossy().as_ref())
    );
    let status = records
        .iter()
        .find(|record| record["id"] == "status")
        .unwrap();
    assert_eq!(status["data"]["session"]["path"], "<session:source.jsonl>");
    assert_eq!(status["data"]["session"]["turn_count"], 1);
}

#[test]
fn headless_session_lifecycle_and_queue_slash_commands_use_typed_owner() {
    let dir = tempdir().unwrap();
    let active_path = dir.path().join("active.jsonl");
    let source_path = dir.path().join("source.jsonl");
    let recipient_path = dir.path().join("recipient.jsonl");
    let source = SessionStore::open(&source_path).unwrap();
    let recipient = SessionStore::open(&recipient_path).unwrap();
    let recipient_id = recipient.session_id().to_owned();
    drop(source);
    drop(recipient);
    let agent = Agent::with_echo(SessionStore::open(&active_path).unwrap());
    let input = [
        serde_json::json!({
            "type":"command",
            "id":"archive",
            "text":format!("/session archive {} --yes", source_path.display()),
        }),
        serde_json::json!({
            "type":"command",
            "id":"unarchive",
            "text":format!("/session unarchive {}", source_path.display()),
        }),
        serde_json::json!({
            "type":"command",
            "id":"queue",
            "text":format!(
                "/session queue {} {} request-1 1000 '{{\"text\":\"hello\"}}'",
                active_path.display(),
                recipient_path.display(),
            ),
        }),
        serde_json::json!({"type":"shutdown","id":"shutdown"}),
    ]
    .into_iter()
    .map(|value| serde_json::to_string(&value).unwrap())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input.into_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    for id in ["archive", "unarchive", "queue"] {
        let response = records.iter().find(|record| record["id"] == id).unwrap();
        assert_eq!(response["success"], true, "{id} should succeed");
        assert!(
            !response
                .to_string()
                .contains(dir.path().to_string_lossy().as_ref())
        );
    }
    assert_eq!(
        records
            .iter()
            .find(|record| record["id"] == "queue")
            .unwrap()["data"]["action"],
        "queue"
    );
    let recipient = SessionStore::open_existing(&recipient_path).unwrap();
    let mailbox = zenpi::session::SessionMailbox::open(&recipient_path).unwrap();
    let page = mailbox
        .list(&recipient, 0, 10, zenpi::session::unix_time_ms())
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].recipient_session_id, recipient_id);
}

#[test]
fn inspection_responses_redact_paths_and_reject_retired_domain_commands() {
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("inspection.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&session_path).unwrap());
    let domain_path = dir.path().join(zenpi::session::DOMAIN_STORE_FILE_NAME);
    assert!(
        !domain_path.exists(),
        "inspection must start without a legacy domain snapshot"
    );
    let input = concat!(
        "{\"type\":\"command\",\"id\":\"bp\",\"text\":\"/blueprint show\"}\n",
        "{\"type\":\"resources\",\"id\":\"res\",\"path\":\"src\"}\n",
        "{\"type\":\"command\",\"id\":\"escape\",\"text\":\"/blueprint put ../outside.json\"}\n",
        "{\"type\":\"shutdown\",\"id\":\"stop\"}\n",
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);

    let blueprint = records.iter().find(|record| record["id"] == "bp").unwrap();
    assert_eq!(blueprint["success"], false);
    assert_eq!(blueprint["code"], "retired_command");

    let resources = records.iter().find(|record| record["id"] == "res").unwrap();
    assert_eq!(resources["success"], true);
    assert_eq!(resources["data"]["workspace"]["root"], ".");

    let escape = records
        .iter()
        .find(|record| record["id"] == "escape")
        .unwrap();
    assert_eq!(escape["success"], false);
    assert_eq!(escape["code"], "retired_command");
    assert!(
        !domain_path.exists(),
        "retired commands must not create a legacy domain snapshot"
    );
}

#[cfg(unix)]
#[test]
fn async_shutdown_acknowledges_only_after_prior_turn_terminal_response() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("shutdown-order.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, reader, output).unwrap();
    });
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"prompt","id":"prompt","text":"hello"})
    )
    .unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"type":"shutdown","id":"shutdown"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    let prompt_terminal = records
        .iter()
        .position(|record| record["id"] == "prompt" && record["type"] == "response")
        .unwrap();
    let shutdown_terminal = records
        .iter()
        .position(|record| record["id"] == "shutdown" && record["type"] == "response")
        .unwrap();
    assert!(prompt_terminal < shutdown_terminal);
    assert_eq!(records[shutdown_terminal]["data"]["drained"], true);
    let accepted = records
        .iter()
        .position(|record| record["event"]["type"] == "turn_accepted")
        .unwrap();
    assert!(accepted < prompt_terminal);
}

#[test]
fn sequential_replay_and_control_idempotency_are_explicit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("replay.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let input = concat!(
        "{\"type\":\"prompt\",\"id\":\"p\",\"text\":\"hello\"}\n",
        "{\"type\":\"status\",\"id\":\"same-status\"}\n",
        "{\"type\":\"status\",\"id\":\"same-status\"}\n",
        "{\"schema_version\":2,\"type\":\"resume\",\"id\":\"replay\",\"from_sequence\":0}\n",
        "{\"type\":\"shutdown\",\"id\":\"stop\"}\n",
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);

    let statuses: Vec<&Value> = records
        .iter()
        .filter(|record| record["id"] == "same-status")
        .collect();
    assert_eq!(statuses.len(), 2);
    assert_eq!(
        statuses[0], statuses[1],
        "same ID must replay the same response"
    );

    let replay = records
        .iter()
        .find(|record| record["id"] == "replay" && record["type"] == "response")
        .expect("missing replay response");
    assert_eq!(replay["schema_version"], 2);
    assert!(replay["data"]["replayed"].as_u64().unwrap_or(0) > 0);
    assert!(records.iter().any(|record| record["type"] == "event"));
}

#[test]
fn in_flight_duplicate_request_id_is_suppressed_before_side_effects() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || -> Result<(), String> {
        let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let body = read_http_body(&mut stream)?;
        if body.to_string().contains("duplicate prompt") {
            return Err("duplicate prompt reached provider".into());
        }
        thread::sleep(Duration::from_millis(100));
        let payload = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"one answer\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"once\"}}\n\n";
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        thread::sleep(Duration::from_millis(100));
        if listener.accept().is_ok() {
            return Err("duplicate request opened a second provider connection".into());
        }
        Ok(())
    });
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("duplicate.jsonl");
    let backend = zenpi::backend::OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://127.0.0.1:{port}"),
        None,
        "mock-model",
        zenpi::backend::OpenAiWireApi::Responses,
    )
    .unwrap();
    let agent = Agent::new(
        SessionStore::open(&session_path).unwrap(),
        Box::new(backend),
    );
    let (mut writer, reader) = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    };
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, reader, output).unwrap();
    });
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"same","text":"original prompt"})
    )
    .unwrap();
    writeln!(writer, "{}", serde_json::json!({"schema_version":2,"type":"prompt","id":"same","text":"duplicate prompt"})).unwrap();
    wait_for_output(&captured, "one answer");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"stop"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();
    server.join().unwrap().unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    assert!(records.iter().any(|record| {
        record["id"] == "same" && record["code"] == "duplicate_request_in_flight"
    }));
    let session = SessionStore::open(session_path).unwrap();
    assert_eq!(
        session
            .turns()
            .iter()
            .filter(|turn| turn.role == zenpi::core::TurnRole::User)
            .count(),
        1
    );
}

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn async_runtime_lifecycle_events_are_correlated_ordered_and_replayable() {
    let (first_started_tx, first_started_rx) = mpsc::sync_channel(1);
    let (cancellation_seen_tx, cancellation_seen_rx) = mpsc::sync_channel(1);
    let backend = BurstSteerBackend {
        calls: AtomicUsize::new(0),
        first_started: first_started_tx,
        cancellation_seen: cancellation_seen_tx,
    };
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("runtime-lifecycle.jsonl");
    let agent = Agent::new(
        SessionStore::open(&session_path).unwrap(),
        Box::new(backend),
    );
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, reader, output).unwrap();
    });

    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"life-p","text":"first"})
    )
    .unwrap();
    first_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("provider request did not start");
    wait_for_output(&captured, "request_started");

    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"cancel","id":"life-c","target_id":"life-p"})
    )
    .unwrap();
    cancellation_seen_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("provider did not observe cancellation");
    wait_for_output(&captured, "backend_cancelled");

    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"resume","id":"life-r","from_sequence":0})
    )
    .unwrap();
    wait_for_output(&captured, "\"id\":\"life-r\"");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"life-q"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();

    let records = json_lines(&captured.0.lock().unwrap());
    let resume_response_index = records
        .iter()
        .position(|record| record["id"] == "life-r")
        .expect("missing resume response");
    let resume_response = &records[resume_response_index];
    let replayed_count = resume_response["data"]["replayed"].as_u64().unwrap() as usize;
    let original_end = resume_response_index
        .checked_sub(replayed_count)
        .expect("resume replay count exceeds prior output");
    let original_events = records[..original_end]
        .iter()
        .filter(|record| record["type"] == "event")
        .collect::<Vec<_>>();
    let lifecycle = original_events
        .iter()
        .filter(|record| record["request_id"] == "life-p")
        .filter_map(|record| record["event"]["type"].as_str())
        .collect::<Vec<_>>();
    let accepted = lifecycle
        .iter()
        .position(|kind| *kind == "request_accepted")
        .expect("missing runtime acceptance event");
    let started = lifecycle
        .iter()
        .position(|kind| *kind == "request_started")
        .expect("missing runtime start event");
    let cancelled = lifecycle
        .iter()
        .position(|kind| *kind == "cancel_requested")
        .expect("missing runtime cancellation event");
    assert!(accepted < started && started < cancelled);
    assert_eq!(
        original_events
            .iter()
            .map(|record| record["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (0..original_events.len() as u64).collect::<Vec<_>>()
    );

    assert_eq!(resume_response["success"], true);
    assert_eq!(resume_response["data"]["replay_gap"], false);
    assert_eq!(replayed_count, original_events.len());
    for kind in ["request_accepted", "request_started", "cancel_requested"] {
        assert_eq!(
            records
                .iter()
                .filter(|record| record["event"]["type"] == kind)
                .count(),
            2,
            "{kind} was not replayed exactly once"
        );
    }
}

#[test]
fn live_steer_cancels_and_reissues_without_losing_or_duplicating_input() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    // Keep the first response open after its initial delta. Otherwise the
    // complete SSE payload can be consumed before the test writes the steer,
    // turning a valid live-steer scenario into a scheduler-dependent
    // `no_active_turn` race.
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (steer_tx, steer_rx) = mpsc::sync_channel(1);
    let server = thread::spawn(move || -> Result<(), String> {
        let (mut first, _) = listener.accept().map_err(|error| error.to_string())?;
        read_http_body(&mut first)?;
        let first_payload = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\"}}\n\n"
        );
        let partial = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        write!(
            first,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
            first_payload.len()
        )
        .map_err(|error| error.to_string())?;
        first.flush().map_err(|error| error.to_string())?;
        ready_tx
            .send(())
            .map_err(|error| format!("ready signal failed: {error}"))?;
        steer_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("steer signal failed: {error}"))?;
        // Complete the first stream only after the steer is on the wire. The
        // worker then observes cancellation at its completion boundary and
        // the scheduler can issue exactly one replacement request.
        let _ = first.write_all(&first_payload.as_bytes()[partial.len()..]);
        let _ = first.flush();
        drop(first);

        let (mut second, _) = listener.accept().map_err(|error| error.to_string())?;
        let body = read_http_body(&mut second)?;
        let occurrences = body
            .to_string()
            .matches("use the corrected request")
            .count();
        if occurrences != 1 {
            return Err(format!(
                "steer appeared {occurrences} times in reissue body: {body}"
            ));
        }
        let payload = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"corrected answer\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-2\"}}\n\n";
        write!(
            second,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    });

    let dir = tempdir().unwrap();
    let path = dir.path().join("live-steer.jsonl");
    let backend = zenpi::backend::OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://127.0.0.1:{port}"),
        None,
        "mock-model",
        zenpi::backend::OpenAiWireApi::Responses,
    )
    .unwrap();
    let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(backend));
    let (mut input_writer, input_reader) = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    };
    let output = SharedWriter::default();
    let captured = output.clone();
    let host = thread::spawn(move || {
        zenpi::headless::run_async_streams(agent, input_reader, output).unwrap();
    });
    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"p1","text":"original request"})
    )
    .unwrap();
    wait_for_output(&captured, "partial");
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("fixture did not hold the first stream open");
    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"steer","id":"s1","text":"use the corrected request"})
    )
    .unwrap();
    steer_tx.send(()).unwrap();
    wait_for_output(&captured, "corrected answer");
    writeln!(
        input_writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"q1"})
    )
    .unwrap();
    drop(input_writer);
    host.join().unwrap();
    server.join().unwrap().unwrap();

    let output = captured.0.lock().unwrap().clone();
    let records = json_lines(&output);
    assert_eq!(
        records
            .iter()
            .filter(|record| record["id"] == "p1" && record["type"] == "response")
            .count(),
        1
    );
    assert!(
        records
            .iter()
            .any(|record| { record["id"] == "s1" && record["success"] == true })
    );
    // ProviderEvent itself intentionally has no turn_id field.  The async
    // host must source correlation from the accepted AsyncWork metadata.
    let provider_events: Vec<&Value> = records
        .iter()
        .filter(|record| record["type"] == "event" && record["event"]["type"] == "text_delta")
        .collect();
    assert!(!provider_events.is_empty());
    assert!(provider_events.iter().all(|record| {
        record["turn_id"]
            .as_str()
            .is_some_and(|turn_id| turn_id.starts_with("turn-"))
    }));
    let session = SessionStore::open(path).unwrap();
    assert_eq!(
        session
            .turns()
            .iter()
            .filter(|turn| turn.content == "use the corrected request")
            .count(),
        1
    );
    assert_eq!(
        session
            .turns()
            .iter()
            .filter(|turn| {
                turn.role == zenpi::core::TurnRole::Assistant && turn.content == "corrected answer"
            })
            .count(),
        1
    );
}

fn wait_for_output(output: &SharedWriter, needle: &str) {
    for _ in 0..300 {
        if String::from_utf8_lossy(&output.0.lock().unwrap()).contains(needle) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for {needle}; output={}",
        String::from_utf8_lossy(&output.0.lock().unwrap())
    );
}

fn read_http_body(stream: &mut TcpStream) -> Result<Value, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if count == 0 {
            return Err("request ended before headers".into());
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..header_end]);
    let length = headers
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        })
        .ok_or_else(|| "missing content length".to_owned())?;
    while bytes.len() < header_end + length {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if count == 0 {
            return Err("request ended before body".into());
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    serde_json::from_slice(&bytes[header_end..header_end + length])
        .map_err(|error| error.to_string())
}

fn exercise_steer_shell_guard(extra: Value, should_execute: bool) {
    let root = tempdir().unwrap();
    let mut agent = Agent::new(
        SessionStore::open(root.path().join("journal.jsonl")).unwrap(),
        Box::new(NoControlProvider),
    );
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(root.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Never,
        ..Default::default()
    });
    let mut request = serde_json::json!({"schema_version":2,"type":"steer","id":"guard-fixture","text":"!printf guard-owned > observed"});
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let mut output = Vec::new();
    run_headless_sequential(agent, format!("{request}\n"), &mut output).unwrap();
    let records = json_lines(&output);
    let response = records
        .iter()
        .find(|r| r["id"] == "guard-fixture" && r["type"] == "response")
        .unwrap();
    assert_eq!(
        root.path().join("observed").exists(),
        should_execute,
        "incompatible steer shell fields must fail before the shell effect: {response}"
    );
    assert_eq!(response["success"], should_execute);
    if should_execute {
        assert_eq!(
            fs::read_to_string(root.path().join("observed")).unwrap(),
            "guard-owned"
        );
    } else {
        assert_eq!(response["code"], "invalid_field");
        assert!(response["error"].as_str().unwrap().contains("user_shell"));
        assert!(
            SessionStore::open_existing(root.path().join("journal.jsonl"))
                .unwrap()
                .turns()
                .is_empty()
        );
    }
}

#[test]
fn steer_shell_guard_rejects_attachments_before_side_effects() {
    exercise_steer_shell_guard(
        serde_json::json!({"attachments":[{"kind":"file","mime_type":""}]}),
        false,
    );
}
#[test]
fn steer_shell_guard_rejects_mode_before_side_effects() {
    exercise_steer_shell_guard(serde_json::json!({"mode":"steer"}), false);
}
#[test]
fn steer_shell_guard_keeps_expected_turn_rejection_before_side_effects() {
    exercise_steer_shell_guard(
        serde_json::json!({"expected_turn_id":"existing-turn"}),
        false,
    );
}
#[test]
fn steer_shell_guard_preserves_valid_owned_shell_execution() {
    exercise_steer_shell_guard(serde_json::json!({}), true);
}

/// Typed connection control over the production JSONL surface: capabilities are
/// declared before a client may use them, the command is idempotent by request
/// ID, and a refusal carries a typed code with no data payload.
#[test]
fn headless_connection_control_declares_capabilities_and_is_idempotent() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("connection.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let session_id = agent.session().session_id().to_owned();
    let input = format!(
        concat!(
            "{{\"schema_version\":2,\"type\":\"status\",\"id\":\"cap\"}}\n",
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"st\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"status\",\"owner\":\"discussion\"}}}}\n",
            // A profile that cannot be resolved is refused, not applied.
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"sel-bad\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"select\",\"owner\":\"discussion\",\"profile\":\"no-such-profile\",\"model\":\"m\",\"expected_selection_revision\":0}}}}\n",
            // A connection command may not also carry a prompt body.
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"mix\",\"session_id\":\"{session}\",\"text\":\"hello\",\"connection\":{{\"action\":\"status\",\"owner\":\"discussion\"}}}}\n",
            // Repeating the same ID with the same body replays the terminal.
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"st\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"status\",\"owner\":\"discussion\"}}}}\n",
            // Reusing it for a different body is a conflict.
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"st\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"select\",\"owner\":\"discussion\",\"profile\":\"x\",\"model\":\"m\",\"expected_selection_revision\":0}}}}\n",
            // The connection command does not exist at v1.
            "{{\"schema_version\":1,\"type\":\"connection\",\"id\":\"v1\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"status\",\"owner\":\"discussion\"}}}}\n",
            "{{\"schema_version\":2,\"type\":\"shutdown\",\"id\":\"q\"}}\n",
        ),
        session = session_id
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    let by_id = |id: &str| {
        records
            .iter()
            .find(|record| record["id"] == id)
            .unwrap_or_else(|| panic!("no response for {id}"))
    };

    // A client learns the capabilities from the status response it already gets.
    let capabilities = by_id("cap")["data"]["capabilities"]
        .as_array()
        .expect("status declares capabilities")
        .clone();
    assert!(capabilities.contains(&serde_json::json!("connection_v1")));
    assert!(capabilities.contains(&serde_json::json!("ordered_content_v1")));

    let status = by_id("st");
    assert_eq!(status["success"], true);
    assert_eq!(status["data"]["outcome"], "status");
    assert_eq!(status["data"]["owner"], "discussion");
    assert_eq!(status["data"]["session_id"], session_id.as_str());
    assert_eq!(status["data"]["selection_revision"], 0);

    // A refusal carries a code and no data at all.
    let refused = by_id("sel-bad");
    assert_eq!(refused["success"], false);
    assert!(refused["code"].as_str().is_some());
    assert!(
        refused.get("data").is_none(),
        "a refusal must not carry data"
    );

    // An unrecognized owner is a schema violation, not another agent: it is
    // rejected where it is parsed rather than treated as a third owner.
    assert!(
        parse_line(&format!(
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"own\",\"session_id\":\"{session_id}\",\"connection\":{{\"action\":\"status\",\"owner\":\"worker\"}}}}"
        ))
        .is_err()
    );
    assert_eq!(by_id("mix")["success"], false);
    assert_eq!(by_id("mix")["code"], "invalid_field");
    assert_eq!(by_id("v1")["success"], false);
    assert_eq!(by_id("v1")["code"], "unsupported_version");

    // The repeat replays the same terminal answer byte for byte, and reusing
    // the id for a different body is refused rather than re-executed.
    let repeated: Vec<&Value> = records
        .iter()
        .filter(|record| record["id"] == "st")
        .collect();
    assert_eq!(repeated.len(), 3, "{repeated:?}");
    assert_eq!(
        repeated[0], repeated[1],
        "a repeat must replay the terminal"
    );
    assert_eq!(repeated[0]["success"], true);
    assert_eq!(repeated[0]["data"]["outcome"], "status");
    assert_eq!(repeated[2]["success"], false);
    assert_eq!(repeated[2]["code"], "request_id_conflict");
    assert!(repeated[2].get("data").is_none());
}

/// A connection selection is only accepted when the caller names the revision
/// it planned against, and a stale plan is refused rather than applied.
#[test]
fn headless_connection_selection_requires_and_checks_the_revision() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("connection-revision.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&path).unwrap());
    let session_id = agent.session().session_id().to_owned();
    // The selection fields are required: omitting the revision is a schema
    // error rather than an implicit "force".
    let input = format!(
        concat!(
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"missing\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"select\",\"owner\":\"discussion\",\"profile\":\"p\",\"model\":\"m\"}}}}\n",
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"neg\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"select\",\"owner\":\"discussion\",\"profile\":\"p\",\"model\":\"m\",\"expected_selection_revision\":-1}}}}\n",
            "{{\"schema_version\":2,\"type\":\"connection\",\"id\":\"rev\",\"session_id\":\"{session}\",\"connection\":{{\"action\":\"status\",\"owner\":\"discussion\"}}}}\n",
            "{{\"schema_version\":2,\"type\":\"shutdown\",\"id\":\"q\"}}\n",
        ),
        session = session_id
    );
    let mut output = Vec::new();
    run_headless_sequential(agent, input.as_bytes(), &mut output).unwrap();
    let records = json_lines(&output);
    // An unparseable request has no id to correlate a response to, so what
    // matters is that nothing was applied and the run still reached shutdown.
    assert!(
        records
            .iter()
            .all(|record| record["data"]["outcome"] != "applied"),
        "{records:?}"
    );
    assert!(records.iter().any(|record| record["id"] == "q"));
    let revision = records.iter().find(|record| record["id"] == "rev").unwrap();
    assert_eq!(revision["data"]["selection_revision"], 0, "{revision}");
}

/// Holds the first provider call open until the test releases it, so the
/// host is provably busy while follow-up prompts are admitted.
struct GatedPromptBackend {
    calls: AtomicUsize,
    started: mpsc::SyncSender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Backend for GatedPromptBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Ok(Completion::text("unused"))
    }

    fn complete_with_control(
        &self,
        _: CompletionRequest<'_>,
        cancelled: &dyn Fn() -> bool,
        _: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            let _ = self.started.send(());
            let release = self.release.lock().unwrap();
            loop {
                if cancelled() {
                    return Err(BackendError::Cancelled);
                }
                if release.recv_timeout(Duration::from_millis(5)).is_ok() {
                    break;
                }
            }
        }
        Ok(Completion::text("gated answer"))
    }

    fn name(&self) -> &str {
        "gated-prompt-fixture"
    }
}

#[cfg(unix)]
#[test]
fn async_start_if_idle_is_rejected_at_admission_while_a_slow_prompt_runs() {
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let backend = GatedPromptBackend {
        calls: AtomicUsize::new(0),
        started: started_tx,
        release: Mutex::new(release_rx),
    };
    let directory = tempdir().unwrap();
    let path = directory.path().join("start-if-idle.jsonl");
    let agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(backend));
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let output = SharedWriter::default();
    let captured = output.clone();
    let host =
        thread::spawn(move || zenpi::headless::run_async_streams(agent, reader, output).unwrap());
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"slow","text":"take a while"})
    )
    .unwrap();
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"idle-only","text":"only if idle","mode":"start_if_idle"})
    )
    .unwrap();
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"stale","text":"stale turn","expected_turn_id":"turn-that-is-not-active"})
    )
    .unwrap();
    // Both refusals must arrive while the first provider call is still held
    // open: admission, not eventual execution, decides them.
    wait_for_output(&captured, "\"id\":\"stale\"");
    wait_for_output(&captured, "\"id\":\"idle-only\"");
    let records = json_lines(&captured.0.lock().unwrap());
    assert!(
        !records
            .iter()
            .any(|record| record["id"] == "slow" && record["type"] == "response"),
        "slow prompt finished before the refusals were checked: {records:?}"
    );
    for (id, code) in [
        ("idle-only", "not_idle"),
        ("stale", "expected_turn_mismatch"),
    ] {
        let responses: Vec<_> = records
            .iter()
            .filter(|record| record["id"] == id && record["type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1, "{id}: {records:?}");
        assert_eq!(responses[0]["success"], false);
        assert_eq!(responses[0]["code"], code);
        assert!(
            !records
                .iter()
                .any(|record| record["id"] == id && record["type"] == "request_queued"),
            "{id} was queued instead of refused"
        );
    }
    release_tx.send(()).unwrap();
    wait_for_output(&captured, "gated answer");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"stop"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();
    let records = json_lines(&captured.0.lock().unwrap());
    let slow = records
        .iter()
        .find(|record| record["id"] == "slow" && record["type"] == "response")
        .expect("slow prompt terminal response");
    assert_eq!(slow["success"], true);
    let session = SessionStore::open(&path).unwrap();
    assert!(
        session
            .turns()
            .iter()
            .all(|turn| turn.content != "only if idle" && turn.content != "stale turn"),
        "a refused prompt reached the journal"
    );
}

/// Shared state for the causal-order fixture: the writer stalls on the first
/// provider delta so the whole tool round and the following text are produced
/// while the host cannot drain, i.e. they are all pending in one tick.
#[derive(Default)]
struct CausalGate {
    writer_blocked: std::sync::atomic::AtomicBool,
    produced_after_tool: std::sync::atomic::AtomicBool,
    release_writer: std::sync::atomic::AtomicBool,
}

fn wait_for_gate(flag: &std::sync::atomic::AtomicBool) -> bool {
    for _ in 0..1000 {
        if flag.load(Ordering::Acquire) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

struct CausalToolBackend {
    calls: AtomicUsize,
    gate: Arc<CausalGate>,
}

impl Backend for CausalToolBackend {
    crate::support::controlled_local_backend!();
    fn complete(&self, _: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Ok(Completion::text("unused"))
    }

    fn complete_with_control(
        &self,
        _: CompletionRequest<'_>,
        _: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
            sink(ProviderEvent::TextDelta {
                delta: "before tool".into(),
            })?;
            if !wait_for_gate(&self.gate.writer_blocked) {
                return Err(BackendError::Transport("writer gate never closed".into()));
            }
            let mut completion = Completion::text("");
            completion.tool_calls.push(ToolCall {
                id: "progress-call".into(),
                name: "run_command".into(),
                arguments: serde_json::json!({
                    "command": "printf 'progress-line\\n'",
                    "timeout_ms": 5000
                }),
            });
            return Ok(completion);
        }
        sink(ProviderEvent::TextDelta {
            delta: "after tool".into(),
        })?;
        self.gate.produced_after_tool.store(true, Ordering::Release);
        Ok(Completion::text("after tool"))
    }

    fn name(&self) -> &str {
        "causal-tool-fixture"
    }
}

#[derive(Clone)]
struct CausalGateWriter {
    bytes: Arc<Mutex<Vec<u8>>>,
    gate: Arc<CausalGate>,
}

impl Write for CausalGateWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes.lock().unwrap().extend_from_slice(bytes);
        let needle = b"\"delta\":\"before tool\"";
        if bytes.windows(needle.len()).any(|window| window == needle)
            && !self.gate.writer_blocked.swap(true, Ordering::AcqRel)
        {
            wait_for_gate(&self.gate.release_writer);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn async_tool_events_precede_text_produced_after_the_tool_round() {
    let gate = Arc::new(CausalGate::default());
    let directory = tempdir().unwrap();
    let path = directory.path().join("causal-order.jsonl");
    let mut agent = Agent::new(
        SessionStore::open(&path).unwrap(),
        Box::new(CausalToolBackend {
            calls: AtomicUsize::new(0),
            gate: Arc::clone(&gate),
        }),
    );
    agent.set_tools(
        ToolRegistry::with_all_builtins().unwrap(),
        ToolContext::new(directory.path()).unwrap(),
        SideEffectPolicy::all_builtins(),
    );
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::TrustedWorkspace,
        trusted_tools: vec!["run_command".into()],
        ..Default::default()
    });
    let captured = Arc::new(Mutex::new(Vec::new()));
    let output = CausalGateWriter {
        bytes: Arc::clone(&captured),
        gate: Arc::clone(&gate),
    };
    let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let host =
        thread::spawn(move || zenpi::headless::run_async_streams(agent, reader, output).unwrap());
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"prompt","id":"causal","text":"run a tool"})
    )
    .unwrap();
    let produced = wait_for_gate(&gate.produced_after_tool);
    gate.release_writer.store(true, Ordering::Release);
    assert!(produced, "fixture never produced its post-tool text");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"schema_version":2,"type":"shutdown","id":"stop"})
    )
    .unwrap();
    drop(writer);
    host.join().unwrap();

    let records = json_lines(&captured.lock().unwrap());
    let position = |predicate: &dyn Fn(&Value) -> bool| {
        records
            .iter()
            .position(|record| record["type"] == "event" && predicate(&record["event"]))
    };
    let after_text = position(&|event| event["delta"] == "after tool")
        .unwrap_or_else(|| panic!("missing post-tool delta: {records:?}"));
    for kind in ["tool_call", "tool_progress", "tool_result"] {
        let index = position(&|event| event["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind}: {records:?}"));
        assert!(
            index < after_text,
            "{kind} (line {index}) was emitted after text produced later (line {after_text}): {records:?}"
        );
    }
    let sequences: Vec<u64> = records
        .iter()
        .filter(|record| record["type"] == "event")
        .map(|record| record["sequence"].as_u64().unwrap())
        .collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "event sequence is not strictly increasing: {sequences:?}"
    );
}
