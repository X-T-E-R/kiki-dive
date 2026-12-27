//! Pure-Rust remote desktop driver library for Kiki Dive / RustCUA.
//!
//! Zero model, browser, UI, Node, or legacy `kiki.cua.provider.v1` HTTP bus
//! dependencies. Modules are independently gated via Cargo features:
//!
//! - `uu-window`: NetEase UU Remote (`uuyc-cli` + Win32 window topology, frame math,
//!   anti-hijack binding, capture/input separation).
//! - `rfb`: Direct TCP / OpenSSH `-W` / PVE `ssh + qm vncproxy` RFB 3.8 driver with
//!   Raw/Zlib/CopyRect/DesktopSize, ExtendedClipboard, QEMU Extended Key Event, and
//!   PVE QMP/QGA thin bridge.
//! - `v42-cli`: Official `v42` CLI discovery, persistent NDJSON `desktop control`,
//!   and Annex B H.264 `desktop stream`.
//! - `migration`: Always-on read-only allowlist migration parser for legacy plugin
//!   ledgers (`pve-targets.json`, `vnc-targets.json`, `runtime-state.json`,
//!   `kiki-v42/state.json`).

pub mod error;
pub mod migration;
pub mod types;

#[cfg(feature = "rfb")]
pub mod pve_qmp;
#[cfg(feature = "rfb")]
pub mod rfb;
#[cfg(feature = "uu-window")]
pub mod uu;
#[cfg(feature = "v42-cli")]
pub mod v42;

pub use error::{RemoteDriverError, redact_diagnostic_text, redact_secret, redact_secrets};
pub use types::{
    CanonicalRouteIdentity, ConnectionPhase, ControlHolder, DeliveryOutcome,
    InputDomainRequirement, RemoteTargetKey, SecretString, TakeoverKind, TakeoverState,
    TargetPresence, parse_vnc_endpoint_host_port, validate_ssh_host_alias, validate_vnc_host,
};

/// Windows `CREATE_NO_WINDOW` process creation flag so spawned CLIs (`uuyc-cli`,
/// `ssh`, `v42`, `reg.exe`, `taskkill`) never flash console windows.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
