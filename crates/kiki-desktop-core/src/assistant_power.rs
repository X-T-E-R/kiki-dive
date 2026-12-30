//! Cross-engine unified assistant power layer (`DESIGN_ASSISTANT_LIFECYCLE_63A.md` &
//! `contracts/wave2_runtime_ui_contract.md` §1).
//!
//! Upgrades the desktop host's `ActiveEngineSession` lifecycle with a single
//! authoritative power state machine shared by SkyDive and BYOK (`chat`).
//!
//! Hard invariants:
//! 1. Software startup defaults to `power = "off"` with zero mic/system-audio capture,
//!    zero wake-word/watcher polling, and zero outbound assistant traffic.
//! 2. Starting installs a revocable session with a monotonic `session_epoch` and
//!    `CancellationToken` BEFORE any engine, audio capture, or watcher activates.
//!    Late callbacks with a stale `session_epoch` are rejected unconditionally.
//! 3. Four orthogonal dimensions: power (`off/starting/on/stopping`), mic mode
//!    (`off/ptt/continuous`), human takeover (`normal/takeover`), and E-stop
//!    (`estop_latched`). Ordinary stop never triggers E-stop; takeover resume with
//!    no active task returns to `idle`, never `working`.

use std::sync::Mutex;

use cua_brain::skydive::SkydiveVideoConfig;
use divekit_contract::OverlaySessionState;
use kiki_dive_contract::MicMode;
use kiki_dive_runtime::config::AppConfig;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;


/// What an emergency stop did and how it ends. The only wording for it.
pub const ESTOP_NOTICE: &str = "已急停，键鼠已松开，之前的任务不会继续。点「恢复」后可以重新开启助手。";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPowerState {
    Off,
    Starting,
    On,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantEngineKind {
    Skydive,
    Chat,
}

impl AssistantEngineKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skydive => "skydive",
            Self::Chat => "chat",
        }
    }

    #[must_use]
    pub fn display_prefix(self) -> &'static str {
        match self {
            Self::Skydive => "SkyDive",
            Self::Chat => "通用对话",
        }
    }

    #[must_use]
    pub fn parse_engine(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "skydive" => Some(Self::Skydive),
            "chat" | "byok" => Some(Self::Chat),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPhase {
    Idle,
    Listening,
    Thinking,
    Working,
    Speaking,
    Takeover,
    Estop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantControlState {
    Normal,
    Takeover,
    EstopLatched,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantActualActivity {
    pub connected: bool,
    pub capturing_mic: bool,
    pub capturing_system_audio: bool,
    pub sharing_screen: bool,
    pub wake_word_active: bool,
    pub watching_screen: bool,
    pub in_flight_requests: u32,
    /// The picture SkyDive is really sent, after every limit. `None` without SkyDive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<SentVideo>,
    /// What works differently in this session than the settings say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentVideo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// `None`: the encoder chooses.
    pub bitrate_bps: Option<u32>,
}

impl From<SkydiveVideoConfig> for SentVideo {
    fn from(video: SkydiveVideoConfig) -> Self {
        Self {
            width: video.width,
            height: video.height,
            fps: video.fps,
            bitrate_bps: (video.bitrate_bps > 0).then_some(video.bitrate_bps),
        }
    }
}

/// Persistent pointer to the active or stopped-resumable user conversation (`63A §5.2`).
/// Stored in session sidecar metadata (`sessions_meta.json`) without any API secrets.
///
/// Each engine keeps a log of its own. The fields here are those of the engine
/// used last; the other engine's wait in `other`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveConversationPointer {
    pub work_session_id: String,
    pub engine: AssistantEngineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<EngineLog>,
}

/// Where one engine left off in the conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineLog {
    pub engine: AssistantEngineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_session_id: Option<String>,
}

impl ActiveConversationPointer {
    #[must_use]
    pub fn new(work_session_id: String, engine: AssistantEngineKind) -> Self {
        Self {
            work_session_id,
            engine,
            log_rel_path: None,
            header_session_id: None,
            other: None,
        }
    }

    /// Makes `engine` the one in use and picks up its log where it left off.
    fn switch_to(&mut self, engine: AssistantEngineKind) {
        if self.engine == engine {
            return;
        }
        let left = EngineLog {
            engine: self.engine,
            log_rel_path: self.log_rel_path.take(),
            header_session_id: self.header_session_id.take(),
        };
        self.engine = engine;
        if let Some(found) = self.other.take().filter(|log| log.engine == engine) {
            self.log_rel_path = found.log_rel_path;
            self.header_session_id = found.header_session_id;
        }
        if left.log_rel_path.is_some() {
            self.other = Some(left);
        }
    }

    /// The log of the engine not in use, by the id in its header.
    #[must_use]
    pub fn other_header_session_id(&self) -> Option<&str> {
        self.other.as_ref()?.header_session_id.as_deref()
    }

    /// Lets go of the other engine's log if it is the session `deleted_id`, which is
    /// gone. Whether it was.
    pub(crate) fn forget_other(&mut self, deleted_id: &str) -> bool {
        self.other
            .take_if(|log| log.header_session_id.as_deref() == Some(deleted_id))
            .is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantSnapshot {
    pub revision: u64,
    pub session_epoch: u64,
    /// Stable conversation identity preserved across ordinary stop/restart and rotated
    /// strictly by explicit `+ 新会话` (`new_assistant_session`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_session_id: Option<String>,
    pub power: AssistantPowerState,
    pub engine: AssistantEngineKind,
    pub phase: AssistantPhase,
    pub control: AssistantControlState,
    pub mic_mode: MicMode,
    pub speaker_muted: bool,
    pub ptt_pressed: bool,
    pub audio_level: f32,
    pub activity_label: String,
    pub actual: AssistantActualActivity,
    pub confirmed: bool,
    pub error: Option<String>,
}

impl AssistantSnapshot {
    #[must_use]
    pub fn initial_off(engine: AssistantEngineKind, mic_mode: MicMode) -> Self {
        let mut snap = Self {
            revision: 1,
            session_epoch: 0,
            work_session_id: None,
            power: AssistantPowerState::Off,
            engine,
            phase: AssistantPhase::Idle,
            control: AssistantControlState::Normal,
            mic_mode,
            speaker_muted: false,
            ptt_pressed: false,
            audio_level: 0.0,
            activity_label: "已关闭".to_owned(),
            actual: AssistantActualActivity::default(),
            confirmed: true,
            error: None,
        };
        snap.recompute_label();
        snap
    }

    /// The one line to show while an emergency stop holds. The button next to it
    /// calls `recover_local_daemon`.
    #[must_use]
    pub fn estop_notice(&self) -> Option<String> {
        (self.control == AssistantControlState::EstopLatched).then(|| match (self.confirmed, &self.error) {
            (true, _) => ESTOP_NOTICE.to_owned(),
            (false, Some(error)) => format!("已急停，但还不能确认键鼠已经松开：{error}"),
            (false, None) => "已急停，正在确认键鼠已经松开。".to_owned(),
        })
    }

    /// What went wrong and still matters, for every form that has room for it:
    /// the bar, the orb's tooltip, the card and the tray.
    #[must_use]
    pub fn problem(&self) -> Option<String> {
        self.estop_notice().or_else(|| self.error.clone())
    }

    #[must_use]
    pub fn to_overlay_state(&self) -> OverlaySessionState {
        match (self.control, self.phase) {
            (AssistantControlState::EstopLatched, _) | (_, AssistantPhase::Estop) => {
                OverlaySessionState::Stopped
            }
            (AssistantControlState::Takeover, _) | (_, AssistantPhase::Takeover) => {
                OverlaySessionState::Takeover
            }
            (_, AssistantPhase::Working | AssistantPhase::Thinking) => OverlaySessionState::Working,
            _ => OverlaySessionState::Idle,
        }
    }

    pub fn recompute_label(&mut self) {
        if !self.confirmed {
            self.activity_label = match (self.control, self.power) {
                (AssistantControlState::EstopLatched, _) => "已急停 · 待核实".to_owned(),
                (_, AssistantPowerState::Stopping | AssistantPowerState::Off) => {
                    "关闭未确认".to_owned()
                }
                _ => "状态未确认".to_owned(),
            };
            return;
        }
        if self.control == AssistantControlState::EstopLatched {
            self.activity_label = "已急停".to_owned();
            return;
        }
        match self.power {
            AssistantPowerState::Off => {
                self.activity_label = "已关闭".to_owned();
            }
            AssistantPowerState::Starting => {
                self.activity_label = format!("{} · 开启中", self.engine.display_prefix());
            }
            AssistantPowerState::Stopping => {
                self.activity_label = "关闭中".to_owned();
            }
            AssistantPowerState::On => {
                let prefix = self.engine.display_prefix();
                if self.control == AssistantControlState::Takeover {
                    self.activity_label = format!("{prefix} · 已接管");
                    return;
                }
                if self.phase == AssistantPhase::Speaking {
                    self.activity_label = format!("{prefix} · 播报中");
                    return;
                }
                if self.actual.in_flight_requests > 0 {
                    self.activity_label = match self.phase {
                        AssistantPhase::Thinking => format!("{prefix} · 思考中"),
                        AssistantPhase::Speaking => format!("{prefix} · 播报中"),
                        _ => format!("{prefix} · 执行中"),
                    };
                    return;
                }
                match self.engine {
                    AssistantEngineKind::Skydive => {
                        if self.actual.sharing_screen {
                            if self.mic_mode == MicMode::Off {
                                self.activity_label = "SkyDive · 实时共享 · 闭麦".to_owned();
                            } else {
                                self.activity_label = "SkyDive · 实时共享".to_owned();
                            }
                        } else if self.mic_mode == MicMode::Off {
                            self.activity_label = "SkyDive · 实时在线 · 闭麦".to_owned();
                        } else {
                            self.activity_label = "SkyDive · 实时在线".to_owned();
                        }
                    }
                    AssistantEngineKind::Chat => {
                        if self.actual.watching_screen {
                            self.activity_label = "通用对话 · 屏幕巡检".to_owned();
                        } else if self.actual.wake_word_active {
                            self.activity_label = "通用对话 · 本地唤醒".to_owned();
                        } else if self.actual.capturing_mic {
                            self.activity_label = "通用对话 · 在听".to_owned();
                        } else if self.mic_mode == MicMode::Ptt {
                            self.activity_label = "通用对话 · 按键待命".to_owned();
                        } else if self.mic_mode == MicMode::Off {
                            self.activity_label = "通用对话 · 待命 · 闭麦".to_owned();
                        } else {
                            self.activity_label = "通用对话 · 待命".to_owned();
                        }
                    }
                }
            }
        }
    }
}

struct PowerInner {
    snapshot: AssistantSnapshot,
    active_cancel: Option<CancellationToken>,
    /// Stable conversation UUID preserved across ordinary stop/start and rotated only by
    /// explicit `+ 新会话` (`rotate_work_session_to`), distinct from the daemon host control ID.
    work_session_id: Option<Uuid>,
    /// Persistent active / stopped-resumable conversation pointer for log resume and
    /// retention protection (`header_session_id`).
    active_pointer: Option<ActiveConversationPointer>,
    /// Whether the active engine actually has a live speech/audio capture sink
    /// (e.g. false when BYOK `routing.speech == "disabled"`).
    mic_capture_available: bool,
    skydive_raw_mic: bool,
    skydive_speech_listening: bool,
    /// Real active TTS/voice playback state from the local engine's `AudioDuplexGate`.
    speaking: bool,
    /// Real active TTS playback state from the resident daemon's `AudioDuplexGate`
    /// (embedded or external), kept separate so a local upstream gate never stomps it.
    daemon_speaking: bool,
    /// Optional explicit active phase (`Thinking` / `Speaking`) reported by live tasks.
    explicit_phase: Option<AssistantPhase>,
}

/// Authoritative thread-safe power controller embedded in `DesktopAppState`.
pub struct AssistantPowerController {
    inner: Mutex<PowerInner>,
    stop_settled: Notify,
}

impl AssistantPowerController {
    #[must_use]
    pub fn from_config(cfg: &AppConfig) -> Self {
        let engine = default_engine_from_config(cfg);
        let mic_mode = cfg
            .resolve_audio_input(None, None, false)
            .map(|r| r.effective.mic_mode)
            .unwrap_or(MicMode::Ptt);
        Self {
            inner: Mutex::new(PowerInner {
                snapshot: AssistantSnapshot {
                    speaker_muted: cfg.ui.speaker_muted,
                    ..AssistantSnapshot::initial_off(engine, mic_mode)
                },
                active_cancel: None,
                work_session_id: None,
                active_pointer: None,
                // Real capability is always reported from the live daemon/engine on start
                // or external attach — never guessed from config route strings while Off.
                mic_capture_available: false,
                skydive_raw_mic: false,
                skydive_speech_listening: false,
                speaking: false,
                daemon_speaking: false,
                explicit_phase: None,
            }),
            stop_settled: Notify::new(),
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> AssistantSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    #[must_use]
    pub fn is_powered_on(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            guard.snapshot.power,
            AssistantPowerState::On | AssistantPowerState::Starting
        )
    }

    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .session_epoch
    }

    #[must_use]
    pub fn current_cancel_token(&self) -> Option<CancellationToken> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_cancel
            .clone()
    }

    #[must_use]
    pub fn current_work_session_id(&self, epoch: u64) -> Option<Uuid> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch == epoch {
            guard.work_session_id
        } else {
            None
        }
    }

    /// Returns the currently selected conversation `work_session_id`, even while stopped (`Off`),
    /// so reopening continues the same conversation and retention protects its log.
    #[must_use]
    pub fn active_work_session_id(&self) -> Option<Uuid> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .work_session_id
    }

    #[must_use]
    pub fn active_conversation_pointer(&self) -> Option<ActiveConversationPointer> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pointer
            .clone()
    }

    /// Restores a previously persisted conversation pointer on cold start without powering on
    /// or enabling any microphone/screen capture.
    pub fn hydrate_conversation_pointer(&self, pointer: ActiveConversationPointer) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.work_session_id.is_some() {
            return;
        }
        if let Ok(parsed) = Uuid::parse_str(&pointer.work_session_id) {
            guard.work_session_id = Some(parsed);
            guard.snapshot.work_session_id = Some(parsed.to_string());
            guard.active_pointer = Some(pointer);
        }
    }

    /// Records the real persisted log path / log header session ID for `work_session_id`.
    /// Ignores stale writes if the user already rotated to a newer conversation.
    pub fn bind_conversation_log(
        &self,
        work_session_id: Uuid,
        engine: AssistantEngineKind,
        header_session_id: Option<String>,
        log_rel_path: Option<String>,
    ) -> Option<ActiveConversationPointer> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.work_session_id != Some(work_session_id) {
            return None;
        }
        let mut next = guard
            .active_pointer
            .clone()
            .unwrap_or_else(|| ActiveConversationPointer::new(work_session_id.to_string(), engine));
        next.switch_to(engine);
        next.log_rel_path = log_rel_path.or(next.log_rel_path);
        next.header_session_id = header_session_id.or(next.header_session_id);
        guard.active_pointer = Some(next.clone());
        Some(next)
    }

    /// Clears the active conversation pointer if a user manually deletes that session record.
    pub fn clear_conversation_pointer_if_matches(&self, deleted_id: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_pointer.as_mut().is_some_and(|pointer| pointer.forget_other(deleted_id)) {
            return true;
        }
        let matches = guard.active_pointer.as_ref().is_some_and(|p| {
            p.work_session_id == deleted_id
                || p.header_session_id.as_deref() == Some(deleted_id)
        }) || guard
            .work_session_id
            .is_some_and(|id| id.to_string() == deleted_id);
        if matches {
            guard.active_pointer = None;
            if guard.snapshot.power == AssistantPowerState::Off {
                guard.work_session_id = None;
                guard.snapshot.work_session_id = None;
            }
        }
        matches
    }

    /// Rotates to a brand-new conversation (`+ 新会话`), archiving and returning the previous
    /// pointer while installing a fresh persistable `ActiveConversationPointer` for `next_work_id`
    /// (even when `Off` or `EstopLatched`), and bumping `session_epoch`. The caller writes the new
    /// pointer to disk first, so memory and disk never diverge on I/O failure.
    ///
    /// Never clears an active `EstopLatched` safety latch, never deletes disk files, and never
    /// silently converts an unconfirmed fault (`confirmed == false`) into `confirmed = true`.
    pub fn rotate_work_session_to(
        &self,
        next_work_id: Uuid,
    ) -> (Option<ActiveConversationPointer>, Uuid, AssistantSnapshot) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev_cancel) = guard.active_cancel.take() {
            prev_cancel.cancel();
        }
        let archived = guard.active_pointer.take();
        let engine = guard.snapshot.engine;
        guard.work_session_id = Some(next_work_id);
        guard.active_pointer = Some(ActiveConversationPointer::new(next_work_id.to_string(), engine));
        guard.speaking = false;
        guard.explicit_phase = None;

        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.session_epoch = guard.snapshot.session_epoch.saturating_add(1);
        guard.snapshot.work_session_id = Some(next_work_id.to_string());
        guard.snapshot.power = AssistantPowerState::Off;
        if guard.snapshot.control == AssistantControlState::Takeover {
            guard.snapshot.control = AssistantControlState::Normal;
        }
        guard.snapshot.phase = if guard.snapshot.control == AssistantControlState::EstopLatched {
            AssistantPhase::Estop
        } else {
            AssistantPhase::Idle
        };
        guard.snapshot.ptt_pressed = false;
        guard.snapshot.audio_level = 0.0;
        guard.snapshot.actual = AssistantActualActivity::default();
        // Preserve unconfirmed fault state instead of silently claiming confirmed!
        if guard.snapshot.confirmed {
            guard.snapshot.error = None;
        }
        guard.snapshot.recompute_label();
        (archived, next_work_id, guard.snapshot.clone())
    }

    /// Reconciles an unconfirmed/stale snapshot against an authoritative live daemon readback.
    pub fn apply_verified_daemon_state(
        &self,
        daemon_active: bool,
        daemon_terminated: bool,
        error: Option<String>,
    ) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        if let Some(err) = error {
            guard.snapshot.confirmed = false;
            guard.snapshot.error = Some(err);
        } else if daemon_terminated {
            guard.snapshot.power = AssistantPowerState::Off;
            guard.snapshot.control = AssistantControlState::EstopLatched;
            guard.snapshot.phase = AssistantPhase::Estop;
            guard.snapshot.actual = AssistantActualActivity::default();
            guard.snapshot.confirmed = true;
            guard.snapshot.error = None;
        } else if !daemon_active {
            guard.snapshot.power = AssistantPowerState::Off;
            if guard.snapshot.control == AssistantControlState::Takeover {
                guard.snapshot.control = AssistantControlState::Normal;
            }
            guard.snapshot.phase = if guard.snapshot.control == AssistantControlState::EstopLatched {
                AssistantPhase::Estop
            } else {
                AssistantPhase::Idle
            };
            guard.snapshot.actual = AssistantActualActivity::default();
            guard.snapshot.confirmed = true;
            guard.snapshot.error = None;
        } else {
            // Daemon reports active while desktop thought Off/unconfirmed -> keep error explicit
            // so caller can stop or re-sync rather than faking confirmed Off.
            if guard.snapshot.power == AssistantPowerState::Off {
                guard.snapshot.confirmed = false;
                guard.snapshot.error = Some("守护服务仍报告处于活跃状态，请点击停止或重试关闭。".to_owned());
            } else {
                guard.snapshot.confirmed = true;
                guard.snapshot.error = None;
            }
        }
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }

    /// Awaits until an in-progress `Stopping` transition settles to `Off` (or another
    /// non-`Stopping` state), bounded so a cancelled caller never returns a stale `On`.
    pub async fn wait_stop_settled(&self) {
        let notified = self.stop_settled.notified();
        if self.snapshot().power != AssistantPowerState::Stopping {
            return;
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(12), notified).await;
    }

    /// Installs a new revocable session BEFORE launching any engine, capture, or watcher.
    /// Any previously running session token is cancelled immediately so old and new
    /// engines can never run concurrently.
    ///
    /// Preserves the existing `work_session_id` if present (ordinary stop → restart resumes
    /// the same conversation per `63A §5.2`), only minting a fresh UUID on first start or
    /// after explicit `+ 新会话` (`rotate_work_session_to`).
    pub fn begin_start(&self, engine: AssistantEngineKind) -> (u64, CancellationToken, AssistantSnapshot) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.active_cancel.take() {
            prev.cancel();
        }
        let next_epoch = guard.snapshot.session_epoch.saturating_add(1);
        let token = CancellationToken::new();
        guard.active_cancel = Some(token.clone());
        let work_id = *guard.work_session_id.get_or_insert_with(Uuid::new_v4);
        guard
            .active_pointer
            .get_or_insert_with(|| ActiveConversationPointer::new(work_id.to_string(), engine))
            .switch_to(engine);
        guard.mic_capture_available = false;
        guard.skydive_raw_mic = false;
        guard.skydive_speech_listening = false;
        guard.speaking = false;

        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.session_epoch = next_epoch;
        guard.snapshot.work_session_id = Some(work_id.to_string());
        guard.snapshot.power = AssistantPowerState::Starting;
        guard.snapshot.engine = engine;
        // Explicit user start clears any previous E-stop latch cleanly for the new epoch.
        guard.snapshot.control = AssistantControlState::Normal;
        guard.snapshot.phase = AssistantPhase::Idle;
        guard.snapshot.ptt_pressed = false;
        guard.snapshot.audio_level = 0.0;
        guard.snapshot.actual = AssistantActualActivity::default();
        guard.snapshot.confirmed = true;
        guard.snapshot.error = None;
        guard.explicit_phase = None;
        guard.snapshot.recompute_label();

        (next_epoch, token, guard.snapshot.clone())
    }

    /// Confirms the session for `epoch` has transitioned to `On`, preserving the
    /// configured microphone capture capability (never clobbering speech capability
    /// when starting in PTT or muted mode).
    pub fn mark_started(
        &self,
        epoch: u64,
        actual: AssistantActualActivity,
    ) -> Option<AssistantSnapshot> {
        let current_cap = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.mic_capture_available || actual.capturing_mic
        };
        self.mark_started_with_capability(epoch, actual, current_cap)
    }

    /// Confirms the session for `epoch` has transitioned to `On` with an explicit
    /// real microphone capture capability flag (decoupled from transient live capture).
    pub fn mark_started_with_capability(
        &self,
        epoch: u64,
        actual: AssistantActualActivity,
        mic_capture_available: bool,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch
            || guard.snapshot.power != AssistantPowerState::Starting
        {
            return None;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.power = AssistantPowerState::On;
        guard.snapshot.actual = actual;
        guard.mic_capture_available = mic_capture_available;
        if guard.snapshot.engine == AssistantEngineKind::Skydive {
            guard.skydive_raw_mic = mic_capture_available;
            guard.mic_capture_available |= guard.skydive_speech_listening;
            guard.snapshot.actual.capturing_mic = compute_capturing_mic(
                guard.mic_capture_available,
                guard.snapshot.mic_mode,
                guard.snapshot.ptt_pressed,
            );
        } else if !mic_capture_available {
            guard.snapshot.actual.capturing_mic = false;
        }
        guard.speaking = false;
        guard.explicit_phase = None;
        guard.snapshot.confirmed = true;
        guard.snapshot.error = None;
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Whether the resident daemon's `AudioDuplexGate` currently holds a live TTS playback lease.
    #[must_use]
    pub fn daemon_speaking(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .daemon_speaking
    }

    /// Updates real active speech playback state for `epoch` from the engine's
    /// local gate; rejects stale epochs and never clears an active daemon lease.
    pub fn set_speaking(&self, epoch: u64, speaking: bool) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.power != AssistantPowerState::On
        {
            return None;
        }
        let prev_effective = guard.speaking || guard.daemon_speaking;
        if guard.speaking == speaking {
            return None;
        }
        guard.speaking = speaking;
        let next_effective = guard.speaking || guard.daemon_speaking;
        if prev_effective == next_effective {
            return None;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Updates live TTS playback state reported by the resident daemon's
    /// `AudioDuplexGate` (embedded or external) across all engines (`Chat` and `Skydive`).
    pub fn set_daemon_speaking(&self, speaking: bool) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev_effective = guard.speaking || guard.daemon_speaking;
        if guard.daemon_speaking == speaking {
            return None;
        }
        guard.daemon_speaking = speaking;
        if guard.snapshot.power != AssistantPowerState::On {
            return None;
        }
        let next_effective = guard.speaking || guard.daemon_speaking;
        if prev_effective == next_effective {
            return None;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Updates an active session's explicit live phase (`Thinking` / `Speaking` / `Working`)
    /// for `epoch`; rejects stale epochs.
    pub fn set_live_phase(
        &self,
        epoch: u64,
        phase: Option<AssistantPhase>,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.power != AssistantPowerState::On
        {
            return None;
        }
        guard.explicit_phase = phase;
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Records a task-level error on the active epoch without claiming silent success.
    pub fn set_error(&self, epoch: u64, error: Option<String>) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch {
            return None;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.error = error;
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Reconciles local power state when attaching to an already-running external daemon.
    ///
    /// Never guesses `Skydive/On, connected=true, capturing_mic=true` from local default
    /// engine settings or bare CLI default authorizations, and never equates `speech_listening`
    /// (listener capability mounted) with active `capturing_mic` when `MicMode::Ptt` is idle.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_external_daemon_power(
        &self,
        active: bool,
        speech_listening: bool,
        watcher_running: bool,
        active_jobs: usize,
        speaking: bool,
        ptt_active: bool,
        capture_level: f32,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let has_live_byok_activity =
            active && (speech_listening || watcher_running || active_jobs > 0 || speaking);
        if has_live_byok_activity && guard.snapshot.power == AssistantPowerState::Off {
            let next_epoch = guard.snapshot.session_epoch.saturating_add(1);
            let ptt_pressed = guard.snapshot.mic_mode == MicMode::Ptt && ptt_active;
            let capturing_mic =
                compute_capturing_mic(speech_listening, guard.snapshot.mic_mode, ptt_pressed);
            guard.active_cancel = Some(CancellationToken::new());
            // Never overwrite an already-selected conversation work_session_id during external
            // daemon reconciliation (`63A §5.2`).
            let work_id = *guard.work_session_id.get_or_insert_with(Uuid::new_v4);
            guard.daemon_speaking = speaking;
            guard.speaking = false;
            guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
            guard.snapshot.session_epoch = next_epoch;
            guard.snapshot.work_session_id = Some(work_id.to_string());
            guard.snapshot.power = AssistantPowerState::On;
            // External CLI daemon Owner is always BYOK (`Chat`), never a SkyDive WebRTC link.
            guard.snapshot.engine = AssistantEngineKind::Chat;
            if let Some(pointer) = &mut guard.active_pointer {
                pointer.switch_to(AssistantEngineKind::Chat);
            }
            guard.snapshot.ptt_pressed = ptt_pressed;
            guard.snapshot.actual = AssistantActualActivity {
                connected: active_jobs > 0,
                capturing_mic,
                capturing_system_audio: false,
                sharing_screen: false,
                wake_word_active: false,
                watching_screen: watcher_running,
                in_flight_requests: active_jobs.min(u32::MAX as usize) as u32,
                video: None,
                notices: Vec::new(),
            };
            guard.mic_capture_available = speech_listening;
            guard.snapshot.audio_level = if capturing_mic && capture_level.is_finite() {
                capture_level.clamp(0.0, 1.0)
            } else {
                0.0
            };
            guard.snapshot.confirmed = true;
            recompute_phase_locked(&mut guard);
            guard.snapshot.recompute_label();
            return Some(guard.snapshot.clone());
        }
        None
    }

    /// Reconciles authoritative daemon BYOK capabilities (`speech_listening` &
    /// `watcher_running`) after hot config reload while `Chat` is already `On`.
    pub fn sync_live_byok_capabilities(
        &self,
        speech_listening: bool,
        watcher_running: bool,
        cfg: &AppConfig,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.power != AssistantPowerState::On
            || guard.snapshot.engine != AssistantEngineKind::Chat
        {
            return None;
        }
        let capturing_mic = compute_capturing_mic(
            speech_listening,
            guard.snapshot.mic_mode,
            guard.snapshot.ptt_pressed,
        );
        let wake_word_active =
            speech_listening && cfg.control.wake_enabled && !cfg.control.wake_words.is_empty();
        if guard.mic_capture_available == speech_listening
            && guard.snapshot.actual.capturing_mic == capturing_mic
            && guard.snapshot.actual.watching_screen == watcher_running
            && guard.snapshot.actual.wake_word_active == wake_word_active
        {
            return None;
        }
        guard.mic_capture_available = speech_listening;
        guard.snapshot.actual.capturing_mic = capturing_mic;
        guard.snapshot.actual.watching_screen = watcher_running;
        guard.snapshot.actual.wake_word_active = wake_word_active;
        if !capturing_mic {
            guard.snapshot.audio_level = 0.0;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Marks a failed startup for `epoch`, returning to `Off` with an error unless
    /// a newer epoch has already superseded it.
    pub fn fail_start(&self, epoch: u64, error: String) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch {
            return None;
        }
        if let Some(cancel) = guard.active_cancel.take() {
            cancel.cancel();
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.power = AssistantPowerState::Off;
        guard.snapshot.phase = AssistantPhase::Idle;
        guard.snapshot.ptt_pressed = false;
        guard.snapshot.audio_level = 0.0;
        guard.snapshot.actual = AssistantActualActivity::default();
        guard.snapshot.confirmed = true;
        guard.snapshot.error = Some(error);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Begins an ordinary power-off sequence: bumps `session_epoch` to invalidate
    /// all late callbacks, cancels the active token, and enters `Stopping`.
    /// Does NOT trigger E-stop latch.
    pub fn begin_stop(&self) -> (u64, Option<CancellationToken>, AssistantSnapshot) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev_cancel = guard.active_cancel.take();
        if let Some(ref cancel) = prev_cancel {
            cancel.cancel();
        }
        let stop_epoch = guard.snapshot.session_epoch.saturating_add(1);
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.session_epoch = stop_epoch;
        guard.snapshot.power = AssistantPowerState::Stopping;
        guard.snapshot.ptt_pressed = false;
        guard.snapshot.audio_level = 0.0;
        guard.snapshot.error = None;
        guard.snapshot.recompute_label();
        (stop_epoch, prev_cancel, guard.snapshot.clone())
    }

    /// Completes an ordinary stop for `stop_epoch`.
    /// Preserves `work_session_id` and `active_pointer` so reopening continues the conversation
    /// (`63A §5.2`). If `confirmed == false`, UI will NOT display "已关闭" (shows "关闭未确认").
    pub fn finish_stop(
        &self,
        stop_epoch: u64,
        confirmed: bool,
        error: Option<String>,
    ) -> Option<AssistantSnapshot> {
        let out = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.snapshot.session_epoch != stop_epoch {
                return None;
            }
            guard.speaking = false;
            guard.explicit_phase = None;
            guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
            guard.snapshot.power = AssistantPowerState::Off;
            if guard.snapshot.control == AssistantControlState::Takeover {
                guard.snapshot.control = AssistantControlState::Normal;
            }
            guard.snapshot.phase = if guard.snapshot.control == AssistantControlState::EstopLatched {
                AssistantPhase::Estop
            } else {
                AssistantPhase::Idle
            };
            guard.snapshot.ptt_pressed = false;
            guard.snapshot.audio_level = 0.0;
            guard.snapshot.actual = AssistantActualActivity::default();
            guard.snapshot.confirmed = confirmed;
            guard.snapshot.error = error;
            guard.snapshot.recompute_label();
            guard.snapshot.clone()
        };
        self.stop_settled.notify_waiters();
        Some(out)
    }

    /// Updates an already-latched E-stop state with the real E1 cleanup verification result
    /// without bumping `session_epoch` again (used after `begin_estop` / `verify_assistant_state`).
    pub fn finish_estop_verification(
        &self,
        cleanup_confirmed: bool,
        error: Option<String>,
    ) -> AssistantSnapshot {
        let out = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.snapshot.control != AssistantControlState::EstopLatched {
                return guard.snapshot.clone();
            }
            guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
            guard.snapshot.power = AssistantPowerState::Off;
            guard.snapshot.phase = AssistantPhase::Estop;
            guard.snapshot.confirmed = cleanup_confirmed;
            guard.snapshot.error = error;
            guard.snapshot.recompute_label();
            guard.snapshot.clone()
        };
        self.stop_settled.notify_waiters();
        out
    }

    /// Independent E-stop safety latch: cancels active session immediately, bumps
    /// epoch, clears all live activity, and latches `control = EstopLatched`.
    /// Preserves `work_session_id` and history pointer for inspection without auto-replaying.
    pub fn apply_estop(
        &self,
        cleanup_confirmed: bool,
        error: Option<String>,
    ) -> AssistantSnapshot {
        let out = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cancel) = guard.active_cancel.take() {
                cancel.cancel();
            }
            guard.speaking = false;
            guard.explicit_phase = None;
            guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
            guard.snapshot.session_epoch = guard.snapshot.session_epoch.saturating_add(1);
            guard.snapshot.power = AssistantPowerState::Off;
            guard.snapshot.control = AssistantControlState::EstopLatched;
            guard.snapshot.phase = AssistantPhase::Estop;
            guard.snapshot.ptt_pressed = false;
            guard.snapshot.audio_level = 0.0;
            guard.snapshot.actual = AssistantActualActivity::default();
            guard.snapshot.confirmed = cleanup_confirmed;
            guard.snapshot.error = error;
            guard.snapshot.recompute_label();
            guard.snapshot.clone()
        };
        self.stop_settled.notify_waiters();
        out
    }

    /// Ends a confirmed emergency stop. The assistant stays off.
    pub fn release_estop(&self) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.control == AssistantControlState::EstopLatched && guard.snapshot.confirmed {
            guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
            guard.snapshot.control = AssistantControlState::Normal;
            guard.snapshot.phase = AssistantPhase::Idle;
            guard.snapshot.error = None;
            guard.snapshot.recompute_label();
        }
        guard.snapshot.clone()
    }

    /// Applies a confirmed human takeover or resume transition.
    /// Orthogonal to power: does not power off; resuming with no active task returns
    /// to `idle` (or `listening` if actively capturing), NEVER falsely `working`.
    /// Never clears an active `EstopLatched` safety latch.
    pub fn apply_takeover(&self, entering_takeover: bool) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.control == AssistantControlState::EstopLatched {
            return guard.snapshot.clone();
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        if entering_takeover {
            guard.snapshot.control = AssistantControlState::Takeover;
            guard.snapshot.phase = AssistantPhase::Takeover;
            guard.snapshot.ptt_pressed = false;
            guard.snapshot.audio_level = 0.0;
        } else {
            guard.snapshot.control = AssistantControlState::Normal;
            recompute_phase_locked(&mut guard);
        }
        guard.snapshot.confirmed = true;
        guard.snapshot.error = None;
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }

    /// Updates the microphone mode preference. When `power == Off`, never enables
    /// actual mic capture or audio level.
    pub fn set_mic_mode(&self, mode: MicMode) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.mic_mode = mode;
        if mode != MicMode::Ptt {
            guard.snapshot.ptt_pressed = false;
        }
        if guard.snapshot.power == AssistantPowerState::On {
            guard.snapshot.actual.capturing_mic = compute_capturing_mic(
                guard.mic_capture_available,
                mode,
                guard.snapshot.ptt_pressed,
            );
            if !guard.snapshot.actual.capturing_mic {
                guard.snapshot.audio_level = 0.0;
            }
            recompute_phase_locked(&mut guard);
        } else {
            guard.snapshot.actual.capturing_mic = false;
            guard.snapshot.ptt_pressed = false;
            guard.snapshot.audio_level = 0.0;
        }
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }

    pub fn set_speaker_muted(&self, muted: bool) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.speaker_muted = muted;
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }

    /// Applies physical PTT hotkey press/release. Ignored when power is off or
    /// mic_mode is not `Ptt` or E-stop is latched.
    pub fn set_ptt_pressed(&self, pressed: bool) -> AssistantSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let allow = pressed
            && guard.snapshot.power == AssistantPowerState::On
            && guard.snapshot.mic_mode == MicMode::Ptt
            && guard.snapshot.control != AssistantControlState::EstopLatched;
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.ptt_pressed = allow;
        if guard.snapshot.power == AssistantPowerState::On {
            guard.snapshot.actual.capturing_mic = compute_capturing_mic(
                guard.mic_capture_available,
                guard.snapshot.mic_mode,
                allow,
            );
            if !guard.snapshot.actual.capturing_mic {
                guard.snapshot.audio_level = 0.0;
            }
            recompute_phase_locked(&mut guard);
        } else {
            guard.snapshot.actual.capturing_mic = false;
            guard.snapshot.audio_level = 0.0;
        }
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }

    /// Updates in-flight request count for `epoch`; rejects stale epochs.
    pub fn update_in_flight(&self, epoch: u64, delta: i32) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.power != AssistantPowerState::On
        {
            return None;
        }
        let current = i64::from(guard.snapshot.actual.in_flight_requests);
        let next = (current + i64::from(delta)).clamp(0, i64::from(u32::MAX)) as u32;
        guard.snapshot.actual.in_flight_requests = next;
        if next == 0 {
            guard.explicit_phase = None;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(&mut guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Updates real capture audio level for `epoch`; clamps to 0.0 when not capturing.
    pub fn set_audio_level(&self, epoch: u64, level: f32) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.power != AssistantPowerState::On
        {
            return None;
        }
        let clamped = if guard.snapshot.actual.capturing_mic && level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if (guard.snapshot.audio_level - clamped).abs() < f32::EPSILON {
            return None;
        }
        guard.snapshot.audio_level = clamped;
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        Some(guard.snapshot.clone())
    }

    /// Updates SkyDive audio uplink capture indicators independently per audio source
    /// (`mic` vs `system_audio`) so neither source can light up the other lamp (R5-03).
    pub fn mark_audio_uplink_capturing(
        &self,
        epoch: u64,
        capturing_mic: Option<bool>,
        capturing_system_audio: Option<bool>,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.power != AssistantPowerState::On {
            return None;
        }
        if let Some(raw) = capturing_mic {
            guard.skydive_raw_mic = raw;
        }
        Self::update_capture(&mut guard, capturing_system_audio)
    }

    pub(crate) fn sync_skydive_listener(&self, epoch: u64, listening: bool) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch || guard.snapshot.engine != AssistantEngineKind::Skydive {
            return None;
        }
        guard.skydive_speech_listening = listening;
        if guard.snapshot.power != AssistantPowerState::On {
            return None;
        }
        Self::update_capture(&mut guard, None)
    }

    fn update_capture(guard: &mut PowerInner, capturing_system_audio: Option<bool>) -> Option<AssistantSnapshot> {
        guard.mic_capture_available = guard.skydive_raw_mic || guard.skydive_speech_listening;
        let next_mic = compute_capturing_mic(
            guard.mic_capture_available,
            guard.snapshot.mic_mode,
            guard.snapshot.ptt_pressed,
        );
        let next_sys = match capturing_system_audio {
            Some(active) => active,
            None => guard.snapshot.actual.capturing_system_audio,
        };
        if guard.snapshot.actual.capturing_mic == next_mic
            && guard.snapshot.actual.capturing_system_audio == next_sys
        {
            return None;
        }
        guard.snapshot.actual.capturing_mic = next_mic;
        guard.snapshot.actual.capturing_system_audio = next_sys;
        if !next_mic {
            guard.snapshot.audio_level = 0.0;
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        recompute_phase_locked(guard);
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Handles unexpected server disconnect / SkyDive session termination for `epoch`.
    /// Never silently reconnects; returns to `Off` with optional error reason.
    pub fn mark_session_ended(
        &self,
        epoch: u64,
        error: Option<String>,
    ) -> Option<AssistantSnapshot> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot.session_epoch != epoch {
            return None;
        }
        if let Some(cancel) = guard.active_cancel.take() {
            cancel.cancel();
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.power = AssistantPowerState::Off;
        guard.snapshot.phase = if guard.snapshot.control == AssistantControlState::EstopLatched {
            AssistantPhase::Estop
        } else {
            AssistantPhase::Idle
        };
        guard.snapshot.ptt_pressed = false;
        guard.snapshot.audio_level = 0.0;
        guard.snapshot.actual = AssistantActualActivity::default();
        guard.snapshot.confirmed = true;
        guard.snapshot.error = error;
        guard.snapshot.recompute_label();
        Some(guard.snapshot.clone())
    }

    /// Syncs non-authorizing user preferences from a newly saved `AppConfig`,
    /// resetting `ptt_pressed = false` whenever the PTT binding changed or mode left PTT.
    ///
    /// Never infers `mic_capture_available` or `watching_screen` from config strings;
    /// authoritative live capabilities come strictly from the resident daemon/engine.
    pub fn sync_preferences_from_config(&self, cfg: &AppConfig, ptt_binding_changed: bool) -> AssistantSnapshot {
        let mic_mode = cfg
            .resolve_audio_input(None, None, false)
            .map(|r| r.effective.mic_mode)
            .unwrap_or(MicMode::Ptt);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot.mic_mode = mic_mode;
        if ptt_binding_changed || mic_mode != MicMode::Ptt {
            guard.snapshot.ptt_pressed = false;
        }
        if guard.snapshot.power == AssistantPowerState::Off {
            let next_engine = default_engine_from_config(cfg);
            if guard.snapshot.engine != next_engine {
                guard.snapshot.error = None;
            }
            guard.snapshot.engine = next_engine;
            guard.mic_capture_available = false;
            guard.snapshot.actual = AssistantActualActivity::default();
            guard.snapshot.ptt_pressed = false;
            guard.snapshot.audio_level = 0.0;
        } else if guard.snapshot.power == AssistantPowerState::On {
            if guard.snapshot.engine == AssistantEngineKind::Chat {
                // Never fabricate `watching_screen = true` or `mic_capture_available = true`
                // purely from config strings; live capabilities reconcile from the daemon.
                if !cfg.watch.enabled {
                    guard.snapshot.actual.watching_screen = false;
                }
                guard.snapshot.actual.wake_word_active = guard.mic_capture_available
                    && cfg.control.wake_enabled
                    && !cfg.control.wake_words.is_empty();
            }
            guard.snapshot.actual.capturing_mic = compute_capturing_mic(
                guard.mic_capture_available,
                mic_mode,
                guard.snapshot.ptt_pressed,
            );
            if !guard.snapshot.actual.capturing_mic {
                guard.snapshot.audio_level = 0.0;
            }
            recompute_phase_locked(&mut guard);
        }
        guard.snapshot.revision = guard.snapshot.revision.saturating_add(1);
        guard.snapshot.recompute_label();
        guard.snapshot.clone()
    }
}

fn compute_capturing_mic(
    mic_capture_available: bool,
    mic_mode: MicMode,
    ptt_pressed: bool,
) -> bool {
    if !mic_capture_available {
        return false;
    }
    match mic_mode {
        MicMode::Off => false,
        MicMode::Continuous => true,
        MicMode::Ptt => ptt_pressed,
    }
}

fn recompute_phase_locked(inner: &mut PowerInner) {
    let snap = &mut inner.snapshot;
    let explicit_phase = inner.explicit_phase;
    if snap.control == AssistantControlState::EstopLatched {
        snap.phase = AssistantPhase::Estop;
        return;
    }
    if snap.control == AssistantControlState::Takeover {
        snap.phase = AssistantPhase::Takeover;
        return;
    }
    if snap.power != AssistantPowerState::On {
        snap.phase = AssistantPhase::Idle;
        return;
    }
    if inner.speaking || inner.daemon_speaking {
        snap.phase = AssistantPhase::Speaking;
        return;
    }
    if let Some(explicit @ (AssistantPhase::Thinking | AssistantPhase::Speaking)) = explicit_phase {
        snap.phase = explicit;
        return;
    }
    if snap.actual.in_flight_requests > 0 {
        snap.phase = AssistantPhase::Working;
    } else if snap.actual.capturing_mic {
        snap.phase = AssistantPhase::Listening;
    } else {
        snap.phase = AssistantPhase::Idle;
    }
}

#[must_use]
pub fn default_engine_from_config(cfg: &AppConfig) -> AssistantEngineKind {
    match cfg.control.default_engine {
        Some(kiki_dive_runtime::config::DefaultEngine::Skydive) => AssistantEngineKind::Skydive,
        Some(kiki_dive_runtime::config::DefaultEngine::Chat) => AssistantEngineKind::Chat,
        None => {
            if cfg.ui.skydive_gateway.enabled {
                AssistantEngineKind::Skydive
            } else {
                AssistantEngineKind::Chat
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiki_dive_runtime::config::DefaultEngine;

    #[test]
    fn switching_default_engine_while_off_clears_stale_error() {
        let mut skydive_cfg = AppConfig::default();
        skydive_cfg.control.default_engine = Some(DefaultEngine::Skydive);
        let ctrl = AssistantPowerController::from_config(&skydive_cfg);

        let (epoch, _cancel, _starting) = ctrl.begin_start(AssistantEngineKind::Skydive);
        let failed = ctrl
            .fail_start(epoch, "SkyDive 握手失败".to_owned())
            .expect("fail_start snapshot");
        assert_eq!(failed.power, AssistantPowerState::Off);
        assert_eq!(failed.engine, AssistantEngineKind::Skydive);
        assert_eq!(failed.error.as_deref(), Some("SkyDive 握手失败"));

        // Re-syncing the same engine keeps the error visible.
        let same_engine = ctrl.sync_preferences_from_config(&skydive_cfg, false);
        assert_eq!(same_engine.engine, AssistantEngineKind::Skydive);
        assert_eq!(same_engine.error.as_deref(), Some("SkyDive 握手失败"));

        // Switching default engine to Chat while Off clears the stale SkyDive error.
        let mut chat_cfg = AppConfig::default();
        chat_cfg.control.default_engine = Some(DefaultEngine::Chat);
        let switched = ctrl.sync_preferences_from_config(&chat_cfg, false);
        assert_eq!(switched.power, AssistantPowerState::Off);
        assert_eq!(switched.engine, AssistantEngineKind::Chat);
        assert_eq!(switched.error, None);
    }

    #[test]
    fn the_label_names_the_engine_as_the_settings_do() {
        let mut snapshot = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, MicMode::Ptt);
        let mut label = |change: &dyn Fn(&mut AssistantSnapshot)| {
            change(&mut snapshot);
            snapshot.recompute_label();
            snapshot.activity_label.clone()
        };
        assert_eq!(label(&|s| s.power = AssistantPowerState::Starting), "通用对话 · 开启中");
        assert_eq!(label(&|s| s.power = AssistantPowerState::On), "通用对话 · 按键待命");
        assert_eq!(label(&|s| s.mic_mode = MicMode::Off), "通用对话 · 待命 · 闭麦");
        assert_eq!(label(&|s| s.phase = AssistantPhase::Speaking), "通用对话 · 播报中");
    }

    #[test]
    fn each_engine_keeps_its_log_while_the_other_is_used() {
        let ctrl = AssistantPowerController::from_config(&AppConfig::default());
        let bind = |engine, log: &str| {
            let work = ctrl.active_work_session_id().expect("work session");
            ctrl.bind_conversation_log(work, engine, Some(format!("{log}-id")), Some(log.to_owned()))
                .expect("bound")
        };
        ctrl.begin_start(AssistantEngineKind::Chat);
        bind(AssistantEngineKind::Chat, "chat.jsonl");
        ctrl.begin_start(AssistantEngineKind::Skydive);
        let skydive = bind(AssistantEngineKind::Skydive, "skydive.jsonl");
        assert_eq!(skydive.other_header_session_id(), Some("chat.jsonl-id"));
        // As after a restart of the app.
        let saved: ActiveConversationPointer =
            serde_json::from_str(&serde_json::to_string(&skydive).expect("write")).expect("read");
        let ctrl = AssistantPowerController::from_config(&AppConfig::default());
        ctrl.hydrate_conversation_pointer(saved);

        ctrl.begin_start(AssistantEngineKind::Chat);
        let chat = ctrl.active_conversation_pointer().expect("pointer");
        assert_eq!(chat.engine, AssistantEngineKind::Chat);
        assert_eq!(chat.log_rel_path.as_deref(), Some("chat.jsonl"));
        assert_eq!(chat.header_session_id.as_deref(), Some("chat.jsonl-id"));
        assert_eq!(chat.other_header_session_id(), Some("skydive.jsonl-id"));

        assert!(ctrl.clear_conversation_pointer_if_matches("skydive.jsonl-id"));
        let left = ctrl.active_conversation_pointer().expect("the chat log stays");
        assert_eq!((left.other, left.log_rel_path.as_deref()), (None, Some("chat.jsonl")));

        ctrl.rotate_work_session_to(Uuid::new_v4());
        ctrl.begin_start(AssistantEngineKind::Skydive);
        ctrl.begin_start(AssistantEngineKind::Chat);
        let fresh = ctrl.active_conversation_pointer().expect("pointer");
        assert_eq!((fresh.log_rel_path, fresh.other), (None, None));
    }

    #[test]
    fn a_pointer_saved_before_engines_had_their_own_logs_still_loads() {
        let old = r#"{"workSessionId":"w","engine":"chat","logRelPath":"a.jsonl"}"#;
        let pointer: ActiveConversationPointer = serde_json::from_str(old).expect("read");
        assert_eq!((pointer.log_rel_path.as_deref(), pointer.other), (Some("a.jsonl"), None));
    }

    #[test]
    fn r5_03_mark_audio_uplink_capturing_is_strictly_per_source() {
        let ctrl = AssistantPowerController::from_config(&AppConfig::default());
        let _ = ctrl.set_mic_mode(MicMode::Continuous);
        let (epoch, _cancel, _initial) = ctrl.begin_start(AssistantEngineKind::Skydive);
        ctrl.mark_started_with_capability(epoch, AssistantActualActivity::default(), false)
            .expect("session started");
        // System audio succeeds while mic fails -> ONLY capturing_system_audio lights up!
        let snap1 = ctrl
            .mark_audio_uplink_capturing(epoch, Some(false), Some(true))
            .expect("epoch matches");
        assert!(
            !snap1.actual.capturing_mic,
            "system audio frame must never light up mic"
        );
        assert!(snap1.actual.capturing_system_audio);

        // Mic later succeeds while system stays untouched via None.
        let snap2 = ctrl
            .mark_audio_uplink_capturing(epoch, Some(true), None)
            .expect("epoch matches");
        assert!(snap2.actual.capturing_mic);
        assert!(snap2.actual.capturing_system_audio);
    }
}
