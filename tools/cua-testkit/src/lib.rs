//! RustCUA WU-1.1 independent verification testkit.
//!
//! - [`e2e`]: ported E2E contracts (`Platform`, `DisplayServer`, `DriverRoute`, ...) and the
//!   sanitized [`e2e::ExperimentReport`] evidence record.
//! - [`protocol`]: JSON wire contract shared by the real Win32 receiver fixture process and the
//!   experiment harness.
//! - [`log_parse`]: pure-logic independent receipt analysis (drag pull-back detection, click
//!   pairing) exercised by synthetic unit tests and by real fixture logs at runtime.
//! - `bridge` (Windows only): testkit-owned adapters wiring the single `cua-a11y` provider into
//!   the `deskdive` action backends and the WGC/DXGI capture-ladder extension.
//! - `experiments` (Windows only): the four WU-1.1 discriminant experiments driven through
//!   `deskdive`, `cua-a11y`, and separate native Win32 fixture processes.

pub mod e2e;
pub mod log_parse;
pub mod protocol;

#[cfg(target_os = "windows")]
pub mod bridge;

#[cfg(target_os = "windows")]
pub mod experiments;
