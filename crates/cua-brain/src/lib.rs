//! Form B BYOK model routing, realtime sessions, browser tool assembly,
//! and CPR Skydive protocol client.
//!
//! Strictly excluded from Form A (`deskdive --no-default-features` and `cua-kiki-bridge`).

pub mod browser_tools;
pub mod catalog;
pub mod codec;
pub mod contracts;
pub mod key_ref;
pub mod local_guard;
pub mod provider_probe;
pub mod realtime;
pub mod routing;
pub mod thinking;
pub mod tool_catalog;

#[cfg(feature = "skydive-client")]
pub mod skydive;

#[cfg(feature = "zenpi")]
pub mod zenpi_bridge;

#[cfg(feature = "zenpi")]
pub use zenpi::auth::pkce_oauth;
