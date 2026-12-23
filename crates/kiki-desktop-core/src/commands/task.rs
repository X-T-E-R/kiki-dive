//! Handing the user's text to the running conversation or to SkyDive.

use std::path::PathBuf;

use cua_brain::skydive::UserTextFollowUp;
use deskdive::config::AppConfig;
use rust_cua::{
    brain_run::{BrainRunResult, ChatFollowUpRequest, InputSource},
    redact::redact_text,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    ActiveEngineChannel, ActiveEngineSession, DesktopAppState, emit_assistant_snapshot, query_daemon_status_detail,
    submit_chat_task,
};
use crate::{
    assistant_power::{
        AssistantControlState, AssistantEngineKind, AssistantPhase, AssistantPowerState, AssistantSnapshot,
        ESTOP_NOTICE, default_engine_from_config,
    },
    host::DesktopApp,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapsuleTaskOutcome {
    Accepted,
    Completed,
    Cancelled,
    Superseded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTaskReceipt {
    pub ok: bool,
    pub outcome: CapsuleTaskOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub task_id: Option<String>,
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_session_id: Option<String>,
    #[serde(default)]
    pub session_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
    pub engine: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    /// What did not work beside the answer. The answer itself stands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One submission: who receives it and how its receipt is filled in.
pub(super) struct Submission<'a> {
    state: &'a DesktopAppState,
    pub(super) id: String,
    pub(super) engine: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) work_session_id: Option<String>,
    pub(super) epoch: u64,
}

impl<'a> Submission<'a> {
    pub(super) fn new(state: &'a DesktopAppState, id: String, power: &AssistantSnapshot) -> Self {
        Self {
            state,
            id,
            engine: None,
            session_id: None,
            work_session_id: power.work_session_id.clone(),
            epoch: power.session_epoch,
        }
    }

    pub(super) fn receipt(self, outcome: CapsuleTaskOutcome) -> CapsuleTaskReceipt {
        CapsuleTaskReceipt {
            ok: matches!(outcome, CapsuleTaskOutcome::Accepted | CapsuleTaskOutcome::Completed),
            outcome,
            code: None,
            task_id: None,
            session_id: self.session_id,
            work_session_id: self.work_session_id,
            session_epoch: self.epoch,
            submission_id: Some(self.id),
            engine: self.engine,
            summary: None,
            error: None,
            warnings: Vec::new(),
        }
    }

    /// For what the chat engine sent back.
    pub(super) fn returned(mut self, result: BrainRunResult) -> CapsuleTaskReceipt {
        self.session_id = Some(result.session_id.to_string());
        let (outcome, code) = if result.stopped {
            (CapsuleTaskOutcome::Cancelled, Some("stopped_by_user".to_owned()))
        } else if result.completed {
            (CapsuleTaskOutcome::Completed, None)
        } else {
            (CapsuleTaskOutcome::Accepted, None)
        };
        CapsuleTaskReceipt {
            code,
            task_id: Some(result.task_id.to_string()),
            summary: Some(summary_text(&result.summary)),
            warnings: result.warnings,
            ..self.receipt(outcome)
        }
    }

    pub(super) fn failed(self, code: &str, error: impl Into<String>) -> CapsuleTaskReceipt {
        CapsuleTaskReceipt {
            code: Some(code.to_owned()),
            error: Some(error.into()),
            ..self.receipt(CapsuleTaskOutcome::Failed)
        }
    }

    /// For a submission the user's own stop or restart cut off.
    pub(super) fn ended(self) -> CapsuleTaskReceipt {
        let now = self.state.assistant_power.snapshot();
        let restarted = now.session_epoch != self.epoch
            && matches!(now.power, AssistantPowerState::On | AssistantPowerState::Starting);
        let (outcome, code) = if restarted {
            (CapsuleTaskOutcome::Superseded, "session_superseded")
        } else {
            (CapsuleTaskOutcome::Cancelled, "cancelled_by_stop")
        };
        CapsuleTaskReceipt {
            code: Some(code.to_owned()),
            ..self.receipt(outcome)
        }
    }

    /// For a submission meant for a session that is over.
    fn stale(mut self) -> CapsuleTaskReceipt {
        self.epoch = self.state.assistant_power.current_epoch();
        CapsuleTaskReceipt {
            code: Some("stale_session_epoch".to_owned()),
            error: Some("该指令属于上一代会话，已过期，不会注入当前新会话。".to_owned()),
            ..self.receipt(CapsuleTaskOutcome::Superseded)
        }
    }

    /// Whether the session it was sent to is still the current one.
    pub(super) fn is_current(&self, cancel: &CancellationToken) -> bool {
        !cancel.is_cancelled() && self.state.assistant_power.current_epoch() == self.epoch
    }
}

pub(super) fn absolute_config_dir(state: &DesktopAppState) -> PathBuf {
    if state.config_dir.is_absolute() {
        return state.config_dir.clone();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&state.config_dir))
        .unwrap_or_else(|_| state.config_dir.clone())
}

/// Hands the user's text to the assistant: a running turn takes it as a
/// correction, an idle assistant starts a turn. Returns once the turn is over.
pub async fn submit_capsule_task(
    app: &DesktopApp,
    prompt: String,
    engine: Option<String>,
    session_id: Option<String>,
    submission_id: Option<String>,
    expected_epoch: Option<u64>,
) -> CapsuleTaskReceipt {
    submit_capsule_task_with_app(
        app,
        Some(app),
        prompt,
        engine,
        session_id,
        submission_id,
        expected_epoch,
    )
    .await
}

pub async fn submit_capsule_task_impl(
    state: &DesktopAppState,
    prompt: String,
    engine: Option<String>,
    session_id: Option<String>,
) -> CapsuleTaskReceipt {
    submit_capsule_task_with_app(state, None, prompt, engine, session_id, None, None).await
}

pub async fn submit_capsule_task_with_app(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    prompt: String,
    engine: Option<String>,
    session_id: Option<String>,
    submission_id: Option<String>,
    expected_epoch: Option<u64>,
) -> CapsuleTaskReceipt {
    submit_capsule_task_with_source(
        state,
        app,
        prompt,
        engine,
        session_id,
        submission_id,
        expected_epoch,
        InputSource::Text,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn submit_capsule_task_with_source(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    prompt: String,
    engine: Option<String>,
    session_id: Option<String>,
    submission_id: Option<String>,
    expected_epoch: Option<u64>,
    input_source: InputSource,
) -> CapsuleTaskReceipt {
    let given = |value: Option<String>| value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let power = state.assistant_power.snapshot();
    let id = given(submission_id).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut submission = Submission {
        engine: given(engine),
        session_id: given(session_id),
        ..Submission::new(state, id, &power)
    };
    if expected_epoch.is_some_and(|expected| expected != power.session_epoch) {
        return submission.stale();
    }
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return submission.failed("empty_prompt", "请输入指令内容。");
    }
    let (config, _legacy, load_err) = state.load_config_checked();
    if load_err.is_some() {
        return submission.failed("config_invalid", "配置文件无法读取或格式无效，请先修复配置。");
    }
    // Without a choice, whoever is on takes it.
    let engine = match submission.engine.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None if power.power == AssistantPowerState::On => power.engine,
        None => default_engine_from_config(&config),
        Some("chat") => AssistantEngineKind::Chat,
        Some("skydive") => AssistantEngineKind::Skydive,
        Some(_) => {
            submission.engine = None;
            return submission.failed("invalid_engine", "不支持的执行引擎，请选择 SkyDive 或通用对话。");
        }
    };
    submission.engine = Some(engine.as_str().to_owned());
    if power.power != AssistantPowerState::On || power.control == AssistantControlState::EstopLatched {
        return submission.failed("assistant_off", "助手当前未开启，请先开启助手后再发送指令。");
    }
    let Some(cancel) = state.assistant_power.current_cancel_token().filter(|token| !token.is_cancelled()) else {
        return submission.ended();
    };

    let started = std::time::Instant::now();
    tracing::info!(
        engine = engine.as_str(),
        prompt_chars = prompt.chars().count(),
        submission_id = %submission.id,
        has_session_id = submission.session_id.is_some(),
        "submit_capsule_task_begin"
    );
    let id = submission.id.clone();
    let spoken = input_source != InputSource::Text;
    state.turn_requested(app, &id, submission.epoch, power.engine, prompt, spoken);
    let receipt = deliver(state, app, submission, &config, prompt, engine, power.engine, cancel, input_source).await;
    state.turn_answered(app, &id, &receipt);
    tracing::info!(
        engine = engine.as_str(),
        ok = receipt.ok,
        outcome = ?receipt.outcome,
        elapsed_ms = started.elapsed().as_millis(),
        session_id = receipt.session_id.as_deref().unwrap_or(""),
        error = receipt.error.as_deref().map(redact_text).unwrap_or_default(),
        "submit_capsule_task_done"
    );
    receipt
}

/// Gives the text to the engine that is on, and waits for what comes of it.
#[allow(clippy::too_many_arguments)]
async fn deliver(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    mut submission: Submission<'_>,
    config: &AppConfig,
    prompt: &str,
    engine: AssistantEngineKind,
    powered: AssistantEngineKind,
    cancel: CancellationToken,
    input_source: InputSource,
) -> CapsuleTaskReceipt {
    match query_daemon_status_detail(&state.ipc_endpoint).await {
        Ok((_, cua_contract::SessionState::Terminated)) => {
            state.notice_outside_estop(app).await;
            return submission.failed("daemon_terminated", ESTOP_NOTICE);
        }
        Ok(_) => {}
        Err(_) => {
            if !state.auto_spawn_embedded_daemon || state.ensure_embedded_daemon(app).await.is_err() {
                return submission.failed("daemon_unavailable", "未连接到本地守护服务，无法发送指令。");
            }
        }
    }
    if !submission.is_current(&cancel) {
        return submission.stale();
    }
    let live = state.active_session().filter(|active| {
        active.session_epoch == submission.epoch && !active.cancel.is_cancelled() && active.channel.is_open()
    });
    if let Some(requested) = submission.session_id.take() {
        return match live {
            Some(active) if active.session_id == requested => {
                submit_followup_to_active_session(state, app, active, prompt, submission, input_source).await
            }
            _ => submission.failed(
                "session_mismatch",
                "指定的活动会话已结束或标识不一致，请开启新会话后再发送。",
            ),
        };
    }
    // SkyDive never gets a second session next to the live one.
    if engine == AssistantEngineKind::Skydive || powered == AssistantEngineKind::Skydive {
        submission.engine = Some("skydive".to_owned());
        return match live {
            Some(active) if active.engine == "skydive" => {
                submit_followup_to_active_session(state, app, active, prompt, submission, input_source).await
            }
            _ => submission.failed(
                "skydive_not_ready",
                "SkyDive 实时会话尚未就绪或已断开，请先通过电源开关开启 SkyDive。",
            ),
        };
    }
    match live {
        Some(active) if active.engine == "chat" => {
            submit_followup_to_active_session(state, app, active, prompt, submission, input_source).await
        }
        _ => submit_chat_task(state, app, config, prompt, cancel, submission, input_source).await,
    }
}

async fn submit_followup_to_active_session(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    active: ActiveEngineSession,
    prompt: &str,
    mut submission: Submission<'_>,
    input_source: InputSource,
) -> CapsuleTaskReceipt {
    let epoch = active.session_epoch;
    submission.engine = Some(active.engine.clone());
    submission.session_id = Some(active.session_id.clone());
    let Some(inflight_snap) = state.assistant_power.update_in_flight(epoch, 1) else {
        return submission.ended();
    };
    if let Some(app) = app {
        emit_assistant_snapshot(app, state, &inflight_snap);
    }
    let receipt = match active.channel {
        ActiveEngineChannel::Chat(tx) => {
            if let Some(thinking) = state.assistant_power.set_live_phase(epoch, Some(AssistantPhase::Thinking))
                && let Some(app) = app
            {
                emit_assistant_snapshot(app, state, &thinking);
            }
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let request = ChatFollowUpRequest::steer(prompt.to_owned(), input_source, reply_tx);
            let answer = match tx.send(request) {
                Ok(()) => reply_rx.await.map_err(|_| ("chat_interrupted", "活动对话会话已中断。")),
                Err(_) => Err(("chat_channel_closed", "活动对话会话已结束，请重新发送。")),
            };
            match answer {
                Ok(Ok(result)) => submission.returned(result),
                _ if !submission.is_current(&active.cancel) => submission.ended(),
                Ok(Err(err)) => submission.failed("chat_turn_failed", redact_text(&err)),
                Err((code, message)) => submission.failed(code, message),
            }
        }
        ActiveEngineChannel::Skydive { text_tx, .. } => {
            let id = submission.id.clone();
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let request = UserTextFollowUp {
                text: prompt.to_owned(),
                submission_id: id.clone(),
                reply: reply_tx,
            };
            let answer = match text_tx.send(request) {
                Ok(()) => reply_rx.await.map_err(|_| ("skydive_closed", "活动 SkyDive 会话已关闭。")),
                Err(_) => Err(("skydive_channel_closed", "活动 SkyDive 会话已结束，请重新发送。")),
            };
            match answer {
                Ok(Ok(())) => CapsuleTaskReceipt {
                    task_id: Some(id),
                    summary: Some("已送达当前 SkyDive 会话。".to_owned()),
                    ..submission.receipt(CapsuleTaskOutcome::Accepted)
                },
                _ if !submission.is_current(&active.cancel) => submission.ended(),
                Ok(Err(err)) => submission.failed(
                    "skydive_followup_failed",
                    format!("向 SkyDive 会话续发失败：{}", redact_text(&err)),
                ),
                Err((code, message)) => submission.failed(code, message),
            }
        }
    };
    if let Some(done_snap) = state.assistant_power.update_in_flight(epoch, -1)
        && let Some(app) = app
    {
        emit_assistant_snapshot(app, state, &done_snap);
    }
    receipt
}

fn summary_text(summary: &str) -> String {
    match summary.trim() {
        "" => "指令已完成。".to_owned(),
        summary => redact_text(summary),
    }
}

#[cfg(test)]
mod tests {
    use deskdive::config::DefaultEngine;

    use super::*;
    use crate::{
        commands::{TurnOutcome, current_turn},
        test_support::{TestDaemon, chat_result, save_app_config_core},
    };

    /// Chat is on while the settings prefer SkyDive.
    async fn chat_on(daemon: &TestDaemon) -> (tempfile::TempDir, DesktopApp, u64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        state.ipc_endpoint = daemon.endpoint.clone();
        let app = DesktopApp::new(state, tokio::runtime::Handle::current());
        let mut config = AppConfig::default();
        config.control.default_engine = Some(DefaultEngine::Skydive);
        save_app_config_core(&app, &config).expect("save");
        let (epoch, _, _) = app.assistant_power.begin_start(AssistantEngineKind::Chat);
        app.assistant_power.mark_started(epoch, Default::default()).expect("on");
        (dir, app, epoch)
    }

    fn join_chat(app: &DesktopApp, epoch: u64) -> tokio::sync::mpsc::UnboundedReceiver<ChatFollowUpRequest> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *app.active_engine_session.lock().expect("slot") = Some(ActiveEngineSession {
            session_id: "live".to_owned(),
            engine: "chat".to_owned(),
            session_epoch: epoch,
            cancel: app.assistant_power.current_cancel_token().expect("on"),
            channel: ActiveEngineChannel::Chat(tx),
        });
        rx
    }

    async fn say(app: &DesktopApp, text: &str) -> CapsuleTaskReceipt {
        submit_capsule_task(app, text.to_owned(), None, None, None, None).await
    }

    #[tokio::test]
    async fn text_goes_to_the_engine_that_is_on_whatever_the_default_is() {
        let daemon = TestDaemon::start(false).await;
        let (_dir, app, epoch) = chat_on(&daemon).await;
        let mut heard = join_chat(&app, epoch);
        tokio::spawn(async move {
            let request = heard.recv().await.expect("heard");
            let _ = request.reply.send(Err(format!("听到了{}", request.prompt)));
        });

        let receipt = say(&app, "继续").await;

        assert_eq!(receipt.engine.as_deref(), Some("chat"));
        assert_eq!(receipt.error.as_deref(), Some("听到了继续"));
        let turn = current_turn(&app).expect("turn");
        assert_eq!(turn.engine, AssistantEngineKind::Chat);
        assert_eq!(
            turn.outcome,
            Some(TurnOutcome::Failed {
                message: "听到了继续".to_owned()
            })
        );
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn a_turn_the_user_stopped_is_neither_answered_nor_failed() {
        let daemon = TestDaemon::start(false).await;
        let (_dir, app, epoch) = chat_on(&daemon).await;
        for (stopped, outcome) in [(true, TurnOutcome::Cancelled), (false, TurnOutcome::Answered)] {
            let mut heard = join_chat(&app, epoch);
            tokio::spawn(async move {
                let request = heard.recv().await.expect("heard");
                let result = BrainRunResult {
                    completed: !stopped,
                    stopped,
                    warnings: vec!["记忆没有写入。".to_owned()],
                    ..chat_result("好了。")
                };
                let _ = request.reply.send(Ok(result));
            });

            let receipt = say(&app, "整理桌面").await;

            assert_eq!(receipt.ok, !stopped);
            assert_eq!(receipt.warnings, ["记忆没有写入。"]);
            let turn = current_turn(&app).expect("turn");
            assert_eq!(turn.outcome, Some(outcome));
            assert_eq!(turn.warnings, ["记忆没有写入。"]);
        }
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn turning_the_assistant_off_cancels_the_turn() {
        let daemon = TestDaemon::start(false).await;
        let (_dir, app, epoch) = chat_on(&daemon).await;
        let mut heard = join_chat(&app, epoch);
        let sender = app.clone();
        let sent = tokio::spawn(async move { say(&sender, "整理桌面").await });
        let request = heard.recv().await.expect("heard");
        assert!(current_turn(&app).expect("turn").is_running());

        let (_, cancel, _) = app.assistant_power.begin_stop();
        cancel.expect("running").cancel();
        drop(request);

        let receipt = sent.await.expect("receipt");
        assert_eq!(receipt.outcome, CapsuleTaskOutcome::Cancelled);
        let turn = current_turn(&app).expect("turn");
        assert_eq!(turn.outcome, Some(TurnOutcome::Cancelled));
        daemon.shutdown().await;
    }
}
