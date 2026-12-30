//! What the voice page changes, as the user sees it afterwards. No daemon runs
//! here and nothing makes a sound.

#![cfg(feature = "voice-hub")]

use std::{collections::BTreeMap, fs, path::Path};

use kiki_dive_contract::{
    TtsBackendKind, TtsProfileConfig,
    delivery::TtsPatch,
    voice_hub::{
        CatalogEntryKind, CustomProviderKind, DeleteOutcome, DeleteVoiceModelRequest,
        HttpBodySpec, HttpResponseSpec, HttpSpec, HttpTlsSpec, InstalledPackageReceipt, MicRoute,
        PackageOwnership, PackageRef, RemoveVoiceDefinitionRequest, SaveVoiceDefinitionRequest,
        ScriptAudioFormat, ScriptAudioVia, ScriptInputMode, ScriptLaunch, ScriptOutputSpec,
        ScriptSpec, SelectVoiceModelRequest, SetVoiceResidencyRequest, VerificationLevel,
        VoiceBinding, VoiceDefinitionKind, VoiceProviderDefinition, VoiceResidencyAction,
        VoiceScope, VoiceSlot, VoiceSlotPhase,
    },
};
use kiki_dive_runtime::{
    config::{AppConfig, ProviderConfig, SpeechEotConfig},
    models::{tts::WinRtTts, voice::receipts::write_receipt_atomic},
};
use futures::FutureExt;
use kiki_desktop_core::{
    commands::{DesktopAppState, change_config_core},
    host::{DesktopApp, DesktopEvent, DesktopEvents, Received},
    voice_commands::{
        SpeechInputSource, SpeechOutputSource, SpeechTiming, delete_voice_model,
        fetch_voice_state, remove_speech_service, remove_voice_definition, restore_speech_service,
        restore_voice_definition, save_voice_definition, select_voice_model,
        set_speech_input_source, set_speech_output_source, set_voice_residency,
        set_wake_words, voice_model_users,
    },
    voice_models::catalog::HOST_TARGET,
};
use tempfile::TempDir;

struct Desk {
    app: DesktopApp,
    dir: TempDir,
}

impl Desk {
    fn new(cfg: &AppConfig) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        state.auto_spawn_embedded_daemon = false;
        state.save_config(cfg).expect("seed");
        Self {
            app: DesktopApp::new(state, tokio::runtime::Handle::current()),
            dir,
        }
    }

    fn cfg(&self) -> AppConfig {
        let (cfg, _, err) = self.app.load_config_checked();
        assert_eq!(err, None);
        cfg
    }
}

fn profile(id: &str) -> VoiceBinding {
    VoiceBinding::Profile {
        profile_id: id.to_owned(),
    }
}

fn hub(id: &str) -> SpeechOutputSource {
    SpeechOutputSource::VoiceHub {
        binding: profile(id),
    }
}

fn script_provider(id: &str, slot: VoiceSlot) -> SaveVoiceDefinitionRequest {
    SaveVoiceDefinitionRequest {
        kind: VoiceDefinitionKind::Provider,
        id: id.to_owned(),
        expected_revision: None,
        provider: Some(VoiceProviderDefinition {
            id: id.to_owned(),
            name: id.to_owned(),
            slot,
            kind: CustomProviderKind::Script,
            script: Some(ScriptSpec {
                launch: ScriptLaunch::Argv {
                    program: "true".to_owned(),
                    args: Vec::new(),
                },
                cwd: None,
                env: BTreeMap::new(),
                inherit_env: true,
                timeout_ms: 1_000,
                input: match slot {
                    VoiceSlot::Tts => ScriptInputMode::StdinText,
                    _ => ScriptInputMode::StdinWav,
                },
                output: match slot {
                    VoiceSlot::Tts => ScriptOutputSpec::Audio {
                        via: ScriptAudioVia::Stdout,
                        format: ScriptAudioFormat::Wav,
                        streaming: false,
                        sample_rate_hz: None,
                        channels: None,
                        sample_format: None,
                    },
                    _ => ScriptOutputSpec::Text,
                },
            }),
            http: None,
            idle_unload_secs: 0,
        }),
        source: None,
    }
}

fn service(endpoint: &str) -> TtsProfileConfig {
    TtsProfileConfig {
        backend: TtsBackendKind::OpenAiCompatible,
        endpoint: Some(endpoint.to_owned()),
        model: Some("tts-1".to_owned()),
        voice: Some("alloy".to_owned()),
        ..Default::default()
    }
}

fn install(dir: &Path, id: &str, kind: CatalogEntryKind) -> PackageRef {
    let package = PackageRef {
        id: id.to_owned(),
        revision: "1".to_owned(),
        package_key: "default".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let root = dir.join("voice/packages").join(id.replace(':', "-"));
    fs::create_dir_all(&root).expect("package dir");
    fs::write(root.join("model.gguf"), b"weights").expect("model");
    write_receipt_atomic(
        dir,
        &InstalledPackageReceipt {
            package: package.clone(),
            engine: "transcribe_cpp".to_owned(),
            kind,
            name: id.to_owned(),
            ownership: PackageOwnership::Managed,
            verification_level: VerificationLevel::UpstreamDigest,
            installed_at_ms: 0,
            root_path: root.to_string_lossy().into_owned(),
            total_bytes: 7,
            expanded_bytes: 7,
            files: Vec::new(),
            layout: BTreeMap::new(),
            dependencies: Vec::new(),
            runtime_ref: None,
            missing_runtime: false,
            source_summary: None,
            needs_relocate: false,
            pending_cleanup: false,
            probed_capabilities: None,
        },
    )
    .expect("receipt");
    package
}

#[tokio::test]
async fn one_thing_reads_aloud_at_a_time() {
    let mut cfg = AppConfig::default();
    cfg.tts_profiles
        .insert("cloud".to_owned(), service("https://tts.example.com/v1"));
    let desk = Desk::new(&cfg);
    for id in ["mine", "other"] {
        save_voice_definition(&desk.app, script_provider(id, VoiceSlot::Tts), None)
            .await
            .expect("save provider");
    }
    assert_eq!(SpeechOutputSource::of(&desk.cfg()), SpeechOutputSource::Off);

    set_speech_output_source(&desk.app, hub("mine")).await.expect("local voice");
    assert_eq!(SpeechOutputSource::of(&desk.cfg()), hub("mine"));

    // An older choice for one kind of conversation only must not live on.
    change_config_core(&desk.app, |cfg| {
        cfg.voice.set_desired_binding(VoiceScope::Chat, VoiceSlot::Tts, profile("other"));
        Ok(())
    })
    .expect("narrower choice");
    let cloud = SpeechOutputSource::Service {
        profile: "cloud".to_owned(),
    };
    set_speech_output_source(&desk.app, cloud.clone()).await.expect("service");
    let cfg = desk.cfg();
    assert_eq!(SpeechOutputSource::of(&cfg), cloud);
    for scope in [VoiceScope::All, VoiceScope::Chat, VoiceScope::Skydive] {
        assert_eq!(cfg.voice.desired_binding(scope, VoiceSlot::Tts), VoiceBinding::Disabled);
    }

    for source in [
        hub("gone"),
        SpeechOutputSource::Service {
            profile: "gone".to_owned(),
        },
    ] {
        set_speech_output_source(&desk.app, source)
            .await
            .expect_err("nothing like that exists");
        assert_eq!(SpeechOutputSource::of(&desk.cfg()), cloud, "the choice in use stays");
    }

    set_speech_output_source(&desk.app, hub("other")).await.expect("back to a local voice");
    assert_eq!(SpeechOutputSource::of(&desk.cfg()), hub("other"));
    set_speech_output_source(&desk.app, SpeechOutputSource::Off).await.expect("off");
    let cfg = desk.cfg();
    assert_eq!(SpeechOutputSource::of(&cfg), SpeechOutputSource::Off);
    assert_eq!(
        cfg.delivery.tts.and_then(|tts| tts.backend),
        Some(TtsBackendKind::Disabled)
    );
}

#[tokio::test]
async fn a_voice_this_computer_cannot_play_is_refused_with_the_reason() {
    if WinRtTts::is_supported_in_build() {
        return;
    }
    let desk = Desk::new(&AppConfig::default());
    let refused = set_speech_output_source(
        &desk.app,
        SpeechOutputSource::SystemVoice { voice: None },
    )
    .await
    .expect_err("there is no such voice here");
    assert!(
        ["unsupported_platform", "not_compiled"].contains(&refused.code.as_str()),
        "{refused:?}"
    );
    assert!(!refused.message.is_empty());
    assert_eq!(desk.cfg(), AppConfig::default());
}

#[tokio::test]
async fn one_thing_hears_the_user_at_a_time() {
    let mut cfg = AppConfig::default();
    cfg.providers.insert(
        "cloud".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some("https://asr.example.com/v1".to_owned()),
            model: Some("whisper-1".to_owned()),
            ..Default::default()
        },
    );
    let desk = Desk::new(&cfg);
    save_voice_definition(&desk.app, script_provider("mine", VoiceSlot::Asr), None)
        .await
        .expect("save provider");
    let mine = SpeechInputSource::VoiceHub {
        binding: profile("mine"),
        mic_route: MicRoute::SpeechText,
    };
    let cloud = SpeechInputSource::Provider {
        id: "cloud".to_owned(),
    };
    for source in [
        mine.clone(),
        cloud.clone(),
        mine.clone(),
        SpeechInputSource::EngineAudio,
        cloud.clone(),
        SpeechInputSource::Off,
        SpeechInputSource::EngineAudio,
        mine,
        SpeechInputSource::Off,
    ] {
        set_speech_input_source(&desk.app, source.clone())
            .await
            .unwrap_or_else(|err| panic!("{source:?}: {err:?}"));
        assert_eq!(SpeechInputSource::of(&desk.cfg()), source);
    }
    set_speech_input_source(&desk.app, cloud.clone()).await.expect("service");
    set_speech_input_source(
        &desk.app,
        SpeechInputSource::Provider {
            id: "gone".to_owned(),
        },
    )
    .await
    .expect_err("no such service");
    assert_eq!(SpeechInputSource::of(&desk.cfg()), cloud);
}

#[tokio::test]
async fn a_model_in_use_says_where_and_can_be_turned_off_to_delete_it() {
    let desk = Desk::new(&AppConfig::default());
    let model = install(desk.dir.path(), "url:second-pass", CatalogEntryKind::Asr);
    change_config_core(&desk.app, |cfg| {
        cfg.voice.set_desired_binding(
            VoiceScope::All,
            VoiceSlot::Refiner,
            VoiceBinding::Package {
                package: model.clone(),
                runtime: None,
                options: BTreeMap::new(),
            },
        );
        cfg.ui.locale = Some("en-US".to_owned());
        Ok(())
    })
    .expect("used for the second pass");

    let users = voice_model_users(&desk.app, &model);
    assert_eq!(users.slots, [(VoiceScope::All, VoiceSlot::Refiner)]);
    assert!(users.packages.is_empty());

    let delete = |disable_slot| DeleteVoiceModelRequest {
        package: model.clone(),
        replace_with: None,
        disable_slot,
        expected_selection_revision: desk.cfg().voice.selection_revision,
    };
    let kept = delete_voice_model(&desk.app, delete(false)).await.expect("asked");
    assert_eq!(kept.outcome, DeleteOutcome::RetainedByReferences);
    assert_eq!(voice_model_users(&desk.app, &model), users);

    let gone = delete_voice_model(&desk.app, delete(true)).await.expect("deleted");
    assert_eq!(gone.outcome, DeleteOutcome::Removed, "{:?}", gone.message);
    let cfg = desk.cfg();
    assert_eq!(
        cfg.voice.desired_binding(VoiceScope::All, VoiceSlot::Refiner),
        VoiceBinding::Disabled
    );
    assert_eq!(cfg.ui.locale.as_deref(), Some("en-US"));
    assert_eq!(voice_model_users(&desk.app, &model), Default::default());
}

#[tokio::test]
async fn an_idle_time_that_could_not_be_saved_is_an_error() {
    let desk = Desk::new(&AppConfig::default());
    let broken = "[voice\nselection_revision = ";
    let path = desk.app.config_path();
    fs::write(&path, broken).expect("break the file");

    set_voice_residency(
        &desk.app,
        SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::SetTtl,
            idle_unload_secs: Some(60),
        },
    )
    .await
    .expect_err("nothing was saved");
    assert_eq!(fs::read_to_string(&path).expect("read"), broken);
}

#[tokio::test]
async fn unloading_with_nothing_running_does_not_claim_a_pause() {
    let desk = Desk::new(&AppConfig::default());
    save_voice_definition(&desk.app, script_provider("mine", VoiceSlot::Asr), None)
        .await
        .expect("save");
    let source = SpeechInputSource::VoiceHub {
        binding: profile("mine"),
        mic_route: MicRoute::SpeechText,
    };
    set_speech_input_source(&desk.app, source).await.expect("choose");
    let done = set_voice_residency(
        &desk.app,
        SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        },
    )
    .await
    .expect("nothing to unload");
    assert!(done.confirmed);
    assert!(!done.slot_state.resident);
    assert_eq!(done.slot_state.phase, VoiceSlotPhase::Unloaded);
    let shown = fetch_voice_state(&desk.app).await;
    let slot = shown
        .bindings
        .iter()
        .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Asr)
        .expect("slot");
    assert_eq!(slot.phase, done.slot_state.phase);
}

fn config_changes(events: &mut DesktopEvents) -> usize {
    let mut count = 0;
    while let Some(Some(Received::Event(event))) = events.recv().now_or_never() {
        count += usize::from(matches!(*event, DesktopEvent::ConfigChanged(_)));
    }
    count
}

#[tokio::test]
async fn every_change_of_the_settings_is_announced() {
    let desk = Desk::new(&AppConfig::default());
    let model = install(desk.dir.path(), "url:announced", CatalogEntryKind::Asr);
    let mut events = desk.app.subscribe();
    let request = SelectVoiceModelRequest {
        request_id: String::new(),
        scope: VoiceScope::All,
        slot: VoiceSlot::Refiner,
        binding: VoiceBinding::Package {
            package: model.clone(),
            runtime: None,
            options: BTreeMap::new(),
        },
        expected_selection_revision: 0,
        mic_route: None,
    };
    // An engine that is not in this build cannot be chosen, so by hand.
    if select_voice_model(&desk.app, request.clone()).await.is_ok() {
        assert_eq!(config_changes(&mut events), 1, "select");
    } else {
        change_config_core(&desk.app, |cfg| {
            cfg.voice
                .set_desired_binding(request.scope, request.slot, request.binding);
            Ok(())
        })
        .expect("choose by hand");
    }
    set_voice_residency(
        &desk.app,
        SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Refiner,
            action: VoiceResidencyAction::SetTtl,
            idle_unload_secs: Some(60),
        },
    )
    .await
    .expect("idle time");
    assert_eq!(config_changes(&mut events), 1, "idle time");
    let gone = delete_voice_model(
        &desk.app,
        DeleteVoiceModelRequest {
            package: model,
            replace_with: None,
            disable_slot: true,
            expected_selection_revision: desk.cfg().voice.selection_revision,
        },
    )
    .await
    .expect("delete");
    assert_eq!(gone.outcome, DeleteOutcome::Removed, "{:?}", gone.message);
    assert_eq!(config_changes(&mut events), 1, "delete");
}

#[tokio::test]
async fn what_stands_in_for_the_daemon_follows_the_settings() {
    let desk = Desk::new(&AppConfig::default());
    for (id, url) in [
        ("away", "https://asr.example.com/v1"),
        ("here", "http://127.0.0.1:9/v1"),
    ] {
        let mut request = script_provider(id, VoiceSlot::Asr);
        if let Some(provider) = &mut request.provider {
            provider.kind = CustomProviderKind::Http;
            provider.script = None;
            provider.http = Some(HttpSpec {
                preset: None,
                method: "POST".to_owned(),
                endpoint: url.to_owned(),
                headers: Vec::new(),
                model: None,
                voice: None,
                body: HttpBodySpec::Multipart {
                    file_field: "file".to_owned(),
                    file_format: ScriptAudioFormat::Wav,
                    fields: BTreeMap::new(),
                },
                extra_json: None,
                response: HttpResponseSpec::Text,
                timeout_ms: 1_000,
                tls: HttpTlsSpec::default(),
                proxy: None,
                redirects: None,
            });
        }
        save_voice_definition(&desk.app, request, None).await.expect("save");
    }
    // As after a self-test.
    desk.app.fallback_voice_runtime();
    let hears = |id: &str| SpeechInputSource::VoiceHub {
        binding: profile(id),
        mic_route: MicRoute::SpeechText,
    };
    let slot = async || {
        fetch_voice_state(&desk.app)
            .await
            .bindings
            .into_iter()
            .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Asr)
            .expect("slot")
    };

    set_speech_input_source(&desk.app, hears("away")).await.expect("choose");
    assert_eq!(slot().await.desired, profile("away"));
    assert_eq!(slot().await.error, None);

    set_wake_words(&desk.app, true, vec!["小基".to_owned()])
        .await
        .expect("wake words on");
    let conflict = slot().await.error.expect("audio would leave this computer");
    assert_eq!(conflict.code, "wake_requires_local_asr");

    set_speech_input_source(&desk.app, hears("here")).await.expect("choose");
    assert_eq!(slot().await.desired, profile("here"));
    assert_eq!(slot().await.error, None);
}

#[tokio::test]
async fn saving_under_another_id_makes_a_second_one() {
    let desk = Desk::new(&AppConfig::default());
    let first = save_voice_definition(&desk.app, script_provider("first", VoiceSlot::Asr), None)
        .await
        .expect("save");

    // The form still holds the revision it was opened with.
    let renamed = SaveVoiceDefinitionRequest {
        expected_revision: Some(first.record.revision),
        ..script_provider("second", VoiceSlot::Asr)
    };
    let second = save_voice_definition(&desk.app, renamed.clone(), Some("first"))
        .await
        .expect("a new id is a new provider")
        .record;
    assert_eq!((second.id.as_str(), second.revision), ("second", 1));

    let taken = save_voice_definition(&desk.app, renamed, Some("first"))
        .await
        .expect_err("the id is taken now");
    assert_eq!(taken.message, "已经有标识为「second」的配置，请换一个标识。");
}

#[tokio::test]
async fn deleting_a_provider_can_be_undone() {
    let desk = Desk::new(&AppConfig::default());
    let saved = save_voice_definition(&desk.app, script_provider("mine", VoiceSlot::Asr), None)
        .await
        .expect("save");
    let request = RemoveVoiceDefinitionRequest {
        kind: VoiceDefinitionKind::Provider,
        id: "mine".to_owned(),
    };
    let removed = remove_voice_definition(&desk.app, request.clone()).await.expect("delete");
    assert!(removed.result.removed);
    let back = restore_voice_definition(&desk.app, removed.record.expect("what was deleted"))
        .await
        .expect("undo");
    assert_eq!(back.provider, saved.record.provider);

    let removed = remove_voice_definition(&desk.app, request).await.expect("delete again");
    save_voice_definition(&desk.app, script_provider("mine", VoiceSlot::Tts), None)
        .await
        .expect("another one under the id");
    restore_voice_definition(&desk.app, removed.record.expect("what was deleted"))
        .await
        .expect_err("undoing does not overwrite the new one");
}

#[tokio::test]
async fn deleting_a_speech_service_can_be_undone() {
    let mut cfg = AppConfig::default();
    cfg.tts_profiles
        .insert("cloud".to_owned(), service("https://tts.example.com/v1"));
    cfg.delivery.tts = Some(TtsPatch {
        backend: Some(TtsBackendKind::OpenAiCompatible),
        profile: Some("cloud".to_owned()),
        ..Default::default()
    });
    let desk = Desk::new(&cfg);
    let in_use = SpeechOutputSource::of(&desk.cfg());

    let removed = remove_speech_service(&desk.app, "cloud".to_owned()).await.expect("delete");
    let without = desk.cfg();
    assert!(without.tts_profiles.is_empty());
    assert_eq!(SpeechOutputSource::of(&without), SpeechOutputSource::Off);

    restore_speech_service(&desk.app, removed).await.expect("undo");
    let back = desk.cfg();
    assert_eq!(back.tts_profiles, cfg.tts_profiles);
    assert_eq!(SpeechOutputSource::of(&back), in_use);
}

#[tokio::test]
async fn timings_that_defeat_each_other_are_refused() {
    let desk = Desk::new(&AppConfig::default());
    let good = SpeechTiming {
        early_asr_ms: 300,
        min_silence_ms: 700,
        min_speech_ms: 250,
    };
    let save = |timing: SpeechTiming| {
        change_config_core(&desk.app, |cfg| {
            cfg.control.early_asr_ms = timing.early_asr_ms;
            cfg.control.min_silence_ms = timing.min_silence_ms;
            cfg.control.min_speech_ms = timing.min_speech_ms;
            SpeechTiming::of(cfg).check()
        })
    };
    save(good).expect("save");
    let refused = save(SpeechTiming {
        min_silence_ms: 200,
        ..good
    })
    .expect_err("recognition would never start early");
    assert!(refused.contains("300 毫秒") && refused.contains("200 毫秒"), "{refused}");
    assert_eq!(SpeechTiming::of(&desk.cfg()), good);
}

#[tokio::test]
async fn wake_words_allow_remote_speech_eot_and_still_reject_blank_words() {
    let mut cfg = AppConfig::default();
    cfg.control.speech_eot = Some(SpeechEotConfig {
        enabled: true,
        endpoint: Some("https://eot.example.com".to_owned()),
        ..Default::default()
    });
    let desk = Desk::new(&cfg);
    set_wake_words(&desk.app, true, vec![" 小基 ".to_owned(), String::new()])
        .await
        .expect("remote speech_eot endpoint must not block enabling wake words");
    assert!(desk.cfg().control.wake_enabled);
    assert_eq!(desk.cfg().control.wake_words, ["小基"]);
    set_wake_words(&desk.app, true, vec![" ".to_owned()])
        .await
        .expect_err("nothing to listen for");
}

#[tokio::test]
async fn split_lexicon_no_daemon_rejects_legacy_huayan_preserves_config_and_allows_kokoro() {
    use kiki_dive_contract::voice_hub::{LayoutEntry, VoiceHostKind};
    use kiki_dive_runtime::models::voice::runtime::VoiceRuntime;
    use kiki_desktop_core::voice_commands::{
        package_usability_error, set_speech_output_source_impl,
    };

    // Seed real on-disk config with Chat = SystemVoice and NO running daemon.
    let mut seed = AppConfig::default();
    seed.voice.set_desired_binding(
        VoiceScope::Chat,
        VoiceSlot::Tts,
        VoiceBinding::SystemVoice { voice: None },
    );
    let desk = Desk::new(&seed);
    let config_dir = desk.dir.path().to_path_buf();

    // Write pre-existing legacy espeak-only `huayan` package & receipt on disk.
    let huayan_dir = config_dir.join("voice/packages/legacy-huayan");
    fs::create_dir_all(huayan_dir.join("espeak-ng-data")).unwrap();
    fs::write(huayan_dir.join("zh_CN-huayan-medium.onnx"), b"legacy-weights").unwrap();
    fs::write(
        huayan_dir.join("zh_CN-huayan-medium.onnx.json"),
        br#"{"phoneme_type":"espeak","espeak":{"voice":"cmn"}}"#,
    )
    .unwrap();
    fs::write(huayan_dir.join("tokens.txt"), b"a 1\n").unwrap();
    fs::write(huayan_dir.join("espeak-ng-data/phontab"), b"legacy-espeak").unwrap();
    let huayan_pkg = PackageRef {
        id: "sherpa:piper-zh_CN-huayan-medium".to_owned(),
        revision: "vits-piper-zh_CN-huayan-medium".to_owned(),
        package_key: "default".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let huayan_receipt = InstalledPackageReceipt {
        package: huayan_pkg.clone(),
        engine: "sherpa".to_owned(),
        kind: CatalogEntryKind::Tts,
        name: "Piper 中文 huayan-medium".to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: huayan_dir.to_string_lossy().into_owned(),
        total_bytes: 32,
        expanded_bytes: 32,
        files: Vec::new(),
        layout: BTreeMap::from([
            ("model".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx".into())),
            ("config".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx.json".into())),
            ("tokens".to_owned(), LayoutEntry::Single("tokens.txt".into())),
            ("espeak".to_owned(), LayoutEntry::Single("espeak-ng-data".into())),
        ]),
        dependencies: Vec::new(),
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: None,
    };
    write_receipt_atomic(&config_dir, &huayan_receipt).unwrap();
    assert!(
        package_usability_error(&huayan_receipt).is_some(),
        "UI package usability check must flag legacy huayan"
    );

    // 1. Selecting legacy `huayan` through the real desktop no-daemon entry point MUST fail
    //    without bumping revision or clearing Chat's SystemVoice binding!
    let huayan_binding = VoiceBinding::Package {
        package: huayan_pkg.clone(),
        runtime: None,
        options: BTreeMap::new(),
    };
    let err = set_speech_output_source_impl(
        &desk.app,
        None,
        SpeechOutputSource::VoiceHub {
            binding: huayan_binding.clone(),
        },
    )
    .await
    .expect_err("no-daemon desktop selection must reject legacy espeak-only huayan");
    assert_eq!(err.code, "unsupported_package");

    // Reopen fresh DesktopAppState from disk to verify nothing was overwritten.
    let mut reopened_state = DesktopAppState::with_config_dir(config_dir.clone());
    reopened_state.auto_spawn_embedded_daemon = false;
    let (reread, _, load_err) = reopened_state.load_config_checked();
    assert_eq!(load_err, None);
    assert_eq!(reread.voice.selection_revision, 0);
    assert_eq!(
        reread.voice.desired_binding(VoiceScope::All, VoiceSlot::Tts),
        VoiceBinding::Disabled
    );
    assert_eq!(
        reread.voice.desired_binding(VoiceScope::Chat, VoiceSlot::Tts),
        VoiceBinding::SystemVoice { voice: None },
        "failed selection must not clear other scopes"
    );

    // 2. Pre-upgrade disk config that already points at `huayan` stays readable, allows unrelated
    //    settings edits, and NEVER reports `Active` on cold-On or Off->On restart.
    change_config_core(&desk.app, |cfg| {
        cfg.voice
            .set_desired_binding(VoiceScope::All, VoiceSlot::Tts, huayan_binding.clone());
        Ok(())
    })
    .unwrap();
    set_wake_words(&desk.app, true, vec!["小基".to_owned()])
        .await
        .expect("unrelated settings edit must still succeed with legacy huayan on disk");
    let persisted = desk.cfg();
    assert_eq!(
        persisted.voice.desired_binding(VoiceScope::All, VoiceSlot::Tts),
        huayan_binding
    );
    let rt = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &persisted.voice,
        VoiceHostKind::Embedded,
        true,
    );
    let cold_tts = rt
        .snapshot()
        .bindings
        .into_iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(cold_tts.active, VoiceBinding::Disabled);
    assert_eq!(cold_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        cold_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("unsupported_package")
    );
    rt.set_power_state(false, 2);
    let back_on = rt.set_power_state(true, 3);
    let on_tts = back_on
        .bindings
        .into_iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(on_tts.active, VoiceBinding::Disabled);
    assert_eq!(on_tts.phase, VoiceSlotPhase::Error);
    rt.set_power_state(false, 4);

    // 3. Valid Kokoro FP32 package on disk selects cleanly with no daemon, persists revision,
    //    and activates cleanly on cold-On.
    let kokoro_dir = config_dir.join("voice/packages/kokoro-fp32");
    fs::create_dir_all(&kokoro_dir).unwrap();
    for f in ["model.onnx", "voices.bin", "tokens.txt", "lexicon-zh.txt", "lexicon-us-en.txt"] {
        fs::write(kokoro_dir.join(f), b"stub-kokoro").unwrap();
    }
    let kokoro_pkg = PackageRef {
        id: "sherpa:kokoro-multi-lang-v1_1".to_owned(),
        revision: "v1.1".to_owned(),
        package_key: "fp32".to_owned(),
        target: HOST_TARGET.to_owned(),
    };
    let kokoro_receipt = InstalledPackageReceipt {
        package: kokoro_pkg.clone(),
        engine: "sherpa".to_owned(),
        kind: CatalogEntryKind::Tts,
        name: "Kokoro 多语种 v1.1".to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: kokoro_dir.to_string_lossy().into_owned(),
        total_bytes: 55,
        expanded_bytes: 55,
        files: Vec::new(),
        layout: BTreeMap::from([
            ("model".to_owned(), LayoutEntry::Single("model.onnx".into())),
            ("voices".to_owned(), LayoutEntry::Single("voices.bin".into())),
            ("tokens".to_owned(), LayoutEntry::Single("tokens.txt".into())),
            ("lexicon_zh".to_owned(), LayoutEntry::Single("lexicon-zh.txt".into())),
            ("lexicon_en_us".to_owned(), LayoutEntry::Single("lexicon-us-en.txt".into())),
        ]),
        dependencies: Vec::new(),
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: None,
    };
    write_receipt_atomic(&config_dir, &kokoro_receipt).unwrap();
    assert_eq!(package_usability_error(&kokoro_receipt), None);

    let kokoro_binding = VoiceBinding::Package {
        package: kokoro_pkg,
        runtime: None,
        options: BTreeMap::new(),
    };
    let not_applied = set_speech_output_source_impl(
        &desk.app,
        None,
        SpeechOutputSource::VoiceHub {
            binding: kokoro_binding.clone(),
        },
    )
    .await
    .expect("valid Kokoro FP32 must select cleanly");
    assert!(not_applied.is_empty());
    let after = desk.cfg();
    assert_eq!(after.voice.selection_revision, 1);
    assert_eq!(
        after.voice.desired_binding(VoiceScope::All, VoiceSlot::Tts),
        kokoro_binding
    );
    let rt_ok = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &after.voice,
        VoiceHostKind::Embedded,
        true,
    );
    let ok_tts = rt_ok
        .snapshot()
        .bindings
        .into_iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(ok_tts.active, kokoro_binding);
    assert_eq!(ok_tts.phase, VoiceSlotPhase::Active);
    assert_eq!(ok_tts.error, None);
    rt_ok.set_power_state(false, 2);

    // 4. R2 T1 closure: if a persisted package directory is moved/relocated away, neither cold-On
    //    nor Off->On may report Active — both report missing_files while keeping desired & other
    //    scopes intact; restoring the directory allows Off->On to re-evaluate cleanly.
    let relocated_dir = config_dir.join("voice/packages/kokoro-fp32-moved");
    fs::rename(&kokoro_dir, &relocated_dir).unwrap();
    let rt_missing = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &after.voice,
        VoiceHostKind::Embedded,
        true,
    );
    let missing_snap = rt_missing.snapshot();
    let missing_tts = missing_snap
        .bindings
        .iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(missing_tts.desired, kokoro_binding);
    assert_eq!(missing_tts.active, VoiceBinding::Disabled);
    assert_eq!(missing_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        missing_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("missing_files")
    );

    rt_missing.set_power_state(false, 2);
    let still_missing = rt_missing.set_power_state(true, 3);
    let still_missing_tts = still_missing
        .bindings
        .iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(still_missing_tts.active, VoiceBinding::Disabled);
    assert_eq!(still_missing_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        still_missing_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("missing_files")
    );

    // Restoring the directory and toggling Off->On re-activates cleanly.
    fs::rename(&relocated_dir, &kokoro_dir).unwrap();
    rt_missing.set_power_state(false, 4);
    let restored = rt_missing.set_power_state(true, 5);
    let restored_tts = restored
        .bindings
        .iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(restored_tts.active, kokoro_binding);
    assert_eq!(restored_tts.phase, VoiceSlotPhase::Active);
    assert_eq!(restored_tts.error, None);
    rt_missing.set_power_state(false, 6);

    // Same check for a legacy `huayan` package whose directory was moved away: must report
    // missing_files (never Active) while absent without clobbering unrelated Chat scope, and
    // report unsupported_package once restored.
    let huayan_moved = config_dir.join("voice/packages/huayan-moved");
    fs::rename(&huayan_dir, &huayan_moved).unwrap();
    let rt_huayan_missing = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &persisted.voice,
        VoiceHostKind::Embedded,
        true,
    );
    let hm_snap = rt_huayan_missing.snapshot();
    let hm_tts = hm_snap
        .bindings
        .iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(hm_tts.desired, huayan_binding);
    assert_eq!(hm_tts.active, VoiceBinding::Disabled);
    assert_eq!(hm_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        hm_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("missing_files")
    );
    let hm_chat = hm_snap
        .bindings
        .iter()
        .find(|s| s.scope == VoiceScope::Chat && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(
        hm_chat.active,
        VoiceBinding::SystemVoice { voice: None },
        "missing All TTS dir must not clobber unrelated Chat scope"
    );
    rt_huayan_missing.set_power_state(false, 2);
    let hm_on = rt_huayan_missing.set_power_state(true, 3);
    let hm_on_tts = hm_on
        .bindings
        .into_iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(hm_on_tts.active, VoiceBinding::Disabled);
    assert_eq!(hm_on_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        hm_on_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("missing_files")
    );
    fs::rename(&huayan_moved, &huayan_dir).unwrap();
    rt_huayan_missing.set_power_state(false, 4);
    let hm_restored = rt_huayan_missing.set_power_state(true, 5);
    let hm_restored_tts = hm_restored
        .bindings
        .into_iter()
        .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
        .unwrap();
    assert_eq!(hm_restored_tts.active, VoiceBinding::Disabled);
    assert_eq!(hm_restored_tts.phase, VoiceSlotPhase::Error);
    assert_eq!(
        hm_restored_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("unsupported_package")
    );
    rt_huayan_missing.set_power_state(false, 6);
}
