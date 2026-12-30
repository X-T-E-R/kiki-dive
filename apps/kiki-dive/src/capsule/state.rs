//! The capsule's own state, and what its controls ask of the backend. What
//! fails shows on the capsule: the settings window may not be open.

use kiki_dive_runtime::{
    config::{CapsuleStyle, DefaultEngine},
    control::{HotkeyMonitorFault, HotkeyMonitorState},
};
use kiki_desktop_core::{
    DesktopApp,
    assistant_power::{AssistantEngineKind, AssistantSnapshot, default_engine_from_config},
    capsule::layout::CapsuleState,
    commands::{self, ControlReceipt, SystemPermission, capsule_mode_from_style},
};
use nsh_core::prelude::*;

use super::{
    asking::Asking,
    conversation::{History, Message},
    frame::Frame,
    status::{Power, PowerAction, Status, next_mic},
};
use crate::{
    engines::{Missing, missing},
    store::Store,
};

/// The setting whose saving the capsule reports itself.
const ENGINE_FIELD: &str = "capsule-engine";

/// Something asked of the backend that has not ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Power(PowerAction),
    /// Out of an emergency stop, without turning the assistant on.
    Recover,
    /// Turning the assistant on for a command that waits.
    StartAndSend,
    NewConversation,
    Microphone,
    Mute,
    Takeover,
    Engine,
    StopReading,
    ClearAnnotations,
    Reconnect,
    Mode,
    Place,
    Hide,
    Settings,
    Allow,
}

impl Action {
    /// Whether it leaves what is being read on the capsule alone.
    const fn moves_only(self) -> bool {
        matches!(
            self,
            Action::Mode | Action::Place | Action::Hide | Action::Settings
        )
    }
}

/// Why the last thing asked did not happen.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub text: SharedString,
    /// The settings can help.
    pub settings: bool,
}

impl Problem {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            settings: false,
        }
    }

    pub fn in_settings(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            settings: true,
        }
    }
}

/// `Copy`, as [`Store`] is.
#[derive(Clone, Copy)]
pub struct Capsule {
    pub store: Store,
    pub asking: Asking,
    pub status: Memo<Status>,
    /// The engine that runs, or that would.
    pub engine: Memo<AssistantEngineKind>,
    pub missing: Memo<Option<Missing>>,
    pub frame: Frame,
    pub busy: Signal<Vec<Action>>,
    pub problem: Signal<Option<Problem>>,
    /// The small form the card folds into.
    pub compact: Memo<CapsuleState>,
    pub draft: Signal<String>,
    pub composing: Signal<bool>,
    /// Sends once the input method has put its text in.
    pub send_composed: Stored<bool>,
    pub history: Stored<History>,
    /// The turn whose end was on the card when it was folded.
    pub read: Signal<Option<String>>,
    /// The turn that failed for what the settings can change.
    pub misconfigured: Signal<Option<String>>,
    /// What the assistant said in this conversation, the oldest first.
    pub messages: Signal<Vec<Message>>,
    pub messages_error: Signal<Option<SharedString>>,
    pub messages_read: Stored<u64>,
    /// Which conversation this is, so an answer to an earlier one is dropped.
    pub conversation: Stored<u64>,
    pub input: ElementRef,
    pub send_button: ElementRef,
    /// Commands outlive the form they were given in.
    owner: Owner,
}

impl Capsule {
    pub fn new(store: Store, asking: Asking) -> Self {
        let status = computed(move || {
            store
                .assistant
                .with(|a| store.lifecycle.with(|l| Status::of(a, l)))
        });
        let default = store.setting(default_engine_from_config);
        let engine = computed(move || {
            status.with(|s| match s.power {
                Power::Off => default.get(),
                _ => s.engine,
            })
        });
        let this = Self {
            store,
            asking,
            status,
            engine,
            missing: computed(move || missing(store, engine.get())),
            frame: Frame::new(store, status),
            busy: signal(Vec::new()),
            problem: signal(None),
            compact: store.setting(|c| capsule_mode_from_style(c.ui.capsule_style)),
            draft: signal(String::new()),
            composing: signal(false),
            send_composed: stored(false),
            history: stored(History::default()),
            read: signal(None),
            misconfigured: signal(None),
            messages: signal(Vec::new()),
            messages_error: signal(None),
            messages_read: stored(0),
            conversation: stored(0),
            input: element_ref(),
            send_button: element_ref(),
            owner: Owner::current(),
        };
        this.follow_folding();
        this.follow_session();
        this.follow_conversation();
        this.follow_messages();
        this
    }

    /// Whoever folds the card has read what is on it.
    fn follow_folding(self) {
        let open = computed(move || {
            self.store
                .capsule
                .with(|c| c.mode == CapsuleState::Expanded)
        });
        let before = stored(false);
        effect(move || {
            let open = open.get();
            let folded = before.replace(open) && !open;
            // A question leaves without the card having been there.
            if !folded || untracked(|| self.asking.alone()) {
                return;
            }
            let ended = self.store.turn.with_untracked(|turn| {
                let turn = turn.as_ref().filter(|turn| !turn.is_running());
                turn.map(|turn| turn.id.clone())
            });
            if ended.is_some() {
                self.read.set(ended);
            }
            self.problem.set(None);
        });
    }

    /// What went wrong in one session says nothing about the next.
    fn follow_session(self) {
        let session = computed(move || self.status.with(|s| (s.epoch, s.engine)));
        let before = stored(None);
        effect(move || {
            let session = session.get();
            if before.replace(Some(session)).is_some() {
                self.problem.set(None);
            }
        });
    }

    /// Why it does not work, and what it is doing: for the forms with no room
    /// to say so.
    pub fn hint(self) -> SharedString {
        let mut lines = Vec::new();
        lines.extend(self.problem.with(|p| p.as_ref().map(|p| p.text.clone())));
        lines.extend(self.status.with(|s| s.error.clone()));
        lines.extend(self.unread().and_then(|end| end.trouble));
        lines.extend(self.deaf().map(SharedString::from));
        lines.push(self.details());
        lines.extend(self.notices());
        lines.extend(self.missing.get().map(|missing| missing.text.into()));
        lines.dedup();
        lines.join("\n").into()
    }

    /// What is connected, captured and sent, and whether screenshots show it.
    pub fn details(self) -> SharedString {
        let activity = self.status.with(|s| s.activity.clone());
        if self.store.capsule.with(|c| c.in_screenshots) == Some(true) {
            format!("{activity} · 截图：会拍到悬浮助手").into()
        } else {
            activity
        }
    }

    /// What works differently in this session than the settings say.
    pub fn notices(self) -> Vec<SharedString> {
        self.store
            .assistant
            .with(|a| a.actual.notices.iter().cloned().map(Into::into).collect())
    }

    /// What keeps the shortcuts from working, when it is known; `None` while they do.
    fn deaf_for(self) -> Option<Option<HotkeyMonitorFault>> {
        self.store.control_health.with(|h| {
            let hotkeys = &h.as_ref()?.hotkeys;
            (hotkeys.state != HotkeyMonitorState::Healthy).then_some(hotkeys.fault)
        })
    }

    /// The user can make the shortcuts work, in the system settings.
    pub fn needs_leave(self) -> bool {
        self.deaf_for() == Some(Some(HotkeyMonitorFault::PermissionMissing))
    }

    /// Opens the page of the system settings where the keyboard is allowed.
    pub fn ask_leave(self) {
        self.act(
            Action::Allow,
            |_| commands::open_permission_page(SystemPermission::InputMonitoring),
            |()| Ok(()),
        );
    }

    /// Why no shortcut works, the emergency stop among them.
    pub fn deaf(self) -> Option<&'static str> {
        Some(match self.deaf_for()? {
            Some(HotkeyMonitorFault::PermissionMissing) => {
                "急停和其他快捷键都不起作用：系统没有允许 Kiki Dive 监听键盘。请在系统设置的「隐私与安全性」里打开「输入监控」和「辅助功能」。"
            }
            Some(HotkeyMonitorFault::Unsupported) => {
                "急停和其他快捷键都不起作用：这个桌面环境不能监听键盘。要停下来，请点停止按钮。"
            }
            _ => "急停和其他快捷键现在不起作用，正在自动恢复。要停下来，请点停止按钮。",
        })
    }

    /// Follows it whether `action` runs.
    pub fn is_busy(self, action: Action) -> bool {
        self.busy.with(|b| b.contains(&action))
    }

    /// Runs `command` unless it runs already. `done` says what its answer means.
    pub fn act<F, T>(
        self,
        action: Action,
        command: impl FnOnce(DesktopApp) -> F + Send + 'static,
        done: impl FnOnce(T) -> Result<(), Problem> + 'static,
    ) where
        F: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        if self.busy.with_untracked(|b| b.contains(&action)) {
            return;
        }
        batch(|| {
            self.busy.update(|b| b.push(action));
            if !action.moves_only() {
                self.problem.set(None);
            }
        });
        let call = self.store.call(command);
        self.task(async move {
            let result = call.await;
            batch(|| {
                self.busy.update(|b| b.retain(|a| *a != action));
                if let Err(problem) = result.map_err(Problem::new).and_then(done) {
                    self.problem.set(Some(problem));
                }
            });
        });
    }

    /// Runs `future` for as long as the capsule is there, whatever its form.
    pub fn task(self, future: impl Future<Output = ()> + 'static) {
        self.owner.run(|| {
            spawn(future);
        });
    }

    pub fn power(self) {
        let action = self.status.with_untracked(Status::power_action);
        let engine = self.engine.get_untracked();
        let busy = Action::Power(action);
        match action {
            PowerAction::Stopping => {}
            PowerAction::Verify => self.act(
                busy,
                |app| async move { commands::verify_assistant_state(&app).await },
                |_| Ok(()),
            ),
            PowerAction::Stop | PowerAction::CancelStart => self.act(
                busy,
                |app| async move { commands::stop_assistant_session(&app).await },
                |_| Ok(()),
            ),
            PowerAction::Recover | PowerAction::Start => {
                let recover = action == PowerAction::Recover;
                self.act(
                    busy,
                    // Why it did not start is in the assistant's state.
                    move |app| async move { Ok(turn_on(&app, engine, recover).await) },
                    |started| started.map(|_| ()).map_err(Problem::in_settings),
                );
            }
        }
    }

    /// Ends an emergency stop. The assistant stays off.
    pub fn recover(self) {
        self.act(
            Action::Recover,
            |app| async move { commands::recover_local_daemon(&app).await },
            |_| Ok(()),
        );
    }

    pub fn new_conversation(self) {
        self.act(
            Action::NewConversation,
            |app| async move { commands::new_assistant_session(&app).await },
            |receipt| match receipt.error {
                Some(error) => Err(Problem::new(error)),
                None if !receipt.ok => Err(Problem::new("新会话没有开始。")),
                None => Ok(()),
            },
        );
    }

    pub fn next_microphone(self) {
        let mode = next_mic(self.status.with_untracked(|s| s.mic));
        self.act(
            Action::Microphone,
            move |app| async move { commands::set_assistant_mic_mode(&app, mode).await },
            |_| Ok(()),
        );
    }

    pub fn toggle_mute(self) {
        let muted = !self.status.with_untracked(|s| s.muted);
        self.act(
            Action::Mute,
            move |app| async move { commands::set_assistant_speaker_muted(&app, muted).await },
            |_| Ok(()),
        );
    }

    pub fn toggle_takeover(self) {
        let taking = !self.status.with_untracked(|s| s.takeover);
        self.act(
            Action::Takeover,
            |app| async move { commands::toggle_takeover(&app).await },
            move |receipt| {
                if receipt.delivered {
                    return Ok(());
                }
                Err(Problem::new(match (receipt.transport.as_str(), taking) {
                    ("offline", true) => "未连接到本地守护服务，接管没有生效。".to_owned(),
                    ("offline", false) => "未连接到本地守护服务，控制没有交还。".to_owned(),
                    _ => receipt.detail,
                }))
            },
        );
    }

    pub fn stop_reading(self) {
        self.act(
            Action::StopReading,
            |app| async move { Ok(commands::stop_reading(&app, None).await) },
            control,
        );
    }

    pub fn clear_annotations(self) {
        self.act(
            Action::ClearAnnotations,
            |app| async move { Ok(commands::clear_annotations(&app).await) },
            control,
        );
    }

    pub fn reconnect(self) {
        self.act(
            Action::Reconnect,
            |app| async move { commands::start_local_daemon(&app).await },
            |service| {
                if service.connected {
                    Ok(())
                } else {
                    Err(Problem::new(
                        service
                            .detail
                            .unwrap_or_else(|| "仍未连接到本机控制服务。".to_owned()),
                    ))
                }
            },
        );
    }

    /// Uses `engine` from now on: at once if the assistant is on.
    pub fn choose_engine(self, engine: AssistantEngineKind) {
        if engine == self.engine.get_untracked() {
            return;
        }
        match self.status.with_untracked(|s| s.power) {
            Power::On => self.switch_engine(engine),
            Power::Off => {
                self.save_engine(engine);
            }
            _ => {}
        }
    }

    fn switch_engine(self, engine: AssistantEngineKind) {
        if !self.save_engine(engine) {
            return;
        }
        self.act(
            Action::Engine,
            move |app| async move { Ok(turn_on(&app, engine, false).await) },
            |started| started.map(|_| ()).map_err(Problem::in_settings),
        );
    }

    fn save_engine(self, engine: AssistantEngineKind) -> bool {
        if untracked(|| self.store.locked()) {
            self.problem.set(Some(Problem::in_settings(
                "本机配置文件读取异常，引擎没有切换。",
            )));
            return false;
        }
        self.problem.set(None);
        let engine = match engine {
            AssistantEngineKind::Skydive => DefaultEngine::Skydive,
            AssistantEngineKind::Chat => DefaultEngine::Chat,
        };
        self.store.set(ENGINE_FIELD, move |c| {
            c.control.default_engine = Some(engine)
        });
        true
    }

    /// Why the engine chosen last is not the one of the next start.
    pub fn engine_error(self) -> Option<SharedString> {
        self.store
            .field_errors
            .with(|errors| errors.get(ENGINE_FIELD).cloned())
    }

    pub fn set_mode(self, mode: CapsuleState) {
        let anchor = self.store.capsule.with_untracked(|c| c.anchor);
        self.act(
            Action::Mode,
            move |app| async move { commands::set_capsule_mode(&app, mode, anchor).await },
            |_| Ok(()),
        );
    }

    pub fn expand(self) {
        self.set_mode(CapsuleState::Expanded);
    }

    pub fn fold(self) {
        self.set_mode(self.compact.get_untracked());
    }

    /// Folds the card into the other small form, from now on.
    pub fn fold_into(self, style: CapsuleStyle) {
        self.act(
            Action::Mode,
            // Not remembered, the card stays open to say so.
            move |app| async move {
                let kept = commands::set_capsule_style(&app, style).await?;
                commands::set_capsule_mode(&app, capsule_mode_from_style(style), kept.anchor).await
            },
            |_| Ok(()),
        );
    }

    /// Hides it; the assistant goes on.
    pub fn hide(self) {
        self.act(
            Action::Hide,
            |app| async move { commands::set_capsule_visible(&app, false, None, None).await },
            |_| Ok(()),
        );
    }

    /// Docks it where it was before it was dragged.
    pub fn reset_position(self) {
        self.act(
            Action::Place,
            |app| async move { commands::reset_capsule_position(&app).await },
            |_| Ok(()),
        );
    }

    /// Opens the settings of the engine in use, at `field`.
    pub fn open_settings(self, field: Option<&'static str>) {
        let page = self.engine.get_untracked().as_str();
        self.act(
            Action::Settings,
            move |app| async move {
                commands::open_settings(&app, Some(page.to_owned()), field.map(str::to_owned)).await
            },
            |()| Ok(()),
        );
    }
}

/// Turns the assistant on, out of an emergency stop first if `recover`.
pub async fn turn_on(
    app: &DesktopApp,
    engine: AssistantEngineKind,
    recover: bool,
) -> Result<AssistantSnapshot, String> {
    if recover {
        commands::recover_local_daemon(app).await?;
    }
    commands::start_assistant_session(app, Some(engine.as_str().to_owned()), None).await
}

fn control(receipt: ControlReceipt) -> Result<(), Problem> {
    if receipt.ok {
        Ok(())
    } else {
        Err(Problem::new(receipt.detail))
    }
}
