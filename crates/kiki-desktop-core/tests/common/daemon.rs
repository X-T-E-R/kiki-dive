//! The embedded service as the app runs it, on a fake desktop. The real one
//! needs a lit display and is claimed by one process per machine.

use std::{path::Path, sync::Arc, time::Duration};

use kiki_dive_contract::voice_hub::{VoiceHostKind, VoiceScope};
use kiki_dive_runtime::{
    audio::{AudioBackend, AudioDuplexGate},
    config::{AppConfig, CredentialsStore, EnvFileStore},
    control::{ControlConfig, ControlHandle, ControlRuntime},
    daemon::DaemonServer,
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    desktop::{DesktopBackend, FakeDesktop},
    models::{Catalog, ModelError, RoutePlan, SessionMeter, voice::VoiceRuntime},
    overlay::{NoopOverlay, Overlay},
    telemetry::JsonlLedger,
};

/// Starts switched off, with `audio` for both microphone and speaker.
pub async fn launch_embedded_daemon(
    mut app: AppConfig,
    root: &Path,
    audio: Arc<dyn AudioBackend>,
) -> DaemonServer {
    let config_path = root.join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
    let store = EnvFileStore::for_config_dir(root);
    if app.active_provider("brain", &app.routing.brain).is_ok_and(|provider| {
        provider.is_some_and(|p| matches!(store.resolve(&p), Err(ModelError::MissingEnv { .. })))
    }) {
        app.routing.brain = "disabled".into();
    }
    let ledger = Arc::new(JsonlLedger::new(root.join("telemetry")).expect("ledger"));
    let voice = VoiceRuntime::new_with_power(
        root.to_path_buf(),
        &app.voice,
        VoiceHostKind::Embedded,
        false,
    );
    let meter = SessionMeter::new(app.control.max_session_micro_usd);
    let plan = RoutePlan::resolve(&app, &Catalog::builtin()).expect("routes");
    let mut models = plan
        .bind(&app, &store, Some(meter.clone()))
        .expect("bind models");
    if matches!(plan.speech, kiki_dive_runtime::models::SpeechPlan::VoiceHub) {
        models.speech = voice.speech_adapter(VoiceScope::All);
    }
    let gate = AudioDuplexGate::new();
    let audio_input = app
        .resolve_audio_input(None, None, false)
        .expect("audio input")
        .effective;
    gate.apply_config(&audio_input, false);
    gate.set_authorizations(false, false, false);
    let hub = RuntimeEventHub::default();
    let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
    let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
    let mut control_config = ControlConfig::from(&app);
    control_config.start_powered_on = false;
    let control = ControlHandle::start_with_runtime(
        control_config,
        Arc::clone(&desktop),
        Arc::clone(&overlay),
        Some(Arc::clone(&audio)),
        models,
        ControlRuntime {
            session_meter: Some(meter.clone()),
            event_hub: Some(hub.clone()),
            duplex_gate: Some(Arc::clone(&gate)),
            voice_runtime: Some(Arc::clone(&voice)),
            ..ControlRuntime::default()
        },
    )
    .await
    .expect("control");

    let effective = app
        .resolve_delivery(None, None, false)
        .expect("delivery")
        .effective;
    let (synthesizer, request) = kiki_dive_runtime::models::tts::build_tts_backend_with_voice_runtime(
        &app,
        &store,
        &effective,
        Some(&voice),
        VoiceScope::All,
    );
    let delivery = UserMessageDeliveryService::new(
        DeliveryStore::open_in_memory().expect("delivery store"),
        hub,
        Some(Arc::clone(&audio)),
        gate,
        Some(synthesizer),
        None,
        effective,
        request,
    );
    delivery.bind_session_meter(Some(meter));
    let server = DaemonServer::new_with_options(
        control,
        overlay,
        config_path,
        &app,
        ledger,
        None,
        None,
        None,
        Some(desktop),
    )
    .expect("daemon server")
    .with_power_channel(tokio::sync::watch::channel(false).0)
    .with_voice_runtime(voice)
    .with_voice_device(audio)
    .with_delivery(Arc::clone(&delivery));
    let stopped = server.cancellation_token();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        while !stopped.is_cancelled() {
            interval.tick().await;
            delivery.tick().await;
        }
    });
    server
}
