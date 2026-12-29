//! Coexistence policy evaluation for physical human input and monitor health.
//!
//! Single source of truth shared by both Form A (model-free execution service)
//! and Form B (full BYOK Owner). Defaults to `operation_mode = preferred` and
//! `auto_yield = false`: ordinary mouse motion, clicks, scroll, typing, and
//! physical monitor failures never pause, revoke authority, or block execution.
//! Explicit stop gestures (`Alt+T`, double-Escape) always stop immediately.

use std::{sync::Arc, time::Duration};

use cua_contract::{CoexistencePolicy, SessionState};
use serde::{Deserialize, Serialize};

use crate::desktop::{HotkeyClaims, InputEvent, InputKind, InputSource};

/// Physical double-Escape window preserved from DeskDive.
pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(350);

/// Frozen physical key names recognized by [`PhysicalInputTracker`] across platform
/// input monitors (e.g., Win32 WH_KEYBOARD_LL in `WU-1.1`, Quartz EventTap, X11/Wayland)
/// without capturing arbitrary user typing.
pub const PHYSICAL_KEY_ALT: &str = "Alt";
pub const PHYSICAL_KEY_CTRL: &str = "Ctrl";
pub const PHYSICAL_KEY_SHIFT: &str = "Shift";
pub const PHYSICAL_KEY_META: &str = "Meta";
pub const PHYSICAL_KEY_T: &str = "T";
pub const PHYSICAL_KEY_ALT_T: &str = "Alt+T";
pub const PHYSICAL_KEY_ESCAPE: &str = "Escape";
/// Explicit emergency-stop shortcut matching `ui.hotkeys.estop` default.
pub const PHYSICAL_KEY_ESTOP: &str = "Ctrl+Alt+Shift+Backspace";

/// Normalize a user-configured or hardware-reported shortcut chord into canonical
/// lowercase `ctrl+alt+shift+meta+<key>` order so rebindings match regardless of
/// modifier order or alias (`Control`, `Esc`, `Return`, `Win`, etc.).
#[must_use]
pub fn normalize_hotkey_chord(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut primary: Option<String> = None;

    // Split chord tokens while preserving a literal `+` primary key in forms like
    // `"Ctrl++"`, `"Ctrl+Shift++"`, or standalone `"+"`.
    let mut raw_tokens: Vec<&str> = Vec::new();
    let mut rest = trimmed;
    loop {
        if rest == "+" {
            raw_tokens.push("+");
            break;
        }
        if let Some(pos) = rest.find('+') {
            let head = rest[..pos].trim();
            if !head.is_empty() {
                raw_tokens.push(head);
            }
            let tail = rest[pos + 1..].trim_start();
            if tail.is_empty() {
                break;
            }
            if tail == "+" {
                raw_tokens.push("+");
                break;
            }
            rest = tail;
        } else {
            let tail = rest.trim();
            if !tail.is_empty() {
                raw_tokens.push(tail);
            }
            break;
        }
    }

    for token in raw_tokens {
        let part = token.trim().to_ascii_lowercase();
        if part.is_empty() {
            continue;
        }
        match part.as_str() {
            "ctrl" | "control" | "control_l" | "control_r" | "lctrl" | "rctrl" | "lcontrol"
            | "rcontrol" => ctrl = true,
            "alt" | "menu" | "alt_l" | "alt_r" | "lmenu" | "rmenu" | "option" | "opt" => {
                alt = true
            }
            "shift" | "shift_l" | "shift_r" | "lshift" | "rshift" => shift = true,
            "meta" | "win" | "super" | "cmd" | "command" | "lwin" | "rwin" => meta = true,
            other => {
                let canonical = match other {
                    "esc" => "escape",
                    "return" => "enter",
                    "bksp" | "back" => "backspace",
                    "del" => "delete",
                    "ins" => "insert",
                    "spacebar" => "space",
                    "pgup" | "prior" => "pageup",
                    "pgdn" | "next" => "pagedown",
                    "prtsc" | "prtscr" | "snapshot" => "printscreen",
                    "arrowleft" => "left",
                    "arrowright" => "right",
                    "arrowup" => "up",
                    "arrowdown" => "down",
                    // US-QWERTY Shift symbol aliases -> physical base key reported by OS hooks
                    // (e.g. web KeyboardEvent.key reports "!" for Ctrl+Shift+1, "?" for Ctrl+Shift+/).
                    "!" => "1",
                    "@" => "2",
                    "#" => "3",
                    "$" => "4",
                    "%" => "5",
                    "^" => "6",
                    "&" => "7",
                    "*" => "8",
                    "(" => "9",
                    ")" => "0",
                    "_" | "minus" => "-",
                    "+" | "equal" | "equals" | "plus" => "=",
                    "~" | "backquote" | "grave" => "`",
                    "{" | "bracketleft" => "[",
                    "}" | "bracketright" => "]",
                    "|" | "backslash" => "\\",
                    ":" | "semicolon" => ";",
                    "\"" | "quote" => "'",
                    "<" | "comma" => ",",
                    ">" | "period" => ".",
                    "?" | "slash" | "divide" | "numpaddivide" => "/",
                    "digit0" | "numpad0" => "0",
                    "digit1" | "numpad1" => "1",
                    "digit2" | "numpad2" => "2",
                    "digit3" | "numpad3" => "3",
                    "digit4" | "numpad4" => "4",
                    "digit5" | "numpad5" => "5",
                    "digit6" | "numpad6" => "6",
                    "digit7" | "numpad7" => "7",
                    "digit8" | "numpad8" => "8",
                    "digit9" | "numpad9" => "9",
                    "keya" => "a",
                    "keyb" => "b",
                    "keyc" => "c",
                    "keyd" => "d",
                    "keye" => "e",
                    "keyf" => "f",
                    "keyg" => "g",
                    "keyh" => "h",
                    "keyi" => "i",
                    "keyj" => "j",
                    "keyk" => "k",
                    "keyl" => "l",
                    "keym" => "m",
                    "keyn" => "n",
                    "keyo" => "o",
                    "keyp" => "p",
                    "keyq" => "q",
                    "keyr" => "r",
                    "keys" => "s",
                    "keyt" => "t",
                    "keyu" => "u",
                    "keyv" => "v",
                    "keyw" => "w",
                    "keyx" => "x",
                    "keyy" => "y",
                    "keyz" => "z",
                    key => key,
                };
                primary = Some(canonical.to_owned());
            }
        }
    }

    let primary = primary?;
    let mut out = Vec::with_capacity(5);
    if ctrl {
        out.push("ctrl");
    }
    if alt {
        out.push("alt");
    }
    if shift {
        out.push("shift");
    }
    if meta {
        out.push("meta");
    }
    out.push(&primary);
    Some(out.join("+"))
}

/// Format a normalized physical chord into canonical display casing
/// (e.g. `"ctrl+shift+!"` -> `"Ctrl+Shift+1"`, `"ctrl+slash"` -> `"Ctrl+/"`).
#[must_use]
pub fn canonical_hotkey_display(raw: &str) -> Option<String> {
    let normalized = normalize_hotkey_chord(raw)?;
    let parts: Vec<String> = normalized
        .split('+')
        .map(|part| match part {
            "ctrl" => "Ctrl".to_owned(),
            "alt" => "Alt".to_owned(),
            "shift" => "Shift".to_owned(),
            "meta" => "Meta".to_owned(),
            "space" => "Space".to_owned(),
            "enter" => "Enter".to_owned(),
            "escape" => "Escape".to_owned(),
            "backspace" => "Backspace".to_owned(),
            "tab" => "Tab".to_owned(),
            "delete" => "Delete".to_owned(),
            "insert" => "Insert".to_owned(),
            "home" => "Home".to_owned(),
            "end" => "End".to_owned(),
            "pageup" => "PageUp".to_owned(),
            "pagedown" => "PageDown".to_owned(),
            "printscreen" => "PrintScreen".to_owned(),
            "pause" => "Pause".to_owned(),
            "scrolllock" => "ScrollLock".to_owned(),
            "left" => "Left".to_owned(),
            "right" => "Right".to_owned(),
            "up" => "Up".to_owned(),
            "down" => "Down".to_owned(),
            other if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) => {
                other.to_ascii_uppercase()
            }
            other if other.len() == 1 && other.chars().all(|c| c.is_ascii_alphabetic()) => {
                other.to_ascii_uppercase()
            }
            other => other.to_owned(),
        })
        .collect();
    Some(parts.join("+"))
}

/// Global desktop hotkey events recognized from physical OS keyboard hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyEvent {
    Summon,
    Takeover,
    PttPressed,
    PttReleased,
    Estop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedChord {
    normalized: String,
    primary: String,
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
}

impl ParsedChord {
    fn parse(raw: &str) -> Option<Self> {
        let normalized = normalize_hotkey_chord(raw)?;
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut primary = String::new();
        for part in normalized.split('+') {
            match part {
                "ctrl" => ctrl = true,
                "alt" => alt = true,
                "shift" => shift = true,
                "meta" => meta = true,
                other => primary = other.to_owned(),
            }
        }
        if primary.is_empty() {
            return None;
        }
        Some(Self {
            normalized,
            primary,
            ctrl,
            alt,
            shift,
            meta,
        })
    }
}

/// Pointer travel pauses longer than this start a new displacement sum.
const TRAVEL_REST: Duration = Duration::from_millis(400);

/// Net pointer displacement since the pointer last rested. High-rate mice split
/// one deliberate movement into samples of a pixel or less, so no single sample
/// can stand for how far the pointer went.
#[derive(Clone, Debug)]
struct Travel {
    dx: f64,
    dy: f64,
    last: InputEvent,
}

/// Decision produced for a single desktop input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalInputAction {
    /// Leave the active execution grant and session state untouched.
    Ignore,
    /// Soft yield to human control (only emitted when `auto_yield == true`).
    Pause,
    /// Explicit emergency stop (explicit E-stop hotkey, or double-Escape when enabled):
    /// revoke, bump epoch, release held inputs.
    Stop,
    /// Exclusive physical review confirmation (`Ctrl+Enter` during `Reviewing`).
    ConfirmReview,
}

/// Stateful tracker for explicit emergency-stop, review, and global desktop hotkey chords.
#[derive(Debug)]
pub struct PhysicalInputTracker {
    claims: Arc<HotkeyClaims>,
    last_escape: Option<InputEvent>,
    double_escape_window: Duration,
    estop_chord: Option<String>,
    summon_chord: Option<ParsedChord>,
    takeover_chord: Option<ParsedChord>,
    ptt_chord: Option<ParsedChord>,
    ptt_currently_held: bool,
    held_ctrl: bool,
    held_alt: bool,
    held_shift: bool,
    held_meta: bool,
    review_ctrl: bool,
    travel: Option<Travel>,
}

impl Default for PhysicalInputTracker {
    fn default() -> Self {
        Self::with_estop_config(Some(PHYSICAL_KEY_ESTOP), DOUBLE_ESCAPE_WINDOW)
    }
}

impl PhysicalInputTracker {
    /// Create a tracker with double-Escape E-stop explicitly enabled or disabled.
    pub fn with_double_escape_estop(enabled: bool) -> Self {
        Self::with_double_escape_window(if enabled {
            DOUBLE_ESCAPE_WINDOW
        } else {
            Duration::ZERO
        })
    }

    /// Create a tracker with an explicit double-Escape window (`Duration::ZERO` disables it).
    pub fn with_double_escape_window(window: Duration) -> Self {
        Self::with_estop_config(Some(PHYSICAL_KEY_ESTOP), window)
    }

    /// Create a tracker configured with an explicit E-stop hotkey binding and double-Escape window.
    pub fn with_estop_config(estop_hotkey: Option<&str>, double_escape_window: Duration) -> Self {
        let tracker = Self {
            claims: Arc::default(),
            last_escape: None,
            double_escape_window,
            estop_chord: estop_hotkey.and_then(normalize_hotkey_chord),
            summon_chord: None,
            takeover_chord: None,
            ptt_chord: None,
            ptt_currently_held: false,
            held_ctrl: false,
            held_alt: false,
            held_shift: false,
            held_meta: false,
            review_ctrl: false,
            travel: None,
        };
        tracker.publish_claims();
        tracker
    }

    /// The bound hotkeys, for the listener that feeds this tracker. Follows
    /// every later change of the bindings.
    #[must_use]
    pub fn claims(&self) -> Arc<HotkeyClaims> {
        self.claims.clone()
    }

    fn publish_claims(&self) {
        self.claims.replace([
            self.estop_hotkey(),
            self.summon_hotkey(),
            self.takeover_hotkey(),
            self.ptt_hotkey(),
        ]);
    }

    /// Forget everything learned from the event stream after a gap in it, and
    /// keep the configured bindings. Releases missed during the gap would
    /// otherwise leave modifiers or push-to-talk held.
    pub fn reset_after_gap(&mut self) -> Option<GlobalHotkeyEvent> {
        self.last_escape = None;
        self.held_ctrl = false;
        self.held_alt = false;
        self.held_shift = false;
        self.held_meta = false;
        self.review_ctrl = false;
        self.travel = None;
        std::mem::take(&mut self.ptt_currently_held).then_some(GlobalHotkeyEvent::PttReleased)
    }

    /// Configure all four global physical desktop hotkeys (`summon`, `takeover`, `ptt`, `estop`)
    /// and the double-Escape window simultaneously.
    pub fn set_hotkeys_config(
        &mut self,
        summon: Option<&str>,
        takeover: Option<&str>,
        ptt: Option<&str>,
        estop: Option<&str>,
        double_escape_window: Duration,
    ) {
        let next_ptt = ptt.and_then(ParsedChord::parse);
        let ptt_changed = self.ptt_chord.as_ref().map(|c| c.normalized.as_str())
            != next_ptt.as_ref().map(|c| c.normalized.as_str());
        self.summon_chord = summon.and_then(ParsedChord::parse);
        self.takeover_chord = takeover.and_then(ParsedChord::parse);
        self.ptt_chord = next_ptt;
        if ptt_changed {
            self.ptt_currently_held = false;
        }
        self.set_estop_config(estop, double_escape_window);
    }

    #[must_use]
    pub fn summon_hotkey(&self) -> Option<&str> {
        self.summon_chord.as_ref().map(|c| c.normalized.as_str())
    }

    #[must_use]
    pub fn takeover_hotkey(&self) -> Option<&str> {
        self.takeover_chord.as_ref().map(|c| c.normalized.as_str())
    }

    #[must_use]
    pub fn ptt_hotkey(&self) -> Option<&str> {
        self.ptt_chord.as_ref().map(|c| c.normalized.as_str())
    }

    #[must_use]
    pub fn is_ptt_held(&self) -> bool {
        self.ptt_currently_held
    }

    pub fn set_estop_hotkey(&mut self, hotkey: Option<&str>) {
        self.estop_chord = hotkey.and_then(normalize_hotkey_chord);
        self.publish_claims();
    }

    pub fn set_estop_config(
        &mut self,
        hotkey: Option<&str>,
        double_escape_window: Duration,
    ) {
        self.estop_chord = hotkey.and_then(normalize_hotkey_chord);
        self.publish_claims();
        self.double_escape_window = double_escape_window;
        if double_escape_window.is_zero() {
            self.last_escape = None;
        }
        self.held_ctrl = false;
        self.held_alt = false;
        self.held_shift = false;
        self.held_meta = false;
    }

    #[must_use]
    pub fn estop_hotkey(&self) -> Option<&str> {
        self.estop_chord.as_deref()
    }

    pub fn set_double_escape_estop(&mut self, enabled: bool) {
        self.double_escape_window = if enabled {
            DOUBLE_ESCAPE_WINDOW
        } else {
            Duration::ZERO
        };
        if !enabled {
            self.last_escape = None;
        }
    }

    pub fn double_escape_estop_enabled(&self) -> bool {
        !self.double_escape_window.is_zero()
    }

    pub fn reset_review_ctrl(&mut self) {
        self.review_ctrl = false;
    }

    pub fn set_review_ctrl(&mut self, held: bool) {
        self.review_ctrl = held;
    }

    fn matches_chord(&self, raw_key: &str, target: &str) -> bool {
        let lower = raw_key.trim().to_ascii_lowercase();
        if normalize_hotkey_chord(&lower).as_deref() == Some(target) {
            return true;
        }
        // Also support platforms/tests that emit modifier key-downs followed by the bare key name.
        if !lower.contains('+')
            && (self.held_ctrl || self.held_alt || self.held_shift || self.held_meta)
        {
            let mut parts: Vec<&str> = Vec::with_capacity(5);
            if self.held_ctrl {
                parts.push("ctrl");
            }
            if self.held_alt {
                parts.push("alt");
            }
            if self.held_shift {
                parts.push("shift");
            }
            if self.held_meta {
                parts.push("meta");
            }
            parts.push(&lower);
            if normalize_hotkey_chord(&parts.join("+")).as_deref() == Some(target) {
                return true;
            }
        }
        false
    }

    fn matches_configured_estop(&self, raw_key: &str) -> bool {
        let lower = raw_key.trim().to_ascii_lowercase();
        if lower == "estop" {
            return true;
        }
        let Some(target) = self.estop_chord.as_deref() else {
            return false;
        };
        self.matches_chord(&lower, target)
    }

    /// Evaluates configured non-estop global hotkeys (`summon`, `takeover`, `ptt` press/release)
    /// for one physical keyboard event. Must be called AFTER modifier state has been updated
    /// (or paired with [`Self::evaluate_with_hotkeys`]).
    pub fn evaluate_global_hotkey(&mut self, event: &InputEvent) -> Option<GlobalHotkeyEvent> {
        if event.source == InputSource::Synthetic {
            return None;
        }
        let InputKind::Key { key, pressed } = &event.kind else {
            return None;
        };
        let lower = key.trim().to_ascii_lowercase();

        // Check PTT release first — releasing EITHER the primary key OR any required modifier
        // releases PTT deterministically so PTT never gets stuck held.
        if !*pressed && self.ptt_currently_held {
            if let Some(ptt) = &self.ptt_chord {
                let modifier_released = match lower.as_str() {
                    "ctrl" | "control" | "control_l" | "control_r" | "lctrl" | "rctrl" => ptt.ctrl,
                    "alt" | "alt_l" | "alt_r" | "menu" | "lmenu" | "rmenu" => ptt.alt,
                    "shift" | "shift_l" | "shift_r" | "lshift" | "rshift" => ptt.shift,
                    "meta" | "win" | "super" | "cmd" | "command" | "lwin" | "rwin" => ptt.meta,
                    _ => false,
                };
                let primary_released = ParsedChord::parse(&lower)
                    .is_some_and(|parsed| parsed.primary == ptt.primary)
                    || self.matches_chord(&lower, &ptt.normalized);
                if modifier_released || primary_released {
                    self.ptt_currently_held = false;
                    return Some(GlobalHotkeyEvent::PttReleased);
                }
            }
            return None;
        }

        if !*pressed {
            return None;
        }

        // Ignore bare modifier presses unless they are themselves a chord (already false here).
        if matches!(
            lower.as_str(),
            "ctrl"
                | "control"
                | "control_l"
                | "control_r"
                | "lctrl"
                | "rctrl"
                | "alt"
                | "alt_l"
                | "alt_r"
                | "menu"
                | "lmenu"
                | "rmenu"
                | "shift"
                | "shift_l"
                | "shift_r"
                | "lshift"
                | "rshift"
                | "meta"
                | "win"
                | "super"
                | "cmd"
                | "command"
                | "lwin"
                | "rwin"
        ) {
            return None;
        }

        if let Some(ptt) = &self.ptt_chord
            && self.matches_chord(&lower, &ptt.normalized)
        {
            if !self.ptt_currently_held {
                self.ptt_currently_held = true;
                return Some(GlobalHotkeyEvent::PttPressed);
            }
            return None;
        }
        if let Some(takeover) = &self.takeover_chord
            && self.matches_chord(&lower, &takeover.normalized)
        {
            return Some(GlobalHotkeyEvent::Takeover);
        }
        if let Some(summon) = &self.summon_chord
            && self.matches_chord(&lower, &summon.normalized)
        {
            return Some(GlobalHotkeyEvent::Summon);
        }
        None
    }

    /// Combined evaluation returning both coexistence action and any triggered global hotkey.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_with_hotkeys(
        &mut self,
        policy: &CoexistencePolicy,
        deadband_px_override: Option<f64>,
        event: &InputEvent,
        state: SessionState,
        running: bool,
        job_idle: bool,
        has_active_trusted_overlay: bool,
    ) -> (PhysicalInputAction, Option<GlobalHotkeyEvent>) {
        let action = self.evaluate_with_deadband(
            policy,
            deadband_px_override,
            event,
            state,
            running,
            job_idle,
            has_active_trusted_overlay,
        );
        if action == PhysicalInputAction::Stop {
            if self.ptt_currently_held {
                self.ptt_currently_held = false;
            }
            return (action, Some(GlobalHotkeyEvent::Estop));
        }
        let hotkey = self.evaluate_global_hotkey(event);
        (action, hotkey)
    }

    /// Evaluates one input event under `policy` and current session context.
    pub fn evaluate(
        &mut self,
        policy: &CoexistencePolicy,
        event: &InputEvent,
        state: SessionState,
        running: bool,
        job_idle: bool,
        has_active_trusted_overlay: bool,
    ) -> PhysicalInputAction {
        self.evaluate_with_deadband(
            policy,
            None,
            event,
            state,
            running,
            job_idle,
            has_active_trusted_overlay,
        )
    }

    /// Evaluates one input event with an optional floating-point `deadband_px`
    /// override (honored when finite and non-negative; falls back to `policy.deadband_px`).
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_with_deadband(
        &mut self,
        policy: &CoexistencePolicy,
        deadband_px_override: Option<f64>,
        event: &InputEvent,
        state: SessionState,
        running: bool,
        job_idle: bool,
        has_active_trusted_overlay: bool,
    ) -> PhysicalInputAction {
        if event.source == InputSource::Synthetic {
            return PhysicalInputAction::Ignore;
        }

        match &event.kind {
            InputKind::Key { key, pressed } => {
                let lower = key.to_ascii_lowercase();
                // Track physical modifier press/release without triggering Pause/Stop on bare modifiers.
                match lower.as_str() {
                    "ctrl" | "control" | "control_l" | "control_r" | "lctrl" | "rctrl" => {
                        self.held_ctrl = *pressed;
                        if state == SessionState::Reviewing {
                            self.review_ctrl = *pressed && job_idle;
                        }
                        return PhysicalInputAction::Ignore;
                    }
                    "alt" | "alt_l" | "alt_r" | "menu" | "lmenu" | "rmenu" => {
                        self.held_alt = *pressed;
                        return PhysicalInputAction::Ignore;
                    }
                    "shift" | "shift_l" | "shift_r" | "lshift" | "rshift" => {
                        self.held_shift = *pressed;
                        return PhysicalInputAction::Ignore;
                    }
                    "meta" | "win" | "super" | "cmd" | "command" | "lwin" | "rwin" => {
                        self.held_meta = *pressed;
                        return PhysicalInputAction::Ignore;
                    }
                    _ => {}
                }

                // Only explicit configured emergency-stop chords trigger unconditional Stop.
                // Works even when `auto_yield == false`.
                if *pressed && self.matches_configured_estop(&lower) {
                    self.last_escape = None;
                    return PhysicalInputAction::Stop;
                }

                // Double-Escape triggers Stop ONLY when `double_escape_estop` is enabled.
                if *pressed && (lower == "escape" || lower == "esc") {
                    if !self.double_escape_window.is_zero() {
                        if self
                            .last_escape
                            .as_ref()
                            .and_then(|last| event.interval_since(last))
                            .is_some_and(|gap| gap <= self.double_escape_window)
                        {
                            self.last_escape = None;
                            return PhysicalInputAction::Stop;
                        }
                        self.last_escape = Some(event.clone());
                    } else {
                        self.last_escape = None;
                    }
                    if policy.auto_yield && !matches!(state, SessionState::Paused | SessionState::Terminated) {
                        return PhysicalInputAction::Pause;
                    }
                    return PhysicalInputAction::Ignore;
                }

                // Physical review confirmation shortcut (`Ctrl+Enter`) always works during Reviewing.
                if state == SessionState::Reviewing {
                    match lower.as_str() {
                        "enter" | "return" | "ctrl+enter"
                            if *pressed && (self.review_ctrl || self.held_ctrl || lower == "ctrl+enter") =>
                        {
                            self.review_ctrl = false;
                            return PhysicalInputAction::ConfirmReview;
                        }
                        _ => {}
                    }
                }

                if policy.auto_yield && *pressed && (running || state == SessionState::Reviewing) {
                    PhysicalInputAction::Pause
                } else {
                    PhysicalInputAction::Ignore
                }
            }
            InputKind::Motion { dx, dy } => {
                if !policy.auto_yield {
                    return PhysicalInputAction::Ignore;
                }
                let deadband = deadband_px_override
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or_else(|| f64::from(policy.deadband_px));
                if !running || has_active_trusted_overlay {
                    self.travel = None;
                    return PhysicalInputAction::Ignore;
                }
                let (mut x, mut y) = (*dx, *dy);
                if let Some(travel) = self.travel.take()
                    && event
                        .interval_since(&travel.last)
                        .is_some_and(|rest| rest <= TRAVEL_REST)
                {
                    x += travel.dx;
                    y += travel.dy;
                }
                if x.hypot(y) > deadband {
                    return PhysicalInputAction::Pause;
                }
                self.travel = Some(Travel {
                    dx: x,
                    dy: y,
                    last: event.clone(),
                });
                PhysicalInputAction::Ignore
            }
            InputKind::Button {
                pressed, on_overlay, ..
            } => {
                if policy.auto_yield && *pressed && !*on_overlay && (running || state == SessionState::Reviewing) {
                    PhysicalInputAction::Pause
                } else {
                    PhysicalInputAction::Ignore
                }
            }
            InputKind::Scroll { delta } => {
                if policy.auto_yield && *delta != 0 && (running || state == SessionState::Reviewing) {
                    PhysicalInputAction::Pause
                } else {
                    PhysicalInputAction::Ignore
                }
            }
        }
    }
}

/// Whether the owner requires a healthy physical input monitor before acquiring grants or acting.
///
/// When `auto_yield == false`, physical input monitoring is not required to grant or execute
/// desktop actions, and monitor disconnects must not pause or revoke active sessions.
pub const fn requires_physical_monitor(policy: &CoexistencePolicy) -> bool {
    policy.auto_yield
}

/// Whether a physical input monitor failure should pause the active session.
pub const fn should_pause_on_monitor_failure(policy: &CoexistencePolicy) -> bool {
    policy.auto_yield
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::MouseButton;
    use tokio::time::Instant;

    fn phys(kind: InputKind, at: Instant) -> InputEvent {
        InputEvent {
            source: InputSource::Physical,
            at,
            server_time_ms: None,
            kind,
        }
    }

    #[test]
    fn default_auto_yield_off_ignores_ordinary_human_activity() {
        let policy = CoexistencePolicy::default();
        assert!(!policy.auto_yield);
        assert!(!requires_physical_monitor(&policy));
        assert!(!should_pause_on_monitor_failure(&policy));

        let mut tracker = PhysicalInputTracker::default();
        let now = Instant::now();
        // 1px, 48px, >48px, back-and-forth motion
        for (dx, dy) in [(1.0, 0.0), (48.0, 0.0), (120.0, -80.0), (-120.0, 80.0)] {
            let ev = phys(InputKind::Motion { dx, dy }, now);
            assert_eq!(
                tracker.evaluate(&policy, &ev, SessionState::Running, true, true, false),
                PhysicalInputAction::Ignore
            );
        }
        // Scroll, click, ordinary key, single escape
        for kind in [
            InputKind::Scroll { delta: -120 },
            InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            },
            InputKind::Key {
                key: "a".into(),
                pressed: true,
            },
            InputKind::Key {
                key: "Escape".into(),
                pressed: true,
            },
        ] {
            let ev = phys(kind, now);
            assert_eq!(
                tracker.evaluate(&policy, &ev, SessionState::Running, true, true, false),
                PhysicalInputAction::Ignore
            );
        }
    }

    #[test]
    fn explicit_estop_and_configurable_double_escape_never_hardcode_alt_t() {
        let policy = CoexistencePolicy::default();
        let mut tracker = PhysicalInputTracker::default();
        let t0 = Instant::now();

        // Alt + T is NO LONGER a hardcoded E-stop when auto_yield is disabled.
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: PHYSICAL_KEY_ALT.into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: PHYSICAL_KEY_T.into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: PHYSICAL_KEY_ALT_T.into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );

        // Explicit E-stop chord stops immediately even with auto_yield=false.
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: PHYSICAL_KEY_ESTOP.into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Stop
        );

        // Synthetic E-stop is ALWAYS ignored.
        let synthetic_estop = InputEvent {
            source: InputSource::Synthetic,
            at: t0,
            server_time_ms: None,
            kind: InputKind::Key {
                key: PHYSICAL_KEY_ESTOP.into(),
                pressed: true,
            },
        };
        assert_eq!(
            tracker.evaluate(&policy, &synthetic_estop, SessionState::Running, true, true, false),
            PhysicalInputAction::Ignore
        );

        // Double Escape within 350ms stops when double_escape_estop is enabled (default).
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    },
                    t0 + Duration::from_millis(120)
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Stop
        );

        // When double_escape_estop is disabled, double-Escape MUST NOT trigger Stop.
        let mut disabled_tracker = PhysicalInputTracker::with_double_escape_estop(false);
        assert!(!disabled_tracker.double_escape_estop_enabled());
        assert_eq!(
            disabled_tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    },
                    t0
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            disabled_tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    },
                    t0 + Duration::from_millis(100)
                ),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
    }

    #[test]
    fn custom_deadband_px_thresholds_are_enforced_accurately() {
        let now = Instant::now();
        for (deadband, below_dx, above_dx) in [
            (0u32, 0.0, 0.5),
            (25u32, 24.9, 25.1),
            (150u32, 149.5, 150.5),
        ] {
            let policy = CoexistencePolicy {
                auto_yield: true,
                deadband_px: deadband,
                ..CoexistencePolicy::default()
            };
            let mut tracker = PhysicalInputTracker::default();
            assert_eq!(
                tracker.evaluate(
                    &policy,
                    &phys(InputKind::Motion { dx: below_dx, dy: 0.0 }, now),
                    SessionState::Running,
                    true,
                    true,
                    false,
                ),
                PhysicalInputAction::Ignore,
                "deadband={deadband} must ignore dx={below_dx}"
            );
            assert_eq!(
                tracker.evaluate(
                    &policy,
                    &phys(InputKind::Motion { dx: above_dx, dy: 0.0 }, now),
                    SessionState::Running,
                    true,
                    true,
                    false,
                ),
                PhysicalInputAction::Pause,
                "deadband={deadband} must pause at dx={above_dx}"
            );
        }
    }

    #[test]
    fn small_samples_of_one_movement_add_up_but_jitter_and_rests_do_not() {
        let policy = CoexistencePolicy {
            auto_yield: true,
            deadband_px: 25,
            ..CoexistencePolicy::default()
        };
        let start = Instant::now();
        let step = |tracker: &mut PhysicalInputTracker, dx: f64, ms: u64, running: bool| {
            tracker.evaluate(
                &policy,
                &phys(InputKind::Motion { dx, dy: 0.0 }, start + Duration::from_millis(ms)),
                SessionState::Running,
                running,
                true,
                false,
            )
        };

        let mut moved = PhysicalInputTracker::default();
        let paused_at = (1..=40).find(|n| step(&mut moved, 1.0, *n, true) == PhysicalInputAction::Pause);
        assert_eq!(paused_at, Some(26), "26 px of travel leaves a 25 px deadband");

        let mut jitter = PhysicalInputTracker::default();
        for n in 0..400 {
            let dx = if n % 2 == 0 { 3.0 } else { -3.0 };
            assert_eq!(step(&mut jitter, dx, n, true), PhysicalInputAction::Ignore);
        }

        let mut rested = PhysicalInputTracker::default();
        for n in 0..10 {
            assert_eq!(step(&mut rested, 20.0, n * 1_000, true), PhysicalInputAction::Ignore);
        }

        let mut idle = PhysicalInputTracker::default();
        for n in 0..40 {
            assert_eq!(step(&mut idle, 5.0, n, false), PhysicalInputAction::Ignore);
        }
        assert_eq!(
            step(&mut idle, 5.0, 40, true),
            PhysicalInputAction::Ignore,
            "travel before the task started is not a takeover"
        );
    }

    #[test]
    fn stream_gap_releases_held_ptt_and_modifiers_but_keeps_bindings() {
        let mut tracker = PhysicalInputTracker::default();
        tracker.set_hotkeys_config(
            Some("Ctrl+Alt+K"),
            None,
            Some("Ctrl+Space"),
            Some("Ctrl+Alt+Shift+Backspace"),
            Duration::ZERO,
        );
        let key = |key: &str, pressed| {
            phys(InputKind::Key { key: key.into(), pressed }, Instant::now())
        };
        let policy = CoexistencePolicy::default();
        let feed = |tracker: &mut PhysicalInputTracker, event: &InputEvent| {
            tracker.evaluate_with_hotkeys(&policy, None, event, SessionState::Ready, false, true, false)
        };
        feed(&mut tracker, &key("Ctrl", true));
        assert_eq!(
            feed(&mut tracker, &key("Space", true)).1,
            Some(GlobalHotkeyEvent::PttPressed)
        );
        assert_eq!(tracker.reset_after_gap(), Some(GlobalHotkeyEvent::PttReleased));
        assert_eq!(tracker.reset_after_gap(), None);
        assert_eq!(feed(&mut tracker, &key("Space", true)).1, None, "Ctrl is no longer held");
        assert_eq!(
            feed(&mut tracker, &key("Ctrl+Alt+Shift+Backspace", true)),
            (PhysicalInputAction::Stop, Some(GlobalHotkeyEvent::Estop))
        );
    }

    #[test]
    fn opt_in_auto_yield_pauses_on_motion_click_scroll_and_key() {
        let policy = CoexistencePolicy {
            auto_yield: true,
            deadband_px: 6,
            ..CoexistencePolicy::default()
        };
        assert!(requires_physical_monitor(&policy));
        assert!(should_pause_on_monitor_failure(&policy));

        let mut tracker = PhysicalInputTracker::default();
        let now = Instant::now();
        // Below deadband ignored
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Motion { dx: 3.0, dy: 4.0 }, now),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        // Above deadband pauses
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Motion { dx: 10.0, dy: 0.0 }, now),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Pause
        );
        // Scroll pauses
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Scroll { delta: 1 }, now),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Pause
        );
    }

    #[cfg(feature = "byok")]
    #[test]
    fn control_config_preserves_custom_coexistence_deadband_and_double_escape_setting() {
        let mut app = crate::config::AppConfig::default();
        app.control.coexistence = CoexistencePolicy {
            operation_mode: cua_contract::OperationMode::Foreground,
            auto_yield: true,
            deadband_px: 150,
        };
        app.ui.hotkeys.double_escape_estop = false;

        let cfg = crate::control::ControlConfig::from(&app);
        assert_eq!(cfg.coexistence.deadband_px, 150);
        assert!(cfg.coexistence.auto_yield);
        assert!((cfg.deadband_px - 150.0).abs() < f64::EPSILON);
        assert!(cfg.double_escape_window.is_zero());

        let mut tracker = PhysicalInputTracker::with_double_escape_window(cfg.double_escape_window);
        assert!(!tracker.double_escape_estop_enabled());
        let now = Instant::now();
        // 149px is below custom 150px deadband (not overwritten by hardcoded 6.0).
        assert_eq!(
            tracker.evaluate_with_deadband(
                &cfg.coexistence,
                Some(cfg.deadband_px),
                &phys(InputKind::Motion { dx: 149.0, dy: 0.0 }, now),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        // 151px exceeds custom 150px deadband.
        assert_eq!(
            tracker.evaluate_with_deadband(
                &cfg.coexistence,
                Some(cfg.deadband_px),
                &phys(InputKind::Motion { dx: 151.0, dy: 0.0 }, now),
                SessionState::Running,
                true,
                true,
                false,
            ),
            PhysicalInputAction::Pause
        );
    }

    #[cfg(feature = "byok")]
    #[test]
    fn custom_rebound_estop_hotkey_triggers_stop_even_when_auto_yield_disabled() {
        let mut app = crate::config::AppConfig::default();
        app.control.coexistence.auto_yield = false;
        app.ui.hotkeys.estop = "Alt+Ctrl+F12".to_owned();
        app.ui.hotkeys.double_escape_estop = false;

        let cfg = crate::control::ControlConfig::from(&app);
        assert_eq!(cfg.estop_hotkey.as_deref(), Some("Alt+Ctrl+F12"));
        let mut tracker = PhysicalInputTracker::with_estop_config(
            cfg.estop_hotkey.as_deref(),
            cfg.double_escape_window,
        );
        let now = Instant::now();

        // Default chord no longer stops after rebind.
        assert_eq!(
            tracker.evaluate(
                &cfg.coexistence,
                &phys(
                    InputKind::Key {
                        key: PHYSICAL_KEY_ESTOP.into(),
                        pressed: true
                    },
                    now
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Ignore
        );

        // Rebound chord triggers Stop regardless of modifier ordering.
        assert_eq!(
            tracker.evaluate(
                &cfg.coexistence,
                &phys(
                    InputKind::Key {
                        key: "Ctrl+Alt+F12".into(),
                        pressed: true
                    },
                    now
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Stop
        );

        // Synthetic event never triggers Stop.
        let synth = InputEvent {
            server_time_ms: None,
            source: InputSource::Synthetic,
            at: now,
            kind: InputKind::Key {
                key: "Ctrl+Alt+F12".into(),
                pressed: true,
            },
        };
        assert_eq!(
            tracker.evaluate(&cfg.coexistence, &synth, SessionState::Running, true, false, false),
            PhysicalInputAction::Ignore
        );
    }

    #[test]
    fn set_estop_config_hot_reloads_hotkey_and_double_escape_window() {
        let policy = CoexistencePolicy {
            auto_yield: false,
            ..CoexistencePolicy::default()
        };
        let mut tracker = PhysicalInputTracker::with_estop_config(
            None,
            crate::control::DEFAULT_DOUBLE_ESCAPE_WINDOW,
        );
        let t0 = Instant::now();

        // Initially double-Escape within window triggers Stop.
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Key { key: "Escape".into(), pressed: true }, t0),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key { key: "Escape".into(), pressed: true },
                    t0 + Duration::from_millis(120),
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Stop
        );

        // Hot-reload: rebind to Ctrl+Shift+F12 and disable double-Escape (Duration::ZERO).
        tracker.set_estop_config(Some("Ctrl+Shift+F12"), Duration::ZERO);
        let t1 = t0 + Duration::from_secs(1);

        // Old default E-Stop chord and double-Escape must no longer stop.
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key { key: PHYSICAL_KEY_ESTOP.into(), pressed: true },
                    t1,
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Key { key: "Escape".into(), pressed: true }, t1),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Ignore
        );
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key { key: "Escape".into(), pressed: true },
                    t1 + Duration::from_millis(80),
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Ignore
        );

        // New hot-reloaded chord triggers Stop immediately.
        assert_eq!(
            tracker.evaluate(
                &policy,
                &phys(InputKind::Key { key: "Shift+Ctrl+F12".into(), pressed: true }, t1),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Stop
        );
    }

    #[test]
    fn r2_oem_punctuation_and_shift_symbol_chords_normalize_and_trigger_stop() {
        assert_eq!(normalize_hotkey_chord("Ctrl+/").as_deref(), Some("ctrl+/"));
        assert_eq!(
            normalize_hotkey_chord("Control+Slash").as_deref(),
            Some("ctrl+/")
        );
        assert_eq!(
            normalize_hotkey_chord("Ctrl+Shift+!").as_deref(),
            Some("ctrl+shift+1")
        );
        assert_eq!(
            normalize_hotkey_chord("Shift+Ctrl+1").as_deref(),
            Some("ctrl+shift+1")
        );
        assert_eq!(
            normalize_hotkey_chord("Ctrl+Shift+?").as_deref(),
            Some("ctrl+shift+/")
        );
        assert_eq!(
            normalize_hotkey_chord("Ctrl++").as_deref(),
            Some("ctrl+=")
        );
        assert_eq!(
            normalize_hotkey_chord("Ctrl+Shift++").as_deref(),
            Some("ctrl+shift+=")
        );

        let policy = CoexistencePolicy {
            auto_yield: false,
            ..CoexistencePolicy::default()
        };
        let now = Instant::now();

        let mut slash_tracker = PhysicalInputTracker::with_estop_config(Some("Ctrl+/"), Duration::ZERO);
        assert_eq!(
            slash_tracker.evaluate(
                &policy,
                &phys(InputKind::Key { key: "Ctrl+/".into(), pressed: true }, now),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Stop
        );

        // User records `Ctrl+Shift+!` in browser KeyboardEvent, Win32 emits physical `Ctrl+Shift+1`.
        let mut bang_tracker =
            PhysicalInputTracker::with_estop_config(Some("Ctrl+Shift+!"), Duration::ZERO);
        assert_eq!(
            bang_tracker.evaluate(
                &policy,
                &phys(
                    InputKind::Key {
                        key: "Ctrl+Shift+1".into(),
                        pressed: true
                    },
                    now
                ),
                SessionState::Running,
                true,
                false,
                false,
            ),
            PhysicalInputAction::Stop
        );
    }

    #[test]
    fn r5_02_hot_reload_unrelated_hotkeys_preserves_ptt_held_state() {
        let mut tracker = PhysicalInputTracker::default();
        tracker.set_hotkeys_config(
            Some("Alt+Space"),
            Some("Alt+P"),
            Some("F8"),
            Some("Ctrl+Alt+Escape"),
            Duration::from_millis(500),
        );
        let now = Instant::now();
        let policy = CoexistencePolicy::default();
        let (_, hotkey) = tracker.evaluate_with_hotkeys(
            &policy,
            None,
            &phys(
                InputKind::Key {
                    key: "F8".into(),
                    pressed: true,
                },
                now,
            ),
            SessionState::Ready,
            false,
            false,
            false,
        );
        assert_eq!(hotkey, Some(GlobalHotkeyEvent::PttPressed));
        assert!(tracker.is_ptt_held());

        // Hot-reloading unrelated hotkeys (summon / estop / double-escape) while PTT stays F8
        // MUST keep `is_ptt_held() == true`.
        tracker.set_hotkeys_config(
            Some("Ctrl+Shift+K"),
            Some("Alt+Shift+P"),
            Some("f8"),
            Some("Ctrl+Shift+Escape"),
            Duration::ZERO,
        );
        assert!(
            tracker.is_ptt_held(),
            "R5-02: unrelated hotkey hot-reload must not drop an actively held PTT key"
        );

        // Changing the PTT chord itself MUST release `is_ptt_held()`.
        tracker.set_hotkeys_config(
            Some("Ctrl+Shift+K"),
            Some("Alt+Shift+P"),
            Some("F9"),
            Some("Ctrl+Shift+Escape"),
            Duration::ZERO,
        );
        assert!(
            !tracker.is_ptt_held(),
            "changing the PTT chord itself must clear held state"
        );
    }
}
