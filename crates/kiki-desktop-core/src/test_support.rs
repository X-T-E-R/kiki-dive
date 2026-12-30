//! Shared by the unit tests.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use kiki_dive_runtime::config::{AppConfig, EnvFileStore};

use crate::{
    capsule::layout::{MonitorWorkArea, PhysicalRect},
    commands::{DesktopAppState, DesktopConfigSnapshot, change_config_core, save_config_to_dir},
    host::{
        CapsulePlacement, DesktopApp, DesktopEvent, DesktopEvents, PluginOverlaySpec, Received, SettingsTarget,
        WindowHost,
    },
};

/// Replaces the whole saved configuration. The app never does this; tests use it
/// to put a configuration in place.
pub(crate) fn save_app_config_core(
    state: &DesktopAppState,
    cfg: &AppConfig,
) -> Result<DesktopConfigSnapshot, String> {
    let cfg = cfg.clone();
    change_config_core(state, |current| {
        *current = cfg;
        Ok(())
    })
}

#[derive(Debug)]
pub(crate) struct FakeWindowState {
    pub monitor: MonitorWorkArea,
    pub rect: Option<PhysicalRect>,
    pub visible: bool,
    pub overlays: Vec<PluginOverlaySpec>,
    pub settings: Vec<SettingsTarget>,
    pub in_screenshots: bool,
    /// What placing or showing the capsule fails with.
    pub refuse_placement: Option<String>,
    /// How long a move of the capsule takes.
    pub move_takes: Duration,
}

/// Windows that only remember what they were told.
#[derive(Debug)]
pub(crate) struct FakeWindows(Mutex<FakeWindowState>);

impl FakeWindows {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(FakeWindowState {
            monitor: MonitorWorkArea::new(PhysicalRect::new(0, 0, 1920, 1040), 1.0),
            rect: None,
            visible: false,
            overlays: Vec::new(),
            settings: Vec::new(),
            in_screenshots: false,
            refuse_placement: None,
            move_takes: Duration::ZERO,
        })))
    }

    pub(crate) fn with<T>(&self, f: impl FnOnce(&mut FakeWindowState) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    fn place(&self, rect: PhysicalRect, show: bool) -> Result<(), String> {
        self.with(|w| {
            if let Some(err) = &w.refuse_placement {
                return Err(err.clone());
            }
            w.rect = Some(rect);
            w.visible |= show;
            Ok(())
        })
    }
}

impl WindowHost for FakeWindows {
    fn monitors(&self) -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String> {
        Ok(self.with(|w| (vec![w.monitor], w.monitor)))
    }

    fn show_capsule(&self, placement: CapsulePlacement) -> Result<(), String> {
        self.place(placement.rect, true)
    }

    fn place_capsule(&self, rect: PhysicalRect) -> Result<(), String> {
        std::thread::sleep(self.with(|w| w.move_takes));
        self.place(rect, false)
    }

    fn hide_capsule(&self) -> Result<(), String> {
        self.with(|w| w.visible = false);
        Ok(())
    }

    fn capsule_visible(&self) -> Result<bool, String> {
        Ok(self.with(|w| w.visible))
    }

    fn capsule_rect(&self) -> Result<Option<PhysicalRect>, String> {
        Ok(self.with(|w| w.rect))
    }

    fn capsule_in_screenshots(&self) -> Result<bool, String> {
        Ok(self.with(|w| w.in_screenshots))
    }

    fn open_settings(&self, target: SettingsTarget) -> Result<(), String> {
        self.with(|w| w.settings.push(target));
        Ok(())
    }

    fn set_plugin_overlays(&self, overlays: Vec<PluginOverlaySpec>) -> Result<(), String> {
        self.with(|w| w.overlays = overlays);
        Ok(())
    }

    fn quit(&self) {}
}

/// An app on `config_dir` with fake windows. Call inside a runtime.
pub(crate) fn test_app(config_dir: &Path) -> (DesktopApp, Arc<FakeWindows>) {
    let app = DesktopApp::new(
        DesktopAppState::with_config_dir(config_dir.to_path_buf()),
        tokio::runtime::Handle::current(),
    );
    let windows = FakeWindows::new();
    app.connect_windows(windows.clone())
        .expect("no other windows are connected");
    (app, windows)
}

/// Minimal non-blocking HTTP/1.1 test server on a real loopback socket.
/// Records every raw request (headers + body) and replies with a fixed JSON body.
pub(crate) struct TestHttpServer {
    pub(crate) url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TestHttpServer {
    pub(crate) fn start(status: u16, body: &'static str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let request_log = Arc::clone(&requests);
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let request = read_http_request(&mut stream);
                        request_log.lock().expect("lock").push(request);
                        let reason = if (200..300).contains(&status) { "OK" } else { "Error" };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                        let _ = std::io::Write::flush(&mut stream);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("lock").clone()
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Serves one file that takes far longer to arrive than a test runs.
#[cfg(feature = "voice-hub")]
pub(crate) struct SlowFile {
    pub(crate) url: String,
}

#[cfg(feature = "voice-hub")]
impl SlowFile {
    pub(crate) fn start() -> Self {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                std::thread::spawn(move || {
                    let request = read_http_request(&mut stream);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nETag: \"slow\"\r\nConnection: close\r\n\r\n",
                    );
                    while !request.starts_with("HEAD") && stream.write_all(&[7; 256]).is_ok() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                });
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/slow.gguf"),
        }
    }
}

/// The next connection. One that never comes fails the test instead of hanging it.
pub(crate) fn accept(listener: &std::net::TcpListener) -> std::net::TcpStream {
    let patience = Duration::from_secs(10);
    let asked = std::time::Instant::now();
    listener.set_nonblocking(true).expect("nonblocking listener");
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking stream");
                stream.set_read_timeout(Some(patience)).expect("read timeout");
                return stream;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(asked.elapsed() < patience, "nobody connected within {patience:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("accept: {err}"),
        }
    }
}

pub(crate) fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return String::from_utf8_lossy(&buffer).into_owned(),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(_) => return String::from_utf8_lossy(&buffer).into_owned(),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut content_length = 0usize;
    for line in head.split("\r\n") {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let mut full = head;
    full.push_str("\r\n\r\n");
    full.push_str(&String::from_utf8_lossy(&body));
    full
}

/// What the chat engine sends back for a turn it finished.
pub(crate) fn chat_result(summary: &str) -> kiki_dive_cli::brain_run::BrainRunResult {
    use kiki_dive_cli::replay::{B1_EVIDENCE_SCHEMA_VERSION, B1ModelRoute, B1TaskEvidence};
    let id = uuid::Uuid::new_v4();
    let (provider, model) = ("openai".to_owned(), "gpt-test".to_owned());
    kiki_dive_cli::brain_run::BrainRunResult {
        task_id: id,
        session_id: id,
        route: "primary".to_owned(),
        provider: provider.clone(),
        model: model.clone(),
        local_only: false,
        completed: true,
        verified: false,
        verification_evidence: Vec::new(),
        hit_round_limit: false,
        summary: summary.to_owned(),
        actions_planned: 0,
        actions_executed: 0,
        cost_micro_usd: 0,
        usage: serde_json::json!({}),
        evidence: B1TaskEvidence {
            schema_version: B1_EVIDENCE_SCHEMA_VERSION,
            task_id: id,
            session_id: id,
            timestamp_ms: 0,
            model_route: B1ModelRoute {
                role: "brain".to_owned(),
                provider,
                model,
            },
            cost_micro_usd: 0,
            action_receipt: None,
            replay: None,
        },
        replay_completed: false,
        replay_elapsed_ms: 0,
        stopped: false,
        warnings: Vec::new(),
    }
}

/// Real resident `DaemonServer` bound to an isolated IPC endpoint + temp config dir.
pub(crate) struct TestDaemon {
    pub(crate) endpoint: PathBuf,
    pub(crate) server: kiki_dive_runtime::daemon::DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: tempfile::TempDir,
}

impl TestDaemon {
    pub(crate) async fn start(with_delivery: bool) -> Self {
        let endpoint = offline_pipe("test-daemon");
        Self::start_at(endpoint, with_delivery).await
    }

    pub(crate) async fn start_at(endpoint: PathBuf, with_delivery: bool) -> Self {
        let dir = tempfile::tempdir().expect("daemon tempdir");
        let config_dir = dir.path().join("config");
        let cfg = AppConfig::default();
        save_config_to_dir(&config_dir, &cfg).expect("seed daemon config");
        let server = simulated_service(
            config_dir.join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME),
            cfg,
            with_delivery,
        )
        .await;
        let handle = kiki_dive_runtime::daemon::spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc server");
        Self {
            endpoint,
            server,
            handle,
            _dir: dir,
        }
    }

    pub(crate) fn config_dir(&self) -> PathBuf {
        self._dir.path().join("config")
    }

    pub(crate) async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

/// The service itself, on a pretend desktop.
pub(crate) async fn simulated_service(
    config_path: PathBuf,
    cfg: AppConfig,
    with_delivery: bool,
) -> kiki_dive_runtime::daemon::DaemonServer {
    use kiki_dive_runtime::{
        audio::AudioDuplexGate,
        control::{ControlConfig, ControlHandle, ControlRuntime},
        daemon::DaemonServer,
        delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
        desktop::{DesktopBackend, FakeDesktop},
        models::tts::TtsSynthesisRequest,
        overlay::{NoopOverlay, Overlay},
        telemetry::JsonlLedger,
    };
    let dir = config_path.parent().expect("config dir").to_owned();
    let env_store = EnvFileStore::new(dir.join("env"));
    let models = kiki_dive_runtime::models::routing::build_models_for_app(&cfg, &env_store).expect("server model bundle");
    let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
    let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
    let control = ControlHandle::start_with_runtime(
        ControlConfig::from(&cfg),
        Arc::clone(&desktop),
        Arc::clone(&overlay),
        None,
        models,
        ControlRuntime::default(),
    )
    .await
    .expect("control handle");
    let ledger = Arc::new(JsonlLedger::new(dir.join("ledger")).expect("ledger"));
    let server = DaemonServer::new_with_options(
        control,
        overlay,
        config_path,
        &cfg,
        ledger,
        None,
        None,
        None,
        Some(desktop),
    )
    .expect("daemon server");
    if !with_delivery {
        return server;
    }
    let effective_delivery = cfg
        .resolve_delivery(None, None, false)
        .map(|resolved| resolved.effective)
        .unwrap_or_default();
    let delivery: Arc<UserMessageDeliveryService> = UserMessageDeliveryService::new(
        DeliveryStore::open_in_memory().expect("in-memory delivery store"),
        RuntimeEventHub::default(),
        None,
        AudioDuplexGate::new(),
        None,
        None,
        effective_delivery,
        TtsSynthesisRequest::default(),
    );
    let ticking = Arc::clone(&delivery);
    let cancel = server.cancellation_token();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = interval.tick() => ticking.tick().await,
            }
        }
    });
    server.with_delivery(delivery)
}

/// The first event `pick` wants, within ten seconds.
pub(crate) async fn next_event<T>(
    events: &mut DesktopEvents,
    what: &str,
    mut pick: impl FnMut(DesktopEvent) -> Option<T>,
) -> T {
    let search = async {
        loop {
            match events.recv().await.expect("the app is running") {
                Received::Event(event) => {
                    if let Some(found) = pick(*event) {
                        return found;
                    }
                }
                Received::Lagged => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), search)
        .await
        .unwrap_or_else(|_| panic!("no event: {what}"))
}

/// Checks `ready` until it holds, for at most ten seconds.
pub(crate) async fn eventually<F: Future<Output = bool>>(what: &str, mut ready: impl FnMut() -> F) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready().await {
        assert!(std::time::Instant::now() < deadline, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An endpoint nobody serves yet.
pub(crate) fn offline_pipe(label: &str) -> PathBuf {
    let id = uuid::Uuid::new_v4().simple();
    if cfg!(windows) {
        PathBuf::from(format!(r"\\.\pipe\kiki-desktop-test-{label}-{id}"))
    } else {
        // A socket's path is short, and the service makes its directory private,
        // which macOS refuses for the shared temporary one.
        std::env::temp_dir().join(format!("kd-{}", &id.to_string()[..12])).join("ipc")
    }
}
