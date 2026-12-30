//! Wave 3A isolated real-daemon E2E tests against the REAL compiled `kikidive` binary.
//!
//! Zero GUI popups, zero black console flash (`CREATE_NO_WINDOW`), zero audio,
//! zero real mouse/keyboard injection, zero `~/.kikidive` pollution, deterministic
//! process cleanup on drop.
//!
//! Covers:
//! 1. Clean first-run -> `run/device-ipc.runtime.json` atomic discovery file schema +
//!    zero leakage of `host_token` into `deskdive.toml` -> `Handshake` dynamic multi-family
//!    capabilities (`local.desktop.v1`, `remote.uu.v1`, `remote.rfb_pve.v1`, `remote.v42.v1`,
//!    `phone.android.v1`, `credentials.transient_ref.v1`) -> `Snapshot` -> `Watch` ->
//!    `IssueCredentialRef` zero-disk -> `Observe` -> `SubscribeScreen` (32B `KD`/v2 header) ->
//!    `Takeover`/`EmergencyStop` auth gate (untrusted rejected, `host_token` succeeds) ->
//!    clean shutdown deterministically removes `run/device-ipc.runtime.json`.
//! 2. Legacy ledger read-only idempotent migration from `kiki-uu-remote` (`pve-targets.json`,
//!    `vnc-targets.json`), `kiki-v42` (`state.json`), and `kiki-phone` (`adb.json`,
//!    `selected-device.json`) -> migrates non-secret targets, filters all secrets/passwords/
//!    tokens/pairing codes, never modifies or deletes source files, and respects `Forget`
//!    without resurrection across restarts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use divekit_devices::{
    ActorOrigin, CatalogScope, ControlKind, DIVE_SCREEN_HEADER_BYTES, DIVE_SCREEN_MAGIC,
    DIVE_SCREEN_VERSION, DEVICE_IPC_PROTOCOL_VERSION, DeviceError, DeviceIpcClient, FrameEncoding,
    LifecycleOp, LifecycleRequest, LifecycleStatus, MediaKind, ObserveOptions, ScreenEvent,
    ScreenOffer, WatchEvent,
};
use kiki_dive_runtime::daemon::{DaemonIpc as _, IpcRequest, IpcResponse, LocalIpcClient};
use kiki_dive_cli::device_runtime_file::DeviceIpcRuntimeDiscovery;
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
            r"\\.\pipe\kikidive-wave3a-e2e-{label}-{}-{id}",
            std::process::id()
        ))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!(
            "kikidive-wave3a-e2e-{label}-{}-{id}.sock",
            std::process::id()
        ))
    }
}

fn spawn_isolated_daemon(
    home: &Path,
    lock_dir: &Path,
    endpoint: &Path,
    legacy_plugins_dir: Option<&Path>,
    legacy_phone_dir: Option<&Path>,
) -> ProcessGuard {
    let bin = env!("CARGO_BIN_EXE_kikidive");
    let mut cmd = Command::new(bin);
    cmd.env("KIKIDIVE_HOME", home)
        .env("RUSTCUA_CONFIG_DIR", home)
        .env("DESKDIVE_HOME", home)
        .env("RUSTCUA_LOCK_DIR", lock_dir)
        .env(
            "KIKI_DIVE_LEGACY_PLUGINS_DIR",
            legacy_plugins_dir.map(|p| p.as_os_str()).unwrap_or_default(),
        )
        .env(
            "KIKI_DIVE_LEGACY_PHONE_DIR",
            legacy_phone_dir.map(|p| p.as_os_str()).unwrap_or_default(),
        );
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
    let deadline = Instant::now() + Duration::from_secs(15);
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

async fn wait_runtime_discovery_file(path: &Path) -> DeviceIpcRuntimeDiscovery {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(doc) = serde_json::from_str::<DeviceIpcRuntimeDiscovery>(&raw) {
                return doc;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for runtime discovery file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn shutdown_and_verify_exit(
    label: &str,
    guard: &mut ProcessGuard,
    main_client: &LocalIpcClient,
) {
    let _ = main_client.request(IpcRequest::Shutdown).await;
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = guard.child.try_wait().expect("try_wait") {
            assert!(
                status.success(),
                "kikidive daemon ({label}) exited with non-zero status: {status}"
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "kikidive daemon ({label}) did not exit cleanly after Shutdown"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[tokio::test]
async fn wave3a_real_daemon_discovery_handshake_watch_credential_stream_takeover_and_cleanup() {
    let home = tempfile::tempdir().expect("home tempdir");
    let lock_dir = tempfile::tempdir().expect("lock tempdir");
    let main_pipe = unique_pipe("full-flow");
    let main_client = LocalIpcClient::new(main_pipe.clone());

    let mut guard = spawn_isolated_daemon(home.path(), lock_dir.path(), &main_pipe, None, None);
    let status = wait_daemon_ready("wave3a-full", &mut guard, &main_client).await;

    // 1. Atomic discovery file `run/device-ipc.runtime.json` exists with exact schema.
    let discovery_path = home.path().join("run").join("device-ipc.runtime.json");
    let discovery = wait_runtime_discovery_file(&discovery_path).await;
    assert_eq!(discovery.schema_version, 1);
    assert_eq!(discovery.protocol_version, DEVICE_IPC_PROTOCOL_VERSION);
    assert_eq!(discovery.pid, guard.child.id());
    assert!(!discovery.endpoint.is_empty());
    let host_token = discovery
        .host_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .expect("discovery host_token present");
    if let Some(ref advertised_ep) = status.device_ipc_endpoint {
        assert_eq!(&discovery.endpoint, advertised_ep);
    }
    if let Some(ref advertised_rt) = status.runtime_instance_id {
        assert_eq!(discovery.runtime_instance.to_string(), *advertised_rt);
    }

    // host_token must NEVER appear in deskdive.toml or device-state.json.
    for path in [
        home.path().join("deskdive.toml"),
        home.path().join("run").join("device-state.json"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&path) {
            assert!(
                !text.contains(host_token),
                "host_token leaked into {}",
                path.display()
            );
        }
    }

    // 2. Handshake advertises all 5 assembled device families + transient credential ref.
    let untrusted = DeviceIpcClient::new(PathBuf::from(&discovery.endpoint));
    let trusted = DeviceIpcClient::new(PathBuf::from(&discovery.endpoint))
        .with_host_token(host_token.to_owned());

    let ack = untrusted
        .handshake(
            "wave3a-e2e",
            vec![
                "local.desktop.v1".to_owned(),
                "remote.uu.v1".to_owned(),
                "remote.rfb_pve.v1".to_owned(),
                "remote.v42.v1".to_owned(),
                "phone.android.v1".to_owned(),
                "credentials.transient_ref.v1".to_owned(),
            ],
        )
        .await
        .expect("handshake with all Wave 3A capabilities must succeed");
    assert_eq!(ack.protocol_version, DEVICE_IPC_PROTOCOL_VERSION);
    assert_eq!(ack.runtime_instance, discovery.runtime_instance);

    // 3. L0 Snapshot immediately contains `local:primary`.
    let snap = untrusted
        .snapshot(CatalogScope::default())
        .await
        .expect("snapshot");
    let primary = snap
        .records
        .iter()
        .find(|r| r.key == "local:primary")
        .expect("local:primary must be ready on cold start");
    assert!(primary.geometry.is_some());

    // 4. Watch stream receives live Selection delta.
    let mut watch_rx = untrusted
        .watch(snap.rev, CatalogScope::default())
        .await
        .expect("watch");
    let sel = untrusted
        .lifecycle(LifecycleRequest {
            target: "local:primary".to_owned(),
            op: LifecycleOp::Select,
            owner: "wave3a-e2e".to_owned(),
            call_id: "select-1".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(3_000),
        })
        .await
        .expect("select local:primary");
    assert_eq!(sel.status, LifecycleStatus::Ready);

    let watch_ev = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match watch_rx.recv().await {
                Some(ev @ WatchEvent::Selection { .. }) => break ev,
                Some(_) => continue,
                None => panic!("watch stream closed before selection event"),
            }
        }
    })
    .await
    .expect("timed out awaiting WatchEvent::Selection");
    match watch_ev {
        WatchEvent::Selection { selected, .. } => {
            assert_eq!(selected.as_deref(), Some("local:primary"));
        }
        other => panic!("unexpected watch event: {other:?}"),
    }

    // 5. IssueCredentialRef keeps secret in RAM only (zero disk leakage).
    let secret_str = "wave3a-daemon-ephemeral-secret-555";
    let issued = untrusted
        .issue_credential_ref(secret_str, Some("vnc".to_owned()), Some(60_000))
        .await
        .expect("issue_credential_ref");
    assert!(issued.credential_ref.starts_with("cred_"));
    for file in walk_files(home.path()) {
        if let Ok(text) = std::fs::read_to_string(&file) {
            assert!(
                !text.contains(secret_str),
                "secret leaked to {}",
                file.display()
            );
        }
    }

    // 6. Passive Observe + SubscribeScreen (32B `KD` v2 frame header).
    let obs = untrusted
        .observe(
            "local:primary",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: Some((320, 320)),
                roi: None,
                include_accessibility: false,
                overlay: None,
            },
        )
        .await
        .expect("observe local:primary");
    assert!(obs.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let (ready, mut screen_rx) = untrusted
        .subscribe_screen(
            obs.frame_ref.binding.clone(),
            ScreenOffer {
                offers: vec![MediaKind::Jpeg, MediaKind::Png],
                fps: Some(10),
                max_edge: Some(320),
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .await
        .expect("subscribe_screen");
    assert!(matches!(
        ready.actual_codec,
        MediaKind::Jpeg | MediaKind::Png
    ));
    let frame_pkt = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match screen_rx.recv().await {
                Some(ScreenEvent::Frame(pkt)) => break pkt,
                Some(_) => continue,
                None => panic!("screen stream closed before frame"),
            }
        }
    })
    .await
    .expect("timed out awaiting screen frame");
    let wire = frame_pkt.to_wire_bytes();
    assert!(wire.len() > usize::from(DIVE_SCREEN_HEADER_BYTES));
    assert_eq!(&wire[0..2], &DIVE_SCREEN_MAGIC);
    assert_eq!(wire[2], DIVE_SCREEN_VERSION);

    // 7. Takeover & EmergencyStop: rejected without host_token, succeeds with host_token.
    let denied_takeover = untrusted
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "spoof",
            None,
        )
        .await;
    assert!(matches!(denied_takeover, Err(DeviceError::NotPermitted { .. })));

    let denied_estop = untrusted.emergency_stop("spoof").await;
    assert!(matches!(denied_estop, Err(DeviceError::NotPermitted { .. })));

    trusted
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "host-ui",
            Some("wave3a e2e lock".to_owned()),
        )
        .await
        .expect("trusted takeover must succeed");
    trusted
        .emergency_stop("wave3a e2e estop")
        .await
        .expect("trusted estop must succeed");
    trusted
        .clear_emergency_stop(ActorOrigin::Human)
        .await
        .expect("trusted clear estop must succeed");
    trusted
        .release_takeover("local:primary", ActorOrigin::Human, None, None)
        .await
        .expect("trusted release takeover must succeed");

    // 8. Clean shutdown deterministically removes `run/device-ipc.runtime.json`.
    shutdown_and_verify_exit("wave3a-full", &mut guard, &main_client).await;
    assert!(
        !discovery_path.exists(),
        "run/device-ipc.runtime.json MUST be removed on daemon exit"
    );
}

#[tokio::test]
async fn wave3a_legacy_ledger_readonly_idempotent_migration_and_secret_filtering() {
    let home = tempfile::tempdir().expect("home tempdir");
    let lock_dir = tempfile::tempdir().expect("lock tempdir");
    let legacy_plugins = tempfile::tempdir().expect("legacy plugins tempdir");
    let legacy_phone = tempfile::tempdir().expect("legacy phone tempdir");

    // Seed legacy plugin JSONs containing intentional secret fields that MUST be stripped.
    let uu_dir = legacy_plugins.path().join("kiki-uu-remote");
    let v42_dir = legacy_plugins.path().join("kiki-v42");
    std::fs::create_dir_all(&uu_dir).expect("mkdir uu");
    std::fs::create_dir_all(&v42_dir).expect("mkdir v42");

    let pve_json = r#"{
  "targets": [
    {
      "sshHost": "pve-lab",
      "vmid": 103,
      "label": "Campus WinXP",
      "password": "LEAK_PVE_PASSWORD_123",
      "apiToken": "LEAK_PVE_TOKEN_456"
    }
  ]
}"#;
    let vnc_json = r#"{
  "targets": [
    {
      "host": "10.20.30.40",
      "port": 5901,
      "label": "Studio VNC",
      "vncPassword": "LEAK_VNC_PASSWORD_789"
    }
  ]
}"#;
    let v42_json = r#"{
  "selectedTargetId": "v42:comp-alpha:desktop",
  "desktops": [
    {
      "computerId": "comp-alpha",
      "label": "Alpha Mac Mini",
      "pinned": true,
      "token": "LEAK_V42_TOKEN_ABC"
    }
  ],
  "seats": [
    { "seatId": "seat-ignored-1", "title": "ignored coding seat" }
  ],
  "mobiles": [
    { "mobileId": "mobile-ignored-1" }
  ]
}"#;
    let phone_selected = r#"{
  "id": "PIXEL9LEGACY01",
  "platform": "android",
  "pairingCode": "LEAK_PAIRING_999888"
}"#;

    let legacy_files: Vec<(PathBuf, &str)> = vec![
        (uu_dir.join("pve-targets.json"), pve_json),
        (uu_dir.join("vnc-targets.json"), vnc_json),
        (v42_dir.join("state.json"), v42_json),
        (legacy_phone.path().join("selected-device.json"), phone_selected),
    ];
    let mut original_bytes: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for (path, content) in &legacy_files {
        std::fs::write(path, content).expect("write legacy fixture");
        original_bytes.insert(path.clone(), content.as_bytes().to_vec());
    }

    // Boot 1: daemon runs one-time read-only legacy import.
    let pipe1 = unique_pipe("migrate-1");
    let main1 = LocalIpcClient::new(pipe1.clone());
    let mut guard1 = spawn_isolated_daemon(
        home.path(),
        lock_dir.path(),
        &pipe1,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
    );
    let _ = wait_daemon_ready("migrate-1", &mut guard1, &main1).await;
    let disc1 = wait_runtime_discovery_file(&home.path().join("run").join("device-ipc.runtime.json")).await;
    let dev_client1 = DeviceIpcClient::new(PathBuf::from(&disc1.endpoint));

    let snap1 = dev_client1
        .snapshot(CatalogScope::default())
        .await
        .expect("snapshot after migration");
    let keys1: Vec<&str> = snap1.records.iter().map(|r| r.key.as_str()).collect();
    assert!(
        keys1.contains(&"pve:pve-lab:103"),
        "expected migrated PVE target in {keys1:?}"
    );
    assert!(
        keys1.contains(&"vnc:10.20.30.40:5901"),
        "expected migrated VNC target in {keys1:?}"
    );
    assert!(
        keys1.contains(&"v42:comp-alpha:desktop"),
        "expected pinned V42 desktop target in {keys1:?}"
    );
    assert!(
        keys1.contains(&"phone:PIXEL9LEGACY01"),
        "expected migrated Android phone in {keys1:?}"
    );
    assert!(
        !keys1.iter().any(|k| k.contains("seat-ignored") || k.contains("mobile-ignored")),
        "seats and mobiles must NOT be imported: {keys1:?}"
    );

    // Verify ZERO secrets landed anywhere under home/.
    for file in walk_files(home.path()) {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for forbidden in [
                "LEAK_PVE_PASSWORD_123",
                "LEAK_PVE_TOKEN_456",
                "LEAK_VNC_PASSWORD_789",
                "LEAK_V42_TOKEN_ABC",
                "LEAK_PAIRING_999888",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "legacy secret '{forbidden}' leaked into {}",
                    file.display()
                );
            }
        }
    }

    // Verify legacy source files are 100% untouched (read-only).
    for (path, expected) in &original_bytes {
        let actual = std::fs::read(path).expect("legacy source file must still exist");
        assert_eq!(
            &actual,
            expected,
            "legacy source file {} was modified!",
            path.display()
        );
    }

    // Forget `pve:pve-lab:103` and restart daemon -> idempotency marker prevents resurrection!
    let forget = dev_client1
        .lifecycle(LifecycleRequest {
            target: "pve:pve-lab:103".to_owned(),
            op: LifecycleOp::Forget,
            owner: "user-ui".to_owned(),
            call_id: "forget-pve-103".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(3_000),
        })
        .await
        .expect("forget migrated pve target");
    assert_eq!(forget.status, LifecycleStatus::Ready);

    shutdown_and_verify_exit("migrate-1", &mut guard1, &main1).await;

    // Boot 2: restart with the SAME legacy dirs -> forgotten device must NOT resurrect,
    // remaining migrated devices stay intact without duplicates.
    let pipe2 = unique_pipe("migrate-2");
    let main2 = LocalIpcClient::new(pipe2.clone());
    let mut guard2 = spawn_isolated_daemon(
        home.path(),
        lock_dir.path(),
        &pipe2,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
    );
    let _ = wait_daemon_ready("migrate-2", &mut guard2, &main2).await;
    let disc2 = wait_runtime_discovery_file(&home.path().join("run").join("device-ipc.runtime.json")).await;
    let dev_client2 = DeviceIpcClient::new(PathBuf::from(&disc2.endpoint));

    let snap2 = dev_client2
        .snapshot(CatalogScope::default())
        .await
        .expect("snapshot after restart");
    let keys2: Vec<&str> = snap2.records.iter().map(|r| r.key.as_str()).collect();
    assert!(
        !keys2.contains(&"pve:pve-lab:103"),
        "forgotten target pve:pve-lab:103 must NOT resurrect on restart: {keys2:?}"
    );
    assert!(
        keys2.contains(&"vnc:10.20.30.40:5901"),
        "other migrated target must persist across restart: {keys2:?}"
    );
    assert!(
        keys2.contains(&"v42:comp-alpha:desktop"),
        "migrated V42 desktop must persist across restart: {keys2:?}"
    );
    assert!(
        keys2.contains(&"phone:PIXEL9LEGACY01"),
        "migrated phone must persist across restart: {keys2:?}"
    );

    shutdown_and_verify_exit("migrate-2", &mut guard2, &main2).await;
}

#[test]
fn wave3a_f09_transient_legacy_io_failure_does_not_seal_marker_and_recovers() {
    use divekit_devices::{DeviceStore as _, TomlConfigDeviceStore};

    let home = tempfile::tempdir().expect("home");
    let legacy_plugins = tempfile::tempdir().expect("plugins");
    let legacy_phone = tempfile::tempdir().expect("phone");
    let config_path = home.path().join("deskdive.toml");
    let store = TomlConfigDeviceStore::for_config_path(config_path.clone());

    let uu_dir = legacy_plugins.path().join("kiki-uu-remote");
    std::fs::create_dir_all(&uu_dir).expect("mkdir uu");
    let pve_path = uu_dir.join("pve-targets.json");
    std::fs::write(
        &pve_path,
        r#"{ "targets": [{ "sshHost": "pve-f09", "vmid": 205, "label": "Transient PVE" }] }"#,
    )
    .expect("write pve");

    let marker_path = home.path().join("run").join("legacy-import.v1.json");

    // 1. Hold an exclusive lock (Windows share_mode(0)) or unreadable file mode (Unix)
    //    so reading `pve-targets.json` fails transiently.
    #[cfg(windows)]
    let _exclusive_lock = {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&pve_path)
            .expect("open exclusive lock on pve-targets.json")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&pve_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
    }

    let first = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
        &store,
    );
    assert!(
        first.recoverable_failure,
        "F09: transient I/O error reading pve-targets.json MUST set recoverable_failure=true: {first:?}"
    );
    assert!(
        !first.marker_written && !marker_path.exists(),
        "F09: marker MUST NOT be written on transient I/O failure: {first:?}"
    );

    // 2. Release the exclusive lock and re-run migration -> MUST import PVE and write marker!
    #[cfg(windows)]
    drop(_exclusive_lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&pve_path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
    }

    let second = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
        &store,
    );
    assert!(
        !second.recoverable_failure && second.marker_written && marker_path.exists(),
        "F09: clean retry MUST succeed and write marker: {second:?}"
    );
    assert!(
        second.imported_keys.iter().any(|k| k == "pve:pve-f09:205"),
        "F09: retry MUST import recovered PVE target: {second:?}"
    );

    // 3. Forget target and run migration a third time -> MUST NOT resurrect!
    assert!(store.remove_device("pve:pve-f09:205").expect("remove"));
    let third = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
        &store,
    );
    assert!(third.already_imported);
    let saved = store.load_devices().expect("load");
    assert!(
        !saved.iter().any(|d| d.key == "pve:pve-f09:205"),
        "F09: forgotten device MUST NOT resurrect after marker is sealed"
    );
}

#[test]
fn wave3a_f10_runtime_file_guard_fail_closed_ownership_on_foreign_v2_schema() {
    use kiki_dive_cli::device_runtime_file::DeviceRuntimeFileGuard;

    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("run").join("device-ipc.runtime.json");

    // 1. Write v1 runtime file owned by instance-A, then overwrite with a foreign v2 minimal JSON
    //    (missing v1 required fields so v1 struct parsing fails). Drop MUST NOT delete it!
    let guard_a = DeviceRuntimeFileGuard::write_at(
        path.clone(),
        Path::new(r"\\.\pipe\test-a"),
        Uuid::new_v4(),
        "tok-a",
    )
    .expect("write guard A");
    let foreign_v2 = r#"{"schema_version":2,"runtime_instance":"instance-B","endpoint":"pipe-b"}"#;
    std::fs::write(&path, foreign_v2).expect("overwrite with foreign v2");
    drop(guard_a);
    assert!(
        path.exists(),
        "F10: guard Drop MUST fail closed and NEVER delete a foreign v2 runtime file"
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("read back"),
        foreign_v2
    );

    // 2. Guard whose file still matches its own runtime_instance IS deterministically removed on Drop!
    let guard_c = DeviceRuntimeFileGuard::write_at(
        path.clone(),
        Path::new(r"\\.\pipe\test-c"),
        Uuid::new_v4(),
        "tok-c",
    )
    .expect("write guard C");
    assert!(path.exists());
    drop(guard_c);
    assert!(
        !path.exists(),
        "F10: guard Drop MUST remove runtime file when runtime_instance matches"
    );
}

#[test]
fn wave3a_r2_f09_partial_source_failure_forget_does_not_resurrect_on_retry() {
    use divekit_devices::{DeviceStore as _, TomlConfigDeviceStore};

    let home = tempfile::tempdir().expect("home");
    let legacy_plugins = tempfile::tempdir().expect("plugins");
    let legacy_phone = tempfile::tempdir().expect("phone");
    let config_path = home.path().join("deskdive.toml");
    let store = TomlConfigDeviceStore::for_config_path(config_path.clone());

    let uu_dir = legacy_plugins.path().join("kiki-uu-remote");
    std::fs::create_dir_all(&uu_dir).expect("mkdir uu");
    let pve_path = uu_dir.join("pve-targets.json");
    std::fs::write(
        &pve_path,
        r#"{ "targets": [{ "sshHost": "pve-r2", "vmid": 206, "label": "Retry PVE" }] }"#,
    )
    .expect("write pve");
    std::fs::write(
        legacy_phone.path().join("selected-device.json"),
        r#"{ "id": "PHONE_PARTIAL_01", "platform": "android" }"#,
    )
    .expect("write phone");

    // 1. Exclusively lock PVE source while phone source is readable.
    #[cfg(windows)]
    let _pve_lock = {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&pve_path)
            .expect("lock pve-targets.json")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&pve_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
    }

    let first = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
        &store,
    );
    assert!(first.recoverable_failure, "PVE read failure must be recoverable: {first:?}");
    assert!(!first.marker_written, "partial marker must not claim completed: {first:?}");
    assert!(
        first.imported_keys.iter().any(|k| k == "phone:PHONE_PARTIAL_01"),
        "readable phone source should import on boot 1: {first:?}"
    );

    // 2. User explicitly forgets the migrated phone BEFORE PVE becomes readable.
    assert!(store.remove_device("phone:PHONE_PARTIAL_01").expect("forget phone"));

    // 3. Unlock PVE source and retry -> MUST import PVE, seal marker, and NEVER resurrect phone!
    #[cfg(windows)]
    drop(_pve_lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&pve_path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
    }

    let second = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        Some(legacy_plugins.path()),
        Some(legacy_phone.path()),
        &store,
    );
    assert!(
        !second.recoverable_failure && second.marker_written,
        "retry after unlock must seal marker: {second:?}"
    );
    assert!(
        second.imported_keys.iter().any(|k| k == "pve:pve-r2:206"),
        "retry must import previously blocked PVE target: {second:?}"
    );
    let saved = store.load_devices().expect("load devices");
    assert!(
        saved.iter().any(|d| d.key == "pve:pve-r2:206"),
        "PVE target must be persisted"
    );
    assert!(
        !saved.iter().any(|d| d.key == "phone:PHONE_PARTIAL_01"),
        "F09: phone forgotten during partial migration MUST NOT resurrect on retry: {saved:?}"
    );
}

#[test]
fn wave3a_r2_f09_marker_lock_contention_aborts_before_import() {
    use divekit_devices::{DeviceStore as _, TomlConfigDeviceStore};

    let home = tempfile::tempdir().expect("home");
    let legacy_phone = tempfile::tempdir().expect("phone");
    let config_path = home.path().join("deskdive.toml");
    let store = TomlConfigDeviceStore::for_config_path(config_path.clone());
    std::fs::write(
        legacy_phone.path().join("selected-device.json"),
        r#"{ "id": "PHONE_LOCK_02", "platform": "android" }"#,
    )
    .expect("write phone");

    let marker_path = home.path().join("run").join("legacy-import.v1.json");
    std::fs::create_dir_all(marker_path.parent().unwrap()).expect("mkdir run");

    // Hold an exclusive lock on the marker lockfile (`legacy-import.v1.json.lock`) before migration.
    let marker_lock_path = home.path().join("run").join("legacy-import.v1.json.lock");
    #[cfg(windows)]
    let _held_lock = {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&marker_lock_path)
            .expect("exclusively lock marker lockfile")
    };
    #[cfg(unix)]
    let _held_lock = divekit_contract::atomic_file::lock_path(&marker_path).expect("lock marker");

    let blocked = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        None,
        Some(legacy_phone.path()),
        &store,
    );
    assert!(
        blocked.recoverable_failure && !blocked.marker_written,
        "F09: marker lock contention must abort cleanly: {blocked:?}"
    );
    assert!(
        blocked.imported_keys.is_empty(),
        "F09: marker lock contention MUST import 0 records before lock is acquired: {blocked:?}"
    );
    assert!(
        store.load_devices().expect("load").is_empty(),
        "F09: deskdive.toml MUST remain untouched when marker lock fails"
    );

    drop(_held_lock);

    let ok = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        None,
        Some(legacy_phone.path()),
        &store,
    );
    assert!(!ok.recoverable_failure && ok.marker_written);
    assert!(ok.imported_keys.iter().any(|k| k == "phone:PHONE_LOCK_02"));

    assert!(store.remove_device("phone:PHONE_LOCK_02").expect("forget"));
    let after = kiki_dive_cli::legacy_migration::migrate_legacy_ledgers_once_with_dirs(
        &config_path,
        None,
        Some(legacy_phone.path()),
        &store,
    );
    assert!(after.already_imported);
    assert!(store.load_devices().expect("load").is_empty());
}
