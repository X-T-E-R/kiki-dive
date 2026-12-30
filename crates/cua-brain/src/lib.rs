//! Form B BYOK model routing, realtime sessions, browser tool assembly,
//! and CPR Skydive protocol client.
//!
//! Strictly excluded from Form A (`kiki-dive-runtime --no-default-features` and `divekit-bridge`).

pub mod browser_tools;
pub mod catalog;
pub mod codec;
pub mod contracts;
pub mod key_ref;
pub mod local_guard;
pub mod oauth;
pub mod provider_probe;
pub mod realtime;
pub mod routing;
pub mod session_history;
pub mod thinking;
pub mod tool_catalog;
pub mod turn_engine;

#[cfg(feature = "skydive-client")]
pub mod skydive;

#[cfg(feature = "zenpi")]
pub mod zenpi_bridge;
