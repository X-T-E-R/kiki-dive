//! Read-only runtime visualization event bus protocol, layered visual/media
//! configuration overrides, and 3-tier plugin manifest contracts.
//!
//! Pure data and validation layer (zero OS/UI/async dependencies) so Form A
//! (`cua-kiki-bridge`) remains completely unpolluted while Form B daemon,
//! native HUD (`cua-hud-overlay`), and desktop app (`apps/kiki-dive`)
//! share one canonical wire contract.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::desktop::{MouseButton, NormPoint};
pub use crate::settings::{
    ConfigLayer, MAX_FIXED_REFRESH_HZ, MIN_FIXED_REFRESH_HZ, MediaTransformConfig,
    MediaTransformOverrides, RefreshMode, ResolvedConfig,
};

/// Bounds for keystroke/input bubble hold duration in milliseconds (`1.0..=6.0 s`).
pub const MIN_FEEDBACK_HOLD_MS: u32 = 1_000;
pub const MAX_FEEDBACK_HOLD_MS: u32 = 6_000;

/// Bounds for feedback bubble fade-out duration in milliseconds.
pub const MIN_FEEDBACK_FADE_MS: u32 = 100;
pub const MAX_FEEDBACK_FADE_MS: u32 = 1_500;

/// Maximum unmasked text preview length broadcast in `RuntimeEventPayload::Text`.
pub const MAX_TEXT_PREVIEW_CHARS: usize = 28;

/// Normalized axis-aligned rectangle in `[0.0, 1.0]` screen space.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 14 semantic cursor shapes (aligned with upstream trycua/cua `cursor-overlay` presence cursors).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorSemantic {
    #[default]
    Arrow,
    Pointer,
    IBeam,
    Wait,
    Grab,
    Grabbing,
    Crosshair,
    Move,
    ResizeNs,
    ResizeEw,
    ResizeNesw,
    ResizeNwse,
    NotAllowed,
    Zoom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButtonPhase {
    Down,
    Up,
    Click,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DragPhase {
    Start,
    Move,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveKind {
    Frame,
    Zoom,
    Inspect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlaySessionState {
    #[default]
    Idle,
    Working,
    Confirming,
    Takeover,
    Stopped,
}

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

    /// Enforce mandatory pre-broadcast sanitization so raw secrets, passwords,
    /// and sensitive URL query tokens never leave the daemon.
    #[must_use]
    pub fn sanitized(mut self, mask_sensitive_text: bool) -> Self {
        match &mut self.payload {
            RuntimeEventPayload::Text {
                preview,
                char_count,
                masked,
                ..
            } => {
                if *masked {
                    *preview = None;
                } else if let Some(text) = preview.as_deref() {
                    if mask_sensitive_text && looks_like_secret_text(text) {
                        *masked = true;
                        *preview = None;
                    } else {
                        *char_count = (*char_count).max(text.chars().count());
                        *preview = Some(truncate_preview(text, MAX_TEXT_PREVIEW_CHARS));
                    }
                }
            }
            RuntimeEventPayload::BrowserStep { summary, .. } => {
                *summary = sanitize_browser_summary(summary);
            }
            RuntimeEventPayload::SessionState { reason, .. } => {
                if let Some(text) = reason.as_mut() {
                    *text = redact_inline_tokens(text);
                }
            }
            RuntimeEventPayload::Wait { reason, .. } => {
                if let Some(text) = reason.as_mut() {
                    *text = redact_inline_tokens(text);
                }
            }
            #[cfg(feature = "delivery")]
            RuntimeEventPayload::UserMessage(window) => {
                let taken = std::mem::take(window);
                *window =
                    crate::delivery::sanitize_user_message_window(taken, mask_sensitive_text);
            }
            #[cfg(feature = "delivery")]
            RuntimeEventPayload::DeliveryAudio { .. } => {}
            RuntimeEventPayload::PointerMove { .. }
            | RuntimeEventPayload::PointerButton { .. }
            | RuntimeEventPayload::PointerDrag { .. }
            | RuntimeEventPayload::Scroll { .. }
            | RuntimeEventPayload::KeyDown { .. }
            | RuntimeEventPayload::KeyUp { .. }
            | RuntimeEventPayload::Hotkey { .. }
            | RuntimeEventPayload::Observe { .. }
            | RuntimeEventPayload::AnnotationDraw { .. } => {}
        }
        self
    }
}

/// Build a sanitized `RuntimeEventPayload::Text` frame before broadcast.
#[must_use]
pub fn sanitize_text_event(
    raw_text: &str,
    is_password_field: bool,
    mask_sensitive_text: bool,
    anchor_norm: Option<NormPoint>,
    app_name: Option<String>,
) -> RuntimeEventPayload {
    let char_count = raw_text.chars().count();
    let should_mask = is_password_field || (mask_sensitive_text && looks_like_secret_text(raw_text));
    RuntimeEventPayload::Text {
        preview: if should_mask {
            None
        } else {
            Some(truncate_preview(raw_text, MAX_TEXT_PREVIEW_CHARS))
        },
        char_count,
        masked: should_mask,
        anchor_norm,
        app_name,
    }
}

/// Heuristic detector for credentials, API keys, Bearer tokens, and 6-digit OTPs.
#[must_use]
pub fn looks_like_secret_text(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("bearer ")
        || lower.starts_with("sk-")
        || lower.starts_with("sk_")
        || lower.starts_with("pk_")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("xoxb-")
        || lower.starts_with("aiza")
        || lower.contains("api_key=")
        || lower.contains("token=")
        || lower.contains("password=")
        || lower.contains("secret=")
    {
        return true;
    }
    // 6-digit OTP / verification code standing alone
    if (6..=8).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // Long opaque token-like strings without whitespace (e.g. JWT / client keys)
    if trimmed.len() >= 24
        && !trimmed.bytes().any(|b| b.is_ascii_whitespace())
        && trimmed.contains('.')
        && trimmed.split('.').count() == 3
    {
        return true;
    }
    false
}

/// Strip URL query strings and inline Bearer tokens from browser step summaries.
#[must_use]
pub fn sanitize_browser_summary(input: &str) -> String {
    let mut parts = Vec::new();
    for token in input.split_whitespace() {
        if token.contains("://") {
            let cleaned = token.split(['?', '#']).next().unwrap_or(token);
            // Strip embedded userinfo (https://user:pass@host/path -> https://host/path)
            let cleaned = if let Some((scheme, rest)) = cleaned.split_once("://") {
                if let Some((_auth, host_path)) = rest.split_once('@') {
                    format!("{scheme}://{host_path}")
                } else {
                    cleaned.to_owned()
                }
            } else {
                cleaned.to_owned()
            };
            parts.push(cleaned);
        } else {
            parts.push(token.to_owned());
        }
    }
    let redacted = redact_inline_tokens(&parts.join(" "));
    truncate_preview(&redacted, 72)
}

/// Mask inline `Bearer <token>` or `sk-...` tokens inside status/reason strings.
#[must_use]
pub fn redact_inline_tokens(input: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for word in input.split_whitespace() {
        if redact_next {
            out.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        if word.eq_ignore_ascii_case("bearer") {
            out.push(word.to_owned());
            redact_next = true;
            continue;
        }
        if looks_like_secret_text(word) {
            out.push("[REDACTED]".to_owned());
        } else {
            out.push(word.to_owned());
        }
    }
    out.join(" ")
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

fn truncate_preview(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeystrokeMode {
    HotkeysOnly,
    #[default]
    AllKeys,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeystrokeAnimation {
    None,
    Fade,
    Zoom,
    #[default]
    Float,
    Slide,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    #[default]
    SkydiveDart,
    CuaCyan,
    RippleOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeedbackAnchor {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    #[default]
    BottomRight,
    FollowCursor,
    Custom,
}

/// Full runtime input visualization configuration (12 independent toggles +
/// tunable parameters, zero hardcoded unchangeable visual constants).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputFeedbackConfig {
    // --- 12 independent feedback toggles ---
    pub pointer_cursor: bool,
    pub pointer_trail: bool,
    pub pointer_clicks: bool,
    pub pointer_drag: bool,
    pub pointer_scroll: bool,
    pub keystrokes: bool,
    pub text_input: bool,
    pub mask_sensitive_text: bool,
    pub wait_and_observe: bool,
    pub browser_steps: bool,
    pub annotations: bool,
    pub edge_glow: bool,

    // --- Tunable visual & timing parameters ---
    pub cursor_style: CursorStyle,
    pub cursor_size_px: u16,
    pub trail_lifetime_ms: u32,
    pub keystroke_mode: KeystrokeMode,
    pub keystroke_animation: KeystrokeAnimation,
    /// Hold time for keystroke/input bubbles in milliseconds (`1000..=6000`).
    pub hold_ms: u32,
    pub fade_ms: u32,
    pub max_visible_pills: u8,
    pub anchor: FeedbackAnchor,
    pub offset_x_px: i32,
    pub offset_y_px: i32,
    pub scale: f32,
    pub ink_speed_multiplier: f32,
    pub edge_glow_px: u16,
    pub refresh_mode: RefreshMode,
    /// Show feedback in place: no trails, and nothing slides, grows or springs.
    /// Fading out stays.
    pub reduced_motion: bool,
    /// Process / application names where keystroke & text bubbles stay muted.
    pub muted_apps: Vec<String>,
    /// Optional per-channel or per-scene overrides (`skydive`, `byok`, `ego`, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scene_overrides: BTreeMap<String, InputFeedbackOverrides>,
}

impl Default for InputFeedbackConfig {
    fn default() -> Self {
        Self {
            pointer_cursor: true,
            pointer_trail: true,
            pointer_clicks: true,
            pointer_drag: true,
            pointer_scroll: true,
            keystrokes: true,
            text_input: true,
            mask_sensitive_text: true,
            wait_and_observe: true,
            browser_steps: true,
            annotations: true,
            edge_glow: false,
            cursor_style: CursorStyle::SkydiveDart,
            cursor_size_px: 24,
            trail_lifetime_ms: 340,
            keystroke_mode: KeystrokeMode::AllKeys,
            keystroke_animation: KeystrokeAnimation::Float,
            hold_ms: 2_500,
            fade_ms: 350,
            max_visible_pills: 1,
            anchor: FeedbackAnchor::BottomCenter,
            offset_x_px: 24,
            offset_y_px: 24,
            scale: 1.0,
            ink_speed_multiplier: 1.0,
            edge_glow_px: 3,
            refresh_mode: RefreshMode::Auto,
            reduced_motion: false,
            muted_apps: vec![
                "1Password".to_owned(),
                "Bitwarden".to_owned(),
                "KeePassXC".to_owned(),
            ],
            scene_overrides: BTreeMap::new(),
        }
    }
}

impl InputFeedbackConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.refresh_mode.validate()?;
        if self.hold_ms != 0 && !(100..=60_000).contains(&self.hold_ms) {
            return Err("hold_ms must be 0 (auto) or between 100 and 60000".into());
        }
        if self.fade_ms != 0 && !(50..=10_000).contains(&self.fade_ms) {
            return Err("fade_ms must be 0 (auto) or between 50 and 10000".into());
        }
        if !(8..=128).contains(&self.cursor_size_px) {
            return Err("cursor_size_px must be between 8 and 128".into());
        }
        if self.trail_lifetime_ms != 0 && !(50..=10_000).contains(&self.trail_lifetime_ms) {
            return Err("trail_lifetime_ms must be 0 (auto) or between 50 and 10000".into());
        }
        if !(1..=32).contains(&self.max_visible_pills) {
            return Err("max_visible_pills must be between 1 and 32".into());
        }
        if !self.scale.is_finite() || !(0.5..=2.5).contains(&self.scale) {
            return Err("scale must be between 0.5 and 2.5".into());
        }
        if !self.ink_speed_multiplier.is_finite()
            || !(0.25..=8.0).contains(&self.ink_speed_multiplier)
        {
            return Err("ink_speed_multiplier must be between 0.25 and 8.0".into());
        }
        if !(0..=120).contains(&self.edge_glow_px) {
            return Err("edge_glow_px must be between 0 and 120".into());
        }
        for app in &self.muted_apps {
            if app.contains(['\0', '\r', '\n']) || looks_like_secret_text(app) {
                return Err("muted_apps contains invalid or secret-like entry".into());
            }
        }
        for (scene, patch) in &self.scene_overrides {
            if scene.trim().is_empty() {
                return Err("scene_overrides key must not be empty".into());
            }
            patch.validate()?;
        }
        Ok(())
    }

    /// Return whether an app name matches the sensitive mute list (case-insensitive,
    /// normalizing optional `.exe` / `.app` filename suffixes so Windows process names
    /// like `1Password.exe` match default entries like `1Password`).
    #[must_use]
    pub fn is_app_muted(&self, app_name: Option<&str>) -> bool {
        fn normalize_app_token(raw: &str) -> &str {
            let trimmed = raw.trim();
            let base = trimmed
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(trimmed);
            for suffix in [".exe", ".app"] {
                if base.len() > suffix.len() {
                    let split = base.len() - suffix.len();
                    if base.is_char_boundary(split) && base[split..].eq_ignore_ascii_case(suffix) {
                        return &base[..split];
                    }
                }
            }
            base
        }
        let Some(name) = app_name.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let norm_name = normalize_app_token(name);
        self.muted_apps.iter().any(|muted| {
            muted.eq_ignore_ascii_case(name)
                || normalize_app_token(muted).eq_ignore_ascii_case(norm_name)
        })
    }

    /// Apply a partial override patch onto a cloned config.
    #[must_use]
    pub fn apply_overrides(&self, patch: &InputFeedbackOverrides) -> Self {
        let mut out = self.clone();
        if let Some(v) = patch.pointer_cursor {
            out.pointer_cursor = v;
        }
        if let Some(v) = patch.pointer_trail {
            out.pointer_trail = v;
        }
        if let Some(v) = patch.pointer_clicks {
            out.pointer_clicks = v;
        }
        if let Some(v) = patch.pointer_drag {
            out.pointer_drag = v;
        }
        if let Some(v) = patch.pointer_scroll {
            out.pointer_scroll = v;
        }
        if let Some(v) = patch.keystrokes {
            out.keystrokes = v;
        }
        if let Some(v) = patch.text_input {
            out.text_input = v;
        }
        if let Some(v) = patch.mask_sensitive_text {
            out.mask_sensitive_text = v;
        }
        if let Some(v) = patch.wait_and_observe {
            out.wait_and_observe = v;
        }
        if let Some(v) = patch.browser_steps {
            out.browser_steps = v;
        }
        if let Some(v) = patch.annotations {
            out.annotations = v;
        }
        if let Some(v) = patch.edge_glow {
            out.edge_glow = v;
        }
        if let Some(v) = patch.cursor_style {
            out.cursor_style = v;
        }
        if let Some(v) = patch.cursor_size_px {
            out.cursor_size_px = v;
        }
        if let Some(v) = patch.trail_lifetime_ms {
            out.trail_lifetime_ms = v;
        }
        if let Some(v) = patch.keystroke_mode {
            out.keystroke_mode = v;
        }
        if let Some(v) = patch.keystroke_animation {
            out.keystroke_animation = v;
        }
        if let Some(v) = patch.hold_ms {
            out.hold_ms = v;
        }
        if let Some(v) = patch.fade_ms {
            out.fade_ms = v;
        }
        if let Some(v) = patch.max_visible_pills {
            out.max_visible_pills = v;
        }
        if let Some(v) = patch.anchor {
            out.anchor = v;
        }
        if let Some(v) = patch.offset_x_px {
            out.offset_x_px = v;
        }
        if let Some(v) = patch.offset_y_px {
            out.offset_y_px = v;
        }
        if let Some(v) = patch.scale {
            out.scale = v;
        }
        if let Some(v) = patch.ink_speed_multiplier {
            out.ink_speed_multiplier = v;
        }
        if let Some(v) = patch.edge_glow_px {
            out.edge_glow_px = v;
        }
        if let Some(v) = patch.refresh_mode {
            out.refresh_mode = v;
        }
        if let Some(ref v) = patch.muted_apps {
            out.muted_apps = v.clone();
        }
        out
    }
}

/// Partial `Option<T>` override layer for [`InputFeedbackConfig`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputFeedbackOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer_cursor: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer_trail: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer_clicks: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer_drag: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer_scroll: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keystrokes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_input: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask_sensitive_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_and_observe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_steps: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_glow: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_style: Option<CursorStyle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_size_px: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trail_lifetime_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keystroke_mode: Option<KeystrokeMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keystroke_animation: Option<KeystrokeAnimation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fade_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_visible_pills: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<FeedbackAnchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_x_px: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_y_px: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ink_speed_multiplier: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_glow_px: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_mode: Option<RefreshMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_apps: Option<Vec<String>>,
}

impl InputFeedbackOverrides {
    pub fn validate(&self) -> Result<(), String> {
        InputFeedbackConfig::default()
            .apply_overrides(self)
            .validate()
    }
}

/// 4-layer configuration resolver (`Default -> Global -> Channel/Scene -> Per-Request`).
///
/// Media resolution delegates directly to [`crate::settings::ConfigResolver::resolve_media_transform`]
/// so the workspace maintains one canonical resolver implementation.
pub struct LayeredConfigResolver;

impl LayeredConfigResolver {
    /// Resolve [`InputFeedbackConfig`] across Defaults -> Global -> named scene -> per-request patch.
    #[must_use]
    pub fn resolve_feedback(
        global: &InputFeedbackConfig,
        scene: Option<&str>,
        request: Option<&InputFeedbackOverrides>,
    ) -> ResolvedConfig<InputFeedbackConfig> {
        let defaults = InputFeedbackConfig::default();
        let mut provenance = BTreeMap::new();
        let mut mark = |key: &str, changed: bool, layer: ConfigLayer| {
            if changed {
                provenance.insert(key.to_owned(), layer);
            } else {
                provenance.entry(key.to_owned()).or_insert(ConfigLayer::Default);
            }
        };

        mark("hold_ms", global.hold_ms != defaults.hold_ms, ConfigLayer::Global);
        mark("fade_ms", global.fade_ms != defaults.fade_ms, ConfigLayer::Global);
        mark("scale", (global.scale - defaults.scale).abs() > f32::EPSILON, ConfigLayer::Global);
        mark("cursor_size_px", global.cursor_size_px != defaults.cursor_size_px, ConfigLayer::Global);
        mark("trail_lifetime_ms", global.trail_lifetime_ms != defaults.trail_lifetime_ms, ConfigLayer::Global);
        mark("ink_speed_multiplier", (global.ink_speed_multiplier - defaults.ink_speed_multiplier).abs() > f32::EPSILON, ConfigLayer::Global);
        mark("edge_glow_px", global.edge_glow_px != defaults.edge_glow_px, ConfigLayer::Global);
        mark("refresh_mode", global.refresh_mode != defaults.refresh_mode, ConfigLayer::Global);
        mark("reduced_motion", global.reduced_motion != defaults.reduced_motion, ConfigLayer::Global);
        mark("anchor", global.anchor != defaults.anchor, ConfigLayer::Global);
        mark("keystroke_mode", global.keystroke_mode != defaults.keystroke_mode, ConfigLayer::Global);
        mark("keystroke_animation", global.keystroke_animation != defaults.keystroke_animation, ConfigLayer::Global);

        let mut effective = global.clone();
        if let Some(scene_patch) = scene.and_then(|name| global.scene_overrides.get(name)) {
            effective = effective.apply_overrides(scene_patch);
            Self::record_feedback_patch(&mut provenance, scene_patch, ConfigLayer::Channel);
        }
        if let Some(req_patch) = request {
            effective = effective.apply_overrides(req_patch);
            Self::record_feedback_patch(&mut provenance, req_patch, ConfigLayer::Request);
        }
        ResolvedConfig {
            effective,
            provenance,
        }
    }

    fn record_feedback_patch(
        provenance: &mut BTreeMap<String, ConfigLayer>,
        patch: &InputFeedbackOverrides,
        layer: ConfigLayer,
    ) {
        if patch.hold_ms.is_some() {
            provenance.insert("hold_ms".into(), layer);
        }
        if patch.fade_ms.is_some() {
            provenance.insert("fade_ms".into(), layer);
        }
        if patch.scale.is_some() {
            provenance.insert("scale".into(), layer);
        }
        if patch.cursor_size_px.is_some() {
            provenance.insert("cursor_size_px".into(), layer);
        }
        if patch.trail_lifetime_ms.is_some() {
            provenance.insert("trail_lifetime_ms".into(), layer);
        }
        if patch.ink_speed_multiplier.is_some() {
            provenance.insert("ink_speed_multiplier".into(), layer);
        }
        if patch.edge_glow_px.is_some() {
            provenance.insert("edge_glow_px".into(), layer);
        }
        if patch.refresh_mode.is_some() {
            provenance.insert("refresh_mode".into(), layer);
        }
        if patch.anchor.is_some() {
            provenance.insert("anchor".into(), layer);
        }
        if patch.keystroke_mode.is_some() {
            provenance.insert("keystroke_mode".into(), layer);
        }
        if patch.keystroke_animation.is_some() {
            provenance.insert("keystroke_animation".into(), layer);
        }
    }

    /// Resolve [`MediaTransformConfig`] across Defaults -> Global -> named channel -> per-request patch.
    #[must_use]
    pub fn resolve_media(
        global: &MediaTransformConfig,
        channel: Option<&str>,
        request: Option<&MediaTransformOverrides>,
    ) -> ResolvedConfig<MediaTransformConfig> {
        crate::settings::ConfigResolver::resolve_media_transform(global, channel, request)
    }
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
    fn layered_feedback_resolver_merges_all_four_layers_with_provenance() {
        let mut global = InputFeedbackConfig::default();
        global.hold_ms = 3_200;
        global.scene_overrides.insert(
            "skydive".into(),
            InputFeedbackOverrides {
                hold_ms: Some(4_000),
                refresh_mode: Some(RefreshMode::Fixed { hz: 90 }),
                ..Default::default()
            },
        );
        let req = InputFeedbackOverrides {
            hold_ms: Some(1_500),
            scale: Some(1.25),
            ..Default::default()
        };

        let resolved = LayeredConfigResolver::resolve_feedback(&global, Some("skydive"), Some(&req));
        assert_eq!(resolved.effective.hold_ms, 1_500);
        assert_eq!(resolved.effective.refresh_mode, RefreshMode::Fixed { hz: 90 });
        assert!((resolved.effective.scale - 1.25).abs() < f32::EPSILON);
        assert_eq!(resolved.provenance.get("hold_ms"), Some(&ConfigLayer::Request));
        assert_eq!(resolved.provenance.get("refresh_mode"), Some(&ConfigLayer::Channel));
        assert_eq!(resolved.provenance.get("fade_ms"), Some(&ConfigLayer::Default));
    }

    #[test]
    fn layered_media_resolver_merges_and_clears_optional_bounds() {
        let mut global = MediaTransformConfig::default();
        global.max_edge_px = 1600;
        global.max_width = Some(1440);
        global.channel_overrides.insert(
            "ego".into(),
            MediaTransformOverrides {
                max_width: Some(None), // Explicitly clear back to auto
                jpeg_quality: Some(90),
                target_fps: Some(Some(30)),
                ..Default::default()
            },
        );
        let req = MediaTransformOverrides {
            jpeg_quality: Some(75),
            ..Default::default()
        };

        let resolved = LayeredConfigResolver::resolve_media(&global, Some("ego"), Some(&req));
        assert_eq!(resolved.effective.max_edge_px, 1600);
        assert_eq!(resolved.effective.max_width, None);
        assert_eq!(resolved.effective.jpeg_quality, 75);
        assert_eq!(resolved.effective.target_fps, Some(30));
        assert_eq!(resolved.provenance.get("max_edge_px"), Some(&ConfigLayer::Global));
        assert_eq!(resolved.provenance.get("max_width"), Some(&ConfigLayer::Channel));
        assert_eq!(resolved.provenance.get("jpeg_quality"), Some(&ConfigLayer::Request));
    }

    #[test]
    fn runtime_event_sanitizes_passwords_tokens_and_browser_queries() {
        let ev = RuntimeEvent {
            seq: 1,
            ts_ms: 100,
            session_id: "sess_1".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::Text {
                preview: Some("sk-secret-key-1234567890".into()),
                char_count: 24,
                masked: false,
                anchor_norm: None,
                app_name: None,
            },
        }
        .sanitized(true);
        assert_eq!(
            ev.payload,
            RuntimeEventPayload::Text {
                preview: None,
                char_count: 24,
                masked: true,
                anchor_norm: None,
                app_name: None,
            }
        );

        let browser_ev = RuntimeEvent {
            seq: 2,
            ts_ms: 101,
            session_id: "sess_1".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::BrowserStep {
                op: "goto".into(),
                summary: "Navigate https://example.com/auth?token=abc123&code=999".into(),
            },
        }
        .sanitized(true);
        match browser_ev.payload {
            RuntimeEventPayload::BrowserStep { summary, .. } => {
                assert!(!summary.contains("abc123"));
                assert!(!summary.contains("token="));
                assert!(summary.contains("https://example.com/auth"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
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
    fn reduced_motion_is_off_unless_the_stored_settings_say_so() {
        let old: InputFeedbackConfig = serde_json::from_str(r#"{"pointer_trail": true}"#).unwrap();
        assert!(!old.reduced_motion);
        let mut chosen = old;
        chosen.reduced_motion = true;
        let stored = serde_json::to_string(&chosen).unwrap();
        assert_eq!(serde_json::from_str::<InputFeedbackConfig>(&stored).unwrap(), chosen);
    }

    #[test]
    fn refresh_mode_defaults_to_auto_and_validates_bounds() {
        assert_eq!(InputFeedbackConfig::default().refresh_mode, RefreshMode::Auto);
        assert!(RefreshMode::Fixed { hz: 60 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 0 }.validate().is_ok(), "0 means auto");
        assert!(RefreshMode::Fixed { hz: 1 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 1000 }.validate().is_ok());
        assert!(RefreshMode::Fixed { hz: 1001 }.validate().is_err());
    }

    #[test]
    fn mask_secret_last4_never_exposes_short_or_full_secrets() {
        assert_eq!(mask_secret_last4("sk-1234567890abcd7B2q"), "...7B2q");
        assert_eq!(mask_secret_last4("short"), "••••");
    }

    #[test]
    fn r2_h01_is_app_muted_handles_cjk_entries_and_exe_app_suffixes_without_panic() {
        let mut cfg = InputFeedbackConfig::default();
        cfg.muted_apps.push("微信".into());
        assert!(cfg.validate().is_ok());
        // Querying an unmatched ASCII app while "微信" (6 UTF-8 bytes) is in muted_apps must NEVER panic!
        assert!(!cfg.is_app_muted(Some("notepad.exe")));
        assert!(cfg.is_app_muted(Some("微信")));
        assert!(cfg.is_app_muted(Some("微信.exe")));
        assert!(cfg.is_app_muted(Some(r"C:\Program Files\WeChat\微信.EXE")));
        assert!(cfg.is_app_muted(Some("1password.ExE")));
        assert!(cfg.is_app_muted(Some("1PASSWORD.aPp")));
        assert!(cfg.is_app_muted(Some("C:/dir/1password.EXE")));
    }
}
