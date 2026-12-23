//! Deterministic fault-injection integration suite for `ZPO-002`:
//! - Silent drop detection, `1s -> 2s -> 4s -> 8s -> 15s -> 15s` backoff, jitter & manual Retry
//! - Non-blocking per-host isolation
//! - Mid-stream headless agent drop -> reconnect -> `resume(from_sequence)` with zero duplicate tool calls
//! - Fail-closed MITM key-swap / `@revoked` / unknown-key rejection on reconnect
//! - Simulated local `SIGKILL`/restart recovery from `SessionRecoverySnapshot` and `0600` `SceneCheckpoint`

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tempfile::TempDir;
use zenpi::ssh::fleet::{INFRA_HOST_EDGE_TAG, RemoteFleet, RemoteWorkerNode};
use zenpi::ssh::known_hosts::{record_tofu_entry, sha256_fingerprint};
use zenpi::ssh::reconnect::{
    FixedJitter, HostReconnectMachine, IsolatedReconnectDialer, ReconnectAttemptOutcome,
    ReconnectCoordinator, ReconnectDialer, ReconnectJumpHop, ReconnectPolicy, ReconnectState,
    ReconnectTarget, ZeroJitter,
};
use zenpi::ssh::recovery::{
    HeadlessResumeCommand, MAX_RING_TAIL_BYTES, RecoveryError, RecoveryExecutor, SceneRestorer,
    SeenSequenceTracker, SequenceDecision, WorkspaceRestore,
};
use zenpi::ssh::transport::{
    CommandRequest, CommandResponse, PresentedHostKey, RemoteSessionTarget, SshInvocationOptions,
    SshRunner, SshTransport, build_host_key_fetch_request, build_remote_headless_launch,
    build_remote_resume_request, build_ssh_argv,
};
use zenpi::ssh::{parse_ssh_config, resolve_host};
use zenpi::synergy::agent_graph::{
    AgentEdgeKind, PartitionOptions, is_host_membership_edge, is_infra_host_node_id,
    parse_agent_graph_bytes, partition_agent_graph_with_options, to_json_bytes,
};
use zenpi::synergy::bento::{
    Axis, BentoLayoutSpec, FreeformLayoutSpec, FreeformNode, PageViewMode, PresetKind,
};
use zenpi::synergy::durable::{
    GoalDaemonCheckpoint, OutputRing, PageCheckpoint, PaneCheckpoint, SceneCheckpoint,
    WorkspaceCheckpoint, load_checkpoint, save_checkpoint,
};
use zenpi::synergy::{
    ConnectionPhase, HostKeyDecision, RemoteSessionError, RemoteSessionPort,
    SYNERGY_SCHEMA_VERSION, SessionRecoverySnapshot,
};

fn sample_key(seed: u8) -> PresentedHostKey {
    PresentedHostKey {
        key_type: "ssh-ed25519".to_owned(),
        key_blob: vec![seed; 32],
    }
}

#[derive(Default)]
struct FakeDialer {
    keys: BTreeMap<String, Result<PresentedHostKey, String>>,
    dial_results: BTreeMap<String, Result<(), String>>,
    fetch_calls: BTreeMap<String, usize>,
    establish_calls: BTreeMap<String, usize>,
}

impl FakeDialer {
    fn set_host(&mut self, host_id: &str, key: PresentedHostKey, dial_ok: bool) {
        self.keys.insert(host_id.to_owned(), Ok(key));
        self.dial_results.insert(
            host_id.to_owned(),
            if dial_ok {
                Ok(())
            } else {
                Err("connection refused".to_owned())
            },
        );
    }

    fn fetch_count(&self, host_id: &str) -> usize {
        self.fetch_calls.get(host_id).copied().unwrap_or(0)
    }

    fn establish_count(&self, host_id: &str) -> usize {
        self.establish_calls.get(host_id).copied().unwrap_or(0)
    }
}

impl ReconnectDialer for FakeDialer {
    fn fetch_host_key(&mut self, host_id: &str) -> Result<PresentedHostKey, String> {
        *self.fetch_calls.entry(host_id.to_owned()).or_default() += 1;
        self.keys
            .get(host_id)
            .cloned()
            .unwrap_or_else(|| Err("no key configured".to_owned()))
    }

    fn establish(&mut self, host_id: &str) -> Result<(), String> {
        *self.establish_calls.entry(host_id.to_owned()).or_default() += 1;
        self.dial_results
            .get(host_id)
            .cloned()
            .unwrap_or_else(|| Err("no dial result configured".to_owned()))
    }
}

#[derive(Default)]
struct RecordingExecutor {
    workspace: Option<WorkspaceRestore>,
    reattached: Vec<(String, Vec<u8>)>,
    spawned: Vec<(String, String, Vec<u8>)>,
    resumes: Vec<(String, String)>,
}

impl RecoveryExecutor for RecordingExecutor {
    fn restore_workspace(&mut self, workspace: &WorkspaceRestore) -> Result<(), String> {
        self.workspace = Some(workspace.clone());
        Ok(())
    }

    fn reattach_pty(&mut self, pty_id: &str, replay_tail: &[u8]) -> Result<(), String> {
        self.reattached
            .push((pty_id.to_owned(), replay_tail.to_vec()));
        Ok(())
    }

    fn spawn_pty(&mut self, pty_id: &str, cwd: &str, replay_tail: &[u8]) -> Result<(), String> {
        self.spawned
            .push((pty_id.to_owned(), cwd.to_owned(), replay_tail.to_vec()));
        Ok(())
    }

    fn send_headless_resume(&mut self, agent_id: &str, command_json: &str) -> Result<(), String> {
        self.resumes
            .push((agent_id.to_owned(), command_json.to_owned()));
        Ok(())
    }
}

fn pin_host(dir: &TempDir, hostname: &str, port: u16, key: &PresentedHostKey) -> PathBuf {
    let kh = dir.path().join("known_hosts");
    record_tofu_entry(&kh, hostname, port, &key.key_type, &key.key_blob).unwrap();
    kh
}

#[test]
fn silent_drop_exponential_backoff_sequence_jitter_cancel_and_manual_retry() {
    let mut jitter = ZeroJitter;
    let policy = ReconnectPolicy {
        server_alive_interval_ms: 10_000,
        server_alive_count_max: 3,
        ..ReconnectPolicy::default()
    };
    let mut machine = HostReconnectMachine::new("prod-a", policy.clone(), 0);
    machine.on_connected(0).unwrap();
    assert_eq!(machine.state(), &ReconnectState::Healthy);

    // First two missed probes stay Healthy; the third detects the silent drop.
    assert_eq!(
        machine.on_probe_failed(10_000, &mut jitter),
        &ReconnectState::Healthy
    );
    assert_eq!(
        machine.on_probe_failed(20_000, &mut jitter),
        &ReconnectState::Healthy
    );
    assert_eq!(
        machine.on_probe_failed(30_000, &mut jitter),
        &ReconnectState::BackingOff {
            attempt: 1,
            next_retry_ms: 31_000,
        }
    );

    // Exact capped backoff schedule: 1s, 2s, 4s, 8s, 15s, 15s.
    let expected_delays = [2_000_u64, 4_000, 8_000, 15_000, 15_000];
    let mut now = 31_000_u64;
    for (idx, delay) in expected_delays.iter().enumerate() {
        let attempt = (idx + 2) as u32;
        assert_eq!(machine.begin_attempt(now - 1), None);
        assert_eq!(machine.begin_attempt(now), Some(attempt - 1));
        assert_eq!(
            machine.on_attempt_failed(now, "network unreachable", &mut jitter),
            &ReconnectState::BackingOff {
                attempt,
                next_retry_ms: now + delay,
            }
        );
        now += delay;
    }

    // Manual 1-key Retry bypasses backoff window immediately.
    assert_eq!(machine.trigger_retry().unwrap(), 7);
    assert_eq!(
        machine.state(),
        &ReconnectState::Reconnecting { attempt: 7 }
    );
    assert_eq!(
        machine.connection_phase(),
        ConnectionPhase::Reconnecting {
            attempt: 7,
            next_retry_ms: 0,
        }
    );

    // Successful reconnect resets attempt counter & watchdog.
    machine.on_connected(now + 10).unwrap();
    assert_eq!(machine.state(), &ReconnectState::Healthy);
    assert_eq!(machine.attempt(), 0);
    assert_eq!(machine.watchdog().missed_probes(), 0);

    // Half-open TCP socket jump-ahead detection via poll_watchdog.
    machine.watchdog_mut().mark_probe_sent(100_000);
    assert_eq!(
        machine.poll_watchdog(130_000, &mut jitter),
        &ReconnectState::BackingOff {
            attempt: 1,
            next_retry_ms: 131_000,
        }
    );

    // Cancel stops auto-reconnect cleanly.
    assert_eq!(machine.cancel(), &ReconnectState::Cancelled);
    assert_eq!(machine.begin_attempt(999_999), None);
    assert_eq!(
        machine.schedule_next_retry(999_999, &mut jitter),
        &ReconnectState::Cancelled
    );

    // Deterministic jitter stays strictly bounded within [base - 20%, min(base + 20%, 15s)].
    let jittered = policy.with_jitter_bps(2_000);
    assert_eq!(
        jittered.compute_delay_ms(3, &mut FixedJitter(-10_000)),
        3_200
    );
    assert_eq!(
        jittered.compute_delay_ms(3, &mut FixedJitter(10_000)),
        4_800
    );
    assert_eq!(
        jittered.compute_delay_ms(6, &mut FixedJitter(10_000)),
        15_000
    );
}

#[test]
fn disconnected_or_halted_host_never_blocks_healthy_host() {
    let dir = TempDir::new().unwrap();
    let key_a = sample_key(1);
    let key_b = sample_key(2);
    let kh = pin_host(&dir, "a.example", 22, &key_a);
    record_tofu_entry(&kh, "b.example", 22, &key_b.key_type, &key_b.key_blob).unwrap();

    let policy = ReconnectPolicy {
        max_attempts: Some(2),
        server_alive_interval_ms: 5_000,
        server_alive_count_max: 2,
        ..ReconnectPolicy::default()
    };
    let mut coord = ReconnectCoordinator::new();
    coord.register_host("host-a", policy.clone(), 0);
    coord.register_host("host-b", policy, 0);
    coord.host_mut("host-a").unwrap().on_connected(0).unwrap();
    coord.host_mut("host-b").unwrap().on_connected(0).unwrap();

    let mut jitter = ZeroJitter;
    let mut dialer = FakeDialer::default();
    dialer.set_host("host-a", key_a, false);
    dialer.set_host("host-b", key_b, true);

    let targets = vec![
        ReconnectTarget::new("host-a", "a.example", 22, kh.clone()),
        ReconnectTarget::new("host-b", "b.example", 22, kh),
    ];

    // Drop host-a silently while host-b responds to keepalives.
    coord
        .host_mut("host-a")
        .unwrap()
        .on_probe_failed(5_000, &mut jitter);
    coord.host_mut("host-b").unwrap().on_probe_ok(5_000);
    coord
        .host_mut("host-a")
        .unwrap()
        .on_probe_failed(10_000, &mut jitter);
    coord.host_mut("host-b").unwrap().on_probe_ok(10_000);

    // Stepping all targets retries host-a without touching or stalling host-b.
    let step1 = coord.step_all_due(&targets, 11_000, &mut jitter, &mut dialer);
    assert!(matches!(
        step1[0].1,
        ReconnectAttemptOutcome::RetryScheduled {
            attempt: 2,
            next_retry_ms: 13_000,
            ..
        }
    ));
    assert_eq!(step1[1].1, ReconnectAttemptOutcome::NotDue);
    assert_eq!(
        coord.host("host-b").unwrap().state(),
        &ReconnectState::Healthy
    );
    assert_eq!(dialer.fetch_count("host-b"), 0);

    // Exhausting max_attempts cancels host-a; host-b remains Healthy.
    let step2 = coord.step_all_due(&targets, 13_000, &mut jitter, &mut dialer);
    assert_eq!(step2[0].1, ReconnectAttemptOutcome::HaltedCancelled);
    assert_eq!(
        coord.host("host-a").unwrap().state(),
        &ReconnectState::Cancelled
    );
    assert_eq!(
        coord.host("host-b").unwrap().connection_phase(),
        ConnectionPhase::Connected
    );
    let summaries = coord.summaries();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].phase, ConnectionPhase::Disconnected);
    assert_eq!(summaries[1].phase, ConnectionPhase::Connected);
}

#[test]
fn mid_stream_headless_drop_resumes_from_sequence_with_zero_duplicate_tool_calls() {
    let dir = TempDir::new().unwrap();
    let key = sample_key(7);
    let kh = pin_host(&dir, "worker.example", 22, &key);

    let mut coord = ReconnectCoordinator::new();
    coord.register_host("worker", ReconnectPolicy::default(), 0);
    coord.host_mut("worker").unwrap().on_connected(0).unwrap();

    let mut jitter = ZeroJitter;
    let mut dialer = FakeDialer::default();
    dialer.set_host("worker", key.clone(), true);

    // Client applied events 0, 1, 2 before SSH dropped mid-turn.
    let mut executed_tool_calls = Vec::new();
    let mut restorer = SceneRestorer::new();
    for seq in 0..=2_u64 {
        assert_eq!(
            restorer.filter_replayed_event("agent-1", seq),
            SequenceDecision::Apply
        );
        executed_tool_calls.push(seq);
    }

    // Drop connection and reconnect cleanly with known_hosts re-verified.
    coord
        .host_mut("worker")
        .unwrap()
        .on_disconnect(1_000, "broken pipe");
    coord
        .host_mut("worker")
        .unwrap()
        .schedule_next_retry(1_000, &mut jitter);
    let target = ReconnectTarget::new("worker", "worker.example", 22, kh);
    let outcome = coord.step_host_reconnect(&target, 2_000, false, &mut jitter, &mut dialer);
    assert_eq!(
        outcome,
        ReconnectAttemptOutcome::Connected {
            attempt: 1,
            fingerprint_sha256: sha256_fingerprint(&key.key_blob),
        }
    );

    // Plan recovery from snapshot holding last_sequence = 2.
    let mut watermarks = BTreeMap::new();
    watermarks.insert("agent-1".to_owned(), 2);
    let snapshot = SessionRecoverySnapshot {
        schema_version: SYNERGY_SCHEMA_VERSION,
        workspace_id: "ws-ops".to_owned(),
        page_id: "pg-agent".to_owned(),
        host_id: Some("worker".to_owned()),
        cwd: "/srv/zenpi".to_owned(),
        layout: BentoLayoutSpec::preset_default(PresetKind::Goal),
        pty_ids: vec!["pty-main".to_owned()],
        headless_sequences: watermarks,
        scrollback_tail: BTreeMap::new(),
        updated_ms: 2_000,
    };
    let mut alive_ptys = BTreeSet::new();
    alive_ptys.insert("pty-main".to_owned());
    let plan = restorer.plan(&snapshot, &alive_ptys).unwrap();
    let mut exec = RecordingExecutor::default();
    let rec_outcome = restorer.execute(&plan, &mut exec);
    assert!(rec_outcome.is_clean());
    assert_eq!(rec_outcome.reattached_ptys, vec!["pty-main"]);
    assert!(rec_outcome.spawned_ptys.is_empty());

    // Exact wire command emitted: {"type":"resume","from_sequence":3}.
    assert_eq!(exec.resumes.len(), 1);
    assert_eq!(exec.resumes[0].0, "agent-1");
    assert_eq!(exec.resumes[0].1, r#"{"type":"resume","from_sequence":3}"#);
    let parsed: HeadlessResumeCommand = serde_json::from_str(&exec.resumes[0].1).unwrap();
    assert_eq!(parsed, HeadlessResumeCommand::new(3));

    // Overlapping/duplicate replay (1, 2, 3, 3, 4) -> ONLY 3 and 4 execute!
    for seq in [1_u64, 2, 3, 3, 4] {
        if restorer
            .filter_replayed_event("agent-1", seq)
            .should_apply()
        {
            executed_tool_calls.push(seq);
        }
    }
    assert_eq!(executed_tool_calls, vec![0, 1, 2, 3, 4]);

    // Fresh unseen stream starting at seq = 0 admits 0 once, rejects duplicate 0.
    let mut fresh = SeenSequenceTracker::new();
    assert_eq!(fresh.next_from_sequence("new-agent"), 0);
    assert_eq!(fresh.accept_event("new-agent", 0), SequenceDecision::Apply);
    assert_eq!(
        fresh.accept_event("new-agent", 0),
        SequenceDecision::Duplicate
    );
    assert_eq!(fresh.next_from_sequence("new-agent"), 1);
}

#[test]
fn mitm_key_swap_and_revoked_and_unknown_keys_fail_closed_on_reconnect() {
    let dir = TempDir::new().unwrap();
    let good_key = sample_key(10);
    let evil_key = sample_key(99);
    let revoked_key = sample_key(55);
    let kh = pin_host(&dir, "bastion.example", 2222, &good_key);

    // Append a @revoked entry for rev.example.
    let mut content = fs::read_to_string(&kh).unwrap();
    content.push_str(&format!(
        "@revoked rev.example ssh-ed25519 {}\n",
        STANDARD.encode(&revoked_key.key_blob)
    ));
    fs::write(&kh, content).unwrap();

    let mut coord = ReconnectCoordinator::new();
    coord.register_host("bastion", ReconnectPolicy::default(), 0);
    coord.register_host("rev", ReconnectPolicy::default(), 0);
    coord.register_host("unknown", ReconnectPolicy::default(), 0);
    for id in ["bastion", "rev", "unknown"] {
        coord.host_mut(id).unwrap().on_connected(0).unwrap();
        coord.host_mut(id).unwrap().on_disconnect(100, "link lost");
        coord
            .host_mut(id)
            .unwrap()
            .schedule_next_retry(100, &mut ZeroJitter);
    }

    let mut jitter = ZeroJitter;
    let mut dialer = FakeDialer::default();
    dialer.set_host("bastion", evil_key, true);
    dialer.set_host("rev", revoked_key, true);
    dialer.set_host("unknown", sample_key(44), true);

    let bastion_target = ReconnectTarget::new("bastion", "bastion.example", 2222, kh.clone());
    let rev_target = ReconnectTarget::new("rev", "rev.example", 22, kh.clone());
    let unknown_target = ReconnectTarget::new("unknown", "unknown.example", 22, kh);

    // 1. Key swap -> immediate MitmAlert, establish() NEVER called.
    let res = coord.step_host_reconnect(&bastion_target, 1_100, false, &mut jitter, &mut dialer);
    assert!(matches!(
        res,
        ReconnectAttemptOutcome::HaltedMitm { challenge } if challenge.is_mismatch
    ));
    assert_eq!(dialer.fetch_count("bastion"), 1);
    assert_eq!(dialer.establish_count("bastion"), 0);
    assert!(coord.host("bastion").unwrap().state().is_halted_for_mitm());

    // Subsequent auto retry, manual retry, cancel, and on_connected all refuse.
    let res_auto =
        coord.step_host_reconnect(&bastion_target, 99_000, false, &mut jitter, &mut dialer);
    let res_manual =
        coord.step_host_reconnect(&bastion_target, 99_000, true, &mut jitter, &mut dialer);
    assert!(matches!(
        res_auto,
        ReconnectAttemptOutcome::HaltedMitm { .. }
    ));
    assert!(matches!(
        res_manual,
        ReconnectAttemptOutcome::HaltedMitm { .. }
    ));
    assert_eq!(dialer.fetch_count("bastion"), 1);
    assert_eq!(dialer.establish_count("bastion"), 0);
    assert!(coord.host_mut("bastion").unwrap().trigger_retry().is_err());
    assert!(
        coord
            .host_mut("bastion")
            .unwrap()
            .on_connected(100_000)
            .is_err()
    );
    assert!(
        coord
            .host_mut("bastion")
            .unwrap()
            .cancel()
            .is_halted_for_mitm()
    );

    // 2. @revoked key -> immediate MitmAlert, establish() NEVER called.
    let rev_res = coord.step_host_reconnect(&rev_target, 1_100, false, &mut jitter, &mut dialer);
    assert!(matches!(
        rev_res,
        ReconnectAttemptOutcome::HaltedMitm { challenge } if challenge.is_mismatch
    ));
    assert_eq!(dialer.establish_count("rev"), 0);

    // 3. Unknown key -> never auto-trust, establish() NEVER called.
    let unk_res =
        coord.step_host_reconnect(&unknown_target, 1_100, false, &mut jitter, &mut dialer);
    assert!(matches!(
        unk_res,
        ReconnectAttemptOutcome::HostKeyUnknown { challenge, .. } if !challenge.is_mismatch
    ));
    assert_eq!(dialer.establish_count("unknown"), 0);
}

#[test]
fn simulated_sigkill_restart_restores_checkpoint_workspace_bento_ring_tail_and_watermarks() {
    let dir = TempDir::new().unwrap();
    let cp_path = dir.path().join("durable").join("scene.json");

    // Pre-crash durable byte ring exceeding 512 KiB caps strictly at 512 KiB.
    let mut ring = OutputRing::default();
    let chunk = "中".repeat(200_000); // 600_000 bytes > 512 KiB
    ring.push(chunk.as_bytes());
    let ring_snap = ring.snapshot();
    assert_eq!(ring_snap.bytes.len(), MAX_RING_TAIL_BYTES);
    assert!(ring_snap.truncated);

    // Direct truncation of >512 KiB UTF-8 string inside SceneRestorer aligns to UTF-8 boundary.
    let oversized_tail = format!("prefix-{chunk}");

    let freeform_spec = FreeformLayoutSpec {
        root: Some(FreeformNode::Split {
            id: 1,
            axis: Axis::Horizontal,
            ratio: 0.5,
            first: Box::new(FreeformNode::Leaf {
                slot_id: "pane-0".to_owned(),
            }),
            second: Box::new(FreeformNode::Leaf {
                slot_id: "pane-1".to_owned(),
            }),
        }),
        magnified: None,
    };
    let mut cp = SceneCheckpoint::new(
        "ws-prod",
        vec![WorkspaceCheckpoint {
            workspace_id: "ws-prod".to_owned(),
            active_page_id: "pg-freeform".to_owned(),
            pages: vec![PageCheckpoint {
                page_id: "pg-freeform".to_owned(),
                cwd: "/srv/app".to_owned(),
                layout: BentoLayoutSpec::freeform_default(freeform_spec.clone()),
                panes: vec![
                    PaneCheckpoint {
                        pane_id: "pane-0".to_owned(),
                        pty_id: "pty-alive".to_owned(),
                        cwd: "/srv/app".to_owned(),
                        ring_seq: ring.seq(),
                    },
                    PaneCheckpoint {
                        pane_id: "pane-1".to_owned(),
                        pty_id: "pty-dead".to_owned(),
                        cwd: "/srv/app".to_owned(),
                        ring_seq: 12,
                    },
                ],
            }],
        }],
        1_700_000_000_500,
    );
    cp.headless_last_sequence.insert("worker-a".to_owned(), 41);
    cp.headless_last_sequence.insert("worker-b".to_owned(), 9);
    save_checkpoint(&cp_path, &cp).unwrap();

    // Simulated SIGKILL: drop all in-memory state, reload solely from 0600 checkpoint.
    drop(cp);
    let loaded = load_checkpoint(&cp_path).unwrap();

    let mut tails = BTreeMap::new();
    tails.insert("pty-alive".to_owned(), oversized_tail);
    tails.insert("pty-dead".to_owned(), "last-output-before-exit".to_owned());

    let mut alive_ptys = BTreeSet::new();
    alive_ptys.insert("pty-alive".to_owned());

    let mut restorer = SceneRestorer::new();
    let plan = restorer
        .plan_from_checkpoint(&loaded, Some("prod-host".to_owned()), &tails, &alive_ptys)
        .unwrap();
    let mut exec = RecordingExecutor::default();
    let outcome = restorer.execute(&plan, &mut exec);
    assert!(outcome.is_clean());

    // Workspace identity, CWD, and Bento mode preserved cleanly.
    let ws = exec.workspace.unwrap();
    assert_eq!(ws.workspace_id, "ws-prod");
    assert_eq!(ws.page_id, "pg-freeform");
    assert_eq!(ws.host_id.as_deref(), Some("prod-host"));
    assert_eq!(ws.cwd, "/srv/app");
    assert_eq!(ws.mode, PageViewMode::Freeform);
    assert_eq!(ws.layout.freeform, Some(freeform_spec));

    // Alive durable PTY reattached with no duplicate shell; dead PTY respawned cleanly.
    assert_eq!(outcome.reattached_ptys, vec!["pty-alive"]);
    assert_eq!(outcome.spawned_ptys, vec!["pty-dead"]);
    assert_eq!(outcome.truncated_tails, vec!["pty-alive"]);
    let reattached_tail = &exec.reattached[0].1;
    assert_eq!(reattached_tail.len(), 524_286);
    assert!(reattached_tail.len() <= MAX_RING_TAIL_BYTES);
    assert!(std::str::from_utf8(reattached_tail).is_ok());
    assert_eq!(exec.spawned[0].0, "pty-dead");
    assert_eq!(exec.spawned[0].1, "/srv/app");
    assert_eq!(exec.spawned[0].2, b"last-output-before-exit");

    // Headless agent cursors emitted strictly at last_sequence + 1.
    assert_eq!(
        outcome.resumed_agents,
        vec![("worker-a".to_owned(), 42), ("worker-b".to_owned(), 10)]
    );
    assert_eq!(exec.resumes[0].1, r#"{"type":"resume","from_sequence":42}"#);
    assert_eq!(exec.resumes[1].1, r#"{"type":"resume","from_sequence":10}"#);
    assert_eq!(
        restorer.filter_replayed_event("worker-a", 41),
        SequenceDecision::Duplicate
    );
    assert_eq!(
        restorer.filter_replayed_event("worker-a", 42),
        SequenceDecision::Apply
    );

    // Reject corrupt / wrong-version snapshots and invalid BentoLayoutSpec fail-closed.
    let mut bad_version = loaded.to_recovery_snapshot().unwrap();
    bad_version.schema_version = 999;
    assert!(matches!(
        restorer.plan(&bad_version, &alive_ptys),
        Err(RecoveryError::InvalidLayout(_))
    ));

    let mut bad_layout = loaded.to_recovery_snapshot().unwrap();
    bad_layout.layout.schema_version = 77;
    assert!(matches!(
        restorer.plan(&bad_layout, &alive_ptys),
        Err(RecoveryError::InvalidLayout(_))
    ));

    let mut bad_cwd = loaded.to_recovery_snapshot().unwrap();
    bad_cwd.cwd = "/srv/bad\0cwd".to_owned();
    assert!(matches!(
        restorer.plan(&bad_cwd, &alive_ptys),
        Err(RecoveryError::InvalidCwd(_))
    ));

    let mut dup_pty = loaded.to_recovery_snapshot().unwrap();
    dup_pty.pty_ids = vec!["pty-x".to_owned(), "pty-x".to_owned()];
    assert!(matches!(
        restorer.plan(&dup_pty, &alive_ptys),
        Err(RecoveryError::InvalidSnapshot(_))
    ));

    let mut overflow_seq = loaded.to_recovery_snapshot().unwrap();
    overflow_seq
        .headless_sequences
        .insert("worker-max".to_owned(), u64::MAX);
    assert!(matches!(
        restorer.plan(&overflow_seq, &alive_ptys),
        Err(RecoveryError::InvalidSnapshot(_))
    ));

    // Also verify Dashboard mode round-trips cleanly.
    let mut dash = loaded.to_recovery_snapshot().unwrap();
    dash.layout = BentoLayoutSpec::dashboard_default();
    let dash_plan = restorer.plan(&dash, &alive_ptys).unwrap();
    assert_eq!(dash_plan.workspace.mode, PageViewMode::Dashboard);
}

#[test]
fn remote_headless_launch_drops_from_sequence_cli_and_pairs_with_jsonl_resume() {
    let cfg = parse_ssh_config(
        "Host bastion\n  HostName 203.0.113.10\n  User jump\n  Port 2200\n\
         Host worker\n  HostName 10.200.0.5\n  User ops\n  Port 2222\n  ProxyJump bastion\n",
    )
    .unwrap();
    let host = resolve_host(&cfg, "worker");
    let opts = SshInvocationOptions {
        known_hosts_path: Some(PathBuf::from("/tmp/zenpi_kh")),
        ..Default::default()
    };

    // Cached session ID -> `-s <id>`, ZERO `--from-sequence` in argv, LF-JSONL resume frame paired.
    let id_target = RemoteSessionTarget::parse("worker-alpha");
    assert_eq!(
        id_target,
        RemoteSessionTarget::NameOrId("worker-alpha".to_owned())
    );
    let launch_id =
        build_remote_headless_launch(&host, &opts, &id_target, Some(42), "zenpi").unwrap();
    assert!(
        launch_id
            .argv
            .iter()
            .all(|arg| !arg.contains("--from-sequence")),
        "argv must never include unsupported --from-sequence: {:?}",
        launch_id.argv
    );
    assert!(
        launch_id
            .argv
            .last()
            .unwrap()
            .contains("zenpi --mode headless -s worker-alpha")
    );
    assert_eq!(
        launch_id.resume_jsonl.as_deref(),
        Some("{\"type\":\"resume\",\"from_sequence\":42}\n")
    );
    let parsed_cmd: HeadlessResumeCommand =
        serde_json::from_str(launch_id.resume_jsonl.as_deref().unwrap().trim()).unwrap();
    assert_eq!(parsed_cmd, HeadlessResumeCommand::new(42));
    assert_eq!(
        build_remote_resume_request(42).unwrap(),
        "{\"type\":\"resume\",\"from_sequence\":42}\n"
    );

    // Explicit journal path -> `--session <path>`, ZERO `--from-sequence`.
    let path_target = RemoteSessionTarget::parse("/srv/sessions/run-1.jsonl");
    assert_eq!(
        path_target,
        RemoteSessionTarget::Path("/srv/sessions/run-1.jsonl".to_owned())
    );
    let launch_path =
        build_remote_headless_launch(&host, &opts, &path_target, Some(7), "zenpi").unwrap();
    assert!(
        launch_path
            .argv
            .iter()
            .all(|arg| !arg.contains("--from-sequence"))
    );
    assert!(
        launch_path
            .argv
            .last()
            .unwrap()
            .contains("zenpi --mode headless --session /srv/sessions/run-1.jsonl")
    );
    assert_eq!(
        launch_path.resume_jsonl.as_deref(),
        Some("{\"type\":\"resume\",\"from_sequence\":7}\n")
    );

    // Fleet builder unifies jump alias resolution and also omits `--from-sequence`.
    let mut fleet = RemoteFleet::new(cfg);
    fleet.register_ssh_config_hosts(0).unwrap();
    let fleet_launch = fleet
        .build_remote_headless_launch("worker", &opts, &id_target, Some(99), "zenpi")
        .unwrap();
    assert!(
        fleet_launch
            .argv
            .windows(2)
            .any(|w| w == ["-J", "jump@203.0.113.10:2200"])
    );
    assert!(
        fleet_launch
            .argv
            .iter()
            .all(|arg| !arg.contains("--from-sequence"))
    );
    assert_eq!(
        fleet_launch.resume_jsonl.as_deref(),
        Some("{\"type\":\"resume\",\"from_sequence\":99}\n")
    );
}

#[test]
fn contiguous_sequence_tracker_detects_gaps_without_advancing_watermark() {
    let mut tracker = SeenSequenceTracker::new();
    tracker.seed_watermark("agent-x", 7);

    // Duplicates / stale replays are ignored cleanly.
    assert_eq!(
        tracker.accept_event("agent-x", 6),
        SequenceDecision::Duplicate
    );
    assert_eq!(
        tracker.accept_event("agent-x", 7),
        SequenceDecision::Duplicate
    );
    assert_eq!(tracker.last_applied("agent-x"), Some(7));

    // Discontinuous jump 7 -> 10 reports explicit Gap WITHOUT advancing past 7!
    assert_eq!(
        tracker.accept_event("agent-x", 10),
        SequenceDecision::Gap {
            expected: 8,
            observed: 10,
        }
    );
    assert_eq!(tracker.last_applied("agent-x"), Some(7));
    assert_eq!(tracker.next_from_sequence("agent-x"), 8);
    assert_eq!(tracker.checked_next_from_sequence("agent-x"), Some(8));

    let (gap_cmd, gap_json) = SceneRestorer::resume_command_for_gap(8).unwrap();
    assert_eq!(gap_cmd, HeadlessResumeCommand::new(8));
    assert_eq!(gap_json, r#"{"type":"resume","from_sequence":8}"#);

    // Replaying the missing suffix 8, 9, 10 advances cleanly to 10.
    assert_eq!(tracker.accept_event("agent-x", 8), SequenceDecision::Apply);
    assert_eq!(tracker.last_applied("agent-x"), Some(8));
    assert_eq!(tracker.accept_event("agent-x", 9), SequenceDecision::Apply);
    assert_eq!(tracker.last_applied("agent-x"), Some(9));
    assert_eq!(tracker.accept_event("agent-x", 10), SequenceDecision::Apply);
    assert_eq!(tracker.last_applied("agent-x"), Some(10));

    // Re-seeing 8, 9, 10 is now a duplicate (never re-runs tools).
    for dup in [8_u64, 9, 10] {
        assert_eq!(
            tracker.accept_event("agent-x", dup),
            SequenceDecision::Duplicate
        );
    }

    // Fresh unseen stream rejects non-zero first event as a Gap without setting watermark.
    assert_eq!(
        tracker.accept_event("agent-fresh", 3),
        SequenceDecision::Gap {
            expected: 0,
            observed: 3,
        }
    );
    assert_eq!(tracker.last_applied("agent-fresh"), None);
    for seq in 0..=3_u64 {
        assert_eq!(
            tracker.accept_event("agent-fresh", seq),
            SequenceDecision::Apply
        );
    }
    assert_eq!(tracker.last_applied("agent-fresh"), Some(3));

    // Authoritative snapshot advances watermark safely; u64::MAX never overflows.
    tracker.apply_authoritative_snapshot("agent-x", 25);
    assert_eq!(
        tracker.accept_event("agent-x", 25),
        SequenceDecision::Duplicate
    );
    assert_eq!(tracker.accept_event("agent-x", 26), SequenceDecision::Apply);

    tracker.seed_watermark("agent-max", u64::MAX);
    assert_eq!(tracker.checked_next_from_sequence("agent-max"), None);
    assert_eq!(
        tracker.accept_event("agent-max", u64::MAX),
        SequenceDecision::Duplicate
    );
}

#[test]
fn retired_goal_checkpoint_entries_produce_zero_agent_resume_actions() {
    let dir = TempDir::new().unwrap();
    let cp_path = dir.path().join("durable").join("scene.json");

    let mut cp = SceneCheckpoint::new(
        "ws-main",
        vec![WorkspaceCheckpoint {
            workspace_id: "ws-main".to_owned(),
            active_page_id: "pg-1".to_owned(),
            pages: vec![PageCheckpoint {
                page_id: "pg-1".to_owned(),
                cwd: "/srv/repo".to_owned(),
                layout: BentoLayoutSpec::preset_default(PresetKind::Project),
                panes: vec![PaneCheckpoint {
                    pane_id: "pane-0".to_owned(),
                    pty_id: "pty-1".to_owned(),
                    cwd: "/srv/repo".to_owned(),
                    ring_seq: 64,
                }],
            }],
        }],
        1_700_000_000_999,
    );
    // Mix live headless cursors with retired legacy `goal:<target>` keys and goal_daemons.
    cp.headless_last_sequence
        .insert("worker-live".to_owned(), 12);
    cp.headless_last_sequence.insert("worker-two".to_owned(), 3);
    cp.headless_last_sequence
        .insert("goal:build-all".to_owned(), 5);
    cp.headless_last_sequence
        .insert("goal:lint-fix".to_owned(), 2);
    cp.upsert_goal_daemon(GoalDaemonCheckpoint {
        target: "build-all".to_owned(),
        goal_id: "g-1".to_owned(),
        session_path: "/srv/repo/.zenpi/goal.jsonl".to_owned(),
        status: "running".to_owned(),
        pid: Some(1234),
        pid_alive: false,
        attempts_used: 5,
        receipt_count: 5,
        latest_receipt_status: Some("failed".to_owned()),
        updated_at_ms: 1_700_000_000_999,
    });
    save_checkpoint(&cp_path, &cp).unwrap();

    let loaded = load_checkpoint(&cp_path).unwrap();
    assert_eq!(loaded.retired_goal_cursors().len(), 2);
    assert_eq!(loaded.live_headless_cursors().len(), 2);

    let restorer = SceneRestorer::new();
    let plan = restorer
        .plan_from_checkpoint(&loaded, None, &BTreeMap::new(), &BTreeSet::new())
        .unwrap();
    let resumed_ids: Vec<(&str, u64)> = plan
        .agent_resumes
        .iter()
        .map(|a| (a.agent_id.as_str(), a.from_sequence))
        .collect();
    assert_eq!(resumed_ids, vec![("worker-live", 13), ("worker-two", 4)]);
    assert!(
        plan.agent_resumes
            .iter()
            .all(|a| !a.agent_id.starts_with("goal:"))
    );

    // Even a raw legacy SessionRecoverySnapshot carrying `goal:*` produces zero goal resumes.
    let mut raw_snapshot = loaded.to_recovery_snapshot().unwrap();
    raw_snapshot
        .headless_sequences
        .insert("goal:legacy-target".to_owned(), 9);
    let raw_plan = restorer.plan(&raw_snapshot, &BTreeSet::new()).unwrap();
    assert_eq!(raw_plan.agent_resumes.len(), 2);
    assert!(
        raw_plan
            .agent_resumes
            .iter()
            .all(|a| !a.agent_id.starts_with("goal:"))
    );
}

struct BlockingIsolatedDialer {
    stalled_entered: Mutex<bool>,
    stalled_entered_cv: Condvar,
    release_stalled: Mutex<bool>,
    release_stalled_cv: Condvar,
    healthy_key: PresentedHostKey,
    stalled_key: PresentedHostKey,
    stalled_establish_calls: Mutex<usize>,
}

impl BlockingIsolatedDialer {
    fn new(healthy_key: PresentedHostKey, stalled_key: PresentedHostKey) -> Self {
        Self {
            stalled_entered: Mutex::new(false),
            stalled_entered_cv: Condvar::new(),
            release_stalled: Mutex::new(false),
            release_stalled_cv: Condvar::new(),
            healthy_key,
            stalled_key,
            stalled_establish_calls: Mutex::new(0),
        }
    }

    fn wait_stalled_entered(&self) {
        let guard = self.stalled_entered.lock().unwrap();
        let (guard, _) = self
            .stalled_entered_cv
            .wait_timeout_while(guard, Duration::from_secs(5), |entered| !*entered)
            .unwrap();
        assert!(*guard, "stalled worker never entered dial");
    }

    fn release_stalled(&self) {
        let mut released = self.release_stalled.lock().unwrap();
        *released = true;
        self.release_stalled_cv.notify_all();
    }
}

impl IsolatedReconnectDialer for BlockingIsolatedDialer {
    fn fetch_host_key(&self, target: &ReconnectTarget) -> Result<PresentedHostKey, String> {
        if target.host_id == "stalled-vpn" {
            {
                let mut entered = self.stalled_entered.lock().unwrap();
                *entered = true;
                self.stalled_entered_cv.notify_all();
            }
            let guard = self.release_stalled.lock().unwrap();
            let _ = self
                .release_stalled_cv
                .wait_timeout_while(guard, Duration::from_secs(5), |released| !*released)
                .unwrap();
            return Ok(self.stalled_key.clone());
        }
        Ok(self.healthy_key.clone())
    }

    fn establish(&self, target: &ReconnectTarget) -> Result<(), String> {
        if target.host_id == "stalled-vpn" {
            *self.stalled_establish_calls.lock().unwrap() += 1;
        }
        Ok(())
    }
}

#[test]
fn per_host_slow_dial_isolation_never_delays_healthy_host_reconnects() {
    let dir = TempDir::new().unwrap();
    let healthy_key = sample_key(12);
    let pinned_stalled_key = sample_key(34);
    let evil_stalled_key = sample_key(99);
    let kh = pin_host(&dir, "healthy.example", 22, &healthy_key);
    record_tofu_entry(
        &kh,
        "vpn.example",
        22,
        &pinned_stalled_key.key_type,
        &pinned_stalled_key.key_blob,
    )
    .unwrap();

    let mut coord = ReconnectCoordinator::new();
    coord.register_host("stalled-vpn", ReconnectPolicy::default(), 0);
    coord.register_host("healthy-box", ReconnectPolicy::default(), 0);
    let mut jitter = ZeroJitter;
    for id in ["stalled-vpn", "healthy-box"] {
        coord.host_mut(id).unwrap().on_connected(0).unwrap();
        coord.host_mut(id).unwrap().on_disconnect(100, "drop");
        coord
            .host_mut(id)
            .unwrap()
            .schedule_next_retry(100, &mut jitter);
    }

    let targets = vec![
        ReconnectTarget::new("stalled-vpn", "vpn.example", 22, kh.clone()),
        ReconnectTarget::new("healthy-box", "healthy.example", 22, kh),
    ];
    let dialer = Arc::new(BlockingIsolatedDialer::new(
        healthy_key.clone(),
        evil_stalled_key,
    ));

    // Dispatch returns immediately without blocking on stalled-vpn.
    let started = Instant::now();
    let dispatched = coord.dispatch_all_due(&targets, 1_100, dialer.clone());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "dispatch_all_due must be non-blocking"
    );
    assert_eq!(
        dispatched,
        vec![
            (
                "stalled-vpn".to_owned(),
                ReconnectAttemptOutcome::InProgress { attempt: 1 }
            ),
            (
                "healthy-box".to_owned(),
                ReconnectAttemptOutcome::InProgress { attempt: 1 }
            ),
        ]
    );

    // Wait until stalled-vpn is confirmed blocked inside its dial.
    dialer.wait_stalled_entered();

    // Poll until healthy-box completes WHILE stalled-vpn remains blocked!
    let mut healthy_done = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && healthy_done.is_none() {
        for (id, outcome) in coord.poll_completed(1_150, &mut jitter) {
            if id == "healthy-box" {
                healthy_done = Some(outcome);
            }
        }
        if healthy_done.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(
        healthy_done,
        Some(ReconnectAttemptOutcome::Connected {
            attempt: 1,
            fingerprint_sha256: sha256_fingerprint(&healthy_key.key_blob),
        })
    );
    assert_eq!(
        coord.host("healthy-box").unwrap().state(),
        &ReconnectState::Healthy
    );
    assert!(coord.is_in_flight("stalled-vpn"));

    // Even a SECOND disconnect + reconnect on healthy-box finishes while stalled-vpn is stuck.
    coord
        .host_mut("healthy-box")
        .unwrap()
        .on_disconnect(2_000, "blip");
    coord
        .host_mut("healthy-box")
        .unwrap()
        .schedule_next_retry(2_000, &mut jitter);
    let second = coord.dispatch_all_due(&targets, 3_000, dialer.clone());
    assert_eq!(
        second[0],
        (
            "stalled-vpn".to_owned(),
            ReconnectAttemptOutcome::InProgress { attempt: 1 }
        )
    );
    assert_eq!(
        second[1],
        (
            "healthy-box".to_owned(),
            ReconnectAttemptOutcome::InProgress { attempt: 1 }
        )
    );
    let mut healthy_second = None;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2 && healthy_second.is_none() {
        for (id, outcome) in coord.poll_completed(3_050, &mut jitter) {
            if id == "healthy-box" {
                healthy_second = Some(outcome);
            }
        }
        if healthy_second.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(matches!(
        healthy_second,
        Some(ReconnectAttemptOutcome::Connected { .. })
    ));

    // Release stalled-vpn -> its swapped key triggers fail-closed HaltedMitm without establish()!
    dialer.release_stalled();
    let mut stalled_done = None;
    let deadline3 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline3 && stalled_done.is_none() {
        for (id, outcome) in coord.poll_completed(4_000, &mut jitter) {
            if id == "stalled-vpn" {
                stalled_done = Some(outcome);
            }
        }
        if stalled_done.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(matches!(
        stalled_done,
        Some(ReconnectAttemptOutcome::HaltedMitm { challenge }) if challenge.is_mismatch
    ));
    assert_eq!(*dialer.stalled_establish_calls.lock().unwrap(), 0);
    assert_eq!(coord.in_flight_count(), 0);
}

#[derive(Default)]
struct JumpMockRunner {
    keys_by_host_port: BTreeMap<(String, u16), PresentedHostKey>,
    fetched_hops: Vec<(String, u16, Option<String>)>,
    commands: Vec<CommandRequest>,
}

impl SshRunner for JumpMockRunner {
    fn run(&mut self, request: &CommandRequest) -> Result<CommandResponse, RemoteSessionError> {
        self.commands.push(request.clone());
        Ok(CommandResponse {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }

    fn fetch_host_key(
        &mut self,
        host: &zenpi::ssh::ResolvedHost,
    ) -> Result<PresentedHostKey, RemoteSessionError> {
        self.fetched_hops
            .push((host.hostname.clone(), host.port, host.proxy_jump.clone()));
        self.keys_by_host_port
            .get(&(host.hostname.clone(), host.port))
            .cloned()
            .ok_or_else(|| {
                RemoteSessionError::Transport(format!("missing key for {}", host.hostname))
            })
    }

    fn read_sftp_file(
        &mut self,
        _sftp_argv: &[String],
        _remote_path: &str,
        _max_bytes: usize,
    ) -> Result<Vec<u8>, RemoteSessionError> {
        Ok(Vec::new())
    }
}

struct JumpReconnectDialer {
    jump_key: PresentedHostKey,
    target_key: PresentedHostKey,
    jump_fetches: usize,
    target_fetches: usize,
    establishes: usize,
}

impl ReconnectDialer for JumpReconnectDialer {
    fn fetch_host_key(&mut self, _host_id: &str) -> Result<PresentedHostKey, String> {
        self.target_fetches += 1;
        Ok(self.target_key.clone())
    }

    fn fetch_jump_host_key(
        &mut self,
        _host_id: &str,
        _hop: &ReconnectJumpHop,
    ) -> Result<PresentedHostKey, String> {
        self.jump_fetches += 1;
        Ok(self.jump_key.clone())
    }

    fn establish(&mut self, _host_id: &str) -> Result<(), String> {
        self.establishes += 1;
        Ok(())
    }
}

#[test]
fn proxy_jump_host_key_verification_consistency_and_mitm_rejection_on_reconnect() {
    let dir = TempDir::new().unwrap();
    let bastion_key = sample_key(20);
    let private_key = sample_key(30);
    let evil_key = sample_key(99);
    let kh = pin_host(&dir, "203.0.113.10", 2200, &bastion_key);

    let cfg = parse_ssh_config(
        "Host bastion\n  HostName 203.0.113.10\n  User jump\n  Port 2200\n\
         Host private-worker\n  HostName 10.200.0.5\n  User deploy\n  Port 2222\n  ProxyJump bastion\n",
    )
    .unwrap();
    let resolved = resolve_host(&cfg, "private-worker");
    let chain = cfg.resolve_jump_chain(&resolved).unwrap();
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].hostname, "203.0.113.10");
    assert_eq!(chain[0].port, 2200);
    assert_eq!(chain[0].proxy_jump, None);
    assert_eq!(chain[1].hostname, "10.200.0.5");
    assert_eq!(chain[1].port, 2222);
    assert_eq!(
        chain[1].proxy_jump.as_deref(),
        Some("jump@203.0.113.10:2200")
    );

    // Direct hop fetches via local ssh-keyscan; jumped target fetches THROUGH bastion ssh!
    let bastion_fetch = build_host_key_fetch_request(&chain[0], Some(&kh)).unwrap();
    assert_eq!(bastion_fetch.program, "ssh-keyscan");
    assert!(bastion_fetch.args.windows(2).any(|w| w == ["-p", "2200"]));
    assert_eq!(bastion_fetch.args.last().unwrap(), "203.0.113.10");

    let private_fetch = build_host_key_fetch_request(&chain[1], Some(&kh)).unwrap();
    assert_eq!(private_fetch.program, "ssh");
    assert!(
        private_fetch
            .args
            .windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=yes"])
    );
    assert!(private_fetch.args.windows(2).any(|w| w == ["-p", "2200"]));
    assert!(private_fetch.args.contains(&"jump@203.0.113.10".to_owned()));
    assert!(
        private_fetch
            .args
            .last()
            .unwrap()
            .contains("ssh-keyscan -T 10 -p 2222 -- 10.200.0.5")
    );

    // Final SSH connection argv matches the exact same canonical `-J` hop.
    let conn_argv = build_ssh_argv(&chain[1], &SshInvocationOptions::default(), None).unwrap();
    assert!(
        conn_argv
            .windows(2)
            .any(|w| w == ["-J", "jump@203.0.113.10:2200"])
    );

    // SshTransport verifies bastion first (already pinned) then prompts TOFU for private-worker.
    let mut runner = JumpMockRunner::default();
    runner
        .keys_by_host_port
        .insert(("203.0.113.10".to_owned(), 2200), bastion_key.clone());
    runner
        .keys_by_host_port
        .insert(("10.200.0.5".to_owned(), 2222), private_key.clone());
    let mut transport = SshTransport::new(cfg.clone(), kh.clone(), Box::new(runner));
    assert_eq!(
        transport.connect("private-worker").unwrap(),
        ConnectionPhase::HostKeyPrompt
    );
    let challenge = transport.pending_host_key().unwrap();
    assert_eq!(challenge.host, "10.200.0.5");
    assert_eq!(challenge.port, 2222);
    assert!(!challenge.is_mismatch);
    transport
        .resolve_host_key(&challenge, HostKeyDecision::TrustAndSave)
        .unwrap();
    assert_eq!(transport.phase(), ConnectionPhase::Connected);

    // Fleet reconnect targets automatically include the resolved ProxyJump hop!
    let mut fleet = RemoteFleet::new(cfg);
    fleet.register_ssh_config_hosts(0).unwrap();
    let targets = fleet.build_reconnect_targets(&kh);
    let priv_target = targets
        .iter()
        .find(|t| t.host_id == "private-worker")
        .unwrap()
        .clone();
    assert_eq!(priv_target.proxy_jump_hops.len(), 1);
    assert_eq!(priv_target.proxy_jump_hops[0].hostname, "203.0.113.10");
    assert_eq!(priv_target.proxy_jump_hops[0].port, 2200);

    // MITM on jump hop halts IMMEDIATELY without probing private target or calling establish().
    let mut coord = ReconnectCoordinator::new();
    coord.register_host("private-worker", ReconnectPolicy::default(), 0);
    let mut jitter = ZeroJitter;
    coord
        .host_mut("private-worker")
        .unwrap()
        .on_connected(0)
        .unwrap();
    coord
        .host_mut("private-worker")
        .unwrap()
        .on_disconnect(100, "drop");
    coord
        .host_mut("private-worker")
        .unwrap()
        .schedule_next_retry(100, &mut jitter);
    let mut bad_jump_dialer = JumpReconnectDialer {
        jump_key: evil_key.clone(),
        target_key: private_key.clone(),
        jump_fetches: 0,
        target_fetches: 0,
        establishes: 0,
    };
    let jump_mitm = coord.step_host_reconnect(
        &priv_target,
        1_100,
        false,
        &mut jitter,
        &mut bad_jump_dialer,
    );
    assert!(matches!(
        jump_mitm,
        ReconnectAttemptOutcome::HaltedMitm { challenge }
            if challenge.host == "203.0.113.10" && challenge.port == 2200 && challenge.is_mismatch
    ));
    assert_eq!(bad_jump_dialer.jump_fetches, 1);
    assert_eq!(bad_jump_dialer.target_fetches, 0);
    assert_eq!(bad_jump_dialer.establishes, 0);

    // MITM on private target (with valid bastion) also halts fail-closed without establish().
    let mut coord2 = ReconnectCoordinator::new();
    coord2.register_host("private-worker", ReconnectPolicy::default(), 0);
    coord2
        .host_mut("private-worker")
        .unwrap()
        .on_connected(0)
        .unwrap();
    coord2
        .host_mut("private-worker")
        .unwrap()
        .on_disconnect(100, "drop");
    coord2
        .host_mut("private-worker")
        .unwrap()
        .schedule_next_retry(100, &mut jitter);
    let mut bad_target_dialer = JumpReconnectDialer {
        jump_key: bastion_key,
        target_key: evil_key,
        jump_fetches: 0,
        target_fetches: 0,
        establishes: 0,
    };
    let target_mitm = coord2.step_host_reconnect(
        &priv_target,
        1_100,
        false,
        &mut jitter,
        &mut bad_target_dialer,
    );
    assert!(matches!(
        target_mitm,
        ReconnectAttemptOutcome::HaltedMitm { challenge }
            if challenge.host == "10.200.0.5" && challenge.port == 2222 && challenge.is_mismatch
    ));
    assert_eq!(bad_target_dialer.jump_fetches, 1);
    assert_eq!(bad_target_dialer.target_fetches, 1);
    assert_eq!(bad_target_dialer.establishes, 0);
}

#[test]
fn remote_fleet_separates_logical_agent_dag_from_infrastructural_host_edges() {
    let cfg = parse_ssh_config("Host gpu-01\n  HostName 10.0.5.10\n  User ops\n").unwrap();
    let mut fleet = RemoteFleet::new(cfg);
    fleet.register_ssh_config_hosts(0).unwrap();
    fleet.record_connected("gpu-01", Some(9), 100).unwrap();

    // Two unrelated independent agents + one logical parent-child pair ALL on gpu-01.
    fleet
        .upsert_worker(
            RemoteWorkerNode::independent("solo-a", "gpu-01")
                .with_cwd("/srv/a")
                .with_from_sequence(10),
        )
        .unwrap();
    fleet
        .upsert_worker(RemoteWorkerNode::independent("solo-b", "gpu-01").with_cwd("/srv/b"))
        .unwrap();
    fleet
        .upsert_worker(RemoteWorkerNode::independent("lead", "gpu-01").with_cwd("/srv/team"))
        .unwrap();
    fleet
        .upsert_worker(
            RemoteWorkerNode::spawned("child", "gpu-01", "lead")
                .with_edge_kind(AgentEdgeKind::Spawn)
                .with_cwd("/srv/team"),
        )
        .unwrap();

    // Full wire graph preserves `ssh-host:gpu-01` anchor and tagged infra edges.
    let wire = fleet.to_agent_graph_snapshot("/proj", 500);
    let roundtrip = parse_agent_graph_bytes(&to_json_bytes(&wire).unwrap()).unwrap();
    assert_eq!(roundtrip, wire);
    assert!(wire.agents.iter().any(|a| is_infra_host_node_id(&a.id)));
    let infra_edges: Vec<_> = wire
        .edges
        .iter()
        .filter(|e| is_host_membership_edge(e))
        .collect();
    assert_eq!(infra_edges.len(), 4);
    assert!(
        infra_edges
            .iter()
            .all(|e| e.label.starts_with(INFRA_HOST_EDGE_TAG))
    );
    assert!(
        wire.edges
            .iter()
            .any(|e| e.from == "lead" && e.to == "child" && !is_host_membership_edge(e))
    );

    // Logical partitioning separates unrelated agents on the same SSH host!
    let logical = fleet.partition_logical_agent_graph("/proj", 500);
    let via_options = partition_agent_graph_with_options(&wire, &PartitionOptions::logical_only());
    assert_eq!(logical, via_options);

    let card_ids: BTreeSet<&str> = logical
        .independent_cards
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(card_ids, BTreeSet::from(["solo-a", "solo-b"]));
    assert!(
        logical
            .independent_cards
            .iter()
            .all(|c| c.host == "gpu-01" && !is_infra_host_node_id(&c.id))
    );

    // Only the real logical `lead -> child` relationship forms a DAG cluster.
    assert_eq!(logical.dag_clusters.len(), 1);
    let cluster_ids: BTreeSet<&str> = logical.dag_clusters[0]
        .nodes
        .iter()
        .map(|n| n.agent.id.as_str())
        .collect();
    assert_eq!(cluster_ids, BTreeSet::from(["lead", "child"]));
    assert_eq!(logical.dag_clusters[0].edges.len(), 1);
    assert_eq!(logical.dag_clusters[0].edges[0].edge.from, "lead");
    assert_eq!(logical.dag_clusters[0].edges[0].edge.to, "child");

    // Logical-only snapshot drops ssh-host:* nodes and host-membership edges.
    let logical_snap = fleet.to_logical_agent_graph_snapshot("/proj", 500);
    assert!(
        logical_snap
            .agents
            .iter()
            .all(|a| !is_infra_host_node_id(&a.id))
    );
    assert!(
        logical_snap
            .edges
            .iter()
            .all(|e| !is_host_membership_edge(e))
    );
}
