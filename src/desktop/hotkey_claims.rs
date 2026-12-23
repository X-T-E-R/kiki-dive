//! Keeps the keys of a bound global hotkey from the program in front.
//!
//! A listener acts on its hotkeys wherever the user is typing, so the press that
//! completes one must not also edit what is open there.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::control::normalize_hotkey_chord;

/// The chords one listener acts on. An OS hook callback reads them while they
/// change and must never wait, so each chord is published as a single word.
#[derive(Debug, Default)]
pub struct HotkeyClaims([AtomicU64; 4]);

impl HotkeyClaims {
    /// `chords` are as [`normalize_hotkey_chord`] spells them.
    pub(crate) fn replace(&self, chords: [Option<&str>; 4]) {
        for (slot, chord) in self.0.iter().zip(chords) {
            slot.store(chord.map_or(0, fingerprint), Ordering::Release);
        }
    }

    /// Whether `reported`, a chord as the OS listener names it, is one of them.
    pub fn contains(&self, reported: &str) -> bool {
        normalize_hotkey_chord(reported).is_some_and(|chord| {
            let chord = fingerprint(&chord);
            self.0.iter().any(|slot| slot.load(Ordering::Acquire) == chord)
        })
    }
}

fn fingerprint(chord: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    chord.hash(&mut hasher);
    // Zero stands for no chord.
    hasher.finish() | 1
}

#[cfg(any(target_os = "windows", test))]
pub(super) use held::{HeldKeys, Route};

#[cfg(any(target_os = "windows", test))]
mod held {
    use super::HotkeyClaims;
    use crate::desktop::InputSource;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::desktop) enum Route {
        Pass,
        /// The press that completed a hotkey: withheld, like what follows from it.
        Claim,
        /// A repeat or the release of a claimed press.
        Withhold,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct KeySet([u64; 4]);

    impl KeySet {
        fn has(&self, key: u8) -> bool {
            self.0[usize::from(key >> 6)] & (1 << (key & 63)) != 0
        }

        fn insert(&mut self, key: u8) {
            self.0[usize::from(key >> 6)] |= 1 << (key & 63);
        }

        fn take(&mut self, key: u8) -> bool {
            let had = self.has(key);
            self.0[usize::from(key >> 6)] &= !(1 << (key & 63));
            had
        }
    }

    /// The physical keys that are down, by where their press went.
    #[derive(Clone, Copy, Debug, Default)]
    pub(in crate::desktop) struct HeldKeys {
        passed: KeySet,
        withheld: KeySet,
    }

    impl HeldKeys {
        /// Decides one key event. Repeats and the release follow the press, whatever
        /// is let go or rebound meanwhile: a program that saw a key go down must see
        /// it come up, and must not see the rest of a press it never got.
        ///
        /// `exempt` is asked only about a press that would be claimed.
        pub(in crate::desktop) fn route(
            &mut self,
            claims: &HotkeyClaims,
            source: InputSource,
            key: u8,
            pressed: bool,
            reported: &str,
            exempt: impl FnOnce() -> bool,
        ) -> Route {
            if source != InputSource::Physical {
                return Route::Pass;
            }
            if !pressed {
                self.passed.take(key);
                return if self.withheld.take(key) { Route::Withhold } else { Route::Pass };
            }
            if self.withheld.has(key) {
                return Route::Withhold;
            }
            if !self.passed.has(key) && claims.contains(reported) && !exempt() {
                self.withheld.insert(key);
                return Route::Claim;
            }
            self.passed.insert(key);
            Route::Pass
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::PhysicalInputTracker, desktop::InputSource::{Physical, Synthetic}};
    use Route::{Claim, Pass, Withhold};

    const ALT: u8 = 0xA4;
    const T: u8 = b'T';
    const ESCAPE: u8 = 0x1B;
    const BACKSPACE: u8 = 0x08;
    const SPACE: u8 = 0x20;

    struct Keyboard {
        held: HeldKeys,
        tracker: PhysicalInputTracker,
    }

    impl Keyboard {
        /// The defaults, and push-to-talk on a chord.
        fn new() -> Self {
            let mut tracker = PhysicalInputTracker::default();
            bind(&mut tracker, Some("Alt+T"));
            Self { held: HeldKeys::default(), tracker }
        }

        fn key(&mut self, source: crate::desktop::InputSource, key: u8, pressed: bool, reported: &str) -> Route {
            self.held.route(&self.tracker.claims(), source, key, pressed, reported, || false)
        }

        fn press(&mut self, key: u8, reported: &str) -> Route {
            self.key(Physical, key, true, reported)
        }

        fn release(&mut self, key: u8, reported: &str) -> Route {
            self.key(Physical, key, false, reported)
        }
    }

    fn bind(tracker: &mut PhysicalInputTracker, takeover: Option<&str>) {
        tracker.set_hotkeys_config(
            Some("Ctrl+Shift+Space"),
            takeover,
            Some("Control + Alt + Space"),
            Some("Backspace+Shift+Alt+Ctrl"),
            crate::control::DOUBLE_ESCAPE_WINDOW,
        );
    }

    #[test]
    fn a_hotkey_takes_its_last_key_with_repeats_and_release_and_leaves_the_modifiers() {
        for (key, chord) in [
            (BACKSPACE, "Ctrl+Alt+Shift+Backspace"),
            (T, "Alt+T"),
            (SPACE, "Ctrl+Shift+Space"),
            (SPACE, "Ctrl+Alt+Space"),
        ] {
            let mut keyboard = Keyboard::new();
            assert_eq!(keyboard.press(ALT, "Alt"), Pass);
            assert_eq!(keyboard.press(key, chord), Claim, "{chord}");
            assert_eq!(keyboard.press(key, chord), Withhold);
            assert_eq!(keyboard.press(key, chord), Withhold);
            assert_eq!(keyboard.release(key, chord), Withhold);
            assert_eq!(keyboard.release(ALT, "Alt"), Pass);
            assert_eq!(keyboard.press(key, "Key"), Pass, "the key alone types again");
            assert_eq!(keyboard.release(key, "Key"), Pass);
        }
    }

    #[test]
    fn letting_go_of_the_modifier_first_does_not_type_the_rest() {
        let mut keyboard = Keyboard::new();
        keyboard.press(ALT, "Alt");
        assert_eq!(keyboard.press(T, "Alt+T"), Claim);
        assert_eq!(keyboard.release(ALT, "Alt"), Pass);
        assert_eq!(keyboard.press(T, "Key"), Withhold, "T is still repeating");
        assert_eq!(keyboard.release(T, "Key"), Withhold);
        assert_eq!(keyboard.press(T, "Key"), Pass);
    }

    #[test]
    fn a_key_that_was_already_typing_is_released_where_it_was_pressed() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.press(T, "Key"), Pass);
        keyboard.press(ALT, "Alt");
        assert_eq!(keyboard.press(T, "Alt+T"), Pass, "a repeat of a press that went through");
        assert_eq!(keyboard.release(T, "Alt+T"), Pass);
        assert_eq!(keyboard.press(T, "Alt+T"), Claim);
    }

    #[test]
    fn a_new_binding_counts_at_once_but_not_for_a_key_that_is_down() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.press(T, "Alt+T"), Claim);
        bind(&mut keyboard.tracker, Some("Ctrl+F8"));
        assert_eq!(keyboard.press(T, "Alt+T"), Withhold);
        assert_eq!(keyboard.release(T, "Alt+T"), Withhold);
        assert_eq!(keyboard.press(T, "Alt+T"), Pass);
        assert_eq!(keyboard.press(0x77, "Ctrl+F8"), Claim);

        bind(&mut keyboard.tracker, None);
        keyboard.release(0x77, "Ctrl+F8");
        assert_eq!(keyboard.press(0x77, "Ctrl+F8"), Pass);
    }

    #[test]
    fn injected_keys_pass_and_do_not_disturb_a_claimed_press() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.key(Synthetic, T, true, "Alt+T"), Pass);
        assert_eq!(keyboard.key(Synthetic, T, false, "Alt+T"), Pass);
        assert_eq!(keyboard.press(T, "Alt+T"), Claim);
        assert_eq!(keyboard.key(Synthetic, T, true, "Alt+T"), Pass);
        assert_eq!(keyboard.key(Synthetic, T, false, "Alt+T"), Pass);
        assert_eq!(keyboard.press(T, "Alt+T"), Withhold);
        assert_eq!(keyboard.release(T, "Alt+T"), Withhold);
    }

    #[test]
    fn both_presses_of_a_double_escape_pass() {
        let mut keyboard = Keyboard::new();
        assert!(keyboard.tracker.double_escape_estop_enabled());
        for _ in 0..2 {
            assert_eq!(keyboard.press(ESCAPE, "Escape"), Pass);
            assert_eq!(keyboard.release(ESCAPE, "Escape"), Pass);
        }
    }

    #[test]
    fn nothing_is_claimed_without_bindings_or_from_an_exempt_window() {
        let unbound = HotkeyClaims::default();
        let mut held = HeldKeys::default();
        assert_eq!(held.route(&unbound, Physical, T, true, "Alt+T", || false), Pass);
        assert_eq!(held.route(&unbound, Physical, T, false, "Alt+T", || false), Pass);
        for reported in ["", "Key", "Alt", "Ctrl+Alt"] {
            assert!(!unbound.contains(reported), "{reported}");
        }

        let bound = PhysicalInputTracker::default().claims();
        let chord = "Ctrl+Alt+Shift+Backspace";
        assert_eq!(held.route(&bound, Physical, BACKSPACE, true, chord, || true), Pass);
        assert_eq!(
            held.route(&bound, Physical, BACKSPACE, true, chord, || false),
            Pass,
            "that window has the press, so it gets the rest"
        );
    }
}
