//! Keystroke, hotkey, and sanitized text-input pill stack.
//!
//! Combines:
//! - Modifier / primary keycap contrast separation & 5 entry/exit animation
//!   curves (`none` / `fade` / `zoom` / `float` / `slide`),
//! - Consecutive identical key repeat merging (`×N`),
//! - Configurable `hold_ms` (`1.0..=6.0 s`) + `fade_ms`,
//! - Sensitive app mute list and mandatory password/secret masking.

use divekit_contract::{InputFeedbackConfig, KeystrokeAnimation, KeystrokeMode};

/// A held key whose release never arrives, for example after a crash of the
/// caller, must not stay on screen.
const HELD_LIMIT_SECS: f32 = 30.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PillKind {
    Hotkey { keys: Vec<String>, held: bool },
    Text { text: String, char_count: usize, masked: bool },
    BrowserStep { op: String, summary: String },
}

#[derive(Clone, Debug)]
pub struct FeedbackPill {
    pub kind: PillKind,
    pub repeat: u32,
    pub age_secs: f32,
    pub hold_secs: f32,
    pub fade_secs: f32,
    pub animation: KeystrokeAnimation,
}

impl FeedbackPill {
    #[must_use]
    pub fn total_secs(&self) -> f32 {
        self.hold_secs + self.fade_secs
    }

    #[must_use]
    pub fn is_expired(&self) -> bool {
        if matches!(self.kind, PillKind::Hotkey { held: true, .. }) {
            return self.age_secs >= HELD_LIMIT_SECS;
        }
        self.age_secs >= self.total_secs()
    }

    /// Returns `(opacity, y_offset_px, scale)` according to the configured animation curve.
    #[must_use]
    pub fn visual_state(&self) -> (f32, f32, f32) {
        let enter_secs = 0.14_f32;
        let enter_t = (self.age_secs / enter_secs).clamp(0.0, 1.0);
        let ease_out = 1.0 - (1.0 - enter_t).powi(3);

        let exit_alpha = if matches!(self.kind, PillKind::Hotkey { held: true, .. }) {
            1.0
        } else if self.age_secs <= self.hold_secs {
            1.0
        } else {
            let f = ((self.age_secs - self.hold_secs) / self.fade_secs.max(0.05)).clamp(0.0, 1.0);
            1.0 - f * f * (3.0 - 2.0 * f)
        };

        match self.animation {
            KeystrokeAnimation::None => (exit_alpha, 0.0, 1.0),
            KeystrokeAnimation::Fade => (enter_t * exit_alpha, 0.0, 1.0),
            KeystrokeAnimation::Float => (
                enter_t * exit_alpha,
                (1.0 - ease_out) * 10.0 - (1.0 - exit_alpha) * 6.0,
                1.0,
            ),
            KeystrokeAnimation::Zoom => (
                enter_t * exit_alpha,
                0.0,
                0.88 + 0.12 * ease_out - (1.0 - exit_alpha) * 0.06,
            ),
            KeystrokeAnimation::Slide => (
                enter_t * exit_alpha,
                (1.0 - ease_out) * 18.0,
                1.0,
            ),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct KeystrokeHud {
    pills: Vec<FeedbackPill>,
}

impl KeystrokeHud {
    #[must_use]
    pub fn pills(&self) -> &[FeedbackPill] {
        &self.pills
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        !self.pills.is_empty()
    }

    pub fn clear(&mut self) {
        self.pills.clear();
    }

    pub fn push_hotkey(
        &mut self,
        chord: Vec<String>,
        repeat: u32,
        override_hold_ms: Option<u32>,
        app_name: Option<&str>,
        cfg: &InputFeedbackConfig,
    ) {
        if !cfg.keystrokes || chord.is_empty() || cfg.is_app_muted(app_name) {
            return;
        }
        if cfg.keystroke_mode == KeystrokeMode::HotkeysOnly
            && chord.len() == 1
            && !is_function_or_modifier_key(&chord[0])
        {
            return;
        }
        let hold_secs = f32::from(override_hold_ms.unwrap_or(cfg.hold_ms) as u16) / 1000.0;
        let fade_secs = cfg.fade_ms as f32 / 1000.0;

        // Coalesce repeated identical keystrokes into `×N`
        if let Some(last) = self.pills.last_mut()
            && let PillKind::Hotkey { keys, held } = &mut last.kind
            && *keys == chord
            && !*held
            && last.age_secs < 1.2
        {
            last.repeat = last.repeat.saturating_add(repeat.max(1));
            last.age_secs = 0.0;
            return;
        }

        self.pills.push(FeedbackPill {
            kind: PillKind::Hotkey {
                keys: chord,
                held: false,
            },
            repeat: repeat.max(1),
            age_secs: 0.0,
            hold_secs,
            fade_secs,
            animation: cfg.keystroke_animation,
        });
        self.trim(cfg.max_visible_pills as usize);
    }

    pub fn push_key_down(
        &mut self,
        key: String,
        repeat: u32,
        app_name: Option<&str>,
        cfg: &InputFeedbackConfig,
    ) {
        if !cfg.keystrokes || key.trim().is_empty() || cfg.is_app_muted(app_name) {
            return;
        }
        if cfg.keystroke_mode == KeystrokeMode::HotkeysOnly && !is_function_or_modifier_key(&key) {
            return;
        }
        let hold_secs = cfg.hold_ms as f32 / 1000.0;
        let fade_secs = cfg.fade_ms as f32 / 1000.0;

        if let Some(existing) = self.pills.iter_mut().rev().find(|p| {
            matches!(&p.kind, PillKind::Hotkey { keys, held: true } if keys.len() == 1 && keys[0].eq_ignore_ascii_case(&key))
        }) {
            existing.repeat = existing.repeat.saturating_add(repeat.max(1));
            existing.age_secs = 0.0;
            return;
        }

        self.pills.push(FeedbackPill {
            kind: PillKind::Hotkey {
                keys: vec![key],
                held: true,
            },
            repeat: repeat.max(1),
            age_secs: 0.0,
            hold_secs,
            fade_secs,
            animation: cfg.keystroke_animation,
        });
        self.trim(cfg.max_visible_pills as usize);
    }

    pub fn release_key(&mut self, key: &str) {
        for pill in &mut self.pills {
            if let PillKind::Hotkey { keys, held } = &mut pill.kind
                && *held
                && keys.iter().any(|k| k.eq_ignore_ascii_case(key))
            {
                *held = false;
                pill.age_secs = 0.0;
            }
        }
    }

    pub fn push_text(
        &mut self,
        preview: Option<String>,
        char_count: usize,
        masked: bool,
        app_name: Option<&str>,
        cfg: &InputFeedbackConfig,
    ) {
        if !cfg.text_input || cfg.is_app_muted(app_name) {
            return;
        }
        let effective_masked = masked || (cfg.mask_sensitive_text && preview.is_none());
        let display = if effective_masked {
            "••••••••（已隐藏敏感输入）".to_owned()
        } else {
            preview.unwrap_or_else(|| format!("输入 {char_count} 字"))
        };
        self.pills.push(FeedbackPill {
            kind: PillKind::Text {
                text: display,
                char_count,
                masked: effective_masked,
            },
            repeat: 1,
            age_secs: 0.0,
            hold_secs: cfg.hold_ms as f32 / 1000.0,
            fade_secs: cfg.fade_ms as f32 / 1000.0,
            animation: cfg.keystroke_animation,
        });
        self.trim(cfg.max_visible_pills as usize);
    }

    pub fn push_browser_step(&mut self, op: String, summary: String, cfg: &InputFeedbackConfig) {
        if !cfg.browser_steps {
            return;
        }
        self.pills.push(FeedbackPill {
            kind: PillKind::BrowserStep { op, summary },
            repeat: 1,
            age_secs: 0.0,
            hold_secs: cfg.hold_ms as f32 / 1000.0,
            fade_secs: cfg.fade_ms as f32 / 1000.0,
            animation: cfg.keystroke_animation,
        });
        self.trim(cfg.max_visible_pills as usize);
    }

    pub fn step(&mut self, dt: f32) {
        for pill in &mut self.pills {
            pill.age_secs += dt;
        }
        self.pills.retain(|p| !p.is_expired());
    }

    fn trim(&mut self, max_visible: usize) {
        let cap = max_visible.max(1);
        if self.pills.len() > cap {
            let excess = self.pills.len() - cap;
            self.pills.drain(0..excess);
        }
    }
}

#[must_use]
pub fn is_modifier_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "option" | "shift" | "win" | "meta" | "cmd" | "super"
    )
}

#[must_use]
fn is_function_or_modifier_key(key: &str) -> bool {
    if is_modifier_key(key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "enter"
            | "return"
            | "esc"
            | "escape"
            | "tab"
            | "backspace"
            | "delete"
            | "space"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "up"
            | "down"
            | "left"
            | "right"
    ) || (lower.starts_with('f')
        && lower[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_repeats_respects_mute_list_and_fades_out() {
        let cfg = InputFeedbackConfig::default();
        assert_eq!(cfg.keystroke_mode, KeystrokeMode::AllKeys);
        let mut hud = KeystrokeHud::default();

        // Single character shown in default AllKeys mode (non-password, non-muted app)
        hud.push_hotkey(vec!["a".into()], 1, None, Some("Code"), &cfg);
        assert_eq!(hud.pills().len(), 1);
        hud.clear();

        // Single character suppressed when explicitly configured to HotkeysOnly
        let mut hotkeys_only_cfg = cfg.clone();
        hotkeys_only_cfg.keystroke_mode = KeystrokeMode::HotkeysOnly;
        hud.push_hotkey(vec!["a".into()], 1, None, None, &hotkeys_only_cfg);
        assert!(hud.pills().is_empty());

        // Muted sensitive app suppressed
        hud.push_hotkey(vec!["Ctrl".into(), "V".into()], 1, None, Some("1Password"), &cfg);
        assert!(hud.pills().is_empty());

        // Consecutive identical hotkeys merge to x2
        hud.push_hotkey(vec!["Ctrl".into(), "S".into()], 1, None, Some("Code"), &cfg);
        hud.push_hotkey(vec!["Ctrl".into(), "S".into()], 1, None, Some("Code"), &cfg);
        assert_eq!(hud.pills().len(), 1);
        assert_eq!(hud.pills()[0].repeat, 2);

        // Decays after hold_ms + fade_ms
        hud.step(3.0);
        assert!(hud.pills().is_empty());
    }

    #[test]
    fn held_key_stays_while_held_but_never_forever() {
        let cfg = InputFeedbackConfig::default();
        let mut hud = KeystrokeHud::default();
        hud.push_key_down("Shift".into(), 1, None, &cfg);
        hud.step(10.0);
        assert_eq!(hud.pills().len(), 1, "a real hold outlives hold_ms");
        hud.step(HELD_LIMIT_SECS);
        assert!(hud.pills().is_empty(), "a lost release must not pin the capsule");
    }
}
