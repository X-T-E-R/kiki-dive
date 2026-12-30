//! The messages the assistant has delivered.

use std::collections::BTreeMap;

use kiki_dive_runtime::{
    daemon::{
        DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
    delivery::ArtifactRecord,
};
use serde::{Deserialize, Serialize};

use super::{CONTROL_IPC_TIMEOUT, DesktopAppState};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryMessageItemDto {
    pub id: u64,
    pub kind: String,
    pub severity: String,
    pub text: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub created_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryWindowReceipt {
    pub ok: bool,
    pub session_id: Option<String>,
    pub items: Vec<DeliveryMessageItemDto>,
    pub error: Option<String>,
}

/// The assistant's messages in `session_id`, or in the current session: the
/// recent ones and the saved history. When only the history could not be read,
/// `items` are the recent ones and `error` says so.
pub async fn read_delivery_window(
    state: &DesktopAppState,
    session_id: Option<String>,
) -> DeliveryWindowReceipt {
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    let mut resolved_session = session_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if resolved_session.is_none() {
        match client.status().await {
            Ok(IpcResponse::Status(status)) => {
                let sid = status.session.session_id.trim().to_owned();
                if sid.is_empty() {
                    return delivery_window_failure(
                        None,
                        "尚未获得活动会话标识，无法读取消息记录。",
                    );
                }
                resolved_session = Some(sid);
            }
            Ok(IpcResponse::Error { code, message }) => {
                return delivery_window_failure(
                    None,
                    &format!("读取会话状态失败（{code}）：{message}"),
                );
            }
            Ok(_) => {
                return delivery_window_failure(None, "本地守护服务返回了意外的状态响应。");
            }
            Err(_) => {
                return delivery_window_failure(None, "未连接到本地守护服务，无法读取消息记录。");
            }
        }
    }
    let Some(session_id) = resolved_session else {
        return delivery_window_failure(None, "尚未获得活动会话标识，无法读取消息记录。");
    };
    let window_items = match client
        .request(IpcRequest::DeliveryWindow {
            session_id: session_id.clone(),
        })
        .await
    {
        Ok(IpcResponse::DeliveryWindow(window)) => window.items,
        Ok(IpcResponse::Error { code, message }) => {
            return delivery_window_failure(
                Some(session_id),
                &format!("读取消息窗口失败（{code}）：{message}"),
            );
        }
        Ok(_) => {
            return delivery_window_failure(
                Some(session_id),
                "本地守护服务返回了意外的消息窗口响应。",
            );
        }
        Err(_) => {
            return delivery_window_failure(
                Some(session_id),
                "未连接到本地守护服务，无法读取消息记录。",
            );
        }
    };
    let history = client
        .request(IpcRequest::DeliveryHistory {
            session_id: session_id.clone(),
            before_id: None,
            limit: Some(200),
        })
        .await;
    let (history, history_error) = match history {
        Ok(IpcResponse::DeliveryHistory(records)) => (records, None),
        Ok(IpcResponse::Error { message, .. }) => (Vec::new(), Some(message)),
        Ok(_) => (Vec::new(), Some("本地服务返回了意外的响应".to_owned())),
        Err(err) => (Vec::new(), Some(err.to_string())),
    };
    let mut by_id: BTreeMap<(u64, String), DeliveryMessageItemDto> = BTreeMap::new();
    for record in history {
        let parsed = record.id.parse::<u64>().ok();
        let kind = serde_json::to_value(record.kind)
            .ok()
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "final".to_owned());
        let severity = if kind == "alert" { "alert" } else { "normal" }.to_owned();
        let dto = DeliveryMessageItemDto {
            id: parsed.unwrap_or(0),
            kind,
            severity,
            text: record.text_preview,
            title: record.title,
            language: None,
            created_at_ms: Some(record.accepted_at_ms),
        };
        by_id.insert((parsed.unwrap_or(u64::MAX), record.id), dto);
    }
    for item in window_items {
        let (id, kind, text, title) = match item {
            kiki_dive_contract::UserMessageItem::Progress { id, text } => (id, "progress", text, None),
            kiki_dive_contract::UserMessageItem::Final { id, text } => (id, "final", text, None),
            kiki_dive_contract::UserMessageItem::Alert { id, text } => (id, "alert", text, None),
            kiki_dive_contract::UserMessageItem::Artifact { id, title } => {
                (id, "artifact", String::new(), Some(title))
            }
        };
        let parsed = id.parse::<u64>().ok();
        let severity = if kind == "alert" { "alert" } else { "normal" }.to_owned();
        let key = (parsed.unwrap_or(u64::MAX), id.clone());
        by_id
            .entry(key)
            .and_modify(|existing| {
                if existing.text.is_empty() && !text.is_empty() {
                    existing.text = text.clone();
                }
                if existing.title.is_none() && title.is_some() {
                    existing.title = title.clone();
                }
            })
            .or_insert(DeliveryMessageItemDto {
                id: parsed.unwrap_or(0),
                kind: kind.to_owned(),
                severity,
                text,
                title,
                language: None,
                created_at_ms: None,
            });
    }
    DeliveryWindowReceipt {
        ok: true,
        session_id: Some(session_id),
        items: by_id.into_values().collect(),
        error: history_error.map(|err| format!("更早的消息没能读出来：{err}")),
    }
}

/// The full text of the attachment `id`, a message of kind `artifact`. A long
/// answer arrives as a summary and such an attachment.
///
/// # Errors
/// It is gone, or the service cannot read it.
pub async fn read_delivery_artifact(
    state: &DesktopAppState,
    session_id: String,
    id: u64,
) -> Result<ArtifactRecord, String> {
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(IpcRequest::DeliveryGetArtifact { session_id, id }).await {
        Ok(IpcResponse::DeliveryArtifact(record)) => Ok(record),
        Ok(IpcResponse::Error { code, .. }) if code == "not_found" => Err("这份附件已经不在了。".to_owned()),
        Ok(IpcResponse::Error { message, .. }) => Err(format!("没能读出附件：{message}")),
        Ok(_) => Err("没能读出附件：本地服务返回了意外的响应。".to_owned()),
        Err(_) => Err("未连接到本地守护服务，无法读取附件。".to_owned()),
    }
}

fn delivery_window_failure(session_id: Option<String>, error: &str) -> DeliveryWindowReceipt {
    DeliveryWindowReceipt {
        ok: false,
        session_id,
        items: Vec::new(),
        error: Some(error.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    #[cfg(target_os = "windows")]
    use cua_brain::catalog::SendUserMessageArgs;
    use kiki_dive_contract::{DeliveryMode, TtsBackendKind};
    use kiki_dive_runtime::config::AppConfig;

    use super::*;
    use crate::commands::{DaemonLifecycleState, start_local_daemon_impl};
    #[cfg(target_os = "windows")]
    use crate::commands::{notify_live_runtime_controls, preview_voice, voice_preview::preview_voice_on};
    use crate::test_support::{TestDaemon, offline_pipe, save_app_config_core};

    #[tokio::test]
    async fn read_delivery_window_returns_persisted_messages_from_resident_daemon() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let daemon = TestDaemon::start(true).await;
        state.ipc_endpoint = daemon.endpoint.clone();

        let client =
            LocalIpcClient::new(daemon.endpoint.clone()).with_timeout(Duration::from_secs(5));
        assert_eq!(
            client
                .request(IpcRequest::DeliveryBindSession {
                    session_id: "sess-test".into(),
                    channel: Some("zenpi".into()),
                    is_root_session: true,
                    allow_host_delivery: true,
                })
                .await
                .expect("bind session"),
            IpcResponse::Accepted
        );
        let accepted = client
            .request(IpcRequest::DeliverySubmit {
                session_id: "sess-test".into(),
                task_id: "t1".into(),
                input_segment_id: "seg1".into(),
                call_key: "k1".into(),
                text: "处理完成".into(),
                continue_work: false,
                severity: kiki_dive_contract::DeliverySeverity::Normal,
            })
            .await
            .expect("submit delivery");
        assert!(
            matches!(accepted, IpcResponse::DeliveryAccepted { .. }),
            "delivery submit failed: {accepted:?}"
        );

        let receipt = read_delivery_window(&state, Some("sess-test".into())).await;
        assert!(receipt.ok, "window read failed: {:?}", receipt.error);
        assert_eq!(receipt.session_id.as_deref(), Some("sess-test"));
        let item = receipt
            .items
            .iter()
            .find(|item| item.text.contains("处理完成"))
            .unwrap_or_else(|| panic!("persisted message missing: {:?}", receipt.items));
        assert_eq!(item.id, 1);
        assert_eq!(item.kind, "final");
        assert_eq!(item.severity, "normal");
        assert!(item.created_at_ms.is_some());

        let auto = read_delivery_window(&state, None).await;
        assert!(auto.ok, "status-based window read failed: {:?}", auto.error);
        assert!(auto
            .session_id
            .as_deref()
            .is_some_and(|sid| !sid.trim().is_empty()));

        let mut offline_state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        offline_state.ipc_endpoint = offline_pipe("window");
        let offline = read_delivery_window(&offline_state, None).await;
        assert!(!offline.ok);
        assert!(offline
            .error
            .unwrap_or_default()
            .contains("未连接到本地守护服务"));
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn a_long_answers_attachment_opens_in_full() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = TestDaemon::start(true).await;
        let mut state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        state.ipc_endpoint = daemon.endpoint.clone();
        let content = "第一段\n\n".repeat(2000);
        let service = daemon.server.delivery_service().expect("delivery").clone();
        service
            .submit(kiki_dive_runtime::delivery::DeliverySubmitRequest {
                session_id: "long".to_owned(),
                task_id: "t".to_owned(),
                input_segment_id: "s".to_owned(),
                call_key: "k".to_owned(),
                payload: kiki_dive_runtime::delivery::DeliverySubmitPayload::Artifact(
                    serde_json::from_value(serde_json::json!({
                        "title": "全文", "kind": "markdown", "content": content,
                    }))
                    .expect("attachment"),
                ),
            })
            .await
            .expect("submit");

        let window = read_delivery_window(&state, Some("long".to_owned())).await;
        let item = window.items.iter().find(|item| item.kind == "artifact").expect("listed");
        assert_eq!(item.title.as_deref(), Some("全文"));
        let opened = read_delivery_artifact(&state, "long".to_owned(), item.id).await.expect("open");
        assert_eq!(opened.content, content);
        assert_eq!(
            read_delivery_artifact(&state, "long".to_owned(), item.id + 1).await.unwrap_err(),
            "这份附件已经不在了。"
        );

        // A broken history is not an empty one.
        service.store().shutdown();
        let mut broken = read_delivery_window(&state, Some("long".to_owned())).await;
        for _ in 0..50 {
            if broken.error.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            broken = read_delivery_window(&state, Some("long".to_owned())).await;
        }
        assert!(broken.ok && !broken.items.is_empty(), "{broken:?}");
        assert!(broken.error.expect("said").contains("更早的消息没能读出来"));
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn r1_f2_cold_text_only_daemon_hot_switches_to_winrt_without_restart() {
        use kiki_dive_contract::{DeliverySeverity, MicMode};
        use kiki_dive_runtime::audio::{AUDIBLE_SAMPLE_THRESHOLD, AudioBackend, MockAudio};
        use kiki_dive_runtime::delivery::{
            AudioStage, AudioTerminalReason, DeliverySubmitPayload, DeliverySubmitRequest,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("r1-f2-cold-text-only-to-winrt");

        // 1. Cold start with text_only, TTS disabled, mic Off, speech=disabled, brain=disabled
        //    so resident_daemon starts with audio_device = None (no mic opened).
        let mut cold_cfg = AppConfig::default();
        cold_cfg.delivery.mode = Some(DeliveryMode::TextOnly);
        cold_cfg.delivery.tts = Some(kiki_dive_contract::TtsPatch {
            backend: Some(TtsBackendKind::Disabled),
            ..Default::default()
        });
        cold_cfg.audio_input.mic_mode = Some(MicMode::Off);
        save_app_config_core(&state, &cold_cfg).expect("save cold text_only config");

        let started = start_local_daemon_impl(&state, None)
            .await
            .expect("cold start daemon");
        assert_eq!(started.state, DaemonLifecycleState::Ready);

        // 2. Hot-switch to async_text_first + winrt on the SAME daemon process (NO restart),
        //    using a silent capturing AudioBackend sink so default tests NEVER emit sound to
        //    physical speakers while still exercising real WinRT synthesis + lazy AudioBackend
        //    construction and caching.
        #[cfg(target_os = "windows")]
        {
            let service = state
                .embedded_delivery_service()
                .expect("embedded delivery service");
            let silent_sink = Arc::new(MockAudio::new());
            silent_sink.set_auto_render(true);
            let factory_calls = Arc::new(AtomicUsize::new(0));
            let factory_calls_clone = Arc::clone(&factory_calls);
            let sink_clone = Arc::clone(&silent_sink);
            service.set_audio_factory(Arc::new(move || {
                factory_calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::clone(&sink_clone) as Arc<dyn AudioBackend>)
            }));
            assert_eq!(
                factory_calls.load(Ordering::SeqCst),
                0,
                "cold text_only start must not construct audio backend prematurely"
            );

            let mut hot_cfg = state.load_config();
            hot_cfg.delivery.mode = Some(DeliveryMode::AsyncTextFirst);
            hot_cfg.delivery.tts = Some(kiki_dive_contract::TtsPatch {
                backend: Some(TtsBackendKind::Winrt),
                ..Default::default()
            });
            save_app_config_core(&state, &hot_cfg).expect("save hot winrt config");
            let missing = notify_live_runtime_controls(state.ipc_endpoint.clone(), false).await;
            assert!(missing.is_empty(), "{missing:?}");

            assert_eq!(
                service.effective_config().mode_downgrade_reason,
                None,
                "hot-switched WinRT delivery must not downgrade when lazy audio factory succeeds"
            );
            assert_eq!(
                factory_calls.load(Ordering::SeqCst),
                1,
                "hot-switch from cold audio=None must lazily construct AudioBackend exactly once"
            );

            // Both the preview, on speakers of its own, AND regular TTS delivery must
            // succeed without restarting.
            let preview_sink = Arc::new(MockAudio::new());
            preview_sink.set_auto_render(true);
            let speakers = Arc::clone(&preview_sink);
            let preview = preview_voice_on(&state, None, None, || Ok(speakers)).await;
            assert!(
                preview.ok,
                "hot-switched preview_voice must succeed without daemon restart: {preview:?}"
            );
            let sample = preview_sink.rendered_log();
            assert!(
                !sample.is_empty(),
                "real WinRT preview must deliver synthesized PCM packets to the silent sink"
            );
            assert!(
                silent_sink.rendered_log().is_empty(),
                "the preview must leave the assistant's speakers alone"
            );

            let sid = format!("hot-tts-{}", uuid::Uuid::new_v4());
            let admitted = service
                .submit(DeliverySubmitRequest {
                    session_id: sid.clone(),
                    task_id: "hot-tts-task".to_owned(),
                    input_segment_id: "seg-1".to_owned(),
                    call_key: "call-1".to_owned(),
                    payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
                        text: "热切换播报测试".to_owned(),
                        continue_work: false,
                        severity: DeliverySeverity::Normal,
                    }),
                })
                .await
                .expect("submit hot-switched regular speech");
            let target_id = admitted.id.parse::<u64>().unwrap_or(0);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            let mut final_stage = None;
            while tokio::time::Instant::now() < deadline {
                if let Some(snap) = service
                    .tracked_snapshots()
                    .into_iter()
                    .find(|e| e.session_id == sid && e.id == target_id)
                    && matches!(snap.audio_stage, AudioStage::Terminal(_))
                {
                    final_stage = Some(snap.audio_stage);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(
                final_stage,
                Some(AudioStage::Terminal(AudioTerminalReason::Completed)),
                "regular speech after hot-switch must complete without restart"
            );
            assert_eq!(
                factory_calls.load(Ordering::SeqCst),
                1,
                "regular speech must reuse the single cached lazy AudioBackend"
            );

            let rendered = silent_sink.rendered_log();
            assert!(
                !rendered.is_empty(),
                "regular speech must deliver synthesized PCM packets to the silent sink"
            );
            for spoken in [sample, rendered] {
                let total_samples: usize = spoken.iter().map(|(_, pcm)| pcm.len()).sum();
                let peak_sample: i16 = spoken
                    .iter()
                    .flat_map(|(_, pcm)| pcm.iter().copied())
                    .map(|s| s.saturating_abs())
                    .max()
                    .unwrap_or(0);
                assert!(
                    total_samples > 0 && peak_sample >= AUDIBLE_SAMPLE_THRESHOLD,
                    "real WinRT TTS must synthesize non-silent PCM (samples={total_samples}, peak={peak_sample})"
                );
            }
        }

        // 3. Negative control: when host audio factory genuinely fails, delivery honestly
        //    reports output_device_unavailable / DeviceUnavailable.
        {
            let neg_store =
                kiki_dive_runtime::delivery::DeliveryStore::open(&tmp.path().join("neg-delivery.sqlite3"))
                    .expect("neg store");
            let neg_service = kiki_dive_runtime::delivery::UserMessageDeliveryService::new(
                neg_store,
                kiki_dive_runtime::delivery::RuntimeEventHub::default(),
                None,
                kiki_dive_runtime::audio::AudioDuplexGate::new(),
                None,
                None,
                kiki_dive_contract::EffectiveDelivery::default(),
                kiki_dive_runtime::models::tts::TtsSynthesisRequest::default(),
            );
            neg_service.set_audio_factory(Arc::new(|| Err("simulated missing audio hardware".into())));
            let mut wanted = kiki_dive_contract::EffectiveDelivery::default();
            wanted.mode = DeliveryMode::AsyncTextFirst;
            wanted.tts.backend = TtsBackendKind::Winrt;
            neg_service.update_config(
                wanted,
                kiki_dive_runtime::models::tts::TtsSynthesisRequest::default(),
                None,
            );
            assert_eq!(
                neg_service.effective_config().mode_downgrade_reason.as_deref(),
                Some("output_device_unavailable"),
                "failed audio factory must honestly downgrade to output_device_unavailable"
            );
        }

        state.shutdown_embedded_daemon_async().await;
    }

    #[cfg(target_os = "windows")]
    #[ignore = "audible hardware playback"]
    #[tokio::test]
    async fn r1_f2_audible_hardware_playback_hot_switch_winrt() {
        use kiki_dive_contract::{DeliverySeverity, MicMode};
        use kiki_dive_runtime::delivery::{
            AudioStage, AudioTerminalReason, DeliverySubmitPayload, DeliverySubmitRequest,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("r1-f2-audible-hw-winrt");

        let mut cold_cfg = AppConfig::default();
        cold_cfg.delivery.mode = Some(DeliveryMode::TextOnly);
        cold_cfg.delivery.tts = Some(kiki_dive_contract::TtsPatch {
            backend: Some(TtsBackendKind::Disabled),
            ..Default::default()
        });
        cold_cfg.audio_input.mic_mode = Some(MicMode::Off);
        save_app_config_core(&state, &cold_cfg).expect("save cold text_only config");

        let started = start_local_daemon_impl(&state, None)
            .await
            .expect("cold start daemon");
        assert_eq!(started.state, DaemonLifecycleState::Ready);

        let mut hot_cfg = state.load_config();
        hot_cfg.delivery.mode = Some(DeliveryMode::AsyncTextFirst);
        hot_cfg.delivery.tts = Some(kiki_dive_contract::TtsPatch {
            backend: Some(TtsBackendKind::Winrt),
            ..Default::default()
        });
        save_app_config_core(&state, &hot_cfg).expect("save hot winrt config");
        let missing = notify_live_runtime_controls(state.ipc_endpoint.clone(), false).await;
        assert!(missing.is_empty(), "{missing:?}");

        let preview = preview_voice(&state, None, None).await;
        assert!(
            preview.ok,
            "hot-switched hardware preview_voice must succeed: {preview:?}"
        );

        let service = state
            .embedded_delivery_service()
            .expect("embedded delivery service");
        let sid = format!("hot-hw-tts-{}", uuid::Uuid::new_v4());
        let admitted = service
            .submit(DeliverySubmitRequest {
                session_id: sid.clone(),
                task_id: "hot-hw-tts-task".to_owned(),
                input_segment_id: "seg-1".to_owned(),
                call_key: "call-1".to_owned(),
                payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
                    text: "热切换扬声器实测".to_owned(),
                    continue_work: false,
                    severity: DeliverySeverity::Normal,
                }),
            })
            .await
            .expect("submit hot-switched hardware speech");
        let target_id = admitted.id.parse::<u64>().unwrap_or(0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut final_stage = None;
        while tokio::time::Instant::now() < deadline {
            if let Some(snap) = service
                .tracked_snapshots()
                .into_iter()
                .find(|e| e.session_id == sid && e.id == target_id)
                && matches!(snap.audio_stage, AudioStage::Terminal(_))
            {
                final_stage = Some(snap.audio_stage);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            final_stage,
            Some(AudioStage::Terminal(AudioTerminalReason::Completed)),
            "hardware playback after hot-switch must complete"
        );
        state.shutdown_embedded_daemon_async().await;
    }
}
