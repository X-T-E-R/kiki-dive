//! Real resident, SQLite and CPR POST; only RTC and physical devices are simulated.
use super::*;
use crate::resident_daemon::{Backends, launch_resident_with_host};
use cua_brain::skydive::{
    RtcTrackSelection, TransportEvent, TransportStats, VideoPixelFormat, transport::TransportFuture,
};
use kiki_dive_runtime::daemon::{IpcRequest, IpcResponse, OperatorControlV2, OperatorControlV2Response};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    MissingEcho,
    MissingTool,
    Running,
    StuckClose,
}

struct Peer {
    scenario: Scenario,
    events: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
    sender: mpsc::UnboundedSender<TransportEvent>,
    crossed_second: Arc<AtomicBool>,
}

impl SkydiveRtcTransport for Peer {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async { Ok("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into()) })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        assert_eq!(sdp, "v=0\r\ns=answer\r\n");
        self.sender.send(TransportEvent::DataChannelOpen).unwrap();
        let mut tools = vec!["surface_manage"];
        if self.scenario == Scenario::Running {
            tools.push("send_user_message");
        }
        self.sender
            .send(TransportEvent::DataMessage(
                json!({
                    "type":"session.created", "session":{"id":"rtc_upstream", "model":"sky-test", "tools":tools}
                })
                .to_string(),
            ))
            .unwrap();
        Box::pin(async { Ok(()) })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move {
            let mut events = self.events.lock().await;
            if self.scenario == Scenario::Running && events.is_empty() {
                tokio::time::sleep(Duration::from_millis(1_250)).await;
                self.crossed_second.store(true, Ordering::Release);
                return Ok(Some(TransportEvent::DataMessage(
                    json!({"type":"session.closed", "reason":"server_closed"}).to_string(),
                )));
            }
            Ok(events.recv().await)
        })
    }

    fn send_event(&self, _: String) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn push_video_rgb_or_i420(&self, _: VideoPixelFormat, _: u32, _: u32, _: Vec<u8>) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn push_audio_pcm16(&self, _: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok(TransportStats::default()) })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        if self.scenario == Scenario::StuckClose {
            return Box::pin(std::future::pending());
        }
        Box::pin(async { Ok(()) })
    }
}

struct ObservedRunner {
    inner: FormBOperatorRunner,
    timeout: Arc<AtomicU64>,
}

impl OperatorRunner for ObservedRunner {
    fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
        let budget = ctx.timeout_ms.clone();
        let measured = self.timeout.clone();
        let mut prepared = self.inner.prepare(ctx)?;
        let run = prepared.run;
        prepared.run = Box::pin(async move {
            measured.store(*budget.get().unwrap(), Ordering::Release);
            let started = std::time::Instant::now();
            let receipt = run.await;
            if receipt.verification_evidence.iter().any(|e| e.criterion_id == "settle") {
                let observed_ms = started.elapsed().as_millis() as u64;
                assert!(receipt.elapsed_ms >= 250 && receipt.elapsed_ms + 100 >= observed_ms,
                    "runner missed wait_for: reported {}ms, observed {observed_ms}ms", receipt.elapsed_ms);
            }
            receipt
        });
        Ok(prepared)
    }
}

async fn check_host_cleanup() {
    let home = PathBuf::from(std::env::var_os("KIKIDIVE_HOME").unwrap());
    let config = home.join("config.toml");
    let runtime_file = crate::device_runtime_file::resolve_device_runtime_file_path(&config);
    let mut app = AppConfig::default();
    app.skydive.access_method = SkydiveAccessMethod::Relay;
    app.ui.skydive_gateway.key_env = Some("W3B_LOOPBACK_KEY".into());
    app.ui.skydive_gateway.base_url = "http://127.0.0.1:9".into();
    let mut overrides = SkydiveConnectCliOverrides {
        config_path: Some(config.clone()),
        surface_plan: Some(home.join("absent.json")),
        skip_audio_uplink: true,
        headless: true,
        ..Default::default()
    };
    let error = build_production_runtime_with_gate(&app, home.join("ipc"), overrides.clone(), None)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("absent.json"));
    assert!(!runtime_file.exists());
    assert!(crate::resident_daemon::shared_device_runtime_for_config(Some(&config)).is_none());
    overrides.surface_plan = None;
    let mut runtime = build_production_runtime_with_gate(&app, home.join("ipc"), overrides, None)
        .await
        .unwrap();
    assert!(runtime_file.exists());
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    runtime.cancel_token = Some(cancel);
    let error = run_connect_with_runtime(runtime).await.unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert!(!runtime_file.exists());
    assert!(crate::resident_daemon::shared_device_runtime_for_config(Some(&config)).is_none());
}

async fn run_case(scenario: Scenario) {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let posts = Arc::new(AtomicUsize::new(0));
    let receiver = posts.clone();
    let http = axum::Router::new().route(
        "/realtime/sd",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| async move {
            assert_eq!(body["session"]["model"], "sky-test");
            receiver.fetch_add(1, Ordering::Release);
            let mut headers = axum::http::HeaderMap::new();
            if scenario != Scenario::MissingEcho {
                headers.insert("x-cpr-skydive-media-mode", "cpr_relay".parse().unwrap());
            }
            (
                axum::http::StatusCode::CREATED,
                headers,
                axum::Json(json!({
                    "session":{"id":"rtc_upstream"}, "transport":{"type":"webrtc", "sdp":"v=0\r\ns=answer\r\n"},
                    "response_id":"not_the_session"
                })),
            )
        }),
    );
    let serving = tokio::spawn(async move { axum::serve(listener, http).await.unwrap() });
    let crossed_second = Arc::new(AtomicBool::new(false));
    let outcome = crossed_second.clone();
    let runner = FormBOperatorRunner::new().with_skydive_transport_factory(Arc::new(move || {
        let (sender, events) = mpsc::unbounded_channel();
        Box::new(Peer {
            scenario,
            sender,
            events: tokio::sync::Mutex::new(events),
            crossed_second: outcome.clone(),
        })
    }));
    let cfg = format!(
        r#"version = 1
local_only = true
[control]
operator_timeout_ms = 1000
[ui.skydive_gateway]
base_url = "http://{address}"
key_env = "W3B_LOOPBACK_KEY"
[skydive]
access_method = "relay"
model = "sky-test"
headless = true
timeout_secs = 30
"#
    );
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, &cfg).unwrap();
    let pipe = if cfg!(windows) {
        PathBuf::from(format!(r"\\.\pipe\w3b-sky-{}", Uuid::new_v4()))
    } else {
        dir.path().join("ipc.sock")
    };
    let timeout = Arc::new(AtomicU64::new(0));
    let (server, devices) = launch_resident_with_host(
        AppConfig::from_toml_str(&cfg).unwrap(),
        Default::default(),
        Some(dir.path().into()),
        config_path,
        true,
        false,
        Backends {
            desktop: Some(Arc::new(divekit_desktop::desktop::FakeDesktop::new())),
            audio: Some(Arc::new(kiki_dive_runtime::audio::MockAudio::new())),
            overlay: Some(Arc::new(kiki_dive_runtime::overlay::NoopOverlay::new())),
            operator_runner: Some(Arc::new(ObservedRunner {
                inner: runner,
                timeout: timeout.clone(),
            })),
        },
        &pipe,
    )
    .await
    .unwrap();
    let mut contract = json!({
        "schema_version":2, "engine":"auto", "mode":"observe", "goal":"check status", "target":"phone:Z",
        "acceptance_criteria":[{"id":"c1", "description":"read status"}]
    });
    if scenario == Scenario::Running {
        contract["acceptance_criteria"][0] = json!({
            "id":"settle", "description":"wait for text not present on the simulated phone",
            "wait_for":{"check":{"kind":"text_contains", "text":"not present"}, "timeout_ms":250}
        });
    }
    if scenario == Scenario::StuckClose {
        contract["budget"] = json!({"timeout_ms":2000});
    }
    let request = serde_json::from_value(json!({"contract":contract})).unwrap();
    let start = server.request(IpcRequest::OperatorRunV2(request)).await;
    let IpcResponse::OperatorRunV2(ack) = start else {
        panic!("{start:?}")
    };
    assert!(ack.binding.unwrap().wire.protocol.is_none());
    let wait = server
        .request(IpcRequest::OperatorControlV2(OperatorControlV2::Wait {
            tasks: vec![ack.task_id],
            wait_ms: 25_000,
        }))
        .await;
    let IpcResponse::OperatorControlV2(OperatorControlV2Response::Wait(mut waited)) = wait else {
        panic!("{wait:?}")
    };
    let receipt = waited.ready.pop().expect("turn settled").receipt.unwrap();
    server.cancellation_token().cancel();
    devices.shutdown().await.unwrap();
    server.release_operator_store();
    serving.abort();
    let _ = serving.await;
    assert_eq!(posts.load(Ordering::Acquire), 1, "{scenario:?}: {receipt:?}");
    assert_eq!(receipt.engine, OperatorEngine::Skydive);
    let binding = receipt.binding.as_ref().unwrap();
    assert_eq!(binding.wire.protocol.as_deref(), Some("skydive_realtime"));
    assert_eq!(binding.wire.model.as_deref(), Some("sky-test"));
    assert_eq!(
        binding.confirmed.as_ref().unwrap().session_id.as_deref(),
        Some("rtc_upstream")
    );
    match scenario {
        Scenario::MissingEcho => assert!(
            receipt.blocker.as_ref().unwrap().detail.contains("media mode"),
            "{receipt:?}"
        ),
        Scenario::MissingTool => assert!(
            receipt.blocker.as_ref().unwrap().detail.contains("send_user_message"),
            "{receipt:?}"
        ),
        Scenario::Running => {
            assert_eq!(timeout.load(Ordering::Acquire), 30_000);
            assert!(crossed_second.load(Ordering::Acquire), "{receipt:?}");
            assert_eq!(receipt.verification_evidence[0].criterion_id, "settle");
            assert!(receipt.elapsed_ms >= 1_500, "{receipt:?}");
        }
        Scenario::StuckClose => {
            assert_eq!(receipt.blocker.unwrap().code, "cleanup_unconfirmed");
            assert!(receipt.elapsed_ms >= 17_000);
        }
    }
}

#[tokio::test]
async fn micro_b_auto_sky_real_post_early_exit_timeout_and_cleanup() {
    // Isolate the credential file and per-user device locks from the parent process.
    if std::env::var_os("W3B_LOOPBACK_CHILD").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .kill_on_drop(true)
            .args([
                "--exact",
                "operator::signaling_tests::micro_b_auto_sky_real_post_early_exit_timeout_and_cleanup",
                "--nocapture",
            ])
            .env("W3B_LOOPBACK_CHILD", "1")
            .env("W3B_LOOPBACK_KEY", "sk-test-only-sky-loopback")
            .env("KIKIDIVE_HOME", dir.path())
            .env("RUSTCUA_LOCK_DIR", dir.path().join("locks"))
            .env(
                "KIKI_DIVE_DEVICE_RUNTIME_FILE",
                dir.path().join("device-ipc.runtime.json"),
            );
        #[cfg(windows)]
        child.creation_flags(0x0800_0000);
        let out = tokio::time::timeout(Duration::from_secs(60), child.output())
            .await
            .unwrap()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    check_host_cleanup().await;
    for case in [
        Scenario::MissingEcho,
        Scenario::MissingTool,
        Scenario::Running,
        Scenario::StuckClose,
    ] {
        run_case(case).await;
    }
}
