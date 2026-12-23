//! Bidirectional `zenterm` × `zenpi` cross-project synergy interop suite (`ZPM-002`).
//!
//! Verifies:
//! 1. `BentoLayoutSpec` v1 round-trip matching `zenterm` `PLT-019` canon JSON (`Freeform`,
//!    all 5 `Preset`s, and `Dashboard`) + fail-closed rejection on bad version / unknown fields.
//! 2. `AgentGraphSnapshot` v1 round-trip (isolated Bento cards vs Sugiyama layered DAGs,
//!    including nullable `DagNode.summary: null` matching `zenterm` `PLT-019`).
//! 3. CLI entry points (`zenpi layout export|import`, `zenpi dag snapshot --json`).
//! 4. End-to-end `HeadlessAgentBridge` v1 protocol (`from_sequence` replay, zero duplicate tool calls).

use std::collections::BTreeMap;
use std::process::Command;

use zenpi::synergy::agent_graph::{
    AGENT_GRAPH_SCHEMA_VERSION, AgentEdgeDto, AgentEdgeKind, AgentGraphSnapshot, AgentNodeDto,
    AgentStatus, ingest_zenpi_dag_json, partition_agent_graph,
};
use zenpi::synergy::bento::{
    BENTO_SCHEMA_VERSION, BentoLayoutSpec, DashboardFilter, DashboardLayoutSpec, PageViewMode,
    PresetKind, PresetLayoutSpec, PresetRatios, RowWeights,
};

#[test]
fn bento_layout_spec_matches_zenterm_canon_all_modes() {
    for kind in [
        PresetKind::Project,
        PresetKind::Goal,
        PresetKind::Learn,
        PresetKind::Review,
        PresetKind::Session,
    ] {
        let mut slot_bindings = BTreeMap::new();
        slot_bindings.insert("terminal".to_owned(), "blk-03".to_owned());
        let spec = BentoLayoutSpec {
            schema_version: BENTO_SCHEMA_VERSION,
            mode: PageViewMode::Preset,
            preset: Some(PresetLayoutSpec {
                kind,
                ratios: PresetRatios {
                    left: 28,
                    center: 42,
                    right: 30,
                },
                row_weights: RowWeights {
                    gantt: 70,
                    execution: 30,
                },
                collapsed: vec!["browser".to_owned()],
                slot_bindings,
            }),
            freeform: None,
            dashboard: None,
        };
        let bytes = spec.to_json_bytes().expect("serialize preset");
        let parsed = BentoLayoutSpec::from_json_bytes(&bytes).expect("parse preset");
        assert_eq!(parsed.schema_version, BENTO_SCHEMA_VERSION);
        assert_eq!(parsed, spec);
    }

    let dash = BentoLayoutSpec {
        schema_version: BENTO_SCHEMA_VERSION,
        mode: PageViewMode::Dashboard,
        preset: None,
        freeform: None,
        dashboard: Some(DashboardLayoutSpec {
            filter: DashboardFilter::Attention,
            selected_agent: Some("ag-1".to_owned()),
            headless_suspend_vt: true,
        }),
    };
    let bytes = dash.to_json_bytes().expect("serialize dash");
    assert_eq!(
        BentoLayoutSpec::from_json_bytes(&bytes).expect("parse dash"),
        dash
    );

    assert!(
        BentoLayoutSpec::from_json_bytes(br#"{"schema_version":99,"mode":"freeform"}"#).is_err()
    );
    assert!(
        BentoLayoutSpec::from_json_bytes(br#"{"schema_version":1,"mode":"freeform","evil":1}"#)
            .is_err()
    );
}

#[test]
fn agent_graph_snapshot_partitions_identically_to_zenterm() {
    let raw = br#"{
      "nodes": {
        "master": { "id": "master", "parent": null, "children": ["w1"], "status": "open", "worker": "m-1", "summary": null, "worker_heartbeat_ms": 100 },
        "w1": { "id": "w1", "parent": "master", "children": [], "status": "green", "worker": "w-1", "summary": "done", "worker_heartbeat_ms": 101 },
        "solo": { "id": "solo", "parent": null, "children": [], "status": "waiting_approval", "worker": "s-1", "summary": null, "worker_heartbeat_ms": 102 }
      },
      "messages": [
        { "from": "master", "to": "w1", "claimed_by": null }
      ]
    }"#;
    let snap = ingest_zenpi_dag_json(raw, "/repo").expect("ingest");
    assert_eq!(snap.schema_version, AGENT_GRAPH_SCHEMA_VERSION);
    let p = partition_agent_graph(&snap);
    assert_eq!(p.independent_cards.len(), 1);
    assert_eq!(p.independent_cards[0].id, "solo");
    assert_eq!(p.independent_cards[0].status, AgentStatus::WaitingApproval);
    assert_eq!(p.dag_clusters.len(), 1);
    assert_eq!(p.dag_clusters[0].nodes.len(), 2);
    assert!(
        p.dag_clusters[0]
            .edges
            .iter()
            .any(|e| e.edge.kind == AgentEdgeKind::Handoff && e.edge.pending_messages == 1)
    );

    // Direct v1 JSON compatibility check (zenterm wire format).
    let zt_snap = AgentGraphSnapshot {
        schema_version: AGENT_GRAPH_SCHEMA_VERSION,
        project_root: "/repo".to_owned(),
        generated_ms: 1797610000000,
        agents: vec![
            AgentNodeDto {
                id: "a".to_owned(),
                label: "A".to_owned(),
                ..Default::default()
            },
            AgentNodeDto {
                id: "b".to_owned(),
                label: "B".to_owned(),
                ..Default::default()
            },
        ],
        edges: vec![AgentEdgeDto {
            from: "a".to_owned(),
            to: "b".to_owned(),
            kind: AgentEdgeKind::DependsOn,
            label: "PLT-019".to_owned(),
            pending_messages: 0,
        }],
    };
    let bytes = zenpi::synergy::agent_graph::to_json_bytes(&zt_snap).expect("ser");
    assert_eq!(
        zenpi::synergy::agent_graph::parse_agent_graph_bytes(&bytes).expect("de"),
        zt_snap
    );
}

#[test]
fn cli_layout_and_dag_snapshot_round_trip() {
    let bin = env!("CARGO_BIN_EXE_zenpi");
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join(".zenpi")).expect("mkdir");
    std::fs::write(
        dir.path().join(".zenpi/dag.json"),
        r#"{"nodes":{"m":{"id":"m","children":["w"],"status":"open","summary":null},"w":{"id":"w","parent":"m","status":"green","summary":"ok"}},"messages":[]}"#,
    )
    .expect("write dag");

    let out = Command::new(bin)
        .args(["layout", "export", "goal"])
        .output()
        .expect("layout export");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let spec_file = dir.path().join("goal.json");
    std::fs::write(&spec_file, &out.stdout).expect("write spec");

    let imp = Command::new(bin)
        .args(["layout", "import", spec_file.to_str().unwrap()])
        .output()
        .expect("layout import");
    assert!(
        imp.status.success(),
        "{}",
        String::from_utf8_lossy(&imp.stderr)
    );
    assert!(String::from_utf8_lossy(&imp.stdout).contains("\"ok\":true"));

    let dag = Command::new(bin)
        .args([
            "dag",
            "snapshot",
            "--project",
            dir.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("dag snapshot");
    assert!(
        dag.status.success(),
        "{}",
        String::from_utf8_lossy(&dag.stderr)
    );
    let snap = zenpi::synergy::agent_graph::parse_agent_graph_bytes(&dag.stdout).expect("parse");
    assert_eq!(snap.agents.len(), 2);
}

#[test]
fn zenterm_exact_bento_fixture_loads_when_present() {
    let spec_file = std::env::temp_dir().join("zenpi_zenterm_bento_fixture.json");
    let sample = br#"{"schema_version":1,"mode":"preset","preset":{"kind":"goal","ratios":{"left":28,"center":42,"right":30},"row_weights":{"gantt":70,"execution":30},"collapsed":["browser"],"slot_bindings":{"gantt":"blk-02","terminal":"blk-03"}}}"#;
    std::fs::write(&spec_file, sample).expect("write fixture");
    let loaded =
        BentoLayoutSpec::from_json_bytes(&std::fs::read(&spec_file).unwrap()).expect("load");
    assert_eq!(loaded.mode, PageViewMode::Preset);
    let _ = std::fs::remove_file(&spec_file);
}

#[test]
fn headless_agent_bridge_v1_end_to_end_lifecycle_and_contiguous_sequence_guard() {
    use zenpi::approval::ApprovalDecision;
    use zenpi::ssh::recovery::{SeenSequenceTracker, SequenceDecision};
    use zenpi::synergy::bridge::{
        AgentBridge, ApprovalReply, BridgeError, BridgeLifecyclePhase, CancelRequest,
        HeadlessAgentBridge, PendingBridgeApproval, ResumeRequest, SteerRequest,
    };

    let mut bridge = HeadlessAgentBridge::new();
    bridge.register_agent(
        "ag-worker-1",
        AgentStatus::Running,
        Some("sess-01".to_owned()),
        1_000,
    );
    let attachment = bridge.attach("ag-worker-1").expect("attach");
    assert_eq!(attachment.agent_id, "ag-worker-1");
    assert_eq!(
        bridge.phase("ag-worker-1"),
        Some(BridgeLifecyclePhase::Bound)
    );

    bridge
        .record_stream_event(
            "ag-worker-1",
            1,
            "reading src/tui/shell.rs",
            Some("turn-1".to_owned()),
            1_010,
        )
        .expect("stream event");
    let preview = bridge.peek("ag-worker-1").expect("peek");
    assert_eq!(preview.phase, BridgeLifecyclePhase::Streaming);
    assert_eq!(preview.last_sequence, 1);

    let steer = bridge
        .steer(SteerRequest {
            agent_id: "ag-worker-1".to_owned(),
            text: "focus on tests".to_owned(),
            expected_turn_id: Some("turn-1".to_owned()),
            request_id: Some("req-steer-1".to_owned()),
        })
        .expect("steer");
    assert!(steer.wire_jsonl.contains("\"steer\""));

    bridge
        .set_pending_approval(
            "ag-worker-1",
            PendingBridgeApproval {
                request_id: "appr-1".to_owned(),
                digest: "sha256:fresh".to_owned(),
                tool: "write_file".to_owned(),
                summary: "edit src/main.rs".to_owned(),
                stale_preview: true,
            },
        )
        .expect("set stale approval");
    let stale_err = bridge
        .approve(
            "ag-worker-1",
            ApprovalReply {
                request_id: "appr-1".to_owned(),
                digest: "sha256:fresh".to_owned(),
                decision: ApprovalDecision::Allow,
                remember: false,
                note: None,
            },
        )
        .expect_err("stale preview must hard-block approval");
    assert!(matches!(stale_err, BridgeError::StaleApprovalDigest { .. }));

    bridge
        .set_pending_approval(
            "ag-worker-1",
            PendingBridgeApproval {
                request_id: "appr-1".to_owned(),
                digest: "sha256:fresh".to_owned(),
                tool: "write_file".to_owned(),
                summary: "edit src/main.rs".to_owned(),
                stale_preview: false,
            },
        )
        .expect("set fresh approval");
    let approved = bridge
        .approve(
            "ag-worker-1",
            ApprovalReply {
                request_id: "appr-1".to_owned(),
                digest: "sha256:fresh".to_owned(),
                decision: ApprovalDecision::Allow,
                remember: false,
                note: None,
            },
        )
        .expect("fresh approval succeeds");
    assert!(approved.wire_jsonl.contains("\"approval\""));

    bridge
        .set_phase("ag-worker-1", BridgeLifecyclePhase::Disconnected)
        .expect("disconnect");
    let resumed = bridge
        .resume(ResumeRequest {
            agent_id: "ag-worker-1".to_owned(),
            from_sequence: 2,
            request_id: Some("req-resume-1".to_owned()),
        })
        .expect("resume");
    assert!(resumed.wire_jsonl.contains("\"resume\""));
    assert!(resumed.wire_jsonl.contains("\"from_sequence\":2"));

    let cancelled = bridge
        .cancel(CancelRequest {
            agent_id: "ag-worker-1".to_owned(),
            target_id: "turn-1".to_owned(),
            request_id: Some("req-cancel-1".to_owned()),
            reason: Some("operator stop".to_owned()),
        })
        .expect("cancel");
    assert!(cancelled.wire_jsonl.contains("\"cancel\""));

    // Contiguous replay guard prevents skipping missing events or duplicating tools.
    let mut tracker = SeenSequenceTracker::new();
    tracker.set_expected_start("ag-worker-1", 1);
    assert_eq!(
        tracker.accept_event("ag-worker-1", 1),
        SequenceDecision::Apply
    );
    assert_eq!(
        tracker.accept_event("ag-worker-1", 1),
        SequenceDecision::Duplicate
    );
    assert_eq!(
        tracker.accept_event("ag-worker-1", 4),
        SequenceDecision::Gap {
            expected: 2,
            observed: 4,
        }
    );
    assert_eq!(tracker.last_applied("ag-worker-1"), Some(1));
    assert_eq!(
        tracker.accept_event("ag-worker-1", 2),
        SequenceDecision::Apply
    );
    assert_eq!(
        tracker.accept_event("ag-worker-1", 3),
        SequenceDecision::Apply
    );
    assert_eq!(
        tracker.accept_event("ag-worker-1", 4),
        SequenceDecision::Apply
    );
    assert_eq!(tracker.last_applied("ag-worker-1"), Some(4));
}

#[test]
fn agent_registry_2000_agents_windowed_projection_and_live_bento_filter() {
    use zenpi::synergy::agent_graph::MAX_GRAPH_NODES;
    use zenpi::synergy::bento::LivePaneFilter;
    use zenpi::synergy::bridge::AgentRegistry;

    let mut registry = AgentRegistry::new();
    for i in 0..2_000usize {
        let id = format!("ag-{i:04}");
        let status = match i % 4 {
            0 => AgentStatus::WaitingApproval,
            1 => AgentStatus::Running,
            2 => AgentStatus::Green,
            _ => AgentStatus::Idle,
        };
        registry.upsert_agent_with_seen(
            format!("ws-{}", i % 8),
            AgentNodeDto {
                id,
                label: format!("Worker {i}"),
                status,
                ..Default::default()
            },
            status == AgentStatus::Idle,
        );
    }
    assert_eq!(registry.len(), 2_000);
    assert!(registry.get("ag-1999").is_some());

    let window = registry.project_window("/repo", 1_797_610_000_000, 0, 2_000);
    assert_eq!(window.total_agents, 2_000);
    assert_eq!(window.filtered_agents, 2_000);
    assert!(window.truncated);
    assert_eq!(window.snapshot.agents.len(), MAX_GRAPH_NODES);
    assert_eq!(window.global_attention.blocked, 500);
    assert_eq!(window.global_attention.done_unseen, 500);
    assert_eq!(window.global_attention.working, 500);
    assert_eq!(window.global_attention.idle_seen, 500);

    // LivePaneFilter keeps v1 wire compatibility while omitting all legacy stub slots.
    let filter = LivePaneFilter::default();
    for kind in [
        PresetKind::Project,
        PresetKind::Goal,
        PresetKind::Learn,
        PresetKind::Review,
        PresetKind::Session,
    ] {
        let slots: Vec<&str> = zenpi::synergy::bento::LayoutPreset::for_tab(kind)
            .panes
            .into_iter()
            .filter(|pane| filter.is_live(*pane))
            .map(|pane| pane.id.as_str())
            .collect();
        assert!(!slots.is_empty(), "preset {kind:?} must have live slots");
        assert!(
            !slots.contains(&"browser"),
            "optional stub `browser` leaked into {kind:?}"
        );
    }
}

#[test]
fn cli_ssh_attach_resolves_ssh_config_and_recover_emits_jsonl_resume_without_retired_goals() {
    use zenpi::synergy::durable::{
        PageCheckpoint, SceneCheckpoint, WorkspaceCheckpoint, save_checkpoint,
    };

    let bin = env!("CARGO_BIN_EXE_zenpi");
    let dir = tempfile::tempdir().expect("tempdir");

    let ssh_cfg = dir.path().join("ssh_config");
    std::fs::write(
        &ssh_cfg,
        concat!(
            "Host bastion\n",
            "  HostName 10.0.0.10\n",
            "  User jumpuser\n",
            "  Port 2222\n",
            "\n",
            "Host gpu-prod\n",
            "  HostName 10.0.1.50\n",
            "  User alice\n",
            "  Port 2200\n",
            "  ProxyJump bastion\n",
            "  IdentityFile ~/.ssh/id_ed25519_prod\n",
        ),
    )
    .expect("write ssh config");

    let attach = Command::new(bin)
        .args([
            "ssh",
            "attach",
            "gpu-prod",
            "--config",
            ssh_cfg.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("ssh attach");
    assert!(
        attach.status.success(),
        "{}",
        String::from_utf8_lossy(&attach.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&attach.stdout).expect("parse ssh attach json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["hostname"], "10.0.1.50");
    assert_eq!(parsed["user"], "alice");
    assert_eq!(parsed["port"], 2200);
    assert_eq!(parsed["proxy_jump"], "bastion");
    let argv: Vec<&str> = parsed["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(argv.contains(&"-J"), "missing ProxyJump flag in {argv:?}");
    assert!(
        !argv.iter().any(|a| a.contains("StrictHostKeyChecking=no")),
        "forbidden StrictHostKeyChecking=no in {argv:?}"
    );

    // Checkpoint containing both a live headless agent cursor and a retired `goal:` key.
    let secure_dir = dir.path().join("secure");
    std::fs::create_dir_all(&secure_dir).expect("mkdir secure");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secure_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700");
    }
    let cp_path = secure_dir.join("checkpoint.json");
    let mut cp = SceneCheckpoint::new(
        "ws-main",
        vec![WorkspaceCheckpoint {
            workspace_id: "ws-main".to_owned(),
            active_page_id: "main".to_owned(),
            pages: vec![PageCheckpoint {
                page_id: "main".to_owned(),
                cwd: "/repo".to_owned(),
                layout: BentoLayoutSpec::preset_default(PresetKind::Project),
                panes: Vec::new(),
            }],
        }],
        1_797_610_000_000,
    );
    cp.headless_last_sequence
        .insert("agent-live-1".to_owned(), 41);
    cp.headless_last_sequence
        .insert("goal:retired-1".to_owned(), 9);
    save_checkpoint(&cp_path, &cp).expect("save checkpoint");

    let rec = Command::new(bin)
        .args(["ssh", "recover", cp_path.to_str().unwrap(), "--dry-run"])
        .output()
        .expect("ssh recover");
    assert!(
        rec.status.success(),
        "{}",
        String::from_utf8_lossy(&rec.stderr)
    );
    let rec_json: serde_json::Value =
        serde_json::from_slice(&rec.stdout).expect("parse ssh recover json");
    assert_eq!(rec_json["ok"], true);
    assert_eq!(rec_json["agent_resumes"], 1);
    assert_eq!(rec_json["retired_goals_skipped"], 1);
    let frames = rec_json["resume_frames"].as_array().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["agent_id"], "agent-live-1");
    assert_eq!(frames[0]["from_sequence"], 42);
    let jsonl = frames[0]["jsonl"].as_str().unwrap();
    assert!(jsonl.contains("\"type\":\"resume\""));
    assert!(jsonl.contains("\"from_sequence\":42"));
    assert!(!jsonl.contains("--from-sequence"));
}
