#![cfg(all(feature = "byok", feature = "audio"))]

#[path = "control_support.rs"]
#[allow(dead_code)]
mod support;

use std::{path::PathBuf, sync::Arc, time::Duration};

use divekit_contract::{CoreIpcRequest, CoreIpcResponse};
use kiki_dive_contract::{ArtifactKind, DeliveryMode, DeliverySeverity, EffectiveDelivery, RuntimeEventPayload, RuntimeEventTopic, TtsBackendKind, UserMessageItem};
use kiki_dive_runtime::{
    audio::{AudioDuplexGate, MockAudio},
    config::AppConfig,
    daemon::{
        CoreLocalIpcClient, DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient,
        spawn_ipc_server,
    },
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    models::{
        Ctx, ModelError,
        tts::{MockSynthBehavior, MockSynthesizer, TtsSynthesisRequest},
    },
    overlay::NoopOverlay,
    telemetry::JsonlLedger,
};
use futures::StreamExt;

fn test_ipc_endpoint() -> (PathBuf, Option<tempfile::TempDir>) {
    #[cfg(windows)]
    {
        let ep = PathBuf::from(format!(
            r"\\.\pipe\deskdive-b1-delivery-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        (ep, None)
    }
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let ep = dir.path().join("delivery.sock");
        (ep, Some(dir))
    }
}

#[tokio::test]
async fn form_b_ipc_delivery_submit_artifact_stream_and_core_stop_integration() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = Arc::new(NoopOverlay::new());
    let control = Arc::new(support::Harness::default()).start().await;

    let store = DeliveryStore::open(dir.path().join("delivery.sqlite3")).unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let duplex = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
    let mut cfg = EffectiveDelivery::default();
    cfg.mode = DeliveryMode::SyncWithAudio;
    cfg.tts.backend = TtsBackendKind::OpenAiCompatible;
    let mut tts_req = TtsSynthesisRequest::default();
    tts_req.backend = TtsBackendKind::OpenAiCompatible;

    let delivery = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        duplex.clone(),
        Some(synth.clone()),
        None,
        cfg,
        tts_req,
    );

    let server = DaemonServer::new(
        control,
        overlay,
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap()
    .with_delivery(Arc::clone(&delivery));

    let (endpoint, _ep_guard) = test_ipc_endpoint();
    let ipc_task = spawn_ipc_server(endpoint.clone(), server.clone()).unwrap();
    let client = LocalIpcClient::new(endpoint.clone()).with_timeout(Duration::from_secs(5));
    let core_client = CoreLocalIpcClient::new(endpoint).with_timeout(Duration::from_secs(5));

    // 1. Subscribe via Form B IPC event stream (both single-session and wildcard console relay).
    let mut sess_stream = client
        .subscribe_delivery_events("sess-ipc".into(), vec![RuntimeEventTopic::UserMessage])
        .await
        .unwrap();
    let mut relay_stream = client
        .subscribe_delivery_events(String::new(), vec![RuntimeEventTopic::UserMessage])
        .await
        .unwrap();

    // Initial empty snapshot arrives immediately for single-session subscriber.
    let initial = tokio::time::timeout(Duration::from_secs(2), sess_stream.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.session_id, "sess-ipc");
    assert_eq!(
        initial.payload,
        RuntimeEventPayload::UserMessage(kiki_dive_contract::UserMessageWindow { items: vec![] })
    );

    // 1b. S0-2: Unbound session MUST be rejected with `not_authorized` (no hardcoded root self-minting).
    let unbound_err = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-unbound".into(),
            text: "未绑定不应受理".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(
        matches!(unbound_err, IpcResponse::Error { ref code, .. } if code == "not_authorized"),
        "expected not_authorized for unbound session, got {unbound_err:?}"
    );

    // Binding without HostDelivery capability or as non-root MUST still fail catalog authorization.
    assert_eq!(
        client
            .request(IpcRequest::DeliveryBindSession {
                session_id: "sess-nonroot".into(),
                channel: Some("zenpi".into()),
                is_root_session: false,
                allow_host_delivery: true,
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    let nonroot_err = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-nonroot".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-nonroot".into(),
            text: "非根会话不应受理".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(
        matches!(nonroot_err, IpcResponse::Error { ref code, .. } if code == "not_declared" || code == "not_authorized"),
        "expected catalog denial for non-root bound session, got {nonroot_err:?}"
    );

    // Explicitly bind the authorized host root session before submitting.
    assert_eq!(
        client
            .request(IpcRequest::DeliveryBindSession {
                session_id: "sess-ipc".into(),
                channel: Some("zenpi".into()),
                is_root_session: true,
                allow_host_delivery: true,
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );

    // 2. Submit a final message via IPC; verify idempotency and `id_conflict` detection.
    let id1 = match client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-final-1".into(),
            text: "处理完成".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryAccepted { id, .. } => id,
        other => panic!("expected DeliveryAccepted, got {other:?}"),
    };
    assert_eq!(id1, "1");

    // Replaying same call_key + same payload returns the same id idempotently.
    let replay_id = match client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-final-1".into(),
            text: "处理完成".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryAccepted { id, .. } => id,
        other => panic!("expected idempotent replay, got {other:?}"),
    };
    assert_eq!(replay_id, "1");

    // Replaying same call_key with DIFFERENT payload returns `id_conflict`.
    let conflict = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-final-1".into(),
            text: "篡改后的内容".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(matches!(
        conflict,
        IpcResponse::Error { ref code, .. } if code == "id_conflict"
    ));

    // Drive scheduler tick and simulate hardware first-audible callback so
    // `sync_with_audio` releases the first message into the visible window.
    audio.set_auto_render(true);
    for _ in 0..10 {
        delivery.tick().await;
        audio.render_next_packet(1_000_000);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Both single-session and wildcard console relay streams receive the live window frame.
    let live_sess = tokio::time::timeout(Duration::from_secs(2), sess_stream.recv())
        .await
        .unwrap()
        .unwrap();
    let live_relay = tokio::time::timeout(Duration::from_secs(2), relay_stream.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live_sess.seq, live_relay.seq);

    // 3. Submit an artifact via IPC -> window has title-only, GetArtifact returns full body.
    let art_id = match client
        .request(IpcRequest::DeliverySubmitArtifact {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-art-1".into(),
            title: "summary.md".into(),
            kind: ArtifactKind::Markdown,
            content: "# Secret Full Body\n  indented_line()".into(),
            language: Some("markdown".into()),
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryAccepted { id, .. } => id,
        other => panic!("expected artifact DeliveryAccepted, got {other:?}"),
    };
    assert_eq!(art_id, "2");

    let window = match client
        .request(IpcRequest::DeliveryWindow {
            session_id: "sess-ipc".into(),
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryWindow(w) => w,
        other => panic!("expected DeliveryWindow, got {other:?}"),
    };
    assert_eq!(window.items.len(), 2);
    assert_eq!(
        window.items[1],
        UserMessageItem::Artifact {
            id: "2".into(),
            title: "summary.md".into(),
        }
    );

    let full_art = match client
        .request(IpcRequest::DeliveryGetArtifact {
            session_id: "sess-ipc".into(),
            id: 2,
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryArtifact(rec) => rec,
        other => panic!("expected DeliveryArtifact, got {other:?}"),
    };
    assert_eq!(full_art.title, "summary.md");
    assert_eq!(full_art.content, "# Secret Full Body\n  indented_line()");

    // 4. Queue a spoken alert whose synthesis hangs forever, then trigger
    //    CoreIpcRequest::Stop (emergency stop) -> audio is immediately stopped
    //    and protected text is preserved & released into the visible window!
    synth.insert_for_text("紧急告警测试", MockSynthBehavior::PendingForever);
    let _ = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-alert-1".into(),
            text: "紧急告警测试".into(),
            continue_work: false,
            severity: DeliverySeverity::Alert,
        })
        .await
        .unwrap();

    let stop_resp = core_client.request(CoreIpcRequest::Stop).await.unwrap();
    assert!(matches!(stop_resp, CoreIpcResponse::Stopped(_)));

    let post_stop_window = match client
        .request(IpcRequest::DeliveryWindow {
            session_id: "sess-ipc".into(),
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryWindow(w) => w,
        other => panic!("expected DeliveryWindow, got {other:?}"),
    };
    assert!(
        post_stop_window
            .items
            .iter()
            .any(|item| matches!(item, UserMessageItem::Alert { text, .. } if text == "紧急告警测试")),
        "emergency stop must stop audio while preserving protected alert text: {post_stop_window:?}"
    );

    // 5. After CoreIpcRequest::Stop, submitting again on the revoked session MUST fail closed
    //    with `closed` and open ZERO additional synthesis calls (L1 + S0-2)!
    let opens_after_stop = synth.open_count();
    let post_stop_submit = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-after-stop".into(),
            text: "急停后不应受理".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(
        matches!(post_stop_submit, IpcResponse::Error { ref code, .. } if code == "closed"),
        "expected closed after Core Stop, got {post_stop_submit:?}"
    );
    assert_eq!(
        synth.open_count(),
        opens_after_stop,
        "revoked post-stop submission must never start TTS synthesis"
    );

    // 6. CoreIpcRequest::Resume keeps the revoked old session closed, while a fresh session works!
    assert!(matches!(
        core_client.request(CoreIpcRequest::Resume).await.unwrap(),
        CoreIpcResponse::Accepted
    ));
    let still_revoked = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-ipc".into(),
            task_id: "t-1".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-still-revoked".into(),
            text: "旧会话仍应被拒".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(matches!(
        still_revoked,
        IpcResponse::Error { ref code, .. } if code == "closed"
    ));

    // Toggle speech mute via IPC (L2) and verify a newly bound fresh session succeeds without TTS synthesis.
    assert_eq!(
        client
            .request(IpcRequest::DeliverySetSpeechMuted { muted: true })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    assert_eq!(
        client
            .request(IpcRequest::DeliveryBindSession {
                session_id: "sess-fresh-2".into(),
                channel: Some("zenpi".into()),
                is_root_session: true,
                allow_host_delivery: true,
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    let fresh_ok = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "sess-fresh-2".into(),
            task_id: "t-2".into(),
            input_segment_id: "seg-1".into(),
            call_key: "k-fresh-1".into(),
            text: "恢复后新会话".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(matches!(fresh_ok, IpcResponse::DeliveryAccepted { .. }));
    assert_eq!(
        synth.open_count(),
        opens_after_stop,
        "speech-muted submission must not start TTS synthesis"
    );

    // Explicitly verify DeliveryInterrupt RPC (barge-in for session) as well.
    let int_resp = client
        .request(IpcRequest::DeliveryInterrupt {
            session_id: Some("sess-fresh-2".into()),
        })
        .await
        .unwrap();
    assert_eq!(int_resp, IpcResponse::Accepted);

    // Explicitly verify DeliveryHistory RPC returns persisted records and supports `before_id` cursor pagination (L7).
    let history = match client
        .request(IpcRequest::DeliveryHistory {
            session_id: "sess-ipc".into(),
            before_id: None,
            limit: Some(2),
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryHistory(rows) => rows,
        other => panic!("expected DeliveryHistory, got {other:?}"),
    };
    assert_eq!(
        history.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["2", "3"]
    );
    let older_page = match client
        .request(IpcRequest::DeliveryHistory {
            session_id: "sess-ipc".into(),
            before_id: Some(2),
            limit: Some(2),
        })
        .await
        .unwrap()
    {
        IpcResponse::DeliveryHistory(rows) => rows,
        other => panic!("expected older DeliveryHistory page, got {other:?}"),
    };
    assert_eq!(
        older_page.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["1"]
    );

    // Explicitly verify DeliveryApplyConfig reload semantics (L2):
    // 1. Valid local_only config MUST NOT be mistaken for muted (`SyncWithAudio` preserved).
    // 2. Missing TTS profile in patch returns error and keeps previous valid config.
    // 3. Corrupt TOML file returns error and keeps previous valid config (never `.unwrap_or_default()`).
    assert_eq!(
        client
            .request(IpcRequest::DeliverySetSpeechMuted { muted: false })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"
version = 1
local_only = true

[routing]

[delivery]
mode = "sync_with_audio"

[delivery.tts]
backend = "openai_compatible"
profile = "local_tts"

[tts_profiles.local_tts]
endpoint = "http://127.0.0.1:8080/v1"
model = "kokoro"
voice = "zf_xiaobei"
format = "pcm"
"#,
    )
    .unwrap();
    let applied = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: None,
            force_local_only: true,
        })
        .await
        .unwrap();
    match applied {
        IpcResponse::DeliveryConfig(eff) => {
            assert_eq!(
                eff.mode,
                DeliveryMode::SyncWithAudio,
                "local_only reload must NOT falsely downgrade to muted TextOnly: {eff:?}"
            );
            assert_eq!(eff.mode_downgrade_reason, None);
        }
        other => panic!("expected DeliveryConfig on valid local_only reload, got {other:?}"),
    }

    let mut bad_patch = kiki_dive_contract::DeliveryPatch::default();
    let mut bad_tts = kiki_dive_contract::TtsPatch::default();
    bad_tts.backend = Some(TtsBackendKind::OpenAiCompatible);
    bad_tts.profile = Some("missing_profile".into());
    bad_patch.tts = Some(bad_tts);
    let missing_prof_resp = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: Some(bad_patch),
            force_local_only: true,
        })
        .await
        .unwrap();
    assert!(
        matches!(missing_prof_resp, IpcResponse::Error { ref code, .. } if code == "invalid_delivery_config"),
        "missing profile patch must fail with invalid_delivery_config, got {missing_prof_resp:?}"
    );
    assert_eq!(delivery.effective_config().mode, DeliveryMode::SyncWithAudio);

    std::fs::write(&cfg_path, "this is = [not valid toml").unwrap();
    let corrupt_resp = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: None,
            force_local_only: false,
        })
        .await
        .unwrap();
    assert!(
        matches!(corrupt_resp, IpcResponse::Error { ref code, .. } if code == "invalid_delivery_config"),
        "corrupt TOML reload must fail instead of falling back to defaults, got {corrupt_resp:?}"
    );
    assert_eq!(
        delivery.effective_config().mode,
        DeliveryMode::SyncWithAudio,
        "failed reload must preserve previous effective config"
    );

    server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), ipc_task).await;
}

#[tokio::test]
async fn app_config_toml_validates_delivery_four_layer_and_local_only_tts_profiles() {
    let valid_toml = r#"
version = 1
local_only = true

[routing]

[delivery]
mode = "sync_with_audio"

[delivery.tts]
backend = "openai_compatible"
profile = "local_tts"

[audio_input]
mic_mode = "ptt"

[audio_input.duplex]
echo_tail_ms = 220

[tts_profiles.local_tts]
endpoint = "http://127.0.0.1:8080/v1"
model = "kokoro"
voice = "zf_xiaobei"
format = "pcm"
verified_pcm_24k_stream = true
key_ref = "LOCAL_TTS_KEY"

[channels.tui.delivery]
mode = "audio_only"
"#;
    let cfg = AppConfig::from_toml_str(valid_toml).unwrap();
    let resolved = cfg.resolve_delivery(Some("tui"), None, false).unwrap();
    assert_eq!(resolved.effective.mode, DeliveryMode::AudioOnly);
    assert_eq!(
        resolved.effective.tts.backend,
        TtsBackendKind::OpenAiCompatible
    );

    // Muted downgrades audio_only -> text_only.
    let muted = cfg.resolve_delivery(Some("tui"), None, true).unwrap();
    assert_eq!(muted.effective.mode, DeliveryMode::TextOnly);

    // `local_only` keeps a remote profile in the file, but never speaks through it.
    let remote_toml = valid_toml.replace("http://127.0.0.1:8080/v1", "https://api.openai.com/v1");
    let remote = AppConfig::from_toml_str(&remote_toml).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let keys = kiki_dive_runtime::config::EnvFileStore::for_config_dir(dir.path());
    let speech = remote.resolve_delivery(Some("tui"), None, false).unwrap().effective;
    let (synth, request) = kiki_dive_runtime::models::tts::build_tts_backend(&remote, &keys, &speech);
    let ctx = Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "tts".into(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    };
    let refused = synth.open(ctx, "hi".into(), request).next().await.unwrap();
    assert!(
        matches!(&refused, Err(ModelError::Config(why)) if why.contains("local_only")),
        "{refused:?}"
    );

    // Literal API key in key_ref rejected.
    let secret_toml = valid_toml.replace("LOCAL_TTS_KEY", "sk-1234567890abcdefghijklmnop");
    assert!(AppConfig::from_toml_str(&secret_toml).is_err());

    // Missing named TTS profile rejected by AppConfig::validate() (L2).
    let missing_profile_toml = valid_toml.replace("profile = \"local_tts\"", "profile = \"nonexistent\"");
    assert!(AppConfig::from_toml_str(&missing_profile_toml).is_err());

    // WinRT backend rejected when current build lacks `winrt-tts` feature (L2).
    let winrt_toml = r#"
version = 1
[routing]
[delivery]
mode = "sync_with_audio"
[delivery.tts]
backend = "winrt"
"#;
    if kiki_dive_runtime::models::tts::WinRtTts::is_supported_in_build() {
        assert!(AppConfig::from_toml_str(winrt_toml).is_ok());
    } else {
        assert!(AppConfig::from_toml_str(winrt_toml).is_err());
    }
}

#[test]
fn channel_override_unifies_media_a11y_delivery_audio_input_across_reload() {
    let toml_in = r#"
version = 1
local_only = true

[routing]

[tts_profiles.local_tts]
endpoint = "http://127.0.0.1:8080/v1"
model = "kokoro"
voice = "zf_xiaobei"
format = "pcm"
verified_pcm_24k_stream = true

[channels.feishu.media]
max_edge = 1280
jpeg_quality = 75

[channels.feishu.a11y]
max_depth = 12
max_nodes = 240

[channels.feishu.delivery]
mode = "sync_with_audio"

[channels.feishu.delivery.tts]
backend = "openai_compatible"
profile = "local_tts"

[channels.feishu.audio_input]
mic_mode = "ptt"

[channels.feishu.audio_input.duplex]
echo_tail_ms = 260
"#;
    let parsed = AppConfig::from_toml_str(toml_in).expect("parse unified 4-subtable channel override");
    let serialized = toml::to_string(&parsed).expect("serialize unified AppConfig");
    let reloaded = AppConfig::from_toml_str(&serialized).expect("reload serialized AppConfig");

    let ch = reloaded
        .channels
        .get("feishu")
        .expect("channels.feishu preserved across reload");
    assert_eq!(ch.device.media.max_edge, Some(1280));
    assert_eq!(ch.device.media.jpeg_quality, Some(75));
    assert_eq!(ch.device.a11y.max_depth, Some(12));
    assert_eq!(ch.device.a11y.max_nodes, Some(240));
    assert_eq!(
        ch.delivery.as_ref().and_then(|d| d.mode),
        Some(DeliveryMode::SyncWithAudio)
    );
    assert_eq!(
        ch.audio_input.as_ref().and_then(|a| a.mic_mode),
        Some(kiki_dive_contract::MicMode::Ptt)
    );

    let resolver = reloaded.config_resolver();
    let eff_media = resolver.resolve_media(Some("feishu"), None, None).unwrap();
    assert_eq!(eff_media.max_edge, Some(1280));
    assert_eq!(eff_media.jpeg_quality, 75);
    let eff_a11y = resolver.resolve_a11y(Some("feishu"), None).unwrap();
    assert_eq!(eff_a11y.max_depth, 12);
    assert_eq!(eff_a11y.max_nodes, 240);
    let eff_del = reloaded.resolve_delivery(Some("feishu"), None, false).unwrap();
    assert_eq!(eff_del.effective.mode, DeliveryMode::SyncWithAudio);
    assert_eq!(eff_del.effective.tts.profile.as_deref(), Some("local_tts"));
    let eff_audio = reloaded.resolve_audio_input(Some("feishu"), None, false).unwrap();
    assert_eq!(eff_audio.effective.mic_mode, kiki_dive_contract::MicMode::Ptt);
    assert_eq!(eff_audio.effective.duplex.echo_tail_ms, 260);
}

/// Applies `[audio_input]`, models and delivery the way the settings page does.
struct Applier {
    dir: tempfile::TempDir,
    server: DaemonServer,
    audio: Arc<MockAudio>,
}

impl Applier {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let audio = Arc::new(MockAudio::new());
        let delivery = UserMessageDeliveryService::new(
            DeliveryStore::open(dir.path().join("delivery.sqlite3")).unwrap(),
            RuntimeEventHub::default(),
            Some(audio.clone()),
            AudioDuplexGate::new(),
            None,
            None,
            EffectiveDelivery::default(),
            TtsSynthesisRequest::default(),
        );
        let server = DaemonServer::new(
            Arc::new(support::Harness::default()).start().await,
            Arc::new(NoopOverlay::new()),
            dir.path().join("config.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("ledger")).unwrap(),
        )
        .unwrap()
        .with_delivery(delivery)
        .with_voice_device(audio.clone());
        Self { dir, server, audio }
    }

    async fn apply(&self, source: &str) -> IpcResponse {
        std::fs::write(self.dir.path().join("config.toml"), source).unwrap();
        self.apply_saved().await
    }

    async fn apply_saved(&self) -> IpcResponse {
        self.server
            .request(IpcRequest::AudioApplyConfig {
                channel: None,
                patch: None,
                force_local_only: false,
            })
            .await
    }

    async fn active_route(&self) -> Option<String> {
        match self.server.request(IpcRequest::Status).await {
            IpcResponse::Status(status) => status.active_route,
            other => panic!("unexpected answer: {other:?}"),
        }
    }
}

fn failed_fields(answer: IpcResponse) -> Vec<String> {
    match answer {
        IpcResponse::ConfigApplied(report) => {
            report.failed.into_iter().map(|issue| issue.field).collect()
        }
        other => panic!("expected a report, got {other:?}"),
    }
}

/// Nobody has to save something before the microphone can be switched.
#[tokio::test]
async fn without_a_settings_file_the_defaults_are_applied() {
    let fx = Applier::start().await;
    let path = fx.dir.path().join("config.toml");
    assert!(!path.exists());
    let applied = fx.apply_saved().await;
    assert!(matches!(applied, IpcResponse::Accepted), "{applied:?}");
    assert!(!path.exists(), "applying is not saving");

    // A file that is there but cannot be read never stands in for the defaults.
    let broken = fx.apply("[audio_input\n").await;
    assert!(
        matches!(broken, IpcResponse::Error { ref code, .. } if code == "invalid_audio_config"),
        "{broken:?}"
    );
}

#[tokio::test]
async fn another_microphone_reaches_the_open_audio_device() {
    let fx = Applier::start().await;
    assert_eq!(
        fx.apply("version = 1\n[audio_input]\nmic_device = \"usb-mic\"\n")
            .await,
        IpcResponse::Accepted
    );
    assert_eq!(
        fx.audio.configured_input_device().as_deref(),
        Some("usb-mic")
    );
    assert_eq!(fx.apply("version = 1\n").await, IpcResponse::Accepted);
    assert_eq!(fx.audio.configured_input_device(), None);
}

#[tokio::test]
async fn another_brain_is_bound_live_while_speech_stays_as_it_was() {
    let fx = Applier::start().await;
    let brain = |model: &str| {
        format!(
            "version = 1\n[routing]\nbrain = \"peer\"\n[providers.peer]\nkind = \"vllm\"\nmodel = \"{model}\"\n"
        )
    };
    assert_eq!(fx.active_route().await, None);
    assert_eq!(fx.apply(&brain("first")).await, IpcResponse::Accepted);
    assert_eq!(fx.active_route().await.as_deref(), Some("peer/first"));
    assert_eq!(fx.apply(&brain("second")).await, IpcResponse::Accepted);
    assert_eq!(fx.active_route().await.as_deref(), Some("peer/second"));
}

#[tokio::test]
async fn a_brain_without_a_key_is_reported_on_every_apply() {
    let fx = Applier::start().await;
    let source = "version = 1\n[routing]\nbrain = \"cloud\"\n[providers.cloud]\nkind = \"openai\"\nmodel = \"gpt-4o\"\napi_key_env = \"DESKDIVE_UNSET_TEST_KEY\"\n";
    for _ in 0..2 {
        assert_eq!(
            failed_fields(fx.apply(source).await),
            ["routing.brain"],
            "an unchanged file is still not in force"
        );
    }
}

#[tokio::test]
async fn a_missing_key_names_the_setting_and_not_its_key_in_the_file() {
    let fx = Applier::start().await;
    let answer = fx.apply(CLOUD_SPEECH).await;
    let IpcResponse::ConfigApplied(report) = answer else {
        panic!("expected a report, got {answer:?}");
    };
    assert_eq!(
        kiki_dive_runtime::daemon::ConfigApplyReport::sentence(&report.failed),
        "语音识别：服务「cloud」没有可用的密钥"
    );
}

const CLOUD_SPEECH: &str = "version = 1\n[routing]\nspeech = \"cloud\"\n[providers.cloud]\nkind = \"openai-transcribe\"\nendpoint = \"https://asr.example.com/v1\"\nmodel = \"whisper-1\"\napi_key_env = \"DESKDIVE_UNSET_TEST_KEY\"\n";

#[cfg(feature = "voice-hub")]
#[tokio::test]
async fn local_recognition_does_not_miss_the_key_of_the_service_it_replaces() {
    use kiki_dive_contract::voice_hub::{VoiceBinding, VoiceHostKind, VoiceScope, VoiceSlot};
    let mut voice = kiki_dive_runtime::config::VoiceConfig::default();
    voice.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Asr,
        VoiceBinding::Profile {
            profile_id: "local".into(),
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let runtime = kiki_dive_runtime::models::voice::VoiceRuntime::new_with_power(
        dir.path().to_owned(),
        &voice,
        VoiceHostKind::Embedded,
        false,
    );
    let mut fx = Applier::start().await;
    fx.server = fx.server.with_voice_runtime(runtime);
    assert_eq!(fx.apply(CLOUD_SPEECH).await, IpcResponse::Accepted);
}

#[tokio::test]
async fn models_fixed_at_startup_ask_for_a_restart() {
    let fx = Applier::start().await;
    let answer = fx
        .apply("version = 1\n[routing]\nverify = \"peer\"\n[providers.peer]\nkind = \"vllm\"\nmodel = \"m\"\n")
        .await;
    let IpcResponse::ConfigApplied(report) = answer else {
        panic!("expected a report, got {answer:?}");
    };
    assert_eq!(report.failed, []);
    assert_eq!(report.restart_required[0].field, "routing.verify");
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_key_file_keeps_the_live_models() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Applier::start().await;
    let local = "version = 1\n[routing]\nbrain = \"peer\"\n[providers.peer]\nkind = \"vllm\"\nmodel = \"first\"\n";
    assert_eq!(fx.apply(local).await, IpcResponse::Accepted);

    let env = fx.dir.path().join("env");
    std::fs::write(&env, "").unwrap();
    // The store refuses a file that others can read.
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        failed_fields(fx.apply(&local.replace("first", "second")).await),
        ["routing"]
    );
    assert_eq!(fx.active_route().await.as_deref(), Some("peer/first"));

    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        fx.apply(&local.replace("first", "second")).await,
        IpcResponse::Accepted
    );
    assert_eq!(fx.active_route().await.as_deref(), Some("peer/second"));
}

#[tokio::test]
async fn local_only_can_be_switched_off_after_starting_with_it() {
    let fx = Applier::start().await;
    let cloud = "version = 1\n[routing]\n[delivery]\nmode = \"sync_with_audio\"\n[delivery.tts]\nbackend = \"openai_compatible\"\nprofile = \"cloud\"\n[tts_profiles.cloud]\nendpoint = \"https://tts.example.com/v1\"\nmodel = \"kokoro\"\nvoice = \"v\"\nformat = \"pcm\"\n";
    std::fs::write(fx.dir.path().join("config.toml"), cloud).unwrap();
    let answer = fx
        .server
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: None,
            force_local_only: false,
        })
        .await;
    assert!(
        !matches!(&answer, IpcResponse::Error { code, .. } if code == "invalid_delivery_config"),
        "a daemon started without cloud routes is not locked to local ones: {answer:?}"
    );
}

#[tokio::test]
async fn one_client_call_applies_the_file_and_names_every_refusal() {
    let fx = Applier::start().await;
    let (endpoint, _guard) = test_ipc_endpoint();
    let ipc = spawn_ipc_server(endpoint.clone(), fx.server.clone()).unwrap();
    let client = LocalIpcClient::new(endpoint).with_timeout(Duration::from_secs(5));

    std::fs::write(
        fx.dir.path().join("config.toml"),
        "version = 1\n[control]\nverify_roi = { x = 0, y = 0, width = 8, height = 8 }\n[routing]\nbrain = \"cloud\"\n[providers.cloud]\nkind = \"openai\"\nmodel = \"gpt-4o\"\napi_key_env = \"DESKDIVE_UNSET_TEST_KEY\"\n",
    )
    .unwrap();
    let report = client.apply_saved_config(false).await.unwrap();
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].field, "routing.brain");
    assert_eq!(report.restart_required[0].field, "control.verify_roi");

    std::fs::write(fx.dir.path().join("config.toml"), "version = [broken").unwrap();
    let report = client.apply_saved_config(false).await.unwrap();
    let mut refused: Vec<_> = report.failed.iter().map(|i| i.field.as_str()).collect();
    refused.sort_unstable();
    assert_eq!(refused, ["audio_input", "control", "delivery"]);

    fx.server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), ipc).await;
}
