pub use cua_contract::atomic_file;
#[cfg(all(feature = "audio", feature = "byok"))]
pub mod audio;
#[cfg(feature = "byok")]
pub mod bench;
#[cfg(feature = "byok")]
pub mod cli;
#[cfg(feature = "byok")]
pub mod config;
#[cfg(feature = "byok")]
pub mod connect;
pub mod control;
pub mod daemon;
#[cfg(feature = "byok")]
pub mod delivery;
pub mod desktop;
#[cfg(all(feature = "byok", feature = "i18n"))]
pub mod diagnostics;
pub mod frame;
pub mod host;
#[cfg(all(feature = "i18n", feature = "byok"))]
pub mod i18n;
#[cfg(feature = "byok")]
pub mod mcp;
#[cfg(feature = "byok")]
pub mod models;
#[cfg(all(feature = "byok", feature = "i18n"))]
pub mod overlay;
#[cfg(all(feature = "recording", feature = "audio", feature = "byok"))]
pub mod recording;
#[cfg(target_os = "linux")]
pub mod session;
#[cfg(feature = "byok")]
pub mod telemetry;
#[cfg(feature = "byok")]
mod tls;
#[cfg(all(feature = "tray", feature = "byok", feature = "i18n"))]
pub mod tray;
#[cfg(all(feature = "tui", feature = "byok", feature = "i18n"))]
pub mod tui;
#[rustfmt::skip]
pub mod ui_copy;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/fixtures/xvfb.rs"]
mod xvfb;
