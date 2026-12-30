#![cfg(feature = "delivery")]

use std::collections::BTreeMap;

use kiki_dive_contract::transcribe_wire::*;
use kiki_dive_contract::voice_hub::*;
use serde_json::{Value, json};

fn build_contract_samples() -> Value {
    let xasr_pkg = PackageRef {
        id: "sherpa:x-asr-zh-en-480-punct".into(),
        revision: "2026-06-05".into(),
        package_key: "int8".into(),
        target: "win-x64".into(),
    };
    let silero_pkg = PackageRef {
        id: "sherpa:silero-vad".into(),
        revision: "2024-02-23".into(),
        package_key: "default".into(),
        target: "win-x64".into(),
    };
    let qwen_asr_pkg = PackageRef {
        id: "tc:Qwen3-ASR-1.7B".into(),
        revision: "da0efb5".into(),
        package_key: "Q8_0".into(),
        target: "win-x64".into(),
    };
    let ac_runtime_pkg = PackageRef {
        id: "ac:runtime-windows-x64".into(),
        revision: "v0.9.9".into(),
        package_key: "vulkan".into(),
        target: "win-x64".into(),
    };
    let ac_qwen_tts_pkg = PackageRef {
        id: "ac:qwen3_tts/1.7b-customvoice".into(),
        revision: "3992b70f14da9eea86d85097c0105619177096c2".into(),
        package_key: "Q8_0".into(),
        target: "win-x64".into(),
    };

    let catalog_entry_xasr = ModelCatalogEntry {
        id: "sherpa:x-asr-zh-en-480-punct".into(),
        revision: "2026-06-05".into(),
        name: "X-ASR 中英 480ms 流式带标点".into(),
        description: Some("中英双语实时流式 Zipformer Transducer，原生带标点。".into()),
        kind: CatalogEntryKind::Asr,
        engine: "sherpa".into(),
        family: "zipformer_transducer".into(),
        variant: "480ms-punct-int8".into(),
        min_engine: Some("2.0.4".into()),
        languages: vec!["zh".into(), "en".into()],
        license: Some("Apache-2.0".into()),
        hardware: vec!["cpu".into()],
        targets: vec!["win-x64".into()],
        recommended_rank: Some(1),
        recommended: true,
        capabilities: ModelCapabilities {
            input: InputCapability::Online,
            output: OutputCapability::None,
            voices: None,
            features: vec!["streaming".into(), "punctuation".into(), "hotwords".into()],
            requires: vec!["silero_vad".into()],
            options: None,
        },
        default_package: "int8".into(),
        packages: vec![ModelPackageSpec {
            key: "int8".into(),
            quant: Some("INT8".into()),
            format: "onnx".into(),
            sources: vec![Artifact {
                role: "archive".into(),
                source: Origin::Release {
                    repo: "k2-fsa/sherpa-onnx".into(),
                    tag: "asr-models".into(),
                    asset_id: "x-asr-480ms-2026-06-05".into(),
                    asset: "sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-int8-2026-06-05.tar.bz2".into(),
                },
                mirrors: vec![],
                install_as: ".".into(),
                archive: ArchiveKind::TarBz2,
                bytes: Some(133_895_136),
                expanded_bytes: Some(170_272_292),
                sha256: Some("fa5f63d618e5a01526e275a358bb7772e403f84808a4769fba52cffd8160bf74".into()),
            }],
            requires: vec![silero_pkg.canonical_key()],
            runtime_choices: vec![],
            layout: BTreeMap::from([
                ("encoder".into(), LayoutEntry::Single("encoder.int8.onnx".into())),
                ("decoder".into(), LayoutEntry::Single("decoder.onnx".into())),
                ("joiner".into(), LayoutEntry::Single("joiner.int8.onnx".into())),
                ("tokens".into(), LayoutEntry::Single("tokens.txt".into())),
                ("bpe".into(), LayoutEntry::Single("bpe.model".into())),
            ]),
            load: BTreeMap::new(),
            session: BTreeMap::new(),
            defaults: BTreeMap::new(),
        }],
    };

    let installed_receipt = InstalledPackageReceipt {
        package: xasr_pkg.clone(),
        engine: "sherpa".into(),
        kind: CatalogEntryKind::Asr,
        name: "X-ASR 中英 480ms 流式带标点".into(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 1_797_900_000_000,
        root_path: "C:/Users/user/AppData/Roaming/KikiDive/voice/packages/sherpa_x_asr_int8".into(),
        total_bytes: 133_895_136,
        expanded_bytes: 170_272_292,
        files: vec![InstalledFileRecord {
            relative_path: "encoder.int8.onnx".into(),
            bytes: 120_000_000,
            sha256: "fa5f63d618e5a01526e275a358bb7772e403f84808a4769fba52cffd8160bf74".into(),
        }],
        layout: catalog_entry_xasr.packages[0].layout.clone(),
        dependencies: vec![silero_pkg.clone()],
        runtime_ref: None,
        missing_runtime: false,
        source_summary: Some("github:k2-fsa/sherpa-onnx@asr-models".into()),
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: Some(catalog_entry_xasr.capabilities.clone()),
    };

    let job_downloading = DownloadJob {
        job_id: "job-01".into(),
        seq: 12,
        package: qwen_asr_pkg.clone(),
        artifact_role: "model".into(),
        phase: DownloadJobPhase::Downloading,
        received_bytes: 82_000_000,
        total_bytes: Some(2_185_030_624),
        expanded_bytes: Some(2_185_030_624),
        bytes_per_second: 11_534_336.0,
        can_resume: true,
        reset_reason: None,
        receipt: None,
        error: None,
    };

    let voice_state = VoiceState {
        host_id: "host-embedded-01".into(),
        revision: 4,
        session_epoch: 2,
        selection_revision: 3,
        capabilities: VoiceHostCapabilities::default(),
        bindings: vec![
            VoiceSlotState {
                scope: VoiceScope::All,
                slot: VoiceSlot::Asr,
                desired: VoiceBinding::Package {
                    package: xasr_pkg.clone(),
                    runtime: None,
                    options: BTreeMap::new(),
                },
                active: VoiceBinding::Package {
                    package: xasr_pkg.clone(),
                    runtime: None,
                    options: BTreeMap::new(),
                },
                resident: true,
                phase: VoiceSlotPhase::Active,
                actual_backend: Some("cpu".into()),
                device: Some("CPU".into()),
                idle_unload_secs: 0,
                mic_route: Some(MicRoute::SpeechText),
                error: None,
            },
            VoiceSlotState {
                scope: VoiceScope::All,
                slot: VoiceSlot::Tts,
                desired: VoiceBinding::Package {
                    package: ac_qwen_tts_pkg.clone(),
                    runtime: Some(ac_runtime_pkg.clone()),
                    options: BTreeMap::from([("voice".into(), json!("vivian"))]),
                },
                active: VoiceBinding::Disabled,
                resident: false,
                phase: VoiceSlotPhase::Unloaded,
                actual_backend: None,
                device: None,
                idle_unload_secs: 300,
                mic_route: None,
                error: None,
            },
        ],
        operations: vec![],
    };

    let inventory = VoiceInventory {
        catalog_revision: "wave3-2026-12-22".into(),
        entries: vec![catalog_entry_xasr],
        installed: vec![installed_receipt.clone()],
        jobs: vec![job_downloading.clone()],
        providers: vec![VoiceProviderSummary {
            id: "my-tts-script".into(),
            name: "本地 TTS 脚本".into(),
            slot: VoiceSlot::Tts,
            kind: CustomProviderKind::Script,
            revision: 1,
            summary: "argv: speak.exe --stdin --pcm".into(),
            idle_unload_secs: 300,
            validation_error: None,
        }],
        sources: vec![VoiceSourceSummary {
            id: "hf-mirror".into(),
            name: "HF 镜像".into(),
            kind: VoiceSourceKind::Mirror,
            revision: 1,
            summary: "https://hf-mirror.com".into(),
            priority: 10,
            mirrors_first: true,
        }],
        state: voice_state.clone(),
    };

    let script_provider = VoiceProviderDefinition {
        id: "my-asr-script".into(),
        name: "自定义 ASR 脚本".into(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: "python".into(),
                args: vec![
                    ".\\识别 工具.py".into(),
                    "--wav".into(),
                    "{audio_path}".into(),
                    "--json".into(),
                ],
            },
            cwd: Some(".\\My Voice".into()),
            env: BTreeMap::from([("LANG".into(), "zh_CN.UTF-8".into())]),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::AudioPath,
            output: ScriptOutputSpec::Json {
                pointer: "/result/text".into(),
            },
        }),
        http: None,
        idle_unload_secs: 300,
    };

    let http_provider = VoiceProviderDefinition {
        id: "my-tts-http".into(),
        name: "自定义 TTS HTTP".into(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(HttpSpec {
            preset: None,
            method: "POST".into(),
            endpoint: "http://127.0.0.1:5000/say".into(),
            headers: vec![HttpHeader {
                name: "Authorization".into(),
                value: "Bearer sk-example-placeholder".into(),
            }],
            model: Some("custom-v1".into()),
            voice: Some("vivian".into()),
            body: HttpBodySpec::Json {
                template: json!({
                    "speaker": "{voice}",
                    "sentence": "{text}",
                    "speed": 1.08
                }),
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
            redirects: Some(5),
        }),
        idle_unload_secs: 0,
    };

    let test_op_succeeded = VoiceOperation {
        operation_id: "op-test-01".into(),
        kind: VoiceOperationKind::Test,
        phase: VoiceOperationPhase::Succeeded,
        revision: 2,
        elapsed_ms: 184,
        stage: Some("decode".into()),
        test_receipt: Some(VoiceTestReceipt {
            slot: VoiceSlot::Tts,
            provider_kind: "http".into(),
            ok: true,
            stage: "decode".into(),
            elapsed_ms: 184,
            transcript: None,
            expected_keywords: None,
            first_pcm_ms: Some(42),
            source_sample_rate_hz: Some(24_000),
            normalized_sample_rate_hz: Some(24_000),
            frames: Some(12_000),
            duration_ms: Some(500),
            peak: Some(0.42),
            chunk_count: Some(5),
            audio_observed: true,
            actual_backend: Some("http".into()),
            device: Some("capture_silent".into()),
            error: None,
        }),
        receipt: None,
        error: None,
    };

    let sample_error = VoiceError::new(
        "checksum_mismatch",
        "verify",
        "SHA-256 mismatch for model file",
        true,
    )
    .with_field("sha256")
    .with_operation_id("op-dl-01");

    let sample_conflict_error = VoiceError::new(
        "selection_conflict",
        "select",
        "expectedSelectionRevision 2 does not match current 3; please refresh",
        false,
    )
    .with_field("expectedSelectionRevision");

    let wire_hello_req = WorkerRequest::Hello { list_devices: true };
    let wire_load_req = WorkerRequest::Load {
        path: "C:/Voice/qwen3-asr-1.7b-q8_0.gguf".into(),
        backend: TranscribeBackend::Auto,
        device: DeviceSelector::Auto,
    };
    let wire_run_req = WorkerRequest::Run {
        options: TranscribeRunOptions {
            language: Some("zh".into()),
            ..Default::default()
        },
    };
    let wire_loaded_resp = WorkerResponse::Loaded(TranscribeLoadedInfo {
        arch: "qwen3_asr".into(),
        variant: "1.7B".into(),
        backend: "vulkan".into(),
        device: "NVIDIA GeForce RTX 4070 SUPER".into(),
        device_uuid: Some("GPU-00000000-0000-0000-0000-000000000000".into()),
        on_gpu: true,
        capabilities: TranscribeCapabilities {
            native_sample_rate: 16_000,
            languages: vec!["zh".into(), "en".into()],
            supports_streaming: false,
            ..Default::default()
        },
        supports_initial_prompt: true,
        supports_long_form: false,
        supports_vocabulary: true,
    });

    json!({
        "contractVersion": "wave3-voice-hub-v1",
        "commands": {
            "list_voice_models": {
                "response": inventory
            },
            "resolve_voice_source": {
                "request": ResolveVoiceSourceRequest {
                    source_ref: None,
                    url: Some("https://huggingface.co/handy-computer/Qwen3-ASR-0.6B-gguf/tree/main".into()),
                    repo: None,
                    revision: Some("main".into()),
                    paths: vec![],
                    engine_hint: Some("transcribe_cpp".into()),
                    kind_hint: Some(CatalogEntryKind::Asr),
                },
                "response": ResolveVoiceSourceResult {
                    resolved_revision: "da0efb5".into(),
                    files: vec![ResolvedSourceFile {
                        path: "qwen3-asr-0.6b-q8_0.gguf".into(),
                        bytes: Some(850_423_456),
                        sha256: Some("0".repeat(64)),
                        download_url: "https://huggingface.co/handy-computer/Qwen3-ASR-0.6B-gguf/resolve/da0efb5/qwen3-asr-0.6b-q8_0.gguf".into(),
                    }],
                    candidates: vec![],
                }
            },
            "plan_voice_download": {
                "request": PlanVoiceDownloadRequest {
                    package: ac_qwen_tts_pkg.clone(),
                    runtime: Some(ac_runtime_pkg.clone()),
                    source_ref: None,
                },
                "response": DownloadPlanResult {
                    target_dir: "C:/Users/user/AppData/Roaming/KikiDive/voice/packages".into(),
                    missing: vec![
                        PlannedArtifactItem {
                            package: ac_runtime_pkg.clone(),
                            role: "runtime".into(),
                            install_as: ".".into(),
                            already_installed: false,
                            download_bytes: Some(92_304_926),
                            expanded_bytes: Some(210_000_000),
                        },
                        PlannedArtifactItem {
                            package: ac_qwen_tts_pkg.clone(),
                            role: "model".into(),
                            install_as: "qwen3-tts-12hz-1.7b-customvoice-q8_0.gguf".into(),
                            already_installed: false,
                            download_bytes: Some(2_817_055_200),
                            expanded_bytes: Some(2_817_055_200),
                        },
                    ],
                    reused: vec![],
                    new_download_bytes: Some(2_909_360_126),
                    expanded_bytes: Some(3_027_055_200),
                    peak_temp_bytes: Some(3_119_360_126),
                    available_disk_bytes: Some(128_849_018_880),
                    missing_runtime_choices: vec![ac_runtime_pkg.clone()],
                }
            },
            "download_voice_model": {
                "request": DownloadVoiceModelRequest {
                    request_id: "req-dl-01".into(),
                    package: qwen_asr_pkg.clone(),
                    runtime: None,
                    source_ref: None,
                    resume_job_id: None,
                },
                "response": job_downloading.clone()
            },
            "cancel_voice_model_download": {
                "request": CancelVoiceDownloadRequest {
                    job_id: "job-01".into(),
                    keep_partial: true,
                },
                "response": DownloadJob {
                    phase: DownloadJobPhase::Paused,
                    bytes_per_second: 0.0,
                    ..job_downloading.clone()
                }
            },
            "import_local_voice_model": {
                "request": ImportLocalVoiceModelRequest {
                    request_id: "req-imp-01".into(),
                    path: "D:/My Models/custom-asr.gguf".into(),
                    handling: LocalImportHandling::Link,
                    engine: None,
                    layout: None,
                    role: None,
                    name: Some("自定义 GGUF 模型".into()),
                },
                "response": ImportLocalReceipt {
                    operation_id: "op-imp-01".into(),
                    needs_mapping: false,
                    detected_engine: Some("transcribe_cpp".into()),
                    detected_family: Some("qwen3_asr".into()),
                    missing_slots: vec![],
                    receipt: Some(installed_receipt),
                }
            },
            "delete_voice_model": {
                "request": DeleteVoiceModelRequest {
                    package: xasr_pkg.clone(),
                    replace_with: None,
                    disable_slot: true,
                    expected_selection_revision: 3,
                },
                "response": DeleteVoiceModelResult {
                    outcome: DeleteOutcome::Removed,
                    package: xasr_pkg.clone(),
                    selection_revision: 4,
                    reclaimed_bytes: 170_272_292,
                    referenced_by: vec![],
                    message: None,
                }
            },
            "cleanup_voice_models": {
                "request": CleanupVoiceModelsRequest {
                    dry_run: true,
                    items: vec![],
                },
                "response": CleanupVoiceModelsResult {
                    dry_run: true,
                    items: vec![CleanupCandidateItem {
                        item_id: "staging:ab12".into(),
                        kind: CleanupItemKind::UncommittedStaging,
                        path: "C:/Users/user/AppData/Roaming/KikiDive/voice/staging/ab12".into(),
                        bytes: 4_194_304,
                        removed: false,
                        error: None,
                    }],
                    total_candidate_bytes: 4_194_304,
                    reclaimed_bytes: 0,
                }
            },
            "select_voice_model": {
                "request": SelectVoiceModelRequest {
                    request_id: "req-sel-01".into(),
                    scope: VoiceScope::All,
                    slot: VoiceSlot::Asr,
                    binding: VoiceBinding::Package {
                        package: xasr_pkg.clone(),
                        runtime: None,
                        options: BTreeMap::new(),
                    },
                    expected_selection_revision: 3,
                    mic_route: Some(MicRoute::SpeechText),
                },
                "response": SelectVoiceResult {
                    selection_revision: 4,
                    status: SelectVoiceStatus::SavedForNextUse,
                    active_binding: VoiceBinding::Package {
                        package: xasr_pkg.clone(),
                        runtime: None,
                        options: BTreeMap::new(),
                    },
                    desired_binding: VoiceBinding::Package {
                        package: xasr_pkg.clone(),
                        runtime: None,
                        options: BTreeMap::new(),
                    },
                    operation_id: None,
                    error: None,
                }
            },
            "set_voice_residency": {
                "request": SetVoiceResidencyRequest {
                    scope: VoiceScope::All,
                    slot: VoiceSlot::Tts,
                    action: VoiceResidencyAction::SetTtl,
                    idle_unload_secs: Some(300),
                },
                "response": SetVoiceResidencyResult {
                    confirmed: true,
                    slot_state: voice_state.bindings[1].clone(),
                    error: None,
                }
            },
            "get_voice_definition": {
                "request": GetVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id: "my-asr-script".into(),
                    revision: None,
                },
                "response": VoiceDefinitionRecord {
                    kind: VoiceDefinitionKind::Provider,
                    id: "my-asr-script".into(),
                    revision: 1,
                    provider: Some(script_provider.clone()),
                    source: None,
                }
            },
            "save_voice_definition": {
                "request": SaveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id: "my-tts-http".into(),
                    expected_revision: None,
                    provider: Some(http_provider.clone()),
                    source: None,
                },
                "response": VoiceDefinitionRecord {
                    kind: VoiceDefinitionKind::Provider,
                    id: "my-tts-http".into(),
                    revision: 1,
                    provider: Some(http_provider),
                    source: None,
                }
            },
            "remove_voice_definition": {
                "request": RemoveVoiceDefinitionRequest {
                    kind: VoiceDefinitionKind::Provider,
                    id: "my-asr-script".into(),
                },
                "response": RemoveVoiceDefinitionResult {
                    removed: true,
                    id: "my-asr-script".into(),
                    referenced_by: vec![],
                }
            },
            "test_custom_voice_provider": {
                "request": TestCustomVoiceProviderRequest {
                    request_id: "req-test-01".into(),
                    slot: VoiceSlot::Asr,
                    draft: Some(script_provider),
                    profile_id: None,
                    sample_id: Some("builtin-zh-en-short".into()),
                    sample_path: None,
                    text: None,
                },
                "response": test_op_succeeded.clone()
            },
            "test_voice_model": {
                "request": TestVoiceModelRequest {
                    request_id: "req-test-model-01".into(),
                    slot: VoiceSlot::Asr,
                    package: xasr_pkg.clone(),
                    runtime: None,
                    options: BTreeMap::new(),
                    sample_id: Some("builtin-zh-en-short".into()),
                    sample_path: None,
                    text: None,
                },
                "response": test_op_succeeded.clone()
            },
            "cancel_voice_operation": {
                "request": CancelVoiceOperationRequest {
                    operation_id: "op-test-01".into(),
                },
                "response": VoiceOperation {
                    phase: VoiceOperationPhase::Cancelling,
                    ..test_op_succeeded.clone()
                }
            },
            "get_voice_operation": {
                "request": GetVoiceOperationRequest {
                    operation_id: "op-test-01".into(),
                },
                "response": test_op_succeeded
            }
        },
        "events": {
            VOICE_EVENT_DOWNLOAD_PROGRESS: job_downloading,
            VOICE_EVENT_INVENTORY_CHANGED: VoiceInventoryChangedEvent {
                catalog_revision: "wave3-2026-12-22".into(),
                changed_keys: vec![xasr_pkg.canonical_key()],
                removed_keys: vec![],
            },
            VOICE_EVENT_RUNTIME_STATE: voice_state,
            VOICE_EVENT_OPERATION: VoiceOperationEvent {
                operation_id: "op-test-01".into(),
                revision: 2,
                phase: VoiceOperationPhase::Running,
                elapsed_ms: 85,
                stage: Some("decode".into()),
                error: None,
            }
        },
        "errors": {
            "checksumMismatch": sample_error,
            "selectionConflict": sample_conflict_error
        },
        "transcribeWorkerWire": {
            "protocolVersion": TRANSCRIBE_WIRE_PROTOCOL_VERSION,
            "framing": "[u32 json_len LE][UTF-8 JSON][u32 pcm_bytes_len LE][f32 PCM LE]",
            "requests": {
                "hello": wire_hello_req,
                "load": wire_load_req,
                "run": wire_run_req
            },
            "responses": {
                "loaded": wire_loaded_resp
            }
        }
    })
}

#[test]
fn contract_samples_round_trip_and_optional_export() {
    let samples = build_contract_samples();
    // Verify round-trip of key root types.
    let inv: VoiceInventory =
        serde_json::from_value(samples["commands"]["list_voice_models"]["response"].clone())
            .expect("VoiceInventory round-trip");
    assert_eq!(inv.entries.len(), 1);
    assert_eq!(inv.installed.len(), 1);
    let err: VoiceError =
        serde_json::from_value(samples["errors"]["checksumMismatch"].clone())
            .expect("VoiceError round-trip");
    assert_eq!(err.code, "checksum_mismatch");

    if let Ok(path) = std::env::var("WRITE_WAVE3_SAMPLES_PATH") {
        let pretty = serde_json::to_string_pretty(&samples).expect("serialize samples");
        std::fs::write(&path, format!("{pretty}\n")).expect("write samples.json");
    }
}

#[test]
fn host_capabilities_explain_unavailable_engines_and_read_older_hosts() {
    let caps = VoiceHostCapabilities::from_engine_status(
        VoiceHostKind::External,
        vec![
            VoiceEngineStatus::available("http"),
            VoiceEngineStatus::unavailable("transcribe_cpp", "worker_missing", "缺少识别程序"),
        ],
    );
    let wire = serde_json::to_value(&caps).unwrap();
    assert_eq!(wire["engines"], json!(["http"]));
    assert_eq!(
        wire["engineStatus"],
        json!([
            { "engine": "http", "available": true },
            {
                "engine": "transcribe_cpp",
                "available": false,
                "code": "worker_missing",
                "reason": "缺少识别程序"
            },
        ])
    );
    assert_eq!(serde_json::from_value::<VoiceHostCapabilities>(wire).unwrap(), caps);

    let older: VoiceHostCapabilities = serde_json::from_value(json!({
        "supported": true,
        "hostKind": "embedded",
        "engines": ["sherpa"],
        "supportsStreamingAsr": true,
        "supportsStreamingTts": true,
        "supportsCustomProviders": true
    }))
    .unwrap();
    assert!(older.engine_status.is_empty());

    let nothing_probed = VoiceHostCapabilities::default();
    assert!(!nothing_probed.supported && nothing_probed.engines.is_empty());
}
