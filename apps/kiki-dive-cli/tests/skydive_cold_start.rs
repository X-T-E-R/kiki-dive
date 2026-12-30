//! Windowless, bounded cold-start checks for `kikidive skydive` with isolated
//! config, IPC, lock and loopback HTTP fixtures.

use std::cell::Cell;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

mod support;
use support::{HttpFixture, MockHttpResponse, isolated_home, unique_pipe};

const SAFE_CONFIG: &str = r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"

[skydive]
access_method = "relay"
primary_dot_lookup = false

[tools.permissions.skydive]
ego_browser = false
android_device = false
mcp_external_tools = false
desktop_input = true
window_list = false
send_user_message = false
send_artifact = false
"#;

fn force_kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn read_bytes(mut reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    bytes
}

fn run_bounded(mut command: Command, timeout: Duration) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let stdout_reader = std::thread::spawn(move || read_bytes(stdout));
    let stderr_reader = std::thread::spawn(move || read_bytes(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            force_kill_pid(pid);
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {timeout:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: stdout_reader.join().unwrap_or_default(),
        stderr: stderr_reader.join().unwrap_or_default(),
    })
}

fn describe(output: &Output) -> String {
    format!(
        "exit={:?} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn parse_json(output: &Output, label: &str) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{label}: invalid JSON ({error}): {}", describe(output)))
}

fn ok_json(output: &Output, label: &str) -> Value {
    assert!(output.status.success(), "{label} failed: {}", describe(output));
    parse_json(output, label)
}

fn error_json(output: &Output, label: &str) -> Value {
    assert!(!output.status.success(), "{label} succeeded: {}", describe(output));
    parse_json(output, label)
}

fn assert_visible_failure(output: &Output, label: &str) {
    let value = error_json(output, label);
    assert_eq!(value["ok"], false, "{label}: {value}");
    assert_ne!(value["error"], "e1_unreachable", "{label}: {}", describe(output));
    assert!(
        !value["detail"].as_str().unwrap_or_default().trim().is_empty(),
        "{label}: missing detail: {value}"
    );
}

struct Fixture {
    root: tempfile::TempDir,
    config: PathBuf,
    endpoint: PathBuf,
    pid: Cell<Option<u32>>,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = tempfile::tempdir().expect("temp root");
        let config = root.path().join("config.toml");
        std::fs::write(&config, SAFE_CONFIG).expect("write config");
        std::fs::create_dir_all(root.path().join("bus")).expect("bus dir");
        std::fs::create_dir_all(root.path().join("locks")).expect("locks dir");
        Self {
            root,
            config,
            endpoint: unique_pipe(label),
            pid: Cell::new(None),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kikidive"));
        isolated_home(&mut command, self.root.path());
        command
            .env("KIKI_CUA_BUS_DIR", self.root.path().join("bus"))
            .env("RUSTCUA_LOCK_DIR", self.root.path().join("locks"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env_remove("KIKIDIVE_HOME")
            .env_remove("RUSTCUA_CONFIG_DIR")
            .env_remove("RUSTCUA_IPC_ENDPOINT")
            .env_remove("KIKI_CUA_SKYDIVE_ENDPOINT")
            .env_remove("CPR_SKYDIVE_CLIENT_KEY")
            .arg("--ipc-endpoint")
            .arg(&self.endpoint)
            .arg("--config")
            .arg(&self.config);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command();
        command.args(args);
        run_bounded(command, Duration::from_secs(30))
            .unwrap_or_else(|error| panic!("kikidive {args:?}: {error}"))
    }

    fn connect(&self, key: Option<&str>, endpoint: &str) -> Output {
        let mut command = self.command();
        if let Some(key) = key {
            command.env("CPR_SKYDIVE_CLIENT_KEY", key);
        }
        command
            .args([
                "--json",
                "skydive",
                "connect",
                "--media-mode",
                "direct",
                "--headless",
                "--endpoint",
            ])
            .arg(endpoint);
        run_bounded(command, Duration::from_secs(30))
            .unwrap_or_else(|error| panic!("skydive connect: {error}"))
    }

    fn assert_absent(&self, label: &str) {
        let out = self.run(&["--json", "daemon", "status"]);
        assert_eq!(out.status.code(), Some(4), "{label}: {}", describe(&out));
    }

    fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let mut status = self.command();
            status.args(["--json", "daemon", "status"]);
            if let Ok(out) = run_bounded(status, Duration::from_secs(3))
                && out.status.code() == Some(4)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop_and_wait(&self) {
        let stop = self.run(&["--json", "daemon", "stop"]);
        assert!(stop.status.success(), "daemon stop failed: {}", describe(&stop));
        assert!(
            self.wait_stopped(Duration::from_secs(5)),
            "daemon still answers after stop"
        );
        self.pid.set(None);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let mut stop = self.command();
        stop.args(["--json", "daemon", "stop"]);
        let _ = run_bounded(stop, Duration::from_secs(5));
        if !self.wait_stopped(Duration::from_secs(3)) {
            if let Some(pid) = self.pid.get() {
                force_kill_pid(pid);
            }
        }
    }
}

fn status(fixture: &Fixture) -> (Value, u32) {
    let out = fixture.run(&["--json", "skydive", "status"]);
    let value = ok_json(&out, "skydive status");
    assert_eq!(
        value["service"]["reachable"], true,
        "service not reachable: {value}"
    );
    let pid = value["service"]["instance"]["pid"]
        .as_u64()
        .expect("status instance pid");
    let pid = u32::try_from(pid).expect("pid fits u32");
    assert!(pid > 0);
    fixture.pid.set(Some(pid));
    (value, pid)
}

#[test]
fn skydive_status_cold_is_read_only_and_reports_not_running() {
    let fixture = Fixture::new("skydive-status-cold");
    fixture.assert_absent("cold status precondition");

    let cold = fixture.run(&["--json", "skydive", "status"]);
    let value = ok_json(&cold, "cold skydive status");
    assert_eq!(value["client_module"], "cua_brain::skydive");
    assert!(value["credential_present"].is_boolean());
    assert_eq!(
        value["service"]["reachable"], false,
        "cold status started E1: {value}"
    );
    fixture.assert_absent("after cold JSON status");

    let text = fixture.run(&["skydive", "status"]);
    assert!(
        text.status.success(),
        "cold text status failed: {}",
        describe(&text)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("credential_present"),
        "missing credential line: {stdout}"
    );
    assert!(
        stdout.contains("media_modes        direct, cpr_relay"),
        "missing media modes: {stdout}"
    );
    assert!(
        stdout.contains("service            not running"),
        "missing not-running service line: {stdout}"
    );
    fixture.assert_absent("after cold text status");
}

#[test]
fn skydive_connect_cold_start_launches_daemon_before_e1_probe() {
    let fixture = Fixture::new("skydive-connect-cold");
    fixture.assert_absent("cold connect precondition");
    let key = "cpr-sentinel-cold-start-connect-4a7c";
    let http = HttpFixture::start(|request| {
        if request.method == "POST" && request.path == "/realtime/sd" {
            MockHttpResponse::json(
                201,
                serde_json::json!({
                    "session": {"id": "rtc_cold_start_mismatch"},
                    "transport": {"type": "webrtc", "sdp": "v=0\r\nanswer-sdp"}
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, serde_json::json!({"error": {"code": "not_found"}}))
        }
    });

    let cold = fixture.connect(Some(key), &http.base_url);
    let cold_json = error_json(&cold, "cold connect");
    assert_eq!(cold_json["ok"], false);
    assert_eq!(cold_json["error"], "skydive_media_mode_mismatch", "{cold_json}");
    assert!(
        !describe(&cold).contains(key),
        "connect output leaked credential: {}",
        describe(&cold)
    );
    let requests = http.requests();
    assert_eq!(requests.len(), 1, "cold connect POSTs: {requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/realtime/sd");
    assert_eq!(requests[0].header("x-cpr-skydive-media-mode"), Some("direct"));
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {key}").as_str())
    );
    let (_, pid) = status(&fixture);

    let warm = fixture.connect(Some(key), &http.base_url);
    let warm_json = error_json(&warm, "warm connect");
    assert_eq!(warm_json["error"], "skydive_media_mode_mismatch");
    assert_eq!(http.request_count(), 2, "warm connect must reach P1 again");
    let (_, warm_pid) = status(&fixture);
    assert_eq!(warm_pid, pid, "warm connect restarted daemon");
    fixture.stop_and_wait();

    std::fs::write(
        &fixture.config,
        SAFE_CONFIG.replace("desktop_input = true", "desktop_input = false"),
    )
    .expect("disable desktop input");
    let without_e1 = fixture.connect(Some(key), &http.base_url);
    let third = error_json(&without_e1, "connect without desktop input");
    assert_eq!(third["error"], "skydive_media_mode_mismatch");
    assert_eq!(http.request_count(), 3, "no-desktop connect must reach P1");
    fixture.assert_absent("connect without desktop input");
}

#[test]
fn skydive_auto_launch_failure_is_visible_and_status_is_read_only() {
    let fixture = Fixture::new("skydive-launch-fail");
    let config_dir = fixture.root.path().join(".kikidive");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(config_dir.join("run"), b"blocked").expect("block run dir");

    let key = "cpr-sentinel-cold-start-fail-9b2e";
    let connect = fixture.connect(Some(key), "http://127.0.0.1:9");
    assert_visible_failure(&connect, "connect launch failure");

    let status_out = fixture.run(&["--json", "skydive", "status"]);
    let status_json = ok_json(&status_out, "status after failed auto-launch");
    assert_eq!(status_json["client_module"], "cua_brain::skydive");
    assert!(status_json["credential_present"].is_boolean());
    assert!(status_json["media_modes"].is_array());
    assert_eq!(
        status_json["service"]["reachable"], false,
        "failed launch must not make status imply E1 is reachable: {status_json}"
    );

    fixture.assert_absent("after failed auto-launch");
}

#[test]
fn skydive_invalid_bearer_fails_before_starting_daemon() {
    let fixture = Fixture::new("skydive-invalid-bearer");
    fixture.assert_absent("cold invalid-bearer precondition");

    let connect = fixture.connect(Some("Bearer sk-embedded"), "http://127.0.0.1:9");
    let json = error_json(&connect, "invalid-bearer connect");
    assert_eq!(json["ok"], false);
    assert_eq!(json["error"], "invalid_skydive_credential");
    fixture.assert_absent("after invalid-bearer connect");
}

#[test]
fn non_e1_skydive_subcommands_stay_daemon_free() {
    let fixture = Fixture::new("skydive-non-e1");
    fixture.assert_absent("cold non-E1 precondition");

    let usage = fixture.run(&[
        "--json",
        "skydive",
        "usage",
        "--local-ledger",
        "--days",
        "1",
    ]);
    let usage_json = ok_json(&usage, "local-ledger usage");
    assert_eq!(usage_json["days"], 1);
    assert!(
        usage_json["usage"].is_object(),
        "usage payload missing: {usage_json}"
    );
    fixture.assert_absent("after local-ledger usage");

    let trace = fixture.root.path().join("empty-trace.jsonl");
    std::fs::write(&trace, b"").expect("write empty trace");
    let trace_arg = trace.to_str().expect("utf8 trace");
    let replay = fixture.run(&[
        "--json",
        "skydive",
        "replay",
        trace_arg,
        "--dry-run",
        "--headless",
    ]);
    let replay_json = ok_json(&replay, "dry-run replay");
    assert_eq!(replay_json["lines_total"], 0);
    fixture.assert_absent("after dry-run replay");

    std::fs::write(&trace, r#"{"type":"session.closed","reason":"server_closed"}"#)
        .expect("write input-free trace");
    let live_replay = fixture.run(&["--json", "skydive", "replay", trace_arg, "--headless"]);
    let failure = error_json(&live_replay, "replay without daemon");
    assert_eq!(failure["error"], "e1_unreachable");
    fixture.assert_absent("after non-dry-run replay");

    let missing = fixture.connect(None, "http://127.0.0.1:9");
    let missing_json = error_json(&missing, "missing-credential connect");
    assert_eq!(missing_json["ok"], false);
    assert_eq!(missing_json["error"], "skydive_credential_missing");
    fixture.assert_absent("after missing-credential connect");
}
