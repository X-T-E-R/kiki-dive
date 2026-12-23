//! Real-binary integration tests for the CUA-style CLI subcommands
//! (`targets`, `observe`, `act`, `windows`) and the `kikidive` binary alias.

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};

mod support;
use support::{
    CoreDaemonFixture, FormBDaemon, HttpFixture, MockHttpResponse, binary, non_blank_frame,
    shared_app_configs, unique_pipe,
};

fn kikidive_binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_kikidive"))
}

fn configure_isolated_cli(command: &mut Command, home: &std::path::Path, bus_dir: &std::path::Path) {
    command
        .env("KIKIDIVE_HOME", home)
        .env("KIKI_CUA_BUS_DIR", bus_dir);
}

fn tiny_valid_png_base64() -> String {
    let img = image::RgbaImage::from_fn(32, 24, |x, y| {
        image::Rgba([(x * 8) as u8, (y * 10) as u8, 128, 255])
    });
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode test PNG");
    BASE64_STANDARD.encode(&out)
}

fn write_provider_lease(bus_dir: &std::path::Path, endpoint: &str, token: &str) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    let lease = json!({
        "protocol": "kiki.cua.provider.v1",
        "providerId": "mock-uu-provider",
        "displayName": "Mock Remote Provider",
        "pid": std::process::id(),
        "endpoint": endpoint,
        "authToken": token,
        "startedAtMs": now_ms,
        "updatedAtMs": now_ms,
        "ttlMs": 60_000,
        "capabilities": ["screenshot", "click", "type", "key", "takeover"]
    });
    std::fs::create_dir_all(bus_dir).expect("create bus dir");
    std::fs::write(
        bus_dir.join("mock-uu-provider.json"),
        serde_json::to_vec_pretty(&lease).expect("serialize lease"),
    )
    .expect("write lease");
}

#[test]
fn both_rust_cua_and_kikidive_binaries_expose_cua_subcommands_and_help() {
    for (label, mut cmd) in [("rust-cua", binary()), ("kikidive", kikidive_binary())] {
        let output = cmd.arg("--help").output().expect("run --help");
        assert!(
            output.status.success(),
            "{label} --help failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for sub in [
            "targets", "observe", "act", "windows", "run", "skydive", "doctor", "mcp", "daemon",
        ] {
            assert!(
                stdout.contains(sub),
                "{label} --help missing subcommand {sub}: {stdout}"
            );
        }
    }

    let sub_helps: &[(&[&str], &[&str])] = &[
        (&["targets", "--help"], &["list", "select", "takeover"]),
        (
            &["observe", "--help"],
            &["--target", "--zoom", "--overlay", "--max-width", "--out", "--a11y"],
        ),
        (
            &["act", "--help"],
            &[
                "--target",
                "--actions",
                "--click",
                "--type",
                "--key",
                "--scroll",
                "--observe-after",
                "--settle-ms",
                "--zoom-relative",
                "--out",
            ],
        ),
        (&["windows", "--help"], &["list", "focus", "restore"]),
        (&["windows", "list", "--help"], &["--query"]),
        (&["windows", "focus", "--help"], &["--hwnd", "--pin-target"]),
        (&["windows", "restore", "--help"], &["--hwnd", "--pin-target"]),
    ];
    for (args, needles) in sub_helps {
        let output = kikidive_binary()
            .args(*args)
            .output()
            .expect("run kikidive subcommand help");
        assert!(
            output.status.success(),
            "kikidive {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for needle in *needles {
            assert!(
                stdout.contains(needle),
                "kikidive {args:?} help missing {needle}: {stdout}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn targets_select_takeover_and_act_guard_work_against_isolated_home_and_e1() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("empty bus dir");

    // 1. targets list --json
    let mut list_cmd = kikidive_binary();
    configure_isolated_cli(&mut list_cmd, home.path(), bus_dir.path());
    let output = list_cmd
        .args(["--json", "targets", "list", "--ipc-endpoint"])
        .arg(&e1.endpoint)
        .output()
        .expect("run targets list");
    assert!(
        output.status.success(),
        "targets list failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let listed: Value = serde_json::from_slice(&output.stdout).expect("targets list JSON");
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["selected_target"], "local:primary");
    assert_eq!(listed["takeover_active"], false);

    // 2. targets select local:monitor-0 persists cli-target.json
    let mut select_cmd = kikidive_binary();
    configure_isolated_cli(&mut select_cmd, home.path(), bus_dir.path());
    let output = select_cmd
        .args([
            "--json",
            "targets",
            "select",
            "local:monitor-0",
            "--ipc-endpoint",
        ])
        .arg(&e1.endpoint)
        .output()
        .expect("run targets select");
    assert!(
        output.status.success(),
        "targets select failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let selected: Value = serde_json::from_slice(&output.stdout).expect("select JSON");
    assert_eq!(selected["ok"], true);
    assert_eq!(selected["selected_target"], "local:monitor-0");
    let state_file = home.path().join("run").join("cli-target.json");
    assert!(state_file.exists(), "cli-target.json should be persisted");

    // 3. targets takeover on -> status -> act refuses with human_takeover_active
    let mut on_cmd = kikidive_binary();
    configure_isolated_cli(&mut on_cmd, home.path(), bus_dir.path());
    let output = on_cmd
        .args([
            "--json",
            "targets",
            "takeover",
            "on",
            "--reason",
            "operator_review",
            "--ipc-endpoint",
        ])
        .arg(&e1.endpoint)
        .output()
        .expect("run takeover on");
    assert!(output.status.success());
    let on_val: Value = serde_json::from_slice(&output.stdout).expect("takeover on JSON");
    assert_eq!(on_val["takeover_active"], true);

    let mut act_cmd = kikidive_binary();
    configure_isolated_cli(&mut act_cmd, home.path(), bus_dir.path());
    let output = act_cmd
        .args([
            "--json",
            "act",
            "--click",
            "500,500",
            "--ipc-endpoint",
        ])
        .arg(&e1.endpoint)
        .output()
        .expect("run act under takeover");
    assert!(!output.status.success(), "act must fail when takeover is active");
    let refused: Value = serde_json::from_slice(&output.stdout).expect("refusal JSON");
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"], "human_takeover_active");

    // 4. targets takeover off clears lock
    let mut off_cmd = kikidive_binary();
    configure_isolated_cli(&mut off_cmd, home.path(), bus_dir.path());
    let output = off_cmd
        .args(["--json", "targets", "takeover", "off", "--ipc-endpoint"])
        .arg(&e1.endpoint)
        .output()
        .expect("run takeover off");
    assert!(output.status.success());
    let off_val: Value = serde_json::from_slice(&output.stdout).expect("takeover off JSON");
    assert_eq!(off_val["takeover_active"], false);

    // 5. observe against E1 CoreDaemonFixture writes valid PNG with zoom + grid
    let probe_png = home.path().join("zoom-grid.png");
    let mut obs_cmd = kikidive_binary();
    configure_isolated_cli(&mut obs_cmd, home.path(), bus_dir.path());
    let output = obs_cmd
        .args([
            "--json",
            "observe",
            "--zoom",
            "100,100,500,500",
            "--overlay",
            "grid",
            "--max-width",
            "400",
            "--out",
        ])
        .arg(&probe_png)
        .arg("--ipc-endpoint")
        .arg(&e1.endpoint)
        .output()
        .expect("run observe");
    assert!(
        output.status.success(),
        "observe failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let obs_val: Value = serde_json::from_slice(&output.stdout).expect("observe JSON");
    assert_eq!(obs_val["ok"], true);
    assert_eq!(obs_val["coord_space"], "normalized_1000");
    assert_eq!(obs_val["image_width"], 400);
    assert!(probe_png.exists(), "observe must write PNG to --out");
    let decoded = image::open(&probe_png).expect("saved PNG must decode cleanly");
    assert_eq!(decoded.width(), 400);

    e1.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_provider_bus_targets_observe_act_and_takeover_fail_closed() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");
    let token = "mock-bus-token-1234567890abcdef";
    let png_b64 = tiny_valid_png_base64();
    let takeover_state = Arc::new(Mutex::new(false));
    let takeover_for_srv = Arc::clone(&takeover_state);

    let provider = HttpFixture::start(move |req| {
        if req.header("authorization") != Some(&format!("Bearer {token}")) {
            return MockHttpResponse::json(401, json!({"ok": false, "error": "unauthorized"}));
        }
        let is_takeover = *takeover_for_srv.lock().expect("lock");
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => MockHttpResponse::json(
                200,
                json!({"ok": true, "providerId": "mock-uu-provider", "updatedAtMs": 1}),
            ),
            ("GET", "/v1/targets") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "targets": [{
                        "id": "uu:99001",
                        "providerId": "mock-uu-provider",
                        "transport": "uu-win32",
                        "label": "Remote Lab PC",
                        "online": true,
                        "state": "active",
                        "takeoverActive": is_takeover,
                        "controlledBy": if is_takeover { "human" } else { "agent" },
                        "dimensions": { "width": 1920, "height": 1080, "scaleFactor": 1.0 },
                        "capabilities": ["screenshot", "click", "type", "key"]
                    }]
                }),
            ),
            ("POST", "/v1/observe") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "targetId": "uu:99001",
                    "mimeType": "image/png",
                    "imageBase64": png_b64,
                    "imageSize": { "width": 32, "height": 24 },
                    "logicalSize": { "width": 1920, "height": 1080 }
                }),
            ),
            ("POST", "/v1/act") => {
                if is_takeover {
                    MockHttpResponse::json(
                        409,
                        json!({
                            "ok": false,
                            "targetId": "uu:99001",
                            "code": "human_takeover_active",
                            "takeoverActive": true,
                            "message": "human takeover engaged on uu:99001"
                        }),
                    )
                } else {
                    MockHttpResponse::json(
                        200,
                        json!({
                            "ok": true,
                            "targetId": "uu:99001",
                            "executed": 1
                        }),
                    )
                }
            }
            ("POST", "/v1/takeover") => {
                let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
                let active = body["active"].as_bool().unwrap_or(false);
                *takeover_for_srv.lock().expect("lock") = active;
                MockHttpResponse::json(
                    200,
                    json!({
                        "ok": true,
                        "targetId": "uu:99001",
                        "takeoverActive": active,
                        "controlledBy": if active { "human" } else { "agent" }
                    }),
                )
            }
            _ => MockHttpResponse::json(404, json!({"ok": false, "error": "not_found"})),
        }
    });
    write_provider_lease(bus_dir.path(), &provider.base_url, token);

    // 1. targets list discovers remote uu:99001
    let mut list_cmd = kikidive_binary();
    configure_isolated_cli(&mut list_cmd, home.path(), bus_dir.path());
    let output = list_cmd
        .args(["--json", "targets", "list", "--ipc-endpoint"])
        .arg(&e1.endpoint)
        .output()
        .expect("targets list");
    assert!(output.status.success());
    let listed: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let targets = listed["targets"].as_array().expect("targets array");
    assert!(
        targets.iter().any(|t| t["id"] == "uu:99001" && t["kind"] == "remote_desktop"),
        "expected remote uu:99001 in {listed}"
    );

    // 2. observe remote target writes PNG
    let remote_png = home.path().join("remote.png");
    let mut obs_cmd = kikidive_binary();
    configure_isolated_cli(&mut obs_cmd, home.path(), bus_dir.path());
    let output = obs_cmd
        .args([
            "--json",
            "observe",
            "--target",
            "uu:99001",
            "--out",
        ])
        .arg(&remote_png)
        .arg("--ipc-endpoint")
        .arg(&e1.endpoint)
        .output()
        .expect("remote observe");
    assert!(
        output.status.success(),
        "remote observe failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let obs: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(obs["ok"], true);
    assert_eq!(obs["target"], "uu:99001");
    assert_eq!(obs["image_width"], 32);
    assert_eq!(obs["screen_width"], 1920);
    assert!(remote_png.exists());

    // 3. act remote target with --observe-after succeeds and saves PNG
    let after_png = home.path().join("remote-after.png");
    let mut act_cmd = kikidive_binary();
    configure_isolated_cli(&mut act_cmd, home.path(), bus_dir.path());
    let output = act_cmd
        .args([
            "--json",
            "act",
            "--target",
            "uu:99001",
            "--click",
            "500,500",
            "--observe-after",
            "--settle-ms",
            "0",
            "--out",
        ])
        .arg(&after_png)
        .arg("--ipc-endpoint")
        .arg(&e1.endpoint)
        .output()
        .expect("remote act");
    assert!(
        output.status.success(),
        "remote act failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let acted: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(acted["ok"], true);
    assert_eq!(acted["target"], "uu:99001");
    assert!(after_png.exists());

    // 4. Remote takeover on -> act fails closed with human_takeover_active (zero local fallback)
    let mut tk_cmd = kikidive_binary();
    configure_isolated_cli(&mut tk_cmd, home.path(), bus_dir.path());
    let output = tk_cmd
        .args([
            "--json",
            "targets",
            "takeover",
            "on",
            "--target",
            "uu:99001",
            "--ipc-endpoint",
        ])
        .arg(&e1.endpoint)
        .output()
        .expect("remote takeover on");
    assert!(output.status.success());

    let mut blocked_act = kikidive_binary();
    configure_isolated_cli(&mut blocked_act, home.path(), bus_dir.path());
    let output = blocked_act
        .args([
            "--json",
            "act",
            "--target",
            "uu:99001",
            "--key",
            "Enter",
            "--ipc-endpoint",
        ])
        .arg(&e1.endpoint)
        .output()
        .expect("remote act blocked");
    assert!(!output.status.success());
    let refused: Value = serde_json::from_slice(&output.stdout).expect("refusal JSON");
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"], "human_takeover_active");

    e1.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_01_and_p1_02_single_e1_writer_and_dry_run_vs_standard_receipts() {
    let dry_toml = r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#;
    let std_toml = r#"version = 1
local_only = true

[control]
execution_mode = "standard"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#;

    let (dry_app, _) = shared_app_configs(dry_toml);
    let dry_fake = Arc::new(deskdive::desktop::FakeDesktop::new());
    dry_fake
        .set_frame(non_blank_frame())
        .expect("seed dry frame");
    let dry_desktop: Arc<dyn deskdive::desktop::DesktopBackend> = dry_fake;
    let dry_daemon = FormBDaemon::start(&dry_app, dry_desktop).await;

    let (std_app, _) = shared_app_configs(std_toml);
    let std_fake = Arc::new(deskdive::desktop::FakeDesktop::new());
    std_fake
        .set_frame(non_blank_frame())
        .expect("seed std frame");
    let std_desktop: Arc<dyn deskdive::desktop::DesktopBackend> = std_fake;
    let std_daemon = FormBDaemon::start(&std_app, std_desktop).await;

    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");

    // 1. DryRun resident: JSON must report executed=0, planned=1, dry_run=true.
    let mut dry_json_cmd = kikidive_binary();
    configure_isolated_cli(&mut dry_json_cmd, home.path(), bus_dir.path());
    let output = dry_json_cmd
        .args([
            "--json",
            "act",
            "--actions",
            r#"[{"kind":"wait","durationMs":1}]"#,
            "--ipc-endpoint",
        ])
        .arg(&dry_daemon.endpoint)
        .output()
        .expect("run dry_run act json");
    assert!(
        output.status.success(),
        "dry_run act failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let dry_val: Value = serde_json::from_slice(&output.stdout).expect("dry JSON");
    assert_eq!(dry_val["ok"], true);
    assert_eq!(dry_val["executed"], 0);
    assert_eq!(dry_val["planned"], 1);
    assert_eq!(dry_val["dry_run"], true);
    assert_eq!(dry_val["execution"]["executed"], 0);
    assert_eq!(dry_val["execution"]["planned"], 1);
    assert_eq!(dry_val["execution"]["dry_run"], true);

    // Human-readable output for DryRun must NOT say "Executed 1".
    let mut dry_text_cmd = kikidive_binary();
    configure_isolated_cli(&mut dry_text_cmd, home.path(), bus_dir.path());
    let output = dry_text_cmd
        .args([
            "act",
            "--actions",
            r#"[{"kind":"wait","durationMs":1}]"#,
            "--ipc-endpoint",
        ])
        .arg(&dry_daemon.endpoint)
        .output()
        .expect("run dry_run act text");
    assert!(output.status.success());
    let dry_stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        dry_stdout.contains("Planned 1 action(s)") && !dry_stdout.contains("Executed 1"),
        "unexpected DryRun human output: {dry_stdout}"
    );

    // 2. Standard resident: same action reports executed=1, planned=0, dry_run=false.
    let mut std_json_cmd = kikidive_binary();
    configure_isolated_cli(&mut std_json_cmd, home.path(), bus_dir.path());
    let output = std_json_cmd
        .args([
            "--json",
            "act",
            "--actions",
            r#"[{"kind":"wait","durationMs":1}]"#,
            "--ipc-endpoint",
        ])
        .arg(&std_daemon.endpoint)
        .output()
        .expect("run standard act json");
    assert!(
        output.status.success(),
        "standard act failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let std_val: Value = serde_json::from_slice(&output.stdout).expect("standard JSON");
    assert_eq!(std_val["ok"], true);
    assert_eq!(std_val["executed"], 1);
    assert_eq!(std_val["planned"], 0);
    assert_eq!(std_val["dry_run"], false);
    assert_eq!(std_val["execution"]["executed"], 1);
    assert_eq!(std_val["execution"]["planned"], 0);

    dry_daemon.shutdown().await;
    std_daemon.shutdown().await;

    // 3. P1-01 cold start: no resident running -> `act` starts single resident via ensure_e1_service
    //    using `--config` (dry_run), NOT an embedded Standard writer!
    let cold_home = tempfile::tempdir().expect("cold home");
    let cold_lock = cold_home.path().join("locks");
    std::fs::create_dir_all(&cold_lock).expect("lock dir");
    let cold_cfg = cold_home.path().join("dry.toml");
    std::fs::write(&cold_cfg, dry_toml).expect("write dry config");
    let cold_pipe = unique_pipe("p1-cold-act");

    let mut cold_act = kikidive_binary();
    configure_isolated_cli(&mut cold_act, cold_home.path(), bus_dir.path());
    let output = cold_act
        .env("RUSTCUA_LOCK_DIR", &cold_lock)
        .arg("--json")
        .arg("--config")
        .arg(&cold_cfg)
        .arg("--ipc-endpoint")
        .arg(&cold_pipe)
        .args(["act", "--actions", r#"[{"kind":"wait","durationMs":1}]"#])
        .output()
        .expect("run cold-start act");
    assert!(
        output.status.success(),
        "cold-start act failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let cold_val: Value = serde_json::from_slice(&output.stdout).expect("cold act JSON");
    assert_eq!(cold_val["ok"], true);
    assert_eq!(
        cold_val["executed"], 0,
        "cold-start act must obey resident dry_run config, not bypass via embedded Standard writer: {cold_val}"
    );
    assert_eq!(cold_val["planned"], 1);
    assert_eq!(cold_val["dry_run"], true);

    // Confirm the single resident daemon is alive on cold_pipe, then stop it cleanly.
    let mut status_cmd = kikidive_binary();
    configure_isolated_cli(&mut status_cmd, cold_home.path(), bus_dir.path());
    let status_out = status_cmd
        .env("RUSTCUA_LOCK_DIR", &cold_lock)
        .arg("--json")
        .arg("--ipc-endpoint")
        .arg(&cold_pipe)
        .args(["daemon", "status"])
        .output()
        .expect("daemon status");
    assert!(
        status_out.status.success(),
        "resident should be running after cold-start act: {}{}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );

    let mut stop_cmd = kikidive_binary();
    configure_isolated_cli(&mut stop_cmd, cold_home.path(), bus_dir.path());
    let _ = stop_cmd
        .env("RUSTCUA_LOCK_DIR", &cold_lock)
        .arg("--ipc-endpoint")
        .arg(&cold_pipe)
        .args(["daemon", "stop"])
        .output();

    // 4. Remote `act` must NEVER start a local daemon on an unused pipe.
    let remote_bus = tempfile::tempdir().expect("remote bus");
    let token = "remote-no-daemon-token-123456";
    let provider = HttpFixture::start(move |req| {
        if req.header("authorization") != Some(&format!("Bearer {token}")) {
            return MockHttpResponse::json(401, json!({"ok": false}));
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => {
                MockHttpResponse::json(200, json!({"ok": true, "providerId": "mock-uu-provider"}))
            }
            ("GET", "/v1/targets") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "targets": [{
                        "id": "uu:no-local-daemon",
                        "providerId": "mock-uu-provider",
                        "transport": "uu-win32",
                        "label": "Remote Only",
                        "online": true,
                        "state": "active",
                        "takeoverActive": false,
                        "controlledBy": "agent",
                        "capabilities": ["click"]
                    }]
                }),
            ),
            ("POST", "/v1/act") => MockHttpResponse::json(
                200,
                json!({"ok": true, "targetId": "uu:no-local-daemon", "executed": 1}),
            ),
            _ => MockHttpResponse::json(404, json!({"ok": false})),
        }
    });
    write_provider_lease(remote_bus.path(), &provider.base_url, token);
    let unused_pipe = unique_pipe("p1-remote-never-starts");
    let mut remote_act = kikidive_binary();
    configure_isolated_cli(&mut remote_act, home.path(), remote_bus.path());
    let out = remote_act
        .arg("--json")
        .arg("--ipc-endpoint")
        .arg(&unused_pipe)
        .args([
            "act",
            "--target",
            "uu:no-local-daemon",
            "--actions",
            r#"[{"kind":"wait","durationMs":1}]"#,
        ])
        .output()
        .expect("remote act");
    assert!(out.status.success(), "remote act should succeed");
    let mut check_status = kikidive_binary();
    configure_isolated_cli(&mut check_status, home.path(), remote_bus.path());
    let check_out = check_status
        .arg("--json")
        .arg("--ipc-endpoint")
        .arg(&unused_pipe)
        .args(["daemon", "status"])
        .output()
        .expect("check unused pipe status");
    assert!(
        !check_out.status.success(),
        "remote act must not start a local daemon on unused_pipe"
    );
}

#[test]
fn p1_04_json_clap_errors_and_run_headless_unconfigured_route() {
    // 1. Both binaries emit valid JSON on stdout and exit 2 on clap parse errors with --json.
    for (label, mut cmd) in [("kikidive", kikidive_binary()), ("rust-cua", binary())] {
        let output = cmd
            .args(["--json", "observe", "--zoom", "bad"])
            .output()
            .expect("run bad zoom");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label} expected exit 2, got {:?}",
            output.status.code()
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "{label} --json clap failure must emit JSON on stdout ({err}); stdout={:?}, stderr={:?}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"], "usage");
    }

    // 2. `run --json --prompt ... --headless` with no configured model route cold-starts headless
    //    and returns explicit machine JSON error (`model_route_unconfigured`, exit 3) instead of
    //    falling into interactive console mode with exit 0.
    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");
    let lock_dir = home.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let cfg = home.path().join("noroute.toml");
    std::fs::write(
        &cfg,
        r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#,
    )
    .expect("write cfg");
    let pipe = unique_pipe("p1-run-headless");
    let mut run_cmd = kikidive_binary();
    configure_isolated_cli(&mut run_cmd, home.path(), bus_dir.path());
    let output = run_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--json")
        .arg("--config")
        .arg(&cfg)
        .arg("--ipc-endpoint")
        .arg(&pipe)
        .args(["run", "--prompt", "check status", "--headless"])
        .output()
        .expect("run headless unconfigured");
    assert_eq!(
        output.status.code(),
        Some(3),
        "expected exit 3 (Config), got {:?}, stdout={}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("JSON error");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error"], "model_route_unconfigured");

    let mut stop_cmd = kikidive_binary();
    configure_isolated_cli(&mut stop_cmd, home.path(), bus_dir.path());
    let _ = stop_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--ipc-endpoint")
        .arg(&pipe)
        .args(["daemon", "stop"])
        .output();
}

#[cfg(windows)]
#[test]
fn p1_03_windows_focus_refusal_and_restore_confirm_only_pin_on_success() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, IsIconic, MSG,
        PM_REMOVE, PeekMessageW, SW_MINIMIZE, ShowWindow, TranslateMessage, WS_DISABLED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MINIMIZE, WS_OVERLAPPEDWINDOW, WS_POPUP,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");
    let state_file = home.path().join("run").join("cli-target.json");

    // Create a disabled off-screen tool window that Windows will refuse to bring to foreground
    // without disturbing the user's active window.
    let class = wide("STATIC");
    let title = wide("kikidive-p1-03-unfocusable");
    // SAFETY: Standard Win32 CreateWindowExW on built-in STATIC class.
    let unfocusable: HWND = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_DISABLED,
            -3200,
            -3200,
            80,
            60,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    assert!(!unfocusable.is_null(), "failed to create test HWND");
    let unfocusable_hex = format!("0x{:X}", unfocusable as usize);

    // 1. Focus refusal must return ok=false, error=focus_denied, exit=5, and NOT pin cli-target.json.
    let mut focus_cmd = kikidive_binary();
    configure_isolated_cli(&mut focus_cmd, home.path(), bus_dir.path());
    let output = focus_cmd
        .args([
            "--json",
            "windows",
            "focus",
            "--hwnd",
            &unfocusable_hex,
            "--pin-target",
        ])
        .output()
        .expect("run windows focus");
    assert_eq!(
        output.status.code(),
        Some(5),
        "focus refusal must exit 5 (Blocked): stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let focus_val: Value = serde_json::from_slice(&output.stdout).expect("focus JSON");
    assert_eq!(focus_val["ok"], false);
    assert_eq!(focus_val["error"], "focus_denied");
    assert_eq!(focus_val["focused"], false);
    assert!(focus_val["pinned_target"].is_null());
    assert!(
        !state_file.exists(),
        "cli-target.json must NOT be written when focus is refused"
    );
    // Confirm the unfocusable test window never became foreground.
    // SAFETY: GetForegroundWindow is read-only.
    assert_ne!(unsafe { GetForegroundWindow() }, unfocusable);
    // SAFETY: Destroy test window created above.
    unsafe {
        DestroyWindow(unfocusable);
    }

    // 2. Minimized off-screen window on a thread:
    //    (a) While thread is NOT pumping messages, ShowWindowAsync cannot un-minimize ->
    //        restore must report ok=false, restore_not_confirmed, and NOT pin cli-target.json.
    //    (b) Once thread pumps messages, restore confirms !IsIconic -> ok=true, restored=true,
    //        and pins local:window:<hwnd> to cli-target.json.
    let pump_enabled = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let pump_flag = Arc::clone(&pump_enabled);
    let stop_flag = Arc::clone(&shutdown);
    let (tx, rx) = std::sync::mpsc::channel::<usize>();

    let handle = std::thread::spawn(move || {
        let cls = wide("STATIC");
        let ttl = wide("kikidive-p1-03-minimized");
        // SAFETY: Built-in STATIC class off-screen minimized window.
        let hwnd: HWND = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                cls.as_ptr(),
                ttl.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_MINIMIZE,
                -3200,
                -3200,
                120,
                80,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "failed to create minimized test HWND");
        // SAFETY: Ensure window starts iconic.
        unsafe {
            ShowWindow(hwnd, SW_MINIMIZE);
        }
        tx.send(hwnd as usize).expect("send hwnd");
        while !stop_flag.load(Ordering::Acquire) {
            if pump_flag.load(Ordering::Acquire) {
                let mut msg = std::mem::MaybeUninit::<MSG>::zeroed();
                // SAFETY: Standard thread message pump for our test window.
                unsafe {
                    while PeekMessageW(msg.as_mut_ptr(), std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0
                    {
                        let m = msg.assume_init();
                        TranslateMessage(&m);
                        DispatchMessageW(&m);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // SAFETY: Destroy window on owning thread.
        unsafe {
            DestroyWindow(hwnd);
        }
    });

    let raw_hwnd = rx.recv().expect("receive hwnd");
    let hwnd_hex = format!("0x{raw_hwnd:X}");

    // (a) Unpumped thread -> stays minimized -> restore must fail honestly and NOT pin.
    let mut stuck_restore = kikidive_binary();
    configure_isolated_cli(&mut stuck_restore, home.path(), bus_dir.path());
    let out_stuck = stuck_restore
        .args([
            "--json",
            "windows",
            "restore",
            "--hwnd",
            &hwnd_hex,
            "--pin-target",
        ])
        .output()
        .expect("run stuck restore");
    assert_eq!(
        out_stuck.status.code(),
        Some(5),
        "unconfirmed restore must exit 5: stdout={}, stderr={}",
        String::from_utf8_lossy(&out_stuck.stdout),
        String::from_utf8_lossy(&out_stuck.stderr)
    );
    let stuck_val: Value = serde_json::from_slice(&out_stuck.stdout).expect("stuck JSON");
    assert_eq!(stuck_val["ok"], false);
    assert_eq!(stuck_val["error"], "restore_not_confirmed");
    assert_eq!(stuck_val["restored"], false);
    assert!(stuck_val["pinned_target"].is_null());
    assert!(
        !state_file.exists(),
        "cli-target.json must NOT be written when restore is not confirmed"
    );

    // (b) Enable message pump -> restore confirms !IsIconic and pins local:window:<hwnd>.
    pump_enabled.store(true, Ordering::Release);
    let mut ok_restore = kikidive_binary();
    configure_isolated_cli(&mut ok_restore, home.path(), bus_dir.path());
    let out_ok = ok_restore
        .args([
            "--json",
            "windows",
            "restore",
            "--hwnd",
            &hwnd_hex,
            "--pin-target",
        ])
        .output()
        .expect("run confirmed restore");
    assert!(
        out_ok.status.success(),
        "confirmed restore should succeed: stdout={}, stderr={}",
        String::from_utf8_lossy(&out_ok.stdout),
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let ok_val: Value = serde_json::from_slice(&out_ok.stdout).expect("ok restore JSON");
    let expected_target = format!("local:window:{hwnd_hex}");
    assert_eq!(ok_val["ok"], true);
    assert_eq!(ok_val["restored"], true);
    assert_eq!(ok_val["window"]["minimized"], false);
    assert_eq!(ok_val["pinned_target"], expected_target);
    // Independent OS readback & persisted file readback.
    // SAFETY: IsIconic is read-only.
    assert_eq!(unsafe { IsIconic(raw_hwnd as HWND) }, 0);
    let saved_state: Value =
        serde_json::from_slice(&std::fs::read(&state_file).expect("read cli-target.json"))
            .expect("parse cli-target.json");
    assert_eq!(saved_state["selected_target"], expected_target);

    shutdown.store(true, Ordering::Release);
    handle.join().expect("join test window thread");
}

#[test]
fn p1_01_env_only_ipc_endpoint_cold_starts_and_probes_the_same_pipe() {
    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");
    let lock_dir = home.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let cfg = home.path().join("dry.toml");
    std::fs::write(
        &cfg,
        r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#,
    )
    .expect("write dry config");
    let pipe = unique_pipe("p1-env-only-ipc");

    // 1. Before cold start, daemon status via RUSTCUA_IPC_ENDPOINT only must exit 4.
    let mut pre_status = kikidive_binary();
    configure_isolated_cli(&mut pre_status, home.path(), bus_dir.path());
    let pre = pre_status
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .env("RUSTCUA_IPC_ENDPOINT", &pipe)
        .args(["--json", "daemon", "status"])
        .output()
        .expect("pre status");
    assert_eq!(
        pre.status.code(),
        Some(4),
        "expected unavailable exit 4 before cold start, got {:?}",
        pre.status.code()
    );

    // 2. Cold-start `act` with ONLY RUSTCUA_IPC_ENDPOINT (no --ipc-endpoint flag!) must finish
    //    promptly by probing the resolved env pipe, not hanging on the default pipe.
    let started = std::time::Instant::now();
    let mut cold_act = kikidive_binary();
    configure_isolated_cli(&mut cold_act, home.path(), bus_dir.path());
    let output = cold_act
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .env("RUSTCUA_IPC_ENDPOINT", &pipe)
        .arg("--json")
        .arg("--config")
        .arg(&cfg)
        .args(["act", "--actions", r#"[{"kind":"wait","durationMs":1}]"#])
        .output()
        .expect("run env-only cold-start act");
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "env-only cold-start act failed after {:?}: stdout={}, stderr={}",
        elapsed,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "env-only cold-start act took too long ({elapsed:?}); probe may have targeted wrong pipe"
    );
    let val: Value = serde_json::from_slice(&output.stdout).expect("cold act JSON");
    assert_eq!(val["ok"], true);
    assert_eq!(val["executed"], 0);
    assert_eq!(val["planned"], 1);
    assert_eq!(val["dry_run"], true);

    // 3. Independent daemon status via RUSTCUA_IPC_ENDPOINT sees the live resident.
    let mut live_status = kikidive_binary();
    configure_isolated_cli(&mut live_status, home.path(), bus_dir.path());
    let status_out = live_status
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .env("RUSTCUA_IPC_ENDPOINT", &pipe)
        .args(["--json", "daemon", "status"])
        .output()
        .expect("live status");
    assert!(
        status_out.status.success(),
        "resident must be reachable via RUSTCUA_IPC_ENDPOINT: stdout={}, stderr={}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );

    // 4. Stop the isolated resident cleanly and verify exit 4 afterwards.
    let mut stop_cmd = kikidive_binary();
    configure_isolated_cli(&mut stop_cmd, home.path(), bus_dir.path());
    let stop_out = stop_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .env("RUSTCUA_IPC_ENDPOINT", &pipe)
        .args(["--json", "daemon", "stop"])
        .output()
        .expect("daemon stop");
    assert!(stop_out.status.success(), "daemon stop should succeed");

    for _ in 0..20 {
        let mut post_status = kikidive_binary();
        configure_isolated_cli(&mut post_status, home.path(), bus_dir.path());
        let post = post_status
            .env("RUSTCUA_LOCK_DIR", &lock_dir)
            .env("RUSTCUA_IPC_ENDPOINT", &pipe)
            .args(["--json", "daemon", "status"])
            .output()
            .expect("post status");
        if post.status.code() == Some(4) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("isolated resident daemon did not shut down cleanly");
}

#[test]
fn p1_01_invalid_local_action_rejects_before_starting_resident() {
    let home = tempfile::tempdir().expect("temp home");
    let bus_dir = tempfile::tempdir().expect("bus dir");
    let lock_dir = home.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("lock dir");
    let cfg = home.path().join("dry.toml");
    std::fs::write(
        &cfg,
        r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#,
    )
    .expect("write dry config");
    let pipe = unique_pipe("p1-invalid-no-daemon");

    let invalid_cases: &[(&[&str], &str)] = &[
        (
            &["act", "--actions", r#"[{"kind":"wait","durationMs":10001}]"#],
            "usage",
        ),
        (
            &["act", "--actions", r#"[{"kind":"click","x":1500,"y":500}]"#],
            "usage",
        ),
        (
            &["act", "--click", "500,500", "--zoom-relative"],
            "stale_zoom_context",
        ),
    ];

    for (args, expected_code) in invalid_cases {
        let mut cmd = kikidive_binary();
        configure_isolated_cli(&mut cmd, home.path(), bus_dir.path());
        let output = cmd
            .env("RUSTCUA_LOCK_DIR", &lock_dir)
            .arg("--json")
            .arg("--config")
            .arg(&cfg)
            .arg("--ipc-endpoint")
            .arg(&pipe)
            .args(*args)
            .output()
            .expect("run invalid local act");
        assert_eq!(
            output.status.code(),
            Some(2),
            "case {args:?} must exit 2 (Usage): stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).expect("JSON error");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error"], *expected_code);

        // Confirm NO resident daemon was started on `pipe`.
        let mut status_cmd = kikidive_binary();
        configure_isolated_cli(&mut status_cmd, home.path(), bus_dir.path());
        let status_out = status_cmd
            .env("RUSTCUA_LOCK_DIR", &lock_dir)
            .arg("--json")
            .arg("--ipc-endpoint")
            .arg(&pipe)
            .args(["daemon", "status"])
            .output()
            .expect("check daemon status");
        assert_eq!(
            status_out.status.code(),
            Some(4),
            "invalid local action {args:?} must not spawn a stray resident daemon; status stdout={}",
            String::from_utf8_lossy(&status_out.stdout)
        );
    }
}
