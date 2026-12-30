//! Isolated bounded end-to-end verification of the REAL built `kikidive` binary.
//!
//! Spawns `kikidive --ipc-endpoint <pipe> daemon run --headless` in a strictly
//! isolated temp root (`KIKIDIVE_HOME`, `RUSTCUA_CONFIG_DIR`, `DESKDIVE_HOME`,
//! `RUSTCUA_LOCK_DIR`) with `CREATE_NO_WINDOW` on Windows (zero GUI windows,
//! zero black console flash, zero audio, zero input):
//! - Case 1: Cold empty first-run (no `deskdive.toml` yet) + normal `Shutdown`/`Stop` never
//!   persist `emergency_latched` + symmetric `Pause` <-> `Resume` (F03).
//! - Case 2: Cold start in `dry_run` mode -> verifies `usable` omits `"input"` (`dry_run_mode`),
//!   and hot-reloading to `standard` while external OS `DesktopClaim` holds the lock fails
//!   atomically WITHOUT splitting `divekit-devices` into writable mode; after releasing the OS lock,
//!   `ControlApplyConfig` transitions cleanly to `standard` (F01).
//! - Case 3: Cold start with aliased `[targets.devices.workstation]` + `resource_id = "pve:campus:103"`:
//!   loads -> hot-edit `label` + `ControlApplyConfig` -> live L0 snapshot reflects new label ->
//!   `Forget("pve:campus:103")` deletes table from disk -> clean restart proves it does NOT resurrect (F09).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use divekit_devices::{
    CatalogScope, DEVICE_IPC_PROTOCOL_VERSION, DeviceError, DeviceIpcClient, FrameEncoding,
    LifecycleOp, LifecycleRequest, LifecycleStatus, ObserveOptions,
};
use kiki_dive_runtime::daemon::{DaemonIpc as _, IpcRequest, IpcResponse, LocalIpcClient};
use uuid::Uuid;

struct ProcessGuard {
    child: Child,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unique_pipe(label: &str) -> PathBuf {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\kikidive-wave0-e2e-{label}-{}-{id}",
            std::process::id()
        ))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!(
            "kikidive-wave0-e2e-{label}-{}-{id}.sock",
            std::process::id()
        ))
    }
}

fn spawn_isolated_daemon(
    home: &Path,
    lock_dir: &Path,
    config_path: Option<&Path>,
    endpoint: &Path,
) -> ProcessGuard {
    let bin = env!("CARGO_BIN_EXE_kikidive");
    let mut cmd = Command::new(bin);
    // F11: Isolate ALL real config/state/lock roots so tests NEVER touch user's real `.kikidive`.
    cmd.env("KIKIDIVE_HOME", home)
        .env("RUSTCUA_CONFIG_DIR", home)
        .env("DESKDIVE_HOME", home)
        .env("RUSTCUA_LOCK_DIR", lock_dir);
    if let Some(cfg) = config_path {
        cmd.args(["--config", cfg.to_str().expect("utf8 cfg")]);
    }
    cmd.args([
        "--ipc-endpoint",
        endpoint.to_str().expect("utf8 pipe"),
        "daemon",
        "run",
        "--headless",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd.spawn().expect("spawn built kikidive binary");
    ProcessGuard { child }
}

async fn wait_daemon_ready(
    label: &str,
    guard: &mut ProcessGuard,
    main_client: &LocalIpcClient,
) -> kiki_dive_runtime::daemon::DaemonStatus {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match main_client.request(IpcRequest::Status).await {
            Ok(IpcResponse::Status(s)) => return s,
            Ok(other) => panic!("unexpected status reply: {other:?}"),
            Err(err) if Instant::now() < deadline => {
                if let Ok(Some(exit)) = guard.child.try_wait() {
                    let mut stderr_buf = String::new();
                    if let Some(mut err_pipe) = guard.child.stderr.take() {
                        use std::io::Read as _;
                        let _ = err_pipe.read_to_string(&mut stderr_buf);
                    }
                    panic!(
                        "kikidive daemon ({label}) exited early with {exit} (last err: {err})\nstderr:\n{stderr_buf}"
                    );
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Err(err) => panic!("kikidive daemon ({label}) did not become ready: {err}"),
        }
    }
}

async fn shutdown_and_verify_exit(
    label: &str,
    guard: &mut ProcessGuard,
    main_client: &LocalIpcClient,
) {
    let _ = main_client.request(IpcRequest::Shutdown).await;
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        if let Some(es) = guard.child.try_wait().expect("try_wait daemon") {
            break Some(es);
        }
        if Instant::now() >= exit_deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let es = exit_status.expect("kikidive daemon must exit cleanly within 5s on Shutdown");
    assert!(
        es.success(),
        "kikidive daemon ({label}) must exit with status 0, got {es}"
    );
}

#[tokio::test]
async fn real_kikidive_headless_daemon_isolated_roots_dry_run_hot_reload_and_forget() {
    // 1. Cold empty first-run (no deskdive.toml) + F03 regression: normal Shutdown MUST NOT
    //    latch emergency_stop; cold restart on the same isolated home MUST still claim Local!
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let isolated_home = temp.path().join("home");
        let lock_dir = temp.path().join("locks");
        std::fs::create_dir_all(&isolated_home).unwrap();
        std::fs::create_dir_all(&lock_dir).unwrap();

        let endpoint = unique_pipe("cold-empty-1");
        let mut guard = spawn_isolated_daemon(&isolated_home, &lock_dir, None, &endpoint);
        let main_client = LocalIpcClient::new(endpoint.clone());
        let status = wait_daemon_ready("cold-empty-1", &mut guard, &main_client).await;

        let dev_endpoint_str = status
            .device_ipc_endpoint
            .as_deref()
            .expect("DaemonStatus must advertise device_ipc_endpoint");
        assert_eq!(status.device_protocol_version, Some(DEVICE_IPC_PROTOCOL_VERSION));
        assert!(status.device_capabilities.iter().any(|c| c == "screen.dive_screen_v2"));
        let expected_rt_id = status
            .runtime_instance_id
            .expect("DaemonStatus must advertise runtime_instance_id");

        let dev_client = DeviceIpcClient::new(PathBuf::from(dev_endpoint_str));
        let ack = dev_client
            .handshake("wave0-e2e", vec!["catalog.snapshot.l0".into()])
            .await
            .expect("device handshake");
        assert_eq!(ack.protocol_version, DEVICE_IPC_PROTOCOL_VERSION);
        assert_eq!(ack.runtime_instance.to_string(), expected_rt_id);

        // Cold empty first-run MUST start unlatched and able to claim Local.
        let snap0 = dev_client.snapshot(CatalogScope::default()).await.unwrap();
        assert!(!snap0.emergency_latched, "cold start must not be emergency_latched");
        let lease1 = dev_client
            .claim(vec!["local:primary".into()], "e2e-cold-1", false)
            .await
            .expect("cold start must allow claiming Local");
        // Cross-connection bare release_lease(lease_id) MUST be rejected with NotPermitted
        // while keeping the lease active; releasing with the full lease receipt succeeds.
        let bare_release = dev_client.release_lease(lease1.lease_id).await;
        assert!(
            matches!(bare_release, Err(DeviceError::NotPermitted { .. })),
            "bare cross-connection release_lease must return NotPermitted, got {bare_release:?}"
        );
        let blocked_claim = dev_client
            .claim(vec!["local:primary".into()], "e2e-other-while-held", false)
            .await;
        assert!(
            matches!(blocked_claim, Err(DeviceError::ResourceBusy { .. })),
            "lease1 must remain held after rejected bare release_lease, got {blocked_claim:?}"
        );
        dev_client
            .release_lease_for(&lease1)
            .await
            .expect("release lease1 with full lease receipt");

        // Version mismatch rejection on real daemon.
        let bad_ver = DeviceIpcClient::new(PathBuf::from(dev_endpoint_str))
            .with_protocol_version(999)
            .handshake("stale-client", Vec::new())
            .await;
        assert!(matches!(
            bad_ver,
            Err(DeviceError::ProtocolVersionMismatch {
                client_version: 999,
                server_version: 1
            })
        ));

        // Passive observe over sibling device IPC returns valid PNG with observation_id == 0.
        let passive = dev_client
            .observe(
                "local:primary",
                ObserveOptions {
                    passive: true,
                    encoding: FrameEncoding::Png,
                    max_size: Some((640, 360)),
                    ..ObserveOptions::default()
                },
            )
            .await
            .expect("passive observe on real kikidive daemon");
        assert!(passive.frame_ref.passive);
        assert_eq!(passive.frame_ref.observation_id, 0);
        assert_eq!(&passive.bytes[0..8], b"\x89PNG\r\n\x1a\n");

        shutdown_and_verify_exit("cold-empty-1", &mut guard, &main_client).await;

        // F03 CRITICAL REGRESSION: Restarting in the SAME home directory after normal
        // `Shutdown` MUST NOT have `emergency_latched = true` and MUST still allow claiming Local!
        let ep2 = unique_pipe("cold-empty-2");
        let mut guard2 = spawn_isolated_daemon(&isolated_home, &lock_dir, None, &ep2);
        let main2 = LocalIpcClient::new(ep2.clone());
        let st2 = wait_daemon_ready("cold-empty-2", &mut guard2, &main2).await;
        let dev2 = DeviceIpcClient::new(PathBuf::from(st2.device_ipc_endpoint.unwrap()));
        let snap2 = dev2.snapshot(CatalogScope::default()).await.unwrap();
        assert!(
            !snap2.emergency_latched,
            "F03: normal Shutdown MUST NOT persist emergency_latched=true across restart (epoch={})",
            snap2.emergency_epoch
        );
        let lease2 = dev2
            .claim(vec!["local:primary".into()], "e2e-cold-2", false)
            .await
            .expect("F03: second cold start after normal Shutdown MUST still claim Local");
        dev2.release_lease_for(&lease2).await.expect("release lease2");

        // F03: Core Pause -> Resume on real binary MUST symmetrically clear host_session_paused!
        assert!(matches!(
            main2.request(IpcRequest::Pause).await.unwrap(),
            IpcResponse::Accepted
        ));
        let claim_while_paused = dev2
            .claim(vec!["local:primary".into()], "e2e-while-paused", false)
            .await;
        assert!(
            matches!(claim_while_paused, Err(DeviceError::HumanTakeoverActive { .. })),
            "Pause must block ordinary device claim, got {claim_while_paused:?}"
        );
        assert!(matches!(
            main2.request(IpcRequest::Resume).await.unwrap(),
            IpcResponse::Accepted
        ));
        let lease_after_resume = dev2
            .claim(vec!["local:primary".into()], "e2e-after-resume", false)
            .await
            .expect("F03: Resume MUST symmetrically release host_session_paused lock");
        dev2.release_lease_for(&lease_after_resume).await.unwrap();

        // F03: Routine Core Stop MUST NOT persist emergency_latched=true either!
        assert!(matches!(
            main2.request(IpcRequest::Stop).await.unwrap(),
            IpcResponse::Accepted
        ));
        let snap_after_stop = dev2.snapshot(CatalogScope::default()).await.unwrap();
        assert!(
            !snap_after_stop.emergency_latched,
            "F03: routine Stop MUST NOT latch persistent emergency_stop"
        );
        shutdown_and_verify_exit("cold-empty-2", &mut guard2, &main2).await;
    }

    // 2. F01: DryRun mode on real binary MUST NOT advertise `"input"` as usable.
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let lock_dir = temp.path().join("locks");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let cfg_path = temp.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            "version = 1\nlocal_only = true\n\n[control]\nexecution_mode = \"dry_run\"\n",
        )
        .unwrap();

        let endpoint = unique_pipe("dry-run");
        let mut guard = spawn_isolated_daemon(temp.path(), &lock_dir, Some(&cfg_path), &endpoint);
        let main_client = LocalIpcClient::new(endpoint.clone());
        let status = wait_daemon_ready("dry-run", &mut guard, &main_client).await;
        let dev_client =
            DeviceIpcClient::new(PathBuf::from(status.device_ipc_endpoint.unwrap()));
        let snap = dev_client.snapshot(CatalogScope::default()).await.unwrap();
        let primary = snap
            .records
            .iter()
            .find(|r| r.key == "local:primary")
            .expect("local:primary exists");
        assert!(
            !primary.caps.usable.iter().any(|c| c == "input"),
            "F01: dry_run daemon MUST NOT mark input usable: {:?}",
            primary.caps
        );
        assert_eq!(
            primary.caps.blocked_by.get("input").map(String::as_str),
            Some("dry_run_mode")
        );

        // F01 ATOMIC HOT-RELOAD REGRESSION: Hold the OS DesktopClaim externally, change config
        // to `standard`, invoke `ControlApplyConfig`. Because OS claim fails, host stays in
        // `dry_run` AND `divekit-devices` MUST NOT flip to writable!
        let external_claim = kiki_dive_runtime::control::DesktopClaim::try_acquire_domain_in(
            &lock_dir,
            &divekit_contract::InputDomain::local_desktop(),
        )
        .expect("acquire external DesktopClaim while daemon is in dry_run");
        std::fs::write(
            &cfg_path,
            "version = 1\nlocal_only = true\n\n[control]\nexecution_mode = \"standard\"\n",
        )
        .unwrap();
        let failed_apply = main_client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .expect("ControlApplyConfig ipc response");
        assert!(
            matches!(
                failed_apply,
                IpcResponse::ConfigApplied(ref report)
                    if report.failed.iter().any(|i| i.field == "control.execution_mode")
            ),
            "F01: hot-reload to standard while external OS DesktopClaim is held must fail control.execution_mode, got {failed_apply:?}"
        );
        let snap_after_fail = dev_client.snapshot(CatalogScope::default()).await.unwrap();
        let primary_after_fail = snap_after_fail
            .records
            .iter()
            .find(|r| r.key == "local:primary")
            .unwrap();
        assert!(
            !primary_after_fail.caps.usable.iter().any(|c| c == "input"),
            "F01: failed OS claim during ControlApplyConfig MUST NOT split divekit-devices into input=usable: {:?}",
            primary_after_fail.caps
        );
        assert_eq!(
            primary_after_fail.caps.blocked_by.get("input").map(String::as_str),
            Some("dry_run_mode")
        );

        // Now drop external OS claim and re-apply -> succeeds and transitions to input=usable!
        drop(external_claim);
        let ok_apply = main_client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .expect("ControlApplyConfig retry");
        match &ok_apply {
            IpcResponse::Accepted => {}
            IpcResponse::ConfigApplied(report) if report.failed.is_empty() => {}
            other => panic!(
                "F01: hot-reload to standard after releasing external OS claim must succeed, got {other:?}"
            ),
        }
        let snap_after_ok = dev_client.snapshot(CatalogScope::default()).await.unwrap();
        let primary_after_ok = snap_after_ok
            .records
            .iter()
            .find(|r| r.key == "local:primary")
            .unwrap();
        assert!(
            primary_after_ok.caps.usable.iter().any(|c| c == "input"),
            "F01: after succeeding OS claim, local:primary must advertise input usable: {:?}",
            primary_after_ok.caps
        );

        shutdown_and_verify_exit("dry-run", &mut guard, &main_client).await;
    }

    // 3. F09: Aliased `[targets.devices.workstation]` + `resource_id = "pve:campus:103"`:
    //    cold start loads -> hot-edit + ControlApplyConfig updates label ->
    //    Forget truly removes from disk -> second cold start proves zero resurrection!
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let lock_dir = temp.path().join("locks");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let cfg_path = temp.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            r#"version = 1
local_only = true

[targets.devices.workstation]
kind = "remote"
label = "kaimu-before"
provider = "pve"
resource_id = "pve:campus:103"
"#,
        )
        .unwrap();

        let ep1 = unique_pipe("f09-run1");
        let mut guard1 = spawn_isolated_daemon(temp.path(), &lock_dir, Some(&cfg_path), &ep1);
        let main1 = LocalIpcClient::new(ep1.clone());
        let st1 = wait_daemon_ready("f09-run1", &mut guard1, &main1).await;
        let dev1 = DeviceIpcClient::new(PathBuf::from(st1.device_ipc_endpoint.unwrap()));

        let snap1 = dev1.snapshot(CatalogScope::default()).await.unwrap();
        let ws1 = snap1
            .records
            .iter()
            .find(|r| r.key == "pve:campus:103" && r.saved)
            .expect("aliased workstation loaded on cold start");
        assert_eq!(ws1.label, "kaimu-before");

        // Hot-edit label on disk and invoke ControlApplyConfig!
        let edited = std::fs::read_to_string(&cfg_path)
            .unwrap()
            .replace("kaimu-before", "kaimu-after");
        std::fs::write(&cfg_path, edited).unwrap();
        let apply_resp = main1
            .request(IpcRequest::ControlApplyConfig)
            .await
            .expect("ControlApplyConfig ipc");
        match &apply_resp {
            IpcResponse::Accepted => {}
            IpcResponse::ConfigApplied(report) if report.failed.is_empty() => {}
            other => panic!("ControlApplyConfig must succeed, got {other:?}"),
        }

        let snap2 = dev1.snapshot(CatalogScope::default()).await.unwrap();
        let ws2 = snap2
            .records
            .iter()
            .find(|r| r.key == "pve:campus:103")
            .expect("workstation still present after hot-reload");
        assert_eq!(
            ws2.label, "kaimu-after",
            "F09: ControlApplyConfig MUST hot-reload updated saved device label"
        );

        // Forget over Device IPC -> MUST remove aliased table from disk!
        let forget_res = dev1
            .lifecycle(LifecycleRequest {
                target: "pve:campus:103".into(),
                op: LifecycleOp::Forget,
                owner: "e2e".into(),
                call_id: "e2e-forget-ws".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            })
            .await
            .expect("forget lifecycle");
        assert_eq!(forget_res.status, LifecycleStatus::Ready);

        let disk_after = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(
            !disk_after.contains("pve:campus:103") && !disk_after.contains("workstation"),
            "F09: Forget MUST delete [targets.devices.workstation] from disk:\n{disk_after}"
        );

        shutdown_and_verify_exit("f09-run1", &mut guard1, &main1).await;

        // Cold start #2 on the SAME config dir -> forgotten device MUST NOT resurrect!
        let ep2 = unique_pipe("f09-run2");
        let mut guard2 = spawn_isolated_daemon(temp.path(), &lock_dir, Some(&cfg_path), &ep2);
        let main2 = LocalIpcClient::new(ep2.clone());
        let st2 = wait_daemon_ready("f09-run2", &mut guard2, &main2).await;
        let dev2 = DeviceIpcClient::new(PathBuf::from(st2.device_ipc_endpoint.unwrap()));
        let snap_after_restart = dev2.snapshot(CatalogScope::default()).await.unwrap();
        assert!(
            snap_after_restart
                .records
                .iter()
                .all(|r| r.key != "pve:campus:103"),
            "F09: forgotten device MUST NOT resurrect after daemon restart"
        );
        shutdown_and_verify_exit("f09-run2", &mut guard2, &main2).await;
    }
}

/// Separate-process helper invoked ONLY by `r2_delta_real_binary_...` to hold a
/// real TTL-less Core lease under a real child OS PID and exit cleanly on stdin EOF.
#[tokio::test]
#[ignore = "child process helper for dead TTL-less peer lease reclamation test"]
async fn dead_peer_lease_helper() {
    use std::io::{Read as _, Write as _};
    let endpoint = PathBuf::from(
        std::env::var("DEAD_PEER_ENDPOINT").expect("DEAD_PEER_ENDPOINT must be set"),
    );
    let core_client = kiki_dive_runtime::daemon::CoreLocalIpcClient::new(endpoint);
    let holder = divekit_contract::ClientIdentity::new(
        "exiting-peer",
        divekit_contract::GrantOwner::Mcp,
        Some(std::process::id()),
    );
    let resp = core_client
        .request(divekit_contract::CoreIpcRequest::AcquireLease {
            holder,
            domain: divekit_contract::InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .await
        .expect("helper acquire TTL-less lease");
    assert!(
        matches!(resp, divekit_contract::CoreIpcResponse::LeaseGranted(_)),
        "helper expected LeaseGranted, got {resp:?}"
    );
    let mut stdout = std::io::stdout();
    writeln!(stdout, "LEASE_ACQUIRED").unwrap();
    stdout.flush().unwrap();
    let mut buf = [0u8; 1];
    let _ = std::io::stdin().read(&mut buf);
}

#[tokio::test]
async fn r2_delta_real_binary_dead_ttl_less_holder_reclaim_manual_lock_pause_and_live_caps_window_readonly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let isolated_home = temp.path().join("home");
    let lock_dir = temp.path().join("locks");
    std::fs::create_dir_all(&isolated_home).unwrap();
    std::fs::create_dir_all(&lock_dir).unwrap();
    let cfg_path = isolated_home.join("deskdive.toml");
    std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").unwrap();

    // Seed a real persisted ManualLock in run/device-state.json for Case B below,
    // first run Case A (dead TTL-less peer) + Case C (live DaemonStatus caps + LocalWindow readonly)
    // on a fresh unlatched daemon!
    {
        let endpoint = unique_pipe("r2-delta-dead-and-caps");
        let mut guard = spawn_isolated_daemon(&isolated_home, &lock_dir, Some(&cfg_path), &endpoint);
        let main_client = LocalIpcClient::new(endpoint.clone());
        let core_client = kiki_dive_runtime::daemon::CoreLocalIpcClient::new(endpoint.clone());
        let status = wait_daemon_ready("r2-delta-dead-and-caps", &mut guard, &main_client).await;
        let dev_client =
            DeviceIpcClient::new(PathBuf::from(status.device_ipc_endpoint.unwrap()));

        // --- Case A (F01): Spawn a REAL separate OS child process that acquires a TTL-less
        //     Core Local lease -> verify exclusion while alive -> kill/exit child ->
        //     directly call `dev_client.claim(...)` WITHOUT calling `Status` first! ---
        let mut helper_cmd = Command::new(std::env::current_exe().expect("current_exe"));
        helper_cmd
            .args([
                "--exact",
                "dead_peer_lease_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("DEAD_PEER_ENDPOINT", endpoint.to_str().expect("utf8 pipe"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            helper_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut helper = helper_cmd.spawn().expect("spawn dead_peer_lease_helper");
        let helper_stdin = helper.stdin.take().expect("helper stdin");
        let helper_stdout = helper.stdout.take().expect("helper stdout");
        let mut reader = std::io::BufReader::new(helper_stdout);
        let mut line = String::new();
        loop {
            use std::io::BufRead as _;
            line.clear();
            let n = reader.read_line(&mut line).expect("read helper stdout");
            assert!(n > 0, "dead_peer_lease_helper exited before acquiring lease");
            if line.contains("LEASE_ACQUIRED") {
                break;
            }
        }

        // While helper PID is alive: device claim AND Core AcquireLease MUST BOTH be blocked!
        assert!(
            matches!(
                dev_client.claim(vec!["local:primary".into()], "blocked-while-alive", false).await,
                Err(DeviceError::ResourceBusy { .. })
            ),
            "live TTL-less Core peer MUST block device claim"
        );
        let alive_core_acq = core_client
            .request(divekit_contract::CoreIpcRequest::AcquireLease {
                holder: divekit_contract::ClientIdentity::new(
                    "second-core",
                    divekit_contract::GrantOwner::Mcp,
                    Some(std::process::id()),
                ),
                domain: divekit_contract::InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .unwrap();
        assert!(
            matches!(alive_core_acq, divekit_contract::CoreIpcResponse::Busy { .. }),
            "live TTL-less Core peer MUST block second Core AcquireLease, got {alive_core_acq:?}"
        );

        // Close stdin -> helper exits 0 -> wait for OS process termination.
        drop(helper_stdin);
        let helper_exit = helper.wait().expect("wait helper exit");
        assert!(helper_exit.success(), "helper must exit 0, got {helper_exit}");

        // CRITICAL F01 CHECK: DO NOT CALL `Status`! Directly call `dev_client.claim(...)`!
        let reclaimed_dev = dev_client
            .claim(vec!["local:primary".into()], "self-reclaim-direct", false)
            .await
            .expect("F01: device claim after dead TTL-less Core peer exit MUST self-reclaim without prior Status call");
        dev_client
            .release_lease_for(&reclaimed_dev)
            .await
            .unwrap();

        // Core AcquireLease must also succeed cleanly after release.
        let core_after = core_client
            .request(divekit_contract::CoreIpcRequest::AcquireLease {
                holder: divekit_contract::ClientIdentity::new(
                    "core-after-reclaim",
                    divekit_contract::GrantOwner::Mcp,
                    Some(std::process::id()),
                ),
                domain: divekit_contract::InputDomain::local_desktop(),
                ttl_ms: Some(1_000),
            })
            .await
            .unwrap();
        let core_lease_id = match core_after {
            divekit_contract::CoreIpcResponse::LeaseGranted(tok) => tok.lease_id,
            other => panic!("expected LeaseGranted after reclaim, got {other:?}"),
        };
        let _ = core_client
            .request(divekit_contract::CoreIpcRequest::ReleaseLease {
                lease_id: core_lease_id,
                holder: divekit_contract::ClientIdentity::new(
                    "core-after-reclaim",
                    divekit_contract::GrantOwner::Mcp,
                    Some(std::process::id()),
                ),
            })
            .await
            .unwrap();

        // --- Case C (F01 + F04): Standard -> StepConfirm -> Standard on real binary:
        //     DaemonStatus.device_capabilities tracks live mode, AND any LocalWindow
        //     record stays strictly readonly (`input` absent from `usable`)! ---
        assert!(status
            .device_capabilities
            .iter()
            .any(|c| c == "local.desktop.input.v1"));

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
        assert!(
            !st_sc
                .device_capabilities
                .iter()
                .any(|c| c == "local.desktop.input.v1"),
            "F01: real binary DaemonStatus.device_capabilities MUST drop local.desktop.input.v1 on StepConfirm: {:?}",
            st_sc.device_capabilities
        );
        assert!(st_sc
            .device_capabilities
            .iter()
            .any(|c| c == "local.desktop.readonly.v1"));

        std::fs::write(&cfg_path, "version = 1\nlocal_only = true\n").unwrap();
        let _ = main_client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .unwrap();
        let st_back = match main_client.request(IpcRequest::Status).await.unwrap() {
            IpcResponse::Status(s) => s,
            other => panic!("expected Status, got {other:?}"),
        };
        assert!(
            st_back
                .device_capabilities
                .iter()
                .any(|c| c == "local.desktop.input.v1"),
            "returning to Standard must restore local.desktop.input.v1: {:?}",
            st_back.device_capabilities
        );
        let snap_back = dev_client.snapshot(CatalogScope::default()).await.unwrap();
        for win in snap_back
            .records
            .iter()
            .filter(|r| r.kind == divekit_devices::DeviceKind::LocalWindow)
        {
            assert!(
                !win.caps.usable.iter().any(|c| c == "input"),
                "F04: real LocalWindow {} MUST remain readonly after Standard->StepConfirm->Standard: {:?}",
                win.key,
                win.caps
            );
        }

        shutdown_and_verify_exit("r2-delta-dead-and-caps", &mut guard, &main_client).await;
    }

    // --- Case B (H7): Real binary cold-loads legacy `device-state.json` containing
    //     both `selected_by_scope` and legacy `manual_locks`: H7 ignores legacy ghost
    //     locks on fresh startup while preserving `selected_by_scope`, honours live
    //     Pause -> Resume, and rewrites `device-state.json` cleanly on Select/Restart! ---
    {
        let state_dir = isolated_home.join("run");
        std::fs::create_dir_all(&state_dir).unwrap();
        let state_path = state_dir.join("device-state.json");
        std::fs::write(
            &state_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "selected_by_scope": {
                    "default": "local:primary"
                },
                "manual_locks": {
                    "local:desktop": {
                        "domain": { "kind": "local" },
                        "cause": "persisted_human_lock",
                        "updated_at_ms": 1766800000000_u64
                    }
                },
                "emergency_latched": true,
                "emergency_epoch": 7
            }))
            .unwrap(),
        )
        .unwrap();

        let ep1 = unique_pipe("r2-delta-lock-1");
        let mut g1 = spawn_isolated_daemon(&isolated_home, &lock_dir, Some(&cfg_path), &ep1);
        let m1 = LocalIpcClient::new(ep1.clone());
        let st1 = wait_daemon_ready("r2-delta-lock-1", &mut g1, &m1).await;
        let d1 = DeviceIpcClient::new(PathBuf::from(st1.device_ipc_endpoint.unwrap()));

        let snap1 = d1.snapshot(CatalogScope::default()).await.unwrap();
        assert!(
            !snap1.emergency_latched,
            "H7: fresh daemon startup must not resurrect legacy emergency_latched"
        );
        assert_eq!(
            snap1.selected.as_deref(),
            Some("local:primary"),
            "H7: harmless selected_by_scope preference must still load on startup"
        );
        let cold_lease = d1
            .claim(vec!["local:primary".into()], "c1-no-ghost-lock", false)
            .await
            .expect("H7: fresh daemon startup must ignore legacy manual_locks (zero ghost locks)");
        d1.release_lease_for(&cold_lease)
            .await
            .expect("release cold_lease with full lease receipt");

        assert!(matches!(
            m1.request(IpcRequest::Pause).await.unwrap(),
            IpcResponse::Accepted
        ));
        assert!(
            matches!(
                d1.claim(vec!["local:primary".into()], "c2-while-paused", false)
                    .await,
                Err(DeviceError::HumanTakeoverActive { .. })
            ),
            "live Pause must block non-override claim on real binary"
        );
        assert!(matches!(
            m1.request(IpcRequest::Resume).await.unwrap(),
            IpcResponse::Accepted
        ));
        let resumed_lease = d1
            .claim(vec!["local:primary".into()], "c2-after-resume", false)
            .await
            .expect("Resume must clear host soft pause on real binary");
        d1.release_lease_for(&resumed_lease)
            .await
            .expect("release resumed_lease with full lease receipt");

        d1.lifecycle(LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Select,
            owner: "e2e".into(),
            call_id: "r2-delta-select-h7".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        })
        .await
        .expect("select local:primary");
        shutdown_and_verify_exit("r2-delta-lock-1", &mut g1, &m1).await;

        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert!(
            !persisted
                .get("emergency_latched")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "H7: persisted device-state.json must not retain emergency_latched: {persisted}"
        );
        assert_eq!(
            persisted["manual_locks"]
                .as_object()
                .map_or(0, serde_json::Map::len),
            0,
            "H7: persisted device-state.json must not retain legacy manual_locks"
        );
        assert_eq!(
            persisted["selected_by_scope"]["default"],
            serde_json::json!("local:primary")
        );

        let ep2 = unique_pipe("r2-delta-lock-2");
        let mut g2 = spawn_isolated_daemon(&isolated_home, &lock_dir, Some(&cfg_path), &ep2);
        let m2 = LocalIpcClient::new(ep2.clone());
        let st2 = wait_daemon_ready("r2-delta-lock-2", &mut g2, &m2).await;
        let d2 = DeviceIpcClient::new(PathBuf::from(st2.device_ipc_endpoint.unwrap()));
        let snap2 = d2.snapshot(CatalogScope::default()).await.unwrap();
        assert_eq!(snap2.selected.as_deref(), Some("local:primary"));
        assert!(!snap2.emergency_latched);
        let restart_lease = d2
            .claim(vec!["local:primary".into()], "c3-after-restart", false)
            .await
            .expect("H7: claim must succeed after clean restart with zero ghost locks");
        d2.release_lease_for(&restart_lease)
            .await
            .expect("release restart_lease with full lease receipt");
        shutdown_and_verify_exit("r2-delta-lock-2", &mut g2, &m2).await;
    }
}

