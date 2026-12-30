//! Form B shared write-authority verification (Wave 0 §4.2 + §9).
//!
//! Proves that direct `DeviceRuntime`, `DeviceIpcClient` (versioned sub-endpoint),
//! and Form B `DaemonServer` Operator tasks share ONE `UnifiedDomainArbiter` and
//! ONE `runtime_instance`:
//! 1. Holding `local:primary` via `DeviceIpcClient` rejects Form B Operator tasks
//!    targeting BOTH `local:desktop` (`[Local]`) AND `uu-device:5900566`
//!    (atomically `[Remote("uu-device:5900566"), Local]`) with ZERO leaked remote locks,
//!    while independent `phone:DEMO_PHONE_01` write AND `PassiveRead` on `Local` succeed.
//! 2. Reversed direction: when a Form B Operator task holds `Local` write authority,
//!    `DeviceIpcClient::claim(["local:primary"])` is immediately rejected with `DomainConflict`.
//! 3. Calling `DeviceIpcClient::takeover("local:primary", Human, ManualLock)` or
//!    `emergency_stop` immediately bumps epoch and triggers `install_domain_revocation_hook()`,
//!    cancelling the in-flight Form B Operator task without waiting for slow model exit.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use divekit_contract::{
    ClientIdentity, CoexistencePolicy, CoreIpcRequest, CoreIpcResponse, DesktopDirect,
    DomainAccess, DomainReservation, InputDomain, PhysicalDomainKey,
};
use divekit_devices::{
    ActorOrigin, ControlKind, ControlPolicy, DEVICE_IPC_PROTOCOL_VERSION, DeviceError,
    DeviceIpcClient, DeviceIpcServer, device_endpoint_for_main,
};
use kiki_dive_runtime::config::AppConfig;
use kiki_dive_runtime::daemon::{
    CoreLocalIpcClient, DaemonIpc as _, DeviceIpcAdvertisedInfo, IpcRequest, IpcResponse, JobRef,
    LocalIpcClient, OperatorBlocker, OperatorEngine, OperatorPreparedRun, OperatorReceipt,
    OperatorRunContext, OperatorRunner, OperatorStartError, OperatorStatus, OperatorSteerCommand,
    OperatorSteerError, OperatorSteerSink, OperatorTaskContract, SteerDelivery, TargetBinding,
    spawn_ipc_server,
};
use divekit_desktop::desktop::FakeDesktop;
use kiki_dive_runtime::overlay::{HudOptions, NoopOverlay};
use futures::future::BoxFuture;
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_device_runtime};
use tokio::sync::Notify;
use uuid::Uuid;

fn unique_pipe(label: &str) -> PathBuf {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\kikidive-wave0-{label}-{}-{id}",
            std::process::id()
        ))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!(
            "kikidive-wave0-{label}-{}-{id}.sock",
            std::process::id()
        ))
    }
}

struct NoopSteer;

impl OperatorSteerSink for NoopSteer {
    fn steer(
        &self,
        _cmd: OperatorSteerCommand,
    ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
        Box::pin(async { Ok(SteerDelivery::Queued) })
    }
}

struct GatedOperatorRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl OperatorRunner for GatedOperatorRunner {
    fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let target_label = ctx
            .contract
            .effective_target_or_default()
            .unwrap_or("local:desktop")
            .to_owned();
        Ok(OperatorPreparedRun {
            engine: OperatorEngine::Byok,
            binding: None,
            steer_sink: Arc::new(NoopSteer),
            effective_timeout_ms: Some(15_000),
            run: Box::pin(async move {
                started.notify_waiters();
                let status = tokio::select! {
                    _ = ctx.cancel.cancelled() => OperatorStatus::Cancelled,
                    _ = release.notified() => OperatorStatus::Completed,
                };
                let completed = status == OperatorStatus::Completed;
                OperatorReceipt {
                    schema_version: ctx.contract.schema_version,
                    task_id: ctx.task_id.0,
                    session_id: None,
                    engine: OperatorEngine::Byok,
                    status,
                    completed,
                    verified: completed,
                    rev: 0,
                    targets: vec![TargetBinding {
                        tile: None,
                        target: target_label,
                    }],
                    binding: None,
                    summary: "wave0-gated".into(),
                    verification_evidence: Vec::new(),
                    action_deliveries: Vec::new(),
                    has_unknown_delivery: false,
                    blocker: (!completed).then(|| OperatorBlocker {
                        code: "cancelled".into(),
                        detail: "revoked by shared domain arbiter".into(),
                        next_step: "retry".into(),
                        screenshot_path: None,
                    }),
                    side_finds: Vec::new(),
                    actions_planned: 0,
                    actions_executed: 0,
                    cost_micro_usd: None,
                    elapsed_ms: 1,
                    artifacts: Vec::new(),
                    warnings: Vec::new(),
                }
            }),
        })
    }
}

fn contract_for_target(target: &str) -> OperatorTaskContract {
    serde_json::from_value(serde_json::json!({
        "schema_version": 2,
        "goal": format!("test shared authority on {target}"),
        "mode": "execute",
        "target": target,
        "allowed_side_effects": ["click"],
        "acceptance_criteria": [
            { "id": "c1", "description": "shared authority check" }
        ]
    }))
    .expect("valid operator contract")
}

fn operator_lease_request(id: Uuid, pid: u32) -> CoreIpcRequest {
    CoreIpcRequest::AcquireLease {
        holder: ClientIdentity::new(format!("operator:{id}"), divekit_contract::GrantOwner::Cli, Some(pid)),
        domain: InputDomain::local_desktop(),
        ttl_ms: Some(10_000),
    }
}

#[tokio::test]
#[ignore = "separate IPC peer for operator lease identity check"]
async fn foreign_operator_peer() {
    let client = CoreLocalIpcClient::new(PathBuf::from(std::env::var_os("OP_TEST_PIPE").unwrap()));
    let task = std::env::var("OP_TEST_TASK").unwrap().parse().unwrap();
    let pid = std::env::var("OP_TEST_PID").unwrap().parse().unwrap();
    let response = client.request(operator_lease_request(task, pid)).await.unwrap();
    assert!(matches!(response, CoreIpcResponse::Busy { .. }), "{response:?}");
    println!("foreign peer denied");
}

#[tokio::test]
async fn shared_arbiter_cross_boundary_conflicts_and_revocation_hook() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("deskdive.toml");
    std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").expect("write cfg");

    let app = AppConfig::default();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fake_desktop = Arc::new(FakeDesktop::new());

    let (server, device_runtime) = launch_resident_daemon_with_device_runtime(
        app,
        HudOptions::default(),
        Some(dir.path().to_path_buf()),
        cfg_path,
        true,
        false,
        Backends {
            desktop: Some(fake_desktop.clone()),
            overlay: Some(Arc::new(NoopOverlay::default())),
            audio: None,
            operator_runner: Some(Arc::new(GatedOperatorRunner {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            })),
        },
    )
    .await
    .expect("launch Form B daemon with shared device_runtime");

    let main_endpoint = unique_pipe("main");
    let device_endpoint = device_endpoint_for_main(&main_endpoint);

    let cancel = server.cancellation_token();
    let device_server = DeviceIpcServer::new(
        device_endpoint.clone(),
        Arc::clone(&device_runtime),
        cancel.clone(),
    );
    let host_token = device_server.host_control_token().to_owned();
    server.set_device_ipc_info(DeviceIpcAdvertisedInfo {
        owner_mode: Default::default(),
        endpoint: device_endpoint.display().to_string(),
        protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
        capabilities: device_server.capabilities().to_vec(),
        runtime_instance_id: device_runtime.runtime_instance().to_string(),
    });
    let device_task = device_server.spawn().expect("spawn device sub-endpoint");
    let main_task = spawn_ipc_server(main_endpoint.clone(), server.clone())
        .expect("spawn main Form B ipc");

    let main_client = LocalIpcClient::new(main_endpoint.clone());
    let core_client = CoreLocalIpcClient::new(main_endpoint.clone());
    let dev_client = DeviceIpcClient::new(device_endpoint.clone());
    let trusted_dev_client =
        DeviceIpcClient::new(device_endpoint.clone()).with_host_token(host_token);

    // 0. Verify Form B DaemonStatus advertises the exact sub-endpoint & shared runtime_instance!
    let status = match main_client
        .request(IpcRequest::Status)
        .await
        .expect("main status")
    {
        IpcResponse::Status(s) => s,
        other => panic!("expected Status, got {other:?}"),
    };
    assert_eq!(
        status.device_ipc_endpoint.as_deref(),
        Some(device_endpoint.to_string_lossy().as_ref())
    );
    assert_eq!(
        status.device_protocol_version,
        Some(DEVICE_IPC_PROTOCOL_VERSION)
    );
    let ack = dev_client
        .handshake("wave0-shared-test", vec!["arbiter.physical_domains.v1".into()])
        .await
        .expect("device handshake");
    assert_eq!(
        status.runtime_instance_id.as_deref(),
        Some(ack.runtime_instance.to_string().as_str())
    );

    // 1. DeviceIpcClient acquires `local:primary` write lease.
    let dev_lease = dev_client
        .claim(vec!["local:primary".into()], "dive-writer", false)
        .await
        .expect("device claim local:primary");

    // 1.0 (F01): Core `AcquireLease(local:desktop)` AND mutating `DesktopDirect` MUST ALSO be
    //     rejected as Busy on the SAME shared arbiter (closes the Core IPC bypass!).
    let mcp_holder = ClientIdentity::new(
        "core-mcp-holder",
        divekit_contract::GrantOwner::Mcp,
        Some(std::process::id()),
    );
    let core_acq = core_client
        .request(CoreIpcRequest::AcquireLease {
            holder: mcp_holder.clone(),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .await
        .expect("core acquire ipc ok");
    assert!(
        matches!(core_acq, CoreIpcResponse::Busy { .. }),
        "F01: Core AcquireLease MUST return Busy while Device holds local:primary, got {core_acq:?}"
    );
    let direct_mut = core_client
        .request(CoreIpcRequest::DesktopDirect {
            lease: None,
            envelope: None,
            request: DesktopDirect::FocusWindow {
                window: "0x1234".into(),
            },
        })
        .await
        .expect("core desktop_direct ipc ok");
    assert!(
        matches!(direct_mut, CoreIpcResponse::Busy { .. }),
        "F01: mutating DesktopDirect MUST return Busy while Device holds local:primary, got {direct_mut:?}"
    );

    // 1a. Form B Operator targeting `local:desktop` is REJECTED (shared Local write lock).
    let op_local = main_client
        .request(IpcRequest::OperatorStart {
            contract: contract_for_target("local:desktop"),
            task_id: JobRef(Uuid::new_v4()),
        })
        .await
        .expect("ipc transport ok");
    match op_local {
        IpcResponse::Error { code, .. } => {
            assert_eq!(
                code, "resource_busy",
                "Local conflict must return resource_busy"
            );
        }
        other => panic!("expected resource_busy error for local:desktop, got {other:?}"),
    }

    // 1b. Form B Operator targeting `uu-device:5900566` (atomically `[Remote, Local]`)
    //     is ALSO REJECTED AND leaves `Remote("uu-device:5900566")` completely FREE!
    let op_uu = main_client
        .request(IpcRequest::OperatorStart {
            contract: contract_for_target("uu-device:5900566"),
            task_id: JobRef(Uuid::new_v4()),
        })
        .await
        .expect("ipc transport ok");
    match op_uu {
        IpcResponse::Error { code, .. } => {
            assert_eq!(
                code, "resource_busy",
                "UU Win32 foreground target MUST fail specifically with resource_busy"
            );
        }
        other => panic!(
            "UU Win32 foreground target MUST fail when Local write lock is held: {other:?}"
        ),
    }
    let remote_only_check = server
        .domain_arbiter()
        .try_acquire(
            "probe-remote-free",
            &[DomainReservation {
                key: PhysicalDomainKey::Remote("uu-device:5900566".into()),
                access: DomainAccess::Write,
            }],
        )
        .expect("failed atomic UU reservation MUST NOT leak Remote lock");
    server.domain_arbiter().release(remote_only_check.grant_id);

    // 1c. Simultaneously, independent `phone:DEMO_PHONE_01` write AND `PassiveRead` on `Local` SUCCEED!
    let phone_lease = dev_client
        .claim(vec!["phone:DEMO_PHONE_01".into()], "phone-writer", false)
        .await
        .expect("independent phone domain must succeed while Local is held");
    dev_client.release_lease_for(&phone_lease).await.expect("release phone lease");

    // A bare lease number belongs only to the socket that received it. A new
    // exchange on the same DeviceIpcClient is still a different connection.
    {
        use divekit_devices::{DeviceIpcRequest, DeviceIpcResponse, DeviceIpcWireRequest};
        use divekit_local_ipc::{MAX_REQUEST, MAX_RESPONSE, connect, receive_msgpack, send_msgpack};
        let mut issuing = connect(&device_endpoint).await.unwrap();
        let wire = |request| DeviceIpcWireRequest {
            protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
            request,
            host_token: None,
            runtime_instance: None,
        };
        let request = wire(DeviceIpcRequest::Claim {
            target_keys: vec!["phone:DEMO_PHONE_01".into()],
            owner_id: "socket-writer".into(),
            override_soft_takeover: false,
            use_domain_policy: true,
        });
        send_msgpack(&mut issuing, &request, MAX_REQUEST).await.unwrap();
        let DeviceIpcResponse::Lease(lease) = receive_msgpack(&mut issuing, MAX_RESPONSE).await.unwrap() else {
            panic!("phone lease not issued after full receipt release");
        };
        assert!(matches!(
            dev_client.release_lease(lease.lease_id).await,
            Err(DeviceError::NotPermitted { .. })
        ));
        let domain = PhysicalDomainKey::Phone("DEMO_PHONE_01".into());
        assert!(server.domain_arbiter().has_active_write(&domain));
        let release = wire(DeviceIpcRequest::ReleaseLease {
            lease_id: lease.lease_id,
            runtime_instance: None,
            owner_id: None,
        });
        send_msgpack(&mut issuing, &release, MAX_REQUEST).await.unwrap();
        assert!(matches!(
            receive_msgpack(&mut issuing, MAX_RESPONSE).await.unwrap(),
            DeviceIpcResponse::LeaseReleased
        ));
        assert!(!server.domain_arbiter().has_active_write(&domain));
    }

    let passive = server
        .domain_arbiter()
        .try_acquire(
            "passive-observer",
            &[DomainReservation {
                key: PhysicalDomainKey::Local,
                access: DomainAccess::PassiveRead,
            }],
        )
        .expect("PassiveRead on Local MUST succeed while Write is held");
    server.domain_arbiter().release(passive.grant_id);

    // Release DeviceIpcClient's Local lease -> verify Core AcquireLease succeeds AND blocks Device!
    dev_client
        .release_lease_for(&dev_lease)
        .await
        .expect("release dev local lease");

    let core_lease = match core_client
        .request(CoreIpcRequest::AcquireLease {
            holder: mcp_holder.clone(),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .await
        .expect("core acquire after release")
    {
        CoreIpcResponse::LeaseGranted(lease) => lease,
        other => panic!("expected Core LeaseGranted after device released, got {other:?}"),
    };
    let dev_blocked_by_core = dev_client
        .claim(vec!["local:primary".into()], "dive-while-core-holds", false)
        .await;
    assert!(
        matches!(dev_blocked_by_core, Err(DeviceError::ResourceBusy { .. })),
        "F01: Device claim MUST fail with ResourceBusy while Core holds local:desktop: {dev_blocked_by_core:?}"
    );
    let core_rel = core_client
        .request(CoreIpcRequest::ReleaseLease {
            lease_id: core_lease.lease_id,
            holder: mcp_holder,
        })
        .await
        .expect("core release");
    assert!(matches!(core_rel, CoreIpcResponse::LeaseReleased));

    // F03: Bidirectional coexistence policy sync between Core and Device!
    let updated_coex = CoexistencePolicy {
        auto_yield: true,
        deadband_px: 87,
        ..CoexistencePolicy::default()
    };
    let coex_resp = core_client
        .request(CoreIpcRequest::UpdateCoexistence(updated_coex.clone()))
        .await
        .expect("core update coexistence");
    assert!(matches!(coex_resp, CoreIpcResponse::Accepted));
    let dev_policy_after_core = device_runtime
        .arbiter()
        .control_state(&PhysicalDomainKey::Local)
        .policy;
    assert!(dev_policy_after_core.auto_yield);
    assert_eq!(dev_policy_after_core.deadband_px, 87);

    // Reverse direction: Device `set_control_policy` syncs back into Core!
    dev_client
        .set_control_policy(
            "local:primary",
            ControlPolicy {
                auto_yield: false,
                deadband_px: 99,
                last_actor_wins: false,
            },
        )
        .await
        .expect("device set_control_policy");
    match core_client.request(CoreIpcRequest::Status).await.expect("core status") {
        CoreIpcResponse::Status { coexistence, .. } => {
            assert!(!coexistence.auto_yield);
            assert_eq!(coexistence.deadband_px, 99);
        }
        other => panic!("expected Core Status, got {other:?}"),
    }

    // 2. Reversed direction: Form B Operator acquires Local write authority;
    //    DeviceIpcClient::claim(["local:primary"]) is immediately rejected!
    let pid = std::process::id();
    let op_task_id = JobRef(Uuid::new_v4());
    // A matching owner string on a device-side grant is not an active Operator job.
    let impostor = server.domain_arbiter().try_acquire(
        &format!("operator:{}", op_task_id.0),
        &[DomainReservation::write(PhysicalDomainKey::Local)],
    ).unwrap();
    let denied = core_client.request(operator_lease_request(op_task_id.0, pid)).await.unwrap();
    assert!(matches!(denied, CoreIpcResponse::Busy { .. }), "{denied:?}");
    server.domain_arbiter().release(impostor.grant_id);
    let started_notified = started.notified();
    match main_client
        .request(IpcRequest::OperatorStart {
            contract: contract_for_target("local:desktop"),
            task_id: op_task_id,
        })
        .await
        .expect("operator start")
    {
        IpcResponse::OperatorTask(view) => assert_eq!(view.task_id, op_task_id.0),
        other => panic!("expected OperatorTask, got {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(2), started_notified)
        .await
        .expect("operator task enters running state");

    let dev_claim_err = dev_client
        .claim(vec!["local:primary".into()], "dive-second-writer", false)
        .await;
    assert!(
        matches!(dev_claim_err, Err(DeviceError::ResourceBusy { .. })),
        "DeviceIpcClient MUST fail with ResourceBusy while Form B Operator holds Local: {dev_claim_err:?}"
    );

    // The nested E1 writer may borrow only its own active grant, over a verified local peer.
    let denied = server.core_request(operator_lease_request(op_task_id.0, pid)).await;
    assert!(matches!(denied, CoreIpcResponse::Busy { .. }), "a claimed PID without a verified peer is insufficient");
    let mut peer = tokio::process::Command::new(std::env::current_exe().unwrap());
    #[cfg(windows)]
    peer.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        peer.args(["--exact", "foreign_operator_peer", "--ignored", "--nocapture"])
            .env("OP_TEST_PIPE", &main_endpoint)
            .env("OP_TEST_TASK", op_task_id.0.to_string())
            .env("OP_TEST_PID", pid.to_string())
            .kill_on_drop(true)
            .output(),
    ).await.unwrap().unwrap();
    assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("foreign peer denied"), "{result:?}");
    for req in [
        operator_lease_request(Uuid::new_v4(), pid),
        CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new(format!("operator:{}", op_task_id.0), divekit_contract::GrantOwner::Cli, Some(pid)),
            domain: InputDomain::new("uu-device:123"), // Missing the Remote half of this compound write.
            ttl_ms: None,
        },
        CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("cli", divekit_contract::GrantOwner::Cli, Some(pid)),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        },
    ] {
        let response = core_client.request(req).await.unwrap();
        assert!(matches!(response, CoreIpcResponse::Busy { .. }), "{response:?}");
    }
    let borrow = async |task_id: JobRef| {
        match core_client.request(operator_lease_request(task_id.0, pid)).await.unwrap() {
            CoreIpcResponse::LeaseGranted(lease) => lease,
            other => panic!("operator could not borrow its own Local grant: {other:?}"),
        }
    };
    let prepare_submit = |lease| async {
        let e1 = kiki_dive_cli::e1_client::E1Client::new(main_endpoint.clone());
        let obs = e1.observe(divekit_contract::CaptureRequest::default()).await.unwrap();
        let session = e1.status_full().await.unwrap().session;
        CoreIpcRequest::Submit {
            lease,
            envelope: divekit_contract::Envelope {
                session_id: session.session_id,
                generation_id: session.generation_id,
                seq: session.next_seq,
                command_id: Uuid::new_v4().to_string(),
                observation_id: Some(obs.observation_id),
                scene_revision: session.scene_revision,
            },
            action: divekit_contract::CoreAction::Text("nested".into()),
        }
    };
    let lease = borrow(op_task_id).await;
    let result = core_client.request(prepare_submit(lease.clone()).await).await.unwrap();
    assert!(matches!(result, CoreIpcResponse::Submitted { .. }), "{result:?}");
    assert!(matches!(fake_desktop.recorded().as_slice(), [divekit_desktop::desktop::Primitive::Text(s)] if s == "nested"));
    assert!(matches!(core_client.request(CoreIpcRequest::ReleaseLease {
        lease_id: lease.lease_id,
        holder: lease.holder,
    }).await.unwrap(), CoreIpcResponse::LeaseReleased));
    assert!(server.domain_arbiter().has_active_write(&PhysicalDomainKey::Local));
    let pending = prepare_submit(borrow(op_task_id).await).await;

    // 3. F03: Untrusted IPC client without host_control_token CANNOT trigger Human takeover;
    //    trusted host client CAN, immediately firing `install_domain_revocation_hook()` and
    //    cancelling the running Form B Operator!
    let untrusted_tk = dev_client
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "spoof-panel",
            Some("untrusted".into()),
        )
        .await;
    assert!(
        matches!(untrusted_tk, Err(DeviceError::NotPermitted { .. })),
        "F03: untrusted IPC client MUST NOT invoke Human takeover: {untrusted_tk:?}"
    );
    let tk = trusted_dev_client
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-panel",
            Some("user_takeover_cancels_operator".into()),
        )
        .await
        .expect("trusted human takeover");
    assert!(tk.revoked_epoch >= 1);
    let result = core_client.request(pending).await.unwrap();
    assert!(matches!(result, CoreIpcResponse::Error { code: divekit_contract::IpcErrorCode::LeaseInvalid, .. }), "{result:?}");
    assert_eq!(fake_desktop.recorded().len(), 1, "revoked Submit must not execute");

    // Poll Form B OperatorWatch until Cancelled (must happen quickly, well before 15s timeout!).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let st = main_client
            .request(IpcRequest::OperatorWatch {
                task_id: op_task_id,
                after_seq: 0,
                limit: None,
            })
            .await
            .expect("operator watch");
        if let IpcResponse::OperatorTask(view) = &st {
            if view
                .receipt
                .as_ref()
                .is_some_and(|r| r.status == OperatorStatus::Cancelled)
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Form B Operator task was not cancelled by shared arbiter revocation hook; last status={st:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    trusted_dev_client.release_takeover(
        "local:primary", ActorOrigin::Human, Some("human-panel".into()), None,
    ).await.unwrap();
    let task_id = JobRef(Uuid::new_v4());
    let response = main_client.request(IpcRequest::OperatorStart {
        contract: contract_for_target("local:desktop"), task_id,
    }).await.unwrap();
    assert!(matches!(response, IpcResponse::OperatorTask(_)), "{response:?}");
    let pending = prepare_submit(borrow(task_id).await).await;
    device_runtime.arbiter().engage_emergency_stop("test hotkey".into());
    let result = core_client.request(pending).await.unwrap();
    assert!(matches!(result, CoreIpcResponse::Error { code: divekit_contract::IpcErrorCode::LeaseInvalid, .. }), "{result:?}");
    assert_eq!(fake_desktop.recorded().len(), 1, "E-stop must revoke borrowed lease");

    // Clean shutdown.
    cancel.cancel();
    let _ = device_task.await;
    let _ = main_task.await;
}

#[tokio::test]
async fn r2_f01_f03_core_lease_release_holder_check_ttl_expiry_step_confirm_and_auto_yield() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("deskdive.toml");
    std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").expect("write cfg");

    // Configure auto_yield=true with small deadband_px=12 so physical mouse motion during
    // active divekit-devices write genuinely triggers host Paused + device revocation!
    let app = AppConfig::from_toml_str(
        "version = 1\nlocal_only = true\n\n[control.coexistence]\nauto_yield = true\ndeadband_px = 12\n",
    )
    .expect("parse auto_yield config");

    let fake_desktop = Arc::new(FakeDesktop::new());
    let (server, device_runtime) = launch_resident_daemon_with_device_runtime(
        app,
        HudOptions::default(),
        Some(dir.path().to_path_buf()),
        cfg_path,
        true,
        false,
        Backends {
            desktop: Some(Arc::clone(&fake_desktop) as _),
            overlay: Some(Arc::new(NoopOverlay::default())),
            audio: None,
            operator_runner: None,
        },
    )
    .await
    .expect("launch daemon");

    let main_endpoint = unique_pipe("r2-f01-f03-main");
    let device_endpoint = device_endpoint_for_main(&main_endpoint);
    let cancel = server.cancellation_token();
    let device_server = DeviceIpcServer::new(
        device_endpoint.clone(),
        Arc::clone(&device_runtime),
        cancel.clone(),
    );
    let device_task = device_server.spawn().expect("spawn device ipc");
    let main_task = spawn_ipc_server(main_endpoint.clone(), server.clone())
        .expect("spawn main ipc");

    let main_client = LocalIpcClient::new(main_endpoint.clone());
    let core_client = CoreLocalIpcClient::new(main_endpoint.clone());
    let dev_client = DeviceIpcClient::new(device_endpoint.clone());

    // 1. F01: Core AcquireLease with short 250ms TTL blocks device_runtime claim.
    let holder_a = ClientIdentity::new(
        "holder-A",
        divekit_contract::GrantOwner::Mcp,
        Some(std::process::id()),
    );
    let holder_b = ClientIdentity::new(
        "holder-B",
        divekit_contract::GrantOwner::Mcp,
        Some(std::process::id()),
    );
    let acq = core_client
        .request(CoreIpcRequest::AcquireLease {
            holder: holder_a.clone(),
            domain: InputDomain::local_desktop(),
            ttl_ms: Some(250),
        })
        .await
        .expect("core acquire");
    let lease_id = match acq {
        CoreIpcResponse::LeaseGranted(lease) => lease.lease_id,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        dev_client.claim(vec!["local:primary".into()], "dev-1", false).await,
        Err(DeviceError::ResourceBusy { .. })
    ));

    // 2. F01: Core ReleaseLease by WRONG holder_b MUST fail AND MUST NOT
    //    release the shared arbiter guard!
    let wrong_rel = core_client
        .request(CoreIpcRequest::ReleaseLease {
            holder: holder_b,
            lease_id,
        })
        .await
        .expect("wrong release response");
    assert!(
        !matches!(wrong_rel, CoreIpcResponse::LeaseReleased),
        "wrong holder must not release lease: {wrong_rel:?}"
    );
    assert!(
        matches!(
            dev_client.claim(vec!["local:primary".into()], "dev-still-blocked", false).await,
            Err(DeviceError::ResourceBusy { .. })
        ),
        "F01: wrong-holder Core ReleaseLease MUST NOT drop shared arbiter guard!"
    );

    // 3. F01: Wait for Core lease TTL expiry -> on_lease_ended hook drops shared guard ->
    //    device_runtime can immediately claim Local again!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let dev_lease = loop {
        match dev_client
            .claim(vec!["local:primary".into()], "dev-after-ttl", false)
            .await
        {
            Ok(l) => break l,
            Err(DeviceError::ResourceBusy { .. }) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            Err(other) => panic!("F01: Core TTL expiry did not free shared guard: {other:?}"),
        }
    };

    // 4. F03: While divekit-devices holds an active Local write lease and auto_yield=true,
    //    injecting real physical mouse movement exceeding deadband_px (12px) MUST trigger
    //    host Paused AND engage host_session_paused soft lock (bumping Local epoch)!
    let epoch_before = dev_lease.epoch;
    fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Motion { dx: 40.0, dy: 0.0 });
    let yield_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let cs = device_runtime
            .arbiter()
            .control_state(&PhysicalDomainKey::Local);
        if cs.epoch > epoch_before && cs.holder == divekit_devices::ControlHolder::Human {
            assert_eq!(cs.owner_id.as_deref(), Some("host_session_paused"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < yield_deadline,
            "F03: physical mouse motion during active device write with auto_yield=true did not trigger host yield; state={cs:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Symmetrically Resume on host -> clears host_session_paused so device can claim again!
    assert!(matches!(
        main_client.request(IpcRequest::Resume).await.unwrap(),
        IpcResponse::Accepted
    ));
    let lease_after_resume = dev_client
        .claim(vec!["local:primary".into()], "dev-after-yield-resume", false)
        .await
        .expect("Resume after auto_yield must unlock Local");
    dev_client
        .release_lease_for(&lease_after_resume)
        .await
        .unwrap();

    cancel.cancel();
    let _ = device_task.await;
    let _ = main_task.await;

    // 5. F01: StepConfirm mode MUST NOT advertise local:primary `"input"` as directly usable.
    let dir_sc = tempfile::tempdir().expect("tempdir sc");
    let cfg_sc = dir_sc.path().join("deskdive.toml");
    let sc_toml = "version = 1\nlocal_only = true\n\n[control]\nexecution_mode = \"step_confirm\"\n";
    std::fs::write(&cfg_sc, sc_toml).unwrap();
    let app_sc = AppConfig::from_toml_str(sc_toml).expect("parse step_confirm config");
    let (server_sc, rt_sc) = launch_resident_daemon_with_device_runtime(
        app_sc,
        HudOptions::default(),
        Some(dir_sc.path().to_path_buf()),
        cfg_sc,
        true,
        false,
        Backends {
            desktop: Some(Arc::new(FakeDesktop::new())),
            overlay: Some(Arc::new(NoopOverlay::default())),
            audio: None,
            operator_runner: None,
        },
    )
    .await
    .expect("launch step_confirm");
    let snap_sc = rt_sc.snapshot(&divekit_devices::CatalogScope::default());
    let primary_sc = snap_sc
        .records
        .iter()
        .find(|r| r.key == "local:primary")
        .expect("local:primary");
    assert!(
        !primary_sc.caps.usable.iter().any(|c| c == "input"),
        "F01: StepConfirm must not advertise direct input usable: {:?}",
        primary_sc.caps
    );
    assert_eq!(
        primary_sc.caps.blocked_by.get("input").map(String::as_str),
        Some("step_confirm_requires_approval")
    );
    server_sc.cancellation_token().cancel();
}

#[tokio::test]
async fn r2_delta_f03_f01_estop_single_local_epoch_alt_t_manual_lock_pause_and_live_status_caps() {
    // Part A: hot-reload capabilities and distinguish local hand-back from global estop clear.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("deskdive.toml");
        std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").expect("write cfg");

        let app = AppConfig::default();
        let fake_desktop = Arc::new(FakeDesktop::new());
        let (server, device_runtime) = launch_resident_daemon_with_device_runtime(
            app,
            HudOptions::default(),
            Some(dir.path().to_path_buf()),
            cfg_path.clone(),
            true,
            false,
            Backends {
                desktop: Some(Arc::clone(&fake_desktop) as _),
                overlay: Some(Arc::new(NoopOverlay::default())),
                audio: None,
                operator_runner: None,
            },
        )
        .await
        .expect("launch daemon");

        let main_endpoint = unique_pipe("r2-delta-alt-t-main");
        let device_endpoint = device_endpoint_for_main(&main_endpoint);
        let cancel = server.cancellation_token();
        let device_server = DeviceIpcServer::new(
            device_endpoint.clone(),
            Arc::clone(&device_runtime),
            cancel.clone(),
        );
        server.set_device_ipc_info(DeviceIpcAdvertisedInfo {
            owner_mode: Default::default(),
            endpoint: device_endpoint.display().to_string(),
            protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
            capabilities: device_server.capabilities(),
            runtime_instance_id: device_runtime.runtime_instance().to_string(),
        });
        server.set_device_capabilities_provider(device_server.capabilities_provider());
        let device_task = device_server.spawn().expect("spawn device ipc");
        let main_task = spawn_ipc_server(main_endpoint.clone(), server.clone())
            .expect("spawn main ipc");

        let main_client = LocalIpcClient::new(main_endpoint.clone());
        let dev_client = DeviceIpcClient::new(device_endpoint.clone());

        // 1. Live DaemonStatus.device_capabilities advertises local.desktop.input.v1 in Standard,
        //    then IMMEDIATELY removes it after hot-reloading to StepConfirm (matching handshake)!
        let st_std = match main_client.request(IpcRequest::Status).await.unwrap() {
            IpcResponse::Status(s) => s,
            other => panic!("expected Status, got {other:?}"),
        };
        assert!(
            st_std.device_capabilities.iter().any(|c| c == "local.desktop.input.v1"),
            "Standard mode must advertise local.desktop.input.v1 on main Status: {:?}",
            st_std.device_capabilities
        );

        std::fs::write(
            &cfg_path,
            "version = 1\nlocal_only = true\n\n[control]\nexecution_mode = \"step_confirm\"\n",
        )
        .unwrap();
        let _ = main_client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .unwrap();

        let st_sc = match main_client.request(IpcRequest::Status).await.unwrap() {
            IpcResponse::Status(s) => s,
            other => panic!("expected Status, got {other:?}"),
        };
        let ack_sc = dev_client
            .handshake("r2-delta-caps", Vec::new())
            .await
            .unwrap();
        assert!(
            !st_sc.device_capabilities.iter().any(|c| c == "local.desktop.input.v1"),
            "F01: StepConfirm hot-reload MUST remove local.desktop.input.v1 from main DaemonStatus: {:?}",
            st_sc.device_capabilities
        );
        assert!(
            st_sc.device_capabilities.iter().any(|c| c == "local.desktop.readonly.v1"),
            "F01: StepConfirm hot-reload MUST advertise local.desktop.readonly.v1: {:?}",
            st_sc.device_capabilities
        );
        assert_eq!(st_sc.device_capabilities, ack_sc.capabilities);

        // Restore Standard for Alt+T ManualLock test.
        std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").unwrap();
        let _ = main_client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .unwrap();

        // 2. Inject real default Alt+T takeover hotkey via FakeDesktop -> wait for Human/ManualLock.
        fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
            key: "Alt".into(),
            pressed: true,
        });
        fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
            key: "t".into(),
            pressed: true,
        });
        fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
            key: "t".into(),
            pressed: false,
        });
        fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
            key: "Alt".into(),
            pressed: false,
        });

        let lock_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let cs = device_runtime
                .arbiter()
                .control_state(&PhysicalDomainKey::Local);
            if cs.holder == divekit_devices::ControlHolder::Human
                && cs.kind == ControlKind::ManualLock
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < lock_deadline,
                "Alt+T did not produce Human/ManualLock: {cs:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A routine pause cannot downgrade the manual lock to an overridable soft pause.
        assert!(matches!(
            main_client.request(IpcRequest::Pause).await.unwrap(),
            IpcResponse::Accepted
        ));
        let local_control = || device_runtime.arbiter().control_state(&PhysicalDomainKey::Local);
        assert_eq!(local_control().kind, ControlKind::ManualLock);
        assert!(matches!(
            dev_client.claim(vec!["local:primary".into()], "before-resume", true).await,
            Err(DeviceError::HumanTakeoverActive { .. })
        ));
        assert!(matches!(
            main_client.request(IpcRequest::Resume).await.unwrap(),
            IpcResponse::Accepted
        ));
        assert_eq!(local_control().holder, divekit_devices::ControlHolder::Free);
        let resumed = dev_client.claim(vec!["local:primary".into()], "after-resume", false)
            .await.expect("explicit desktop Resume must release Alt+T");
        dev_client.release_lease_for(&resumed).await.unwrap();

        // With both locks present the same Resume releases only the local lock.
        kiki_dive_cli::resident_daemon::toggle_local_takeover_hotkey(&device_runtime).await.unwrap();
        let stop = kiki_dive_cli::resident_daemon::dispatch_physical_estop_hotkey(&device_runtime).await.unwrap();
        assert_eq!(local_control().kind, ControlKind::ManualLock);
        assert!(stop.emergency_latched);
        assert!(matches!(
            main_client.request(IpcRequest::Resume).await.unwrap(),
            IpcResponse::Accepted
        ));
        assert_eq!(local_control().holder, divekit_devices::ControlHolder::Free);
        let snap = dev_client.snapshot(Default::default()).await.unwrap();
        assert!(snap.emergency_latched);
        assert_eq!(snap.emergency_epoch, stop.emergency_epoch);
        assert!(matches!(
            dev_client.claim(vec!["local:primary".into()], "still-stopped", true).await,
            Err(DeviceError::EmergencyStopLatched { .. })
        ));

        cancel.cancel();
        let _ = device_task.await;
        let _ = main_task.await;
    }

    // Part B: Single physical E-stop hotkey (double-Escape) increments BOTH
    // emergency_epoch AND Local epoch by EXACTLY +1 (never +2 from duplicate stop listener)!
    {
        let dir = tempfile::tempdir().expect("tempdir estop");
        let cfg_path = dir.path().join("deskdive.toml");
        std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").expect("write cfg");

        let app = AppConfig::default();
        let fake_desktop = Arc::new(FakeDesktop::new());
        let (server, device_runtime) = launch_resident_daemon_with_device_runtime(
            app,
            HudOptions::default(),
            Some(dir.path().to_path_buf()),
            cfg_path,
            true,
            false,
            Backends {
                desktop: Some(Arc::clone(&fake_desktop) as _),
                overlay: Some(Arc::new(NoopOverlay::default())),
                audio: None,
                operator_runner: None,
            },
        )
        .await
        .expect("launch estop daemon");

        let em_before = device_runtime.arbiter().emergency_epoch();
        let local_before = device_runtime
            .arbiter()
            .control_state(&PhysicalDomainKey::Local)
            .epoch;

        // Inject real double-Escape physical E-stop chord.
        for _ in 0..2 {
            fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
                key: "Escape".into(),
                pressed: true,
            });
            fake_desktop.inject_physical(divekit_desktop::desktop::InputKind::Key {
                key: "Escape".into(),
                pressed: false,
            });
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if divekit_contract::DomainArbiter::is_emergency_latched(device_runtime.arbiter().as_ref()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "double-Escape did not latch emergency_stop"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Wait briefly to catch any delayed duplicate revocation from browser_stop_hub.
        tokio::time::sleep(Duration::from_millis(150)).await;

        let em_after = device_runtime.arbiter().emergency_epoch();
        let local_after = device_runtime
            .arbiter()
            .control_state(&PhysicalDomainKey::Local)
            .epoch;
        assert_eq!(
            em_after,
            em_before + 1,
            "F03: single E-stop hotkey must increment emergency_epoch by exactly 1"
        );
        assert_eq!(
            local_after,
            local_before + 1,
            "F03: single E-stop hotkey must increment Local epoch by exactly 1 (no duplicate host_stop_or_shutdown revocation; before={local_before}, after={local_after})"
        );

        server.cancellation_token().cancel();
    }
}


