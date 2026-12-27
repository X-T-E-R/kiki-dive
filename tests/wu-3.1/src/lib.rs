//! Cross-platform pure-logic test harness for the WU-3.1 desktop adapters.
//!
//! The mounted modules carry no OS-specific dependencies, so this crate
//! compiles and runs on every host, including hosts where the root crate gates
//! the X11, macOS and Wayland backends behind `cfg`. Platform-only adapters
//! inside those modules stay behind the same `cfg` gates as the root crate.

#[path = "../../../src/desktop/x11/text_verify.rs"]
pub mod text_verify;

#[path = "../../../src/desktop/macos/window_scope.rs"]
pub mod window_scope;

#[path = "../../../src/desktop/macos/background_keyboard.rs"]
pub mod background_keyboard;

#[path = "../../../src/desktop/wayland/compositor.rs"]
pub mod compositor;

#[path = "../../../src/desktop/wayland/remote_desktop.rs"]
pub mod remote_desktop;

// Linux-only helpers in `session` are compiled out of non-Linux test builds;
// its cross-platform state machine is still exercised here.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Linux-only session helpers are unused in non-Linux non-test builds"
    )
)]
#[path = "../../../src/session.rs"]
pub mod session;
