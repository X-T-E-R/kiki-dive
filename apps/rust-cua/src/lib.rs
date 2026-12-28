//! Form B single-binary support library for `rust-cua` and `kikidive`.

pub use cua_devices;

pub mod brain_run;
pub mod capability_report;
pub mod cli_entry;
pub mod console;
pub mod cua_cli;
pub mod desktop_hud;
pub mod device_runtime_file;
pub mod e1_client;
pub mod error;
pub mod legacy_migration;
pub mod mcp_runtime;
pub mod native_capture;
pub mod operator;
pub mod redact;
pub mod replay;
pub mod resident_daemon;
pub mod screen_reader;
pub mod settings_applicability;
pub mod skydive_audio;
pub mod skydive_cli;
pub mod surfaces;
pub mod tool_wiring;

use crate::error::Error;

mod doctor;
#[cfg(target_os = "linux")]
#[expect(
    dead_code,
    reason = "headless backend is retained for display-less Linux diagnostics"
)]
mod headless;
mod interactive;
