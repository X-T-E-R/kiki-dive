//! The seam between the desktop backend and its UI.
//!
//! The backend knows no UI toolkit. [`DesktopApp`] is the handle every command
//! and background task holds: it owns the state, the runtime and the event
//! channel. The UI subscribes to [`DesktopEvent`]s and implements
//! [`WindowHost`], through which the backend shows, places and hides windows.

use std::{
    fmt,
    ops::Deref,
    sync::{Arc, OnceLock},
};

use kiki_dive_contract::{
    PluginPlacement, RuntimeEvent, UserMessageWindow,
    voice_hub::{DownloadJob, VoiceInventoryChangedEvent, VoiceOperationEvent, VoiceState},
};
use tokio::{sync::broadcast, task::JoinHandle};

use crate::{
    assistant_power::AssistantSnapshot,
    capsule::{
        CapsuleStateEvent,
        layout::{CapsuleState, MonitorWorkArea, PhysicalRect},
    },
    commands::{
        AssistantSessionResetEvent, ControlHealth, DaemonHealthDto, DaemonLifecycleDto, DesktopAppState,
        DesktopConfigSnapshot, PendingConfirmation, ProviderSummary, TurnProgress,
    },
    mic_test::MicLevelEvent,
    session_trace::SessionsChangedEvent,
    skydive_oauth::SkydiveAuthEvent,
};

/// How many events a slow subscriber may fall behind before it loses the oldest.
/// A lagging UI re-reads the state instead of replaying (see [`DesktopEvents`]).
const EVENT_BUFFER: usize = 1024;

/// Everything the backend tells the UI.
#[derive(Clone, Debug)]
pub enum DesktopEvent {
    /// The saved configuration changed, whoever saved it.
    ConfigChanged(Arc<DesktopConfigSnapshot>),
    Assistant(AssistantSnapshot),
    AssistantSessionReset(AssistantSessionResetEvent),
    DaemonLifecycle(DaemonLifecycleDto),
    DaemonHealth(DaemonHealthDto),
    Capsule(CapsuleStateEvent),
    MicLevel(MicLevelEvent),
    SkydiveAuth(SkydiveAuthEvent),
    VoiceOperation(VoiceOperationEvent),
    VoiceInventoryChanged(VoiceInventoryChangedEvent),
    VoiceRuntime(VoiceState),
    VoiceDownload(DownloadJob),
    /// Session records appeared, grew, ended, went away or were edited.
    SessionsChanged(SessionsChangedEvent),
    /// The model services, after one was changed or checked.
    Providers(Vec<ProviderSummary>),
    /// How an MCP server is connected may have changed: see
    /// [`list_mcp_connections`](crate::commands::list_mcp_connections). Sent while a
    /// [`watch_mcp_connections`](crate::commands::watch_mcp_connections) is held.
    McpConnectionsChanged,
    /// The user's latest request and what is happening with it, or that there is
    /// none any more.
    Turn(Option<TurnProgress>),
    /// The assistant's messages in one session. Replaces what was shown for it.
    /// `snapshot` is `true` for initial subscribe / lag-recovery frames that
    /// restore cached windows without re-triggering live toasts.
    Messages {
        session_id: String,
        window: UserMessageWindow,
        snapshot: bool,
    },
    /// Whether the resident daemon's delivery `AudioDuplexGate` currently holds
    /// an active TTS playback lease (covers embedded, external, SkyDive, and CLI).
    DaemonSpeaking(bool),
    /// Something the assistant just did with the mouse, the keyboard or a
    /// browser. Live only: nothing replays it.
    Operation(RuntimeEvent),
    /// The action that waits to be allowed, or that none does any more. Answered
    /// with [`answer_confirmation`](crate::commands::answer_confirmation).
    Confirmation(Option<PendingConfirmation>),
    /// Whether the global shortcuts, the emergency stop among them, listening
    /// and the on-screen hints work. `None` while no service is connected.
    ControlHealth(Option<ControlHealth>),
}

/// A page of the settings window, and optionally the field to bring into view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsTarget {
    pub tab: Option<String>,
    pub field: Option<String>,
}

/// Where the capsule goes and how it takes input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsulePlacement {
    pub rect: PhysicalRect,
    /// Of the monitor the rectangle is on.
    pub scale_factor: f64,
    pub mode: CapsuleState,
    /// Takes the keyboard. Only a user's own expansion does; a height change never.
    pub focus: bool,
}

/// A mounted runtime overlay of an enabled plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginOverlaySpec {
    pub plugin_id: String,
    pub placement: PluginPlacement,
}

/// The windows, as the backend needs them.
///
/// Calls block until the window system has answered, so errors reach the
/// command that asked. Never call them on the UI's own threads.
pub trait WindowHost: Send + Sync + 'static {
    /// All monitors and the primary one, in physical pixels.
    fn monitors(&self) -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String>;
    /// Places the capsule, applies its input and capture attributes, then shows it.
    fn show_capsule(&self, placement: CapsulePlacement) -> Result<(), String>;
    /// Moves and resizes the capsule. Does not show or focus it.
    fn place_capsule(&self, rect: PhysicalRect) -> Result<(), String>;
    fn hide_capsule(&self) -> Result<(), String>;
    /// Read back from the window system, not from what was last asked for.
    fn capsule_visible(&self) -> Result<bool, String>;
    fn capsule_rect(&self) -> Result<Option<PhysicalRect>, String>;
    /// Whether screenshots show the capsule, read back from the window system:
    /// on Windows `GetWindowDisplayAffinity` is not `WDA_EXCLUDEFROMCAPTURE`.
    fn capsule_in_screenshots(&self) -> Result<bool, String> {
        Err("窗口宿主没有回读截图排除状态。".to_owned())
    }
    fn open_settings(&self, target: SettingsTarget) -> Result<(), String>;
    /// The complete set of plugin overlays that should be mounted.
    fn set_plugin_overlays(&self, overlays: Vec<PluginOverlaySpec>) -> Result<(), String>;
    /// Ends the UI's event loop. The process exits after it returns.
    fn quit(&self);
}

struct Inner {
    state: DesktopAppState,
    events: broadcast::Sender<DesktopEvent>,
    windows: OnceLock<Arc<dyn WindowHost>>,
    runtime: tokio::runtime::Handle,
}

/// The running desktop backend. Cheap to clone; every clone is the same app.
#[derive(Clone)]
pub struct DesktopApp(Arc<Inner>);

impl fmt::Debug for DesktopApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopApp").finish_non_exhaustive()
    }
}

/// Two handles are equal when they are of the same app.
impl PartialEq for DesktopApp {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Commands take the state; an app stands in for it.
impl Deref for DesktopApp {
    type Target = DesktopAppState;

    fn deref(&self) -> &DesktopAppState {
        &self.0.state
    }
}

impl DesktopApp {
    #[must_use]
    pub fn new(state: DesktopAppState, runtime: tokio::runtime::Handle) -> Self {
        Self(Arc::new(Inner {
            state,
            events: broadcast::channel(EVENT_BUFFER).0,
            windows: OnceLock::new(),
            runtime,
        }))
    }

    /// Connects the UI. Window calls fail until then.
    ///
    /// # Errors
    /// A host is already connected.
    pub fn connect_windows(&self, host: Arc<dyn WindowHost>) -> Result<(), String> {
        self.0
            .windows
            .set(host)
            .map_err(|_| "窗口宿主已连接。".to_owned())
    }

    #[must_use]
    pub fn state(&self) -> &DesktopAppState {
        &self.0.state
    }

    /// # Errors
    /// No UI is connected.
    pub fn windows(&self) -> Result<&dyn WindowHost, String> {
        self.0
            .windows
            .get()
            .map(AsRef::as_ref)
            .ok_or_else(|| "桌面窗口尚未就绪。".to_owned())
    }

    /// Sends `event` to every subscriber. With none, it is dropped.
    pub fn emit(&self, event: DesktopEvent) {
        let _ = self.0.events.send(event);
    }

    #[must_use]
    pub fn subscribe(&self) -> DesktopEvents {
        DesktopEvents(self.0.events.subscribe())
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.0.runtime.spawn(future)
    }

    #[must_use]
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.0.runtime
    }
}

/// What a subscriber receives.
#[derive(Clone, Debug)]
pub enum Received {
    Event(Box<DesktopEvent>),
    /// Events were dropped: read the state again.
    Lagged,
}

/// A subscription to [`DesktopEvent`]s.
#[derive(Debug)]
pub struct DesktopEvents(broadcast::Receiver<DesktopEvent>);

impl DesktopEvents {
    /// The next event; `None` once the app is gone.
    pub async fn recv(&mut self) -> Option<Received> {
        match self.0.recv().await {
            Ok(event) => Some(Received::Event(Box::new(event))),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Received::Lagged),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}
