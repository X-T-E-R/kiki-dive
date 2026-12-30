//! Pure Rust adaptive native runtime feedback HUD (`cua-hud-overlay`).
//!
//! Strictly Form B only — NEVER depended on by Form A (`divekit-bridge` or
//! `kiki-dive-runtime --no-default-features`).
//!
//! Refresh policy:
//! - Idle (no active animations): **0 Hz** on-demand dirty frames (zero redraws).
//! - Active animations: **`RefreshMode::Auto`** follows the target monitor's
//!   real refresh rate / OS VSync (`DwmFlush` on Windows), with optional
//!   **`RefreshMode::Fixed { hz }`** override through [`divekit_contract::LayeredConfigResolver`].

pub mod cursor;
pub mod edge_glow;
pub mod feedback;
pub mod keystroke;
pub mod refresh;
pub mod ui_pack;
pub mod win32_host;

pub use cursor::{CursorMotion, CursorPalette, render_cursor};
pub use edge_glow::{breath_factor, feathered_edge_alpha, render_edge_glow, state_glow_rgb};
pub use feedback::{DirtyRect, HudOverlayEngine, RenderDamage, save_pixmap_png};
pub use keystroke::{FeedbackPill, KeystrokeHud, PillKind, is_modifier_key};
pub use refresh::{FramePacing, RefreshScheduler, detect_primary_monitor_hz};
pub use ui_pack::{UiPackLoader, UiPackStyle};
pub use win32_host::{
    Win32OverlayFlags, apply_and_verify_capture_exclusion, default_scheduler_for, wait_for_pacing,
};
