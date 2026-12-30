//! Shared integration-test fixtures for the `kikidive` single binary.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiki_dive_runtime::audio::AudioDuplexGate;
use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
use kiki_dive_runtime::control::{
    ControlConfig, ControlHandle, ControlRuntime, CoreControlConfig, CoreControlHandle,
};
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::daemon::{DaemonServer, spawn_ipc_server};
use kiki_dive_runtime::delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService};
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
use kiki_dive_runtime::overlay::{NoopOverlay, Overlay};
use kiki_dive_runtime::telemetry::JsonlLedger;
use uuid::Uuid;

/// Path to the compiled `kikidive` binary under test.
pub fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

/// Isolate HOME/USERPROFILE so the CLI resolves a temporary config directory.
pub fn isolated_home(command: &mut Command, home: &std::path::Path) {
    command.env("HOME", home).env("USERPROFILE", home);
}

/// Non-uniform 1280x720 desktop frame so actions are not mistaken for a
/// blank-screen risk condition by the local decider.
pub fn non_blank_frame() -> image::RgbaImage {
    image::RgbaImage::from_fn(1280, 720, |x, y| {
        image::Rgba([
            u8::try_from(x % 256).unwrap_or(0),
            u8::try_from(y % 256).unwrap_or(0),
            96,
            255,
        ])
    })
}

/// Unique IPC endpoint (named pipe on Windows, socket path on Unix).
pub fn unique_pipe(prefix: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\rustcua-{prefix}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ))
    }
    #[cfg(unix)]
    {
        // The service makes the socket's directory private, which the system refuses for the
        // temporary directory itself. Socket paths are limited to about 100 bytes.
        let unique = Uuid::new_v4().simple().to_string();
        std::env::temp_dir()
            .join(format!("rustcua-{}", &unique[..12]))
            .join(format!("{prefix}.sock"))
    }
}

/// One HTTP request captured by [`HttpFixture`].
#[derive(Clone, Debug)]
pub struct RecordedHttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RecordedHttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Scripted loopback HTTP response.
#[derive(Clone, Debug)]
pub struct MockHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl MockHttpResponse {
    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.to_string(),
        }
    }

    pub fn raw(status: u16, content_type: &str, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body: body.into(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_request(stream: &mut TcpStream) -> Option<RecordedHttpRequest> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (target, None),
    };
    Some(RecordedHttpRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

/// Loopback HTTP fixture used by CPR and OpenAI-compatible model tests.
pub struct HttpFixture {
    pub base_url: String,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HttpFixture {
    pub fn start(
        handler: impl Fn(&RecordedHttpRequest) -> MockHttpResponse + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("listener addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_shutdown = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            while !thread_shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // On Windows an accepted socket inherits the listener's
                        // non-blocking mode; switch it back so header/body reads
                        // block until data arrives or the timeout expires.
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        let Some(request) = read_request(&mut stream) else {
                            continue;
                        };
                        let response = handler(&request);
                        thread_requests
                            .lock()
                            .expect("requests lock")
                            .push(request);
                        let mut raw = format!(
                            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            response.status,
                            reason_phrase(response.status),
                            response.body.len()
                        );
                        for (name, value) in &response.headers {
                            raw.push_str(name);
                            raw.push_str(": ");
                            raw.push_str(value);
                            raw.push_str("\r\n");
                        }
                        raw.push_str("\r\n");
                        raw.push_str(&response.body);
                        let _ = stream.write_all(raw.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    pub fn requests(&self) -> Vec<RecordedHttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Isolated Form B `DaemonServer` with a real core surface and a fake desktop.
pub struct FormBDaemon {
    pub endpoint: PathBuf,
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _config_dir: tempfile::TempDir,
    _ledger_dir: tempfile::TempDir,
    _env_dir: tempfile::TempDir,
}

impl FormBDaemon {
    pub async fn start(server_app: &DeskAppConfig, desktop: Arc<dyn DesktopBackend>) -> Self {
        let env_dir = tempfile::tempdir().expect("env dir");
        let store = kiki_dive_runtime::config::EnvFileStore::new(env_dir.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(server_app, &store)
            .expect("server model bundle");
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(server_app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control handle");
        let config_dir = tempfile::tempdir().expect("config dir");
        let config_path = config_dir.path().join("deskdive.toml");
        std::fs::write(&config_path, "").expect("write placeholder config");
        let ledger_dir = tempfile::tempdir().expect("ledger dir");
        let ledger = Arc::new(JsonlLedger::new(ledger_dir.path().to_path_buf()).expect("ledger"));
        let mut server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            server_app,
            ledger,
            None,
            None,
            None,
            Some(Arc::clone(&desktop)),
        )
        .expect("daemon server");
        // Resident delivery service: parity with the production daemon so CLI
        // deliveries persist in one owner and are readable via IpcRequest.
        let effective_delivery = server_app
            .resolve_delivery(None, None, false)
            .map(|resolved| resolved.effective)
            .unwrap_or_default();
        let delivery_store = DeliveryStore::open_in_memory().expect("in-memory delivery store");
        let delivery: Arc<UserMessageDeliveryService> = UserMessageDeliveryService::new(
            delivery_store,
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            None,
            None,
            effective_delivery,
            TtsSynthesisRequest::default(),
        );
        let tick_service = Arc::clone(&delivery);
        let tick_cancel = server.cancellation_token();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(25));
            loop {
                tokio::select! {
                    biased;
                    _ = tick_cancel.cancelled() => break,
                    _ = interval.tick() => tick_service.tick().await,
                }
            }
        });
        server = server.with_delivery(delivery);
        let endpoint = unique_pipe("e1");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc server");
        Self {
            endpoint,
            server,
            handle,
            _config_dir: config_dir,
            _ledger_dir: ledger_dir,
            _env_dir: env_dir,
        }
    }

    /// Cancelling this token takes the service away mid-run.
    pub fn stop_token(&self) -> tokio_util::sync::CancellationToken {
        self.server.cancellation_token()
    }

    pub async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

/// Isolated core IPC service backed by a real control runtime and fake desktop.
pub struct CoreDaemonFixture {
    pub endpoint: PathBuf,
    pub desktop: Arc<FakeDesktop>,
    server: CoreDaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _lock_dir: tempfile::TempDir,
    _socket_dir: Option<tempfile::TempDir>,
}

impl CoreDaemonFixture {
    pub async fn start() -> Self {
        let lock_dir = tempfile::tempdir().expect("lock dir");
        let desktop = Arc::new(FakeDesktop::new());
        desktop
            .set_frame(non_blank_frame())
            .expect("seed fake desktop frame");
        let desktop_arc: Arc<FakeDesktop> = Arc::clone(&desktop);
        let desktop_trait: Arc<dyn DesktopBackend> = desktop_arc;
        let config = CoreControlConfig {
            lock_root: Some(lock_dir.path().to_path_buf()),
            ..CoreControlConfig::default()
        };
        let control = CoreControlHandle::start(config, desktop_trait)
            .await
            .expect("core control");
        let server = CoreDaemonServer::new(control, None);
        let endpoint = unique_pipe("core");
        #[cfg(unix)]
        let socket_dir = Some(tempfile::tempdir().expect("socket dir"));
        #[cfg(not(unix))]
        let socket_dir = None;
        let handle = spawn_core_ipc_server(endpoint.clone(), server.clone()).expect("spawn core ipc");
        Self {
            endpoint,
            desktop,
            server,
            handle,
            _lock_dir: lock_dir,
            _socket_dir: socket_dir,
        }
    }

    pub async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

/// Parse a shared TOML configuration as both kiki-dive-runtime and cua-brain configs.
pub fn shared_app_configs(toml_source: &str) -> (DeskAppConfig, cua_brain::routing::AppConfig) {
    let desk = DeskAppConfig::from_toml_str(toml_source).expect("Kiki Dive config parses");
    let brain = cua_brain::routing::AppConfig::from_toml_str(toml_source)
        .expect("cua-brain config parses");
    (desk, brain)
}
