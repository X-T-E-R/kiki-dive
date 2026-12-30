// SPDX-License-Identifier: MIT
// Ported from donors/Handy/src-tauri/src/engine_supervisor/mod.rs:1-53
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
pub use kiki_dive_contract::transcribe_wire::{
    TRANSCRIBE_CPU_ONLY_FLAG as CPU_ONLY_FLAG, TRANSCRIBE_LOG_LEVEL_ENV as LOG_LEVEL_ENV,
    TRANSCRIBE_LOG_LINE_PREFIX as LOG_LINE_PREFIX, TRANSCRIBE_WORKER_FLAG as WORKER_FLAG,
};
/// Donor-compatible fallback environment variable for worker log verbosity.
pub const HANDY_LOG_LEVEL_ENV: &str = "HANDY_TRANSCRIBE_WORKER_LOG";
