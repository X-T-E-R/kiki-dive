// SPDX-License-Identifier: MIT
// Ported from upstream Handy/src-tauri/src/engine_supervisor/mod.rs:1-53
// (author: cjpais, Handy v0.10.3 / snapshot da0efb5, MIT license).

//! Standalone resident `transcribe.cpp` ASR worker crate for Kiki Dive.
//!
//! All `transcribe.cpp` / `ggml` native code (backend registration, device
//! enumeration, model loading, batch inference, and live streaming) runs inside
//! this isolated worker process so GPU driver faults, `GGML_ASSERT` aborts, or
//! missing backend DLLs never crash the desktop GUI or resident daemon.

mod memory;
pub mod protocol;
pub mod worker;

pub use protocol::{
    device_key, encode_message, read_message, write_message, DeviceInfo, DeviceSelector, LoadedInfo, Request, Response,
    MAX_SECTION_BYTES, PROTOCOL_VERSION,
};
pub use worker::LOG_LINE_PREFIX;

/// Worker invocation flag (kept identical to Handy for parent supervisor parity).
pub const WORKER_FLAG: &str = "--transcribe-worker";
/// Worker argument: register only CPU compute backends (`BackendMask::CPU`).
pub const CPU_ONLY_FLAG: &str = "--cpu-only";
/// Environment variable controlling worker log verbosity (`error`/`warn`/`info`/`debug`/`trace`).
/// Matches `TRANSCRIBE_LOG_LEVEL_ENV` in `crates/cua-contract/src/transcribe_wire.rs`.
pub const LOG_LEVEL_ENV: &str = "KIKI_TRANSCRIBE_LOG_LEVEL";
/// Donor-compatible fallback environment variable for worker log verbosity.
pub const HANDY_LOG_LEVEL_ENV: &str = "HANDY_TRANSCRIBE_WORKER_LOG";
