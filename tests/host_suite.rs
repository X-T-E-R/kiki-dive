#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    config::AppConfig,
    control::{
        Action, ActionBlock, ActionBlockStep, BlockOutcome, ClaimError, DesktopClaim,
        ExecutionMode, GrantOwner, SessionResetOutcome, SessionState, Update,
    },
    daemon::{DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server},
    desktop::Rect,
    host::{Assessment, Host, HostError, IpcHost, LocalHost, Rejection, SubmissionOutcome},
    models::Verdict,
    overlay::FakeOverlay,
    telemetry::JsonlLedger,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use support::{Harness, envelope};
use tokio::task::JoinHandle;

struct Fixture {
    _dir: tempfile::TempDir,
    io: Arc<Harness>,
    host: Box<dyn Host>,
    server: DaemonServer,
    listener: Option<JoinHandle<std::io::Result<()>>>,
    client: Arc<LocalIpcClient>,
}

impl Fixture {
    async fn start(remote: bool, mode: ExecutionMode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let io = Arc::new(Harness::default());
        let mut app = AppConfig::default();
        app.control.execution_mode = mode;
        app.control.action_block_enabled = true;
        let control = io.start_with_config((&app).into()).await;
        let server = DaemonServer::new(
            control.clone(),
            Arc::new(FakeOverlay::new()),
            dir.path().join("settings.toml"),
            &app,
            JsonlLedger::new(dir.path().join("ledger")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let path = dir.path().join("run/host.sock");
        #[cfg(windows)]
        let path =
            std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", uuid::Uuid::new_v4()));
        let client = Arc::new(LocalIpcClient::new(path));
        let listener = remote.then(|| spawn_ipc_server(client.endpoint(), server.clone()).unwrap());
        let host: Box<dyn Host> = if remote {
            Box::new(IpcHost::attach(client.clone()).await.unwrap().unwrap())
        } else {
            Box::new(LocalHost::new(control))
        };
        Self {
            _dir: dir,
            io,
            server,
            listener,
            host,
            client,
        }
    }

    async fn submit(&self, update: Update) -> SubmissionOutcome {
        let header = envelope(&self.host.status().await.unwrap());
        self.host
            .submit(Some(GrantOwner::Mcp), header, update)
            .await
            .unwrap()
    }

    async fn close(self) {
        if let Some(task) = self.listener {
            self.server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            self.host.stop().await.unwrap();
        }
    }
}

fn type_once() -> Update {
    Update::Ready(Action::Text("once".into()))
}

fn block() -> Update {
    Update::Block(
        ActionBlock::new(vec![
            ActionBlockStep::TypeText {
                text: "first".into(),
            },
            ActionBlockStep::TypeText {
                text: "second".into(),
            },
        ])
        .unwrap(),
    )
}

#[test]
fn earlier_v2_observations_can_omit_desktop_metadata() {
    let legacy = serde_json::json!({"observation":{
        "observation_id": 3, "bounds": {"x":0,"y":0,"width":10,"height":10}, "image":[1]
    }});
    let bytes = rmp_serde::to_vec_named(&legacy).unwrap();
    assert!(
        matches!(rmp_serde::from_slice::<IpcResponse>(&bytes).unwrap(),
        IpcResponse::Observation { monitors, active_window: None, pointer: None, .. }
            if monitors.is_empty())
    );
}

#[tokio::test]
async fn observations_rejections_and_lifecycle_share_one_session() {
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::Standard).await;
        let view = f.host.observe(Default::default(), None).await.unwrap();
        assert_eq!(image::load_from_memory(&view.image).unwrap().width(), 64);
        let invalid = Rect {
            x: -30,
            y: 10,
            width: 2,
            height: 1,
        };
        assert!(
            f.host
                .observe(Default::default(), Some(invalid))
                .await
                .is_err()
        );
        let state = f.host.status().await.unwrap();
        assert_eq!(state.observation_id, Some(view.observation_id));
        let mut stale = envelope(&state);
        stale.generation_id += 1;
        assert!(
            matches!(f.host.submit(None, stale, type_once()).await.unwrap(),
            SubmissionOutcome::Rejected(Rejection::Nack {current_generation, ..}) if current_generation == state.generation_id)
        );
        let control = f.server.control();
        let grant = control
            .acquire_grant(GrantOwner::Voice, None)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            f.host.submit(None, envelope(&state), type_once()).await,
            Err(HostError::Busy(GrantOwner::Voice))
        ));
        control.release_grant(grant.id).await.unwrap();
        f.host.pause().await.unwrap();
        assert!(matches!(
            f.submit(type_once()).await,
            SubmissionOutcome::Rejected(Rejection::Blocked(SessionState::Paused))
        ));
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.host.resume().await.unwrap();
        assert!(matches!(
            f.host.reset_session().await.unwrap(),
            SessionResetOutcome::Reset { .. }
        ));
        assert_ne!(f.host.status().await.unwrap().session_id, state.session_id);
        f.host.stop().await.unwrap();
        assert_eq!(
            f.host.status().await.unwrap().state,
            SessionState::Terminated
        );
        f.close().await;
    }
}

#[tokio::test]
async fn ipc_prompts_preserve_terminal_outcomes() {
    use deskdive::control::CommandOutcome;
    for (mode, expected) in [
        (ExecutionMode::DryRun, CommandOutcome::Planned),
        (ExecutionMode::Standard, CommandOutcome::Completed),
    ] {
        let f = Fixture::start(true, mode).await;
        let host = IpcHost::new(f.client.clone());
        let outcome = host
            .command(IpcRequest::Prompt {
                text: "scroll down".into(),
            })
            .await
            .unwrap();
        assert_eq!(outcome, Some(expected));
        f.close().await;
    }
}

#[tokio::test]
async fn ipc_prompt_preserves_applied_unverified_after_lost_capture() {
    use deskdive::{control::CommandOutcome, models::BrainEvent};
    let f = Fixture::start(true, ExecutionMode::Standard).await;
    let host = IpcHost::new(f.client.clone());
    let prompt = host.command(IpcRequest::Prompt {
        text: "write once".into(),
    });
    let turn = async {
        while f.io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
        let brain = f.io.brains.lock().unwrap()[0].1.clone();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&f.server.control().status().await.unwrap()),
                update: type_once(),
            })
            .unwrap();
        while f.io.brain_inputs.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
        brain.unbounded_send(BrainEvent::Finished).unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(prompt, turn) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), Some(CommandOutcome::AppliedUnverified));
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    f.close().await;
}

#[tokio::test]
async fn applied_receipts_distinguish_verification_and_lost_post_capture() {
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::Standard).await;
        assert!(matches!(f.submit(type_once()).await,
            SubmissionOutcome::Applied { receipt, verification: Assessment::NotRequested } if receipt.observation_id > 0));
        assert!(matches!(f.submit(support::query_click("Next")).await,
            SubmissionOutcome::Applied { receipt, verification: Assessment::Evidence(Verdict::Confirmed {..}) } if receipt.observation_id > 0));
        let before = f.host.observe(Default::default(), None).await.unwrap();
        let applied = f.io.applied.lock().unwrap().len();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        let outcome = f.submit(type_once()).await;
        assert!(
            matches!(&outcome, SubmissionOutcome::Applied {
            receipt, verification: Assessment::Unavailable(reason)
        } if receipt.observation_id == before.observation_id && reason.contains("Capture failed")),
            "{outcome:?}"
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), applied + 1);
        f.close().await;
    }
}

#[tokio::test]
async fn mode_ceiling_distinguishes_plan_block_failure_and_real_steps() {
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::Guide).await;
        assert!(matches!(
            f.submit(type_once()).await,
            SubmissionOutcome::Rejected(Rejection::Failed(_))
        ));
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
        let f = Fixture::start(remote, ExecutionMode::DryRun).await;
        assert!(
            matches!(f.submit(type_once()).await, SubmissionOutcome::Planned(plan) if plan.observation_id.is_some())
        );
        assert_eq!(
            f.submit(block()).await,
            SubmissionOutcome::Block(BlockOutcome::Planned { planned_steps: 2 })
        );
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
        let f = Fixture::start(remote, ExecutionMode::Standard).await;
        assert_eq!(
            f.submit(block()).await,
            SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 })
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), 2);
        f.close().await;
    }
}

#[tokio::test]
async fn review_holds_the_grant_until_physical_resolution() {
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::StepConfirm).await;
        let mut outcomes = f.server.control().review_outcomes();
        let SubmissionOutcome::Reviewing(review) = f.submit(type_once()).await else {
            panic!("expected local review")
        };
        assert_eq!(
            f.host.status().await.unwrap().grant_owner,
            Some(GrantOwner::Mcp)
        );
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.io.confirm(review.0);
        let (id, result) = tokio::time::timeout(Duration::from_secs(3), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, review.0);
        result.unwrap();
        assert_eq!(f.io.applied.lock().unwrap().len(), 1);
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        f.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn version_one_cannot_mutate_a_live_v2_session() {
    use deskdive::daemon::ipc::IpcWireRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::start(true, ExecutionMode::Standard).await;
    let before = f.host.status().await.unwrap();
    let frame = rmp_serde::to_vec_named(&IpcWireRequest {
        protocol_version: 1,
        request: IpcRequest::Submit {
            owner: None,
            envelope: envelope(&before),
            update: type_once(),
        },
    })
    .unwrap();
    let mut socket = tokio::net::UnixStream::connect(f.client.endpoint())
        .await
        .unwrap();
    socket.write_u32(frame.len() as u32).await.unwrap();
    socket.write_all(&frame).await.unwrap();
    let mut reply = vec![0; socket.read_u32().await.unwrap() as usize];
    socket.read_exact(&mut reply).await.unwrap();
    assert!(
        matches!(rmp_serde::from_slice::<IpcResponse>(&reply).unwrap(),
        IpcResponse::Error { code,message } if code == "protocol_mismatch" && message.contains("v2"))
    );
    assert_eq!(f.host.status().await.unwrap(), before);
    assert!(f.io.applied.lock().unwrap().is_empty());
    f.close().await;
}

#[tokio::test]
async fn timeout_leaves_execution_uncertain_without_retrying_or_starting_an_owner() {
    let f = Fixture::start(true, ExecutionMode::Standard).await;
    let client = f
        .client
        .as_ref()
        .clone()
        .with_timeout(Duration::from_millis(100));
    let host = IpcHost::new(Arc::new(client));
    let gate = f.io.actuator.lock().await;
    let header = envelope(&f.host.status().await.unwrap());
    let result = host.submit(None, header, type_once()).await;
    assert!(
        matches!(result, Err(HostError::Unavailable(message)) if message.contains("Outcome unknown"))
    );
    drop(gate);
    tokio::time::timeout(Duration::from_secs(3), async {
        while f.host.status().await.unwrap().grant_owner.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    assert!(matches!(
        f.client.request(IpcRequest::Status).await.unwrap(),
        IpcResponse::Status(_)
    ));
    f.close().await;
}

#[test]
fn acting_launch_modes_cannot_bypass_a_live_claim() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join(deskdive::config::HOME_DIR_NAME).join("run");
    let claim = DesktopClaim::try_acquire(&runtime).unwrap();
    assert!(matches!(
        DesktopClaim::try_acquire(&runtime),
        Err(ClaimError::Busy(_))
    ));
    for args in [
        &["run", "--text-only", "--headless"][..],
        &["daemon", "run"],
        &["mcp", "--headless"],
        &["bench", "--gui", "--output", "unused"],
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_deskdive"))
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env_remove("KIKIDIVE_HOME")
            .env_remove("RUSTCUA_CONFIG_DIR")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(5), "{args:?} {result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("runtime.lock"),
            "{args:?} {result:?}"
        );
    }
    drop(claim);
    DesktopClaim::try_acquire(&runtime).unwrap();
}

/// Run it by hand: it starts the resident service of the current user, which
/// shows its HUD, and needs a desktop with a lit display.
#[test]
#[ignore = "starts the resident service with its HUD on the real desktop"]
fn modes_that_never_act_start_next_to_a_live_claim() {
    for mode in ["guide", "dry_run"] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join(deskdive::config::HOME_DIR_NAME).join("run");
        let _claim = DesktopClaim::try_acquire(&runtime).unwrap();
        let config = dir.path().join("modes.toml");
        std::fs::write(
            &config,
            format!("version=1\n[routing]\n[control]\nexecution_mode='{mode}'\n"),
        )
        .unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new(env!("CARGO_BIN_EXE_deskdive"))
                .env("HOME", dir.path())
                .env("USERPROFILE", dir.path())
                .env_remove("KIKIDIVE_HOME")
                .env_remove("RUSTCUA_CONFIG_DIR")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .arg("--config")
                .arg(&config)
                .args(args)
                .output()
                .unwrap()
        };
        let result = run(&["mcp", "--headless"]);
        // The service outlives its client.
        let stopped = run(&["daemon", "stop"]);
        assert!(result.status.success(), "{mode}: {result:?}");
        assert!(stopped.status.success(), "{mode}: {stopped:?}");
    }
}

#[tokio::test]
async fn reviewing_a_block_retains_the_aborted_counts_and_excludes_competing_owners() {
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::StepConfirm).await;
        let outcome = f.submit(block()).await;
        assert!(
            matches!(
                outcome,
                SubmissionOutcome::Block(BlockOutcome::Aborted {
                    completed_steps: 0,
                    planned_steps: 2,
                    state: SessionState::Reviewing,
                    ..
                })
            ),
            "{outcome:?}"
        );
        let status = f.host.status().await.unwrap();
        assert_eq!(status.grant_owner, Some(GrantOwner::Mcp));
        assert!(matches!(
            f.host
                .submit(Some(GrantOwner::Cli), envelope(&status), type_once())
                .await,
            Err(HostError::Busy(GrantOwner::Mcp))
        ));
        f.host.pause().await.unwrap();
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn attached_clients_share_the_resident_session_even_headless() {
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(deskdive::config::HOME_DIR_NAME);
    let _claim = DesktopClaim::try_acquire(&root.join("run")).unwrap();
    let io = Arc::new(Harness::default());
    let server = DaemonServer::new(
        io.start().await,
        Arc::new(FakeOverlay::new()),
        root.join("deskdive.toml"),
        &AppConfig::default(),
        JsonlLedger::new(root.join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(root.join("run/deskdive.sock"), server.clone()).unwrap();
    let client = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskdive"));
        cmd.args(args)
            .env("HOME", dir.path())
            .env_remove("KIKIDIVE_HOME")
            .env_remove("RUSTCUA_CONFIG_DIR")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    };
    let mut mcp = client(&["mcp", "--headless"]).spawn().unwrap();
    mcp.stdin.take().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_status\"}}\n").await.unwrap();
    let output = mcp.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        response["result"]["structuredContent"]["session_id"],
        server.control().status().await.unwrap().session_id
    );
    let mut run = client(&["run", "--headless", "--text-only", "--prompt", "say hello"])
        .spawn()
        .unwrap();
    drop(run.stdin.take());
    tokio::time::timeout(Duration::from_secs(5), async {
        while io.brains.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            server.control().status().await.unwrap().grant_owner,
            Some(GrantOwner::Cli)
        );
        io.brains.lock().unwrap()[0]
            .1
            .unbounded_send(deskdive::models::BrainEvent::Finished)
            .unwrap();
    })
    .await
    .unwrap();
    let result = run.wait_with_output().await.unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Ready
    );
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_generic_acknowledgement_cannot_be_reported_as_execution() {
    struct Untyped;
    impl DaemonIpc for Untyped {
        fn request(
            &self,
            _: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async { Ok(IpcResponse::Accepted) })
        }
    }
    let f = Fixture::start(false, ExecutionMode::Standard).await;
    let header = envelope(&f.host.status().await.unwrap());
    let host = IpcHost::new(Arc::new(Untyped));
    assert_eq!(
        host.command(IpcRequest::Prompt {
            text: "hello".into()
        })
        .await
        .unwrap(),
        None
    );
    let result = host.submit(None, header, type_once()).await;
    assert!(matches!(result, Err(HostError::ProtocolMismatch(_))));
    f.close().await;
}

#[tokio::test]
async fn differential_observation_compares_raw_pixels_focus_and_viewport_before_encoding() {
    use deskdive::host::ObserveResult;
    for remote in [false, true] {
        let f = Fixture::start(remote, ExecutionMode::Standard).await;
        let ObserveResult::Full(mut full) = f
            .host
            .observe_since(Default::default(), None, None)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(image::load_from_memory(&full.image).unwrap().width(), 64);
        let token = full.take_observe_token().unwrap();
        assert_eq!(
            token.raw_digest,
            xxhash_rust::xxh3::xxh3_128(&[0; 64 * 48 * 4])
        );
        let same = f
            .host
            .observe_since(Default::default(), None, Some(token.clone()))
            .await
            .unwrap();
        assert!(
            matches!(same, ObserveResult::Unchanged { observation_id: 2, digest, .. } if digest == token.raw_digest)
        );
        for mismatch in 0..5 {
            let mut other = token.clone();
            match mismatch {
                0 => other.topology_hash ^= 1,
                1 => other.max_size = Some((64, 48)),
                2 => other.roi = Some(full.bounds),
                3 => other.monitor_id = Some("left".into()),
                _ => other.bounds.x += 1,
            }
            assert!(matches!(
                f.host
                    .observe_since(Default::default(), None, Some(other))
                    .await
                    .unwrap(),
                ObserveResult::Full(_)
            ));
        }
        f.io.window.store(7, Ordering::Relaxed);
        assert!(matches!(
            f.host
                .observe_since(Default::default(), None, Some(token.clone()))
                .await
                .unwrap(),
            ObserveResult::Full(_)
        ));
        f.io.window.store(0, Ordering::Relaxed);
        f.io.pixel.store(1, Ordering::Relaxed);
        let ObserveResult::Full(mut changed) = f
            .host
            .observe_since(Default::default(), None, Some(token.clone()))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(
            changed.take_observe_token().unwrap().raw_digest,
            token.raw_digest
        );
        assert_eq!(
            changed.image, full.image,
            "JPEG quantization hid the one-level pixel change"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn only_unsupported_observe_since_falls_back_to_legacy_capture() {
    use deskdive::host::ObserveResult;
    use std::sync::Mutex;
    struct Legacy(&'static str, Mutex<Vec<IpcRequest>>);
    impl DaemonIpc for Legacy {
        fn request(
            &self,
            req: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                self.1.lock().unwrap().push(req.clone());
                match req {
                    IpcRequest::ObserveSince { .. } if self.0 == "timeout" => {
                        Err(std::io::ErrorKind::TimedOut.into())
                    }
                    IpcRequest::ObserveSince { .. } => Ok(IpcResponse::Error {
                        code: self.0.into(),
                        message: String::new(),
                    }),
                    IpcRequest::Observe(_) | IpcRequest::ObserveRoi { .. } => {
                        let mut image = Vec::new();
                        image::codecs::jpeg::JpegEncoder::new(&mut image)
                            .encode_image(&image::RgbaImage::new(50, 50))
                            .unwrap();
                        Ok(IpcResponse::Observation {
                            observation_id: 4,
                            bounds: Rect {
                                x: 0,
                                y: 0,
                                width: 50,
                                height: 50,
                            },
                            image,
                            monitors: vec![],
                            active_window: None,
                            pointer: None,
                        })
                    }
                    _ => panic!(),
                }
            })
        }
    }
    for code in [
        "unavailable",
        "protocol_mismatch",
        "invalid_request",
        "timeout",
    ] {
        for roi in [
            None,
            Some(Rect {
                x: 10,
                y: 10,
                width: 20,
                height: 20,
            }),
        ] {
            let ipc = Arc::new(Legacy(code, Mutex::default()));
            let result = IpcHost::new(ipc.clone())
                .observe_since(Default::default(), roi, None)
                .await;
            let calls = ipc.1.lock().unwrap();
            if matches!(code, "invalid_request" | "timeout") {
                assert!(result.is_err());
                assert_eq!(calls.len(), 1);
            } else {
                let ObserveResult::Full(full) = result.unwrap() else {
                    panic!()
                };
                assert_eq!(
                    image::load_from_memory(&full.image).unwrap().width(),
                    if roi.is_some() { 20 } else { 50 }
                );
                assert_eq!(calls.len(), 2);
                assert_eq!(
                    calls[1],
                    match roi {
                        None => IpcRequest::Observe(Default::default()),
                        Some(roi) => IpcRequest::ObserveRoi {
                            request: Default::default(),
                            roi
                        },
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn monitor_roi_ignores_outside_pixels_but_invalidates_on_pointer_or_scale_change() {
    use deskdive::{
        desktop::{CaptureRequest, FakeDesktop, InputKind, MonitorInfo},
        host::ObserveResult,
    };
    let bounds = Rect {
        x: -80,
        y: 0,
        width: 80,
        height: 40,
    };
    let monitor = MonitorInfo {
        id: "left".into(),
        bounds,
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    };
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor.clone()]).unwrap());
    let io = Arc::new(support::Recorder::default());
    let host = LocalHost::new(io.start_with(desktop.clone(), io.io.clone()).await)
        .with_monitor(Some("left".into()));
    let roi = Some(Rect {
        x: -40,
        y: 0,
        width: 40,
        height: 20,
    });
    let capture = |token| {
        host.observe_since(
            CaptureRequest {
                monitor_id: None,
                max_size: Some((20, 20)),
            },
            roi,
            token,
        )
    };
    let ObserveResult::Full(mut image) = capture(None).await.unwrap() else {
        panic!()
    };
    let token = image.take_observe_token().unwrap();
    assert_eq!(token.monitor_id.as_deref(), Some("left"));
    assert_eq!(token.roi, roi);
    assert_eq!(token.max_size, Some((20, 20)));
    assert_eq!(image.bounds, bounds);
    let jpeg = image::load_from_memory(&image.image).unwrap().to_rgb8();
    assert_eq!(jpeg.dimensions(), (20, 10));
    let mut frame = image::RgbaImage::new(80, 40);
    frame.put_pixel(0, 0, image::Rgba([255; 4]));
    desktop.set_frame(frame).unwrap();
    assert!(matches!(
        capture(Some(token.clone())).await.unwrap(),
        ObserveResult::Unchanged { .. }
    ));
    desktop.inject_physical(InputKind::Motion { dx: 10., dy: 10. });
    let ObserveResult::Full(mut moved) = capture(Some(token)).await.unwrap() else {
        panic!()
    };
    let token = moved.take_observe_token().unwrap();
    desktop
        .set_monitors(vec![MonitorInfo {
            scale_factor: 2.,
            ..monitor
        }])
        .unwrap();
    let ObserveResult::Full(mut scaled) = capture(Some(token.clone())).await.unwrap() else {
        panic!()
    };
    let updated = scaled.take_observe_token().unwrap();
    assert_eq!(updated.raw_digest, token.raw_digest);
    assert_ne!(updated.topology_hash, token.topology_hash);
    assert_eq!(host.jpeg_encodes(), 3);
    host.stop().await.unwrap();
}
