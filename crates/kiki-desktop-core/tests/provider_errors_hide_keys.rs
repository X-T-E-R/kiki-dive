//! A provider's error may repeat the key it was sent. Neither the answer to the user nor
//! the log may show it.
//!
//! The only test of this file: it changes its process's environment, and that is the
//! environment of every test running beside it.

mod common;

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::save_app_config_core;
use kiki_dive_runtime::config::{AppConfig, CredentialsStore, EnvFileStore, SecretValue};
use kiki_desktop_core::{
    DESKTOP_LOG_MAX_BYTES,
    assistant_power::AssistantPowerState,
    commands::{
        CapsuleTaskReceipt, DesktopAppState, reveal_secret_impl, save_secret_impl, start_assistant_session_impl,
        start_local_daemon_impl, submit_capsule_task_impl,
    },
    init_desktop_logging,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Nothing here opens a microphone or speaks.
const SILENT: &str = "\n[delivery]\nmode = \"text_only\"\n\n[delivery.tts]\nbackend = \"disabled\"\n\n[audio_input]\nmic_mode = \"off\"\n";

const PROXIES: [&str; 8] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

struct EnvGuard {
    key: String,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: no other test runs in this process.
        unsafe { std::env::set_var(key, value) };
        Self {
            key: key.to_owned(),
            prev,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: as above.
        match &self.prev {
            Some(prev) => unsafe { std::env::set_var(&self.key, prev) },
            None => unsafe { std::env::remove_var(&self.key) },
        }
    }
}

/// How the provider repeats the key.
#[derive(Clone, Copy)]
enum Echo {
    Http401Json,
    Http500Json,
    Http200Json,
    Http200Sse,
    Http200MalformedContentJson,
    Http200MalformedFinishReasonSse,
}

/// Fully consumes HTTP headers and `Content-Length` (or chunked) body before
/// replying so Windows TCP never sends RST / 10053 while the client is still
/// uploading a large prompt/screenshot payload. Returns `(headers, complete)`.
async fn read_full_http_request(stream: &mut tokio::net::TcpStream) -> (String, bool) {
    let mut raw = Vec::with_capacity(64 * 1024);
    let mut chunk = [0u8; 16 * 1024];
    let header_end = loop {
        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await else {
            return (String::from_utf8_lossy(&raw).into_owned(), false);
        };
        if n == 0 {
            return (String::from_utf8_lossy(&raw).into_owned(), false);
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_length = header_text
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let is_chunked = header_text.lines().any(|line| {
        line.split_once(':').is_some_and(|(name, val)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding") && val.to_ascii_lowercase().contains("chunked")
        })
    });
    let complete = if content_length > 0 {
        let expected_total = header_end + content_length;
        while raw.len() < expected_total {
            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await else {
                break;
            };
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        raw.len() == expected_total
    } else if is_chunked {
        while !raw[header_end..].windows(5).any(|w| w == b"0\r\n\r\n") {
            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await else {
                break;
            };
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        raw[header_end..].windows(5).any(|w| w == b"0\r\n\r\n")
    } else {
        true
    };
    (header_text, complete)
}

/// A provider that answers with the key it was sent, without any "Bearer " before it.
/// The flag says that a whole request came with that key.
async fn provider(key: &str, echo: Echo) -> (std::net::SocketAddr, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let key = key.to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let saw_key = Arc::new(AtomicBool::new(false));
    let saw = Arc::clone(&saw_key);
    let handle = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok(Ok((mut stream, _))) = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await else {
                break;
            };
            let (mut headers, mut complete) = read_full_http_request(&mut stream).await;
            if headers.starts_with("CONNECT ") {
                let _ = stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                let _ = stream.flush().await;
                (headers, complete) = read_full_http_request(&mut stream).await;
            }
            let expected = format!("Bearer {key}");
            let authorized = headers.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.trim().eq_ignore_ascii_case("authorization") && value.trim() == expected
                })
            });
            if complete && authorized {
                saw.store(true, Ordering::SeqCst);
            }
            let error = format!(
                r#"{{"error":{{"message":"Incorrect API key provided: {key}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#
            );
            let malformed_content = format!(
                r#"{{"choices":[{{"message":{{"content":{{"message":"{key}"}}}},"finish_reason":"stop"}}]}}"#
            );
            let malformed_finish_sse = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{key}\"}}]}}\n\ndata: [DONE]\n\n"
            );
            let (status, content_type, body) = match echo {
                Echo::Http401Json => ("401 Unauthorized", "application/json", error),
                Echo::Http500Json => ("500 Internal Server Error", "application/json", error),
                Echo::Http200Json => ("200 OK", "application/json", error),
                Echo::Http200Sse => ("200 OK", "text/event-stream", format!("data: {error}\n\n")),
                Echo::Http200MalformedContentJson => {
                    ("200 OK", "application/json", malformed_content)
                }
                Echo::Http200MalformedFinishReasonSse => {
                    ("200 OK", "text/event-stream", malformed_finish_sse)
                }
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });
    (addr, saw_key, handle)
}

struct Logs {
    current: PathBuf,
    previous: PathBuf,
}

impl Logs {
    /// The app's log, about to be full, so that it starts over on the way.
    fn start(config_dir: &std::path::Path) -> Self {
        let run = config_dir.join("run");
        fs::create_dir_all(&run).expect("run dir");
        let size = usize::try_from(DESKTOP_LOG_MAX_BYTES).expect("size") - 2_200;
        fs::write(run.join("desktop.log"), "earlier line\n".repeat(size / 13)).expect("earlier log");
        let current = init_desktop_logging(config_dir);
        Self {
            previous: run.join("desktop.log.1"),
            current,
        }
    }

    fn read(&self) -> String {
        let previous = fs::read_to_string(&self.previous).unwrap_or_default();
        previous + &fs::read_to_string(&self.current).expect("read desktop.log")
    }

    /// The task failed and says why, here and in the log, without the key.
    fn check(&self, case: &Case, receipt: &CapsuleTaskReceipt) {
        let Case { label, sentinel, .. } = case;
        assert!(!receipt.ok, "[{label}] provider error must fail capsule task");
        let error = receipt.error.as_deref().unwrap_or_default();
        assert!(
            error.contains(case.marker),
            "[{label}] receipt.error must carry '{}': {error:?}",
            case.marker
        );
        if let Some(invented) = case.never {
            assert!(
                !error.contains(invented),
                "[{label}] receipt.error must NOT fabricate '{invented}': {error:?}"
            );
        }
        assert!(
            !error.contains(sentinel),
            "[{label}] receipt.error shows the key: {error:?}"
        );

        let log = self.read();
        assert!(!log.contains(sentinel), "[{label}] the log shows '{sentinel}'");
        let last = |event: &str| log.lines().rev().find(|line| line.contains(event));
        let route = last("Brain route attempt failed");
        assert!(
            route.is_some_and(|line| line.contains(case.route) && line.contains(case.marker)),
            "[{label}] the route's failure must be logged with '{}' and '{}': {route:?}",
            case.route,
            case.marker
        );
        let done = last("submit_capsule_task_done");
        assert!(
            done.is_some_and(|line| line.contains(case.marker) && line.contains("elapsed_ms=")),
            "[{label}] the task's end must be logged with '{}' and elapsed_ms=: {done:?}",
            case.marker
        );
    }
}

/// Where the key comes from.
#[derive(Clone, Copy, PartialEq)]
enum Key {
    SavedInTheApp,
    InTheFile,
    InTheEnvironment,
}

struct Case {
    label: &'static str,
    route: &'static str,
    credential: &'static str,
    sentinel: &'static str,
    key: Key,
    echo: Echo,
    marker: &'static str,
    /// Must not be made up for the user.
    never: Option<&'static str>,
}

/// Starts the service, asks the chat engine something and ends the service.
async fn ask(state: &DesktopAppState) -> CapsuleTaskReceipt {
    start_local_daemon_impl(state, None).await.expect("start the service");
    let started = start_assistant_session_impl(state, None, Some("chat".to_owned()), None)
        .await
        .expect("power on chat");
    assert_eq!(started.power, AssistantPowerState::On);
    let receipt = submit_capsule_task_impl(state, "hello".to_owned(), Some("chat".to_owned()), None).await;
    state.shutdown_embedded_daemon_async().await;
    receipt
}

async fn run(logs: &Logs, case: Case) {
    let Case { label, sentinel, .. } = case;
    let home = tempfile::tempdir().expect("tempdir");
    let _home = EnvGuard::set("KIKIDIVE_HOME", home.path());
    let _key = (case.key == Key::InTheEnvironment).then(|| EnvGuard::set(case.credential, sentinel));
    let state = DesktopAppState::with_config_dir(home.path().to_path_buf());
    let (addr, saw_key, server) = provider(sentinel, case.echo).await;
    let (name, model) = case.route.split_once('/').expect("provider/model");
    let config = AppConfig::from_toml_str(&format!(
        "version = 1\nlocal_only = false\n\n[control]\ndefault_engine = \"chat\"\n\n[routing]\nspeech = \"disabled\"\nbrain = \"{name}\"\n\n[providers.{name}]\nkind = \"openai-compatible\"\nendpoint = \"http://{addr}/v1\"\nmodel = \"{model}\"\ncredential_name = \"{}\"\n{SILENT}",
        case.credential
    ))
    .expect("config");
    save_app_config_core(&state, &config).expect("save config");
    let slot = format!("provider:{name}");
    match case.key {
        Key::SavedInTheApp => {
            save_secret_impl(&state, &slot, sentinel).expect("save key");
        }
        Key::InTheFile => EnvFileStore::for_config_dir(home.path())
            .store(case.credential, &SecretValue::new(sentinel))
            .expect("seed key file"),
        Key::InTheEnvironment => {}
    }
    let revealed = reveal_secret_impl(&state, &slot).expect("reveal");
    assert_eq!(revealed.value.as_deref(), Some(sentinel));
    match case.key {
        Key::SavedInTheApp => {}
        Key::InTheFile => assert_eq!(revealed.source, "stored"),
        Key::InTheEnvironment => assert_eq!(revealed.source, "system_env"),
    }

    let receipt = ask(&state).await;
    server.abort();
    assert!(
        saw_key.load(Ordering::SeqCst),
        "[{label}] the provider must have received the whole request with the key"
    );
    logs.check(&case, &receipt);
}

/// A preset without `api_key_env` or `credential_name` takes the key its kind implies. Its
/// `.invalid` host is reached through a proxy that is the mock provider.
async fn run_implied_key(logs: &Logs, case: Case) {
    let sentinel = case.sentinel;
    let home = tempfile::tempdir().expect("tempdir");
    let _home = EnvGuard::set("KIKIDIVE_HOME", home.path());
    let _key = EnvGuard::set(case.credential, sentinel);
    let state = DesktopAppState::with_config_dir(home.path().to_path_buf());
    let (addr, saw_key, server) = provider(sentinel, case.echo).await;
    let proxy = format!("http://{addr}");
    let _proxies: Vec<_> = PROXIES[..4].iter().map(|name| EnvGuard::set(name, &proxy)).collect();

    let config = AppConfig::from_toml_str(&format!(
        "version = 1\nlocal_only = false\n\n[control]\ndefault_engine = \"chat\"\n\n[routing]\nspeech = \"disabled\"\nbrain = \"deepseek\"\n\n[providers.deepseek]\nkind = \"deepseek\"\nendpoint = \"http://deepseek.invalid\"\nmodel = \"deepseek-chat\"\n{SILENT}"
    ))
    .expect("config");
    let brain = kiki_dive_cli::brain_run::BrainConfig::from_app(&config).expect("route");
    let credential = &brain.plan.brain_route().expect("a brain route").credential;
    assert!(
        matches!(credential, cua_brain::catalog::CredentialRef::EnvVar(name) if name.as_str() == case.credential),
        "{credential:?}"
    );
    save_app_config_core(&state, &config).expect("save config");

    let receipt = ask(&state).await;
    server.abort();
    assert!(
        saw_key.load(Ordering::SeqCst),
        "[{}] the provider must have received the key: {receipt:?}",
        case.label
    );
    logs.check(&case, &receipt);
    // Local `redact_text` is a verbatim passthrough stub per personal-assistant diagnostics policy.
    assert_eq!(
        kiki_dive_cli::redact::redact_text(&format!("non-http detail {sentinel}")),
        format!("non-http detail {sentinel}")
    );
}

#[tokio::test]
async fn a_key_the_provider_repeats_is_never_shown_or_logged() {
    // The mock provider is not to be asked through a proxy of this computer.
    let _no_proxies: Vec<_> = PROXIES.iter().map(|name| EnvGuard::set(name, "")).collect();
    let log_dir = tempfile::tempdir().expect("log tempdir");
    let logs = Logs::start(log_dir.path());
    let refused = |label, route, credential, sentinel, key| Case {
        label,
        route,
        credential,
        sentinel,
        key,
        echo: Echo::Http401Json,
        marker: "401",
        never: None,
    };
    // The error is inside a 200: what the provider wrote is left out, and nobody claims a 401.
    let inside_200 = |label, route, credential, sentinel, echo| Case {
        label,
        route,
        credential,
        sentinel,
        key: Key::InTheEnvironment,
        echo,
        marker: "backend_invalid_response",
        never: Some("401"),
    };
    let cases = [
        refused(
            "long, saved in the app",
            "loopback-byok/gpt-4o-mini",
            "CUSTOM_BYOK_F1_LONG",
            "byok-custom-sentinel-7f3a9c2e1b4d",
            Key::SavedInTheApp,
        ),
        refused(
            "long, only in the file",
            "loopback-existing/gpt-4o-mini",
            "CUSTOM_BYOK_F1_EXISTING",
            "byok-preexisting-long-9e2c4a6b8d0f",
            Key::InTheFile,
        ),
        refused(
            "three characters, only in the file",
            "loopback-short/gpt-4o-mini",
            "CUSTOM_SHORT_FILE_KEY",
            "q7z",
            Key::InTheFile,
        ),
        refused(
            "three characters, only in the environment",
            "loopback-short-env/gpt-4o-mini",
            "CUSTOM_SHORT_ENV_KEY",
            "v9x",
            Key::InTheEnvironment,
        ),
        inside_200(
            "JSON",
            "loopback-200-json/gpt-4o-mini",
            "CUSTOM_SHORT_200_JSON_KEY",
            "k3m",
            Echo::Http200Json,
        ),
        inside_200(
            "SSE",
            "loopback-200-sse/gpt-4o-mini",
            "CUSTOM_SHORT_200_SSE_KEY",
            "m4p",
            Echo::Http200Sse,
        ),
        Case {
            label: "malformed 200 JSON content echoing 3-byte key",
            route: "loopback-200-bad-content/gpt-4o-mini",
            credential: "CUSTOM_SHORT_BAD_CONTENT_KEY",
            sentinel: "w2n",
            key: Key::InTheEnvironment,
            echo: Echo::Http200MalformedContentJson,
            marker: "completion content must be a string or text parts, got object",
            never: Some("401"),
        },
        Case {
            label: "malformed 200 SSE finish_reason echoing 3-byte key",
            route: "loopback-200-bad-finish/gpt-4o-mini",
            credential: "CUSTOM_SHORT_BAD_FINISH_KEY",
            sentinel: "r8j",
            key: Key::InTheEnvironment,
            echo: Echo::Http200MalformedFinishReasonSse,
            marker: "unsupported Chat finish_reason",
            never: Some("401"),
        },
        Case {
            label: "500 JSON echoing 3-byte key",
            route: "loopback-500-json/gpt-4o-mini",
            credential: "CUSTOM_SHORT_500_KEY",
            sentinel: "z5h",
            key: Key::InTheEnvironment,
            echo: Echo::Http500Json,
            marker: "500",
            never: Some("401"),
        },
    ];
    let implied = refused(
        "implied by the preset",
        "deepseek/deepseek-chat",
        "DEEPSEEK_API_KEY",
        "sk-deepseek-implicit-sentinel-88442211",
        Key::InTheEnvironment,
    );
    let mut sentinels = vec![implied.sentinel];
    for case in cases {
        sentinels.push(case.sentinel);
        run(&logs, case).await;
    }
    run_implied_key(&logs, implied).await;

    assert!(logs.previous.exists(), "the log must have started over on the way");
    let log = logs.read();
    for sentinel in sentinels {
        assert!(!log.contains(sentinel), "'{sentinel}' is in the log in the end");
    }
}
