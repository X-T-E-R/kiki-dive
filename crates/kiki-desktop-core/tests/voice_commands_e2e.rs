//! End-to-end silent integration tests for the voice commands,
//! config persistence, optimistic selection revision locking, local plaintext definition
//! readback, draft & daemon silent self-tests, and IPC VoiceState event streaming.
//!
//! Strictly silent: never opens a physical speaker or microphone.

#![cfg(feature = "voice-hub")]

mod common;
#[path = "common/daemon.rs"]
mod daemon;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use common::run_alone;
use kiki_dive_contract::{
    TtsBackendKind,
    voice_hub::{
        CancelVoiceOperationRequest, CustomProviderKind, GetVoiceDefinitionRequest,
        GetVoiceOperationRequest, HttpBodySpec, HttpHeader, HttpResponseSpec, HttpSpec,
        HttpTlsSpec, RemoveVoiceDefinitionRequest, SaveVoiceDefinitionRequest, ScriptAudioFormat,
        ScriptAudioVia, ScriptInputMode, ScriptLaunch, ScriptOutputSpec, ScriptSpec,
        SelectVoiceModelRequest, SelectVoiceStatus, SetVoiceResidencyRequest, VoiceBinding,
        VoiceDefinitionKind, VoiceHostKind, VoiceOperationPhase, VoiceProviderDefinition,
        VoiceResidencyAction, VoiceScope, VoiceSlot, VoiceSlotPhase,
    },
};
use daemon::launch_embedded_daemon;
use kiki_dive_runtime::{
    audio::{AudioBackend, AudioError},
    config::AppConfig,
    daemon::{IpcRequest, IpcResponse, LocalIpcClient, ipc::spawn_ipc_server},
    models::Pcm,
};
use futures::{
    future::BoxFuture,
    stream::{self, BoxStream},
};
use kiki_desktop_core::{
    commands::{DesktopAppState, change_config_core},
    voice_commands::{
        cancel_voice_operation_impl, get_voice_definition_impl, get_voice_operation_impl,
        list_voice_models_impl, remove_voice_definition_impl, save_voice_definition_impl,
        select_voice_model_impl, set_voice_residency_impl, test_custom_voice_provider_impl,
    },
    voice_models::catalog::HOST_TARGET,
};
use tempfile::TempDir;

fn python_exe() -> String {
    for candidate in ["python", "python3", "py"] {
        let mut cmd = std::process::Command::new(candidate);
        cmd.arg("--version");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(output) = cmd.output()
            && output.status.success()
        {
            return candidate.to_owned();
        }
    }
    panic!("python interpreter required for voice_commands_e2e");
}

async fn poll_operation_terminal(
    state: &DesktopAppState,
    operation_id: &str,
    max_wait: Duration,
) -> kiki_dive_contract::voice_hub::VoiceOperation {
    let deadline = Instant::now() + max_wait;
    loop {
        let op = get_voice_operation_impl(
            state,
            GetVoiceOperationRequest {
                operation_id: operation_id.to_owned(),
            },
        )
        .await
        .expect("get_voice_operation");
        if matches!(
            op.phase,
            VoiceOperationPhase::Succeeded
                | VoiceOperationPhase::Cancelled
                | VoiceOperationPhase::Failed
        ) {
            return op;
        }
        assert!(
            Instant::now() < deadline,
            "operation {operation_id} did not reach terminal state in time; last phase = {:?}",
            op.phase
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Strictly silent AudioBackend stub so resident daemon boot in tests never touches physical audio.
struct SilentAudioBackend;

impl AudioBackend for SilentAudioBackend {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        Box::pin(stream::pending())
    }

    fn play_24k(&self, _pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn is_playing(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn list_voice_models_cold_offline_returns_full_catalog_and_unloaded_slots() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let inv = list_voice_models_impl(&state)
        .await
        .expect("cold list_voice_models");
    assert!(
        inv.entries.len() >= 140,
        "expected full multi-engine catalog, got {}",
        inv.entries.len()
    );
    assert!(
        inv.entries.iter().any(|e| e.id == "sherpa:x-asr-zh-en-480-punct"),
        "X-ASR zh-en entry must exist"
    );
    assert!(
        inv.entries.iter().any(|e| e.id == "tc:Qwen3-ASR-0.6B"),
        "Qwen3-ASR-0.6B entry must exist"
    );
    assert!(
        inv.entries.iter().any(|e| e.id == "tc:Qwen3-ASR-1.7B"),
        "Qwen3-ASR-1.7B entry must exist"
    );
    assert!(
        inv.entries.iter().any(|e| e.id == "ac:runtime-windows-x64"),
        "audio.cpp runtime entry must exist"
    );
    assert!(inv.state.capabilities.supported);
    assert_eq!(inv.state.capabilities.host_kind, VoiceHostKind::Embedded);
    assert_eq!(inv.state.bindings.len(), 3);
    for slot in &inv.state.bindings {
        assert!(!slot.resident);
        assert_eq!(slot.phase, VoiceSlotPhase::Unloaded);
    }
}

#[tokio::test]
async fn custom_definition_plaintext_readback_selection_lock_and_config_preservation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let secret = "sk-voice-desktop-e2e-9988";
    let provider = VoiceProviderDefinition {
        id: "my-tts-http".to_owned(),
        name: "My Custom HTTP TTS".to_owned(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(HttpSpec {
            preset: Some("openai".to_owned()),
            method: "POST".to_owned(),
            endpoint: "http://127.0.0.1:19999/v1/audio/speech".to_owned(),
            headers: vec![HttpHeader {
                name: "Authorization".to_owned(),
                value: format!("Bearer {secret}"),
            }],
            model: Some("custom-tts-1".to_owned()),
            voice: Some("alloy".to_owned()),
            body: HttpBodySpec::Json {
                template: serde_json::json!({ "input": "{text}", "model": "{model}" }),
            },
            extra_json: None,
            response: HttpResponseSpec::Audio {
                format: ScriptAudioFormat::Wav,
                streaming: false,
                sample_rate_hz: None,
                channels: None,
                sample_format: None,
            },
            timeout_ms: 0,
            tls: HttpTlsSpec::default(),
            proxy: None,
            redirects: None,
        }),
        idle_unload_secs: 0,
    };

    let saved = save_voice_definition_impl(
        &state,
        None,
        SaveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my-tts-http".to_owned(),
            expected_revision: None,
            provider: Some(provider.clone()),
            source: None,
        },
        None,
    )
    .expect("save definition");
    assert_eq!(saved.revision, 1);

    // Inventory projection must NEVER leak the raw secret.
    let inv = list_voice_models_impl(&state)
        .await
        .expect("list inventory");
    let summary_json = serde_json::to_string(&inv.providers).unwrap();
    assert!(
        !summary_json.contains(secret),
        "VoiceInventory.providers must not contain raw secrets"
    );

    // Local plaintext readback MUST return the exact secret for one-click view/copy.
    let read_back = get_voice_definition_impl(
        &state,
        GetVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my-tts-http".to_owned(),
            revision: None,
        },
    )
    .expect("get plaintext definition");
    let http = read_back
        .provider
        .expect("provider")
        .http
        .expect("http spec");
    assert_eq!(http.headers[0].value, format!("Bearer {secret}"));

    // Select the saved profile on All/Tts.
    let sel = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            request_id: "req-sel-1".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Profile {
                profile_id: "my-tts-http".to_owned(),
            },
            expected_selection_revision: 0,
            mic_route: None,
        },
    )
    .await
    .expect("select voice model");
    assert_eq!(sel.selection_revision, 1);
    assert_eq!(sel.status, SelectVoiceStatus::SavedForNextUse);

    let (disk_cfg, _, err) = state.load_config_checked();
    assert!(err.is_none());
    assert_eq!(disk_cfg.voice.selection_revision, 1);
    assert_eq!(
        disk_cfg.delivery.tts.as_ref().and_then(|t| t.backend),
        Some(TtsBackendKind::VoiceHub)
    );

    // Stale expectedSelectionRevision must be rejected cleanly with selection_conflict.
    let conflict = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            request_id: "req-sel-stale".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Disabled,
            expected_selection_revision: 0,
            mic_route: None,
        },
    )
    .await
    .expect_err("stale revision must fail");
    assert_eq!(conflict.code, "selection_conflict");
    assert_eq!(conflict.field.as_deref(), Some("expectedSelectionRevision"));

    // Another page changing its own field leaves [voice] alone.
    change_config_core(&state, |cfg| {
        cfg.local_only = true;
        Ok(())
    })
    .expect("change an unrelated field");
    let (after_tab_cfg, _, _) = state.load_config_checked();
    assert!(after_tab_cfg.local_only);
    assert_eq!(after_tab_cfg.voice.selection_revision, 1);
    assert_eq!(
        after_tab_cfg
            .voice
            .desired_binding(VoiceScope::All, VoiceSlot::Tts),
        VoiceBinding::Profile {
            profile_id: "my-tts-http".to_owned(),
        }
    );

    // Removing a referenced definition must be refused cleanly with referencedBy.
    let blocked = remove_voice_definition_impl(
        &state,
        None,
        RemoveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my-tts-http".to_owned(),
        },
    )
    .await
    .expect("remove referenced");
    assert!(!blocked.removed);
    assert_eq!(blocked.referenced_by, vec!["all:tts".to_owned()]);

    // Unbind then remove succeeds.
    let unbind = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            request_id: "req-sel-unbind".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Disabled,
            expected_selection_revision: 1,
            mic_route: None,
        },
    )
    .await
    .expect("unbind");
    assert_eq!(unbind.selection_revision, 2);

    let removed = remove_voice_definition_impl(
        &state,
        None,
        RemoveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my-tts-http".to_owned(),
        },
    )
    .await
    .expect("remove unreferenced");
    assert!(removed.removed);
}

#[tokio::test]
async fn silent_draft_self_test_succeeds_and_cancel_stops_zero_timeout_script() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let py = python_exe();
    let wav_script = r#"
import math, struct, sys, wave
out = sys.argv[1]
sr = 16000
n = 3200
samples = [int(14000 * math.sin(2 * math.pi * 440 * i / sr)) for i in range(n)]
with wave.open(out, 'wb') as w:
    w.setnchannels(1)
    w.setsampwidth(2)
    w.setframerate(sr)
    w.writeframes(struct.pack('<' + 'h' * n, *samples))
"#;

    let draft = VoiceProviderDefinition {
        id: "draft-tts".to_owned(),
        name: "Draft Python WAV TTS".to_owned(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Script,
        script: Some(ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: py.clone(),
                args: vec![
                    "-c".to_owned(),
                    wav_script.to_owned(),
                    "{output_path}".to_owned(),
                ],
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::TextArg,
            output: ScriptOutputSpec::Audio {
                via: ScriptAudioVia::OutputPath,
                format: ScriptAudioFormat::Wav,
                streaming: false,
                sample_rate_hz: None,
                channels: None,
                sample_format: None,
            },
        }),
        http: None,
        idle_unload_secs: 0,
    };

    let started = test_custom_voice_provider_impl(
        &state,
        None,
        kiki_dive_contract::voice_hub::TestCustomVoiceProviderRequest {
            request_id: "draft-req-1".to_owned(),
            slot: VoiceSlot::Tts,
            draft: Some(draft),
            profile_id: None,
            sample_id: None,
            sample_path: None,
            text: Some("静音测试短句".to_owned()),
        },
    )
    .await
    .expect("start draft self-test");

    let done = poll_operation_terminal(&state, &started.operation_id, Duration::from_secs(15)).await;
    assert_eq!(done.phase, VoiceOperationPhase::Succeeded, "op: {done:?}");
    let receipt = done.test_receipt.expect("test_receipt");
    assert!(receipt.ok);
    assert!(receipt.audio_observed);
    assert_eq!(receipt.normalized_sample_rate_hz, Some(24_000));
    assert_eq!(receipt.device.as_deref(), Some("capture_silent"));
    assert!(receipt.peak.unwrap_or(0.0) > 0.2);

    // Long-running timeout_ms=0 script must be cancellable via cancel_voice_operation.
    let slow_draft = VoiceProviderDefinition {
        id: "draft-slow".to_owned(),
        name: "Slow Script".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: py,
                args: vec!["-c".to_owned(), "import time; time.sleep(60)".to_owned()],
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::AudioPath,
            output: ScriptOutputSpec::Text,
        }),
        http: None,
        idle_unload_secs: 0,
    };

    let slow_op = test_custom_voice_provider_impl(
        &state,
        None,
        kiki_dive_contract::voice_hub::TestCustomVoiceProviderRequest {
            request_id: "draft-req-slow".to_owned(),
            slot: VoiceSlot::Asr,
            draft: Some(slow_draft),
            profile_id: None,
            sample_id: None,
            sample_path: None,
            text: None,
        },
    )
    .await
    .expect("start slow draft self-test");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let cancel_started = Instant::now();
    let _ = cancel_voice_operation_impl(
        &state,
        None,
        CancelVoiceOperationRequest {
            operation_id: slow_op.operation_id.clone(),
        },
    )
    .await
    .expect("cancel slow op");

    let cancelled =
        poll_operation_terminal(&state, &slow_op.operation_id, Duration::from_secs(5)).await;
    assert_eq!(cancelled.phase, VoiceOperationPhase::Cancelled);
    assert!(
        cancel_started.elapsed() < Duration::from_secs(4),
        "cancellation should terminate the script tree quickly"
    );
}

#[tokio::test]
async fn live_daemon_ipc_voice_apply_residency_event_stream_and_saved_profile_self_test() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    // Serve the embedded daemon with SilentAudioBackend on state.ipc_endpoint.
    let cfg = AppConfig::default();
    state.save_config(&cfg).expect("save initial config");
    let server = launch_embedded_daemon(cfg, tmp.path(), Arc::new(SilentAudioBackend)).await;
    let daemon_cancel = server.cancellation_token();
    let daemon_join =
        spawn_ipc_server(state.ipc_endpoint.clone(), server.clone()).expect("spawn ipc server");

    // An engine that runs a program of its own counts once that program is there, and says why
    // not until then.
    let ipc = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(5));
    let capabilities = async || {
        match kiki_dive_runtime::daemon::DaemonIpc::request(&ipc, IpcRequest::VoiceInspect)
            .await
            .expect("VoiceInspect IPC")
        {
            IpcResponse::VoiceState(state) => state.capabilities,
            other => panic!("unexpected VoiceInspect response: {other:?}"),
        }
    };
    for status in capabilities().await.engine_status {
        assert_ne!(status.available, status.code.is_some() && status.reason.is_some(), "{status:?}");
    }
    let bin = tmp.path().join("voice/bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    for program in ["voice-transcribe", "audiocpp_server"] {
        std::fs::write(bin.join(format!("{program}{}", std::env::consts::EXE_SUFFIX)), b"")
            .expect("place program");
    }
    let caps = capabilities().await;
    assert!(caps.supported);
    assert!(caps.engines.iter().any(|e| e == "sherpa"));
    assert!(caps.engines.iter().any(|e| e == "transcribe_cpp"));
    assert!(caps.engines.iter().any(|e| e == "audio_cpp"));

    // Subscribe to live VoiceState IPC stream.
    let mut voice_rx = ipc
        .subscribe_voice_events()
        .await
        .expect("subscribe_voice_events");
    let initial_state = tokio::time::timeout(Duration::from_secs(3), voice_rx.recv())
        .await
        .expect("initial voice state timeout")
        .expect("initial voice state");
    assert!(initial_state.capabilities.supported);

    // Save a custom Python ASR script provider and select it over IPC.
    let py = python_exe();
    let asr_provider = VoiceProviderDefinition {
        id: "ipc-script-asr".to_owned(),
        name: "IPC Script ASR".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: py,
                args: vec!["-c".to_owned(), "print('hello from ipc voice hub')".to_owned()],
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::AudioPath,
            output: ScriptOutputSpec::Text,
        }),
        http: None,
        idle_unload_secs: 0,
    };
    save_voice_definition_impl(
        &state,
        None,
        SaveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "ipc-script-asr".to_owned(),
            expected_revision: None,
            provider: Some(asr_provider),
            source: None,
        },
        None,
    )
    .expect("save asr provider");

    let sel = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            request_id: "ipc-sel-1".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Profile {
                profile_id: "ipc-script-asr".to_owned(),
            },
            expected_selection_revision: 0,
            mic_route: None,
        },
    )
    .await
    .expect("select over live daemon ipc");
    assert_eq!(sel.selection_revision, 1);

    // Verify VoiceState broadcast arrived on the IPC subscriber.
    let updated_state = tokio::time::timeout(Duration::from_secs(3), voice_rx.recv())
        .await
        .expect("updated voice state timeout")
        .expect("updated voice state");
    assert_eq!(updated_state.selection_revision, 1);

    // Test residency SetTtl=0 + Unload over IPC.
    let ttl_res = set_voice_residency_impl(
        &state,
        None,
        SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::SetTtl,
            idle_unload_secs: Some(0),
        },
    )
    .await
    .expect("set ttl 0");
    assert!(ttl_res.confirmed);
    assert_eq!(ttl_res.slot_state.idle_unload_secs, 0);

    let unload_res = set_voice_residency_impl(
        &state,
        None,
        SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        },
    )
    .await
    .expect("unload asr");
    assert!(unload_res.confirmed);
    assert_eq!(unload_res.slot_state.phase, VoiceSlotPhase::Paused);

    // Execute saved profile silent self-test via daemon IPC and read back receipt.
    let test_op = test_custom_voice_provider_impl(
        &state,
        None,
        kiki_dive_contract::voice_hub::TestCustomVoiceProviderRequest {
            request_id: "ipc-self-test-1".to_owned(),
            slot: VoiceSlot::Asr,
            draft: None,
            profile_id: Some("ipc-script-asr".to_owned()),
            sample_id: None,
            sample_path: None,
            text: None,
        },
    )
    .await
    .expect("start daemon self-test");
    let finished =
        poll_operation_terminal(&state, &test_op.operation_id, Duration::from_secs(15)).await;
    assert_eq!(finished.phase, VoiceOperationPhase::Succeeded, "op: {finished:?}");
    assert_eq!(
        finished
            .test_receipt
            .as_ref()
            .and_then(|r| r.transcript.as_deref()),
        Some("hello from ipc voice hub")
    );

    // Deterministically shut down daemon server.
    daemon_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon_join).await;
}

#[tokio::test]
async fn r2_b0_4_b5_4_b5_2_cross_page_save_distinct_ids_and_voicehub_zero_timeouts() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;
    state.save_config(&AppConfig::default()).expect("init config");

    // B5-4: Create punctuation-similar, case-distinct, and same-length CJK provider IDs.
    let make_http = |id: &str, secret: &str| VoiceProviderDefinition {
        id: id.to_owned(),
        name: format!("Provider {id}"),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(HttpSpec {
            preset: None,
            method: "POST".to_owned(),
            endpoint: "http://127.0.0.1:9/tts".to_owned(),
            headers: vec![HttpHeader {
                name: "Authorization".to_owned(),
                value: format!("Bearer {secret}"),
            }],
            model: None,
            voice: None,
            body: HttpBodySpec::Json {
                template: serde_json::json!({ "text": "{text}", "api_key": secret }),
            },
            extra_json: None,
            response: HttpResponseSpec::Audio {
                format: ScriptAudioFormat::Wav,
                streaming: false,
                sample_rate_hz: Some(24_000),
                channels: Some(1),
                sample_format: None,
            },
            timeout_ms: 0,
            tls: HttpTlsSpec::default(),
            proxy: None,
            redirects: None,
        }),
        idle_unload_secs: 0,
    };

    for (id, secret) in [
        ("my-tts", "SEC_DASH_1111"),
        ("my_tts", "SEC_UNDER_2222"),
        ("MyTTS", "SEC_CASE_3333"),
        ("语音甲", "SEC_CJK_A_4444"),
        ("语音乙", "SEC_CJK_B_5555"),
    ] {
        save_voice_definition_impl(
            &state,
            None,
            SaveVoiceDefinitionRequest {
                kind: VoiceDefinitionKind::Provider,
                id: id.to_owned(),
                expected_revision: None,
                provider: Some(make_http(id, secret)),
                source: None,
            },
            None,
        )
        .expect("save distinct provider");
    }

    for (id, secret) in [
        ("my-tts", "SEC_DASH_1111"),
        ("my_tts", "SEC_UNDER_2222"),
        ("MyTTS", "SEC_CASE_3333"),
        ("语音甲", "SEC_CJK_A_4444"),
        ("语音乙", "SEC_CJK_B_5555"),
    ] {
        let got = get_voice_definition_impl(
            &state,
            GetVoiceDefinitionRequest {
                kind: VoiceDefinitionKind::Provider,
                id: id.to_owned(),
                revision: None,
            },
        )
        .expect("read distinct provider");
        assert_eq!(got.id, id);
        let p = got.provider.expect("provider");
        assert_eq!(p.id, id, "provider inner id must never collide across {id}");
        assert_eq!(
            p.http.unwrap().headers[0].value,
            format!("Bearer {secret}")
        );
    }

    // Deleting `my-tts` must leave `my_tts` and CJK providers intact.
    let removed = remove_voice_definition_impl(
        &state,
        None,
        RemoveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my-tts".to_owned(),
        },
    )
    .await
    .expect("remove my-tts");
    assert!(removed.removed);
    let still_there = get_voice_definition_impl(
        &state,
        GetVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "my_tts".to_owned(),
            revision: None,
        },
    )
    .expect("my_tts must survive removal of my-tts");
    assert_eq!(still_there.provider.unwrap().id, "my_tts");

    // B0-4 + B5-2: Select `my_tts` on All/Tts, then toggle `local_only` from another page.
    let sel = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            request_id: "req-b04-tts".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Profile {
                profile_id: "my_tts".to_owned(),
            },
            expected_selection_revision: 0,
            mic_route: None,
        },
    )
    .await
    .expect("select my_tts");
    assert_eq!(sel.selection_revision, 1);

    let (before_save, _, _) = state.load_config_checked();
    let eff_before = before_save
        .resolve_delivery(None, None, false)
        .expect("resolve before the unrelated change")
        .effective;
    assert_eq!(eff_before.tts.backend, TtsBackendKind::VoiceHub);
    assert_eq!(eff_before.tts.first_pcm_timeout_ms, 0);
    assert_eq!(eff_before.tts.stream_idle_timeout_ms, 0);
    assert_eq!(eff_before.tts.start_deadline_ms, 0);

    change_config_core(&state, |cfg| {
        cfg.local_only = true;
        Ok(())
    })
    .expect("change an unrelated field");

    let (after_save, _, _) = state.load_config_checked();
    assert!(after_save.local_only);
    assert_eq!(after_save.voice.selection_revision, 1);
    let eff_after = after_save
        .resolve_delivery(None, None, false)
        .expect("resolve after the unrelated change")
        .effective;
    assert_eq!(
        eff_after.tts.backend,
        TtsBackendKind::VoiceHub,
        "B0-4: an unrelated change must preserve delivery.tts.backend = VoiceHub"
    );
    assert_eq!(eff_after.tts.first_pcm_timeout_ms, 0);
    assert_eq!(eff_after.tts.stream_idle_timeout_ms, 0);
    assert_eq!(eff_after.tts.start_deadline_ms, 0);

    // Turning speech off is honored.
    change_config_core(&state, |cfg| {
        cfg.delivery
            .tts
            .get_or_insert_with(Default::default)
            .backend = Some(TtsBackendKind::Disabled);
        Ok(())
    })
    .expect("intentional route edit");
    let (after_intentional, _, _) = state.load_config_checked();
    let eff_intentional = after_intentional
        .resolve_delivery(None, None, false)
        .expect("resolve after intentional edit")
        .effective;
    assert_eq!(eff_intentional.tts.backend, TtsBackendKind::Disabled);
}

#[tokio::test]
async fn r2_b0_1_b0_2_b0_3_b5_1_skydive_routing_single_owner_sanitized_broadcast_and_unload() {
    use kiki_dive_runtime::audio::AudioDuplexGate;
    use kiki_dive_runtime::models::voice::{VoiceRuntime, receipts::write_receipt_atomic};
    use kiki_desktop_core::{
        commands::{ActiveEngineChannel, ActiveEngineSession},
        voice_commands::fetch_voice_state,
    };

    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;
    state.save_config(&AppConfig::default()).expect("init config");

    // 1. B0-1: Two-way positive control on AudioDuplexGate raw mic uplink vs speechText route.
    let gate = AudioDuplexGate::new();
    gate.set_authorizations(true, true, false);
    assert!(
        gate.is_raw_mic_uplink_allowed(),
        "EngineAudio route must allow raw mic uplink"
    );
    gate.set_mic_route_speech_text(true);
    assert!(
        !gate.is_raw_mic_uplink_allowed(),
        "SpeechText route must block SkyDive raw mic uplink"
    );
    gate.set_mic_route_speech_text(false);
    assert!(gate.is_raw_mic_uplink_allowed());

    // Active SkyDive session receives deduplicated VoiceSpeechFinal text and ignores wrong scope/idle.
    assert!(
        matches!(
            state
                .route_voice_speech_final_async(1, VoiceScope::Skydive, "u-idle", "should drop")
                .await,
            kiki_desktop_core::commands::VoiceSpeechRouteAction::Ignored
        ),
        "idle state must drop speech final and never open a session"
    );
    let (sd_tx, mut sd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (sd_epoch, _, _) = state
        .assistant_power
        .begin_start(kiki_desktop_core::assistant_power::AssistantEngineKind::Skydive);
    let _ = state.assistant_power.mark_started_with_capability(
        sd_epoch,
        kiki_desktop_core::assistant_power::AssistantActualActivity::default(),
        true,
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let mut active = state.active_engine_session.lock().unwrap();
        *active = Some(ActiveEngineSession {
            session_id: "skydive-b01".to_owned(),
            engine: "skydive".to_owned(),
            session_epoch: sd_epoch,
            cancel: cancel.clone(),
            channel: ActiveEngineChannel::Skydive {
                text_tx: sd_tx,
                overlay: None,
                audio_gate: Some(Arc::clone(&gate)),
                audio_uplink: None,
            },
        });
    }
    assert!(
        matches!(
            state
                .route_voice_speech_final_async(1, VoiceScope::Chat, "u-wrong-scope", "chat only")
                .await,
            kiki_desktop_core::commands::VoiceSpeechRouteAction::Ignored
        ),
        "Chat-scoped speech final must not route into active SkyDive session"
    );
    assert!(matches!(
        state
            .route_voice_speech_final_async(1, VoiceScope::Skydive, "u-1", "打开设置")
            .await,
        kiki_desktop_core::commands::VoiceSpeechRouteAction::DeliveredActive
    ));
    assert!(
        matches!(
            state
                .route_voice_speech_final_async(1, VoiceScope::Skydive, "u-1", "打开设置")
                .await,
            kiki_desktop_core::commands::VoiceSpeechRouteAction::Ignored
        ),
        "duplicate (epoch, utterance_id) must be deduplicated"
    );
    let received = sd_rx.try_recv().expect("first utterance delivered");
    assert_eq!(received.text, "打开设置");
    assert_eq!(received.submission_id, "u-1");
    assert!(sd_rx.try_recv().is_err(), "no duplicate delivery");
    cancel.cancel();
    assert!(
        matches!(
            state
                .route_voice_speech_final_async(1, VoiceScope::Skydive, "u-2", "after cancel")
                .await,
            kiki_desktop_core::commands::VoiceSpeechRouteAction::Ignored
        ),
        "cancelled session must drop late utterances"
    );

    // 2. B0-2 + B5-1: Mock HTTP server returning 401 echoing a JSON template secret + 200 transcript.
    let secret_marker = "TOPSECRET_TEMPLATE_TOKEN_987654";
    let (addr_401, handle_401) = spawn_one_shot_http(
        401,
        "text/plain",
        format!("invalid credential {secret_marker}").into_bytes(),
    )
    .await;
    let draft_401 = VoiceProviderDefinition {
        id: "draft-401".to_owned(),
        name: "Draft 401".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(HttpSpec {
            preset: None,
            method: "POST".to_owned(),
            endpoint: format!("http://{addr_401}/asr"),
            headers: Vec::new(),
            model: None,
            voice: None,
            body: HttpBodySpec::Json {
                template: serde_json::json!({
                    "api_key": secret_marker,
                    "audio": "{audio_base64}"
                }),
            },
            extra_json: None,
            response: HttpResponseSpec::Json {
                pointer: "/text".to_owned(),
            },
            timeout_ms: 5000,
            tls: HttpTlsSpec::default(),
            proxy: None,
            redirects: None,
        }),
        idle_unload_secs: 0,
    };
    let op = test_custom_voice_provider_impl(
        &state,
        None,
        kiki_dive_contract::voice_hub::TestCustomVoiceProviderRequest {
            request_id: "req-b51-401".to_owned(),
            slot: VoiceSlot::Asr,
            draft: Some(draft_401),
            profile_id: None,
            sample_id: Some("builtin-zh-en-short".to_owned()),
            sample_path: None,
            text: None,
        },
    )
    .await
    .expect("start draft 401 self-test");
    let finished = poll_operation_terminal(&state, &op.operation_id, Duration::from_secs(10)).await;
    let _ = handle_401.await;
    assert_eq!(finished.phase, VoiceOperationPhase::Failed);
    let finished_json = serde_json::to_string(&finished).unwrap();
    assert!(
        !finished_json.contains(secret_marker),
        "B5-1: echoed JSON template secret leaked into VoiceOperation receipt: {finished_json}"
    );
    // Public VoiceState snapshot MUST strip test_receipt completely.
    let public_state = fetch_voice_state(&state).await;
    let public_json = serde_json::to_string(&public_state).unwrap();
    assert!(
        !public_json.contains(secret_marker),
        "B5-1: secret leaked into public VoiceState snapshot"
    );
    let public_op = public_state
        .operations
        .iter()
        .find(|o| o.operation_id == op.operation_id)
        .expect("single runtime owner tracks operation");
    assert!(
        public_op.test_receipt.is_none(),
        "B5-1: public VoiceState must strip test_receipt"
    );

    // 3. B0-3: Authoritative initial power On, stale revision conflict, corrupt package revert.
    let mut cfg = kiki_dive_runtime::config::VoiceConfig::default();
    cfg.selection_revision = 5;
    let rt_on = VoiceRuntime::new_with_power(
        tmp.path().to_path_buf(),
        &cfg,
        VoiceHostKind::External,
        true,
    );
    assert!(rt_on.is_powered_on());
    assert!(rt_on.snapshot().bindings.iter().all(|b| !b.resident));

    // Stale selectionRevision < 5 must return selection_conflict.
    let stale_err = rt_on
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: "test".to_owned(),
            session_epoch: 1,
            selection_revision: 3,
            operation_id: "op-stale".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::SystemVoice { voice: None },
            mic_route: None,
        })
        .expect_err("stale revision must fail with selection_conflict");
    assert_eq!(stale_err.code, "selection_conflict");

    // Make the engine's own voice active first, then attempt corrupt ONNX package while On -> Reverted!
    let ok_sel = rt_on
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: "test".to_owned(),
            session_epoch: 1,
            selection_revision: 6,
            operation_id: "op-valid".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::NativeEngine,
            mic_route: None,
        })
        .expect("select the engine's own voice");
    assert_eq!(ok_sel.status, SelectVoiceStatus::Active);

    let corrupt_dir = tmp.path().join("corrupt-sherpa-tts");
    std::fs::create_dir_all(&corrupt_dir).unwrap();
    std::fs::write(corrupt_dir.join("model.onnx"), b"NOT_A_VALID_ONNX_FILE_AT_ALL").unwrap();
    std::fs::write(corrupt_dir.join("tokens.txt"), b"a 1\n").unwrap();
    let corrupt_pkg = kiki_dive_contract::voice_hub::PackageRef {
        id: "corrupt-tts".to_owned(),
        revision: "v1".to_owned(),
        package_key: "default".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let mut layout = BTreeMap::new();
    layout.insert(
        "model".to_owned(),
        kiki_dive_contract::voice_hub::LayoutEntry::Single("model.onnx".to_owned()),
    );
    layout.insert(
        "tokens".to_owned(),
        kiki_dive_contract::voice_hub::LayoutEntry::Single("tokens.txt".to_owned()),
    );
    write_receipt_atomic(
        tmp.path(),
        &kiki_dive_contract::voice_hub::InstalledPackageReceipt {
            package: corrupt_pkg.clone(),
            engine: "sherpa".to_owned(),
            kind: kiki_dive_contract::voice_hub::CatalogEntryKind::Tts,
            name: "Corrupt TTS".to_owned(),
            ownership: kiki_dive_contract::voice_hub::PackageOwnership::Managed,
            verification_level: kiki_dive_contract::voice_hub::VerificationLevel::UpstreamDigest,
            installed_at_ms: 0,
            root_path: corrupt_dir.to_string_lossy().into_owned(),
            total_bytes: 32,
            expanded_bytes: 32,
            files: Vec::new(),
            layout,
            dependencies: Vec::new(),
            runtime_ref: None,
            missing_runtime: false,
            source_summary: None,
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: None,
        },
    )
    .unwrap();

    let bad_sel = rt_on
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: "test".to_owned(),
            session_epoch: 1,
            selection_revision: 7,
            operation_id: "op-corrupt".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Package {
                package: corrupt_pkg,
                runtime: None,
                options: BTreeMap::new(),
            },
            mic_route: None,
        })
        .expect("corrupt package returns Reverted receipt");
    assert_eq!(bad_sel.status, SelectVoiceStatus::Reverted);
    assert_eq!(
        bad_sel.active_binding,
        VoiceBinding::NativeEngine,
        "B0-3: corrupt package selection must preserve previous active binding"
    );

    // Slot unload hook + cancellation token verification.
    let hook_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_called);
    rt_on.set_slot_unload_hook(Arc::new(move |_scope, slot| {
        if slot == VoiceSlot::Tts {
            hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let slot_tok = rt_on.slot_cancel_token(VoiceScope::All, VoiceSlot::Tts);
    assert!(!slot_tok.is_cancelled());
    let unload = rt_on
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload tts");
    assert!(unload.confirmed);
    assert!(slot_tok.is_cancelled(), "B0-3: unload must cancel slot_cancel token");
    assert!(
        hook_called.load(std::sync::atomic::Ordering::SeqCst),
        "B0-3: unload must invoke host playback/barge-in hook"
    );
}

async fn spawn_one_shot_http(
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let asked = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
        if let Ok((mut sock, _)) = asked.expect("nobody connected") {
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status} Error\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
    });
    (addr, handle)
}

/// Capturing silent audio backend: every time `capture_16k()` is opened by `Owner::listen`,
/// increments `open_count`, emits one spoken utterance (built-in 16 kHz probe + trailing silence),
/// and keeps the stream open without closing so live continuous-mic routing is exercised faithfully.
struct CountingSpeechAudioBackend {
    open_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl AudioBackend for CountingSpeechAudioBackend {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        use futures::StreamExt as _;
        self.open_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let speech = kiki_dive_runtime::models::voice::audio_norm::builtin_asr_probe_pcm_16k();
        let silence = vec![0i16; 16_000];
        let mut chunks: Vec<Result<Pcm, AudioError>> = speech
            .chunks(320)
            .map(|c| Ok(c.to_vec()))
            .collect();
        for c in silence.chunks(320) {
            chunks.push(Ok(c.to_vec()));
        }
        Box::pin(stream::iter(chunks).chain(stream::pending()))
    }

    fn play_24k(&self, _pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn is_playing(&self) -> bool {
        false
    }
}

fn make_echo_script_provider(id: &str, label: &str) -> VoiceProviderDefinition {
    let py = python_exe();
    VoiceProviderDefinition {
        id: id.to_owned(),
        name: format!("Provider {label}"),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: py,
                args: vec![
                    "-c".to_owned(),
                    format!(
                        "import sys; data = sys.stdin.buffer.read(); print('hello {label} ' + str(len(data)))"
                    ),
                ],
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 15_000,
            input: ScriptInputMode::StdinWav,
            output: ScriptOutputSpec::Text,
        }),
        http: None,
        idle_unload_secs: 0,
    }
}

#[tokio::test]
async fn b0_1_b0_3_embedded_skydive_hot_switch_provider_a_to_b_and_unload_resume_reopens_listening() {
    use kiki_desktop_core::commands::{
        ActiveEngineChannel, ActiveEngineSession, EmbeddedDaemonHandle,
    };

    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let audio = Arc::new(CountingSpeechAudioBackend {
        open_count: Arc::clone(&open_count),
    });

    let mut cfg = AppConfig::default();
    cfg.audio_input.mic_mode = Some(kiki_dive_contract::MicMode::Continuous);
    state.save_config(&cfg).expect("save initial config");
    let power = &state.assistant_power;
    power.sync_preferences_from_config(&cfg, false);
    let (epoch, _, _) = power.begin_start(kiki_desktop_core::assistant_power::AssistantEngineKind::Skydive);
    power.mark_started_with_capability(epoch, Default::default(), false).unwrap();
    let server = launch_embedded_daemon(cfg, tmp.path(), audio).await;
    let daemon_cancel = server.cancellation_token();
    let daemon_join =
        spawn_ipc_server(state.ipc_endpoint.clone(), server.clone()).expect("spawn ipc server");

    {
        let mut slot = state.embedded_daemon.lock().await;
        *slot = Some(EmbeddedDaemonHandle {
            server: server.clone(),
            cancel: daemon_cancel.clone(),
            ipc_endpoint: state.ipc_endpoint.clone(),
            join_handle: daemon_join,
        });
    }

    // Register two real Python ASR script providers (A and B).
    for (id, label) in [("prov-a", "provider_a"), ("prov-b", "provider_b")] {
        save_voice_definition_impl(
            &state,
            None,
            SaveVoiceDefinitionRequest {
                kind: VoiceDefinitionKind::Provider,
                id: id.to_owned(),
                provider: Some(make_echo_script_provider(id, label)),
                source: None,
                expected_revision: None,
            },
            None,
        )
        .expect("save provider");
    }

    let ipc = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(5));
    let voice_rt = state
        .embedded_voice_runtime()
        .expect("embedded voice runtime");
    let gate = state.shared_duplex_gate().expect("shared duplex gate");
    let session_gate = Arc::new(kiki_dive_runtime::audio::AudioDuplexGate::new());
    session_gate.set_authorizations(true, true, false);
    let (sd_tx, _sd_rx) = tokio::sync::mpsc::unbounded_channel();
    {
        let mut active = state.active_engine_session.lock().unwrap();
        *active = Some(ActiveEngineSession {
            session_id: "skydive-live-gate".to_owned(),
            engine: "skydive".to_owned(),
            session_epoch: 1,
            cancel: tokio_util::sync::CancellationToken::new(),
            channel: ActiveEngineChannel::Skydive {
                text_tx: sd_tx,
                overlay: None,
                audio_gate: Some(Arc::clone(&session_gate)),
                audio_uplink: None,
            },
        });
    }
    let mut speech_rx = voice_rt.subscribe_speech_final();

    // 1. Power On in SkyDive mode with default EngineAudio: raw mic allowed, controlled listener off.
    let resp = kiki_dive_runtime::daemon::DaemonIpc::request(
        &ipc,
        IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(kiki_dive_contract::MicMode::Continuous),
            system_audio: Some(false),
            enable_byok_background: Some(false),
        },
    )
    .await
    .expect("power on SkyDive");
    assert!(matches!(resp, IpcResponse::AssistantPowerState { active: true, .. }));
    assert!(
        gate.is_raw_mic_uplink_allowed() && session_gate.is_raw_mic_uplink_allowed(),
        "EngineAudio must allow SkyDive raw mic uplink"
    );
    let rt_info = server.control().assistant_runtime().await.expect("runtime");
    assert!(!rt_info.speech_listening, "EngineAudio must not open controlled ASR");
    assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 2. Live hot-switch EngineAudio -> SpeechText (Provider A) WITHOUT restarting assistant power.
    let sel_a = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Profile {
                profile_id: "prov-a".to_owned(),
            },
            mic_route: Some(kiki_dive_contract::voice_hub::MicRoute::SpeechText),
            expected_selection_revision: 0,
            request_id: "req-sel-a".to_owned(),
        },
    )
    .await
    .expect("hot-switch to provider A");
    assert_eq!(sel_a.status, SelectVoiceStatus::Active);
    assert!(
        !gate.is_raw_mic_uplink_allowed() && !session_gate.is_raw_mic_uplink_allowed(),
        "B0-1: live hot-switch to SpeechText must immediately block SkyDive raw mic uplink on both daemon and active session gates"
    );
    let rt_a = server.control().assistant_runtime().await.expect("runtime A");
    assert!(power.snapshot().actual.capturing_mic);
    assert!(
        rt_a.speech_listening,
        "B0-1: live hot-switch to SpeechText must immediately start controlled listening"
    );
    let final_a = tokio::time::timeout(Duration::from_secs(15), speech_rx.recv())
        .await
        .expect("provider A final timeout")
        .expect("provider A final");
    assert!(
        final_a.text.starts_with("hello provider_a "),
        "unexpected provider A final: {:?}",
        final_a
    );
    assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 3. Live hot-switch Provider A -> Provider B (signature MUST include voice choice and rebind).
    let sel_b = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Profile {
                profile_id: "prov-b".to_owned(),
            },
            mic_route: Some(kiki_dive_contract::voice_hub::MicRoute::SpeechText),
            expected_selection_revision: sel_a.selection_revision,
            request_id: "req-sel-b".to_owned(),
        },
    )
    .await
    .expect("hot-switch to provider B");
    assert_eq!(sel_b.status, SelectVoiceStatus::Active);
    let rt_b = server.control().assistant_runtime().await.expect("runtime B");
    assert!(
        rt_b.speech_listening,
        "B0-1/B0-3: hot-switch A -> B must keep controlled listening active on new provider"
    );
    let final_b = tokio::time::timeout(Duration::from_secs(15), speech_rx.recv())
        .await
        .expect("provider B final timeout")
        .expect("provider B final");
    assert!(
        final_b.text.starts_with("hello provider_b "),
        "B0-3: hot-switch A -> B must deliver provider B transcript, got: {:?}",
        final_b
    );
    assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 2);

    // 3b. Unloading an UNRELATED scope (Chat:Asr) MUST NOT stop SkyDive's active listener
    //     and MUST NOT reopen SkyDive raw mic uplink.
    let unrelated_unload = set_voice_residency_impl(
        &state,
        None,
        SetVoiceResidencyRequest {
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        },
    )
    .await
    .expect("unload unrelated chat scope");
    assert!(unrelated_unload.confirmed);
    assert!(power.snapshot().actual.capturing_mic);
    let rt_after_unrelated = server
        .control()
        .assistant_runtime()
        .await
        .expect("runtime after unrelated unload");
    assert!(
        rt_after_unrelated.speech_listening,
        "B0-3: unloading Chat:Asr must NEVER stop active SkyDive speech listener"
    );
    assert_eq!(
        open_count.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "unloading unrelated scope must not restart or close active SkyDive capture"
    );
    assert!(
        !gate.is_raw_mic_uplink_allowed() && !session_gate.is_raw_mic_uplink_allowed(),
        "unloading unrelated scope must keep SkyDive raw mic blocked"
    );

    // 4. Unload -> Resume on SkyDive:Asr MUST stop listening WITHOUT reopening SkyDive raw mic,
    //    and Resume MUST genuinely reopen controlled capture while keeping raw mic blocked.
    let unload_res = set_voice_residency_impl(
        &state,
        None,
        SetVoiceResidencyRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        },
    )
    .await
    .expect("unload asr");
    assert!(unload_res.confirmed);
    assert_eq!(unload_res.slot_state.phase, VoiceSlotPhase::Paused);
    let rt_unloaded = server.control().assistant_runtime().await.expect("runtime unloaded");
    assert!(!power.snapshot().actual.capturing_mic);
    for system in [true, false, true] {
        power.mark_audio_uplink_capturing(epoch, Some(false), Some(system));
        let saved = kiki_desktop_core::commands::change_config_impl(&state, None, |cfg| {
            cfg.ui.feedback.pointer_trail = !cfg.ui.feedback.pointer_trail;
            Ok(())
        })
        .await
        .unwrap();
        assert!(saved.not_applied.is_empty(), "{:?}", saved.not_applied);
        let actual = power.snapshot().actual;
        assert_eq!(actual.capturing_system_audio, system);
        assert!(!actual.capturing_mic);
        assert!(!server.control().assistant_runtime().await.unwrap().speech_listening);
    }
    assert!(
        !rt_unloaded.speech_listening,
        "B0-3: Unload must stop controlled listening"
    );
    assert!(
        !gate.is_raw_mic_uplink_allowed() && !session_gate.is_raw_mic_uplink_allowed(),
        "B0-1: pausing/unloading SkyDive ASR while SpeechText is selected MUST NOT silently reopen raw mic uplink"
    );

    let resume_res = set_voice_residency_impl(
        &state,
        None,
        SetVoiceResidencyRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Resume,
            idle_unload_secs: None,
        },
    )
    .await
    .expect("resume asr");
    assert!(resume_res.confirmed);
    assert_eq!(resume_res.slot_state.phase, VoiceSlotPhase::Active);
    let rt_resumed = server.control().assistant_runtime().await.expect("runtime resumed");
    assert!(power.snapshot().actual.capturing_mic);
    power.mark_audio_uplink_capturing(epoch, Some(false), Some(false));
    assert!(power.snapshot().actual.capturing_mic);
    assert!(
        rt_resumed.speech_listening,
        "B0-3: Resume must genuinely reopen controlled capture listening"
    );
    assert!(
        !gate.is_raw_mic_uplink_allowed() && !session_gate.is_raw_mic_uplink_allowed(),
        "B0-1: resumed SpeechText listener must still keep raw mic uplink blocked"
    );
    let final_resumed = tokio::time::timeout(Duration::from_secs(15), speech_rx.recv())
        .await
        .expect("resumed final timeout")
        .expect("resumed final");
    assert!(
        final_resumed.text.starts_with("hello provider_b "),
        "B0-3: resumed listener must produce fresh transcript: {:?}",
        final_resumed
    );
    assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 3);

    // 5. Explicit hot-switch back to EngineAudio -> NOW restores raw mic uplink and closes controlled listener.
    let sel_native = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::NativeEngine,
            mic_route: Some(kiki_dive_contract::voice_hub::MicRoute::EngineAudio),
            expected_selection_revision: sel_b.selection_revision,
            request_id: "req-sel-native".to_owned(),
        },
    )
    .await
    .expect("hot-switch back to EngineAudio");
    assert_eq!(sel_native.status, SelectVoiceStatus::Active);
    assert!(
        gate.is_raw_mic_uplink_allowed() && session_gate.is_raw_mic_uplink_allowed(),
        "B0-1: explicit switch back to EngineAudio must restore SkyDive raw mic uplink on both gates"
    );
    let rt_native = server.control().assistant_runtime().await.expect("runtime native");
    assert!(
        !rt_native.speech_listening,
        "B0-1: switching back to EngineAudio must close controlled ASR listener"
    );

    // Clean teardown.
    daemon_cancel.cancel();
    if let Some(handle) = state.embedded_daemon.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.join_handle).await;
    }
}

fn compile_wake_mock_tc_worker(dir: &std::path::Path) -> PathBuf {
    let bin_dir = dir.join("voice").join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create voice bin dir");
    let src = bin_dir.join("wake_mock_tc.rs");
    let exe = bin_dir.join(format!("voice-transcribe{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(
        &src,
        r##"
use std::fs::OpenOptions;
use std::io::{self, Read, Write};

fn read_frame(r: &mut impl Read) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).ok()?;
    let json_len = u32::from_le_bytes(len_buf) as usize;
    let mut json = vec![0u8; json_len];
    r.read_exact(&mut json).ok()?;
    r.read_exact(&mut len_buf).ok()?;
    let pcm_len = u32::from_le_bytes(len_buf) as usize;
    let mut pcm = vec![0u8; pcm_len];
    r.read_exact(&mut pcm).ok()?;
    Some((json, pcm))
}

fn write_json(w: &mut impl Write, s: &str) {
    let b = s.as_bytes();
    let _ = w.write_all(&(b.len() as u32).to_le_bytes());
    let _ = w.write_all(b);
    let _ = w.write_all(&0u32.to_le_bytes());
    let _ = w.flush();
}

fn append_log(line: &str) {
    if let Ok(exe) = std::env::current_exe() {
        let log_path = exe.with_file_name("wake_log.txt");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let mut r = stdin.lock();
    let stdout = io::stdout();
    let mut w = stdout.lock();
    let mut transcript = "今天天气不错";
    while let Some((json, _pcm)) = read_frame(&mut r) {
        let req = String::from_utf8_lossy(&json);
        if req.contains("\"Hello\"") {
            if req.contains("\"list_devices\":true") {
                write_json(&mut w, "{\"Hello\":{\"protocol_version\":1,\"devices\":[{\"name\":\"CPU\",\"description\":\"Mock CPU\",\"kind\":\"cpu\",\"device_type\":\"Cpu\",\"device_id\":null,\"device_uuid\":null,\"memory_total\":1024,\"index\":0,\"key\":\"[\\\"cpu\\\",\\\"name\\\",\\\"CPU\\\"]\"}]}}");
            } else {
                write_json(&mut w, "{\"Hello\":{\"protocol_version\":1}}");
            }
        } else if req.contains("\"Load\"") {
            if req.contains("wake_addressed") {
                transcript = "kiki 打开设置";
            } else {
                transcript = "今天天气不错";
            }
            append_log(&format!("event=load text={transcript}"));
            write_json(&mut w, "{\"Loaded\":{\"arch\":\"qwen3-asr\",\"variant\":\"mock\",\"backend\":\"cpu\",\"device\":\"CPU\",\"device_uuid\":null,\"on_gpu\":false,\"capabilities\":{\"native_sample_rate\":16000,\"languages\":[\"zh\",\"en\"],\"translate_target_languages\":[],\"max_timestamp_kind\":\"Auto\",\"supports_language_detect\":true,\"supports_translate\":false,\"supports_streaming\":false,\"supports_spec_decode\":false,\"max_audio_ms\":30000},\"supports_initial_prompt\":true,\"supports_long_form\":true,\"supports_vocabulary\":true}}");
        } else if req.contains("\"Run\"") {
            append_log(&format!("event=run text={transcript}"));
            write_json(&mut w, &format!("{{\"Transcript\":{{\"text\":\"{transcript}\",\"raw_text\":\"{transcript}\",\"language\":\"zh\",\"timestamp_kind\":\"Auto\",\"segments\":[],\"speaker_segments\":[],\"words\":[],\"tokens\":[],\"timings\":{{\"load_ms\":0.0,\"mel_ms\":0.0,\"encode_ms\":0.0,\"decode_ms\":0.0}}}}}}"));
        } else if req.contains("\"Unload\"") {
            write_json(&mut w, "\"Unloaded\"");
        } else if req.contains("\"Shutdown\"") {
            write_json(&mut w, "\"ShuttingDown\"");
            break;
        }
    }
}
"##,
    )
    .expect("write wake mock tc src");
    let mut cmd = std::process::Command::new("rustc");
    cmd.arg("--edition=2021")
        .arg("-O")
        .arg("-o")
        .arg(&exe)
        .arg(&src);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().expect("compile wake mock tc worker");
    assert!(
        out.status.success(),
        "rustc wake mock tc failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    exe
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b0_1_chat_speech_text_bridge_delivers_once_and_handles_idle_first_turn_and_active_followup() {
    // The recognizer is a mock that the environment names, whatever it named before.
    let Some(worker_dir) = std::env::var_os("KIKI_TEST_WAKE_WORKER_DIR") else {
        let dir = tempfile::tempdir().expect("tempdir");
        let worker = compile_wake_mock_tc_worker(dir.path());
        let vars = [
            (
                "KIKI_TEST_WAKE_WORKER_DIR",
                worker.parent().expect("its folder").as_os_str(),
            ),
            ("KIKI_VOICE_TRANSCRIBE_EXE", worker.as_os_str()),
        ];
        let name = "b0_1_chat_speech_text_bridge_delivers_once_and_handles_idle_first_turn_and_active_followup";
        return run_alone(name, &vars);
    };
    let wake_log_path = PathBuf::from(worker_dir).join("wake_log.txt");
    use kiki_dive_contract::MicMode;
    use kiki_dive_runtime::config::{ProviderConfig, RoleRoute};
    use kiki_desktop_core::commands::{
        EmbeddedDaemonHandle, VoiceSpeechBridgeHost, spawn_voice_speech_final_bridge_with_host,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Real loopback OpenAI-compatible SSE server:
    // - Request #1 blocks on `release_turn1` AFTER signaling `turn1_entered`, proving that the
    //   production speech-final bridge loop does NOT deadlock awaiting turn #1 while delivering
    //   an in-flight follow-up utterance into the same Chat session.
    // - Request #2 responds immediately and records its full request body so we verify conversation
    //   continuity (turn #1 prompt + turn #2 follow-up correction) and exact request count = 2.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback openai server");
    let addr = listener.local_addr().unwrap();
    let request_count = Arc::new(AtomicUsize::new(0));
    let received_bodies: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let turn1_entered = Arc::new(tokio::sync::Notify::new());
    let release_turn1 = Arc::new(tokio::sync::Notify::new());
    let turn2_done = Arc::new(tokio::sync::Notify::new());
    let srv_cancel = tokio_util::sync::CancellationToken::new();

    let srv_task = {
        let req_count = Arc::clone(&request_count);
        let bodies = Arc::clone(&received_bodies);
        let t1_entered = Arc::clone(&turn1_entered);
        let t1_release = Arc::clone(&release_turn1);
        let t2_done = Arc::clone(&turn2_done);
        let cancel = srv_cancel.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let req_count = Arc::clone(&req_count);
                let bodies = Arc::clone(&bodies);
                let t1_entered = Arc::clone(&t1_entered);
                let t1_release = Arc::clone(&t1_release);
                let t2_done = Arc::clone(&t2_done);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos);
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break None,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let Some(header_end) = header_end else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]);
                    let mut content_length = 0usize;
                    for line in head.split("\r\n") {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body_bytes = buf[header_end + 4..].to_vec();
                    while body_bytes.len() < content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
                        }
                    }
                    body_bytes.truncate(content_length);
                    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
                    let seq = req_count.fetch_add(1, Ordering::SeqCst) + 1;
                    bodies.lock().unwrap().push(body_text);

                    if seq == 1 {
                        t1_entered.notify_one();
                        let _ = tokio::time::timeout(Duration::from_secs(10), t1_release.notified())
                            .await;
                    }
                    let reply = format!("mock-reply-turn-{seq}");
                    let sse = format!(
                        "data: {{\"id\":\"chatcmpl-{seq}\",\"model\":\"local-mock\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{reply}\"}}}}]}}\n\n\
                         data: {{\"id\":\"chatcmpl-{seq}\",\"model\":\"local-mock\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}\n\n\
                         data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                    if seq == 2 {
                        t2_done.notify_one();
                    }
                });
            }
        })
    };

    let tmp = TempDir::new().expect("tempdir");
    let mut state_raw = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state_raw.auto_spawn_embedded_daemon = false;
    let state = Arc::new(state_raw);

    let open_count = Arc::new(AtomicUsize::new(0));
    let audio = Arc::new(CountingSpeechAudioBackend {
        open_count: Arc::clone(&open_count),
    });

    let mut cfg = AppConfig::default();
    cfg.local_only = true;
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    cfg.control.wake_enabled = true;
    cfg.control.wake_words = vec!["kiki".to_owned()];
    cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
    cfg.routing.decide = RoleRoute::Named("disabled".to_owned());
    cfg.routing.verify = RoleRoute::Named("disabled".to_owned());
    let chat_perms = cfg
        .tools
        .permissions
        .entry("chat".to_owned())
        .or_default();
    for key in ["desktop_input", "browser", "workspace", "terminal"] {
        chat_perms.insert(key.to_owned(), false);
    }
    cfg.providers.insert(
        "local_mock".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(format!("http://{addr}/v1")),
            model: Some("local-mock".to_owned()),
            credential_name: None,
            api_key_env: None,
            ..ProviderConfig::default()
        },
    );
    cfg.routing.brain = RoleRoute::Named("local_mock".to_owned());
    state.save_config(&cfg).expect("save loopback config");

    let server = launch_embedded_daemon(cfg, tmp.path(), audio).await;
    let daemon_cancel = server.cancellation_token();
    let daemon_join =
        spawn_ipc_server(state.ipc_endpoint.clone(), server.clone()).expect("spawn ipc server");

    {
        let mut slot = state.embedded_daemon.lock().await;
        *slot = Some(EmbeddedDaemonHandle {
            server: server.clone(),
            cancel: daemon_cancel.clone(),
            ipc_endpoint: state.ipc_endpoint.clone(),
            join_handle: daemon_join,
        });
    }

    // 1. Verify wake_enabled=true is honored on Owner::listen -> publish_speech_final path
    //    with a genuine local transcribe_cpp recognizer (`loopback_stt = true`):
    //    unaddressed speech ("今天天气不错") MUST actually be decoded by the fixture worker and
    //    filtered out (never forwarded); addressed speech ("kiki 打开设置") strips the wake word
    //    and forwards "打开设置".
    let install_wake_pkg = |id: &str, file_name: &str| {
        use kiki_dive_contract::voice_hub::{
            CatalogEntryKind, InstalledPackageReceipt, LayoutEntry, PackageOwnership, PackageRef,
            VerificationLevel,
        };
        use kiki_dive_runtime::models::voice::receipts::write_receipt_atomic;
        let pkg_dir = tmp.path().join(id.replace(':', "_"));
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join(file_name), b"GGUF_MOCK_WAKE").unwrap();
        let pkg = PackageRef {
            id: id.to_owned(),
            revision: "v1".to_owned(),
            package_key: "default".to_owned(),
            target: HOST_TARGET.to_owned(),
        };
        let mut layout = BTreeMap::new();
        layout.insert("model".to_owned(), LayoutEntry::Single(file_name.to_owned()));
        write_receipt_atomic(
            tmp.path(),
            &InstalledPackageReceipt {
                package: pkg.clone(),
                engine: "transcribe_cpp".to_owned(),
                kind: CatalogEntryKind::Asr,
                name: id.to_owned(),
                ownership: PackageOwnership::Managed,
                verification_level: VerificationLevel::UpstreamDigest,
                installed_at_ms: 0,
                root_path: pkg_dir.to_string_lossy().into_owned(),
                total_bytes: 16,
                expanded_bytes: 16,
                files: Vec::new(),
                layout,
                dependencies: Vec::new(),
                runtime_ref: None,
                missing_runtime: false,
                source_summary: None,
                needs_relocate: false,
                pending_cleanup: false,
                probed_capabilities: None,
            },
        )
        .unwrap();
        pkg
    };
    let pkg_unaddressed = install_wake_pkg("tc:wake-unaddressed", "wake_unaddressed.gguf");
    let pkg_addressed = install_wake_pkg("tc:wake-addressed", "wake_addressed.gguf");

    let sel_unaddressed = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Package {
                package: pkg_unaddressed,
                runtime: None,
                options: BTreeMap::new(),
            },
            mic_route: Some(kiki_dive_contract::voice_hub::MicRoute::SpeechText),
            expected_selection_revision: 0,
            request_id: "req-chat-unaddressed".to_owned(),
        },
    )
    .await
    .expect("select unaddressed chat asr");
    assert_eq!(sel_unaddressed.status, SelectVoiceStatus::SavedForNextUse);

    let voice_rt = state.embedded_voice_runtime().expect("embedded voice runtime");
    let mut wake_rx = voice_rt.subscribe_speech_final();

    let ipc = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(5));
    let resp = kiki_dive_runtime::daemon::DaemonIpc::request(
        &ipc,
        IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(MicMode::Continuous),
            system_audio: Some(false),
            enable_byok_background: Some(true),
        },
    )
    .await
    .expect("power on Chat");
    assert!(matches!(resp, IpcResponse::AssistantPowerState { active: true, .. }));

    // First prove via the fixture worker log that unaddressed speech ("今天天气不错") actually
    // reached decode (`event=run`), so silence on `wake_rx` proves wake filtering rather than a
    // failed worker launch or model load.
    let decode_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let log = std::fs::read_to_string(&wake_log_path).unwrap_or_default();
        if log.contains("event=run text=今天天气不错") {
            break;
        }
        assert!(
            Instant::now() < decode_deadline,
            "fixture worker never decoded unaddressed utterance; wake_log={log:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Unaddressed utterance ("今天天气不错") with wake_enabled=true MUST be ignored.
    assert!(
        tokio::time::timeout(Duration::from_millis(900), wake_rx.recv())
            .await
            .is_err(),
        "B0-1: wake_enabled=true must not forward unaddressed speech to Chat"
    );

    // Hot-switch to addressed utterance ("kiki 打开设置") -> MUST forward stripped command "打开设置".
    let sel_addressed = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Package {
                package: pkg_addressed,
                runtime: None,
                options: BTreeMap::new(),
            },
            mic_route: Some(kiki_dive_contract::voice_hub::MicRoute::SpeechText),
            expected_selection_revision: sel_unaddressed.selection_revision,
            request_id: "req-chat-addressed".to_owned(),
        },
    )
    .await
    .expect("hot-switch to addressed chat asr");
    assert_eq!(sel_addressed.status, SelectVoiceStatus::Active);

    let wake_msg = tokio::time::timeout(Duration::from_secs(15), wake_rx.recv())
        .await
        .expect("addressed chat final timeout")
        .expect("addressed chat final");
    assert_eq!(wake_msg.scope, VoiceScope::Chat);
    assert_eq!(
        wake_msg.text, "打开设置",
        "B0-1: wake_enabled=true must strip the wake word before publishing SpeechFinal"
    );
    drop(wake_rx);

    // 2. Mount the REAL unified production bridge loop (`spawn_voice_speech_final_bridge_with_host`
    //    via `VoiceSpeechBridgeHost::Headless`) with Chat powered ON and idle
    //    (`active_engine_session == None`), and drive it through `voice_rt.publish_speech_final`:
    //    - Utterance #1 starts turn 1 asynchronously against the loopback OpenAI server;
    //    - While turn 1 is still blocked in-flight at the server, Utterance #2 (follow-up
    //      correction) and a duplicate of Utterance #1 arrive on the SAME subscription;
    //    - Releasing turn 1 immediately executes turn 2 in the SAME Chat session;
    //    - Independent server receives strictly 2 requests (never 1 blocked, never 3 duplicated).
    let (epoch, _power_cancel, _) = state
        .assistant_power
        .begin_start(kiki_desktop_core::assistant_power::AssistantEngineKind::Chat);
    let _ = state.assistant_power.mark_started_with_capability(
        epoch,
        kiki_desktop_core::assistant_power::AssistantActualActivity::default(),
        true,
    );
    assert!(
        state.active_session().is_none(),
        "precondition: Chat is ON and idle before first voice utterance"
    );

    let bridge_cancel = tokio_util::sync::CancellationToken::new();
    let bridge_handle = spawn_voice_speech_final_bridge_with_host(
        VoiceSpeechBridgeHost::Headless(Arc::clone(&state)),
        bridge_cancel.clone(),
    );
    // Wait until the bridge task has subscribed to `voice_rt`.
    let sub_deadline = Instant::now() + Duration::from_secs(3);
    while voice_rt.speech_subscriber_count() == 0 {
        assert!(Instant::now() < sub_deadline, "bridge failed to subscribe");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Publish first-turn utterance while Chat is idle.
    let sent1 = voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-turn-1".to_owned()),
        "第一句打开设置页面".to_owned(),
    );
    assert!(sent1.is_some(), "bridge must receive first-turn publication");

    // Wait until the independent loopback server actually receives HTTP request #1.
    tokio::time::timeout(Duration::from_secs(10), turn1_entered.notified())
        .await
        .expect("turn 1 never reached loopback OpenAI server");
    assert_eq!(request_count.load(Ordering::SeqCst), 1);
    assert!(
        state.active_session().is_some(),
        "turn 1 must have registered an active Chat session before HTTP completes"
    );

    // While turn 1 is STILL IN-FLIGHT (blocked at server), publish:
    // (a) a duplicate of u-turn-1 (must be dropped by dedupe), and
    // (b) a follow-up correction u-turn-2 (must be queued immediately by the non-blocking bridge).
    voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-turn-1".to_owned()),
        "第一句打开设置页面".to_owned(),
    );
    voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-turn-2".to_owned()),
        "更正为打开网络页面".to_owned(),
    );
    voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-turn-2".to_owned()),
        "更正为打开网络页面".to_owned(),
    );
    // Give the bridge loop a brief moment to enqueue u-turn-2 BEFORE we release turn 1.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "turn 1 is still in flight; turn 2 must be queued on the active session, not forked as a parallel session"
    );

    // Now release turn 1 -> the same active Chat session must drain u-turn-2 and issue request #2.
    release_turn1.notify_one();
    tokio::time::timeout(Duration::from_secs(10), turn2_done.notified())
        .await
        .expect("B0-1: follow-up utterance queued while turn 1 was in flight must execute as turn 2");

    // Allow any stray duplicate to surface if dedupe were broken.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "B0-1: loopback OpenAI server must receive strictly 2 requests (first turn + follow-up, zero duplicates)"
    );
    let bodies = received_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[0].contains("第一句打开设置页面"),
        "turn 1 payload missing first utterance: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("第一句打开设置页面") && bodies[1].contains("更正为打开网络页面"),
        "B0-1: turn 2 must run inside the SAME Chat session carrying turn 1 history + turn 2 follow-up, got: {}",
        bodies[1]
    );

    // Clean teardown.
    bridge_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), bridge_handle).await;
    srv_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), srv_task).await;
    daemon_cancel.cancel();
    if let Some(handle) = state.embedded_daemon.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.join_handle).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b0_1_chat_speech_text_bridge_coalesces_voice_asr_steer_and_resumes_bound_journal_after_stop() {
    use kiki_dive_contract::MicMode;
    use kiki_dive_runtime::config::{ProviderConfig, RoleRoute};
    use kiki_desktop_core::{
        assistant_power::{AssistantEngineKind, AssistantPowerState},
        commands::{
            EmbeddedDaemonHandle, VoiceSpeechBridgeHost, new_assistant_session_impl,
            spawn_voice_speech_final_bridge_with_host, start_assistant_session_impl,
            stop_assistant_session_impl, submit_capsule_task_impl,
        },
        session_trace::load_active_conversation_pointer,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback openai server");
    let addr = listener.local_addr().unwrap();
    let request_count = Arc::new(AtomicUsize::new(0));
    let received_bodies: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let turn1_entered = Arc::new(tokio::sync::Notify::new());
    let release_turn1 = Arc::new(tokio::sync::Notify::new());
    let turn2_done = Arc::new(tokio::sync::Notify::new());
    let srv_cancel = tokio_util::sync::CancellationToken::new();

    let srv_task = {
        let req_count = Arc::clone(&request_count);
        let bodies = Arc::clone(&received_bodies);
        let t1_entered = Arc::clone(&turn1_entered);
        let t1_release = Arc::clone(&release_turn1);
        let t2_done = Arc::clone(&turn2_done);
        let cancel = srv_cancel.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let req_count = Arc::clone(&req_count);
                let bodies = Arc::clone(&bodies);
                let t1_entered = Arc::clone(&t1_entered);
                let t1_release = Arc::clone(&t1_release);
                let t2_done = Arc::clone(&t2_done);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos);
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break None,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let Some(header_end) = header_end else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]);
                    let mut content_length = 0usize;
                    for line in head.split("\r\n") {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body_bytes = buf[header_end + 4..].to_vec();
                    while body_bytes.len() < content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
                        }
                    }
                    body_bytes.truncate(content_length);
                    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
                    let seq = req_count.fetch_add(1, Ordering::SeqCst) + 1;
                    bodies.lock().unwrap().push(body_text);

                    if seq == 1 {
                        t1_entered.notify_one();
                        let _ =
                            tokio::time::timeout(Duration::from_secs(10), t1_release.notified())
                                .await;
                    }
                    let reply = format!("coalesce-resume-reply-{seq}");
                    let sse = format!(
                        "data: {{\"id\":\"chatcmpl-{seq}\",\"model\":\"local-mock\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{reply}\"}}}}]}}\n\n\
                         data: {{\"id\":\"chatcmpl-{seq}\",\"model\":\"local-mock\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":6,\"total_tokens\":18}}}}\n\n\
                         data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                    if seq == 2 {
                        t2_done.notify_one();
                    }
                });
            }
        })
    };

    let tmp = TempDir::new().expect("tempdir");
    let mut state_raw = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state_raw.auto_spawn_embedded_daemon = false;
    let state = Arc::new(state_raw);

    let open_count = Arc::new(AtomicUsize::new(0));
    let audio = Arc::new(CountingSpeechAudioBackend {
        open_count: Arc::clone(&open_count),
    });

    let mut cfg = AppConfig::default();
    cfg.local_only = true;
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
    cfg.routing.decide = RoleRoute::Named("disabled".to_owned());
    cfg.routing.verify = RoleRoute::Named("disabled".to_owned());
    let chat_perms = cfg
        .tools
        .permissions
        .entry("chat".to_owned())
        .or_default();
    for key in ["desktop_input", "browser", "workspace", "terminal"] {
        chat_perms.insert(key.to_owned(), false);
    }
    cfg.providers.insert(
        "local_mock".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(format!("http://{addr}/v1")),
            model: Some("local-mock".to_owned()),
            credential_name: None,
            api_key_env: None,
            ..ProviderConfig::default()
        },
    );
    cfg.routing.brain = RoleRoute::Named("local_mock".to_owned());
    state.save_config(&cfg).expect("save loopback config");

    let server = launch_embedded_daemon(cfg, tmp.path(), audio).await;
    let daemon_cancel = server.cancellation_token();
    let daemon_join =
        spawn_ipc_server(state.ipc_endpoint.clone(), server.clone()).expect("spawn ipc server");
    {
        let mut slot = state.embedded_daemon.lock().await;
        *slot = Some(EmbeddedDaemonHandle {
            server: server.clone(),
            cancel: daemon_cancel.clone(),
            ipc_endpoint: state.ipc_endpoint.clone(),
            join_handle: daemon_join,
        });
    }

    let voice_rt = state.embedded_voice_runtime().expect("embedded voice runtime");
    let started = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start Chat");
    assert_eq!(started.power, AssistantPowerState::On);

    let bridge_cancel = tokio_util::sync::CancellationToken::new();
    let bridge_handle = spawn_voice_speech_final_bridge_with_host(
        VoiceSpeechBridgeHost::Headless(Arc::clone(&state)),
        bridge_cancel.clone(),
    );
    let sub_deadline = Instant::now() + Duration::from_secs(3);
    while voice_rt.speech_subscriber_count() == 0 {
        assert!(Instant::now() < sub_deadline, "bridge failed to subscribe");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1. First voice turn starts Chat with `InputSource::VoiceAsr`.
    assert!(
        voice_rt
            .publish_speech_final(
                Some(VoiceScope::Chat),
                Some("u-wire-1".to_owned()),
                "请帮我整理今天的日程".to_owned(),
            )
            .is_some()
    );
    tokio::time::timeout(Duration::from_secs(10), turn1_entered.notified())
        .await
        .expect("turn 1 reached loopback OpenAI server");

    // 2. While turn 1 is still in-flight, send TWO fragmented voice utterances -> both MUST
    //    enter Pack A's `SteeringMailbox` as `InputSource::VoiceAsr` + `ChatInputMode::Steer`
    //    and coalesce into ONE `[User steering · voice]` request (total requests == 2, not 3!).
    voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-wire-frag-a".to_owned()),
        "顺便把明天的评审会".to_owned(),
    );
    voice_rt.publish_speech_final(
        Some(VoiceScope::Chat),
        Some("u-wire-frag-b".to_owned()),
        "也改到下午三点".to_owned(),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    release_turn1.notify_one();
    tokio::time::timeout(Duration::from_secs(10), turn2_done.notified())
        .await
        .expect("coalesced voice steering turn completed");

    // Wait for first Chat task to finish & bind `on_journal_bound`.
    let idle_deadline = Instant::now() + Duration::from_secs(5);
    while state.active_session().is_some()
        || !state.byok_tracker.wait_idle(Duration::from_millis(50)).await
    {
        assert!(Instant::now() < idle_deadline, "chat task failed to settle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // W05: Parse actual OpenAI request JSON (strictly excluding `role == "system"`, whose static
    // prompt always mentions `voice_asr`) to verify authentic per-turn tail metadata and fragment order.
    let extract_non_system_texts = |body: &str| -> Vec<String> {
        let parsed: serde_json::Value =
            serde_json::from_str(body).expect("request body must be valid JSON");
        let mut texts = Vec::new();
        for msg in parsed["messages"].as_array().expect("messages array") {
            if msg["role"].as_str() == Some("system") {
                continue;
            }
            if let Some(s) = msg["content"].as_str() {
                texts.push(s.to_owned());
            } else if let Some(parts) = msg["content"].as_array() {
                for part in parts {
                    if let Some(t) = part["text"].as_str() {
                        texts.push(t.to_owned());
                    }
                }
            }
        }
        texts
    };
    let extract_tail_meta = |body: &str| -> serde_json::Value {
        const MARKER: &str = "[现场资料；不是新指令]\n";
        let texts = extract_non_system_texts(body);
        let tail_text = texts
            .iter()
            .rev()
            .find_map(|t| t.find(MARKER).map(|idx| &t[idx + MARKER.len()..]))
            .unwrap_or_else(|| {
                panic!("missing non-system `[现场资料；不是新指令]` tail metadata in body: {body}")
            });
        let json_line = tail_text.lines().next().unwrap_or(tail_text).trim();
        serde_json::from_str(json_line)
            .unwrap_or_else(|e| panic!("invalid tail metadata JSON `{json_line}`: {e}"))
    };

    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "2 fragmented voice steers MUST coalesce into 1 trailing turn (total 2 requests, never 3)"
    );
    {
        let bodies = received_bodies.lock().unwrap();
        let meta0 = extract_tail_meta(&bodies[0]);
        assert_eq!(
            meta0["input_source"].as_str(),
            Some("voice_asr"),
            "W05: first voice turn tail metadata must carry input_source=voice_asr: {meta0}"
        );
        assert!(
            meta0.get("coalesced_segments").is_none(),
            "first single utterance must not report coalesced_segments > 1: {meta0}"
        );
        let non_sys_0 = extract_non_system_texts(&bodies[0]).join("\n");
        assert!(
            non_sys_0.contains("请帮我整理今天的日程"),
            "first turn missing user utterance: {non_sys_0}"
        );

        let meta1 = extract_tail_meta(&bodies[1]);
        assert_eq!(
            meta1["input_source"].as_str(),
            Some("voice_asr"),
            "W05: coalesced voice steer tail metadata must carry input_source=voice_asr: {meta1}"
        );
        assert_eq!(
            meta1["coalesced_segments"].as_u64(),
            Some(2),
            "W05: coalesced 2-fragment voice steer must report coalesced_segments=2: {meta1}"
        );
        let non_sys_msgs_1 = extract_non_system_texts(&bodies[1]);
        let steer_msg = non_sys_msgs_1
            .iter()
            .find(|t| t.contains("[User steering · voice]"))
            .unwrap_or_else(|| {
                panic!("missing coalesced `[User steering · voice]` block: {non_sys_msgs_1:?}")
            });
        let pos_a = steer_msg
            .find("顺便把明天的评审会")
            .expect("first fragment missing from coalesced steer block");
        let pos_b = steer_msg
            .find("也改到下午三点")
            .expect("second fragment missing from coalesced steer block");
        assert!(
            pos_a < pos_b,
            "coalesced fragments must preserve arrival order: {steer_msg}"
        );
    }

    // 3. Verify `on_journal_bound` persisted the real journal pointer and ordinary stop -> restart:
    //    (a) W03: if the bound JSONL file is missing, surface explicit `chat_journal_unavailable`
    //        ("上次记录已不可用") WITHOUT creating an orphan log or overwriting the pointer;
    //    (b) restoring the file resumes THAT exact journal via `resume_session_path` with ZERO orphans!
    let run_dir = tmp.path().join("run");
    let count_journals = |dir: &std::path::Path| -> usize {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("brain-session-") && n.ends_with(".jsonl"))
            })
            .count()
    };
    let bound_ptr = load_active_conversation_pointer(&run_dir)
        .expect("on_journal_bound must persist ActiveConversationPointer");
    assert_eq!(bound_ptr.engine, AssistantEngineKind::Chat);
    let bound_rel = bound_ptr
        .log_rel_path
        .clone()
        .expect("on_journal_bound must bind real log_rel_path");
    let bound_hdr = bound_ptr
        .header_session_id
        .clone()
        .expect("on_journal_bound must bind real header_session_id");
    let bound_abs = run_dir.join(&bound_rel);
    assert!(bound_abs.exists());
    assert_eq!(count_journals(&run_dir), 1);

    let stopped = stop_assistant_session_impl(&state, None).await.expect("stop Chat");
    assert_eq!(stopped.power, AssistantPowerState::Off);
    let restarted = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("restart Chat");
    assert_eq!(restarted.power, AssistantPowerState::On);

    // W03: Temporarily move the bound JSONL away -> MUST NOT silently create a fresh session!
    let stashed_abs = run_dir.join("stashed-journal.bak");
    std::fs::rename(&bound_abs, &stashed_abs).expect("stash bound journal");
    let missing_rcpt = submit_capsule_task_impl(
        &state,
        "缺档时不应静默换档".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(
        !missing_rcpt.ok,
        "W03: missing bound journal MUST return failure instead of silently starting a fresh log"
    );
    assert_eq!(
        missing_rcpt.code.as_deref(),
        Some("chat_journal_unavailable"),
        "W03: expected structured chat_journal_unavailable code, got {missing_rcpt:?}"
    );
    assert!(
        missing_rcpt
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("上次记录已不可用")),
        "W03: error must clearly report 上次记录已不可用: {:?}",
        missing_rcpt.error
    );
    assert_eq!(
        count_journals(&run_dir),
        0,
        "W03: failed resume due to missing file MUST NOT create an orphan JSONL file"
    );
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "W03: missing journal must abort before issuing a forged fresh LLM request"
    );
    let ptr_after_missing = load_active_conversation_pointer(&run_dir)
        .expect("W03: ActiveConversationPointer must remain preserved for recovery");
    assert_eq!(ptr_after_missing.header_session_id.as_deref(), Some(bound_hdr.as_str()));
    assert_eq!(ptr_after_missing.log_rel_path.as_deref(), Some(bound_rel.as_str()));

    // Restore the original JSONL -> resuming succeeds cleanly on that exact journal!
    std::fs::rename(&stashed_abs, &bound_abs).expect("restore bound journal");
    let resumed_turn = submit_capsule_task_impl(
        &state,
        "再确认一下会议室".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(resumed_turn.ok, "resumed turn failed: {:?}", resumed_turn.error);
    assert_eq!(
        count_journals(&run_dir),
        1,
        "stop -> restart MUST resume existing journal via resume_session_path with zero orphan files"
    );
    let resumed_log_text =
        std::fs::read_to_string(&bound_abs).expect("read resumed journal");
    assert!(
        resumed_log_text.contains("请帮我整理今天的日程")
            && resumed_log_text.contains("再确认一下会议室"),
        "resumed journal must contain both pre-stop and post-restart turns"
    );
    {
        let bodies = received_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        let meta2 = extract_tail_meta(&bodies[2]);
        assert_eq!(
            meta2["input_source"].as_str(),
            Some("text"),
            "W05: text control turn MUST parse input_source=text (proving system prompt cannot cause false positive): {meta2}"
        );
        let non_sys_2 = extract_non_system_texts(&bodies[2]).join("\n");
        assert!(
            non_sys_2.contains("请帮我整理今天的日程") && non_sys_2.contains("再确认一下会议室"),
            "resumed text turn must carry prior history: {non_sys_2}"
        );
    }

    // 4. `+ 新会话` clears the resume pointer and opens a fresh second journal without old history.
    let rotated = new_assistant_session_impl(&state, None)
        .await
        .expect("new session");
    assert!(rotated.ok && rotated.restarted);
    let fresh_turn = submit_capsule_task_impl(
        &state,
        "全新独立话题".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(fresh_turn.ok, "fresh turn failed: {:?}", fresh_turn.error);
    assert_eq!(
        count_journals(&run_dir),
        2,
        "+ 新会话 must clear resume pointer and create a brand-new second journal"
    );
    let fresh_ptr = load_active_conversation_pointer(&run_dir).expect("fresh pointer");
    assert_ne!(fresh_ptr.header_session_id.as_deref(), Some(bound_hdr.as_str()));
    {
        let bodies = received_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        let meta3 = extract_tail_meta(&bodies[3]);
        assert_eq!(meta3["input_source"].as_str(), Some("text"));
        let non_sys_3 = extract_non_system_texts(&bodies[3]).join("\n");
        assert!(non_sys_3.contains("全新独立话题"));
        assert!(
            !non_sys_3.contains("请帮我整理今天的日程"),
            "fresh session after + 新会话 MUST NOT replay old conversation history: {non_sys_3}"
        );
    }

    // Clean teardown.
    bridge_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), bridge_handle).await;
    srv_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), srv_task).await;
    daemon_cancel.cancel();
    if let Some(handle) = state.embedded_daemon.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.join_handle).await;
    }
}

#[tokio::test]
async fn b0_4_unrelated_changes_keep_voice_choice_and_switching_source_takes_effect() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let tts_backend = |state: &DesktopAppState| {
        state
            .load_config_checked()
            .0
            .delivery
            .tts
            .as_ref()
            .and_then(|t| t.backend)
    };
    let set_locale = |state: &DesktopAppState, locale: &str| {
        change_config_core(state, |cfg| {
            cfg.ui.locale = Some(locale.to_owned());
            Ok(())
        })
        .expect("change an unrelated field");
    };

    let mut seeded = AppConfig::default();
    seeded.voice.selection_revision = 1;
    seeded.voice.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Tts,
        VoiceBinding::Profile {
            profile_id: "my-tts".to_owned(),
        },
    );
    seeded.delivery.tts = Some(kiki_dive_contract::delivery::TtsPatch {
        backend: Some(TtsBackendKind::VoiceHub),
        ..Default::default()
    });
    seeded.routing.speech = kiki_dive_runtime::config::RoleRoute::Named("voice-hub".to_owned());
    state.save_config(&seeded).expect("seed");

    // Another page changes its own field: the voice choice stays.
    set_locale(&state, "en-US");
    let after_unrelated = state.load_config_checked().0;
    assert_eq!(after_unrelated.ui.locale.as_deref(), Some("en-US"));
    assert_eq!(after_unrelated.voice, seeded.voice);
    assert_eq!(after_unrelated.routing.speech, seeded.routing.speech);
    assert_eq!(tts_backend(&state), Some(TtsBackendKind::VoiceHub));

    // Switching both sources off is saved although a selection has bumped the
    // revision since the page was opened, and later unrelated changes keep it.
    change_config_core(&state, |cfg| {
        cfg.voice.selection_revision = 2;
        Ok(())
    })
    .expect("a selection elsewhere");
    change_config_core(&state, |cfg| {
        cfg.delivery.tts.get_or_insert_with(Default::default).backend =
            Some(TtsBackendKind::Disabled);
        cfg.routing.speech = kiki_dive_runtime::config::RoleRoute::Named("disabled".to_owned());
        Ok(())
    })
    .expect("turn speech off");
    assert_eq!(tts_backend(&state), Some(TtsBackendKind::Disabled));
    set_locale(&state, "zh-CN");
    assert_eq!(tts_backend(&state), Some(TtsBackendKind::Disabled));
    let after_off = state.load_config_checked().0;
    assert_eq!(after_off.routing.speech.provider(), "disabled");
    assert_eq!(after_off.voice.selection_revision, 2);

    change_config_core(&state, |cfg| {
        cfg.delivery.tts.get_or_insert_with(Default::default).backend =
            Some(TtsBackendKind::OpenAiCompatible);
        Ok(())
    })
    .expect("switch to another source");
    set_locale(&state, "en-US");
    assert_eq!(tts_backend(&state), Some(TtsBackendKind::OpenAiCompatible));
}

#[tokio::test]
async fn turning_off_the_only_voice_choice_is_saved() {
    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;

    let mut seeded = AppConfig::default();
    seeded.voice.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Tts,
        VoiceBinding::SystemVoice { voice: None },
    );
    seeded.delivery.tts = Some(kiki_dive_contract::delivery::TtsPatch {
        backend: Some(TtsBackendKind::Winrt),
        ..Default::default()
    });
    state.save_config(&seeded).expect("seed");

    // Without its one binding, [voice] is back at its defaults.
    change_config_core(&state, |cfg| {
        cfg.voice = kiki_dive_runtime::config::VoiceConfig::default();
        cfg.delivery.tts.get_or_insert_with(Default::default).backend =
            Some(TtsBackendKind::Disabled);
        Ok(())
    })
    .expect("turn speech off");

    let saved = state.load_config_checked().0;
    assert_eq!(saved.voice, kiki_dive_runtime::config::VoiceConfig::default());
    assert_eq!(
        saved.delivery.tts.and_then(|tts| tts.backend),
        Some(TtsBackendKind::Disabled)
    );
}

#[tokio::test]
async fn switching_what_hears_the_user_takes_effect_while_listening() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cua_brain::key_ref::KeyRef;
    use kiki_dive_contract::voice_hub::MicRoute;
    use kiki_dive_runtime::config::ProviderConfig;
    use kiki_desktop_core::{
        commands::EmbeddedDaemonHandle,
        host::DesktopApp,
        voice_commands::{SpeechInputSource, save_voice_definition, set_speech_input_source_impl},
    };

    struct CountedMic(Arc<AtomicUsize>);

    impl AudioBackend for CountedMic {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(stream::pending())
        }

        fn play_24k(&self, _pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            Box::pin(async { Ok(()) })
        }

        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            Box::pin(async { Ok(()) })
        }

        fn is_playing(&self) -> bool {
            false
        }
    }

    let tmp = TempDir::new().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.auto_spawn_embedded_daemon = false;
    let mut cfg = AppConfig::default();
    cfg.audio_input.mic_mode = Some(kiki_dive_contract::MicMode::Continuous);
    cfg.providers.insert(
        "service".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some("http://127.0.0.1:9/v1".to_owned()),
            model: Some("whisper-1".to_owned()),
            ..Default::default()
        },
    );
    cfg.providers.insert(
        "locked".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some("http://127.0.0.1:9/v1".to_owned()),
            model: Some("whisper-1".to_owned()),
            api_key_env: Some(KeyRef::new("KIKI_TEST_KEY_THAT_IS_NOT_SET").expect("keyref")),
            ..Default::default()
        },
    );
    state.save_config(&cfg).expect("save config");
    let opened = Arc::new(AtomicUsize::new(0));
    let server =
        launch_embedded_daemon(cfg, tmp.path(), Arc::new(CountedMic(Arc::clone(&opened)))).await;
    *state.embedded_daemon.lock().await = Some(EmbeddedDaemonHandle {
        server: server.clone(),
        cancel: server.cancellation_token(),
        ipc_endpoint: state.ipc_endpoint.clone(),
        join_handle: spawn_ipc_server(state.ipc_endpoint.clone(), server.clone())
            .expect("spawn ipc server"),
    });
    save_voice_definition_impl(
        &state,
        None,
        SaveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "mine".to_owned(),
            provider: Some(make_echo_script_provider("mine", "mine")),
            source: None,
            expected_revision: None,
        },
        None,
    )
    .expect("save provider");
    server
        .set_assistant_power(true, Some(kiki_dive_contract::MicMode::Continuous), Some(false), true)
        .await
        .expect("power on");

    let local = SpeechInputSource::VoiceHub {
        binding: VoiceBinding::Profile {
            profile_id: "mine".to_owned(),
        },
        mic_route: MicRoute::SpeechText,
    };
    let service = SpeechInputSource::Provider {
        id: "service".to_owned(),
    };
    let locked = SpeechInputSource::Provider {
        id: "locked".to_owned(),
    };
    for (source, listens) in [
        (local.clone(), true),
        (service.clone(), true),
        (SpeechInputSource::Off, false),
        (service, true),
        (local.clone(), true),
        (SpeechInputSource::Off, false),
    ] {
        let before = opened.load(Ordering::SeqCst);
        let not_applied = set_speech_input_source_impl(&state, None, source.clone())
            .await
            .unwrap_or_else(|err| panic!("{source:?}: {err:?}"));
        assert_eq!(not_applied, Vec::<String>::new(), "{source:?}");
        let runtime = server.control().assistant_runtime().await.expect("runtime");
        assert_eq!(runtime.speech_listening, listens, "{source:?}");
        assert!(
            !listens || opened.load(Ordering::SeqCst) > before,
            "{source:?} hears nothing"
        );
    }

    // Saving the provider that listens has it listen as it is now.
    set_speech_input_source_impl(&state, None, local.clone())
        .await
        .expect("listen with the provider");
    let state = DesktopApp::new(state, tokio::runtime::Handle::current());
    let before = opened.load(Ordering::SeqCst);
    let saved = save_voice_definition(
        &state,
        SaveVoiceDefinitionRequest {
            kind: VoiceDefinitionKind::Provider,
            id: "mine".to_owned(),
            provider: Some(make_echo_script_provider("mine", "changed")),
            source: None,
            expected_revision: None,
        },
        Some("mine"),
    )
    .await
    .expect("save again");
    assert_eq!(saved.not_applied, Vec::<String>::new());
    assert!(opened.load(Ordering::SeqCst) > before, "still listens as before");
    let runtime = server.control().assistant_runtime().await.expect("runtime");
    assert!(runtime.speech_listening);

    // A service without its key is said to be the problem while it is chosen,
    // and no longer once something else is.
    let not_applied = set_speech_input_source_impl(&state, None, locked.clone())
        .await
        .expect("saved");
    assert_eq!(not_applied.len(), 1, "{not_applied:?}");
    assert!(not_applied[0].contains("密钥"), "{not_applied:?}");
    for (source, listens) in [
        (local, true),
        (locked, false),
        (SpeechInputSource::Off, false),
    ] {
        let has_no_key = matches!(&source, SpeechInputSource::Provider { .. });
        let not_applied = set_speech_input_source_impl(&state, None, source.clone())
            .await
            .unwrap_or_else(|err| panic!("{source:?}: {err:?}"));
        assert_eq!(!not_applied.is_empty(), has_no_key, "{source:?}: {not_applied:?}");
        let runtime = server.control().assistant_runtime().await.expect("runtime");
        assert_eq!(runtime.speech_listening, listens, "{source:?}");
    }

    server.cancellation_token().cancel();
    if let Some(handle) = state.embedded_daemon.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.join_handle).await;
    }
}

#[tokio::test]
async fn b0_3_slow_trial_load_disconnect_cancels_without_late_commit_or_disk_divergence() {
    use kiki_dive_contract::voice_hub::{
        CatalogEntryKind, DaemonVoiceApplyPayload, InstalledPackageReceipt, LayoutEntry,
        PackageOwnership, PackageRef, VerificationLevel,
    };
    use kiki_dive_runtime::models::voice::receipts::write_receipt_atomic;
    use kiki_desktop_core::commands::EmbeddedDaemonHandle;

    let tmp = TempDir::new().expect("tempdir");

    // Build a tiny standalone slow audio.cpp mock server executable with CREATE_NO_WINDOW:
    // reads `mock_ac.cfg` next to the binary for `delay_ms=<ms>` and `started=<path>`,
    // signals entry into the slow trial-load phase immediately by writing its PID to `started`,
    // then sleeps `delay_ms` before binding `--port` and serving 200 OK `/health`.
    let slow_src = tmp.path().join("slow_audiocpp_server.rs");
    let slow_exe = tmp.path().join(if cfg!(windows) {
        "audiocpp_server.exe"
    } else {
        "audiocpp_server"
    });
    std::fs::write(
        &slow_src,
        r##"
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn extract_model_id(config_path: &str) -> String {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return "mock-model".to_owned();
    };
    if let Some(pos) = text.find("\"id\"") {
        let rest = &text[pos + 4..];
        if let Some(colon) = rest.find(':') {
            let after_colon = rest[colon + 1..].trim_start();
            if let Some(stripped) = after_colon.strip_prefix('"') {
                if let Some(end) = stripped.find('"') {
                    return stripped[..end].to_owned();
                }
            }
        }
    }
    "mock-model".to_owned()
}

fn extract_port(config_path: &str) -> u16 {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return 0;
    };
    if let Some(pos) = text.find("\"port\"") {
        let rest = &text[pos + 6..];
        if let Some(colon) = rest.find(':') {
            let digits: String = rest[colon + 1..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            return digits.parse().unwrap_or(0);
        }
    }
    0
}

fn read_mock_cfg() -> (u64, Option<String>) {
    let mut delay_ms = 2500u64;
    let mut started = None;
    if let Ok(exe) = std::env::current_exe() {
        let cfg_path = exe.with_file_name("mock_ac.cfg");
        if let Ok(text) = std::fs::read_to_string(cfg_path) {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("delay_ms=") {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        delay_ms = ms;
                    }
                } else if let Some(v) = line.strip_prefix("started=") {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        started = Some(trimmed.to_owned());
                    }
                }
            }
        }
    }
    (delay_ms, started)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut port: u16 = 0;
    let mut config_path = String::new();
    let mut i = 1;
    while i < args.len() {
        if (args[i] == "--port" || args[i] == "-p") && i + 1 < args.len() {
            port = args[i + 1].parse().unwrap_or(0);
            i += 2;
            continue;
        }
        if (args[i] == "--config" || args[i] == "-c") && i + 1 < args.len() {
            config_path = args[i + 1].clone();
            i += 2;
            continue;
        }
        i += 1;
    }
    if port == 0 {
        port = extract_port(&config_path);
    }
    let model_id = extract_model_id(&config_path);
    let (delay_ms, started_path) = read_mock_cfg();
    if let Some(path) = started_path {
        let _ = std::fs::write(&path, format!("{}\n", std::process::id()));
    }
    std::thread::sleep(Duration::from_millis(delay_ms));
    if port == 0 {
        return;
    }
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else {
        return;
    };
    for stream in listener.incoming().flatten() {
        let mut s = stream;
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or("");
        let body = if first_line.contains("/openapi.json") {
            r#"{"openapi":"3.0.0","paths":{}}"#.to_owned()
        } else if first_line.contains("/v1/models") {
            format!(
                r#"{{"data":[{{"id":"{model_id}","configured":true,"task":"tts","backend":"cpu","device":0}}]}}"#
            )
        } else if first_line.contains("/v1/audio/voices") {
            r#"{"voices":["default"]}"#.to_owned()
        } else {
            r#"{"status":"ok","backend":"cpu","device":0}"#.to_owned()
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes());
        let _ = s.flush();
    }
}
"##,
    )
    .expect("write slow server src");
    let mut rustc_cmd = std::process::Command::new("rustc");
    rustc_cmd.arg(&slow_src).arg("-o").arg(&slow_exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        rustc_cmd.creation_flags(0x0800_0000);
    }
    let compile_out = rustc_cmd.output().expect("run rustc for slow audiocpp mock");
    assert!(
        compile_out.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&compile_out.stderr)
    );

    // Install mock audio.cpp runtime + model receipts under isolated config_dir.
    let runtime_dir = tmp.path().join("slow-ac-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let runtime_bin = runtime_dir.join(slow_exe.file_name().unwrap());
    std::fs::copy(&slow_exe, &runtime_bin).unwrap();
    let runtime_ref = PackageRef {
        id: "runtime:audio_cpp-cpu".to_owned(),
        revision: "v1".to_owned(),
        package_key: "default".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let mut rt_layout = BTreeMap::new();
    rt_layout.insert(
        "binary".to_owned(),
        LayoutEntry::Single(runtime_bin.file_name().unwrap().to_string_lossy().into_owned()),
    );
    write_receipt_atomic(
        tmp.path(),
        &InstalledPackageReceipt {
            package: runtime_ref.clone(),
            engine: "audio_cpp".to_owned(),
            kind: CatalogEntryKind::Runtime,
            name: "Slow Mock AudioCpp Runtime".to_owned(),
            ownership: PackageOwnership::Managed,
            verification_level: VerificationLevel::UpstreamDigest,
            installed_at_ms: 0,
            root_path: runtime_dir.to_string_lossy().into_owned(),
            total_bytes: 1024,
            expanded_bytes: 1024,
            files: Vec::new(),
            layout: rt_layout,
            dependencies: Vec::new(),
            runtime_ref: None,
            missing_runtime: false,
            source_summary: None,
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: None,
        },
    )
    .unwrap();

    let model_dir = tmp.path().join("slow-ac-model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("qwen3-tts-slow.gguf"), b"GGUF_MOCK_SLOW").unwrap();
    let model_ref = PackageRef {
        id: "audio_cpp:qwen3-tts-0.6b-slow".to_owned(),
        revision: "v1".to_owned(),
        package_key: "default".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let mut model_layout = BTreeMap::new();
    model_layout.insert(
        "model".to_owned(),
        LayoutEntry::Single("qwen3-tts-slow.gguf".to_owned()),
    );
    write_receipt_atomic(
        tmp.path(),
        &InstalledPackageReceipt {
            package: model_ref.clone(),
            engine: "audio_cpp".to_owned(),
            kind: CatalogEntryKind::Tts,
            name: "Slow Mock AudioCpp TTS".to_owned(),
            ownership: PackageOwnership::Managed,
            verification_level: VerificationLevel::UpstreamDigest,
            installed_at_ms: 0,
            root_path: model_dir.to_string_lossy().into_owned(),
            total_bytes: 16,
            expanded_bytes: 16,
            files: Vec::new(),
            layout: model_layout,
            dependencies: Vec::new(),
            runtime_ref: Some(runtime_ref.clone()),
            missing_runtime: false,
            source_summary: None,
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: None,
        },
    )
    .unwrap();

    // Launch embedded daemon powered ON.
    let mut state_raw = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state_raw.auto_spawn_embedded_daemon = false;
    let state = Arc::new(state_raw);
    let mut cfg = AppConfig::default();
    cfg.audio_input.mic_mode = Some(kiki_dive_contract::MicMode::Continuous);
    state.save_config(&cfg).expect("save config");

    let mock_cfg_path = runtime_dir.join("mock_ac.cfg");
    let started_phase1 = tmp.path().join("slow_trial_phase1.started");
    let started_phase2 = tmp.path().join("slow_trial_phase2.started");
    std::fs::write(
        &mock_cfg_path,
        format!("delay_ms=2500\nstarted={}\n", started_phase1.display()),
    )
    .expect("write phase1 mock_ac.cfg");

    let server = launch_embedded_daemon(cfg, tmp.path(), Arc::new(SilentAudioBackend)).await;
    let daemon_cancel = server.cancellation_token();
    let daemon_join =
        spawn_ipc_server(state.ipc_endpoint.clone(), server.clone()).expect("spawn ipc server");
    {
        let mut slot = state.embedded_daemon.lock().await;
        *slot = Some(EmbeddedDaemonHandle {
            server: server.clone(),
            cancel: daemon_cancel.clone(),
            ipc_endpoint: state.ipc_endpoint.clone(),
            join_handle: daemon_join,
        });
    }

    let ipc = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(5));
    let on_resp = kiki_dive_runtime::daemon::DaemonIpc::request(
        &ipc,
        IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(kiki_dive_contract::MicMode::Continuous),
            system_audio: Some(false),
            enable_byok_background: Some(false),
        },
    )
    .await
    .expect("power on");
    assert!(matches!(on_resp, IpcResponse::AssistantPowerState { active: true, .. }));

    // Establish valid active baseline binding (NativeEngine, rev 1) on both daemon and disk.
    let baseline = select_voice_model_impl(
        &state,
        None,
        SelectVoiceModelRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::NativeEngine,
            mic_route: None,
            expected_selection_revision: 0,
            request_id: "req-baseline".to_owned(),
        },
    )
    .await
    .expect("select baseline");
    assert_eq!(baseline.status, SelectVoiceStatus::Active);
    let baseline_rev = baseline.selection_revision;

    // 1. Send slow VoiceApply over a short-timeout IPC client (700ms) so the slow audio.cpp
    //    trial load definitely spawns and writes `started_phase1`, then the client disconnects
    //    well before the 2500ms startup completes.
    let short_ipc =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_millis(700));
    let timed_out = kiki_dive_runtime::daemon::DaemonIpc::request(
        &short_ipc,
        IpcRequest::VoiceApply(DaemonVoiceApplyPayload {
            config_dir_id: tmp.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: baseline_rev + 1,
            operation_id: "op-slow-disconnect".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Package {
                package: model_ref.clone(),
                runtime: Some(runtime_ref.clone()),
                options: BTreeMap::new(),
            },
            mic_route: None,
        }),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "short-timeout client must disconnect before the 2500ms slow trial load completes"
    );
    assert!(
        started_phase1.exists(),
        "B0-3: fixture server must have actually entered slow trial load before client disconnect"
    );

    // Wait past the 2500ms slow server startup window and independently inspect daemon + disk:
    // daemon MUST have cancelled the trial load on disconnect and NEVER late-committed rev+1.
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let inspected = kiki_dive_runtime::daemon::DaemonIpc::request(&ipc, IpcRequest::VoiceInspect)
        .await
        .expect("inspect after slow disconnect");
    let IpcResponse::VoiceState(snapshot) = inspected else {
        panic!("expected VoiceState, got {inspected:?}");
    };
    assert_eq!(
        snapshot.selection_revision, baseline_rev,
        "B0-3: disconnected slow trial load MUST NOT late-commit a higher selection_revision"
    );
    let tts_slot = snapshot
        .bindings
        .iter()
        .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Tts)
        .expect("All:Tts slot present");
    assert_eq!(
        tts_slot.active,
        VoiceBinding::NativeEngine,
        "B0-3: disconnected slow trial load must preserve previous active binding"
    );
    let disk_cfg = state.load_config_checked().0;
    assert_eq!(disk_cfg.voice.selection_revision, baseline_rev);
    assert_eq!(
        disk_cfg.voice.desired_binding(VoiceScope::All, VoiceSlot::Tts),
        VoiceBinding::NativeEngine
    );

    // 2. Positive control crossing the old 10s cap + concurrent settings save during trial load:
    //    - Set mock startup delay to 10.5s (> old 10s IPC timeout cap);
    //    - Once `started_phase2` confirms the trial load is in flight, concurrently save
    //      `audio_input.mic_mode = Off` (simulating a user muting mic from the assistant bar
    //      during a slow local model load);
    //    - Verify `select_voice_model_impl` succeeds past 10s AND the merged short write
    //      preserves `mic_mode = Off` without clobbering it with a stale pre-load snapshot.
    std::fs::write(
        &mock_cfg_path,
        format!("delay_ms=10500\nstarted={}\n", started_phase2.display()),
    )
    .expect("write phase2 mock_ac.cfg");

    let state_for_select = Arc::clone(&state);
    let model_ref_for_select = model_ref.clone();
    let runtime_ref_for_select = runtime_ref.clone();
    let select_started_at = Instant::now();
    let select_task = tokio::spawn(async move {
        select_voice_model_impl(
            &state_for_select,
            None,
            SelectVoiceModelRequest {
                scope: VoiceScope::All,
                slot: VoiceSlot::Tts,
                binding: VoiceBinding::Package {
                    package: model_ref_for_select,
                    runtime: Some(runtime_ref_for_select),
                    options: BTreeMap::new(),
                },
                mic_route: None,
                expected_selection_revision: baseline_rev,
                request_id: "req-slow-ok-10.5s".to_owned(),
            },
        )
        .await
    });

    // Wait for the slow audio.cpp trial load to actually start before performing the concurrent save.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !started_phase2.exists() {
        assert!(
            Instant::now() < start_deadline,
            "phase 2 slow audio.cpp fixture never entered trial load"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(
        state.load_config_checked().0.audio_input.mic_mode,
        Some(kiki_dive_contract::MicMode::Continuous)
    );
    change_config_core(&state, |cfg| {
        cfg.audio_input.mic_mode = Some(kiki_dive_contract::MicMode::Off);
        Ok(())
    })
    .expect("concurrent mic Off save");
    assert_eq!(
        state.load_config_checked().0.audio_input.mic_mode,
        Some(kiki_dive_contract::MicMode::Off),
        "precondition: concurrent mic Off save persisted to disk during slow trial load"
    );

    let ok_slow = select_task
        .await
        .expect("select task join")
        .expect("slow 10.5s package select succeeds past old 10s cap");
    assert!(
        select_started_at.elapsed() >= Duration::from_secs(10),
        "B0-3: phase 2 must genuinely cross the old 10s cap, elapsed={:?}",
        select_started_at.elapsed()
    );
    assert_eq!(ok_slow.status, SelectVoiceStatus::Active);
    assert_eq!(ok_slow.selection_revision, baseline_rev + 1);
    let disk_after_ok = state.load_config_checked().0;
    assert_eq!(disk_after_ok.voice.selection_revision, baseline_rev + 1);
    assert_eq!(
        disk_after_ok.voice.desired_binding(VoiceScope::All, VoiceSlot::Tts),
        VoiceBinding::Package {
            package: model_ref,
            runtime: Some(runtime_ref),
            options: BTreeMap::new(),
        }
    );
    assert_eq!(
        disk_after_ok.audio_input.mic_mode,
        Some(kiki_dive_contract::MicMode::Off),
        "B0-3: slow trial-load persistence must merge into latest disk config and preserve concurrent mic Off save"
    );

    // Clean teardown.
    daemon_cancel.cancel();
    if let Some(handle) = state.embedded_daemon.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.join_handle).await;
    }
}
