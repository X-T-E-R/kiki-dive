use kiki_dive_runtime::daemon::*;
#[tokio::test]
async fn a_late_release_cannot_displace_the_controller_after_pause_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let control = server.control();
    let first = control
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    let second = control
        .acquire_grant(GrantOwner::Tui, None)
        .await
        .unwrap()
        .unwrap();
    control.release_grant(first.id).await.unwrap();
    let action = IpcRequest::Submit {
        envelope: support::envelope(&control.status().await.unwrap()),
        owner: Some(GrantOwner::Mcp),
        update: kiki_dive_runtime::control::Update::Ready(kiki_dive_runtime::control::Action::Text("draft".into())),
    };
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Tui
        }
    );
    control.release_grant(second.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(kiki_dive_runtime::host::SubmissionOutcome::Applied { .. })
    ));
}

// Keep process-global home changes out of the test runner and its other tests.
fn isolated_home(name: &str) -> bool {
    if std::env::var("DESKDIVE_HOME_TEST").as_deref() == Ok(name) {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "-q"])
        .env("DESKDIVE_HOME_TEST", name)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

mod uplink_tests {
    #[cfg(unix)]
    pub(super) mod wire {
        use super::*;
        use kiki_dive_runtime::{
            control::CommandOutcome,
            daemon::{AgentPermissionDecision as Decision, JobRef, UplinkAdaptor, UplinkEvent},
        };
        use std::{sync::Arc, time::Duration};

        pub(crate) fn agent(
            kind: UplinkKind,
            script: &str,
        ) -> (tempfile::TempDir, Arc<dyn UplinkAdaptor>) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stdio fixture.py");
            let prelude = r#"
import json
def read(): return json.loads(input())
def send(**frame): print(json.dumps(frame), flush=True)
def rpc(**frame): send(jsonrpc="2.0", **frame)
"#;
            std::fs::write(&path, format!("{prelude}{script}")).unwrap();
            let agent = from_config(&UplinkConfig {
                enabled: true,
                kind,
                executable: "python3".into(),
                argv: vec![path.to_str().unwrap().into()],
            })
            .unwrap();
            (dir, agent)
        }

        async fn next(agent: &Arc<dyn UplinkAdaptor>) -> UplinkEvent {
            tokio::time::timeout(Duration::from_secs(3), agent.next_event())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }

        #[tokio::test]
        async fn local_task_stream_filters_jobs_and_fails_on_eof() {
            let (_dir, agent) = agent(
                UplinkKind::LocalStream,
                r#"
req=read()
assert req["type"]=="prompt"
job=req["job_ref"]
if req["text"]=="crash": raise SystemExit
send(type="finished",job_ref="other",outcome="completed")
send(type="progress",job_ref=job,message=req["text"])
assert read()=={"type":"steer","job_ref":job,"text":"more"}
send(type="finished",job_ref=job,outcome="planned")
"#,
            );
            assert!(!agent.capabilities().permissions);
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "go".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Planned
                }
            );
            let another = agent.prompt("crash".into()).await.unwrap().job_ref;
            assert_ne!(another, job);
            assert!(agent.cancel_job(job).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: another,
                    outcome: CommandOutcome::Failed
                }
            );
        }

        pub(crate) const CODEX: &str = r#"
def accept(method, result):
    req=read()
    assert req["method"]==method
    send(id=req["id"],result=result)
    return req["params"]
hello=accept("initialize",{})
assert "requiredHumanApproval" not in json.dumps(hello)
assert read()["method"]=="initialized"
accept("thread/start",{"thread":{"id":"thread"}})
start=accept("turn/start",{"turn":{"id":"current"}})
assert start["threadId"]=="thread" and start["input"][0]["text"]=="go"
"#;

        #[tokio::test]
        async fn codex_steers_the_active_turn_and_ignores_other_turns() {
            let preset = kiki_dive_runtime::daemon::local_stream::codex_app_server();
            assert_eq!(preset.argv, ["app-server"]);
            assert!(!preset.enabled);
            let (_dir, agent) = agent(
                preset.kind,
                &format!(
                    "{CODEX}{}",
                    r#"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"other","status":"failed"}})
send(method="item/agentMessage/delta",params={"threadId":"thread","turnId":"current","delta":"hello"})
params=accept("turn/steer",{"turnId":"current"})
assert params["expectedTurnId"]=="current" and params["input"][0]["text"]=="more"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"current","status":"completed"}})
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "hello".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }

        #[tokio::test]
        async fn cancellation_is_scoped_and_closes_the_pending_permission() {
            let (dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
import pathlib
assert read()=={"method":"session/cancel","jsonrpc":"2.0","params":{"sessionId":"s"}}
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"cancelled"}}}
pathlib.Path(__file__).with_name("cancelled").touch()
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(matches!(next(&agent).await, UplinkEvent::Progress { .. }));
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert!(
                agent
                    .cancel_job(JobRef(uuid::Uuid::new_v4()))
                    .await
                    .is_err()
            );
            agent.cancel_job(job).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Cancelled
                }
            );
            assert!(dir.path().join("cancelled").exists());
            assert!(
                agent
                    .decide_permission(job, req.request_id, Decision::Cancelled)
                    .await
                    .is_err()
            );
        }

        pub(crate) const ACP: &str = r#"
req=read()
assert req["method"]=="initialize" and req["params"]["protocolVersion"]==1
rpc(id=req["id"],result={"protocolVersion":1,"agentCapabilities":{}})
req=read()
assert req["method"]=="session/new" and req["params"]["mcpServers"]==[]
rpc(id=req["id"],result={"sessionId":"s"})
req=read()
assert req["method"]=="session/prompt" and req["params"]["sessionId"]=="s"
rpc(method="session/update",params={"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}})
def ask():
    rpc(id=82,method="session/request_permission",params={"sessionId":"s","toolCall":{"title":"Build","toolCallId":"t"},"options":[{"kind":"allow_always","optionId":"all"},{"kind":"allow_once","optionId":"once"},{"kind":"reject_once","optionId":"deny"}]})
ask()
"#;

        #[tokio::test]
        async fn acp_answers_each_of_several_questions_asked_at_once() {
            let (_dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
rpc(id=83,method="session/request_permission",params={"sessionId":"s","toolCall":{},"options":[{"kind":"allow_always","optionId":"all"}]})
answers={a["id"]:a["result"]["outcome"].get("optionId") for a in (read(),read())}
assert answers=={82:"once",83:"all"}
rpc(id=req["id"],result={"stopReason":"end_turn"})
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(matches!(next(&agent).await, UplinkEvent::Progress { .. }));
            let mut asked = Vec::new();
            for _ in 0..2 {
                let UplinkEvent::Permission(request) = next(&agent).await else {
                    panic!("expected permission")
                };
                asked.push(request);
            }
            for request in asked.into_iter().rev() {
                let option_id = request.allow.unwrap();
                agent
                    .decide_permission(job, request.request_id, Decision::Allow { option_id })
                    .await
                    .unwrap();
            }
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }

        #[tokio::test]
        async fn acp_serializes_steering_and_only_replies_to_current_offers() {
            let (_dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}
rpc(id=req["id"],result={"stopReason":"end_turn"})
again=read()
assert again["id"]!=req["id"] and again["method"]=="session/prompt" and again["params"]["prompt"][0]["text"]=="more"
ask()
assert read()["result"]["outcome"]=={"outcome":"selected","optionId":"deny"}
rpc(id=again["id"],result={"stopReason":"end_turn"})
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(agent.prompt("busy".into()).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "working".into()
                }
            );
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert_eq!(req.job_ref, job);
            assert_eq!(req.title, "Build");
            agent.steer(job, "more".into()).await.unwrap();
            let allow = Decision::AllowOnce {
                option_id: "once".into(),
            };
            assert!(
                agent
                    .decide_permission(
                        job,
                        req.request_id.clone(),
                        Decision::AllowOnce {
                            option_id: "all".into()
                        }
                    )
                    .await
                    .is_err()
            );
            assert!(
                agent
                    .decide_permission(
                        JobRef(uuid::Uuid::new_v4()),
                        req.request_id.clone(),
                        allow.clone()
                    )
                    .await
                    .is_err()
            );
            agent
                .decide_permission(job, req.request_id.clone(), allow.clone())
                .await
                .unwrap();
            let UplinkEvent::Permission(new) = next(&agent).await else {
                panic!("expected second permission")
            };
            assert!(
                agent
                    .decide_permission(job, req.request_id, allow)
                    .await
                    .is_err()
            );
            agent
                .decide_permission(
                    job,
                    new.request_id,
                    Decision::RejectOnce {
                        option_id: "deny".into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }
    }

    use kiki_dive_runtime::{
        config::{UplinkConfig, UplinkKind},
        daemon::{acp::AcpPreset, uplink::from_config},
    };

    #[test]
    fn presets_are_opt_in_and_commands_are_validated_before_launch() {
        for (preset, executable, argv) in [
            (AcpPreset::Codex, "codex-acp", vec![]),
            (AcpPreset::ClaudeCode, "claude-agent-acp", vec![]),
            (AcpPreset::QwenCode, "qwen", vec!["--acp"]),
            (AcpPreset::GeminiCli, "gemini", vec!["--acp"]),
            (AcpPreset::QoderCli, "qodercli", vec!["--acp"]),
        ] {
            let mut config = preset.config();
            assert_eq!(config.kind, UplinkKind::Acp);
            assert_eq!(config.executable, executable);
            assert_eq!(config.argv, argv);
            assert!(from_config(&config).is_err());
            config.enabled = true;
            assert!(from_config(&config).unwrap().capabilities().permissions);
        }
        for (executable, arg) in [
            ("", ""),
            ("bad\rname", ""),
            ("qwen", "bad\0arg"),
            ("gemini", "bad\narg"),
            ("tool", "--key=sk-test"),
            ("tool", "--api-key=private"),
        ] {
            assert!(
                from_config(&UplinkConfig {
                    enabled: true,
                    kind: UplinkKind::Acp,
                    executable: executable.into(),
                    argv: vec![arg.into()],
                })
                .is_err()
            );
        }
    }
}

use kiki_dive_runtime::{
    config::{AppConfig, persist::save_runtime_settings},
    control::{ActionPacing, ExecutionMode},
};
#[test]
fn save_preserves_comments_provider_references_and_broken_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = "version=1\n[routing]\n[providers.shared]\nkind='openai'\napi_key_env='MY_KEY'\n# retained\n[control]\npacing='fast' # keep me\n";
    std::fs::write(&path, source).unwrap();
    let settings = RuntimeSettings {
        mode: ExecutionMode::Guide,
        pacing: ActionPacing::Calm,
        motion_trail: false,
        ..Default::default()
    };
    save_runtime_settings(&path, &settings).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("api_key_env='MY_KEY'\n# retained") && text.contains("# keep me"));
    let loaded = AppConfig::from_file(&path).unwrap();
    assert_eq!(loaded.control.execution_mode, ExecutionMode::Guide);
    assert_eq!(loaded.control.pacing, ActionPacing::Calm);
    assert!(!loaded.ui.motion_trail);
    let invalid = source.replace("MY_KEY", "sk-abcdefghijklmnopqrstuvwxyz123456");
    std::fs::write(&path, &invalid).unwrap();
    save_runtime_settings(&path, &settings).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("sk-abcdefghijklmnopqrstuvwxyz123456"),
        "a broken provider neither blocks other settings nor gets rewritten"
    );
    let loaded = kiki_dive_runtime::config::load_app_config_lenient(&path).unwrap();
    assert_eq!(loaded.config.control.pacing, ActionPacing::Calm);
    assert!(!loaded.config.providers.contains_key("shared"));
    assert!(!format!("{:?}", loaded.invalid_fields).contains("sk-abc"));
}

#[path = "control_support.rs"]
pub mod support;
use kiki_dive_runtime::{
    config::RecordingSettings,
    overlay::{FakeOverlay, panel::PanelAction},
    recording::{FakeRecordingBackend, RecordingController, RecordingState},
    telemetry::JsonlLedger,
};
use std::sync::Arc;
async fn resident(dir: &std::path::Path) -> DaemonServer {
    let control = Arc::new(support::Harness::default()).start().await;
    DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.join("ledger")).unwrap(),
    )
    .unwrap()
}

fn recorder(dir: &std::path::Path, backend: FakeRecordingBackend) -> RecordingController {
    RecordingController::with_backend(
        RecordingSettings {
            output_dir: Some(dir.join("recordings").display().to_string()),
            ..Default::default()
        },
        None,
        None,
        Arc::new(backend),
    )
}

use kiki_dive_runtime::{
    overlay::panel::QuickPanel,
    tray::{TrayAvailability, TrayHost},
};
use tokio::sync::watch;

struct Tray(watch::Sender<QuickPanel>);
impl TrayHost for Tray {
    fn availability(&self) -> watch::Receiver<TrayAvailability> {
        watch::channel(TrayAvailability::Available).1
    }
    fn actions(&self) -> futures::stream::BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::pending())
    }
    fn update(&self, panel: QuickPanel) -> std::io::Result<()> {
        self.0.send_replace(panel);
        Ok(())
    }
}

#[tokio::test]
async fn recording_notifications_reuse_the_panel_until_a_settings_change() {
    if !isolated_home("recording_notifications_reuse_the_panel_until_a_settings_change") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut panels) = watch::channel(QuickPanel::default());
    let controller = recorder(dir.path(), FakeRecordingBackend::default());
    let server = DaemonServer::new_with_options(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
        None,
        Some(Arc::new(Tray(tx))),
        None,
        None,
    )
    .unwrap()
    .with_recording(controller.clone());
    let background = server.run_background();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        panels.changed().await.unwrap();
        let mut expected = panels.borrow_and_update().clone();
        assert!(expected.recording.include_hud);
        // A fresh skin scan would see the new pack on the next watch notification.
        let skin = kiki_dive_runtime::config::default_config_dir()
            .unwrap()
            .join("skins/testpack");
        std::fs::create_dir_all(&skin).unwrap();
        std::fs::write(skin.join("skin.toml"), "").unwrap();
        controller.update_settings(RecordingSettings {
            include_hud: false,
            ..Default::default()
        });
        panels.wait_for(|p| !p.recording.include_hud).await.unwrap();
        expected.recording = controller.status();
        assert_eq!(*panels.borrow(), expected);
        assert_eq!(
            server.request(IpcRequest::RecordStatus).await,
            IpcResponse::Recording(expected.recording)
        );
        server.panel_action(PanelAction::ToggleMute).await;
        panels.wait_for(|p| p.settings.muted).await.unwrap();
        assert!(
            panels
                .borrow()
                .available_skins
                .iter()
                .any(|s| s.as_str() == "testpack")
        );
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    background.await.unwrap();
}

#[tokio::test]
async fn recording_ipc_and_panel_share_one_optional_controller() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    assert!(matches!(server.request(IpcRequest::RecordStatus).await,
        IpcResponse::Error { code, .. } if code == "unavailable"));
    let controller = recorder(dir.path(), FakeRecordingBackend::default().with_audio(true));
    let server = server.with_recording(controller.clone());
    assert!(matches!(server.request(IpcRequest::RecordStop).await,
        IpcResponse::Error { code, .. } if code == "not_active"));
    let started = server.request(IpcRequest::RecordStart).await;
    assert_eq!(started, IpcResponse::Recording(controller.status()));
    assert!(controller.status().is_active() && controller.status().has_audio);
    assert!(
        matches!(server.panel_action(PanelAction::StartRecording).await,
        IpcResponse::Error { code, .. } if code == "already_active")
    );
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert!(status.grant_owner.is_none());
    assert_eq!(status.recording.state, RecordingState::Recording);
    assert_eq!(
        server.request(IpcRequest::RecordStatus).await,
        IpcResponse::Recording(status.recording)
    );
    assert!(
        matches!(server.panel_action(PanelAction::StopRecording).await,
        IpcResponse::Recording(s) if s.state == RecordingState::Idle && s.last_file.is_some())
    );
    assert!(
        matches!(server.panel_action(PanelAction::StartRecording).await,
        IpcResponse::Recording(s) if s.is_active())
    );
    assert!(matches!(server.request(IpcRequest::RecordStop).await,
        IpcResponse::Recording(s) if s.state == RecordingState::Idle && s.last_file.is_some()));
}

#[tokio::test]
async fn recording_requests_pick_up_saved_preferences_without_restarting() {
    use kiki_dive_runtime::config::persist::save_recording_settings;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let controller = recorder(dir.path(), FakeRecordingBackend::default());
    let original = controller.status();
    assert!(original.include_hud);
    let server = resident(dir.path()).await.with_recording(controller);
    let output = dir.path().join("other");
    let settings = RecordingSettings {
        output_dir: Some(output.display().to_string()),
        include_hud: false,
        max_disk_mb: Some(1),
    };
    save_recording_settings(&path, &settings).unwrap();
    let IpcResponse::Recording(idle) = server.request(IpcRequest::RecordStatus).await else {
        panic!()
    };
    assert_eq!(idle.output_dir, settings.output_dir);
    assert!(!idle.include_hud);

    // Each entry point must pick up edits independently.
    save_recording_settings(
        &path,
        &RecordingSettings {
            output_dir: original.output_dir.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.recording, original);
    save_recording_settings(&path, &settings).unwrap();
    let IpcResponse::Recording(active) = server.request(IpcRequest::RecordStart).await else {
        panic!()
    };
    assert!(active.is_active() && !active.include_hud);
    assert_eq!(active.output_dir, settings.output_dir);
    let IpcResponse::Recording(stopped) = server.request(IpcRequest::RecordStop).await else {
        panic!()
    };
    let file = std::path::PathBuf::from(stopped.last_file.unwrap());
    assert_eq!(file.parent(), Some(output.as_path()));
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    // A partially edited file must leave the last valid cap in force.
    std::fs::write(&path, "[recording").unwrap();
    assert!(matches!(server.request(IpcRequest::RecordStart).await,
        IpcResponse::Error { code, .. } if code == "disk_full"));
}

#[tokio::test]
async fn shutdown_revokes_control_and_releases_inputs_before_recording_finishes() {
    use kiki_dive_runtime::control::SessionState;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let controller = recorder(
        dir.path(),
        FakeRecordingBackend::default().with_stop_delay(Duration::from_millis(500)),
    );
    let mut changes = controller.subscribe();
    let server = DaemonServer::new(
        io.start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap()
    .with_recording(controller.clone());
    let background = server.run_background();
    let control = server.control();
    let _grant = control
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    let before = control.status().await.unwrap();
    assert_eq!(before.grant_owner, Some(GrantOwner::Cli));
    assert!(
        matches!(server.request(IpcRequest::RecordStart).await, IpcResponse::Recording(s) if s.is_active())
    );
    io.trace.lock().unwrap().clear();
    server.cancellation_token().cancel();
    tokio::time::timeout(
        Duration::from_secs(3),
        changes.wait_for(|s| s.state == RecordingState::Stopping),
    )
    .await
    .unwrap()
    .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Terminated);
    assert_ne!(before.execution_epoch, after.execution_epoch);
    assert!(after.grant_owner.is_none());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(!background.is_finished());
    background.await.unwrap();
    assert_eq!(controller.status().state, RecordingState::Idle);
    assert!(controller.status().last_file.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn default_ipc_socket_serves_short_and_long_homes() {
    use std::{
        env, fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    if let Some(expected) = env::var_os("DESKDIVE_TEST_SOCKET") {
        let endpoint = default_ipc_endpoint();
        assert_eq!(endpoint, PathBuf::from(expected));
        let server = resident(&env::home_dir().unwrap()).await;
        let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
        let dir = endpoint.parent().unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(matches!(
            LocalIpcClient::connect_default()
                .request(IpcRequest::Status)
                .await
                .unwrap(),
            IpcResponse::Status(_)
        ));
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        return;
    }

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let short = root.path();
    fs::set_permissions(short, fs::Permissions::from_mode(0o700)).unwrap();
    let long = short.join("家".repeat(41));
    fs::create_dir(&long).unwrap();
    let link = short.join("link");
    symlink(short, &link).unwrap();
    let public = short.join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o777)).unwrap();

    let socket = PathBuf::from(kiki_dive_runtime::config::HOME_DIR_NAME).join("run/deskdive.sock");
    let preferred = long.join(&socket);
    let hash = xxhash_rust::xxh3::xxh3_64(preferred.as_os_str().as_encoded_bytes());
    let uid = short.metadata().unwrap().uid();
    let original = short.join(&socket);
    let xdg = short.join(format!("deskdive-{hash:016x}/daemon.sock"));
    let fallback = PathBuf::from(format!("/tmp/deskdive-{uid}-{hash:016x}/daemon.sock"));
    let name = "default_ipc_socket_serves_short_and_long_homes";
    for (home, runtime, expected) in [
        (short, Some(short), &original),
        (&long, Some(short), &xdg),
        (&long, None, &fallback),
        (&long, Some(&link), &fallback),
        (&long, Some(&public), &fallback),
        (&long, Some(&long), &fallback),
    ] {
        let mut child = std::process::Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", name, "--test-threads=1", "-q"])
            .env("HOME", home)
            .env("DESKDIVE_TEST_SOCKET", expected)
            .env_remove("KIKIDIVE_HOME")
            .env_remove("RUSTCUA_CONFIG_DIR")
            .env_remove("XDG_RUNTIME_DIR");
        if let Some(runtime) = runtime {
            child.env("XDG_RUNTIME_DIR", runtime);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }
    fs::remove_dir_all(fallback.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn private_socket_recovers_dead_instance_and_shuts_down() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/local.sock");
    std::fs::create_dir(endpoint.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&endpoint).unwrap());
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    assert!(spawn_ipc_server(&endpoint, server.clone()).is_err());
    assert_eq!(
        endpoint.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        endpoint
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let client = LocalIpcClient::new(&endpoint);
    let IpcResponse::Status(status) = client.request(IpcRequest::Status).await.unwrap() else {
        panic!()
    };
    let instance = status.instance.unwrap();
    assert_eq!(&instance, server.instance());
    assert_eq!(instance.pid, std::process::id());
    assert_eq!(
        instance.protocol_version,
        kiki_dive_runtime::host::IPC_PROTOCOL_VERSION
    );
    assert_eq!(
        client.request(IpcRequest::Shutdown).await.unwrap(),
        IpcResponse::Accepted
    );
    task.await.unwrap().unwrap();
    assert!(!endpoint.exists());
}
#[tokio::test]
async fn settings_are_versioned_and_only_panel_can_relax_mode() {
    if !isolated_home("settings_are_versioned_and_only_panel_can_relax_mode") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let mut changes = server.settings();
    let patch = |mode| {
        IpcRequest::UpdateSettings(RuntimeSettingsPatch {
            mode: Some(mode),
            ..Default::default()
        })
    };
    assert!(matches!(
        server.request(patch(ExecutionMode::Guide)).await,
        IpcResponse::Settings(_)
    ));
    changes.changed().await.unwrap();
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    assert!(matches!(
        server.request(patch(ExecutionMode::Standard)).await,
        IpcResponse::Error { .. }
    ));
    let runtime = kiki_dive_runtime::config::default_config_dir().unwrap().join("run");
    let other = kiki_dive_runtime::control::DesktopClaim::try_acquire(&runtime).unwrap();
    assert!(
        matches!(server.panel_action(PanelAction::SetMode(ExecutionMode::Standard)).await,
        IpcResponse::Error { code, .. } if code == "busy")
    );
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    drop(other);
    assert!(matches!(
        server
            .panel_action(PanelAction::SetMode(ExecutionMode::Standard))
            .await,
        IpcResponse::Settings(_)
    ));
    assert!(kiki_dive_runtime::control::DesktopClaim::try_acquire(&runtime).is_err());
    assert_eq!(changes.borrow().revision, 2);
    assert_eq!(
        AppConfig::from_file(dir.path().join("config.toml"))
            .unwrap()
            .control
            .execution_mode,
        ExecutionMode::Standard
    );
}

#[tokio::test]
async fn memory_is_scoped_private_and_rejects_sensitive_lines() {
    if !isolated_home("memory_is_scoped_private_and_rejects_sensitive_lines") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let append = |text: &str| IpcRequest::MemoryAppend {
        profile: None,
        entry: text.into(),
    };
    assert!(matches!(
        server.request(append("token=private")).await,
        IpcResponse::Error { .. }
    ));
    let IpcResponse::Memory { entries, .. } = server.request(append("Use large text")).await else {
        panic!()
    };
    assert_eq!(entries, ["Use large text"]);
    let path = kiki_dive_runtime::config::default_config_dir()
        .unwrap()
        .join("memory/default.md");
    assert!(!dir.path().join("memory").exists());
    assert!(!dir.path().join("skins").exists());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Use large text");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(
        matches!(server.request(IpcRequest::MemoryRead{profile:Some("second".parse().unwrap())}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryForget{profile:None,revision:None,index:0}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryReload).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    let IpcResponse::Memory { revision, .. } = server
        .request(IpcRequest::MemoryAppend {
            profile: None,
            entry: "keep line".into(),
        })
        .await
    else {
        panic!()
    };
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(kiki_dive_runtime::config::MemoryRevision(revision.0 + 1)),
                index: 0,
            })
            .await,
        IpcResponse::Error { code, .. } if code == "revision_conflict"
    ));
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(revision),
                index: 0,
            })
            .await,
        IpcResponse::Memory { entries, .. } if entries.is_empty()
    ));
}

#[tokio::test]
async fn stricter_mode_interrupts_a_turn_even_after_client_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let control = io.start().await;
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let caller = server.clone();
    let task = tokio::spawn(async move { caller.prompt(GrantOwner::Voice, "draft".into()).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while io.brains.lock().unwrap().is_empty() {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    task.abort();
    assert_eq!(
        server
            .request(IpcRequest::Prompt {
                text: "other".into()
            })
            .await,
        IpcResponse::Busy {
            owner: GrantOwner::Voice
        }
    );
    server
        .panel_action(PanelAction::SetMode(ExecutionMode::Guide))
        .await;
    assert_eq!(
        control.status().await.unwrap().state,
        kiki_dive_runtime::control::SessionState::Paused
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    assert!(
        matches!(server.request(IpcRequest::ReplayHistory{session_id:uuid::Uuid::new_v4(),timestamp_ms:None}).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert!(matches!(
        server.request(IpcRequest::ResetSession).await,
        IpcResponse::Reset(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_active_agent_card_can_authorize_a_job() {
    use kiki_dive_runtime::{
        config::{UplinkConfig, UplinkKind},
        control::SessionResetOutcome,
        overlay::{Overlay, OverlayEvent, TrustedPresentation},
    };
    use uplink_tests::wire::{ACP, agent};
    let (dir, _) = agent(
        UplinkKind::Acp,
        &format!(
            r#"{ACP}
assert read()["result"]["outcome"]=={{"outcome":"selected","optionId":"once"}}
rpc(id=req["id"],result={{"stopReason":"end_turn"}})
again=read()
assert again["method"]=="session/prompt" and again["params"]["prompt"][0]["text"]=="continue"
open(__file__+".approved","w").close()
rpc(id=again["id"],result={{"stopReason":"end_turn"}})
"#
        ),
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::from_toml_str(
        "version=1\n[routing]\nbrain='primary'\n[providers.primary]\nkind='ollama'\nmodel='qwen-local'\n",
    )
    .unwrap();
    config.control.execution_mode = kiki_dive_runtime::control::ExecutionMode::StepConfirm;
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::Acp,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let overlay = Arc::new(FakeOverlay::new());
    let desktop = Arc::new(divekit_desktop::desktop::FakeDesktop::new());
    let control = kiki_dive_runtime::control::start_control(
        support::config(),
        desktop.clone(),
        overlay.clone(),
        None,
        kiki_dive_runtime::models::routing::build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control,
        overlay.clone(),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    let IpcResponse::Prompted(receipt) = server
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
    else {
        panic!()
    };
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while overlay.active_trusted().is_none() {
            tokio::task::yield_now().await
        }
        let Some(TrustedPresentation::AgentPermission {
            presentation_id,
            request,
            ..
        }) = overlay.active_trusted()
        else {
            panic!()
        };
        assert_eq!(request.job_ref, receipt.job_ref);
        assert_eq!(
            server
                .request(IpcRequest::UplinkSteer {
                    job_ref: receipt.job_ref,
                    text: "continue".into()
                })
                .await,
            IpcResponse::Steered(SteerReceipt {
                job_ref: receipt.job_ref,
                delivery: SteerDelivery::Queued
            })
        );
        desktop.inject_physical(divekit_desktop::desktop::InputKind::Motion { dx: 90., dy: 30. });
        assert_eq!(
            server.control().status().await.unwrap().grant_owner,
            Some(GrantOwner::Uplink)
        );
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
            panic!()
        };
        assert_eq!(status.active_route.as_deref(), Some("primary/qwen-local"));
        assert_eq!(status.active_jobs, 1);
        assert!(status.permission_pending);
        assert_eq!(
            server.request(IpcRequest::ResetSession).await,
            IpcResponse::Reset(SessionResetOutcome::AgentPermissionActive)
        );
        assert_eq!(
            server
                .request(IpcRequest::Prompt {
                    text: "other".into()
                })
                .await,
            IpcResponse::Busy {
                owner: GrantOwner::Uplink
            }
        );
        assert_eq!(
            server.panel_action(PanelAction::ShowAgentPermission).await,
            IpcResponse::Accepted
        );
        assert!(matches!(
            server
                .request(IpcRequest::UplinkCancel {
                    job_ref: JobRef(uuid::Uuid::new_v4())
                })
                .await,
            IpcResponse::Error { .. }
        ));
        let choose = |presentation_id, option: &str| OverlayEvent::AgentPermissionDecided {
            presentation_id,
            decision: AgentPermissionDecision::AllowOnce {
                option_id: option.into(),
            },
        };
        overlay.emit(choose(presentation_id + 1, "once"));
        overlay.emit(choose(presentation_id, "all"));
        overlay.emit(choose(presentation_id, "once"));
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
        assert!(script.with_extension("py.approved").exists());
        assert!(overlay.active_trusted().is_none());
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

/// Runs a Codex turn that asks for `steps` (method, params), and returns its
/// answers and what its job reported. `choose` answers the cards.
#[cfg(unix)]
async fn codex_turn(
    mode: kiki_dive_runtime::control::ExecutionMode,
    steps: serde_json::Value,
    mut choose: impl FnMut(&kiki_dive_runtime::daemon::AgentPermissionRequest) -> AgentPermissionDecision,
) -> (Vec<serde_json::Value>, Vec<String>) {
    use kiki_dive_runtime::{
        config::{UplinkConfig, UplinkKind},
        overlay::{Overlay, OverlayEvent, TrustedPresentation},
    };
    use uplink_tests::wire::{CODEX, agent};
    let (dir, _) = agent(
        UplinkKind::CodexAppServer,
        &format!(
            "{CODEX}{}",
            r#"
here=__file__
steps=json.load(open(here+".steps"))
for id,(method,params) in enumerate(steps["ask"]):
    send(id=id,method=method,params=params)
    if steps["one_by_one"]: steps["answers"].append(read())
if not steps["one_by_one"]:
    steps["answers"]=sorted((read() for _ in steps["ask"]),key=lambda a:a["id"])
json.dump(steps["answers"],open(here+".answers","w"))
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"current","status":"completed"}})
"#
        ),
    );
    let script = dir.path().join("stdio fixture.py");
    let asks = mode == ExecutionMode::StepConfirm;
    std::fs::write(
        script.with_extension("py.steps"),
        serde_json::json!({"ask":steps,"one_by_one":asks,"answers":[]}).to_string(),
    )
    .unwrap();
    let mut app = AppConfig::default();
    app.control.execution_mode = mode;
    app.uplinks.insert(
        "codex".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::CodexAppServer,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let overlay = Arc::new(FakeOverlay::new());
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        overlay.clone(),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/a.sock"), server.clone()).unwrap();
    let prompt = IpcRequest::UplinkPrompt {
        name: "codex".into(),
        text: "go".into(),
    };
    let IpcResponse::Prompted(PromptReceipt { job_ref }) = server.request(prompt).await else {
        panic!()
    };
    let progress = IpcRequest::UplinkProgress {
        job_ref,
        after_seq: 0,
        limit: None,
    };
    let page = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let mut answered = 0;
        loop {
            if let Some(TrustedPresentation::AgentPermission {
                presentation_id,
                request,
                ..
            }) = overlay.active_trusted()
                && presentation_id != answered
            {
                assert!(asks, "a card for {request:?}");
                answered = presentation_id;
                overlay.emit(OverlayEvent::AgentPermissionDecided {
                    presentation_id,
                    decision: choose(&request),
                });
            }
            let IpcResponse::UplinkProgress(page) = server.request(progress.clone()).await else {
                panic!()
            };
            if page.finished {
                break page;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    let answers = std::fs::read(script.with_extension("py.answers")).unwrap();
    (
        serde_json::from_slice(&answers).unwrap(),
        page.entries.into_iter().map(|e| e.message).collect(),
    )
}

/// Every approval Codex can ask for, then what only a person may decide, and a
/// request that is no approval.
#[cfg(unix)]
fn codex_steps() -> serde_json::Value {
    serde_json::json!([
        ["item/commandExecution/requestApproval", {"threadId":"thread","turnId":"current","itemId":"1","command":"cargo test"}],
        ["item/fileChange/requestApproval", {"threadId":"thread","turnId":"current","itemId":"2","reason":"edit"}],
        ["item/permissions/requestApproval", {"threadId":"thread","turnId":"current","itemId":"3","reason":"fetch",
            "permissions":{"network":{"enabled":true},"fileSystem":null}}],
        ["execCommandApproval", {"conversationId":"thread","callId":"4","command":["git","status"],"cwd":"/"}],
        ["applyPatchApproval", {"conversationId":"thread","callId":"5","fileChanges":{}}],
        ["item/commandExecution/requestApproval", {"threadId":"thread","turnId":"current","itemId":"6","kind":"humanCommand","command":"git push"}],
        ["item/tool/requestUserInput", {"threadId":"thread","turnId":"current","itemId":"7","questions":[]}],
    ])
}

#[cfg(unix)]
#[tokio::test]
async fn codex_steps_happen_without_asking_except_those_only_a_person_may_decide() {
    let (answers, told) = codex_turn(ExecutionMode::Standard, codex_steps(), |_| {
        unreachable!("nothing asks in this mode")
    })
    .await;
    let results: Vec<_> = answers[..5].iter().map(|a| a["result"].clone()).collect();
    assert_eq!(
        serde_json::Value::from(results),
        serde_json::json!([
            {"decision":"accept"},
            {"decision":"accept"},
            {"permissions":{"network":{"enabled":true}},"scope":"turn"},
            {"decision":"approved"},
            {"decision":"approved"},
        ])
    );
    for answer in &answers[5..] {
        assert_eq!(answer["error"]["code"], -32601, "{answer}");
    }
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("git push") && told[0].contains("逐步确认"), "{told:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn codex_steps_wait_for_the_card_when_each_step_is_confirmed() {
    let mut titles = Vec::new();
    let (answers, _) = codex_turn(ExecutionMode::StepConfirm, codex_steps(), |request| {
        titles.push(request.title.clone());
        let option_id = request.allow_once.clone().unwrap();
        AgentPermissionDecision::AllowOnce { option_id }
    })
    .await;
    assert_eq!(titles.len(), 6, "{titles:?}");
    assert_eq!(titles[0], "cargo test");
    assert!(titles[5].contains("git push"));
    let results: Vec<_> = answers[..6].iter().map(|a| a["result"].clone()).collect();
    assert_eq!(
        serde_json::Value::from(results),
        serde_json::json!([
            {"decision":"accept"},
            {"decision":"accept"},
            {"permissions":{"network":{"enabled":true}},"scope":"turn"},
            {"decision":"approved"},
            {"decision":"approved"},
            {"decision":"accept"},
        ])
    );

    let (answers, _) = codex_turn(ExecutionMode::StepConfirm, codex_steps(), |request| {
        let option_id = request.reject_once.clone().unwrap();
        AgentPermissionDecision::RejectOnce { option_id }
    })
    .await;
    let results: Vec<_> = answers[..6].iter().map(|a| a["result"].clone()).collect();
    assert_eq!(
        serde_json::Value::from(results),
        serde_json::json!([
            {"decision":"decline"},
            {"decision":"decline"},
            {"permissions":{},"scope":"turn"},
            {"decision":"denied"},
            {"decision":"denied"},
            {"decision":"decline"},
        ])
    );
}

#[tokio::test]
async fn toggle_mute_silences_and_restores_microphone_state() {
    use kiki_dive_runtime::control::SessionState;
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let harness = Arc::new(harness);
    let control = harness.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(!server.settings().borrow().muted);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
}

#[tokio::test]
async fn mcp_over_ipc_respects_shared_grant_and_readonly_resume() {
    use kiki_dive_runtime::control::SessionState;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server.clone()));
    let mcp_task = tokio::spawn(kiki_dive_runtime::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"serverInfo\""));

    let grant = server
        .control()
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let busy: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(busy["error"]["code"], -32002);
    server.control().release_grant(grant.id).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    3,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let ok: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ok["result"]["structuredContent"]["status"], "executed");

    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    4,
                    "tools/call",
                    serde_json::json!({"name":"session_resume","arguments":{}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let blocked: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(blocked["error"]["code"], -32001);
    assert_eq!(blocked["error"]["data"]["state"], "paused");
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.state, SessionState::Paused);
    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn priced_turns_persist_individual_costs_and_replayable_click_history() {
    use kiki_dive_runtime::control::{Action, CommandOrigin, ControlHandle, ControlRuntime, Update};
    use divekit_desktop::desktop::{MouseButton, NormPoint};
    use kiki_dive_runtime::models::brain::Usage;
    use kiki_dive_runtime::models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, Output, Target,
        routing::{RoutingConfig, build_models},
    };
    use kiki_dive_runtime::telemetry::{
        TelemetrySink,
        history::{HistoryAction, HistoryDescriptor},
        quote_micro_usd,
    };
    use std::sync::Mutex;

    let dir = tempfile::tempdir().unwrap();
    struct MeteredBrain {
        inner: Arc<support::Harness>,
        usage: Mutex<Usage>,
    }
    impl Brain for MeteredBrain {
        fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            self.inner.open(ctx, input)
        }
        fn usage(&self) -> Usage {
            *self.usage.lock().unwrap()
        }
    }

    let harness = Arc::new(support::Harness::default());
    let metered = Arc::new(MeteredBrain {
        inner: harness.clone(),
        usage: Mutex::new(Usage::default()),
    });
    let ledger = Arc::new(JsonlLedger::new(dir.path().join("telemetry")).unwrap());
    let runtime = ControlRuntime {
        pricing: Some(Arc::new(|u| quote_micro_usd("openai", "gpt-4o", &u))),
        telemetry: Some((
            ledger.clone() as Arc<dyn TelemetrySink>,
            "openai".into(),
            "gpt-4o".into(),
        )),
        session_meter: None,
        tray: None,
        handle_panel_locally: false,
        duplex_gate: None,
        event_hub: None,
        #[cfg(feature = "voice-hub")]
        voice_runtime: None,
    };
    let mut default_models = build_models(&RoutingConfig::default()).unwrap();
    default_models.brain = metered.clone();
    default_models.speech = harness.clone();
    default_models.motor = harness.clone();
    default_models.verify = harness.clone();
    let control = ControlHandle::start_with_runtime(
        support::config(),
        harness.clone(),
        harness.clone(),
        None,
        default_models,
        runtime,
    )
    .await
    .unwrap();

    for (turn_idx, cum_in) in [(1usize, 1_000_u64), (2, 1_500)] {
        let cmd = control.command_with_origin(CommandOrigin::Cli, format!("click {turn_idx}"));
        tokio::pin!(cmd);
        let obs_id = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                {
                    let inputs = harness.brain_inputs.lock().unwrap();
                    if inputs
                        .iter()
                        .filter(|i| matches!(i, BrainInput::Observation { .. }))
                        .count()
                        >= turn_idx
                        && harness.brains.lock().unwrap().len() >= turn_idx
                    {
                        let last_obs = inputs.iter().rev().find_map(|i| match i {
                            BrainInput::Observation { observation, .. } => {
                                Some(observation.observation_id)
                            }
                            _ => None,
                        });
                        if let Some(id) = last_obs {
                            return id;
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended early: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        let (ctx, tx) = {
            let brains = harness.brains.lock().unwrap();
            let last = brains.last().unwrap();
            (last.0.clone(), last.1.clone())
        };
        let status = control.status().await.unwrap();
        *metered.usage.lock().unwrap() = Usage {
            input_tokens: cum_in,
            text_input_tokens: cum_in,
            output_tokens: 200 * turn_idx as u64,
            text_output_tokens: 200 * turn_idx as u64,
            ..Default::default()
        };
        tx.unbounded_send(BrainEvent::Update {
            envelope: kiki_dive_runtime::control::Envelope {
                session_id: ctx.session_id,
                generation_id: ctx.generation_id,
                scene_revision: status.scene_revision,
                observation_id: Some(obs_id),
                seq: status.next_seq,
                command_id: format!("cmd-{turn_idx}"),
            },
            update: Update::Ready(Action::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Left,
                count: 1,
            }),
        })
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if harness
                    .brain_inputs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|i| matches!(i, BrainInput::ToolResult { command_id, .. } if command_id == &format!("cmd-{turn_idx}")))
                {
                    break;
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended before tool result: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        tx.unbounded_send(BrainEvent::Finished).unwrap();
        assert!(cmd.await.unwrap().is_success());
    }

    let (usage_rows, history_rows) =
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let u = ledger.usage_records(1).unwrap();
                let h = ledger.history_records(1).unwrap();
                if u.len() == 2 && h.len() == 2 {
                    return (u, h);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    assert_eq!(usage_rows[0].input_tokens, 1_000);
    assert_eq!(usage_rows[0].micro_usd, Some(4500));
    assert_eq!(usage_rows[1].input_tokens, 500);
    assert_eq!(ledger.usage_summary(1).unwrap().known_micro_usd, 7750);
    for row in &history_rows {
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(row.timestamp_ms))
                .unwrap()
                .as_ref(),
            Some(&row.steps)
        );
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(0))
                .unwrap(),
            None
        );
    }
    assert_eq!(history_rows.len(), harness.checks.lock().unwrap().len());
    assert_eq!(
        history_rows[0].steps.steps()[0].action,
        HistoryAction::Click
    );
    assert!(matches!(
        history_rows[0].steps.steps()[0].descriptor,
        HistoryDescriptor::Point(_)
    ));
}

#[tokio::test]
async fn observe_and_submit_share_the_daemon_session() {
    use kiki_dive_runtime::control::{Action, Update};
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let IpcResponse::Observation {
        image,
        observation_id,
        ..
    } = server
        .request(IpcRequest::Observe(Default::default()))
        .await
    else {
        panic!()
    };
    assert!(image::load_from_memory(&image).is_ok());
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.observation_id, Some(observation_id));
    let action = IpcRequest::Submit {
        envelope: support::envelope(&status.session),
        update: Update::Ready(Action::Wait(std::time::Duration::from_millis(1))),
        owner: None,
    };
    let grant = server
        .control()
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Mcp
        }
    );
    server.control().release_grant(grant.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(kiki_dive_runtime::host::SubmissionOutcome::Applied {
            verification: kiki_dive_runtime::host::Assessment::NotRequested,
            ..
        })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_drains_active_agent_before_returning() {
    use kiki_dive_runtime::config::{UplinkConfig, UplinkKind};
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
job=read()
assert read()=={"type":"cancel","job_ref":job["job_ref"]}
open(__file__+".cancelled","w").close()
"#,
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::default();
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    assert!(matches!(
        server
            .request(IpcRequest::UplinkPrompt {
                name: "agent".into(),
                text: "go".into()
            })
            .await,
        IpcResponse::Prompted(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    assert!(script.with_extension("py.cancelled").exists());
    assert!(
        matches!(server.request(IpcRequest::UplinkList).await,IpcResponse::Uplinks(list) if list[0].active_job.is_none())
    );
}

#[tokio::test]
async fn panel_mute_blocks_voice_without_persisting_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert!(!dir.path().join("config.toml").exists());
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server.prompt(GrantOwner::Voice, "scroll down".into()),
    )
    .await
    .unwrap();
    assert!(matches!(reply,IpcResponse::Error{code,..} if code=="muted"));
    assert_eq!(server.control().status().await.unwrap().grant_owner, None);
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_rejects_forged_requests_and_oversized_frames_before_dispatch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    for value in [
        serde_json::json!({"allow_once":{"option_id":"allow"}}),
        serde_json::json!({"replay_history":{"session_id":uuid::Uuid::new_v4(),"steps":[]}}),
        serde_json::json!({"get_credentials":{"name":"agent"}}),
        serde_json::Value::Null,
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        if value.is_null() {
            stream.write_u32(u32::MAX).await.unwrap();
        } else {
            let bytes = rmp_serde::to_vec_named(&value).unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
        let mut reply = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), stream.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        // A frame too large to read gets no answer; the others are told that
        // nothing here understands them.
        if value.is_null() {
            assert!(reply.is_empty());
        } else {
            let answer: IpcResponse = rmp_serde::from_slice(&reply[4..]).unwrap();
            assert!(
                matches!(&answer, IpcResponse::Error { code, .. } if code == "protocol_mismatch"),
                "{value}: {answer:?}"
            );
        }
    }
    assert!(matches!(
        LocalIpcClient::new(endpoint)
            .request(IpcRequest::Status)
            .await
            .unwrap(),
        IpcResponse::Status(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn dry_run_submit_over_daemon_ipc_preserves_planned_outcome_for_mcp() {
    use kiki_dive_runtime::control::ExecutionMode;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let mut cfg = support::config();
    cfg.execution_mode = ExecutionMode::DryRun;
    let control = io.start_with_config(cfg).await;
    let mut app = AppConfig::default();
    app.control.execution_mode = ExecutionMode::DryRun;
    let server = DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server));
    let mcp_task = tokio::spawn(kiki_dive_runtime::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"text":"dry-run remote"}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    let content = &reply["result"]["structuredContent"];
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(content["status"], "planned");
    assert_eq!(content["executed"], false);
    assert!(content["observation_id"].as_u64().is_some());
    assert!(io.applied.lock().unwrap().is_empty());

    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_v2_rejects_v1_mutations_and_keeps_status_compatible() {
    use kiki_dive_runtime::{daemon::ipc::IpcWireRequest, i18n::Locale};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    assert!(
        matches!(server.panel_action(PanelAction::SetLocale(Locale::Ru)).await,
        IpcResponse::Settings(s) if s.locale == Locale::Ru)
    );
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();

    // Baseline 69842ca also speaks v2 but cannot deserialize "ru".
    for bytes in [
        rmp_serde::to_vec_named(&IpcRequest::Status).unwrap(),
        rmp_serde::to_vec_named(&IpcWireRequest {
            protocol_version: 1,
            request: IpcRequest::Status,
        })
        .unwrap(),
        rmp_serde::to_vec_named(&IpcWireRequest {
            protocol_version: 2,
            request: IpcRequest::Status,
        })
        .unwrap(),
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        stream.write_u32(bytes.len() as u32).await.unwrap();
        stream.write_all(&bytes).await.unwrap();
        let mut buf = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut buf).await.unwrap();
        let status_resp: IpcResponse = rmp_serde::from_slice(&buf).unwrap();
        assert!(matches!(status_resp, IpcResponse::Status(s) if s.settings.locale == Locale::En));
    }
    let client = LocalIpcClient::new(&endpoint);
    assert!(matches!(client.status().await.unwrap(),
        IpcResponse::Status(s) if s.settings.locale == Locale::Ru));
    for request in [IpcRequest::Status, IpcRequest::StatusCurrent] {
        assert!(matches!(server.request(request).await,
            IpcResponse::Status(s) if s.settings.locale == Locale::Ru));
    }

    // Unversioned v1 IpcRequest::Pause mutation is cleanly rejected with protocol_mismatch.
    let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
    let pause_bytes = rmp_serde::to_vec_named(&IpcRequest::Pause).unwrap();
    stream.write_u32(pause_bytes.len() as u32).await.unwrap();
    stream.write_all(&pause_bytes).await.unwrap();
    stream.flush().await.unwrap();
    let len = stream.read_u32().await.unwrap() as usize;
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await.unwrap();
    let pause_resp: IpcResponse = rmp_serde::from_slice(&buf).unwrap();
    assert!(matches!(
        pause_resp,
        IpcResponse::Error { ref code, .. } if code == "protocol_mismatch"
    ));

    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn status_falls_back_once_when_an_older_v2_daemon_closes_the_stream() {
    use kiki_dive_runtime::daemon::ipc::IpcWireRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let server = resident(dir.path()).await;
    let peer = async {
        for expected in [IpcRequest::StatusCurrent, IpcRequest::Status] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
            stream.read_exact(&mut bytes).await.unwrap();
            let wire: IpcWireRequest = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(wire.protocol_version, 2);
            assert_eq!(wire.request, expected);
            if expected == IpcRequest::Status {
                let bytes = rmp_serde::to_vec_named(&server.request(expected).await).unwrap();
                stream.write_u32(bytes.len() as u32).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        }
    };
    let client = LocalIpcClient::new(endpoint);
    let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(client.status(), peer)
    })
    .await
    .unwrap();
    assert!(matches!(reply.unwrap(), IpcResponse::Status(_)));
}

#[tokio::test]
async fn ipc_prompt_does_not_auto_resume_paused_or_terminated_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    let reply = server.prompt(GrantOwner::Cli, "click start".into()).await;
    assert!(matches!(reply, IpcResponse::Error { ref code, .. } if code == "blocked"));
    assert_eq!(
        server.control().status().await.unwrap().state,
        kiki_dive_runtime::control::SessionState::Paused
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_step_in_question_is_refused_without_a_surface_or_when_the_user_steps_in() {
    use kiki_dive_runtime::{
        config::{UplinkConfig, UplinkKind},
        desktop::InputKind,
        overlay::{NoopOverlay, Overlay},
    };
    use uplink_tests::wire::{ACP, agent};
    for scenario in ["headless", "pause", "escape"] {
        let check = if scenario == "headless" {
            ""
        } else {
            "assert read()['method']=='session/cancel'"
        };
        let (dir, _) = agent(
            UplinkKind::Acp,
            &format!(
                r#"{ACP}
{check}
assert read()=={{"jsonrpc":"2.0","id":82,"result":{{"outcome":{{"outcome":"cancelled"}}}}}}
open(__file__+".denied","w").close()
rpc(id=req["id"],result={{"stopReason":"cancelled"}})
"#
            ),
        );
        let script = dir.path().join("stdio fixture.py");
        let mut app = AppConfig::default();
        app.control.execution_mode = kiki_dive_runtime::control::ExecutionMode::StepConfirm;
        app.control.coexistence.auto_yield = true;
        app.uplinks.insert(
            "agent".into(),
            UplinkConfig {
                enabled: true,
                kind: UplinkKind::Acp,
                executable: "python3".into(),
                argv: vec![script.display().to_string()],
            },
        );
        let desktop = Arc::new(divekit_desktop::desktop::FakeDesktop::new());
        let control = kiki_dive_runtime::control::start_control(
            support::yielding_config(),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            kiki_dive_runtime::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let overlay: Arc<dyn Overlay> = if scenario == "headless" {
            Arc::new(NoopOverlay::new())
        } else {
            Arc::new(FakeOverlay::new())
        };
        let server = DaemonServer::new_with_options(
            control,
            overlay.clone(),
            dir.path().join("app.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .unwrap();
        let task = spawn_ipc_server(dir.path().join("run/a.sock"), server.clone()).unwrap();
        assert!(matches!(
            server
                .request(IpcRequest::UplinkPrompt {
                    name: "agent".into(),
                    text: "go".into()
                })
                .await,
            IpcResponse::Prompted(_)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(6), async {
            if scenario != "headless" {
                while overlay.active_trusted().is_none() {
                    tokio::task::yield_now().await;
                }
                if scenario == "pause" {
                    assert_eq!(
                        server.request(IpcRequest::Pause).await,
                        IpcResponse::Accepted
                    );
                } else {
                    desktop.inject_physical(InputKind::Key {
                        key: "Escape".into(),
                        pressed: true,
                    });
                }
            }
            loop {
                let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
                    panic!()
                };
                if status.active_jobs == 0 {
                    assert!(!status.permission_pending);
                    assert_eq!(status.grant_owner, None);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("uplink did not cancel on {scenario}"));
        assert!(script.with_extension("py.denied").exists(), "{scenario}");
        assert!(overlay.active_trusted().is_none());
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn listening_replays_only_the_requested_timestamp_on_the_canvas() {
    use kiki_dive_runtime::{
        control::SessionState,
        overlay::{Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
        telemetry::{
            HistoryRecord, HistoryStep, TelemetryEvent, TelemetrySink,
            history::{
                HistoryAction, HistoryDescriptor, HistoryDisposition, HistorySteps, HistoryVersion,
            },
        },
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Canvas {
        slot: PresentationSlot,
        shown: Mutex<Vec<HistorySteps>>,
    }
    impl Overlay for Canvas {
        fn presentation_slot(&self) -> &PresentationSlot {
            &self.slot
        }
        fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            unreachable!()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn start_visual_replay(
            &self,
            steps: HistorySteps,
        ) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.shown.lock().unwrap().push(steps);
            Box::pin(async { Ok(()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let io = Arc::new(harness);
    let overlay = Arc::new(Canvas::default());
    let ledger = JsonlLedger::new(dir.path().join("ledger")).unwrap();
    let session_id = uuid::Uuid::new_v4();
    for (timestamp_ms, x) in [(1234, 0.25), (5678, 0.75)] {
        let step = HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([x, 0.5].try_into().unwrap()),
            display_ref: 1,
            offset_ms: 0,
            disposition: HistoryDisposition::Executed,
            confirmed: false,
            dry_run: false,
        };
        ledger
            .record(TelemetryEvent::History(HistoryRecord {
                timestamp_ms,
                session_id,
                generation_id: 1,
                turn_id: timestamp_ms,
                state: SessionState::Listening,
                elapsed_ms: 10,
                steps: vec![step].try_into().unwrap(),
            }))
            .unwrap();
    }
    let server = DaemonServer::new(
        io.start().await,
        overlay.clone(),
        dir.path().join("custom.toml"),
        &AppConfig::default(),
        ledger,
    )
    .unwrap();
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Listening
    );
    let replay = |timestamp_ms| IpcRequest::ReplayHistory {
        session_id,
        timestamp_ms: Some(timestamp_ms),
    };
    assert!(
        matches!(server.request(replay(1235)).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert_eq!(server.request(replay(1234)).await, IpcResponse::Accepted);
    let shown = overlay.shown.lock().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(
        shown[0].steps()[0].descriptor,
        HistoryDescriptor::Point([0.25, 0.5].try_into().unwrap())
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_steer_and_progress_keep_the_latest_64_entries_and_one_live_panel_line() {
    use kiki_dive_runtime::config::{UplinkConfig, UplinkKind};
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
job=read()["job_ref"]
for i in range(1,76):
    send(type="progress",job_ref=job,message=str(i))
send(type="progress",job_ref=job,message="done\n"+"文"*2000)
assert read()=={"type":"steer","job_ref":job,"text":"finish"}
send(type="progress",job_ref=job,message="final")
send(type="finished",job_ref=job,outcome="completed")
"#,
    );
    let mut app = AppConfig::default();
    app.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![dir.path().join("stdio fixture.py").display().to_string()],
        },
    );
    let (tx, mut panels) = watch::channel(QuickPanel::default());
    let server = DaemonServer::new_with_options(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
        None,
        Some(Arc::new(Tray(tx))),
        None,
        None,
    )
    .unwrap();
    let client = LocalIpcClient::new(dir.path().join("run/test.sock"));
    let task = spawn_ipc_server(client.endpoint(), server.clone()).unwrap();
    let IpcResponse::Prompted(PromptReceipt { job_ref }) = client
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let progress = |after_seq, limit| IpcRequest::UplinkProgress {
        job_ref,
        after_seq,
        limit,
    };
    let IpcResponse::UplinkProgress(_) = client.request(progress(0, None)).await.unwrap() else {
        panic!("missing progress page")
    };
    let line = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        panels.wait_for(|p| {
            p.uplink_progress
                .as_deref()
                .is_some_and(|s| s.starts_with("done"))
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .uplink_progress
    .clone()
    .unwrap();
    assert!(!line.contains('\n') && line.chars().count() <= 256);
    let IpcResponse::UplinkProgress(page) = client.request(progress(0, Some(3))).await.unwrap()
    else {
        panic!()
    };
    assert!(!page.finished);
    assert_eq!(
        page.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [13, 14, 15]
    );
    assert_eq!(page.next_cursor, 15);
    let IpcResponse::UplinkProgress(page) = client
        .request(progress(page.next_cursor, Some(1000)))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.entries.len(), 61);
    assert_eq!(page.entries[0].message, "16");
    assert_eq!(page.entries.last().unwrap().message, line);
    assert_eq!(page.next_cursor, 76);
    for (id, text) in [(JobRef(uuid::Uuid::new_v4()), "stale"), (job_ref, "  ")] {
        assert!(matches!(
            client
                .request(IpcRequest::UplinkSteer {
                    job_ref: id,
                    text: text.into()
                })
                .await
                .unwrap(),
            IpcResponse::Error { .. }
        ));
    }
    let steer = IpcRequest::UplinkSteer {
        job_ref,
        text: "finish".into(),
    };
    assert_eq!(
        client.request(steer.clone()).await.unwrap(),
        IpcResponse::Steered(SteerReceipt {
            job_ref,
            delivery: SteerDelivery::Forwarded
        })
    );
    drop(
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            panels.wait_for(|p| p.active_jobs == 0 && p.uplink_progress.is_none()),
        )
        .await
        .unwrap()
        .unwrap(),
    );
    let IpcResponse::UplinkProgress(page) = client
        .request(progress(page.next_cursor, None))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(page.finished);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].message, "final");
    assert_eq!(page.next_cursor, 77);
    assert!(matches!(
        client.request(steer).await.unwrap(),
        IpcResponse::Error { .. }
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

mod passive_watch {
    use super::*;
    use kiki_dive_runtime::{
        daemon::watch::Watcher,
        desktop::{DesktopBackend, FakeDesktop, MonitorInfo, Rect},
        models::{decider::Decision, *},
    };
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[derive(Default)]
    struct Conditions {
        calls: AtomicUsize,
        stalled: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>,
    }
    impl Decider for Conditions {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            unreachable!()
        }
        fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
            unreachable!()
        }
        fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
            unreachable!()
        }
        fn assess_condition(&self, ctx: Ctx, input: ConditionInput) -> Decision<ConditionVerdict> {
            assert_eq!(ctx.execution_mode, ExecutionMode::Guide);
            assert_eq!(input.condition, "ready?");
            if ctx.budget.as_ref().is_some_and(BudgetGuard::exceeded) {
                return Box::pin(async { Err(ModelError::Unavailable("budget exhausted".into())) });
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            if input.frame.get_pixel(0, 0)[0] == 127 {
                *self.stalled.lock().unwrap() = Some(ctx.cancellation_token);
                return Box::pin(std::future::pending());
            }
            Box::pin(async move {
                Ok(if input.frame.get_pixel(0, 0)[0] == 255 {
                    ConditionVerdict::Match {
                        reason: "ready".into(),
                    }
                } else {
                    ConditionVerdict::NoMatch {
                        reason: "loading".into(),
                    }
                })
            })
        }
    }

    fn source(kind: &str, enabled: bool) -> String {
        format!(
            r#"
            version=1
            [watch]
            enabled={enabled}
            interval_ms=20
            condition="ready?"
            [routing]
            decide="observer"
            [providers.observer]
            kind="{kind}"
            model="gpt-4o"
        "#
        )
    }

    fn config(kind: &str) -> AppConfig {
        AppConfig::from_toml_str(&source(kind, true)).unwrap()
    }

    struct Fixture {
        dir: tempfile::TempDir,
        server: DaemonServer,
        desktop: Arc<FakeDesktop>,
        overlay: Arc<FakeOverlay>,
        decider: Arc<Conditions>,
        panels: watch::Receiver<QuickPanel>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Fixture {
        async fn start(app: AppConfig, meter: SessionMeter) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let overlay = Arc::new(FakeOverlay::new());
            let desktop = Arc::new(
                FakeDesktop::with_monitors(vec![MonitorInfo {
                    id: "primary".into(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 48,
                    },
                    scale_factor: 1.,
                    primary: true,
                    work_area: None,
                }])
                .unwrap(),
            );
            let decider = Arc::new(Conditions::default());
            let (tx, panels) = watch::channel(QuickPanel::default());
            let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
            let control = kiki_dive_runtime::control::start_control(
                support::config(),
                desktop.clone(),
                overlay.clone(),
                None,
                routing::build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let server = DaemonServer::new_with_options(
                control,
                overlay.clone(),
                dir.path().join("config.toml"),
                &app,
                Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
                None,
                Some(Arc::new(Tray(tx))),
                None,
                Some(desktop.clone()),
            )
            .unwrap();
            let build = {
                let (decide, decider) = (plan.decide, decider.clone());
                let (desktop, overlay) = (desktop.clone(), overlay.clone());
                move |app: &AppConfig| {
                    Watcher::new(
                        app,
                        decide.clone(),
                        meter.clone(),
                        decider.clone(),
                        desktop.clone(),
                        overlay.clone(),
                    )
                }
            };
            let server = server
                .with_watcher(build(&app))
                .with_watcher_factory(move |app| Ok(app.watch.enabled.then(|| build(app))));
            let task = server.run_background();
            Self {
                dir,
                server,
                desktop,
                overlay,
                decider,
                panels,
                task,
            }
        }
        async fn wait(&mut self, state: WatchState, calls: u64) -> DaemonStatus {
            let panel = tokio::time::timeout(
                Duration::from_secs(3),
                self.panels
                    .wait_for(|p| p.watch.state == state && p.watch.calls_used == calls),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let IpcResponse::Status(status) = self.server.request(IpcRequest::Status).await else {
                panic!()
            };
            assert_eq!(status.watch, panel.watch);
            assert!(status.grant_owner.is_none());
            status
        }
        async fn close(self) {
            self.server.cancellation_token().cancel();
            tokio::time::timeout(Duration::from_secs(2), self.task)
                .await
                .unwrap()
                .unwrap();
            assert!(!self.overlay.is_hidden());
            assert!(self.desktop.recorded().is_empty());
        }
    }
    #[tokio::test]
    async fn changed_pixels_trigger_one_assessment_without_publishing_or_resuming() {
        let mut f = Fixture::start(config("ollama"), SessionMeter::new(None)).await;
        let first = f.desktop.observe(Default::default()).await.unwrap();
        f.wait(WatchState::Watching, 1).await;
        assert_eq!(
            f.server.request(IpcRequest::Pause).await,
            IpcResponse::Accepted
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 1);
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        let status = f.wait(WatchState::Matched, 2).await;
        assert!(status.watch.last_match_ms.is_some());
        assert_eq!(
            status.session.state,
            kiki_dive_runtime::control::SessionState::Paused
        );
        assert_eq!(f.desktop.observation_metadata().len(), 1);
        assert_eq!(
            f.desktop
                .observe(Default::default())
                .await
                .unwrap()
                .observation_id,
            first.observation_id + 1
        );
        f.close().await;
    }
    #[tokio::test]
    async fn the_watcher_switches_off_and_on_without_a_restart() {
        let mut f = Fixture::start(config("ollama"), SessionMeter::new(None)).await;
        f.wait(WatchState::Watching, 1).await;
        let apply = async |f: &Fixture, enabled: bool| {
            std::fs::write(f.dir.path().join("config.toml"), source("ollama", enabled)).unwrap();
            assert_eq!(
                f.server.request(IpcRequest::ControlApplyConfig).await,
                IpcResponse::Accepted
            );
        };

        apply(&f, false).await;
        f.wait(WatchState::default(), 0).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([127; 4])))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 1, "nobody looks");

        apply(&f, true).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while f.decider.calls.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        f.close().await;
    }
    #[tokio::test]
    async fn closing_the_daemon_cancels_an_inflight_watch_without_waiting_for_its_deadline() {
        let mut f = Fixture::start(config("ollama"), SessionMeter::new(None)).await;
        f.wait(WatchState::Watching, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([127; 4])))
            .unwrap();
        let token = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(token) = f.decider.stalled.lock().unwrap().take() {
                    break token;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let control = f.server.control().clone();
        let _lease = control
            .acquire_grant(GrantOwner::Cli, None)
            .await
            .unwrap()
            .unwrap();
        let epoch = control.status().await.unwrap().execution_epoch;
        f.close().await;
        assert!(token.is_cancelled());
        let status = control.status().await.unwrap();
        assert!(status.grant_owner.is_none());
        assert_ne!(status.execution_epoch, epoch);
    }

    #[tokio::test]
    async fn verified_free_local_assessments_match_with_a_zero_spending_limit() {
        let mut app = config("ollama");
        app.control.max_session_micro_usd = Some(0);
        let meter = SessionMeter::new(app.control.max_session_micro_usd);
        let mut f = Fixture::start(app, meter).await;
        f.wait(WatchState::Watching, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        let status = f.wait(WatchState::Matched, 2).await;
        assert!(status.watch.note.is_none());
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 2);
        f.close().await;
    }

    #[tokio::test]
    async fn remote_assessments_require_opt_in_and_stop_at_the_call_limit() {
        let mut app = config("openai");
        let mut f = Fixture::start(app.clone(), SessionMeter::new(None)).await;
        f.wait(WatchState::LocalOnly, 0).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 0);
        f.close().await;
        app.watch.allow_remote = true;
        // Neither limit is required.
        let mut f = Fixture::start(app.clone(), SessionMeter::new(None)).await;
        f.wait(WatchState::Watching, 1).await;
        f.close().await;
        app.watch.max_calls = Some(1);
        let mut f = Fixture::start(app, SessionMeter::new(Some(10))).await;
        f.wait(WatchState::Unavailable, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 1);
        f.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_steer_reports_uncertain_delivery_and_closes_the_partial_stream() {
    use kiki_dive_runtime::config::{UplinkConfig, UplinkKind};
    use std::time::Duration;
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
import time
req=read()
send(type="progress",job_ref=req["job_ref"],message="ready")
time.sleep(30)
"#,
    );
    let mut app = AppConfig::default();
    app.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![dir.path().join("stdio fixture.py").display().to_string()],
        },
    );
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let IpcResponse::Prompted(PromptReceipt { job_ref }) = server
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
    else {
        panic!()
    };
    let progress = IpcRequest::UplinkProgress {
        job_ref,
        after_seq: 0,
        limit: None,
    };
    tokio::time::timeout(Duration::from_secs(4),async {
        while !matches!(server.request(progress.clone()).await, IpcResponse::UplinkProgress(p) if !p.entries.is_empty()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    // The child is alive but no longer drains its pipe.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let result = server
        .request(IpcRequest::UplinkSteer {
            job_ref,
            text: "x".repeat(900_000),
        })
        .await;
    assert!(
        matches!(result, IpcResponse::Error {ref code, ref message} if code == "steer_timeout" && message.contains("unknown")),
        "{result:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(6),
        "only one five-second write attempt"
    );
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(server.request(progress.clone()).await, IpcResponse::UplinkProgress(p) if p.finished) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
}

#[tokio::test]
async fn status_reports_live_voice_device_recovery_and_degraded_states() {
    use kiki_dive_runtime::audio::{AudioBackend, AudioError, MockAudio, Pcm, VoiceDeviceState};
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::Mutex;

    struct StatefulAudio {
        inner: MockAudio,
        state: Arc<Mutex<VoiceDeviceState>>,
    }

    impl AudioBackend for StatefulAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.inner.capture_16k()
        }
        fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            self.inner.play_24k(pcm)
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.inner.flush_playback()
        }
        fn is_playing(&self) -> bool {
            self.inner.is_playing()
        }
        fn voice_device_state(&self) -> VoiceDeviceState {
            self.state.lock().unwrap().clone()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(Mutex::new(VoiceDeviceState::Healthy));
    let audio = Arc::new(StatefulAudio {
        inner: MockAudio::new(),
        state: state.clone(),
    });
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap()
    .with_voice_device(audio);

    for expected in [
        VoiceDeviceState::Recovering { attempt: 2 },
        VoiceDeviceState::Degraded {
            reason: "endpoint lost".into(),
        },
    ] {
        *state.lock().unwrap() = expected.clone();
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
            panic!("expected status response");
        };
        assert_eq!(status.voice_device, expected);
    }
}

mod hot_apply {
    use super::*;
    use divekit_contract::InputFeedbackConfig;
    use kiki_dive_runtime::{
        config::{HudAnchor, SkinId},
        overlay::{HudContext, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::{path::PathBuf, sync::Mutex};

    /// Keeps what the daemon asked the HUD to draw.
    #[derive(Default)]
    struct RecordingOverlay {
        inner: FakeOverlay,
        hints: Mutex<Option<InputFeedbackConfig>>,
        skins: Mutex<Vec<String>>,
    }

    impl Overlay for RecordingOverlay {
        fn presentation_slot(&self) -> &PresentationSlot {
            self.inner.presentation_slot()
        }
        fn present_hud(
            &self,
            scene: Scene,
            context: HudContext,
        ) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.inner.present_hud(scene, context)
        }
        fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.inner.present(scene)
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            self.inner.events()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.inner.hide_for_capture()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.inner.restore_after_capture()
        }
        fn set_feedback_config(&self, config: InputFeedbackConfig) {
            *self.hints.lock().unwrap() = Some(config);
        }
        fn set_skin(&self, skin: SkinId) {
            self.skins.lock().unwrap().push(skin.as_str().to_owned());
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        overlay: Arc<RecordingOverlay>,
        server: DaemonServer,
    }

    impl Fixture {
        /// The daemon starts from `source`, as it does in production.
        async fn start(source: &str) -> Self {
            Self::start_with(source, Arc::new(support::Harness::default()).start().await)
        }

        fn start_with(source: &str, control: kiki_dive_runtime::control::ControlHandle) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, source).unwrap();
            let app = AppConfig::from_file(&path).unwrap();
            let overlay = Arc::new(RecordingOverlay::default());
            let server = DaemonServer::new(
                control,
                overlay.clone(),
                &path,
                &app,
                JsonlLedger::new(dir.path().join("ledger")).unwrap(),
            )
            .unwrap();
            Self {
                dir,
                overlay,
                server,
            }
        }

        fn save(&self, source: &str) {
            std::fs::write(self.dir.path().join("config.toml"), source).unwrap();
        }

        async fn apply(&self) -> ConfigApplyReport {
            match self.server.request(IpcRequest::ControlApplyConfig).await {
                IpcResponse::Accepted => ConfigApplyReport::default(),
                IpcResponse::ConfigApplied(report) => {
                    assert!(!report.is_complete(), "nothing to report means Accepted");
                    report
                }
                other => panic!("unexpected answer: {other:?}"),
            }
        }

        fn hints(&self) -> InputFeedbackConfig {
            self.overlay.hints.lock().unwrap().clone().unwrap()
        }
    }

    fn fields(issues: &[ConfigApplyIssue]) -> Vec<&str> {
        issues.iter().map(|issue| issue.field.as_str()).collect()
    }

    /// A running service, and overlays that connect to it.
    struct Served {
        fx: Fixture,
        client: LocalIpcClient,
        task: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl Served {
        async fn start(source: &str) -> Self {
            let harness = Arc::new(support::Harness::default());
            let mut models = kiki_dive_runtime::models::routing::build_models(&Default::default()).unwrap();
            models.speech = harness.clone();
            let control = kiki_dive_runtime::control::ControlHandle::start_with_runtime(
                support::config(),
                harness.clone(),
                harness,
                None,
                models,
                kiki_dive_runtime::control::ControlRuntime {
                    event_hub: Some(Default::default()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let fx = Fixture::start_with(source, control);
            let endpoint: PathBuf = if cfg!(windows) {
                format!(r"\\.\pipe\deskdive-hints-{}", uuid::Uuid::new_v4()).into()
            } else {
                fx.dir.path().join("run/hints.sock")
            };
            let task = spawn_ipc_server(&endpoint, fx.server.clone()).unwrap();
            Self {
                fx,
                client: LocalIpcClient::new(endpoint),
                task,
            }
        }

        /// An overlay that draws `draws`, until the result is dropped.
        async fn overlay(&self, draws: &[&str]) -> tokio::sync::mpsc::Receiver<kiki_dive_contract::RuntimeEvent> {
            let draws = draws.iter().map(ToString::to_string).collect();
            self.client
                .subscribe_events_drawing(String::new(), Vec::new(), draws)
                .await
                .unwrap()
        }

        async fn shows(&self, what: &str, wanted: impl Fn(&InputFeedbackConfig) -> bool) {
            let shown = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !self.fx.overlay.hints.lock().unwrap().as_ref().is_some_and(&wanted) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            });
            assert!(shown.await.is_ok(), "{what}: {:?}", self.fx.overlay.hints.lock().unwrap());
        }

        async fn stop(self) {
            self.fx.server.cancellation_token().cancel();
            let _ = self.task.await;
        }
    }

    #[tokio::test]
    async fn settings_read_only_at_startup_are_reported_until_a_restart() {
        let fx = Fixture::start("version = 1\n").await;
        assert_eq!(fx.apply().await, ConfigApplyReport::default());

        let edited = "version = 1\n[control]\nwake_words = [\"kiki\"]\nmodel_timeout_secs = 20\npacing = \"calm\"\n[watch]\nenabled = true\ncondition = \"ready?\"\n[ui]\nhud_scale = 1.5\n";
        fx.save(edited);
        for _ in 0..2 {
            let report = fx.apply().await;
            assert_eq!(report.failed, []);
            let mut waiting = fields(&report.restart_required);
            waiting.sort_unstable();
            assert_eq!(waiting, ["control.model_timeout_secs", "ui.hud_scale", "watch"]);
        }
        assert_eq!(
            fx.server.settings().borrow().pacing,
            ActionPacing::Calm,
            "a setting next to them applies"
        );

        fx.save("version = 1\n[control]\npacing = \"calm\"\n");
        assert_eq!(fx.apply().await, ConfigApplyReport::default());
    }

    #[tokio::test]
    async fn a_busy_desktop_keeps_the_old_mode_and_says_so() {
        if !isolated_home("hot_apply::a_busy_desktop_keeps_the_old_mode_and_says_so") {
            return;
        }
        let fx = Fixture::start("version = 1\n[control]\nexecution_mode = \"guide\"\n").await;
        let runtime = kiki_dive_runtime::config::default_config_dir().unwrap().join("run");
        let other = kiki_dive_runtime::control::DesktopClaim::try_acquire(&runtime).unwrap();
        fx.save("version = 1\n[control]\nexecution_mode = \"standard\"\npacing = \"calm\"\n");

        let report = fx.apply().await;
        assert_eq!(fields(&report.failed), ["control.execution_mode"]);
        let live = fx.server.settings().borrow().clone();
        assert_eq!(live.mode, ExecutionMode::Guide);
        assert_eq!(live.pacing, ActionPacing::Calm);

        drop(other);
        assert_eq!(fx.apply().await, ConfigApplyReport::default());
        assert_eq!(fx.server.settings().borrow().mode, ExecutionMode::Standard);
        assert!(
            kiki_dive_runtime::control::DesktopClaim::try_acquire(&runtime).is_err(),
            "the daemon owns the desktop it may now touch"
        );
    }

    #[tokio::test]
    async fn a_connected_overlay_takes_over_the_hints_it_draws_until_it_goes() {
        let on = Served::start("version = 1\n").await;
        let enabled = "version = 1\n[ui.plugins]\nenabled_plugins = [\"hint-pack\"]\n";
        on.fx.save(enabled);
        assert_eq!(on.fx.apply().await, ConfigApplyReport::default());
        assert!(on.fx.hints().keystrokes, "enabled, but nobody draws them");

        let overlay = on.overlay(&["keystrokes", "pointer_trail", "no_such_hint"]).await;
        on.shows("taken over", |h| !h.keystrokes && !h.pointer_trail).await;
        assert!(on.fx.hints().pointer_clicks, "only what the overlay draws");
        assert!(
            on.fx.server.settings().borrow().motion_trail,
            "the preference itself is unchanged"
        );

        on.fx.save(&format!("{enabled}[ui.feedback]\nhold_ms = 3200\n"));
        assert_eq!(on.fx.apply().await, ConfigApplyReport::default());
        let hints = on.fx.hints();
        assert_eq!((hints.hold_ms, hints.keystrokes), (3200, false), "saving gives nothing back");

        drop(overlay);
        on.shows("given back", |h| h.keystrokes && h.pointer_trail).await;
        assert_eq!(on.fx.hints().hold_ms, 3200);
        on.stop().await;
    }

    #[tokio::test]
    async fn a_hint_two_overlays_draw_returns_when_both_are_gone() {
        let on = Served::start("version = 1\n").await;
        let first = on.overlay(&["keystrokes", "text_input"]).await;
        let second = on.overlay(&["keystrokes", "keystrokes"]).await;
        on.shows("both taken over", |h| !h.keystrokes && !h.text_input).await;

        drop(first);
        on.shows("text input is back", |h| h.text_input).await;
        assert!(!on.fx.hints().keystrokes, "the second still draws them");
        drop(second);
        on.shows("keystrokes are back", |h| h.keystrokes).await;
        on.stop().await;
    }

    #[tokio::test]
    async fn a_subscriber_that_draws_nothing_changes_no_hint() {
        let on = Served::start("version = 1\n").await;
        let _console = on
            .client
            .subscribe_delivery_events(String::new(), Vec::new())
            .await
            .unwrap();
        let overlay = on.overlay(&["text_input"]).await;
        on.shows("one overlay", |h| !h.text_input && h.keystrokes).await;
        drop(overlay);
        on.shows("the overlay is gone", |h| h.text_input).await;
        on.stop().await;
    }

    #[tokio::test]
    async fn an_unparseable_shortcut_keeps_the_previous_one() {
        let fx = Fixture::start("version = 1\n").await;
        fx.save("version = 1\n[ui.hotkeys]\nestop = \"Ctrl+Shift\"\nsummon = \"Ctrl+Alt+K\"\n");
        let report = fx.apply().await;
        assert_eq!(fields(&report.failed), ["ui.hotkeys.estop"]);
    }

    #[tokio::test]
    async fn hud_preferences_apply_live_without_undoing_a_startup_override() {
        let fx = Fixture::start("version = 1\n").await;
        fx.save("version = 1\n[control]\npacing = \"calm\"\n");
        fx.apply().await;
        assert!(
            fx.overlay.skins.lock().unwrap().is_empty(),
            "an unrelated save leaves the skin of this run alone"
        );

        fx.save("version = 1\n[ui]\nhud_anchor = \"top-left\"\n");
        assert_eq!(fx.apply().await, ConfigApplyReport::default());
        assert_eq!(
            fx.server.settings().borrow().hud_anchor,
            HudAnchor::TopLeft
        );
    }

    #[tokio::test]
    async fn status_names_broken_settings_and_an_unreadable_file() {
        let fx = Fixture::start("version = 1\n").await;
        let status = || async {
            match fx.server.request(IpcRequest::Status).await {
                IpcResponse::Status(status) => status,
                other => panic!("unexpected answer: {other:?}"),
            }
        };
        assert_eq!(status().await.config_error, None);

        fx.save("version = 1\n[control]\npacing = \"warp\"\n");
        let broken = status().await;
        assert_eq!(broken.config_error, None);
        assert_eq!(broken.config_issues.len(), 1);
        assert_eq!(broken.config_issues[0].path, "control.pacing");

        fx.save("version = [not toml");
        assert!(status().await.config_error.is_some());
        assert!(matches!(
            fx.server.request(IpcRequest::ControlApplyConfig).await,
            IpcResponse::Error { code, .. } if code == "invalid_control_config"
        ));
    }

    #[tokio::test]
    async fn an_unreadable_file_does_not_power_the_assistant_on_with_defaults() {
        let fx = Fixture::start("version = 1\n").await;
        fx.server
            .set_assistant_power(false, None, None, true)
            .await
            .unwrap();
        fx.save("version = [not toml");
        assert!(
            fx.server
                .set_assistant_power(true, None, None, true)
                .await
                .is_err()
        );
        assert!(!fx.server.is_assistant_power_active());
    }
}
