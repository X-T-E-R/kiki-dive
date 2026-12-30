//! What the local UI can observe about the control owner, and the only two
//! answers it may give to a pending approval.
//!
//! Nothing here is reachable from the core (bridge/MCP) request set: a caller
//! that asks for an action must not be able to approve it.

use divekit_contract::CoreAction;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::HotkeyMonitorHealth;
use crate::overlay::ReviewAction;

/// Snapshot published whenever any part of it changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlSurfaceState {
    pub hotkeys: HotkeyMonitorHealth,
    pub speech: SpeechListenStatus,
    pub pending_approval: Option<PendingApproval>,
    pub hud: HudCapabilities,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechListenState {
    /// Not listening because nothing asked for it.
    #[default]
    Off,
    Listening,
    /// Recognition failed and a retry is scheduled.
    Recovering,
    /// Listening ended after a failure that retries did not or cannot fix.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechListenFault {
    /// The recognizer rejected or lost the current utterance.
    Recognition,
    /// The microphone stream ended or failed.
    Microphone,
    /// Credentials, configuration or an unsupported feature. Not retried.
    Configuration,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpeechListenStatus {
    pub state: SpeechListenState,
    pub fault: Option<SpeechListenFault>,
    pub detail: Option<String>,
    /// Failures since the recognizer last produced anything.
    pub consecutive_failures: u32,
    /// Whether the running listener requires a wake word.
    pub wake_enabled: bool,
}

/// One action waiting for the local user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    /// Names this presentation only. A later proposal always gets a new one.
    pub approval_id: Uuid,
    pub action: ReviewAction,
    pub target: Option<String>,
    pub application: Option<String>,
    pub effect: Option<String>,
    /// Each action of a batch that is approved as a whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<CoreAction>,
    /// Plain English fallback for surfaces that do not render `action`.
    pub summary: String,
    /// Unix milliseconds. The action is refused when it passes. `None` until
    /// the proposal is ready to be answered.
    pub expires_at_ms: Option<u64>,
}

/// What the on-screen HUD of this process can really do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HudCapabilities {
    /// A HUD window exists and draws action feedback.
    pub feedback: bool,
    /// Circle, box, arrow and label annotations are drawn.
    pub annotations: bool,
    /// The HUD has its own confirm and cancel buttons.
    pub confirm_buttons: bool,
    /// Ctrl+Enter approves the pending action shown on the HUD.
    pub confirm_shortcut: bool,
    /// Keystrokes in password fields are recognized. When false, all typed
    /// keys are masked because the focused field is unknown.
    pub password_detection: bool,
}
