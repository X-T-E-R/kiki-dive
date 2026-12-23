//! RustCUA cross-platform accessibility facade over the lockstep `xa11y` crates (`=0.16.4`).
//!
//! This crate owns:
//! - Re-exporting the canonical `xa11y_core` provider, element, and `NodeIdentity` primitives;
//! - Saved-ref resolution with explicit `RefLanding::{Original, Replacement}` tracking (`resolve`);
//! - Windows single-UIA-instance action bridge (`win32_uia_bridge`) and WGC/DXGI window capture
//!   extensions (`win32_capture`).

pub mod resolve;

#[cfg(target_os = "windows")]
pub mod win32_capture;

#[cfg(target_os = "windows")]
pub mod win32_host;

#[cfg(target_os = "windows")]
pub mod win32_uia_bridge;

pub use xa11y_core::{
    self, Delivery, Element, ElementData, Error as A11yError, NodeIdentity, Provider, Rect as A11yRect,
    Result as A11yResult, Role,
};

#[cfg(target_os = "windows")]
pub use xa11y_windows::{self, WindowsInputProvider, WindowsProvider, WindowsScreenshot};

#[cfg(target_os = "macos")]
pub use xa11y_macos;

#[cfg(target_os = "linux")]
pub use xa11y_linux;

/// Upstream `xa11y` commit pinned for this four-crate import.
pub const XA11Y_UPSTREAM_COMMIT: &str = "1d834b4f421bcc25d6fa1bf39f0c255d3d00612c";

/// Exact lockstep version shared across `xa11y-{core,windows,macos,linux}`.
pub const XA11Y_LOCKSTEP_VERSION: &str = "0.16.4";
