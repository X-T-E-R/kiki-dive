//! Pure Rust Android device driver library (`cua-devices-android`).
//!
//! Zero model, browser, UI, Tauri, NSH, SQLite, HTTP, or Node/npm runtime dependencies.
//! Provides:
//! - [`adb`]: official ADB lifecycle (`pair` over stdin with full redaction, `connect`
//!   with post-connect state verification, targeted wireless `disconnect`, USB logical
//!   detach, `shell` argv + `su -c` quoting), USB/wireless hardware identity canonicalization,
//!   `phone:auto` deterministic lock, power/secure-keyguard readback, IME recovery, legacy
//!   `kiki-phone` config import, and Tier-S-gated accessibility tree dumping.
//! - [`scrcpy`]: Dive-owned scrcpy v4.0 asset SHA-256 verification, wire-aligned video+control
//!   dual-socket session hub, zero-copy H.264 Annex-B passthrough with multi-subscriber
//!   drop-to-IDR backpressure, active pointer/keycode tracking + `release_all()`, and
//!   optional `openh264-decode` feature.
//! - [`input`]: humanized touch trajectories, `raw` direct passthrough, configurable HyperOS
//!   bottom-edge single-channel locking, multi-touch honesty, and Chinese clipboard ACK input.
//! - [`vision_guard`]: runtime Tier S pure-vision guardrail with atomic `a11y_requests_count`.

#[cfg(feature = "adb")]
pub mod adb;
pub mod error;
pub mod input;
#[cfg(feature = "scrcpy-v4")]
pub mod scrcpy;
pub mod vision_guard;
pub mod win_process;

pub use error::{AndroidError, redact_secret, redact_secrets};
pub use vision_guard::{
    DEFAULT_TIER_S_PACKAGES, ForegroundState, RiskWallDecision, RiskWallKind, VisionGuard,
    VisionMode, VisionPolicy,
};
