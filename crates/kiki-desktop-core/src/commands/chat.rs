//! One turn of the general conversation.

use std::sync::{Arc, Mutex};

use cua_brain::catalog::SendUserMessageArgs;
use kiki_dive_contract::DeliverySeverity;
use kiki_dive_runtime::{
    config::{AppConfig, RoleRoute, lenient::human_rule},
    delivery::{DeliverySubmitPayload, DeliverySubmitRequest},
    models::{CapabilityRole, Catalog},
};
use kiki_dive_cli::brain_run::BrainConfig;
use tokio_util::sync::CancellationToken;

use super::{
    ActiveEngineChannel, ActiveEngineSession, ActiveSessionGuard, CapsuleTaskReceipt,
    DesktopAppState, Submission, absolute_config_dir, emit_assistant_snapshot,
};
use crate::{
    assistant_power::{AssistantEngineKind, AssistantPhase},
    host::DesktopApp,
};

/// What a conversation with `config` runs on, or what to tell the user to change.
pub(super) fn brain_config(config: &AppConfig) -> Result<BrainConfig, String> {
    BrainConfig::from_app(config).map_err(|err| {
        tracing::warn!(error = %err, "the model settings cannot be used");
        let reason = config
            .broken_rule()
            .or_else(|| unusable_fallback(config))
            .unwrap_or_else(|| "请检查对话服务、画面与朗读的设置".to_owned());
        format!("模型配置无效：{reason}")
    })
}

/// The first service to fall back to that no request can be sent to.
fn unusable_fallback(config: &AppConfig) -> Option<String> {
    let catalog = Catalog::builtin();
    config.routing.brain_fallbacks.iter().find_map(|route| {
        let id = route.provider();
        let mut provider = config.providers.get(id)?.clone();
        if let RoleRoute::WithModel { model, .. } = route {
            provider.model = Some(model.clone());
        }
        let err = catalog.resolve_provider(id, &provider, CapabilityRole::Brain).err()?;
        let name = provider.display_name.as_deref().unwrap_or(id);
        Some(format!("备用服务「{name}」用不了：{}", human_rule(&err.to_string())))
    })
}

pub(super) async fn submit_chat_task(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    config: &AppConfig,
    prompt: &str,
    parent_cancel: CancellationToken,
    mut submission: Submission<'_>,
    input_source: kiki_dive_cli::brain_run::InputSource,
) -> CapsuleTaskReceipt {
    let epoch = submission.epoch;
    let brain = match brain_config(config) {
        Ok(brain) => brain,
        Err(why) => return submission.failed("brain_config_invalid", why),
    };
    let run_dir = absolute_config_dir(state).join("run");
    let Ok(ledger) = kiki_dive_runtime::telemetry::JsonlLedger::new(run_dir.clone()) else {
        return submission.failed(
            "ledger_init_failed",
            "无法初始化任务记录目录，请检查本机配置目录权限。",
        );
    };
    let Some(inflight_snap) = state.assistant_power.update_in_flight(epoch, 1) else {
        return submission.ended();
    };
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &inflight_snap);
    }
    if let Some(thinking_snap) = state
        .assistant_power
        .set_live_phase(epoch, Some(AssistantPhase::Thinking))
        && let Some(app_handle) = app
    {
        emit_assistant_snapshot(app_handle, state, &thinking_snap);
    }
    let _byok_guard = state.byok_tracker.enter();
    let (followup_tx, followup_rx) = tokio::sync::mpsc::unbounded_channel();
    let active_guard = Arc::new(ActiveSessionGuard::new(&state.active_engine_session));
    let guard_for_cb = Arc::clone(&active_guard);
    let power_for_cb = Arc::clone(&state.assistant_power);
    let power_for_bound = Arc::clone(&state.assistant_power);
    let run_dir_for_bound = run_dir.clone();
    let cancel = parent_cancel.child_token();
    let cancel_for_cb = cancel.clone();
    let work_session_uuid = state.assistant_power.current_work_session_id(epoch);
    let (resume_session_path, resume_session_id) = state
        .assistant_power
        .active_conversation_pointer()
        .filter(|ptr| {
            ptr.engine == AssistantEngineKind::Chat
                && work_session_uuid
                    .is_none_or(|work_id| ptr.work_session_id == work_id.to_string())
        })
        .and_then(|ptr| {
            let rel = ptr.log_rel_path?;
            // W03: Never silently treat a previously bound journal whose file is missing/corrupt
            // as a brand-new `+ 新会话`; pass the bound path directly to `SessionStore::open_existing`
            // so `brain_run` validates file existence and header ID honestly without overwriting the pointer.
            Some((Some(run_dir.join(&rel)), ptr.header_session_id))
        })
        .unwrap_or((None, None));
    let bound_resume_path_for_diag = resume_session_path.clone();
    let bound_persist_warning: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let warning_for_bound = Arc::clone(&bound_persist_warning);
    let pending_ready_for_cb = Arc::clone(&state.voice_chat_first_turn_pending);
    let hooks = kiki_dive_cli::brain_run::ChatSessionHooks {
        session_id: work_session_uuid,
        input_source,
        resume_session_path,
        resume_session_id,
        on_session_ready: Some(Box::new(move |real_session_id| {
            let _ = guard_for_cb.register_for_epoch(
                &power_for_cb,
                ActiveEngineSession {
                    session_id: real_session_id,
                    engine: "chat".to_owned(),
                    session_epoch: epoch,
                    cancel: cancel_for_cb.clone(),
                    channel: ActiveEngineChannel::Chat(followup_tx),
                },
            );
            if let Some(ready_tok) = pending_ready_for_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                ready_tok.cancel();
            }
        })),
        on_journal_bound: Some(Box::new(move |binding| {
            let Some(work_uuid) = work_session_uuid else {
                return;
            };
            let rel = binding
                .journal_path
                .strip_prefix(&run_dir_for_bound)
                .ok()
                .and_then(|p| p.to_str())
                .map(|s| s.replace('\\', "/"))
                .or_else(|| {
                    binding
                        .journal_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                });
            if let Some(ptr) = power_for_bound.bind_conversation_log(
                work_uuid,
                AssistantEngineKind::Chat,
                Some(binding.journal_session_id),
                rel,
            ) {
                crate::session_trace::remember_in_memory_active_pointer(
                    &run_dir_for_bound,
                    Some(&ptr),
                );
                if let Err(err) = crate::session_trace::save_active_conversation_pointer(
                    &run_dir_for_bound,
                    Some(&ptr),
                ) {
                    tracing::warn!(
                        error = %err,
                        "failed to persist chat journal pointer in on_journal_bound"
                    );
                    if let Ok(mut warn_slot) = warning_for_bound.lock() {
                        *warn_slot = Some(
                            "会话索引暂未写入磁盘，本轮内容已保留，请勿重发。".to_owned(),
                        );
                    }
                }
            }
        })),
        on_turn_event: app.cloned().map(|app| {
            let tell: kiki_dive_cli::brain_run::ChatTurnListener =
                Arc::new(move |event| app.chat_event(Some(&app), epoch, event));
            tell
        }),
        followup_rx: Some(followup_rx),
        cancellation: Some(cancel.clone()),
        auto_compact_threshold_live: Some(Arc::clone(&state.chat_auto_compact_threshold_live)),
        assistant_card: app.cloned().map(|app| {
            Arc::new(DesktopAppCardBridge(app))
                as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        }),
        ..kiki_dive_cli::brain_run::ChatSessionHooks::default()
    };
    let result = kiki_dive_cli::brain_run::execute_prompt_with_hooks(
        prompt,
        &brain,
        &state.ipc_endpoint,
        &ledger,
        &run_dir,
        None,
        hooks,
    )
    .await;
    if let Some(done_snap) = state.assistant_power.update_in_flight(epoch, -1)
        && let Some(app_handle) = app
    {
        emit_assistant_snapshot(app_handle, state, &done_snap);
    }
    drop(active_guard);

    let metadata_persist_warning = bound_persist_warning
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());

    if let Some(app) = app {
        crate::session_trace::spawn_auto_session_cleanup(app);
    }
    match result {
        Ok(mut result) => {
            if !submission.is_current(&parent_cancel) {
                submission.session_id = Some(result.session_id.to_string());
                return submission.ended();
            }
            result.warnings.extend(metadata_persist_warning);
            submission.returned(result)
        }
        Err(_) if !submission.is_current(&parent_cancel) => submission.ended(),
        Err(err) => {
            let raw_err = err.to_string();
            let is_bound_journal_unavailable = bound_resume_path_for_diag.as_ref().is_some_and(|resume_path| {
                !resume_path.exists()
                    || raw_err.contains("Could not open existing zenpi session journal")
                    || raw_err.contains("Session journal id mismatch")
                    || raw_err.contains("session journal")
            });
            if is_bound_journal_unavailable {
                let diag = "上次记录已不可用（原会话日志缺失或已损坏），未静默新建会话。请恢复原日志文件，或点击「+ 新会话」开启新对话。";
                tell_user(state, &submission, "journal-unavailable", diag).await;
                return submission.failed("chat_journal_unavailable", diag);
            }
            let message = raw_err;
            if input_source == kiki_dive_cli::brain_run::InputSource::VoiceAsr {
                // Whoever speaks may not be looking.
                tell_user(state, &submission, "voice-turn-failed", &format!("没能完成：{message}")).await;
            }
            submission.failed("chat_exec_failed", message)
        }
    }
}

/// Puts an alert among the assistant's messages, where it is also read out.
async fn tell_user(state: &DesktopAppState, submission: &Submission<'_>, about: &str, text: &str) {
    let Some(delivery) = state.embedded_delivery_service() else {
        return;
    };
    let request = DeliverySubmitRequest {
        session_id: submission.work_session_id.clone().unwrap_or_else(|| "chat".to_owned()),
        task_id: submission.id.clone(),
        input_segment_id: submission.id.clone(),
        call_key: format!("{about}-{}", submission.epoch),
        payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
            text: text.to_owned(),
            continue_work: false,
            severity: DeliverySeverity::Alert,
        }),
    };
    if let Err(err) = delivery.submit(request).await {
        tracing::warn!(error = %err, "alert_not_delivered");
    }
}

/// Connects the live NSH floating assistant card (`crate::capsule`) to
/// `kiki_dive_cli::tool_wiring::DesktopE1Runtime` for tail-packet occupancy
/// reporting and temporary pre-action dodging without touching user config.
pub(crate) struct DesktopAppCardBridge(pub(crate) DesktopApp);

impl kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge for DesktopAppCardBridge {
    fn current_card(&self) -> Option<kiki_dive_cli::tool_wiring::AssistantCardSnapshot> {
        let (rect, in_screenshots) = crate::capsule::live_rect(&self.0)?;
        Some(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
            rect: divekit_contract::Rect {
                x: rect.x,
                y: rect.y,
                width: rect.w,
                height: rect.h,
            },
            in_screenshots,
        })
    }

    fn place_temporarily(&self, target: divekit_contract::Rect) -> Option<divekit_contract::Rect> {
        let desired = crate::capsule::layout::PhysicalRect::new(
            target.x,
            target.y,
            target.width,
            target.height,
        );
        match crate::capsule::dodge_temporarily(&self.0, desired) {
            Ok(Some(actual)) => Some(divekit_contract::Rect {
                x: actual.x,
                y: actual.y,
                width: actual.w,
                height: actual.h,
            }),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(error = %err, "assistant card temporary dodge failed");
                None
            }
        }
    }

    fn set_active_paths(
        &self,
        screen_bounds: divekit_contract::Rect,
        points: Vec<(i32, i32)>,
        segments: Vec<((i32, i32), (i32, i32))>,
    ) {
        crate::capsule::set_active_dodge_paths(&self.0, screen_bounds, points, segments);
    }

    fn clear_active_paths(&self) {
        crate::capsule::clear_active_dodge_paths(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::config::ProviderConfig;

    use super::*;

    #[test]
    fn model_settings_that_cannot_be_used_say_why_in_the_users_words() {
        let mut config = AppConfig::default();
        let service = |model: Option<&str>| ProviderConfig {
            kind: "openai-compat".to_owned(),
            endpoint: Some("https://models.invalid/v1".to_owned()),
            model: model.map(str::to_owned),
            ..ProviderConfig::default()
        };
        config.providers.insert("main".to_owned(), service(Some("m-1")));
        config.providers.insert("spare".to_owned(), service(None));
        config.routing.brain = RoleRoute::Named("main".to_owned());
        assert!(brain_config(&config).is_ok());

        config.routing.brain_fallbacks = vec![RoleRoute::Named("spare".to_owned())];
        assert_eq!(
            brain_config(&config).err().as_deref(),
            Some("模型配置无效：备用服务「spare」用不了：没有填模型")
        );

        config.routing.brain_fallbacks.clear();
        config.routing.brain = RoleRoute::Named("spare".to_owned());
        assert_eq!(
            brain_config(&config).err().as_deref(),
            Some("模型配置无效：routing.brain：服务「spare」不能用于此处，请检查它的协议、模型和地址")
        );
    }
}
