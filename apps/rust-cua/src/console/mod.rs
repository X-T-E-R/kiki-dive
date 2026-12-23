//! Local loopback HTTP console for Form B (opt-in, never listens when disabled).
//!
//! Ported and hardened from `OpenDive/src/web/mod.rs:159-204`:
//! - exact loopback `Host`/`Origin` validation bound to the actual bound port
//!   (rejects DNS rebinding, cross-origin and mismatched-port requests);
//! - constant-time Bearer token authentication via `subtle::ConstantTimeEq`;
//! - `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and
//!   `X-Frame-Options: DENY` on every response;
//! - `enabled: false` (default) returns `Ok(None)` without binding any socket.

pub mod auth;
pub mod http;
pub mod runtime_ws;

pub use auth::{
    ConsoleToken, ReadOnlySessionAuth, VerifiedReadOnlySession, apply_security_headers,
    is_loopback_origin_syntax, valid_host, valid_origin,
};
pub use http::{
    ConsoleConfig, ConsoleError, ConsoleHandle, ConsoleState, ConsoleStatus, ConsoleStopFuture,
    start_console_if_enabled,
};
pub use runtime_ws::{DEFAULT_BUS_CAPACITY, RuntimeEventHub, RuntimeWsQuery, TopicFilter};
