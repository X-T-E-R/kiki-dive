//! What the service reports about its own controls: the action that waits for
//! the user, and whether shortcuts, listening and the on-screen hints work.

use std::sync::PoisonError;

use cua_contract::{CoreAction, Target};
use deskdive::{
    control::{ControlSurfaceState, HotkeyMonitorHealth, HudCapabilities, PendingApproval, SpeechListenStatus},
    daemon::ipc::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
    overlay::ReviewAction,
};
use rust_cua::redact::redact_text;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{DesktopAppState, click_words};
use crate::host::{DesktopApp, DesktopEvent};

/// One action the assistant wants to do and is waiting to be allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingConfirmation {
    /// Of this request only; a later one gets another.
    pub id: Uuid,
    /// The action in the user's words. What it acts on is in the other fields.
    pub summary: String,
    pub target: Option<String>,
    pub application: Option<String>,
    /// What the assistant expects of it, in its own words; of several actions,
    /// each on a line.
    pub effect: Option<String>,
    /// When it is refused by itself, in Unix milliseconds. `None` until it can
    /// be answered.
    pub expires_at_ms: Option<u64>,
}

impl From<&PendingApproval> for PendingConfirmation {
    fn from(approval: &PendingApproval) -> Self {
        let expected = approval.effect.as_deref();
        let named = expected.and_then(|name| direct_action(name, &approval.action));
        let steps = approval.steps.iter().zip(1..);
        let steps: Vec<_> = steps.map(|(step, n)| format!("{n}. {}", step_words(step))).collect();
        Self {
            id: approval.approval_id,
            effect: match (&named, steps.is_empty()) {
                (Some(_), _) => None,
                (None, false) => Some(steps.join("\n")),
                (None, true) => expected.map(str::to_owned),
            },
            summary: named.unwrap_or_else(|| words(&approval.action)),
            target: approval.target.clone(),
            application: approval.application.clone(),
            expires_at_ms: approval.expires_at_ms,
        }
    }
}

fn words(action: &ReviewAction) -> String {
    match action {
        ReviewAction::Move => "移动指针".to_owned(),
        ReviewAction::Click { button, count } => click_words(*button, *count).to_owned(),
        ReviewAction::Drag => "拖动".to_owned(),
        ReviewAction::Scroll { .. } => "滚动".to_owned(),
        ReviewAction::Key { chord } => format!("按下 {}", chord.join("+")),
        ReviewAction::Text { characters } => format!("输入 {characters} 个字"),
        ReviewAction::Paste {
            characters: Some(characters),
        } => format!("粘贴 {characters} 个字"),
        ReviewAction::Paste { characters: None } => "粘贴".to_owned(),
        ReviewAction::Wait { ms } => format!("等待 {} 秒", ms.div_ceil(1000)),
        ReviewAction::LaunchApp => "打开应用".to_owned(),
        ReviewAction::OpenUrl => "打开网址".to_owned(),
        ReviewAction::FocusWindow => "切换窗口".to_owned(),
        ReviewAction::Block { steps } => format!("连续执行 {steps} 步"),
    }
}

/// The service names the actions on windows and controls in what it expects of
/// them. `None` for anything else, which the assistant wrote.
fn direct_action(name: &str, action: &ReviewAction) -> Option<String> {
    let words = match name {
        "Open URL" | "Press element" | "Set element value" => return Some(words(action)),
        "Observe desktop" => "查看屏幕",
        "List windows" => "查看打开的窗口",
        "Focus element" => "切换到控件",
        "Set window state to minimize" => "最小化窗口",
        "Set window state to maximize" => "最大化窗口",
        "Set window state to restore" => "还原窗口",
        "Set window state to close" => "关闭窗口",
        _ => {
            let (at, size) = name.strip_prefix("Set window bounds to ")?.split_once(' ')?;
            let (x, y) = at.split_once(',')?;
            let (width, height) = size.split_once('x')?;
            return Some(format!("把窗口移到 ({x}, {y})，大小 {width}×{height}"));
        }
    };
    Some(words.to_owned())
}

fn step_words(step: &CoreAction) -> String {
    let place = |target: &Target| match target {
        Target::Query(name) => name.split_whitespace().collect::<Vec<_>>().join(" "),
        Target::Point(at) => format!("{:.0}%, {:.0}%", at.x * 100.0, at.y * 100.0),
    };
    let on = |what: &str, target: Option<&Target>| match target.map(place).filter(|place| !place.is_empty()) {
        Some(place) => format!("{what}：{place}"),
        None => what.to_owned(),
    };
    match step {
        CoreAction::Move { target } => on("移动指针", Some(target)),
        CoreAction::Click { target, button, count } => on(click_words(*button, *count), Some(target)),
        CoreAction::MouseDown { target, .. } => on("按住鼠标", target.as_ref()),
        CoreAction::MouseUp { target, .. } => on("松开鼠标", target.as_ref()),
        CoreAction::Drag { from, to } => format!("从 {} 拖到 {}", place(from), place(to)),
        CoreAction::Scroll { target, .. } => on("滚动", Some(target)),
        CoreAction::Key { chord } => format!("按下 {}", chord.join("+")),
        CoreAction::KeyDown { key } => format!("按住 {key}"),
        CoreAction::KeyUp { key } => format!("松开 {key}"),
        CoreAction::ReleaseAll => "松开所有按键".to_owned(),
        CoreAction::Text(text) => format!("输入：{}", text.split_whitespace().collect::<Vec<_>>().join(" ")),
        CoreAction::Inspect { target } => on("查看", target.as_ref()),
        CoreAction::WaitMs(ms) => format!("等待 {} 秒", ms.div_ceil(1000)),
        CoreAction::Stop => "停止".to_owned(),
        CoreAction::Batch { steps } => format!("连续执行 {} 步", steps.len()),
    }
}

/// What the listener behind the shortcuts reports, which names the system's own
/// calls and codes: those follow what they mean.
fn monitor_failure(detail: &str) -> String {
    const KINDS: [(&str, &str); 3] = [
        ("Desktop unavailable: ", "系统没有让键盘监听启动"),
        ("Desktop operation failed: ", "键盘监听没能运行"),
        ("Desktop operation cancelled", "键盘监听被取消了"),
    ];
    let detail = redact_text(detail.trim());
    let known = KINDS.iter().find_map(|(kind, means)| Some((detail.strip_prefix(*kind)?, *means)));
    let (code, means) = known.unwrap_or((detail.as_str(), "键盘监听没能运行"));
    let means = match code {
        "CGEventTap disabled" => "系统停掉了键盘监听",
        "hook lost" => "系统撤掉了键盘监听",
        _ => means,
    };
    if code.is_empty() { means.to_owned() } else { format!("{means}（{code}）") }
}

/// Whether what the service needs to be controlled and to show itself works.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlHealth {
    /// While it is recovering no global shortcut works, not even the emergency
    /// stop.
    pub hotkeys: HotkeyMonitorHealth,
    pub speech: SpeechListenStatus,
    pub hud: HudCapabilities,
}

impl From<&ControlSurfaceState> for ControlHealth {
    fn from(surface: &ControlSurfaceState) -> Self {
        Self {
            hotkeys: HotkeyMonitorHealth {
                detail: surface.hotkeys.detail.as_deref().map(monitor_failure),
                ..surface.hotkeys.clone()
            },
            speech: SpeechListenStatus {
                detail: surface.speech.detail.as_deref().map(redact_text),
                ..surface.speech.clone()
            },
            hud: surface.hud,
        }
    }
}

fn waiting(surface: Option<&ControlSurfaceState>) -> Option<PendingConfirmation> {
    surface?.pending_approval.as_ref().map(PendingConfirmation::from)
}

/// The action that waits for the user, for a window that opens in the meantime.
#[must_use]
pub fn pending_confirmation(state: &DesktopAppState) -> Option<PendingConfirmation> {
    let surface = state.control_surface.lock().unwrap_or_else(PoisonError::into_inner);
    waiting(surface.as_ref())
}

/// See [`DesktopEvent::ControlHealth`].
#[must_use]
pub fn control_health(state: &DesktopAppState) -> Option<ControlHealth> {
    let surface = state.control_surface.lock().unwrap_or_else(PoisonError::into_inner);
    surface.as_ref().map(ControlHealth::from)
}

/// Allows or refuses the action `id` waits for.
///
/// # Errors
/// It is not waiting any more, or the service could not be told.
pub async fn answer_confirmation(state: &DesktopAppState, id: Uuid, allow: bool) -> Result<(), String> {
    // With its long default timeout: the service brings the window it is about
    // back to the front before it answers.
    let client = LocalIpcClient::new(state.ipc_endpoint.clone());
    let answer = IpcRequest::ApprovalRespond {
        approval_id: id,
        approve: allow,
    };
    match client.request(answer).await {
        Ok(IpcResponse::Accepted) => Ok(()),
        Ok(IpcResponse::Error { code, .. }) if code == "approval_not_pending" => {
            Err("这一步已经不在等待确认：可能已经超时，或在别处处理过了。".to_owned())
        }
        Ok(IpcResponse::Error { message, .. }) => Err(format!("没能完成确认：{}", redact_text(&message))),
        Ok(_) => Err("没能完成确认：本地服务返回了意外的结果。".to_owned()),
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            Err("本地服务没有及时回应，还不能确定这一步有没有执行。".to_owned())
        }
        Err(err) => Err(format!("没能把选择告诉本地服务（{err}）。")),
    }
}

impl DesktopAppState {
    /// Keeps what the service says and tells the UI what is different. What still
    /// arrives over a link that is `over` counts no more.
    pub(super) fn control_changed(&self, app: &DesktopApp, over: &CancellationToken, now: Option<ControlSurfaceState>) {
        let mut surface = self.control_surface.lock().unwrap_or_else(PoisonError::into_inner);
        if over.is_cancelled() {
            return;
        }
        let before = std::mem::replace(&mut *surface, now);
        let asked = waiting(surface.as_ref());
        if asked != waiting(before.as_ref()) {
            app.emit(DesktopEvent::Confirmation(asked));
        }
        let health = surface.as_ref().map(ControlHealth::from);
        if health != before.as_ref().map(ControlHealth::from) {
            app.emit(DesktopEvent::ControlHealth(health));
        }
    }
}

#[cfg(test)]
mod tests {
    use deskdive::{
        control::{ExecutionMode, HotkeyMonitorState},
        daemon::RuntimeSettingsPatch,
        desktop::MouseButton,
    };

    use super::*;
    use crate::test_support::{next_event, test_app};

    fn asking(id: Uuid) -> ControlSurfaceState {
        ControlSurfaceState {
            pending_approval: Some(PendingApproval {
                approval_id: id,
                action: ReviewAction::Click {
                    button: MouseButton::Right,
                    count: 1,
                },
                target: Some("删除".to_owned()),
                application: None,
                effect: None,
                steps: Vec::new(),
                summary: "Right click: 删除".to_owned(),
                expires_at_ms: Some(1),
            }),
            ..ControlSurfaceState::default()
        }
    }

    #[tokio::test]
    async fn an_action_that_waits_is_asked_until_the_service_is_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let mut events = app.subscribe();
        let (link, id) = (CancellationToken::new(), Uuid::new_v4());

        app.control_changed(&app, &link, Some(asking(id)));

        let asked = next_event(&mut events, "the question", |event| match event {
            DesktopEvent::Confirmation(asked) => Some(asked),
            _ => None,
        })
        .await
        .expect("one waits");
        assert_eq!((asked.id, asked.summary.as_str()), (id, "右键点击"));
        assert_eq!(pending_confirmation(&app), Some(asked));
        assert_eq!(
            control_health(&app).expect("connected").hotkeys.state,
            HotkeyMonitorState::Healthy
        );

        app.control_changed(&app, &link, None);

        let gone = next_event(&mut events, "the question goes", |event| match event {
            DesktopEvent::Confirmation(asked) => Some(asked),
            _ => None,
        })
        .await;
        assert_eq!((gone, control_health(&app)), (None, None));

        link.cancel();
        app.control_changed(&app, &link, Some(asking(id)));
        assert_eq!(pending_confirmation(&app), None, "of a service that was stopped");
    }

    #[tokio::test]
    async fn nobody_is_asked_unless_they_chose_to_be() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        app.ensure_embedded_daemon(Some(&app)).await.expect("service");
        let client = LocalIpcClient::new(app.ipc_endpoint.clone());
        let mode_after = async |mode| {
            let patch = RuntimeSettingsPatch {
                mode,
                ..Default::default()
            };
            match client.request(IpcRequest::UpdateSettings(patch)).await {
                Ok(IpcResponse::Settings(settings)) => settings.mode,
                other => panic!("unexpected answer: {other:?}"),
            }
        };

        assert_eq!(mode_after(None).await, ExecutionMode::Standard);
        assert_eq!(pending_confirmation(&app), None);
        let chosen = mode_after(Some(ExecutionMode::StepConfirm)).await;
        assert_eq!(chosen, ExecutionMode::StepConfirm);

        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn an_answer_nobody_waits_for_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        app.ensure_embedded_daemon(Some(&app)).await.expect("service");

        let late = answer_confirmation(&app, Uuid::new_v4(), true).await.unwrap_err();

        assert!(late.contains("已经不在等待确认"), "{late}");
        app.shutdown_embedded_daemon_async().await;
        answer_confirmation(&app, Uuid::new_v4(), true).await.unwrap_err();
    }

    #[tokio::test]
    async fn the_state_of_the_shortcuts_follows_the_service() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut events = app.subscribe();
        app.ensure_embedded_daemon(Some(&app)).await.expect("service");
        next_event(&mut events, "the service's controls", |event| match event {
            DesktopEvent::ControlHealth(health) => health,
            _ => None,
        })
        .await;

        app.shutdown_embedded_daemon_async().await;

        next_event(&mut events, "they are gone", |event| match event {
            DesktopEvent::ControlHealth(None) => Some(()),
            _ => None,
        })
        .await;
        assert_eq!(control_health(&app), None);
    }

    #[test]
    fn a_question_is_in_the_users_words() {
        use cua_contract::{DesktopDirect, NormPoint, WindowStateAction};
        use deskdive::control::desktop_ops::direct_review_details;

        let asked = |action, effect: Option<&str>, steps| {
            PendingConfirmation::from(&PendingApproval {
                approval_id: Uuid::nil(),
                action,
                target: None,
                application: None,
                effect: effect.map(str::to_owned),
                steps,
                summary: String::new(),
                expires_at_ms: None,
            })
        };
        let element = || "e1".to_owned();
        let window = || "w1".to_owned();
        let state = |state| DesktopDirect::SetWindowState { window: window(), state };
        for (request, words) in [
            (DesktopDirect::OpenUrl { url: "https://example.com".to_owned() }, "打开网址"),
            (DesktopDirect::ListWindows { query: None }, "查看打开的窗口"),
            (DesktopDirect::FocusWindow { window: window() }, "切换窗口"),
            (state(WindowStateAction::Minimize), "最小化窗口"),
            (state(WindowStateAction::Maximize), "最大化窗口"),
            (state(WindowStateAction::Restore), "还原窗口"),
            (state(WindowStateAction::Close), "关闭窗口"),
            (
                DesktopDirect::SetWindowBounds {
                    window: window(),
                    monitor_id: None,
                    x: 10,
                    y: 20,
                    width: 300,
                    height: 400,
                },
                "把窗口移到 (10, 20)，大小 300×400",
            ),
            (DesktopDirect::Press { element: element() }, "点击"),
            (DesktopDirect::Set { element: element(), value: "你好".to_owned() }, "输入 2 个字"),
            (DesktopDirect::Focus { element: element() }, "切换到控件"),
            (
                DesktopDirect::ObserveView {
                    request: Default::default(),
                    cursor_mode: Default::default(),
                },
                "查看屏幕",
            ),
        ] {
            let details = direct_review_details(&request);
            let asked = asked(details.action.clone(), details.effect.as_deref(), Vec::new());
            assert_eq!((asked.summary.as_str(), asked.effect), (words, None), "{request:?}");
        }

        let expected = asked(ReviewAction::LaunchApp, Some("记事本打开"), Vec::new());
        assert_eq!(expected.effect.as_deref(), Some("记事本打开"), "the assistant's own words");

        let steps = vec![
            CoreAction::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.25 }),
                button: MouseButton::Left,
                count: 1,
            },
            CoreAction::Text("你好 世界".to_owned()),
            CoreAction::KeyDown { key: "ctrl".to_owned() },
        ];
        let batch = asked(
            ReviewAction::Block { steps: 3 },
            Some("1. Click: 50%, 25%\n2. Type text (5 chars): 你好 世界\n3. Click: Hold ctrl"),
            steps,
        );
        assert_eq!(batch.summary, "连续执行 3 步");
        assert_eq!(batch.effect.as_deref(), Some("1. 点击：50%, 25%\n2. 输入：你好 世界\n3. 按住 ctrl"));
    }

    #[test]
    fn why_no_shortcut_works_is_in_the_users_words() {
        use deskdive::desktop::DesktopError;

        let told = |error: &DesktopError| {
            let mut surface = ControlSurfaceState::default();
            surface.hotkeys.detail = Some(error.to_string());
            ControlHealth::from(&surface).hotkeys.detail.expect("a reason")
        };
        for (error, words) in [
            (DesktopError::Unavailable("CGEventTapCreate".into()), "系统没有让键盘监听启动（CGEventTapCreate）"),
            (DesktopError::Backend("CGEventTap disabled".into()), "系统停掉了键盘监听（CGEventTap disabled）"),
            (DesktopError::Backend("hook lost".into()), "系统撤掉了键盘监听（hook lost）"),
            (DesktopError::Backend("os error 5".into()), "键盘监听没能运行（os error 5）"),
            (DesktopError::Cancelled, "键盘监听被取消了"),
        ] {
            assert_eq!(told(&error), words);
        }
    }
}
