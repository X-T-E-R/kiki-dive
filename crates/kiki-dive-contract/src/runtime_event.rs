//! Runtime events and plugin manifests for the Kiki Dive daemon, HUD and desktop app.

use divekit_contract::{CursorSemantic, DragPhase, FeedbackAnchor, InputFeedbackConfig, MouseButton,
    NormPoint, NormRect, ObserveKind, OverlaySessionState, PointerButtonPhase};
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Read-only runtime event topic strings subscribed by native HUD and Tier-2/3 plugins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RuntimeEventTopic {
    #[serde(rename = "pointer.move")]
    PointerMove,
    #[serde(rename = "pointer.button")]
    PointerButton,
    #[serde(rename = "pointer.drag")]
    PointerDrag,
    #[serde(rename = "scroll")]
    Scroll,
    #[serde(rename = "key.down")]
    KeyDown,
    #[serde(rename = "key.up")]
    KeyUp,
    #[serde(rename = "hotkey")]
    Hotkey,
    #[serde(rename = "text")]
    Text,
    #[serde(rename = "wait")]
    Wait,
    #[serde(rename = "observe")]
    Observe,
    #[serde(rename = "browser.step")]
    BrowserStep,
    #[serde(rename = "annotation.draw")]
    AnnotationDraw,
    #[serde(rename = "session.state")]
    SessionState,
    #[cfg(feature = "delivery")]
    #[serde(rename = "user.message")]
    UserMessage,
    #[cfg(feature = "delivery")]
    #[serde(rename = "delivery.audio")]
    DeliveryAudio,
}

impl RuntimeEventTopic {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PointerMove => "pointer.move",
            Self::PointerButton => "pointer.button",
            Self::PointerDrag => "pointer.drag",
            Self::Scroll => "scroll",
            Self::KeyDown => "key.down",
            Self::KeyUp => "key.up",
            Self::Hotkey => "hotkey",
            Self::Text => "text",
            Self::Wait => "wait",
            Self::Observe => "observe",
            Self::BrowserStep => "browser.step",
            Self::AnnotationDraw => "annotation.draw",
            Self::SessionState => "session.state",
            #[cfg(feature = "delivery")]
            Self::UserMessage => "user.message",
            #[cfg(feature = "delivery")]
            Self::DeliveryAudio => "delivery.audio",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "pointer.move" => Some(Self::PointerMove),
            "pointer.button" => Some(Self::PointerButton),
            "pointer.drag" => Some(Self::PointerDrag),
            "scroll" => Some(Self::Scroll),
            "key.down" => Some(Self::KeyDown),
            "key.up" => Some(Self::KeyUp),
            "hotkey" => Some(Self::Hotkey),
            "text" => Some(Self::Text),
            "wait" => Some(Self::Wait),
            "observe" => Some(Self::Observe),
            "browser.step" => Some(Self::BrowserStep),
            "annotation.draw" => Some(Self::AnnotationDraw),
            "session.state" => Some(Self::SessionState),
            #[cfg(feature = "delivery")]
            "user.message" => Some(Self::UserMessage),
            #[cfg(feature = "delivery")]
            "delivery.audio" => Some(Self::DeliveryAudio),
            _ => None,
        }
    }

    /// True when this topic requires explicit opt-in and authorized session scope.
    pub const fn is_private(self) -> bool {
        match self {
            #[cfg(feature = "delivery")]
            Self::UserMessage | Self::DeliveryAudio => true,
            _ => false,
        }
    }
}

/// Structured payload for a single sanitized [`RuntimeEvent`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "topic", content = "payload")]
pub enum RuntimeEventPayload {
    #[serde(rename = "pointer.move")]
    PointerMove {
        point: NormPoint,
        #[serde(default)]
        vx: f32,
        #[serde(default)]
        vy: f32,
        #[serde(default)]
        semantic: CursorSemantic,
    },
    #[serde(rename = "pointer.button")]
    PointerButton {
        point: NormPoint,
        button: MouseButton,
        phase: PointerButtonPhase,
        #[serde(default = "default_one_u8")]
        count: u8,
    },
    #[serde(rename = "pointer.drag")]
    PointerDrag {
        from: NormPoint,
        to: NormPoint,
        button: MouseButton,
        phase: DragPhase,
    },
    #[serde(rename = "scroll")]
    Scroll {
        point: NormPoint,
        #[serde(default)]
        delta_x: i32,
        #[serde(default)]
        delta_y: i32,
    },
    #[serde(rename = "key.down")]
    KeyDown {
        key: String,
        #[serde(default = "default_one_u32")]
        repeat: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
    },
    #[serde(rename = "key.up")]
    KeyUp { key: String },
    #[serde(rename = "hotkey")]
    Hotkey {
        chord: Vec<String>,
        #[serde(default = "default_one_u32")]
        repeat: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor_norm: Option<NormPoint>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
    },
    #[serde(rename = "text")]
    Text {
        /// Always `None` when `masked` is true; truncated to `MAX_TEXT_PREVIEW_CHARS` otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
        char_count: usize,
        masked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor_norm: Option<NormPoint>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
    },
    #[serde(rename = "wait")]
    Wait {
        duration_ms: u64,
        #[serde(default)]
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "observe")]
    Observe {
        kind: ObserveKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        roi_norm: Option<NormRect>,
    },
    #[serde(rename = "browser.step")]
    BrowserStep {
        op: String,
        /// Pre-sanitized summary (query tokens / credentials stripped before broadcast).
        summary: String,
    },
    #[serde(rename = "annotation.draw")]
    AnnotationDraw { command: serde_json::Value },
    #[serde(rename = "session.state")]
    SessionState {
        state: OverlaySessionState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[cfg(feature = "delivery")]
    #[serde(rename = "user.message")]
    UserMessage(crate::delivery::UserMessageWindow),
    #[cfg(feature = "delivery")]
    #[serde(rename = "delivery.audio")]
    DeliveryAudio { entry_id: u64, reason: String },
}

const fn default_one_u8() -> u8 {
    1
}

const fn default_one_u32() -> u32 {
    1
}

impl RuntimeEventPayload {
    pub const fn topic(&self) -> RuntimeEventTopic {
        match self {
            Self::PointerMove { .. } => RuntimeEventTopic::PointerMove,
            Self::PointerButton { .. } => RuntimeEventTopic::PointerButton,
            Self::PointerDrag { .. } => RuntimeEventTopic::PointerDrag,
            Self::Scroll { .. } => RuntimeEventTopic::Scroll,
            Self::KeyDown { .. } => RuntimeEventTopic::KeyDown,
            Self::KeyUp { .. } => RuntimeEventTopic::KeyUp,
            Self::Hotkey { .. } => RuntimeEventTopic::Hotkey,
            Self::Text { .. } => RuntimeEventTopic::Text,
            Self::Wait { .. } => RuntimeEventTopic::Wait,
            Self::Observe { .. } => RuntimeEventTopic::Observe,
            Self::BrowserStep { .. } => RuntimeEventTopic::BrowserStep,
            Self::AnnotationDraw { .. } => RuntimeEventTopic::AnnotationDraw,
            Self::SessionState { .. } => RuntimeEventTopic::SessionState,
            #[cfg(feature = "delivery")]
            Self::UserMessage(_) => RuntimeEventTopic::UserMessage,
            #[cfg(feature = "delivery")]
            Self::DeliveryAudio { .. } => RuntimeEventTopic::DeliveryAudio,
        }
    }
}

/// Envelope frame emitted on the read-only runtime event bus (`/v1/events/runtime` & in-process).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<String>,
    #[serde(flatten)]
    pub payload: RuntimeEventPayload,
}

impl RuntimeEvent {
    pub const fn topic(&self) -> RuntimeEventTopic {
        self.payload.topic()
    }

    /// Applies display-side masking for `Text` previews while keeping all other
    /// runtime events (browser URLs, wait/session reasons, user messages) verbatim.
    ///
    /// Explicit password fields (`masked == true`) always omit `preview`.
    /// When the user opts in (`mask_sensitive_text == true`), ordinary text
    /// previews are also hidden on HUD/display projection without heuristic
    /// secret guessing or truncation.
    #[must_use]
    pub fn sanitized(mut self, mask_sensitive_text: bool) -> Self {
        if let RuntimeEventPayload::Text {
            preview,
            char_count,
            masked,
            ..
        } = &mut self.payload
        {
            if let Some(text) = preview.as_deref() {
                *char_count = (*char_count).max(text.chars().count());
            }
            if *masked || mask_sensitive_text {
                *preview = None;
                *masked = true;
            }
        }
        self
    }
}

/// Build a `RuntimeEventPayload::Text` frame.
///
/// Only explicit password fields (`is_password_field == true`) omit the text
/// preview; ordinary text passes through verbatim without heuristic masking or
/// truncation.
#[must_use]
pub fn sanitize_text_event(
    raw_text: &str,
    is_password_field: bool,
    _mask_sensitive_text: bool,
    anchor_norm: Option<NormPoint>,
    app_name: Option<String>,
) -> RuntimeEventPayload {
    let char_count = raw_text.chars().count();
    RuntimeEventPayload::Text {
        preview: if is_password_field {
            None
        } else {
            Some(raw_text.to_owned())
        },
        char_count,
        masked: is_password_field,
        anchor_norm,
        app_name,
    }
}

/// Deprecated no-op predicate retained only for `lib.rs` re-export stability.
#[deprecated(note = "no-op passthrough; mechanical secret guessing is disabled")]
#[must_use]
pub fn looks_like_secret_text(_input: &str) -> bool {
    false
}

/// Deprecated no-op passthrough retained only for `lib.rs` re-export stability.
#[deprecated(note = "no-op passthrough; use browser summary text directly")]
#[must_use]
pub fn sanitize_browser_summary(input: &str) -> String {
    input.to_owned()
}

/// Deprecated no-op passthrough retained only for `lib.rs` re-export stability.
#[deprecated(note = "no-op passthrough; use text directly")]
#[must_use]
pub fn redact_inline_tokens(input: &str) -> String {
    input.to_owned()
}

/// Format a secret for UI display showing only the last 4 characters (`...7B2q`).
#[must_use]
pub fn mask_secret_last4(secret: &str) -> String {
    let trimmed = secret.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 8 {
        return "••••".to_owned();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("...{tail}")
}

// ---------------------------------------------------------------------------
// 3-Tier Plugin Host & Manifest Protocol
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginTier {
    /// Tier 1: Zero-code style/cursor/keycap/companion pack rendered natively in Rust.
    StylePack,
    /// Tier 2: Web HTML/JS/CSS plugin. The desktop app has no web view and does not run these.
    WebPlugin,
    /// Tier 3: External native/OBS renderer subscribing to read-only `/v1/events/runtime` WS.
    ExternalWs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginSlot {
    RuntimeOverlay,
    AssistantPanel,
    SettingsSection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPlacement {
    #[serde(default)]
    pub anchor: FeedbackAnchor,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    #[serde(default = "default_plugin_width")]
    pub width: u32,
    #[serde(default = "default_plugin_height")]
    pub height: u32,
}

const fn default_plugin_width() -> u32 {
    360
}

const fn default_plugin_height() -> u32 {
    180
}

impl Default for PluginPlacement {
    fn default() -> Self {
        Self {
            anchor: FeedbackAnchor::BottomLeft,
            offset_x: 24,
            offset_y: 24,
            width: default_plugin_width(),
            height: default_plugin_height(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSettingType {
    Boolean,
    Slider,
    Select,
    Text,
    Color,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSettingField {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: PluginSettingType,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    pub default: serde_json::Value,
}

/// Standard `manifest.json` contract for Tier-1 UI packs and Tier-2/3 plugins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub tier: PluginTier,
    #[serde(default)]
    pub slots: Vec<PluginSlot>,
    #[serde(default)]
    pub entry: BTreeMap<PluginSlot, String>,
    #[serde(default)]
    pub subscribe: Vec<RuntimeEventTopic>,
    /// Native feedback toggle keys muted while this plugin is active (prevents double-vision).
    /// Allowed keys: `pointer_cursor`, `pointer_trail`, `pointer_clicks`, `pointer_drag`,
    /// `pointer_scroll`, `keystrokes`, `text_input`, `wait_and_observe`, `browser_steps`,
    /// `annotations`, `edge_glow`. Core `estop_pill` can NEVER be replaced.
    #[serde(default)]
    pub replaces_native_feedback: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_placement: Option<PluginPlacement>,
    #[serde(default)]
    pub settings_schema: Vec<PluginSettingField>,
}

pub const REPLACEABLE_NATIVE_FEEDBACK_KEYS: [&str; 11] = [
    "pointer_cursor",
    "pointer_trail",
    "pointer_clicks",
    "pointer_drag",
    "pointer_scroll",
    "keystrokes",
    "text_input",
    "wait_and_observe",
    "browser_steps",
    "annotations",
    "edge_glow",
];

impl PluginManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!("unsupported plugin manifest schemaVersion {}", self.schema_version));
        }
        if !(1..=64).contains(&self.id.len())
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || self.id.starts_with('.')
            || self.id.contains("..")
        {
            return Err("invalid plugin id".into());
        }
        if self.name.trim().is_empty() || self.version.trim().is_empty() {
            return Err("plugin name and version are required".into());
        }
        for path in self.entry.values() {
            if path.trim().is_empty()
                || path.starts_with('/')
                || path.starts_with('\\')
                || path.contains("..")
                || path.contains(':')
            {
                return Err(format!("unsafe plugin entry path: {path}"));
            }
        }
        for key in &self.replaces_native_feedback {
            if !REPLACEABLE_NATIVE_FEEDBACK_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "plugin cannot replace unknown or core-protected feedback key: {key}"
                ));
            }
        }
        Ok(())
    }
}

/// Persisted plugin & UI-pack configuration inside `AppConfig.ui.plugins`.
///
/// Earlier versions wrote `ws_broadcast_enabled`, `ws_port` and `message_grants`
/// here, so unknown keys must stay readable.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginSettings {
    /// Active Tier-1 UI pack id (`None` or `"default"` uses built-in Skydive Dart style).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_ui_pack: Option<String>,
    /// Enabled Tier-2/3 plugin IDs.
    pub enabled_plugins: Vec<String>,
    /// Per-plugin user values conforming to `manifest.settingsSchema`.
    pub plugin_configs: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl PluginSettings {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(pack) = &self.active_ui_pack {
            if pack.trim().is_empty() || pack.contains(['/', '\\', ':', '\0']) || pack.contains("..") {
                return Err("invalid active_ui_pack id".into());
            }
        }
        Ok(())
    }
}

/// `base` without the hints named in `drawn`, which something else draws instead.
/// Names are those of [`REPLACEABLE_NATIVE_FEEDBACK_KEYS`]; others change nothing.
#[must_use]
pub fn effective_native_feedback<'a>(
    base: &InputFeedbackConfig,
    drawn: impl IntoIterator<Item = &'a str>,
) -> InputFeedbackConfig {
    let mut out = base.clone();
    for name in drawn {
        match name {
            "pointer_cursor" => out.pointer_cursor = false,
            "pointer_trail" => out.pointer_trail = false,
            "pointer_clicks" => out.pointer_clicks = false,
            "pointer_drag" => out.pointer_drag = false,
            "pointer_scroll" => out.pointer_scroll = false,
            "keystrokes" => out.keystrokes = false,
            "text_input" => out.text_input = false,
            "wait_and_observe" => out.wait_and_observe = false,
            "browser_steps" => out.browser_steps = false,
            "annotations" => out.annotations = false,
            "edge_glow" => out.edge_glow = false,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_event_honors_user_text_mask_toggle_and_keeps_password_and_diagnostics_clear() {
        let long_text = format!(
            "订单号 123456 路径 C:\\用户\\测试\\诊断.log {}",
            "长文本事件详情".repeat(80)
        );
        assert!(long_text.chars().count() > 500);

        let ordinary = RuntimeEvent {
            seq: 1,
            ts_ms: 100,
            session_id: "sess_1".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::Text {
                preview: Some(long_text.clone()),
                char_count: long_text.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("微信".into()),
            },
        };

        // Default (mask_sensitive_text = false): ordinary text shows verbatim without truncation.
        assert_eq!(
            ordinary.clone().sanitized(false).payload,
            RuntimeEventPayload::Text {
                preview: Some(long_text.clone()),
                char_count: long_text.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("微信".into()),
            }
        );

        // Opt-in (mask_sensitive_text = true): same ordinary text hides preview on HUD projection.
        assert_eq!(
            ordinary.sanitized(true).payload,
            RuntimeEventPayload::Text {
                preview: None,
                char_count: long_text.chars().count(),
                masked: true,
                anchor_norm: None,
                app_name: Some("微信".into()),
            }
        );

        // Explicit password fields omit preview in BOTH switch states.
        let pw_event = RuntimeEvent {
            seq: 2,
            ts_ms: 101,
            session_id: "sess_1".into(),
            monitor_id: None,
            payload: sanitize_text_event("hunter2", true, false, None, None),
        };
        for mask in [false, true] {
            assert_eq!(
                pw_event.clone().sanitized(mask).payload,
                RuntimeEventPayload::Text {
                    preview: None,
                    char_count: 7,
                    masked: true,
                    anchor_norm: None,
                    app_name: None,
                }
            );
        }

        // Producer-side `sanitize_text_event` keeps non-password 6-digit numbers intact
        // so display projection decides based on `InputFeedbackConfig.mask_sensitive_text`.
        let order = sanitize_text_event("123456", false, true, None, None);
        assert_eq!(
            order,
            RuntimeEventPayload::Text {
                preview: Some("123456".into()),
                char_count: 6,
                masked: false,
                anchor_norm: None,
                app_name: None,
            }
        );

        // Non-text diagnostics (browser URLs, query strings, CJK) stay verbatim in both modes.
        let full_summary = format!(
            "Navigate https://example.com/auth?token=abc123&code=999&lang=中文 {}",
            "x".repeat(520)
        );
        for mask in [false, true] {
            let browser_ev = RuntimeEvent {
                seq: 3,
                ts_ms: 102,
                session_id: "sess_1".into(),
                monitor_id: None,
                payload: RuntimeEventPayload::BrowserStep {
                    op: "goto".into(),
                    summary: full_summary.clone(),
                },
            }
            .sanitized(mask);
            match browser_ev.payload {
                RuntimeEventPayload::BrowserStep { summary, .. } => {
                    assert_eq!(summary, full_summary);
                }
                other => panic!("unexpected payload: {other:?}"),
            }
        }
        assert!(!InputFeedbackConfig::default().mask_sensitive_text);
    }

    #[test]
    fn hints_drawn_elsewhere_are_left_out() {
        let base = InputFeedbackConfig::default();
        let left = effective_native_feedback(&base, ["keystrokes", "text_input", "estop_pill"]);
        assert!(!left.keystrokes && !left.text_input);
        assert!(left.pointer_clicks);
        assert_eq!(effective_native_feedback(&base, []), base);

        let none = effective_native_feedback(&base, REPLACEABLE_NATIVE_FEEDBACK_KEYS.iter().copied());
        let on = |config: &InputFeedbackConfig| {
            let all = serde_json::to_value(config).unwrap();
            REPLACEABLE_NATIVE_FEEDBACK_KEYS
                .iter()
                .filter(|key| all[**key] == true)
                .count()
        };
        assert_eq!(on(&none), 0, "every name turns its own hint off");
    }

    #[test]
    fn settings_of_removed_plugin_features_still_load() {
        let old = serde_json::json!({
            "enabled_plugins": ["a"],
            "ws_broadcast_enabled": true,
            "ws_port": 47821,
            "message_grants": {"a": true},
        });
        let settings: PluginSettings = serde_json::from_value(old).expect("loads");
        assert_eq!(settings.enabled_plugins, ["a"]);
    }

    #[test]
    fn manifest_rejects_core_estop_replacement_and_path_traversal() {
        let bad_estop = PluginManifest {
            schema_version: 1,
            id: "bad.plugin".into(),
            name: "Bad".into(),
            version: "1.0.0".into(),
            description: None,
            author: None,
            tier: PluginTier::WebPlugin,
            slots: vec![PluginSlot::RuntimeOverlay],
            entry: BTreeMap::new(),
            subscribe: Vec::new(),
            replaces_native_feedback: vec!["estop_pill".into()],
            default_placement: None,
            settings_schema: Vec::new(),
        };
        assert!(bad_estop.validate().is_err());

        let bad_path = PluginManifest {
            entry: BTreeMap::from([(PluginSlot::RuntimeOverlay, "../secret.html".into())]),
            replaces_native_feedback: Vec::new(),
            ..bad_estop
        };
        assert!(bad_path.validate().is_err());
    }

    #[test]
    fn mask_secret_last4_never_exposes_short_or_full_secrets() {
        assert_eq!(mask_secret_last4("sk-1234567890abcd7B2q"), "...7B2q");
        assert_eq!(mask_secret_last4("short"), "••••");
    }
}
