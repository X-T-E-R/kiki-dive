//! The local service over fakes, listening where the app looks for it: no
//! desktop, no HUD, no network.
#![allow(dead_code)] // Each test takes what it needs.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use divekit_contract::InputFeedbackConfig;
use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    config::{AppConfig, EnvFileStore},
    control::{ControlConfig, ControlHandle, ControlRuntime},
    daemon::{DaemonServer, spawn_ipc_server},
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    desktop::{DesktopBackend, FakeDesktop},
    models::{routing::build_models_for_app, tts::TtsSynthesisRequest},
    overlay::{BoxFuture, BoxStream, NoopOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
    telemetry::JsonlLedger,
};
use kiki_desktop_core::DesktopApp;
use tokio::{sync::Semaphore, task::JoinHandle};

/// The HUD as the service sees it. It notes what it is told.
pub struct Hud {
    nothing: NoopOverlay,
    /// Each UI pack asked for, with the folder it is looked for under.
    pub packs: Mutex<Vec<(PathBuf, Option<String>)>>,
    /// Why it cannot use one.
    pub no_pack: Mutex<Option<String>>,
    in_use: Mutex<Option<InputFeedbackConfig>>,
    /// What was in use as each preview was asked for.
    pub previewed: Mutex<Vec<Option<InputFeedbackConfig>>>,
    /// A preview starts once there is a permit, with this look.
    pub preview: Semaphore,
    pub look: Mutex<InputFeedbackConfig>,
}

impl Hud {
    fn new() -> Self {
        Self {
            nothing: NoopOverlay::new(),
            packs: Mutex::default(),
            no_pack: Mutex::default(),
            in_use: Mutex::default(),
            previewed: Mutex::default(),
            preview: Semaphore::new(0),
            look: Mutex::new(InputFeedbackConfig::default()),
        }
    }
}

impl Overlay for Hud {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.nothing.presentation_slot()
    }
    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.nothing.present(scene)
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        self.nothing.events()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.nothing.hide_for_capture()
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.nothing.restore_after_capture()
    }
    fn set_ui_pack(&self, config_dir: &Path, pack_id: Option<&str>) -> Result<(), String> {
        self.packs
            .lock()
            .unwrap()
            .push((config_dir.to_owned(), pack_id.map(str::to_owned)));
        match self.no_pack.lock().unwrap().clone() {
            Some(reason) if pack_id.is_some() => Err(reason),
            _ => Ok(()),
        }
    }
    fn set_feedback_config(&self, look: InputFeedbackConfig) {
        *self.in_use.lock().unwrap() = Some(look);
    }
    fn begin_feedback_preview(
        &self,
        _: Option<InputFeedbackConfig>,
    ) -> BoxFuture<'_, Result<InputFeedbackConfig, OverlayError>> {
        let look = self.in_use.lock().unwrap().clone();
        self.previewed.lock().unwrap().push(look);
        Box::pin(async {
            self.preview.acquire().await.unwrap().forget();
            Ok(self.look.lock().unwrap().clone())
        })
    }
}

pub struct Service {
    pub hud: Arc<Hud>,
    server: DaemonServer,
    listening: Option<JoinHandle<()>>,
    // Last: the rest runs on it.
    runtime: tokio::runtime::Runtime,
}

impl Service {
    /// The service of `app`, on its configuration.
    pub fn start(app: &DesktopApp) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let hud = Arc::new(Hud::new());
        let server = runtime.block_on(serve(app, hud.clone()));
        let listening = {
            let _in = runtime.enter();
            let listening = spawn_ipc_server(app.ipc_endpoint.clone(), server.clone()).unwrap();
            tokio::spawn(async move {
                let _ = listening.await;
            })
        };
        Self {
            hud,
            server,
            listening: Some(listening),
            runtime,
        }
    }

    /// Where the service tells what happens.
    pub fn events(&self) -> RuntimeEventHub {
        self.server.delivery().unwrap().event_hub().clone()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.server.cancellation_token().cancel();
        if let Some(listening) = self.listening.take() {
            let _ = self
                .runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), listening).await });
        }
    }
}

async fn serve(app: &DesktopApp, hud: Arc<Hud>) -> DaemonServer {
    let data = app.config_dir.join("service");
    std::fs::create_dir_all(&data).unwrap();
    let config = AppConfig::default();
    let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
    let control = ControlHandle::start_with_runtime(
        ControlConfig::from(&config),
        desktop.clone(),
        hud.clone(),
        None,
        build_models_for_app(&config, &EnvFileStore::new(data.join("env"))).unwrap(),
        ControlRuntime::default(),
    )
    .await
    .unwrap();
    let delivery = UserMessageDeliveryService::new(
        DeliveryStore::open_in_memory().unwrap(),
        RuntimeEventHub::default(),
        None,
        AudioDuplexGate::new(),
        None,
        None,
        config.resolve_delivery(None, None, false).unwrap().effective,
        TtsSynthesisRequest::default(),
    );
    DaemonServer::new_with_options(
        control,
        hud,
        app.config_path(),
        &config,
        Arc::new(JsonlLedger::new(data.join("ledger")).unwrap()),
        None,
        None,
        None,
        Some(desktop),
    )
    .unwrap()
    .with_delivery(delivery)
}
