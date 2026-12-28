//! Real-binary checks for the unified `rust-cua` CLI and single E1 routing.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskdive::control::SessionState;
use deskdive::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryDisposition, HistoryPoint, HistorySteps, HistoryVersion,
};
use deskdive::telemetry::{
    HistoryRecord, HistoryStep, JsonlLedger, TelemetryEvent, TelemetrySink,
};
use rust_cua::replay::{E1ClientRoute, route_to_e1_service};
use uuid::Uuid;

mod support;
use support::{CoreDaemonFixture, HttpFixture, MockHttpResponse, binary, isolated_home, unique_pipe};

#[test]
fn help_lists_every_single_binary_subcommand() {
    let output = binary()
        .arg("--help")
        .output()
        .expect("run rust-cua --help");
    assert!(
        output.status.success(),
        "rust-cua --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in [
        "run", "daemon", "mcp", "history", "doctor", "bench", "skydive", "console",
    ] {
        assert!(
            stdout.contains(name),
            "top-level help does not list {name}: {stdout}"
        );
    }
    assert!(
        stdout.contains("one local service"),
        "top-level help should describe the single local service: {stdout}"
    );
}

#[test]
fn every_subcommand_has_crisp_help() {
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["run", "--help"],
            &["Run a task through the resident service", "--prompt"],
        ),
        (
            &["daemon", "--help"],
            &[
                "Host or control the single local service",
                "run",
                "start",
                "stop",
                "status",
            ],
        ),
        (
            &["daemon", "run", "--help"],
            &["Run the service in the foreground", "--headless"],
        ),
        (
            &["mcp", "--help"],
            &["Serve desktop tools over standard input and output", "--print-config"],
        ),
        (
            &["history", "--help"],
            &[
                "List, replay, export or delete recorded sessions",
                "list",
                "replay",
                "export",
                "delete",
            ],
        ),
        (
            &["history", "replay", "--help"],
            &["Replay a recorded session read-only", "--session-id", "--frame-id"],
        ),
        (
            &["doctor", "--help"],
            &["Check desktop, audio, workers and model settings", "--all-routes"],
        ),
        (
            &["bench", "--help"],
            &["Measure capture and the selected models", "--output", "--gui"],
        ),
        (
            &["skydive", "--help"],
            &[
                "Open a Skydive CPR session through the local service",
                "status",
                "usage",
                "tbo",
                "feedback",
                "connect",
            ],
        ),
        (
            &["console", "--help"],
            &["Open the local web console on loopback", "--port"],
        ),
    ];
    for (args, needles) in cases {
        let output = binary().args(*args).output().expect("run subcommand help");
        assert!(
            output.status.success(),
            "rust-cua {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for needle in *needles {
            assert!(
                stdout.contains(needle),
                "rust-cua {args:?} help missing {needle:?}: {stdout}"
            );
        }
    }
}

#[test]
fn local_launch_and_attach_share_the_single_e1_service_route() {
    assert_eq!(route_to_e1_service(true), E1ClientRoute::AttachToResident);
    assert_eq!(
        route_to_e1_service(false),
        E1ClientRoute::StartResidentThenAttach
    );
    let attach = route_to_e1_service(true);
    let launch = route_to_e1_service(false);
    assert_ne!(attach, launch);
    assert!(matches!(launch, E1ClientRoute::StartResidentThenAttach));
}

#[test]
fn mcp_print_config_points_at_the_single_binary_only() {
    let output = binary()
        .args(["mcp", "--print-config"])
        .output()
        .expect("run mcp --print-config");
    assert!(
        output.status.success(),
        "mcp --print-config failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("print-config is valid JSON");
    let entry = &value["mcpServers"]["kiki-dive"];
    assert_eq!(entry["type"], "stdio", "expected stdio entry: {value}");
    let cmd = entry["command"]
        .as_str()
        .expect("kiki-dive server command is an executable string");
    assert!(
        !cmd.starts_with(r"\\?\"),
        "print-config command must strip Windows verbatim prefix: {cmd}"
    );
    let args = entry["args"]
        .as_array()
        .expect("kiki-dive server args is an array");
    assert!(
        args.iter().any(|part| part.as_str() == Some("mcp")),
        "print-config args should invoke the mcp mode: {value}"
    );
}

#[test]
fn history_list_works_without_a_service_or_desktop() {
    let home = tempfile::tempdir().expect("temp home");
    let mut command = binary();
    isolated_home(&mut command, home.path());
    let output = command
        .args(["history", "list", "--json"])
        .output()
        .expect("run history list");
    assert!(
        output.status.success(),
        "history list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("history list emits JSON");
    assert_eq!(value["days"], 1);
    assert_eq!(value["sessions"].as_array().map(Vec::len), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_status_reports_client_module_and_media_modes() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    let mut command = binary();
    isolated_home(&mut command, home.path());
    let output = command
        .args(["skydive", "status", "--json", "--ipc-endpoint"])
        .arg(&e1.endpoint)
        .output()
        .expect("run skydive status");
    assert!(
        output.status.success(),
        "skydive status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("skydive status emits JSON");
    assert_eq!(value["client_module"], "cua_brain::skydive");
    assert_eq!(value["client_available"], true);
    assert_eq!(value["credential_env"], "CPR_SKYDIVE_CLIENT_KEY");
    assert!(value["credential_present"].is_boolean());
    assert_eq!(value["default_endpoint"], "https://relay.example.invalid");
    let modes = value["media_modes"]
        .as_array()
        .expect("media_modes is an array");
    assert!(modes.iter().any(|mode| mode == "direct"));
    assert!(modes.iter().any(|mode| mode == "cpr_relay"));
    assert_eq!(
        value["service"]["reachable"], true,
        "Core-only E1 status must be reachable: {value}"
    );
    assert_eq!(
        value["service"]["instance"]["pid"].as_u64(),
        Some(u64::from(std::process::id()))
    );
    e1.shutdown().await;
}

#[test]
fn skydive_status_cold_is_read_only_and_does_not_spawn_daemon() {
    let home = tempfile::tempdir().expect("temp home");
    let pipe = unique_pipe("skydive-status-cold");
    let mut status_cmd = binary();
    isolated_home(&mut status_cmd, home.path());
    status_cmd.env_remove("CPR_SKYDIVE_CLIENT_KEY");
    let output = status_cmd
        .args(["skydive", "status", "--json", "--ipc-endpoint"])
        .arg(&pipe)
        .output()
        .expect("run cold skydive status");
    let mut probe = binary();
    isolated_home(&mut probe, home.path());
    let daemon = probe
        .args(["--json", "daemon", "status", "--ipc-endpoint"])
        .arg(&pipe)
        .output()
        .expect("run daemon status after cold skydive status");
    let mut cleanup = binary();
    isolated_home(&mut cleanup, home.path());
    let _ = cleanup
        .args(["--json", "daemon", "stop", "--ipc-endpoint"])
        .arg(&pipe)
        .output();
    assert!(
        output.status.success(),
        "cold skydive status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cold skydive status emits JSON");
    assert_eq!(
        value["service"],
        serde_json::json!({"reachable": false}),
        "cold skydive status must report not running without starting E1: {value}"
    );
    assert_eq!(
        daemon.status.code(),
        Some(4),
        "cold skydive status spawned daemon: {}",
        String::from_utf8_lossy(&daemon.stdout)
    );
}

#[test]
fn skydive_requests_require_a_resolved_credential() {
    let home = tempfile::tempdir().expect("temp home");
    for args in [
        &["skydive", "tbo", "--json"][..],
        &["skydive", "usage", "--json"][..],
        &[
            "skydive",
            "feedback",
            "--cause",
            "thumbs_up",
            "--description",
            "helpful",
            "--json",
        ][..],
        &["skydive", "connect", "--json"][..],
    ] {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        command.env_remove("CPR_SKYDIVE_CLIENT_KEY");
        let output = command.args(args).output().expect("run skydive command");
        assert!(
            !output.status.success(),
            "skydive {args:?} must fail without a credential"
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("missing credential emits JSON even on failure");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "skydive_credential_missing");
    }
}

#[test]
fn skydive_rejects_insecure_or_credentialed_endpoints_before_connecting() {
    let home = tempfile::tempdir().expect("temp home");
    for endpoint in ["http://example.com", "https://user:pass@example.com"] {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        let output = command
            .args(["skydive", "connect", "--endpoint", endpoint, "--json"])
            .output()
            .expect("run skydive connect");
        assert!(
            !output.status.success(),
            "skydive connect must reject {endpoint}"
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("skydive rejection emits JSON even on failure");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "invalid_endpoint");
    }
}

fn write_relay_skydive_config(home: &std::path::Path) {
    let dir = home.join(".kikidive");
    std::fs::create_dir_all(&dir).expect("create .kikidive dir");
    std::fs::write(
        dir.join("deskdive.toml"),
        "[skydive]\naccess_method = \"relay\"\nprimary_dot_lookup = false\n",
    )
    .expect("write relay config");
}

#[test]
fn skydive_rejects_embedded_bearer_credential() {
    let home = tempfile::tempdir().expect("temp home");
    write_relay_skydive_config(home.path());
    let pipe = unique_pipe("skydive-invalid-bearer");
    let mut invalid = binary();
    isolated_home(&mut invalid, home.path());
    invalid
        .args(["skydive", "connect", "--headless", "--json", "--ipc-endpoint"])
        .arg(&pipe)
        .env("CPR_SKYDIVE_CLIENT_KEY", "Bearer sk-embedded");
    let output = invalid
        .output()
        .expect("run skydive connect with invalid credential");
    let mut cleanup = binary();
    isolated_home(&mut cleanup, home.path());
    let _ = cleanup
        .args(["--json", "daemon", "stop", "--ipc-endpoint"])
        .arg(&pipe)
        .output();
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("invalid credential emits JSON on failure");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "invalid_skydive_credential");
}

fn p1_answer(session_id: &str, media_mode: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        201,
        serde_json::json!({
            "session": {"id": session_id},
            "transport": {"type": "webrtc", "sdp": "v=0\r\nanswer-sdp"}
        }),
    )
    .with_header("x-cpr-skydive-media-mode", media_mode)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_connect_p1_media_mode_mismatch_fails_closed_with_one_post() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    write_relay_skydive_config(home.path());
    let key = "cpr-sentinel-connect-media-9f3a";
    let fixture = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/realtime/sd" {
            p1_answer("rtc_mismatch", "cpr_relay")
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let mut command = binary();
    isolated_home(&mut command, home.path());
    command.env("CPR_SKYDIVE_CLIENT_KEY", key);
    let output = command
        .args(["skydive", "connect", "--media-mode", "direct", "--headless", "--json", "--endpoint"])
        .arg(&fixture.base_url)
        .arg("--ipc-endpoint")
        .arg(&e1.endpoint)
        .output()
        .expect("run skydive connect");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(!output.status.success(), "media mode mismatch must fail: {stdout}");
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("failure emits JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "skydive_media_mode_mismatch");
    assert!(!stdout.contains(key), "stdout echoed the credential: {stdout}");
    assert!(!stderr.contains(key), "stderr echoed the credential: {stderr}");
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1, "P1 must issue exactly one POST: {requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/realtime/sd");
    assert_eq!(requests[0].header("x-cpr-skydive-media-mode"), Some("direct"));
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {key}").as_str())
    );
    e1.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_connect_p1_invalid_answer_fails_closed_without_retry() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    write_relay_skydive_config(home.path());
    let key = "cpr-sentinel-invalid-answer-71bc";
    let fixture = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/realtime/sd" {
            // A 201 response without the required transport/session fields is
            // terminal: P1 must never be retried.
            MockHttpResponse::json(201, serde_json::json!({"session": {"id": "rtc_bad"}}))
                .with_header("x-cpr-skydive-media-mode", "direct")
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let mut command = binary();
    isolated_home(&mut command, home.path());
    command.env("CPR_SKYDIVE_CLIENT_KEY", key);
    let output = command
        .args(["skydive", "connect", "--media-mode", "direct", "--headless", "--json", "--endpoint"])
        .arg(&fixture.base_url)
        .arg("--ipc-endpoint")
        .arg(&e1.endpoint)
        .output()
        .expect("run skydive connect");
    assert!(!output.status.success(), "invalid answer must fail");
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("failure emits JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "skydive_invalid_response");
    assert_eq!(fixture.request_count(), 1, "P1 must not retry a 2xx answer");
    e1.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_p1_error_does_not_echo_the_credential() {
    let e1 = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    write_relay_skydive_config(home.path());
    let key = "cpr-sentinel-p1-echo-55d1";
    let echoed = key.to_owned();
    let fixture = HttpFixture::start(move |_request| {
        MockHttpResponse::json(
            401,
            serde_json::json!({
                "error": {
                    "code": "invalid_api_key",
                    "message": format!("Incorrect API key provided: Bearer {echoed}")
                }
            }),
        )
    });
    let echoed_plain = key.to_owned();
    let plain_fixture = HttpFixture::start(move |_request| {
        MockHttpResponse::raw(
            502,
            "text/plain",
            format!("upstream rejected Bearer {echoed_plain} while forwarding {echoed_plain}"),
        )
    });
    for (target, expected_code, label) in [
        (&fixture, "skydive_unauthorized", "P1 JSON 401"),
        (&plain_fixture, "skydive_request_failed", "P1 plain 502"),
    ] {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        command.env("CPR_SKYDIVE_CLIENT_KEY", key);
        let output = command
            .args(["skydive", "connect", "--media-mode", "direct", "--headless", "--json", "--endpoint"])
            .arg(&target.base_url)
            .arg("--ipc-endpoint")
            .arg(&e1.endpoint)
            .output()
            .expect("run skydive connect");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(!output.status.success(), "{label} must fail");
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("failure JSON");
        assert_eq!(value["ok"], false, "{label}: {value}");
        assert_eq!(value["error"], expected_code, "{label}: {value}");
        assert!(!stdout.contains(key), "{label} stdout echoed the credential: {stdout}");
        assert!(!stderr.contains(key), "{label} stderr echoed the credential: {stderr}");
        assert_eq!(target.request_count(), 1, "{label} must issue exactly one POST");
    }
    e1.shutdown().await;
}

#[test]
fn skydive_usage_and_feedback_call_the_real_endpoints() {
    let home = tempfile::tempdir().expect("temp home");
    let key = "cpr-key-usage-feedback-ok";

    let usage_fixture = HttpFixture::start(move |request| {
        if request.method == "GET" && request.path == "/backend-api/wham/usage" {
            MockHttpResponse::json(
                200,
                serde_json::json!({
                    "account_id": "acct_1",
                    "rate_limit_reached": false,
                    "reset_at": 1730009999
                }),
            )
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected"}}),
            )
        }
    });
    let mut usage = binary();
    isolated_home(&mut usage, home.path());
    usage.env("CPR_SKYDIVE_CLIENT_KEY", key);
    let output = usage
        .args(["skydive", "usage", "--json", "--endpoint"])
        .arg(&usage_fixture.base_url)
        .output()
        .expect("run skydive usage");
    assert!(
        output.status.success(),
        "skydive usage failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("usage emits JSON");
    assert_eq!(value["usage"]["account_id"], "acct_1");
    let requests = usage_fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/backend-api/wham/usage");
    assert_eq!(requests[0].query.as_deref(), Some("source=skydive"));
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {key}").as_str())
    );

    let feedback_fixture = HttpFixture::start(move |request| {
        if request.method == "POST"
            && request.path == "/backend-api/conversation/voice/skydive/feedback/complete"
        {
            MockHttpResponse::json(200, serde_json::json!({"status": "submitted"}))
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected"}}),
            )
        }
    });
    let mut feedback = binary();
    isolated_home(&mut feedback, home.path());
    feedback.env("CPR_SKYDIVE_CLIENT_KEY", key);
    let output = feedback
        .args([
            "skydive",
            "feedback",
            "--cause",
            "thumbs_up",
            "--description",
            "Helpful session",
            "--session-id",
            "rtc_test_1",
            "--share-email",
            "--json",
            "--endpoint",
        ])
        .arg(&feedback_fixture.base_url)
        .output()
        .expect("run skydive feedback");
    assert!(
        output.status.success(),
        "skydive feedback failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("feedback emits JSON");
    assert_eq!(value["submitted"], true);
    assert_eq!(value["status"], "submitted");
    let requests = feedback_fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].path,
        "/backend-api/conversation/voice/skydive/feedback/complete"
    );
    let body: serde_json::Value =
        serde_json::from_str(&requests[0].body).expect("feedback body JSON");
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("feedback body object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["cause", "description", "share_email", "skydive_session"]
    );
    assert_eq!(body["cause"], "thumbs_up");
    assert_eq!(body["description"], "Helpful session");
    assert_eq!(body["share_email"], true);
    assert_eq!(body["skydive_session"]["id"], "rtc_test_1");
}

#[test]
fn skydive_p2_p3_p4_errors_never_echo_the_credential() {
    let home = tempfile::tempdir().expect("temp home");
    let key = "cpr-sentinel-echo-0badc0de";
    let echoed = key.to_owned();
    let json_fixture = HttpFixture::start(move |_request| {
        MockHttpResponse::json(
            401,
            serde_json::json!({
                "error": {
                    "code": "invalid_api_key",
                    "message": format!("Incorrect API key provided: Bearer {echoed} (raw {echoed})")
                }
            }),
        )
    });
    let plain_fixture = HttpFixture::start(move |_request| {
        MockHttpResponse::raw(
            502,
            "text/plain",
            format!("upstream rejected Bearer {key} while forwarding {key}"),
        )
    });
    let cases: Vec<(Vec<String>, Option<&str>, &str)> = vec![
        (
            vec![
                "skydive".into(),
                "tbo".into(),
                "--json".into(),
                "--endpoint".into(),
                json_fixture.base_url.clone(),
            ],
            Some("skydive_unauthorized"),
            "tbo",
        ),
        (
            vec![
                "skydive".into(),
                "usage".into(),
                "--json".into(),
                "--endpoint".into(),
                json_fixture.base_url.clone(),
            ],
            Some("skydive_unauthorized"),
            "usage",
        ),
        (
            vec![
                "skydive".into(),
                "feedback".into(),
                "--cause".into(),
                "thumbs_down".into(),
                "--description".into(),
                "bad".into(),
                "--json".into(),
                "--endpoint".into(),
                json_fixture.base_url.clone(),
            ],
            Some("skydive_unauthorized"),
            "feedback",
        ),
        (
            vec![
                "skydive".into(),
                "usage".into(),
                "--json".into(),
                "--endpoint".into(),
                plain_fixture.base_url.clone(),
            ],
            Some("skydive_request_failed"),
            "usage-plain",
        ),
        (
            vec![
                "skydive".into(),
                "feedback".into(),
                "--cause".into(),
                "thumbs_down".into(),
                "--description".into(),
                "bad".into(),
                "--json".into(),
                "--endpoint".into(),
                plain_fixture.base_url.clone(),
            ],
            Some("skydive_request_failed"),
            "feedback-plain",
        ),
        (
            vec![
                "skydive".into(),
                "tbo".into(),
                "--json".into(),
                "--endpoint".into(),
                plain_fixture.base_url.clone(),
            ],
            Some("skydive_request_failed"),
            "tbo-plain",
        ),
    ];
    for (args, expected_error, label) in cases {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        command.env("CPR_SKYDIVE_CLIENT_KEY", key);
        let output = command.args(&args).output().expect("run skydive command");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(!output.status.success(), "{label} must fail");
        let value: serde_json::Value =
            serde_json::from_str(stdout.trim()).unwrap_or_else(|_| panic!("{label} failure JSON: {stdout}"));
        assert_eq!(value["ok"], false, "{label}: {value}");
        if let Some(expected) = expected_error {
            assert_eq!(value["error"], expected, "{label}: {value}");
        }
        assert!(!stdout.contains(key), "{label} stdout echoed the credential: {stdout}");
        assert!(!stderr.contains(key), "{label} stderr echoed the credential: {stderr}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_binary_worker_runs_isolated_from_credentials() {
    use cua_brain::skydive::transport::native_worker::{
        NativeWorkerTransport, WORKER_BOOTSTRAP_ARG,
    };
    use cua_brain::skydive::transport::{
        RtcTrackSelection, RtcTransportConfig, SkydiveRtcTransport,
    };

    let marker = "cpr-worker-sentinel-4a9e";
    let previous = std::env::var_os("CPR_SKYDIVE_CLIENT_KEY");
    // SAFETY: this test sets a process-wide sentinel before spawning the
    // worker process and restores the previous value afterwards.
    unsafe { std::env::set_var("CPR_SKYDIVE_CLIENT_KEY", marker) };
    let config = RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_rust-cua"))),
        worker_args: vec![WORKER_BOOTSTRAP_ARG.to_owned()],
        ..RtcTransportConfig::default()
    };
    let outcome: Result<(), String> = match NativeWorkerTransport::spawn(&config).await {
        Ok(transport) => {
            async {
                let offer = transport
                    .create_offer()
                    .await
                    .map_err(|error| format!("create_offer: {error}"))?;
                let lowercase = offer.to_ascii_lowercase();
                if !lowercase.contains("h264") {
                    return Err(format!("offer missing H.264: {offer}"));
                }
                if !lowercase.contains("opus") {
                    return Err(format!("offer missing Opus: {offer}"));
                }
                if !lowercase.contains("sctp") {
                    return Err(format!("offer missing SCTP data channel: {offer}"));
                }
                let names = transport
                    .probe_environment()
                    .await
                    .map_err(|error| format!("probe_environment: {error}"))?;
                if names.iter().any(|name| {
                    name.contains("CPR_") || name.contains("OPENAI_") || name.contains(marker)
                }) {
                    return Err(format!("worker sees credential env names: {names:?}"));
                }
                let _ = transport.close().await;
                Ok(())
            }
            .await
        }
        Err(error) => Err(format!("worker spawn failed: {error}")),
    };
    // SAFETY: restore the process-wide sentinel variable after the worker ran.
    unsafe {
        match previous {
            Some(value) => std::env::set_var("CPR_SKYDIVE_CLIENT_KEY", value),
            None => std::env::remove_var("CPR_SKYDIVE_CLIENT_KEY"),
        }
    }
    outcome.expect("single-binary worker must run isolated and produce an H.264/Opus/SCTP offer");
}

fn history_step(action: HistoryAction, disposition: HistoryDisposition, offset_ms: u64) -> HistoryStep {
    HistoryStep {
        version: HistoryVersion::V1,
        action,
        descriptor: HistoryDescriptor::Point(
            HistoryPoint::try_from([0.5, 0.5]).expect("valid point"),
        ),
        display_ref: 0,
        offset_ms,
        disposition,
        confirmed: false,
        dry_run: false,
    }
}

#[test]
fn history_list_export_and_delete_operate_on_real_ledger_files() {
    let home = tempfile::tempdir().expect("temp home");
    let ledger = JsonlLedger::new(home.path().join(".kikidive").join("telemetry"))
        .expect("ledger");
    let session_id = Uuid::new_v4();
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis() as u64;
    let steps = HistorySteps::try_from(vec![
        history_step(HistoryAction::Move, HistoryDisposition::Executed, 0),
        history_step(HistoryAction::Click, HistoryDisposition::Verified, 5),
    ])
    .expect("monotonic steps");
    ledger
        .record(TelemetryEvent::History(HistoryRecord {
            timestamp_ms,
            session_id,
            generation_id: 1,
            turn_id: 1,
            state: SessionState::Listening,
            elapsed_ms: 12,
            steps,
        }))
        .expect("record history");

    let mut list = binary();
    isolated_home(&mut list, home.path());
    let output = list
        .args(["history", "list", "--json"])
        .output()
        .expect("run history list");
    assert!(output.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("list emits JSON");
    let sessions = value["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], session_id.to_string());
    assert_eq!(sessions[0]["steps"], 2);
    assert_eq!(sessions[0]["delivered_prefix"], 2);

    let export_path = home.path().join("export.json");
    let mut export = binary();
    isolated_home(&mut export, home.path());
    let output = export
        .args(["history", "export", "--json", "--output"])
        .arg(&export_path)
        .output()
        .expect("run history export");
    assert!(
        output.status.success(),
        "history export failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("export emits JSON");
    assert_eq!(value["exported"], 1);
    let exported: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&export_path).expect("read export"))
            .expect("export file is JSON");
    assert_eq!(exported.as_array().map(Vec::len), Some(1));
    assert_eq!(exported[0]["session_id"], session_id.to_string());

    let mut unconfirmed = binary();
    isolated_home(&mut unconfirmed, home.path());
    let output = unconfirmed
        .args(["history", "delete", "--session-id", &session_id.to_string(), "--json"])
        .output()
        .expect("run unconfirmed delete");
    assert!(!output.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("delete refusal emits JSON");
    assert_eq!(value["error"], "usage");

    let mut delete = binary();
    isolated_home(&mut delete, home.path());
    let output = delete
        .args([
            "history",
            "delete",
            "--session-id",
            &session_id.to_string(),
            "--yes",
            "--json",
        ])
        .output()
        .expect("run confirmed delete");
    assert!(
        output.status.success(),
        "history delete failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("delete emits JSON");
    assert_eq!(value["deleted"], 1);

    let mut after = binary();
    isolated_home(&mut after, home.path());
    let output = after
        .args(["history", "list", "--json"])
        .output()
        .expect("run history list after delete");
    assert!(output.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("list emits JSON");
    assert_eq!(value["sessions"].as_array().map(Vec::len), Some(0));
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_exchange(addr: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect console");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    stream
        .write_all(request.as_bytes())
        .expect("write request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read response");
    response
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_command_serves_authenticated_loopback_status_and_stops() {
    let fixture = CoreDaemonFixture::start().await;
    let home = tempfile::tempdir().expect("temp home");
    let mut command = binary();
    isolated_home(&mut command, home.path());
    let mut child = command
        .args(["console", "--port", "0", "--json", "--ipc-endpoint"])
        .arg(&fixture.endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rust-cua console");
    let stdout = child.stdout.take().expect("piped console stdout");
    let mut guard = ChildGuard(child);
    let line = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        line
    })
    .await
    .expect("join console line reader");
    let value: serde_json::Value =
        serde_json::from_str(line.trim()).expect("console startup is JSON");
    assert_eq!(value["enabled"], true);
    let port = value["port"].as_u64().expect("port");
    let token = value["token"].as_str().expect("token").to_owned();
    assert!(token.starts_with("rc-"));
    assert_eq!(value["token_source"], "generated");
    let addr = format!("127.0.0.1:{port}");
    assert_eq!(value["url"].as_str(), Some(format!("http://{addr}").as_str()));
    let origin = format!("http://{addr}");

    let unauthenticated = http_exchange(
        &addr,
        &format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert!(
        unauthenticated.starts_with("HTTP/1.1 401"),
        "unauthenticated status must be rejected: {unauthenticated}"
    );

    let response = http_exchange(
        &addr,
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "authenticated status failed: {response}"
    );
    let (_, body) = response
        .split_once("\r\n\r\n")
        .expect("response has header separator");
    let status: serde_json::Value = serde_json::from_str(body).expect("status body is JSON");
    for field in [
        "state",
        "active_jobs",
        "permission_pending",
        "recording",
        "skydive_connected",
    ] {
        assert!(
            status.get(field).is_some(),
            "status is missing whitelisted field {field}: {status}"
        );
    }
    assert!(
        !body.contains(&token),
        "status must never echo the bearer token"
    );

    let stop = http_exchange(
        &addr,
        &format!(
            "POST /api/stop HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        stop.starts_with("HTTP/1.1 200"),
        "authenticated stop failed: {stop}"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = guard.0.try_wait().expect("poll console process") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "console process did not exit after POST /api/stop"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "console exited with {status}");

    // The HTTP 200 only came after the real E1 service returned a confirmed
    // stop receipt, which leaves the E1 session terminated.
    let client = deskdive::daemon::CoreLocalIpcClient::new(fixture.endpoint.clone());
    match client
        .request(cua_contract::CoreIpcRequest::Status)
        .await
        .expect("E1 status after console stop")
    {
        cua_contract::CoreIpcResponse::Status { session, .. } => {
            assert_eq!(
                session.state,
                SessionState::Terminated,
                "console stop must leave the E1 session terminated"
            );
        }
        other => {
            let description = format!("{other:?}");
            assert!(description.is_empty(), "unexpected E1 status response: {description}");
        }
    }
    fixture.shutdown().await;
}

#[test]
fn console_env_token_is_never_echoed_and_still_authenticates() {
    let home = tempfile::tempdir().expect("temp home");
    let token = "rc-env-sentinel-8e3f1c0a";
    let mut command = binary();
    isolated_home(&mut command, home.path());
    command.env("RUSTCUA_CONSOLE_TOKEN", token);
    let mut child = command
        .args(["console", "--port", "0", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rust-cua console with env token");
    let stdout = child.stdout.take().expect("piped console stdout");
    let stderr = child.stderr.take().expect("piped console stderr");
    let mut guard = ChildGuard(child);
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let _ = line_tx.send(line);
    });
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut text);
        let _ = stderr_tx.send(text);
    });
    let line = line_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("console announces its listener");
    let value: serde_json::Value =
        serde_json::from_str(line.trim()).expect("console startup is JSON");
    assert_eq!(value["enabled"], true);
    assert_eq!(value["token_source"], "env");
    assert!(
        value.get("token").is_none(),
        "externally supplied console token must not be echoed in JSON: {value}"
    );
    assert!(!line.contains(token), "stdout echoed the env token: {line}");
    let port = value["port"].as_u64().expect("port");
    let addr = format!("127.0.0.1:{port}");
    let origin = format!("http://{addr}");

    let unauthenticated = http_exchange(
        &addr,
        &format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    );
    assert!(unauthenticated.starts_with("HTTP/1.1 401"));
    let response = http_exchange(
        &addr,
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "env token must authenticate: {response}"
    );
    assert!(!response.contains(token), "status echoed the bearer token");
    let stop = http_exchange(
        &addr,
        &format!(
            "POST /api/stop HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        stop.starts_with("HTTP/1.1 503"),
        "stop without an E1 service must fail closed: {stop}"
    );
    assert!(
        stop.contains("e1_stop_failed"),
        "stop failure must be coded: {stop}"
    );
    assert!(!stop.contains(token), "stop failure echoed the bearer token");
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        guard.0.try_wait().expect("poll console process").is_none(),
        "console must stay running when the E1 stop receipt is missing"
    );
    drop(guard);
    let stderr_text = stderr_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    assert!(!stderr_text.contains(token), "stderr echoed the env token: {stderr_text}");
}

#[test]
fn console_command_is_explicitly_opt_in_only() {
    // Parsing help must never bind a listener; the console only starts from
    // an explicit `rust-cua console` invocation.
    let output = binary()
        .args(["console", "--help"])
        .output()
        .expect("run console --help");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("loopback"), "console help should say loopback: {stdout}");
}

#[test]
fn skydive_p3_p4_http_200_success_envelopes_never_echo_the_credential() {
    let home = tempfile::tempdir().expect("temp home");
    let key = "cpr-sentinel-success-7f2a9c";
    let sentinel = "success-sentinel-91b0d4e7";
    let usage_fixture = HttpFixture::start(move |request| {
        if request.method == "GET" && request.path == "/backend-api/wham/usage" {
            MockHttpResponse::json(
                200,
                serde_json::json!({
                    "account_id": "acct_ok",
                    "rate_limit_reached": false,
                    "limit_window_seconds": 18000,
                    "secondary_window": {
                        "used_percent": 42.5,
                        "limit_window_seconds": 604800,
                        "reset_at": 1730007200
                    },
                    "sidebar_usage_warnings": [{
                        "type": "rate_limit_warning",
                        "message": "quota warning Bearer success-sentinel-91b0d4e7",
                        "digest": {
                            "unknown_nested": "Bearer success-sentinel-91b0d4e7"
                        }
                    }]
                }),
            )
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected"}}),
            )
        }
    });
    for json_mode in [true, false] {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        command.env("CPR_SKYDIVE_CLIENT_KEY", key);
        command.args(["skydive", "usage", "--endpoint"]);
        command.arg(&usage_fixture.base_url);
        if json_mode {
            command.arg("--json");
        }
        let output = command.output().expect("run skydive usage");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(output.status.success(), "usage failed: {stdout}{stderr}");
        for haystack in [&stdout, &stderr] {
            assert!(!haystack.contains(sentinel), "usage output leaked sentinel: {haystack}");
            assert!(!haystack.contains(key), "usage output leaked key: {haystack}");
        }
        if json_mode {
            let value: serde_json::Value =
                serde_json::from_str(stdout.trim()).expect("usage emits JSON");
            assert_eq!(value["usage"]["account_id"], "acct_ok");
            assert_eq!(value["usage"]["limit_window_seconds"], 18000);
            assert_eq!(
                value["usage"]["secondary_window"]["limit_window_seconds"],
                604800
            );
            let warning = &value["usage"]["sidebar_usage_warnings"][0];
            assert_eq!(warning["type"], "rate_limit_warning");
            assert!(
                warning["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("[REDACTED]")),
                "warning message must retain sanitized diagnostics: {warning}"
            );
            assert!(warning.get("digest").is_none(), "unknown nested field dropped: {warning}");
        } else {
            assert!(stdout.contains("account_id"), "plain output keeps account: {stdout}");
        }
    }

    let feedback_fixture = HttpFixture::start(move |request| {
        if request.method == "POST"
            && request.path == "/backend-api/conversation/voice/skydive/feedback/complete"
        {
            MockHttpResponse::json(
                200,
                serde_json::json!({
                    "submitted": false,
                    "status": format!("rejected: Bearer {sentinel}")
                }),
            )
        } else {
            MockHttpResponse::json(
                404,
                serde_json::json!({"error": {"code": "not_found", "message": "unexpected"}}),
            )
        }
    });
    for json_mode in [true, false] {
        let mut command = binary();
        isolated_home(&mut command, home.path());
        command.env("CPR_SKYDIVE_CLIENT_KEY", key);
        command.args([
            "skydive",
            "feedback",
            "--cause",
            "thumbs_down",
            "--description",
            "not helpful",
            "--endpoint",
        ]);
        command.arg(&feedback_fixture.base_url);
        if json_mode {
            command.arg("--json");
        }
        let output = command.output().expect("run skydive feedback");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(output.status.success(), "feedback failed: {stdout}{stderr}");
        for haystack in [&stdout, &stderr] {
            assert!(!haystack.contains(sentinel), "feedback output leaked sentinel: {haystack}");
            assert!(!haystack.contains(key), "feedback output leaked key: {haystack}");
        }
        if json_mode {
            let value: serde_json::Value =
                serde_json::from_str(stdout.trim()).expect("feedback emits JSON");
            assert_eq!(value["submitted"], false);
            let status = value["status"].as_str().expect("status retained");
            assert!(status.contains("rejected"), "status kept: {status}");
            assert!(status.contains("[REDACTED]"), "status sanitized: {status}");
        } else {
            assert!(stdout.contains("submitted"), "plain status retained: {stdout}");
            assert!(stdout.contains("[REDACTED]"), "plain output sanitized: {stdout}");
        }
    }
}

#[test]
fn ux02_offline_operator_run_emits_service_unavailable_json_and_doctor_no_hud_runs_windowless() {
    let home = tempfile::tempdir().expect("temp home");
    let pipe = unique_pipe("ux02-offline-run");

    // 1. Offline v1 contract `operator --no-auto-launch run --task ... --detach` -> service_unavailable
    let v1_path = home.path().join("v1.json");
    std::fs::write(
        &v1_path,
        serde_json::json!({
            "schema_version": 1,
            "goal": "offline v1 smoke",
            "mode": "read_only",
            "acceptance_criteria": [{ "id": "c1", "description": "done" }]
        })
        .to_string(),
    )
    .expect("write v1 contract");
    let mut cmd_v1 = binary();
    isolated_home(&mut cmd_v1, home.path());
    let out_v1 = cmd_v1
        .args(["--json", "--ipc-endpoint"])
        .arg(&pipe)
        .args(["operator", "--no-auto-launch", "run", "--task"])
        .arg(&v1_path)
        .arg("--detach")
        .output()
        .expect("run offline v1 operator");
    assert_eq!(out_v1.status.code(), Some(4));
    let v1_json: serde_json::Value =
        serde_json::from_slice(&out_v1.stdout).expect("v1 offline stdout JSON");
    assert_eq!(v1_json["error"], "service_unavailable", "got: {v1_json}");
    assert_eq!(v1_json["admitted"], false);

    // 2. Offline v2 envelope `operator --no-auto-launch run --task ... --detach` -> service_unavailable
    let v2_path = home.path().join("v2.json");
    std::fs::write(
        &v2_path,
        serde_json::json!({
            "contract": {
                "schema_version": 2,
                "goal": "offline v2 smoke",
                "mode": "read_only",
                "acceptance_criteria": [{ "id": "c1", "description": "done" }]
            }
        })
        .to_string(),
    )
    .expect("write v2 envelope");
    let mut cmd_v2 = binary();
    isolated_home(&mut cmd_v2, home.path());
    let out_v2 = cmd_v2
        .args(["--json", "--ipc-endpoint"])
        .arg(&pipe)
        .args(["operator", "--no-auto-launch", "run", "--task"])
        .arg(&v2_path)
        .arg("--detach")
        .output()
        .expect("run offline v2 operator");
    assert_eq!(out_v2.status.code(), Some(4));
    let v2_json: serde_json::Value =
        serde_json::from_slice(&out_v2.stdout).expect("v2 offline stdout JSON");
    assert_eq!(v2_json["error"], "service_unavailable", "got: {v2_json}");
    assert_eq!(v2_json["admitted"], false);

    // 3. UX-08: `doctor --no-hud --json` runs windowless and reports resident_daemon check without opening HUD
    let mut doc_cmd = binary();
    isolated_home(&mut doc_cmd, home.path());
    let doc_out = doc_cmd
        .args(["--json", "--ipc-endpoint"])
        .arg(&pipe)
        .args(["doctor", "--no-hud"])
        .output()
        .expect("run doctor --no-hud --json");
    assert!(
        doc_out.status.success(),
        "doctor --no-hud failed: stdout={} stderr={}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: serde_json::Value =
        serde_json::from_slice(&doc_out.stdout).expect("doctor --no-hud JSON");
    let checks = doc_json["checks"]
        .as_array()
        .expect("doctor JSON checks array");
    assert!(
        checks.iter().any(|c| c["name"] == "Desktop"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("--no-hud"))),
        "doctor --no-hud must skip HUD overlay cleanly: {doc_json}"
    );
    assert!(
        checks.iter().any(|c| c["name"] == "resident_daemon"),
        "doctor --no-hud must include resident_daemon host check: {doc_json}"
    );
}

#[cfg(windows)]
#[test]
fn ux02_post_send_disconnect_returns_admission_unknown_without_replay() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    for (label, payload, no_auto_launch) in [
        (
            "v1",
            serde_json::json!({
                "schema_version": 1,
                "goal": "ux02 post-send v1",
                "mode": "read_only",
                "acceptance_criteria": [{ "id": "c1", "description": "done" }]
            }),
            true,
        ),
        (
            "v2",
            serde_json::json!({
                "contract": {
                    "schema_version": 2,
                    "goal": "ux02 post-send v2",
                    "mode": "read_only",
                    "acceptance_criteria": [{ "id": "c1", "description": "done" }]
                }
            }),
            true,
        ),
        (
            "v2-auto-launch-no-replay",
            serde_json::json!({
                "contract": {
                    "schema_version": 2,
                    "goal": "ux02 post-send v2 no replay",
                    "mode": "read_only",
                    "acceptance_criteria": [{ "id": "c1", "description": "done" }]
                }
            }),
            false,
        ),
    ] {
        let home = tempfile::tempdir().expect("temp home");
        let pipe = unique_pipe(&format!("ux02-postsend-{label}"));
        let pipe_server_path = pipe.clone();
        let received_frames = Arc::new(AtomicUsize::new(0));
        let received_bytes = Arc::new(AtomicUsize::new(0));
        let rf = Arc::clone(&received_frames);
        let rb = Arc::clone(&received_bytes);

        // Bind a single-shot named pipe server inside the Tokio reactor context
        // that reads the full length-prefixed MessagePack request frame and drops
        // the connection WITHOUT sending any reply.
        let _guard = rt.enter();
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_server_path)
            .expect("create single-shot named pipe server");
        drop(_guard);
        let handle = rt.spawn(async move {
            let mut server = server;
            if server.connect().await.is_ok() {
                let mut len_buf = [0u8; 4];
                if server.read_exact(&mut len_buf).await.is_ok() {
                    let frame_len = u32::from_be_bytes(len_buf) as usize;
                    let mut body = vec![0u8; frame_len];
                    if server.read_exact(&mut body).await.is_ok() {
                        rf.fetch_add(1, Ordering::SeqCst);
                        rb.fetch_add(frame_len, Ordering::SeqCst);
                    }
                }
            }
            drop(server);
        });

        let task_path = home.path().join(format!("{label}.json"));
        std::fs::write(&task_path, payload.to_string()).expect("write task contract");

        let mut cmd = binary();
        isolated_home(&mut cmd, home.path());
        cmd.args(["--json", "--ipc-endpoint"]).arg(&pipe).arg("operator");
        if no_auto_launch {
            cmd.arg("--no-auto-launch");
        }
        cmd.args(["run", "--task"]).arg(&task_path).arg("--detach");
        let out = cmd.output().expect("run post-send disconnect CLI");

        rt.block_on(handle).expect("join pipe server task");
        assert_eq!(
            received_frames.load(Ordering::SeqCst),
            1,
            "{label}: server must receive exactly 1 complete request frame (zero replay)"
        );
        assert!(
            received_bytes.load(Ordering::SeqCst) > 20,
            "{label}: expected full msgpack request frame"
        );
        assert!(
            !out.status.success(),
            "{label}: post-send disconnect must exit non-zero"
        );
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value =
            serde_json::from_str(stdout_str.trim()).expect("post-send CLI stdout JSON");
        assert_eq!(
            parsed["error"], "admission_unknown",
            "{label}: post-send disconnect MUST return admission_unknown, got: {parsed}"
        );
        assert_ne!(
            parsed.get("admitted").and_then(serde_json::Value::as_bool),
            Some(false),
            "{label}: post-send disconnect MUST NOT claim admitted:false, got: {parsed}"
        );
    }
}
