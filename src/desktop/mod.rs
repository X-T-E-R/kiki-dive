//! Desktop coordinates refer to the source display, even for downscaled captures.

use std::sync::Arc;

use futures::{future::BoxFuture, stream::BoxStream};
use image::RgbaImage;
use thiserror::Error;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

mod driver;
pub mod fake;
pub mod focus;
mod geometry;
mod hotkey_claims;
#[cfg(any(target_os = "macos", target_os = "windows", test))]
mod input_queue;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod kwin;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;
#[cfg(target_os = "windows")]
pub mod win32;
#[path = "win32/plan.rs"]
pub mod win32_plan;
#[cfg(target_os = "linux")]
pub mod x11;

pub use driver::{FRAME_HISTORY_BYTES, register_first_motion_hook};
use driver::{DesktopCore, Driver};
pub use fake::FakeDesktop;
pub use focus::{FocusCandidate, FocusMatch};
pub use geometry::{CoordinateMapper, LogicalPoint};
pub use hotkey_claims::HotkeyClaims;
#[cfg(target_os = "macos")]
pub use macos::{KeptOut, MacDesktop};
#[cfg(target_os = "windows")]
pub use win32::Win32Desktop;
#[cfg(target_os = "linux")]
pub use x11::X11Desktop;

/// The backend for an explicit session. Callers that already know the answer,
/// such as the CLI after asking the user, use this instead of detection.
#[cfg(target_os = "linux")]
pub fn desktop_for(
    session: crate::session::Session,
) -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    use crate::session::Session;
    match session {
        Session::X11 => Ok(Arc::new(X11Desktop::new()?)),
        #[cfg(feature = "wayland")]
        Session::Wayland => wayland::connect(),
        #[cfg(not(feature = "wayland"))]
        Session::Wayland => Err(DesktopError::Unavailable(
            crate::session::NO_WAYLAND_BUILD.into(),
        )),
    }
}

/// A missing display is a real initialization error. Headless clients can opt
/// into FakeDesktop explicitly without mistaking simulated actions for real ones.
///
/// On Linux this follows [`crate::session::resolve`], the same decision `doctor`
/// and the overlay use.
pub fn platform_desktop() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    #[cfg(target_os = "linux")]
    {
        use crate::session::{Outcome, resolve};
        match resolve() {
            Outcome::Ready { control, .. } => {
                match control.note {
                    Some(note) => tracing::info!("{note}"),
                    None if control.backend == crate::session::Session::Wayland => {
                        tracing::warn!(
                            "Wayland support is in development: screen capture works, \
                             but mouse and keyboard control are not available yet."
                        );
                    }
                    None => {}
                }
                desktop_for(control.backend)
            }
            Outcome::Unsupported { reason, .. } => Err(DesktopError::Unavailable(reason)),
            Outcome::NeedsChoice { reason, .. } => Err(DesktopError::Unavailable(format!(
                "{reason}. Choose one with --session wayland or --session x11"
            ))),
            Outcome::Unreachable { reason } => Err(DesktopError::Unavailable(reason)),
            Outcome::Headless => Err(DesktopError::Unavailable(
                "no display found. Run inside a graphical session".into(),
            )),
        }
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(Win32Desktop::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(MacDesktop::new()?))
    }
}

fn ctrl_v() -> Vec<String> {
    vec!["Ctrl".into(), "v".into()]
}

/// Quartz needs an explicit click count on the event for a multi-click.
#[cfg(feature = "byok")]
pub(crate) const SUPPORTS_SAMPLED_MULTI_CLICK: bool = !cfg!(target_os = "macos");

/// Primary modifier and the browser history shortcuts for this desktop.
#[cfg(feature = "byok")]
pub(crate) const BROWSER_SHORTCUTS: (&str, [&str; 2], [&str; 2]) = if cfg!(target_os = "macos") {
    ("Cmd", ["Cmd", "["], ["Cmd", "]"])
} else {
    ("Ctrl", ["Alt", "Left"], ["Alt", "Right"])
};

/// Single canonical pointer movement policy shared with `cua-contract` and
/// `cua-brain::skydive::dispatcher` (H04: single source of truth, zero mirror).
pub use cua_contract::CursorMotionPolicy;

/// Authoritative input execution events emitted by `driver.rs` at the exact
/// instant each OS input succeeds (H06: real prefix, per-press clicks, drag
/// lifecycle, and cross-request button release).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverFeedbackEvent {
    ClickPress {
        pixel: (i32, i32),
        button: MouseButton,
    },
    Button {
        pixel: Option<(i32, i32)>,
        button: MouseButton,
        pressed: bool,
    },
    DragStart {
        pixel: (i32, i32),
        button: MouseButton,
    },
    DragMove {
        pixel: (i32, i32),
        button: MouseButton,
    },
    DragEnd {
        pixel: (i32, i32),
        button: MouseButton,
    },
}

/// Passive read-only capture for a physical ROI rectangle.
///
/// `observation.bounds` preserves the full target monitor/desktop coordinate
/// space while `observation.frame` holds only the pixels inside `captured_roi`
/// (which equals `observation.bounds` on backends that fall back to full capture).
/// Never inserted into `SharedSourceFramePool` or foreground action history.
#[derive(Clone, Debug)]
pub struct PassiveRoiCapture {
    pub observation: Observation,
    pub captured_roi: Rect,
}

pub trait DesktopBackend: Send + Sync {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>>;

    /// Capture a HUD-excluded frame without mutating the 16-slot observation pool
    /// or incrementing the foreground observation sequence.
    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.observe(request)
    }

    /// Passive read-only physical ROI capture that forwards `roi` directly to
    /// the OS capture primitive when supported so callers do not BitBlt an entire
    /// 4K/multi-monitor desktop only to discard 98% of its pixels.
    fn observe_passive_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> BoxFuture<'_, Result<PassiveRoiCapture, DesktopError>> {
        Box::pin(async move {
            let obs = self.observe_passive(request).await?;
            crate::frame::validate_roi(obs.bounds, roi)
                .map_err(|err| DesktopError::InvalidInput(err.to_string()))?;
            let captured_roi = obs.bounds;
            Ok(PassiveRoiCapture {
                observation: obs,
                captured_roi,
            })
        })
    }

    /// True when this backend guarantees every captured pixel has `alpha = 255`
    /// (for example Win32 GDI `Dib::capture`), allowing resize paths to skip a
    /// full-frame transparency scan.
    fn captures_opaque_frames(&self) -> bool {
        false
    }

    /// Lightweight display topology and pointer query without capturing pixels.
    /// Backends that do not implement fast enumeration fall back to `observe_passive`.
    fn display_topology(&self) -> BoxFuture<'_, Result<cua_contract::DisplayTopology, DesktopError>> {
        Box::pin(async move {
            let obs = self.observe_passive(CaptureRequest::default()).await?;
            let topology_hash = crate::frame::topology_hash(
                &obs.monitors,
                (obs.bounds.width, obs.bounds.height),
                (obs.bounds.width, obs.bounds.height),
            );
            Ok(cua_contract::DisplayTopology {
                bounds: obs.bounds,
                monitors: obs.monitors,
                pointer: obs.pointer,
                topology_hash,
            })
        })
    }

    /// True when this backend supports two-phase off-queue staging (`capture_staged`
    /// followed by atomic owner-side `commit_staged`) so active observation capture
    /// never blocks the serialized action queue and never mutates pool/history if
    /// cancelled before commit.
    fn supports_staged_observe(&self) -> bool {
        false
    }

    /// Capture and pre-hash an observation off the action queue without assigning
    /// an observation ID or mutating pool/history.
    fn capture_staged(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<StagedObservation, DesktopError>> {
        let monitor_id = request.monitor_id.clone();
        Box::pin(async move {
            let obs = self.observe_passive(request).await?;
            let native_arc = Arc::clone(&obs.frame);
            let source_digest = xxhash_rust::xxh3::xxh3_128(native_arc.as_raw());
            Ok(StagedObservation {
                captured_at: obs.captured_at,
                bounds: obs.bounds,
                native_frame: native_arc,
                delivered_frame: obs.frame,
                source_digest,
                monitor_id,
                monitors: obs.monitors,
                active_window: obs.active_window,
                pointer: obs.pointer,
            })
        })
    }

    /// Atomically publish a staged observation into the backend's sequence,
    /// source-frame pool, and history after owner boundary validation passes.
    fn commit_staged(&self, _staged: StagedObservation) -> Result<Observation, DesktopError> {
        Err(DesktopError::Backend(
            "staged observation commit is not supported by this backend".into(),
        ))
    }

    /// Fast, non-capturing foreground window handle hint used to overlap bounded
    /// accessibility sampling with native screen capture. Callers always re-verify
    /// exact active-window identity once capture finishes before reusing the result.
    fn foreground_window_id_hint(&self) -> Option<String> {
        None
    }

    /// Resolve points against the named observation. Reject stale geometry and
    /// release held inputs on cancellation or failure.
    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>>;

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: crate::control::ActionPacing,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let _ = pacing;
        self.apply(observation_id, primitive, cancellation_token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    /// [`Self::events`] for a listener that acts on `hotkeys`. While the stream
    /// lives, a backend that can keeps the key that completes one of them from the
    /// program in front.
    fn events_claiming(&self, hotkeys: Arc<HotkeyClaims>) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        let _ = hotkeys;
        self.events()
    }
    /// Whether the OS lets this process watch physical input. `None` when the
    /// platform has no such permission.
    fn input_monitoring_permission(&self) -> Option<bool> {
        None
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>>;
    fn capabilities(&self) -> Capabilities;
    /// Whether this backend can direct desktop input to a target window or
    /// isolated session without using shared foreground input injection.
    ///
    /// Backends that rely on shared foreground injection (`SendInput`, Quartz
    /// global pointer/keyboard, XTest) return `false`, causing
    /// `OperationMode::BackgroundStrict` writes to fail closed.
    fn supports_background_input(&self) -> bool {
        false
    }
    /// Native shortcut for pasting the current clipboard contents.
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// Name of the capture helper, when one is used, for diagnostics.
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    /// Visible top-level windows available for `focus_window` ranking.
    /// Returns `Ok(None)` when the backend does not support window enumeration.
    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(async { Ok(None) })
    }
    /// Activate a window previously returned by `list_windows` by exact ID.
    /// Returns `Ok(false)` when direct window-ID activation is unavailable.
    fn focus_window_by_id(&self, _id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        Box::pin(async { Ok(false) })
    }
    /// Shared 16-slot undownsampled source frame pool owned by this backend's `DesktopCore`.
    fn source_frame_pool(&self) -> Option<Arc<crate::frame::SharedSourceFramePool>> {
        None
    }
    /// Snapshot of own inputs currently held down by this desktop backend.
    fn held_inputs(&self) -> cua_contract::HeldInputs {
        cua_contract::HeldInputs::default()
    }
    /// Trusted foreground app name and focused password-control status for
    /// input-feedback privacy masking and per-app muting (H01).
    ///
    /// Returns `(app_name, is_password_known)`:
    /// - `Some(true)`: focused control is confirmed to be a password field.
    /// - `Some(false)`: focused control is confirmed NOT to be a password field.
    /// - `None`: focus security could not be verified (callers fail-safe mask text).
    fn foreground_input_context(&self) -> (Option<String>, Option<bool>) {
        (None, None)
    }
    /// Whether [`Self::foreground_input_context`] can tell password fields from
    /// ordinary ones on this machine right now.
    fn detects_password_focus(&self) -> bool {
        false
    }
    /// Sample a bounded, password-redacted accessibility summary for the target
    /// (or current foreground) window using the platform's persistent a11y host.
    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        _max_nodes: u32,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        Box::pin(async {
            cua_contract::AxSummary {
                status: cua_contract::AxStatus::Unavailable,
                detail: Some("Accessibility provider is unavailable on this desktop backend".into()),
                ..Default::default()
            }
        })
    }

    /// Sample a bounded accessibility summary pushing both `max_nodes` and
    /// optional `max_depth` into the native traversal budget.
    fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        _max_depth: Option<u32>,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        self.accessibility_summary(window_id, max_nodes)
    }

    /// Sample a bounded accessibility summary honoring the full resolved
    /// [`cua_contract::EffectiveA11yConfig`] (depth, nodes, text cap, timeout).
    fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> BoxFuture<'_, cua_contract::AxSummary> {
        self.accessibility_summary_bounded(window_id, config.max_nodes, Some(config.max_depth))
    }
}

/// Off-queue captured desktop frame ready for atomic owner-validated commit.
#[derive(Clone, Debug)]
pub struct StagedObservation {
    pub captured_at: Instant,
    pub bounds: Rect,
    /// Full-resolution source raster retained for same-frame HD zoom pool insertion.
    pub native_frame: Arc<RgbaImage>,
    /// Delivered raster (may equal `native_frame` when no downscale was requested).
    pub delivered_frame: Arc<RgbaImage>,
    /// Pre-computed `xxh3_128` digest of `native_frame` so commit stays lock-minimal.
    pub source_digest: u128,
    pub monitor_id: Option<String>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    pub pointer: Option<PointerState>,
}

pub use cua_contract::{
    Capabilities, CaptureRequest, InterventionCapability, InterventionSource, MonitorInfo,
    MouseButton, NormPoint, PointerState, Primitive, Rect, WindowInfo,
};

#[derive(Clone, Debug)]
pub struct Observation {
    pub observation_id: u64,
    pub captured_at: Instant,
    pub bounds: Rect,
    pub frame: Arc<RgbaImage>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    /// None when the pointer is outside the captured region.
    pub pointer: Option<PointerState>,
}

/// Capture identity and source geometry survive eviction of the raster.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationMeta {
    pub observation_id: u64,
    pub captured_at: Instant,
    pub bounds: Rect,
    pub frame_size: (u32, u32),
    /// None denotes a virtual desktop capture, even on a single display.
    pub monitor_id: Option<String>,
    pub monitors: Vec<MonitorInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    Physical,
    Synthetic,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputEvent {
    pub source: InputSource,
    /// Local receipt time, used for takeover and never projected from a device clock.
    pub at: Instant,
    /// Wrapping server clock for intervals between input events only.
    pub server_time_ms: Option<u32>,
    pub kind: InputKind,
}

impl InputEvent {
    pub(crate) fn interval_since(&self, earlier: &Self) -> Option<std::time::Duration> {
        match (self.server_time_ms, earlier.server_time_ms) {
            (Some(now), Some(then)) => Some(std::time::Duration::from_millis(
                now.wrapping_sub(then).into(),
            )),
            _ => self.at.checked_duration_since(earlier.at),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputKind {
    /// Relative displacement in physical pixels.
    Motion {
        dx: f64,
        dy: f64,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        /// The interactive overlay handles its own clicks during review.
        on_overlay: bool,
    },
    Scroll {
        delta: i32,
    },
    Key {
        key: String,
        pressed: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub observation_id: u64,
    pub started_at: Instant,
    pub completed_at: Instant,
}

#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("Desktop unavailable: {0}")]
    Unavailable(String),
    #[error("Observation {0} no longer matches the display geometry")]
    StaleObservation(u64),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Desktop operation cancelled")]
    Cancelled,
    #[error("Desktop operation failed: {0}")]
    Backend(String),
}

impl From<cua_contract::ContractError> for DesktopError {
    fn from(error: cua_contract::ContractError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}
