use nsh_core::{keymap::When, prelude::*};

/// Calls `step` with 1 for the up arrow and -1 for the down one while a field of
/// one line is `focused`: it does not tell of them itself.
pub fn on_arrows(focused: Signal<bool>, step: impl Fn(i8) + Copy + 'static) {
    effect(move || {
        // Only then: of two that listen for a key, one hears it.
        if !focused.get() {
            return;
        }
        for (key, by) in [("up", 1), ("down", -1)] {
            let options = KeyOptions {
                when: When::Always,
                repeat: true,
                pass_through: true,
                ..KeyOptions::default()
            };
            on_key_with(key, options, move |_| step(by));
        }
    });
}
