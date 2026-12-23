// Ported from upstream agent-sh/computer-use-linux (src/remote_desktop.rs:63-199,2557-2766)
//! Remote Desktop portal input routing and resilient input-session state.
//!
//! The pure contracts in the first half of this module carry no OS or async
//! dependencies and compile on every host. The Linux Wayland portal adapter
//! below is gated to `cfg(all(target_os = "linux", feature = "wayland"))` and
//! speaks the `org.freedesktop.portal.RemoteDesktop` D-Bus interface through
//! the workspace's `zbus` dependency.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Linux evdev button codes used by the portal and EIS pointer routes.
pub const BTN_LEFT: i32 = 0x110;
pub const BTN_RIGHT: i32 = 0x111;
pub const BTN_MIDDLE: i32 = 0x112;

/// Portal pointer axis identifiers.
pub const AXIS_VERTICAL: u32 = 0;
pub const AXIS_HORIZONTAL: u32 = 1;

/// The portal request a refusal came from. Only `CreateSession` precedes every
/// consent dialog, so only its response code 2 means that no backend serves the
/// request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortalStep {
    CreateSession,
    SelectDevices,
    SelectSources,
    Start,
}

impl PortalStep {
    pub fn name(self) -> &'static str {
        match self {
            Self::CreateSession => "RemoteDesktop CreateSession",
            Self::SelectDevices => "RemoteDesktop SelectDevices",
            Self::SelectSources => "ScreenCast SelectSources",
            Self::Start => "RemoteDesktop Start",
        }
    }
}

/// Why a portal request returned without success. The `Response` signal's code
/// is 1 when the user cancelled the portal dialog and 2 for every other
/// refusal, such as a portal that exports RemoteDesktop without a backend that
/// serves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortalRefusal {
    Cancelled,
    Failed { step: PortalStep },
}

impl PortalRefusal {
    /// Classify a portal `Response` code. Code 0 is success and is not a
    /// refusal; any non-zero code other than 1 becomes `Failed { step }`.
    pub fn from_response_code(step: PortalStep, response_code: u32) -> Self {
        match response_code {
            1 => Self::Cancelled,
            _ => Self::Failed { step },
        }
    }

    /// Whether the request failed before any consent dialog could have run,
    /// where response code 2 means that no backend serves the request.
    pub fn failed_before_dialog(self) -> bool {
        matches!(
            self,
            Self::Failed {
                step: PortalStep::CreateSession
            }
        )
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Cancelled => "was cancelled in the portal dialog",
            Self::Failed { .. } => "ended without success",
        }
    }
}

impl std::fmt::Display for PortalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.describe())
    }
}

impl std::error::Error for PortalRefusal {}

/// Devices selectable through the RemoteDesktop portal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Keyboard,
    Pointer,
}

/// Which transport a portal input session uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRouteDecision {
    Eis,
    PortalDbus,
}

/// One monitor stream shared by the remote desktop session.
#[derive(Debug, Clone, PartialEq)]
pub struct PortalStreamSpec {
    pub node_id: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
    /// Stream pixels per logical pixel for `NotifyPointerMotionAbsolute`.
    /// mutter divides stream coordinates by the monitor scale when its stage
    /// views are scaled, so a logical point must be multiplied back; 1.0
    /// everywhere else.
    pub pixel_scale: f64,
}

/// Whether `raw` contains `needle` as one of its `:`, `;` or `,` separated
/// desktop tokens, compared case-insensitively.
pub fn env_token_contains(raw: Option<&str>, needle: &str) -> bool {
    raw.map(|value| {
        value
            .split([':', ';', ','])
            .any(|part| part.trim().eq_ignore_ascii_case(needle))
    })
    .unwrap_or(false)
}

/// Whether the session should try `ConnectToEIS` for `kind`.
///
/// COSMIC always tries EIS. GNOME only tries EIS for the pointer when the
/// caller opted into the GNOME pointer workaround; keyboard sessions stay on
/// D-Bus because older EIS peers lack text devices.
pub fn should_try_eis(xdg_current_desktop: Option<&str>, kind: DeviceKind, try_gnome_pointer: bool) -> bool {
    let gnome_pointer =
        try_gnome_pointer && matches!(kind, DeviceKind::Pointer) && env_token_contains(xdg_current_desktop, "gnome");
    env_token_contains(xdg_current_desktop, "cosmic") || gnome_pointer
}

/// Classify a `ConnectToEIS` failure and decide whether the approved session
/// should stay on the D-Bus route.
///
/// `UnknownMethod`, `NotSupported`, and `org.freedesktop.portal.Error.NotSupported`
/// always fall back. For a GNOME pointer attempt, any other definitive
/// D-Bus method error also falls back because the approved session remains
/// usable on D-Bus; non-method failures (timeouts, transport loss) do not.
pub fn is_eis_fallback_dbus_error(error_name: &str, gnome_pointer: bool) -> bool {
    if matches!(
        error_name,
        "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.NotSupported"
            | "org.freedesktop.portal.Error.NotSupported"
    ) {
        return true;
    }
    gnome_pointer && !error_name.is_empty()
}

/// Map a stream-pixel point to global logical coordinates for an EIS pointer.
///
/// Requires the stream's global position and a positive, finite pixel scale;
/// returns `Err` instead of guessing an origin.
pub fn map_stream_to_eis_logical(stream: &PortalStreamSpec, x: f64, y: f64) -> Result<(f64, f64), String> {
    let (origin_x, origin_y) = stream
        .position
        .ok_or_else(|| "EIS pointer stream has no global position".to_owned())?;
    if !stream.pixel_scale.is_finite() || stream.pixel_scale <= 0.0 {
        return Err(format!(
            "EIS pointer stream has invalid pixel_scale {}",
            stream.pixel_scale
        ));
    }
    if !x.is_finite() || !y.is_finite() {
        return Err(format!("EIS pointer coordinates are not finite: ({x}, {y})"));
    }
    Ok((
        f64::from(origin_x) + x / stream.pixel_scale,
        f64::from(origin_y) + y / stream.pixel_scale,
    ))
}

/// Inverse of [`map_stream_to_eis_logical`] for the D-Bus
/// `NotifyPointerMotionAbsolute` call: a global logical point becomes
/// stream-local pixels for the stream that contains it.
pub fn map_logical_to_stream(stream: &PortalStreamSpec, x: f64, y: f64) -> Result<(f64, f64), String> {
    let (origin_x, origin_y) = stream
        .position
        .ok_or_else(|| "portal stream has no global position".to_owned())?;
    let (width, height) = stream
        .size
        .ok_or_else(|| "portal stream has no logical size".to_owned())?;
    if width <= 0 || height <= 0 {
        return Err(format!("portal stream has invalid logical size {width}x{height}"));
    }
    if !stream.pixel_scale.is_finite() || stream.pixel_scale <= 0.0 {
        return Err(format!("portal stream has invalid pixel_scale {}", stream.pixel_scale));
    }
    if !x.is_finite() || !y.is_finite() {
        return Err(format!("portal pointer coordinates are not finite: ({x}, {y})"));
    }
    let local_x = (x - f64::from(origin_x)).clamp(0.0, f64::from(width - 1));
    let local_y = (y - f64::from(origin_y)).clamp(0.0, f64::from(height - 1));
    Ok((local_x * stream.pixel_scale, local_y * stream.pixel_scale))
}

/// Select the shared stream whose logical rectangle contains `(x, y)`.
pub fn select_stream(streams: &[PortalStreamSpec], x: f64, y: f64) -> Option<&PortalStreamSpec> {
    streams.iter().find(|stream| {
        let (Some((origin_x, origin_y)), Some((width, height))) = (stream.position, stream.size) else {
            return false;
        };
        width > 0
            && height > 0
            && x >= f64::from(origin_x)
            && y >= f64::from(origin_y)
            && x < f64::from(origin_x) + f64::from(width)
            && y < f64::from(origin_y) + f64::from(height)
    })
}

/// Choose the transport for a portal input session.
pub fn route_decision(
    xdg_current_desktop: Option<&str>,
    kind: DeviceKind,
    try_gnome_pointer: bool,
    eis_available: bool,
) -> InputRouteDecision {
    if eis_available && should_try_eis(xdg_current_desktop, kind, try_gnome_pointer) {
        InputRouteDecision::Eis
    } else {
        InputRouteDecision::PortalDbus
    }
}

/// One input release planned during fail-closed cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalInputAction {
    PointerButtonRelease(i32),
    KeysymRelease(i32),
}

/// An input currently held down through a portal session, in the order it was
/// pressed. Button and keyboard entries share one ledger so cleanup releases
/// them in true cross-device reverse press order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldPortalInput {
    PointerButton(i32),
    Keysym(i32),
}

impl std::fmt::Display for HeldPortalInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PointerButton(button) => write!(f, "pointer button {button}"),
            Self::Keysym(keysym) => write!(f, "keysym 0x{keysym:x}"),
        }
    }
}

/// A release that failed during cleanup. The input stays in the held ledger
/// for a later retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFailure {
    pub input: HeldPortalInput,
    pub error: String,
}

impl std::fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.input, self.error)
    }
}

/// Result of a failed fail-closed cleanup attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalCleanupError {
    pub failures: Vec<CleanupFailure>,
    pub remaining_held: Vec<HeldPortalInput>,
}

impl std::fmt::Display for PortalCleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to release {} held portal input(s); {} input(s) remain held",
            self.failures.len(),
            self.remaining_held.len()
        )?;
        for failure in &self.failures {
            write!(f, "; {failure}")?;
        }
        if self.failures.is_empty() {
            for input in &self.remaining_held {
                write!(f, "; {input}")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for PortalCleanupError {}

/// Tracks what a portal input session is allowed to send and which buttons and
/// keys are currently held.
///
/// Revocation is deliberately immediate: once [`revoke`](Self::revoke) runs,
/// both readiness gates and every record call fail closed, so no further
/// input can be delivered through the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalInputSessionState {
    pub valid: bool,
    pub route: InputRouteDecision,
    pub keyboard_granted: bool,
    pub pointer_granted: bool,
    /// Derived button view kept in sync with `held_inputs` for the existing
    /// slice-based getter contract.
    pub held_buttons: Vec<i32>,
    /// Derived keysym view kept in sync with `held_inputs`.
    pub held_keysyms: Vec<i32>,
    /// Canonical mixed-device press ledger in true press order.
    pub held_inputs: Vec<HeldPortalInput>,
    cleanup_failures: Vec<CleanupFailure>,
}

impl PortalInputSessionState {
    pub fn new(route: InputRouteDecision, keyboard_granted: bool, pointer_granted: bool) -> Self {
        Self {
            valid: true,
            route,
            keyboard_granted,
            pointer_granted,
            held_buttons: Vec::new(),
            held_keysyms: Vec::new(),
            held_inputs: Vec::new(),
            cleanup_failures: Vec::new(),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.valid
    }

    pub fn route(&self) -> InputRouteDecision {
        self.route
    }

    pub fn keyboard_granted(&self) -> bool {
        self.keyboard_granted
    }

    pub fn pointer_granted(&self) -> bool {
        self.pointer_granted
    }

    pub fn held_buttons(&self) -> &[i32] {
        &self.held_buttons
    }

    pub fn held_keysyms(&self) -> &[i32] {
        &self.held_keysyms
    }

    /// The held inputs in true press order across pointer and keyboard.
    pub fn held_inputs(&self) -> &[HeldPortalInput] {
        &self.held_inputs
    }

    /// Failures recorded by the most recent cleanup attempts.
    pub fn last_cleanup_failures(&self) -> &[CleanupFailure] {
        &self.cleanup_failures
    }

    pub fn record_cleanup_failure(&mut self, failure: CleanupFailure) {
        self.cleanup_failures.push(failure);
    }

    pub fn clear_cleanup_failures(&mut self) {
        self.cleanup_failures.clear();
    }

    fn sync_held_views(&mut self) {
        self.held_buttons = self
            .held_inputs
            .iter()
            .filter_map(|input| match input {
                HeldPortalInput::PointerButton(button) => Some(*button),
                HeldPortalInput::Keysym(_) => None,
            })
            .collect();
        self.held_keysyms = self
            .held_inputs
            .iter()
            .filter_map(|input| match input {
                HeldPortalInput::PointerButton(_) => None,
                HeldPortalInput::Keysym(keysym) => Some(*keysym),
            })
            .collect();
    }

    /// Record an input that was successfully delivered to the compositor,
    /// even if the session was revoked while the call was in flight. Cleanup
    /// must still know about physically held inputs.
    fn note_held_sent(&mut self, input: HeldPortalInput) {
        if !self.held_inputs.contains(&input) {
            self.held_inputs.push(input);
            self.sync_held_views();
        }
    }

    /// Forget an input after its release succeeded.
    fn forget_held(&mut self, input: HeldPortalInput) {
        let before = self.held_inputs.len();
        self.held_inputs.retain(|held| *held != input);
        if self.held_inputs.len() != before {
            self.sync_held_views();
        }
    }

    /// Revoke the session. Held inputs stay recorded so cleanup can see what
    /// was down, but no readiness gate or record call may succeed afterwards.
    pub fn revoke(&mut self) {
        self.valid = false;
    }

    /// Fail-closed pointer gate: rejected when revoked or when no pointer
    /// device was granted.
    pub fn ensure_pointer_ready(&self) -> Result<(), String> {
        if !self.valid {
            return Err("remote desktop portal pointer session is no longer valid".to_owned());
        }
        if !self.pointer_granted {
            return Err("remote desktop portal pointer device was not granted".to_owned());
        }
        Ok(())
    }

    /// Fail-closed keyboard gate: rejected when revoked or when no keyboard
    /// device was granted.
    pub fn ensure_keyboard_ready(&self) -> Result<(), String> {
        if !self.valid {
            return Err("remote desktop portal keyboard session is no longer valid".to_owned());
        }
        if !self.keyboard_granted {
            return Err("remote desktop portal keyboard device was not granted".to_owned());
        }
        Ok(())
    }

    /// Record a pointer button transition. Pressing an already held button is
    /// idempotent; releasing a button that is not held is a no-op.
    pub fn record_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
        self.ensure_pointer_ready()?;
        let input = HeldPortalInput::PointerButton(button);
        if pressed {
            self.note_held_sent(input);
        } else {
            self.forget_held(input);
        }
        Ok(())
    }

    /// Record a keysym transition. Pressing an already held keysym is
    /// idempotent; releasing a keysym that is not held is a no-op.
    pub fn record_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
        self.ensure_keyboard_ready()?;
        let input = HeldPortalInput::Keysym(keysym);
        if pressed {
            self.note_held_sent(input);
        } else {
            self.forget_held(input);
        }
        Ok(())
    }

    /// Plan releases for every held input in true reverse press order across
    /// pointer buttons and keyboard keysyms, and clear the ledger. Planning
    /// never sends input; callers still gate delivery on the session being
    /// valid.
    pub fn plan_release_all(&mut self) -> Vec<PortalInputAction> {
        let mut actions = Vec::with_capacity(self.held_inputs.len());
        while let Some(input) = self.held_inputs.pop() {
            actions.push(match input {
                HeldPortalInput::PointerButton(button) => PortalInputAction::PointerButtonRelease(button),
                HeldPortalInput::Keysym(keysym) => PortalInputAction::KeysymRelease(keysym),
            });
        }
        self.sync_held_views();
        actions
    }
}

/// Synchronous sink used to deliver portal input during cancellable text entry
/// and fail-closed cleanup.
pub trait PortalInputSink {
    fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String>;
    fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String>;
}

/// Delivery progress for [`type_text_cancellable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalTextReport {
    pub delivered_chars: usize,
    pub total_chars: usize,
}

/// Typed outcome of [`type_text_cancellable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalTextError {
    Cancelled {
        delivered_chars: usize,
        total_chars: usize,
        cleanup_failures: Vec<CleanupFailure>,
    },
    Unavailable {
        reason: String,
        delivered_chars: usize,
        total_chars: usize,
    },
    DispatchFailed {
        reason: String,
        delivered_chars: usize,
        total_chars: usize,
        cleanup_failures: Vec<CleanupFailure>,
    },
}

impl std::fmt::Display for PortalTextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures,
            } => {
                write!(
                    f,
                    "portal text input was cancelled after {delivered_chars}/{total_chars} characters"
                )?;
                write_cleanup_failures(f, cleanup_failures)
            }
            Self::Unavailable {
                reason,
                delivered_chars,
                total_chars,
            } => write!(
                f,
                "portal text input unavailable after {delivered_chars}/{total_chars} characters: {reason}"
            ),
            Self::DispatchFailed {
                reason,
                delivered_chars,
                total_chars,
                cleanup_failures,
            } => {
                write!(
                    f,
                    "portal text input failed after {delivered_chars}/{total_chars} characters: {reason}"
                )?;
                write_cleanup_failures(f, cleanup_failures)
            }
        }
    }
}

impl std::error::Error for PortalTextError {}

fn write_cleanup_failures(f: &mut std::fmt::Formatter<'_>, cleanup_failures: &[CleanupFailure]) -> std::fmt::Result {
    if cleanup_failures.is_empty() {
        return Ok(());
    }
    write!(f, " ({} cleanup failure(s)", cleanup_failures.len())?;
    for failure in cleanup_failures {
        write!(f, "; {failure}")?;
    }
    f.write_str(")")
}

/// Type `text` one character at a time with a cooperative cancellation check
/// before every press. Each successfully pressed character is always released
/// in a pair before returning; a failed release keeps that keysym in the held
/// ledger and records a cleanup failure for a later [`release_all_with_sink`]
/// retry.
pub fn type_text_cancellable(
    state: &Arc<Mutex<PortalInputSessionState>>,
    sink: &mut impl PortalInputSink,
    text: &str,
    cancelled: &AtomicBool,
) -> Result<PortalTextReport, PortalTextError> {
    let total_chars = text.chars().count();
    let mut delivered_chars = 0usize;
    let mut cleanup_failures = Vec::new();
    for ch in text.chars() {
        if cancelled.load(Ordering::Acquire) {
            return Err(PortalTextError::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures: cleanup_failures.clone(),
            });
        }
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(reason) = guard.ensure_keyboard_ready() {
                return Err(PortalTextError::Unavailable {
                    reason,
                    delivered_chars,
                    total_chars,
                });
            }
        }
        let keysym = keysym_for_char(ch);
        let input = HeldPortalInput::Keysym(keysym);
        if let Err(reason) = sink.send_keyboard_keysym(keysym, true) {
            return Err(PortalTextError::DispatchFailed {
                reason,
                delivered_chars,
                total_chars,
                cleanup_failures: cleanup_failures.clone(),
            });
        }
        {
            let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.note_held_sent(input);
        }
        if let Err(error) = sink.send_keyboard_keysym(keysym, false) {
            let failure = CleanupFailure {
                input,
                error: error.clone(),
            };
            {
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.record_cleanup_failure(failure.clone());
            }
            cleanup_failures.push(failure);
            if cancelled.load(Ordering::Acquire) {
                return Err(PortalTextError::Cancelled {
                    delivered_chars,
                    total_chars,
                    cleanup_failures,
                });
            }
            return Err(PortalTextError::DispatchFailed {
                reason: error,
                delivered_chars,
                total_chars,
                cleanup_failures,
            });
        }
        {
            let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.forget_held(input);
        }
        delivered_chars += 1;
        if cancelled.load(Ordering::Acquire) {
            return Err(PortalTextError::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures,
            });
        }
    }
    Ok(PortalTextReport {
        delivered_chars,
        total_chars,
    })
}

/// Release every held portal input in true reverse press order through `sink`.
///
/// A revoked session fails closed without sending anything and keeps its
/// ledger. Failed releases stay in the ledger, are recorded on the session
/// state, and are returned in [`PortalCleanupError`] so a later call can retry.
pub fn release_all_with_sink(
    state: &Arc<Mutex<PortalInputSessionState>>,
    sink: &mut impl PortalInputSink,
) -> Result<(), PortalCleanupError> {
    let held_snapshot = {
        let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.is_valid() {
            let remaining_held = guard.held_inputs().to_vec();
            let error = "remote desktop portal session is no longer valid".to_owned();
            let failures: Vec<CleanupFailure> = remaining_held
                .iter()
                .map(|input| CleanupFailure {
                    input: *input,
                    error: error.clone(),
                })
                .collect();
            for failure in &failures {
                guard.record_cleanup_failure(failure.clone());
            }
            return Err(PortalCleanupError {
                failures,
                remaining_held,
            });
        }
        guard.held_inputs().to_vec()
    };
    let mut failures = Vec::new();
    for input in held_snapshot.into_iter().rev() {
        let (still_held, valid) = {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            (guard.held_inputs().contains(&input), guard.is_valid())
        };
        if !still_held {
            continue;
        }
        if !valid {
            let failure = CleanupFailure {
                input,
                error: "remote desktop portal session is no longer valid".to_owned(),
            };
            let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.record_cleanup_failure(failure.clone());
            failures.push(failure);
            continue;
        }
        let result = match input {
            HeldPortalInput::PointerButton(button) => sink.send_pointer_button(button, false),
            HeldPortalInput::Keysym(keysym) => sink.send_keyboard_keysym(keysym, false),
        };
        match result {
            Ok(()) => {
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.forget_held(input);
            }
            Err(error) => {
                let failure = CleanupFailure { input, error };
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.record_cleanup_failure(failure.clone());
                failures.push(failure);
            }
        }
    }
    let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if failures.is_empty() {
        guard.clear_cleanup_failures();
        Ok(())
    } else {
        Err(PortalCleanupError {
            failures,
            remaining_held: guard.held_inputs().to_vec(),
        })
    }
}

/// Geometry of one capture surface in physical capture pixels and, when known,
/// its logical desktop rectangle.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSurfaceMapping {
    pub id: String,
    pub portal_node_id: Option<u32>,
    pub physical_origin: (i32, i32),
    pub physical_size: (u32, u32),
    pub logical_origin: Option<(i32, i32)>,
    pub logical_size: Option<(i32, i32)>,
}

/// Resolved pointer target bound to one portal stream.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPortalPointerTarget {
    pub node_id: u32,
    pub global_logical: (f64, f64),
    pub stream_local: (f64, f64),
}

/// Map a physical capture pixel to global logical coordinates and bind it to
/// exactly one shared portal stream.
///
/// Every step fails closed: an unknown capture surface, a missing logical
/// mapping, overlapping surfaces, or an absent/ambiguous stream all return an
/// error instead of guessing.
pub fn resolve_capture_point_to_portal_stream(
    surfaces: &[CaptureSurfaceMapping],
    streams: &[PortalStreamSpec],
    x: i32,
    y: i32,
) -> Result<ResolvedPortalPointerTarget, String> {
    let matches: Vec<&CaptureSurfaceMapping> = surfaces
        .iter()
        .filter(|surface| {
            let width = i64::from(surface.physical_size.0);
            let height = i64::from(surface.physical_size.1);
            if width <= 0 || height <= 0 {
                return false;
            }
            let origin_x = i64::from(surface.physical_origin.0);
            let origin_y = i64::from(surface.physical_origin.1);
            let point_x = i64::from(x);
            let point_y = i64::from(y);
            origin_x <= point_x && point_x < origin_x + width && origin_y <= point_y && point_y < origin_y + height
        })
        .collect();
    let surface = match matches.as_slice() {
        [] => {
            return Err(format!(
                "physical capture point ({x}, {y}) is outside every capture surface"
            ));
        }
        [surface] => *surface,
        many => {
            return Err(format!(
                "physical capture point ({x}, {y}) lies in {} overlapping capture surfaces; refusing ambiguous portal pointer target",
                many.len()
            ));
        }
    };
    if surface.physical_size.0 == 0 || surface.physical_size.1 == 0 {
        return Err(format!(
            "capture surface {} has invalid physical size {}x{}",
            surface.id, surface.physical_size.0, surface.physical_size.1
        ));
    }
    let (logical_x, logical_y) = surface.logical_origin.ok_or_else(|| {
        format!(
            "capture surface {} has no logical origin; refusing to guess portal coordinates",
            surface.id
        )
    })?;
    let (logical_width, logical_height) = surface.logical_size.ok_or_else(|| {
        format!(
            "capture surface {} has no logical size; refusing to guess portal coordinates",
            surface.id
        )
    })?;
    if logical_width <= 0 || logical_height <= 0 {
        return Err(format!(
            "capture surface {} has invalid logical size {logical_width}x{logical_height}",
            surface.id
        ));
    }
    let scale_x = f64::from(surface.physical_size.0) / f64::from(logical_width);
    let scale_y = f64::from(surface.physical_size.1) / f64::from(logical_height);
    if !scale_x.is_finite() || scale_x <= 0.0 || !scale_y.is_finite() || scale_y <= 0.0 {
        return Err(format!(
            "capture surface {} has invalid physical/logical scale ({scale_x}, {scale_y})",
            surface.id
        ));
    }
    let offset_x = (i64::from(x) - i64::from(surface.physical_origin.0)) as f64;
    let offset_y = (i64::from(y) - i64::from(surface.physical_origin.1)) as f64;
    let global_x = f64::from(logical_x) + offset_x / scale_x;
    let global_y = f64::from(logical_y) + offset_y / scale_y;
    if !global_x.is_finite() || !global_y.is_finite() {
        return Err(format!(
            "capture surface {} produced non-finite logical point ({global_x}, {global_y})",
            surface.id
        ));
    }
    let expected_origin = Some((logical_x, logical_y));
    let expected_size = Some((logical_width, logical_height));
    let matched_stream = if let Some(node_id) = surface.portal_node_id
        && let Some(stream) = streams.iter().find(|stream| stream.node_id == node_id)
    {
        if stream.position != expected_origin || stream.size != expected_size {
            return Err(format!(
                "portal stream {node_id} position {:?} size {:?} does not match capture surface {} logical geometry ({logical_x}, {logical_y}) {logical_width}x{logical_height}",
                stream.position, stream.size, surface.id
            ));
        }
        stream
    } else {
        let mut matching = streams
            .iter()
            .filter(|stream| stream.position == expected_origin && stream.size == expected_size);
        let stream = matching.next().ok_or_else(|| {
            format!(
                "no portal stream matches capture surface {} logical geometry ({logical_x}, {logical_y}) {logical_width}x{logical_height}",
                surface.id
            )
        })?;
        if matching.next().is_some() {
            return Err(format!(
                "multiple portal streams match capture surface {} logical geometry ({logical_x}, {logical_y}) {logical_width}x{logical_height}; refusing ambiguous pointer target",
                surface.id
            ));
        }
        stream
    };
    let stream_local = map_logical_to_stream(matched_stream, global_x, global_y)?;
    Ok(ResolvedPortalPointerTarget {
        node_id: matched_stream.node_id,
        global_logical: (global_x, global_y),
        stream_local,
    })
}

/// Resolve and dispatch a physical capture-point pointer move after checking
/// the session's pointer readiness. `send_motion` is never called when
/// readiness or mapping fails.
pub fn dispatch_pointer_move_from_capture(
    state: &Arc<Mutex<PortalInputSessionState>>,
    surfaces: &[CaptureSurfaceMapping],
    streams: &[PortalStreamSpec],
    x: i32,
    y: i32,
    send_motion: impl FnOnce(u32, f64, f64) -> Result<(), String>,
) -> Result<ResolvedPortalPointerTarget, String> {
    {
        let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.ensure_pointer_ready()?;
    }
    let target = resolve_capture_point_to_portal_stream(surfaces, streams, x, y)?;
    send_motion(target.node_id, target.stream_local.0, target.stream_local.1)?;
    Ok(target)
}

/// Map a single character to its XKB keysym for portal keyboard injection.
pub fn keysym_for_char(ch: char) -> i32 {
    match ch {
        '\r' | '\n' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        ' '..='~' | '\u{a0}'..='\u{ff}' => ch as i32,
        other => 0x0100_0000 | (other as u32 as i32),
    }
}

/// Resolve a driver key name (`Ctrl`, `shift`, `Enter`, `f5`, `a`, ...) to an
/// XKB keysym, using the same chord vocabulary as the X11 backend.
pub fn keysym_for_key_name(key: &str) -> Option<i32> {
    let lower = key.to_ascii_lowercase();
    let keysym = match lower.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "super" | "win" | "meta" | "cmd" => 0xffeb,
        "esc" | "escape" => 0xff1b,
        "enter" | "return" => 0xff0d,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "tab" => 0xff09,
        "space" => 0x20,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        name if name.chars().count() == 1 => keysym_for_char(name.chars().next()?),
        name if name.starts_with('f') => 0xffbd + name[1..].parse::<i32>().ok().filter(|n| (1..=24).contains(n))?,
        _ => return None,
    };
    Some(keysym)
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
mod linux {
    use std::collections::HashMap;
    use std::sync::mpsc as std_mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use futures::StreamExt;
    use serde::Serialize;
    use tokio::sync::mpsc as tokio_mpsc;
    use zbus::{Connection, DynamicType, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

    use super::*;

    const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const REMOTE_DESKTOP_INTERFACE: &str = "org.freedesktop.portal.RemoteDesktop";
    const SCREENCAST_INTERFACE: &str = "org.freedesktop.portal.ScreenCast";
    const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
    const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
    const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(5);
    const INPUT_TIMEOUT: Duration = Duration::from_secs(3);
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
    const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
    const CLOSE_TIMEOUT: Duration = Duration::from_millis(2_000);

    const DEVICE_KEYBOARD: u32 = 1;
    const DEVICE_POINTER: u32 = 2;
    const SOURCE_MONITOR: u32 = 1;
    const CURSOR_MODE_HIDDEN: u32 = 1;
    const KEY_RELEASED: u32 = 0;
    const KEY_PRESSED: u32 = 1;
    const POINTER_BUTTON_RELEASED: u32 = 0;
    const POINTER_BUTTON_PRESSED: u32 = 1;

    struct AuthorizedSession {
        session: OwnedObjectPath,
        keyboard_granted: bool,
        pointer_granted: bool,
        streams: Vec<PortalStreamSpec>,
        route: InputRouteDecision,
    }

    enum Command {
        Motion {
            stream_id: u32,
            x: f64,
            y: f64,
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
        Button {
            button: i32,
            pressed: bool,
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
        Axis {
            axis: u32,
            steps: i32,
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
        Keysym {
            keysym: i32,
            pressed: bool,
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
        Keycode {
            keycode: i32,
            pressed: bool,
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
        Close {
            reply: std_mpsc::SyncSender<Result<(), String>>,
        },
    }

    /// A live `org.freedesktop.portal.RemoteDesktop` session on Linux Wayland.
    ///
    /// Authorization and D-Bus calls run on a dedicated worker thread with its
    /// own single-threaded Tokio runtime, so the synchronous input calls used
    /// by the capture driver never block an async reactor thread and can never
    /// observe half-initialized state. Every command is timeout-bounded, and
    /// the portal's `Session.Closed` signal or a local [`revoke`](Self::revoke)
    /// immediately fails every later call closed.
    pub struct PortalRemoteDesktop {
        commands: Mutex<Option<tokio_mpsc::UnboundedSender<Command>>>,
        state: Arc<Mutex<PortalInputSessionState>>,
        streams: Vec<PortalStreamSpec>,
        worker: Mutex<Option<JoinHandle<()>>>,
    }

    struct PortalCommandSink<'a> {
        portal: &'a PortalRemoteDesktop,
    }

    impl PortalInputSink for PortalCommandSink<'_> {
        fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
            self.portal.dispatch_pointer_button(button, pressed)
        }

        fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.portal.dispatch_keyboard_keysym(keysym, pressed)
        }
    }

    impl PortalRemoteDesktop {
        /// Authorize a fresh RemoteDesktop portal session. This displays the
        /// desktop portal consent dialog, so callers must only invoke it from
        /// an explicit opt-in path.
        // UNTESTED: requires live Linux Wayland Portal session
        pub fn connect() -> Result<Self, String> {
            let state = Arc::new(Mutex::new(PortalInputSessionState::new(
                InputRouteDecision::PortalDbus,
                false,
                false,
            )));
            let (commands_tx, commands_rx) = tokio_mpsc::unbounded_channel();
            let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
            let worker_state = Arc::clone(&state);
            let thread = std::thread::Builder::new()
                .name("wayland-portal-remote".into())
                .spawn(move || run_worker(worker_state, commands_rx, ready_tx))
                .map_err(|error| format!("cannot start portal remote desktop worker: {error}"))?;
            match ready_rx.recv() {
                Ok(Ok(streams)) => Ok(Self {
                    commands: Mutex::new(Some(commands_tx)),
                    state,
                    streams,
                    worker: Mutex::new(Some(thread)),
                }),
                Ok(Err(error)) => {
                    let _ = thread.join();
                    Err(error)
                }
                Err(error) => {
                    let _ = thread.join();
                    Err(format!(
                        "portal remote desktop worker stopped before authorization: {error}"
                    ))
                }
            }
        }

        /// Authorization wrapper for async callers. Runs [`connect`](Self::connect)
        /// on a blocking thread so the caller's runtime is never stalled.
        // UNTESTED: requires live Linux Wayland Portal session
        pub async fn connect_async() -> Result<Self, String> {
            tokio::task::spawn_blocking(Self::connect)
                .await
                .map_err(|error| format!("portal remote desktop authorization task failed: {error}"))?
        }

        pub fn is_valid(&self) -> bool {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_valid()
        }

        pub fn has_pointer(&self) -> bool {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pointer_granted
        }

        pub fn has_keyboard(&self) -> bool {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .keyboard_granted
        }

        /// True while the session is valid and at least one input device is
        /// granted. Capture-only backends never mount a session, so they keep
        /// reporting no input capability.
        pub fn is_available(&self) -> bool {
            let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.is_valid() && (state.pointer_granted || state.keyboard_granted)
        }

        /// Fail closed immediately without waiting for the portal's `Closed`
        /// signal.
        pub fn revoke(&self) {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .revoke();
        }

        // UNTESTED: requires live Linux Wayland Portal session
        pub fn notify_pointer_motion_absolute(&self, stream_id: u32, x: f64, y: f64) -> Result<(), String> {
            self.require(|state| state.ensure_pointer_ready())?;
            self.send_command(|reply| Command::Motion { stream_id, x, y, reply })
        }

        /// Move the pointer using a physical capture point bound to a shared
        /// portal stream by its capture surface geometry.
        // UNTESTED: requires live Linux Wayland Portal session
        pub fn move_pointer_from_capture(
            &self,
            surfaces: &[CaptureSurfaceMapping],
            x: i32,
            y: i32,
        ) -> Result<(), String> {
            dispatch_pointer_move_from_capture(
                &self.state,
                surfaces,
                &self.streams,
                x,
                y,
                |node_id, local_x, local_y| self.notify_pointer_motion_absolute(node_id, local_x, local_y),
            )
            .map(|_| ())
        }

        /// Deliver one cancel-aware character through the portal. Each pressed
        /// keysym is paired with a release, and release failures stay in the
        /// held ledger with cleanup diagnostics.
        // UNTESTED: requires live Linux Wayland Portal session
        pub fn type_char_cancellable(
            &self,
            ch: char,
            cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<PortalTextReport, PortalTextError> {
            let mut sink = PortalCommandSink { portal: self };
            let mut buffer = [0u8; 4];
            let text = ch.encode_utf8(&mut buffer);
            type_text_cancellable(&self.state, &mut sink, text, cancelled)
        }

        fn dispatch_pointer_button(&self, button: i32, pressed: bool) -> Result<(), String> {
            self.send_command(|reply| Command::Button { button, pressed, reply })
        }

        fn dispatch_keyboard_keysym(&self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.send_command(|reply| Command::Keysym { keysym, pressed, reply })
        }

        // UNTESTED: requires live Linux Wayland Portal session
        pub fn notify_pointer_button(&self, button: i32, pressed: bool) -> Result<(), String> {
            self.require(|state| state.ensure_pointer_ready())?;
            match self.dispatch_pointer_button(button, pressed) {
                Ok(()) => {
                    let input = HeldPortalInput::PointerButton(button);
                    let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if pressed {
                        state.note_held_sent(input);
                    } else {
                        state.forget_held(input);
                    }
                    Ok(())
                }
                Err(error) => {
                    if !pressed {
                        let failure = CleanupFailure {
                            input: HeldPortalInput::PointerButton(button),
                            error: error.clone(),
                        };
                        self.state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .record_cleanup_failure(failure);
                    }
                    Err(error)
                }
            }
        }

        // UNTESTED: requires live Linux Wayland Portal session
        pub fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> Result<(), String> {
            self.require(|state| state.ensure_pointer_ready())?;
            self.send_command(|reply| Command::Axis { axis, steps, reply })
        }

        // UNTESTED: requires live Linux Wayland Portal session
        pub fn notify_keyboard_keysym(&self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.require(|state| state.ensure_keyboard_ready())?;
            match self.dispatch_keyboard_keysym(keysym, pressed) {
                Ok(()) => {
                    let input = HeldPortalInput::Keysym(keysym);
                    let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if pressed {
                        state.note_held_sent(input);
                    } else {
                        state.forget_held(input);
                    }
                    Ok(())
                }
                Err(error) => {
                    if !pressed {
                        let failure = CleanupFailure {
                            input: HeldPortalInput::Keysym(keysym),
                            error: error.clone(),
                        };
                        self.state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .record_cleanup_failure(failure);
                    }
                    Err(error)
                }
            }
        }

        // UNTESTED: requires live Linux Wayland Portal session
        pub fn notify_keyboard_keycode(&self, keycode: i32, pressed: bool) -> Result<(), String> {
            self.require(|state| state.ensure_keyboard_ready())?;
            self.send_command(|reply| Command::Keycode {
                keycode,
                pressed,
                reply,
            })
        }

        /// Release every held button and keysym in true cross-device reverse
        /// press order. Fail-closed: a revoked session sends nothing, preserves
        /// its ledger, records cleanup failures, and reports an error.
        // UNTESTED: requires live Linux Wayland Portal session
        pub fn release_all(&self) -> Result<(), String> {
            let mut sink = PortalCommandSink { portal: self };
            release_all_with_sink(&self.state, &mut sink).map_err(|error| error.to_string())
        }

        /// Failures retained by the most recent cleanup attempts.
        pub fn last_cleanup_failures(&self) -> Vec<CleanupFailure> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .last_cleanup_failures()
                .to_vec()
        }

        /// Revoke locally and close the portal session, joining the worker.
        // UNTESTED: requires live Linux Wayland Portal session
        pub fn close(&self) -> Result<(), String> {
            let sender = self
                .commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let result = match sender {
                Some(sender) => {
                    let (reply, response) = std_mpsc::sync_channel(1);
                    match sender.send(Command::Close { reply }) {
                        Ok(()) => match response.recv_timeout(CLOSE_TIMEOUT) {
                            Ok(result) => result,
                            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                                Err("remote desktop portal Close timed out".to_owned())
                            }
                            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                                Err("remote desktop portal worker stopped".to_owned())
                            }
                        },
                        Err(_) => Err("remote desktop portal worker is not running".to_owned()),
                    }
                }
                None => Ok(()),
            };
            self.revoke();
            let worker = self
                .worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(handle) = worker {
                let _ = handle.join();
            }
            result
        }

        fn require(&self, check: impl FnOnce(&PortalInputSessionState) -> Result<(), String>) -> Result<(), String> {
            let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            check(&state)
        }

        fn send_command(
            &self,
            build: impl FnOnce(std_mpsc::SyncSender<Result<(), String>>) -> Command,
        ) -> Result<(), String> {
            let sender = self
                .commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
                .ok_or_else(|| "remote desktop portal session is closed".to_owned())?;
            let (reply, response) = std_mpsc::sync_channel(1);
            sender
                .send(build(reply))
                .map_err(|_| "remote desktop portal worker is not running".to_owned())?;
            match response.recv_timeout(COMMAND_TIMEOUT) {
                Ok(result) => result,
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    Err("remote desktop portal input command timed out".to_owned())
                }
                Err(std_mpsc::RecvTimeoutError::Disconnected) => Err("remote desktop portal worker stopped".to_owned()),
            }
        }
    }

    impl Drop for PortalRemoteDesktop {
        fn drop(&mut self) {
            let _ = self.close();
        }
    }

    fn run_worker(
        state: Arc<Mutex<PortalInputSessionState>>,
        mut commands: tokio_mpsc::UnboundedReceiver<Command>,
        ready: std_mpsc::SyncSender<Result<Vec<PortalStreamSpec>, String>>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(format!("cannot start portal remote desktop runtime: {error}")));
                return;
            }
        };
        runtime.block_on(async move {
            let connection = match tokio::time::timeout(PORTAL_CALL_TIMEOUT, Connection::session()).await {
                Ok(Ok(connection)) => connection,
                Ok(Err(error)) => {
                    let _ = ready.send(Err(format!("session bus connection failed: {error}")));
                    return;
                }
                Err(_) => {
                    let _ = ready.send(Err("session bus connection timed out".to_owned()));
                    return;
                }
            };
            let authorized = match authorize(&connection).await {
                Ok(authorized) => authorized,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            {
                let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                *guard = PortalInputSessionState::new(
                    authorized.route,
                    authorized.keyboard_granted,
                    authorized.pointer_granted,
                );
            }
            let mut closed = match closed_signal(&connection, &authorized.session).await {
                Ok(stream) => stream,
                Err(error) => {
                    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).revoke();
                    let _ = ready.send(Err(error));
                    close_portal_session(&connection, &authorized.session).await;
                    return;
                }
            };
            if ready.send(Ok(authorized.streams.clone())).is_err() {
                state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).revoke();
                close_portal_session(&connection, &authorized.session).await;
                return;
            }
            let session = authorized.session.clone();
            let mut closed_open = true;
            loop {
                tokio::select! {
                    biased;
                    message = closed.next(), if closed_open => {
                        // The portal emits Closed when the user revokes or
                        // replaces the session; stop accepting input at once.
                        let _ = message;
                        state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .revoke();
                        closed_open = false;
                    }
                    command = commands.recv() => {
                        match command {
                            Some(Command::Close { reply }) => {
                                state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .revoke();
                                close_portal_session(&connection, &session).await;
                                let _ = reply.send(Ok(()));
                                break;
                            }
                            Some(command) => {
                                handle_command(&connection, &session, &state, command).await;
                            }
                            None => {
                                state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .revoke();
                                close_portal_session(&connection, &session).await;
                                break;
                            }
                        }
                    }
                }
            }
        });
    }

    async fn handle_command(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        command: Command,
    ) {
        match command {
            Command::Motion { stream_id, x, y, reply } => {
                let result = notify_pointer_motion_absolute(connection, session, state, stream_id, x, y).await;
                let _ = reply.send(result);
            }
            Command::Button { button, pressed, reply } => {
                let result = notify_pointer_button(connection, session, state, button, pressed).await;
                let _ = reply.send(result);
            }
            Command::Axis { axis, steps, reply } => {
                let result = notify_pointer_axis_discrete(connection, session, state, axis, steps).await;
                let _ = reply.send(result);
            }
            Command::Keysym { keysym, pressed, reply } => {
                let result = notify_keyboard_keysym(connection, session, state, keysym, pressed).await;
                let _ = reply.send(result);
            }
            Command::Keycode {
                keycode,
                pressed,
                reply,
            } => {
                let result = notify_keyboard_keycode(connection, session, state, keycode, pressed).await;
                let _ = reply.send(result);
            }
            Command::Close { reply } => {
                let _ = reply.send(Err("unexpected close command".to_owned()));
            }
        }
    }

    async fn notify_pointer_motion_absolute(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        stream_id: u32,
        x: f64,
        y: f64,
    ) -> Result<(), String> {
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.ensure_pointer_ready()?;
        }
        if !x.is_finite() || !y.is_finite() {
            return Err(format!("portal pointer coordinates are not finite: ({x}, {y})"));
        }
        let options: HashMap<&str, Variant<'static>> = HashMap::new();
        send_remote_call(
            connection,
            "NotifyPointerMotionAbsolute",
            &(session, options, stream_id, x, y),
        )
        .await
    }

    async fn notify_pointer_button(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        button: i32,
        pressed: bool,
    ) -> Result<(), String> {
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.ensure_pointer_ready()?;
        }
        let options: HashMap<&str, Variant<'static>> = HashMap::new();
        let button_state = if pressed {
            POINTER_BUTTON_PRESSED
        } else {
            POINTER_BUTTON_RELEASED
        };
        send_remote_call(
            connection,
            "NotifyPointerButton",
            &(session, options, button, button_state),
        )
        .await
    }

    async fn notify_pointer_axis_discrete(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        axis: u32,
        steps: i32,
    ) -> Result<(), String> {
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.ensure_pointer_ready()?;
        }
        let options: HashMap<&str, Variant<'static>> = HashMap::new();
        send_remote_call(
            connection,
            "NotifyPointerAxisDiscrete",
            &(session, options, axis, steps),
        )
        .await
    }

    async fn notify_keyboard_keysym(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        keysym: i32,
        pressed: bool,
    ) -> Result<(), String> {
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.ensure_keyboard_ready()?;
        }
        let options: HashMap<&str, Variant<'static>> = HashMap::new();
        let key_state = if pressed { KEY_PRESSED } else { KEY_RELEASED };
        send_remote_call(
            connection,
            "NotifyKeyboardKeysym",
            &(session, options, keysym, key_state),
        )
        .await
    }

    async fn notify_keyboard_keycode(
        connection: &Connection,
        session: &OwnedObjectPath,
        state: &Mutex<PortalInputSessionState>,
        keycode: i32,
        pressed: bool,
    ) -> Result<(), String> {
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.ensure_keyboard_ready()?;
        }
        let options: HashMap<&str, Variant<'static>> = HashMap::new();
        let key_state = if pressed { KEY_PRESSED } else { KEY_RELEASED };
        send_remote_call(
            connection,
            "NotifyKeyboardKeycode",
            &(session, options, keycode, key_state),
        )
        .await
    }

    async fn send_remote_call(
        connection: &Connection,
        method: &str,
        body: &(impl Serialize + DynamicType),
    ) -> Result<(), String> {
        // UNTESTED: requires live Linux Wayland Portal session
        let reply = tokio::time::timeout(
            INPUT_TIMEOUT,
            connection.call_method(
                Some(PORTAL_SERVICE),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP_INTERFACE),
                method,
                body,
            ),
        )
        .await
        .map_err(|_| format!("RemoteDesktop {method} timed out"))?
        .map_err(|error| format!("RemoteDesktop {method} failed: {error}"))?;
        reply
            .body()
            .deserialize::<()>()
            .map_err(|error| format!("RemoteDesktop {method} returned an invalid reply: {error}"))?;
        Ok(())
    }

    // UNTESTED: requires live Linux Wayland Portal session
    async fn close_portal_session(connection: &Connection, session: &OwnedObjectPath) {
        let _ = tokio::time::timeout(
            RELEASE_TIMEOUT,
            connection.call_method(
                Some(PORTAL_SERVICE),
                session.as_str(),
                Some(SESSION_INTERFACE),
                "Close",
                &(),
            ),
        )
        .await;
    }

    async fn closed_signal(connection: &Connection, session: &OwnedObjectPath) -> Result<MessageStream, String> {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(PORTAL_SERVICE)
            .path(session.as_str())
            .interface(SESSION_INTERFACE)
            .member("Closed")
            .build()
            .map_err(|error| format!("portal session Closed match rule failed: {error}"))?;
        MessageStream::for_match_rule(rule, connection, None)
            .await
            .map_err(|error| format!("portal session Closed subscription failed: {error}"))
    }

    async fn response_signals(connection: &Connection) -> Result<MessageStream, String> {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(PORTAL_SERVICE)
            .interface(REQUEST_INTERFACE)
            .member("Response")
            .build()
            .map_err(|error| format!("portal response match rule failed: {error}"))?;
        MessageStream::for_match_rule(rule, connection, None)
            .await
            .map_err(|error| format!("portal response stream failed: {error}"))
    }

    async fn portal_request(
        connection: &Connection,
        responses: &mut MessageStream,
        interface: &str,
        method: &str,
        body: &(impl Serialize + DynamicType),
        step: PortalStep,
    ) -> Result<HashMap<String, OwnedVariant>, String> {
        let reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            connection.call_method(Some(PORTAL_SERVICE), PORTAL_PATH, Some(interface), method, body),
        )
        .await
        .map_err(|_| format!("{} call timed out", step.name()))?
        .map_err(|error| format!("{} call failed: {error}", step.name()))?;
        let handle: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|error| format!("{} returned an invalid request handle: {error}", step.name()))?;
        let expected_sender = reply.header().sender().map(|sender| sender.as_str().to_owned());
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("{} response timed out", step.name()));
            }
            let message = tokio::time::timeout(remaining, responses.next())
                .await
                .map_err(|_| format!("{} response timed out", step.name()))?
                .ok_or_else(|| format!("{} response stream ended", step.name()))?
                .map_err(|error| format!("{} response error: {error}", step.name()))?;
            let header = message.header();
            if header.path().map(|path| path.as_str()) != Some(handle.as_str()) {
                continue;
            }
            if header.sender().map(|sender| sender.as_str()) != expected_sender.as_deref() {
                continue;
            }
            let (code, properties): (u32, HashMap<String, OwnedVariant>) = message
                .body()
                .deserialize()
                .map_err(|error| format!("{} returned an invalid response: {error}", step.name()))?;
            if code != 0 {
                let refusal = PortalRefusal::from_response_code(step, code);
                return Err(format!("{} (response code {code}): {refusal}", step.name()));
            }
            return Ok(properties);
        }
    }

    async fn authorize(connection: &Connection) -> Result<AuthorizedSession, String> {
        let mut responses = response_signals(connection).await?;
        let create_options: HashMap<&str, Variant<'static>> = HashMap::from([
            ("handle_token", Variant::from(request_token("deskdive_rd_create"))),
            (
                "session_handle_token",
                Variant::from(request_token("deskdive_rd_session")),
            ),
        ]);
        let created = portal_request(
            connection,
            &mut responses,
            REMOTE_DESKTOP_INTERFACE,
            "CreateSession",
            &create_options,
            PortalStep::CreateSession,
        )
        .await?;
        let session = {
            let handle_value = created
                .get("session_handle")
                .ok_or_else(|| "RemoteDesktop CreateSession response did not include session_handle".to_owned())?;
            let handle: String = handle_value
                .try_clone()
                .map_err(|error| format!("RemoteDesktop session_handle clone failed: {error}"))?
                .try_into()
                .map_err(|error| format!("RemoteDesktop session_handle was not a string: {error}"))?;
            OwnedObjectPath::try_from(handle)
                .map_err(|error| format!("RemoteDesktop session_handle was not a valid object path: {error}"))?
        };
        let select_devices_options: HashMap<&str, Variant<'static>> = HashMap::from([
            ("handle_token", Variant::from(request_token("deskdive_rd_devices"))),
            ("types", Variant::from(DEVICE_KEYBOARD | DEVICE_POINTER)),
        ]);
        if let Err(error) = portal_request(
            connection,
            &mut responses,
            REMOTE_DESKTOP_INTERFACE,
            "SelectDevices",
            &(&session, select_devices_options),
            PortalStep::SelectDevices,
        )
        .await
        {
            close_portal_session(connection, &session).await;
            return Err(error);
        }
        let select_sources_options: HashMap<&str, Variant<'static>> = HashMap::from([
            ("handle_token", Variant::from(request_token("deskdive_rd_sources"))),
            ("types", Variant::from(SOURCE_MONITOR)),
            ("multiple", Variant::from(true)),
            ("cursor_mode", Variant::from(CURSOR_MODE_HIDDEN)),
        ]);
        if let Err(error) = portal_request(
            connection,
            &mut responses,
            SCREENCAST_INTERFACE,
            "SelectSources",
            &(&session, select_sources_options),
            PortalStep::SelectSources,
        )
        .await
        {
            close_portal_session(connection, &session).await;
            return Err(error);
        }
        let start_options: HashMap<&str, Variant<'static>> =
            HashMap::from([("handle_token", Variant::from(request_token("deskdive_rd_start")))]);
        let started = match portal_request(
            connection,
            &mut responses,
            REMOTE_DESKTOP_INTERFACE,
            "Start",
            &(&session, "", start_options),
            PortalStep::Start,
        )
        .await
        {
            Ok(results) => results,
            Err(error) => {
                close_portal_session(connection, &session).await;
                return Err(error);
            }
        };
        let devices = started
            .get("devices")
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0);
        let streams = match started.get("streams") {
            Some(value) => match parse_streams(value) {
                Ok(streams) => streams,
                Err(error) => {
                    close_portal_session(connection, &session).await;
                    return Err(error);
                }
            },
            None => Vec::new(),
        };
        let keyboard_granted = devices & DEVICE_KEYBOARD != 0;
        let pointer_granted = devices & DEVICE_POINTER != 0;
        if !keyboard_granted && !pointer_granted {
            close_portal_session(connection, &session).await;
            return Err("remote desktop portal session started without input devices".to_owned());
        }
        // EIS (`reis`) extension seam: once `reis` is registered in the root
        // manifest (see root_cargo_wiring.md), issue `ConnectToEIS` here when
        // descriptor tokens select EIS for this desktop/device (`should_try_eis`)
        // and connect a `reis` device; until then input stays on the D-Bus route.
        let route = InputRouteDecision::PortalDbus;
        Ok(AuthorizedSession {
            session,
            keyboard_granted,
            pointer_granted,
            streams,
            route,
        })
    }

    fn parse_streams(value: &OwnedVariant) -> Result<Vec<PortalStreamSpec>, String> {
        let cloned = value
            .try_clone()
            .map_err(|error| format!("portal streams response could not be cloned: {error}"))?;
        let entries: Vec<(u32, HashMap<String, OwnedVariant>)> = cloned
            .try_into()
            .map_err(|error| format!("portal streams response had unexpected type: {error}"))?;
        Ok(entries
            .into_iter()
            .map(|(node_id, properties)| PortalStreamSpec {
                node_id,
                position: get_pair_i32(&properties, "position"),
                size: get_pair_i32(&properties, "size"),
                pixel_scale: 1.0,
            })
            .collect())
    }

    fn get_pair_i32(properties: &HashMap<String, OwnedVariant>, key: &str) -> Option<(i32, i32)> {
        let value = properties.get(key)?;
        if let Ok(pair) = <(i32, i32)>::try_from(value.try_clone().ok()?) {
            return Some(pair);
        }
        let (left, right) = <(u32, u32)>::try_from(value.try_clone().ok()?).ok()?;
        Some((i32::try_from(left).ok()?, i32::try_from(right).ok()?))
    }

    fn request_token(prefix: &str) -> String {
        format!("{prefix}_{}_{:?}", std::process::id(), std::time::SystemTime::now())
            .chars()
            .map(|ch| match ch {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '_' => ch,
                _ => '_',
            })
            .collect()
    }
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
pub use linux::PortalRemoteDesktop;

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(position: Option<(i32, i32)>, size: Option<(i32, i32)>, scale: f64) -> PortalStreamSpec {
        PortalStreamSpec {
            node_id: 7,
            position,
            size,
            pixel_scale: scale,
        }
    }

    #[test]
    fn env_tokens_match_case_insensitively_across_separators() {
        assert!(env_token_contains(Some("ubuntu:GNOME"), "gnome"));
        assert!(env_token_contains(Some("GNOME"), "gnome"));
        assert!(env_token_contains(Some("KDE;GNOME"), "gnome"));
        assert!(env_token_contains(Some("COSMIC,GNOME"), "cosmic"));
        assert!(!env_token_contains(Some("KDE"), "gnome"));
        assert!(!env_token_contains(None, "gnome"));
        assert!(env_token_contains(Some("sway"), "sway"));
    }

    #[test]
    fn eis_is_attempted_only_for_cosmic_and_opted_in_gnome_pointer() {
        assert!(should_try_eis(Some("COSMIC"), DeviceKind::Keyboard, false));
        assert!(should_try_eis(Some("COSMIC"), DeviceKind::Pointer, false));
        assert!(should_try_eis(Some("GNOME"), DeviceKind::Pointer, true));
        assert!(!should_try_eis(Some("GNOME"), DeviceKind::Pointer, false));
        assert!(!should_try_eis(Some("GNOME"), DeviceKind::Keyboard, true));
        assert!(!should_try_eis(Some("KDE"), DeviceKind::Pointer, true));
        assert!(!should_try_eis(Some("sway"), DeviceKind::Pointer, true));
        assert!(!should_try_eis(None, DeviceKind::Pointer, true));
    }

    #[test]
    fn route_decision_reserves_eis_for_eligible_sessions() {
        assert_eq!(
            route_decision(Some("COSMIC"), DeviceKind::Keyboard, false, true),
            InputRouteDecision::Eis
        );
        assert_eq!(
            route_decision(Some("GNOME"), DeviceKind::Pointer, true, true),
            InputRouteDecision::Eis
        );
        assert_eq!(
            route_decision(Some("GNOME"), DeviceKind::Pointer, true, false),
            InputRouteDecision::PortalDbus
        );
        assert_eq!(
            route_decision(Some("GNOME"), DeviceKind::Keyboard, true, true),
            InputRouteDecision::PortalDbus
        );
    }

    #[test]
    fn eis_fallback_matches_donor_policy() {
        for name in [
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.NotSupported",
            "org.freedesktop.portal.Error.NotSupported",
        ] {
            assert!(is_eis_fallback_dbus_error(name, false), "{name}");
            assert!(is_eis_fallback_dbus_error(name, true), "{name}");
        }
        assert!(!is_eis_fallback_dbus_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            false
        ));
        assert!(is_eis_fallback_dbus_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            true
        ));
        assert!(!is_eis_fallback_dbus_error("", true));
    }

    #[test]
    fn stream_logic_mapping_honors_origin_and_pixel_scale() {
        let scaled = stream(Some((1920, 0)), Some((1920, 1080)), 1.25);
        assert_eq!(
            map_stream_to_eis_logical(&scaled, 160.0, 40.0),
            Ok((1920.0 + 128.0, 32.0))
        );
        let (sx, sy) = map_stream_to_eis_logical(&scaled, 160.0, 40.0).unwrap();
        assert_eq!(map_logical_to_stream(&scaled, sx, sy), Ok((160.0, 40.0)));
        assert!(map_stream_to_eis_logical(&stream(None, None, 1.0), 1.0, 1.0).is_err());
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                map_stream_to_eis_logical(&stream(Some((0, 0)), None, bad), 1.0, 1.0).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            map_logical_to_stream(&stream(Some((0, 0)), Some((100, 50)), 1.0), 500.0, -10.0),
            Ok((99.0, 0.0))
        );
    }

    #[test]
    fn stream_selection_matches_logical_rectangles() {
        let streams = vec![
            stream(Some((0, 0)), Some((1920, 1080)), 1.0),
            PortalStreamSpec {
                node_id: 8,
                position: Some((1920, 0)),
                size: Some((1280, 720)),
                pixel_scale: 2.0,
            },
        ];
        assert_eq!(select_stream(&streams, 10.0, 10.0).map(|s| s.node_id), Some(7));
        assert_eq!(select_stream(&streams, 1920.0, 0.0).map(|s| s.node_id), Some(8));
        assert_eq!(select_stream(&streams, 3200.0, 10.0), None);
        assert_eq!(select_stream(&streams, -1.0, 0.0), None);
    }

    #[test]
    fn portal_refusals_distinguish_cancel_and_early_failure() {
        assert_eq!(
            PortalRefusal::from_response_code(PortalStep::Start, 1),
            PortalRefusal::Cancelled
        );
        let early = PortalRefusal::from_response_code(PortalStep::CreateSession, 2);
        assert_eq!(
            early,
            PortalRefusal::Failed {
                step: PortalStep::CreateSession
            }
        );
        assert!(early.failed_before_dialog());
        assert!(!PortalRefusal::Cancelled.failed_before_dialog());
        assert!(!PortalRefusal::from_response_code(PortalStep::SelectDevices, 2).failed_before_dialog());
        assert!(early.to_string().contains("without success"));
        assert!(PortalRefusal::Cancelled.to_string().contains("cancelled"));
    }

    #[test]
    fn session_state_tracks_and_releases_inputs_in_reverse_order() {
        let mut state = PortalInputSessionState::new(InputRouteDecision::PortalDbus, true, true);
        assert!(state.is_valid());
        assert_eq!(state.route(), InputRouteDecision::PortalDbus);
        state.record_button(BTN_LEFT, true).unwrap();
        state.record_button(BTN_RIGHT, true).unwrap();
        state.record_button(BTN_LEFT, true).unwrap();
        state.record_keysym(0x61, true).unwrap();
        state.record_keysym(0xffe3, true).unwrap();
        assert_eq!(state.held_buttons(), &[BTN_LEFT, BTN_RIGHT]);
        assert_eq!(state.held_keysyms(), &[0x61, 0xffe3]);

        state.record_button(BTN_RIGHT, false).unwrap();
        assert_eq!(state.held_buttons(), &[BTN_LEFT]);
        state.record_button(BTN_RIGHT, false).unwrap();
        assert_eq!(state.held_buttons(), &[BTN_LEFT]);

        assert_eq!(
            state.held_inputs(),
            &[
                HeldPortalInput::PointerButton(BTN_LEFT),
                HeldPortalInput::Keysym(0x61),
                HeldPortalInput::Keysym(0xffe3),
            ]
        );
        assert_eq!(
            state.plan_release_all(),
            vec![
                PortalInputAction::KeysymRelease(0xffe3),
                PortalInputAction::KeysymRelease(0x61),
                PortalInputAction::PointerButtonRelease(BTN_LEFT),
            ]
        );
        assert!(state.held_buttons().is_empty());
        assert!(state.held_keysyms().is_empty());
        assert!(state.held_inputs().is_empty());
        assert!(state.plan_release_all().is_empty());
    }

    #[test]
    fn missing_grants_fail_closed_per_device() {
        let mut state = PortalInputSessionState::new(InputRouteDecision::PortalDbus, false, true);
        assert!(state.ensure_pointer_ready().is_ok());
        assert!(state.ensure_keyboard_ready().is_err());
        assert!(state.record_button(BTN_LEFT, true).is_ok());
        assert!(state.record_keysym(0x61, true).is_err());
        assert!(state.held_keysyms().is_empty());

        let mut keyboard_only = PortalInputSessionState::new(InputRouteDecision::Eis, true, false);
        assert!(keyboard_only.ensure_pointer_ready().is_err());
        assert!(keyboard_only.ensure_keyboard_ready().is_ok());
        assert!(keyboard_only.record_button(BTN_LEFT, true).is_err());
        assert!(keyboard_only.record_keysym(0x61, true).is_ok());
    }

    #[test]
    fn revoke_fails_closed_and_keeps_ledger_for_cleanup() {
        let mut state = PortalInputSessionState::new(InputRouteDecision::PortalDbus, true, true);
        state.record_button(BTN_LEFT, true).unwrap();
        state.record_keysym(0x61, true).unwrap();
        state.revoke();
        assert!(!state.is_valid());
        assert!(state.ensure_pointer_ready().is_err());
        assert!(state.ensure_keyboard_ready().is_err());
        assert!(state.record_button(BTN_LEFT, true).is_err());
        assert!(state.record_button(BTN_LEFT, false).is_err());
        assert!(state.record_keysym(0x61, true).is_err());
        assert!(state.record_keysym(0x61, false).is_err());
        // Cleanup can still inspect what was held, and draining clears it.
        assert_eq!(state.held_buttons(), &[BTN_LEFT]);
        assert_eq!(state.held_keysyms(), &[0x61]);
        assert_eq!(
            state.plan_release_all(),
            vec![
                PortalInputAction::KeysymRelease(0x61),
                PortalInputAction::PointerButtonRelease(BTN_LEFT),
            ]
        );
        assert!(state.held_buttons().is_empty());
        assert!(state.held_keysyms().is_empty());
        assert!(state.held_inputs().is_empty());
    }

    #[test]
    fn key_names_and_characters_map_to_xkb_keysyms() {
        assert_eq!(keysym_for_key_name("Ctrl"), Some(0xffe3));
        assert_eq!(keysym_for_key_name("Shift"), Some(0xffe1));
        assert_eq!(keysym_for_key_name("Alt"), Some(0xffe9));
        assert_eq!(keysym_for_key_name("Super"), Some(0xffeb));
        assert_eq!(keysym_for_key_name("Enter"), Some(0xff0d));
        assert_eq!(keysym_for_key_name("esc"), Some(0xff1b));
        assert_eq!(keysym_for_key_name("F5"), Some(0xffc2));
        assert_eq!(keysym_for_key_name("a"), Some(0x61));
        assert_eq!(keysym_for_key_name("A"), Some(0x61));
        assert_eq!(keysym_for_key_name("nope"), None);
        assert_eq!(keysym_for_char('a'), 0x61);
        assert_eq!(keysym_for_char('\n'), 0xff0d);
        assert_eq!(keysym_for_char('\t'), 0xff09);
        assert_eq!(keysym_for_char('中'), 0x0100_4e2d);
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum SinkEvent {
        PointerButton(i32, bool),
        Keysym(i32, bool),
    }

    struct RecordingSink {
        events: Vec<SinkEvent>,
        fail_releases: Vec<HeldPortalInput>,
        fail_presses: Vec<i32>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                fail_releases: Vec::new(),
                fail_presses: Vec::new(),
            }
        }

        fn with_failed_release(input: HeldPortalInput) -> Self {
            Self {
                fail_releases: vec![input],
                ..Self::new()
            }
        }
    }

    impl PortalInputSink for RecordingSink {
        fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
            self.events.push(SinkEvent::PointerButton(button, pressed));
            if !pressed && self.fail_releases.contains(&HeldPortalInput::PointerButton(button)) {
                return Err(format!("release failed for pointer button {button}"));
            }
            Ok(())
        }

        fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.events.push(SinkEvent::Keysym(keysym, pressed));
            if pressed && self.fail_presses.contains(&keysym) {
                return Err(format!("press failed for keysym 0x{keysym:x}"));
            }
            if !pressed && self.fail_releases.contains(&HeldPortalInput::Keysym(keysym)) {
                return Err(format!("release failed for keysym 0x{keysym:x}"));
            }
            Ok(())
        }
    }

    struct BlockingFirstPressSink {
        events: Arc<Mutex<Vec<SinkEvent>>>,
        first_press_tx: std::sync::mpsc::Sender<()>,
        release_continue_rx: std::sync::mpsc::Receiver<()>,
        blocked: bool,
    }

    impl PortalInputSink for BlockingFirstPressSink {
        fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
            Err(format!("unexpected pointer button {button} pressed={pressed}"))
        }

        fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(SinkEvent::Keysym(keysym, pressed));
            if pressed && !self.blocked {
                self.blocked = true;
                let _ = self.first_press_tx.send(());
                let _ = self.release_continue_rx.recv_timeout(std::time::Duration::from_secs(2));
            }
            Ok(())
        }
    }

    struct CancelAndFailReleaseSink {
        cancelled: Arc<AtomicBool>,
    }

    impl PortalInputSink for CancelAndFailReleaseSink {
        fn send_pointer_button(&mut self, _button: i32, _pressed: bool) -> Result<(), String> {
            Err("unexpected pointer button".to_owned())
        }

        fn send_keyboard_keysym(&mut self, _keysym: i32, pressed: bool) -> Result<(), String> {
            if pressed {
                self.cancelled.store(true, Ordering::Release);
                Ok(())
            } else {
                Err("release failed after cancel".to_owned())
            }
        }
    }

    struct RevokeOnReleaseSink {
        state: Arc<Mutex<PortalInputSessionState>>,
        revoke_on: HeldPortalInput,
        events: Vec<SinkEvent>,
    }

    impl PortalInputSink for RevokeOnReleaseSink {
        fn send_pointer_button(&mut self, button: i32, pressed: bool) -> Result<(), String> {
            self.events.push(SinkEvent::PointerButton(button, pressed));
            if !pressed && self.revoke_on == HeldPortalInput::PointerButton(button) {
                self.state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .revoke();
            }
            Ok(())
        }

        fn send_keyboard_keysym(&mut self, keysym: i32, pressed: bool) -> Result<(), String> {
            self.events.push(SinkEvent::Keysym(keysym, pressed));
            if !pressed && self.revoke_on == HeldPortalInput::Keysym(keysym) {
                self.state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .revoke();
            }
            Ok(())
        }
    }

    #[test]
    fn type_text_cancelled_mid_key_sends_only_first_pair() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        let cancelled = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let (first_press_tx, first_press_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let mut sink = BlockingFirstPressSink {
            events: Arc::clone(&events),
            first_press_tx,
            release_continue_rx: continue_rx,
            blocked: false,
        };
        let thread_state = Arc::clone(&state);
        let thread_cancelled = Arc::clone(&cancelled);
        let handle =
            std::thread::spawn(move || type_text_cancellable(&thread_state, &mut sink, "abcdef", &thread_cancelled));
        first_press_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first character press reached sink");
        cancelled.store(true, Ordering::Release);
        continue_tx.send(()).expect("release blocked sink");
        let result = handle.join().expect("type_text thread");
        match result {
            Err(PortalTextError::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures,
            }) => {
                assert_eq!(delivered_chars, 1);
                assert_eq!(total_chars, 6);
                assert!(cleanup_failures.is_empty());
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(
            *events.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec![
                SinkEvent::Keysym(keysym_for_char('a'), true),
                SinkEvent::Keysym(keysym_for_char('a'), false),
            ]
        );
        assert!(
            state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .held_inputs()
                .is_empty()
        );

        // Already cancelled before the first character: zero sends.
        let mut sink = RecordingSink::new();
        let result = type_text_cancellable(&state, &mut sink, "abc", &AtomicBool::new(true));
        match result {
            Err(PortalTextError::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures,
            }) => {
                assert_eq!(delivered_chars, 0);
                assert_eq!(total_chars, 3);
                assert!(cleanup_failures.is_empty());
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(sink.events.is_empty());
    }

    #[test]
    fn type_text_release_failure_keeps_ledger_and_retry_prevents_old_suffix() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        let mut sink = RecordingSink::with_failed_release(HeldPortalInput::Keysym(keysym_for_char('a')));
        let result = type_text_cancellable(&state, &mut sink, "ab", &AtomicBool::new(false));
        let expected_failure = CleanupFailure {
            input: HeldPortalInput::Keysym(keysym_for_char('a')),
            error: "release failed for keysym 0x61".to_owned(),
        };
        match result {
            Err(PortalTextError::DispatchFailed {
                reason,
                delivered_chars,
                total_chars,
                cleanup_failures,
            }) => {
                assert_eq!(reason, "release failed for keysym 0x61");
                assert_eq!(delivered_chars, 0);
                assert_eq!(total_chars, 2);
                assert_eq!(cleanup_failures, vec![expected_failure.clone()]);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(
            sink.events,
            vec![
                SinkEvent::Keysym(keysym_for_char('a'), true),
                SinkEvent::Keysym(keysym_for_char('a'), false),
            ]
        );
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(guard.held_inputs(), &[HeldPortalInput::Keysym(keysym_for_char('a'))]);
            assert_eq!(guard.last_cleanup_failures(), &[expected_failure]);
        }
        let mut recovery = RecordingSink::new();
        release_all_with_sink(&state, &mut recovery).expect("cleanup retry succeeds");
        assert_eq!(recovery.events, vec![SinkEvent::Keysym(keysym_for_char('a'), false)]);
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(guard.held_inputs().is_empty());
            assert!(guard.last_cleanup_failures().is_empty());
        }
        let mut next = RecordingSink::new();
        let report =
            type_text_cancellable(&state, &mut next, "xy", &AtomicBool::new(false)).expect("next text after cleanup");
        assert_eq!(
            report,
            PortalTextReport {
                delivered_chars: 2,
                total_chars: 2,
            }
        );
        assert_eq!(
            next.events,
            vec![
                SinkEvent::Keysym(keysym_for_char('x'), true),
                SinkEvent::Keysym(keysym_for_char('x'), false),
                SinkEvent::Keysym(keysym_for_char('y'), true),
                SinkEvent::Keysym(keysym_for_char('y'), false),
            ]
        );
    }

    #[test]
    fn type_text_cancel_with_failed_release_reports_cleanup_and_keeps_key() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut sink = CancelAndFailReleaseSink {
            cancelled: Arc::clone(&cancelled),
        };
        let result = type_text_cancellable(&state, &mut sink, "z", &cancelled);
        match result {
            Err(PortalTextError::Cancelled {
                delivered_chars,
                total_chars,
                cleanup_failures,
            }) => {
                assert_eq!(delivered_chars, 0);
                assert_eq!(total_chars, 1);
                assert_eq!(
                    cleanup_failures,
                    vec![CleanupFailure {
                        input: HeldPortalInput::Keysym(keysym_for_char('z')),
                        error: "release failed after cancel".to_owned(),
                    }]
                );
            }
            other => panic!("unexpected result: {other:?}"),
        }
        let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(guard.held_inputs(), &[HeldPortalInput::Keysym(keysym_for_char('z'))]);
        assert_eq!(guard.last_cleanup_failures().len(), 1);
    }

    #[test]
    fn release_all_with_sink_releases_mixed_ledger_in_reverse_order() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        {
            let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.record_button(BTN_LEFT, true).expect("left");
            guard.record_keysym(0x61, true).expect("a");
            guard.record_button(BTN_RIGHT, true).expect("right");
            guard.record_keysym(0xffe3, true).expect("ctrl");
        }
        let mut sink = RecordingSink::with_failed_release(HeldPortalInput::Keysym(0x61));
        let error = release_all_with_sink(&state, &mut sink).expect_err("partial cleanup failure");
        assert_eq!(
            sink.events,
            vec![
                SinkEvent::Keysym(0xffe3, false),
                SinkEvent::PointerButton(BTN_RIGHT, false),
                SinkEvent::Keysym(0x61, false),
                SinkEvent::PointerButton(BTN_LEFT, false),
            ]
        );
        assert_eq!(
            error.failures,
            vec![CleanupFailure {
                input: HeldPortalInput::Keysym(0x61),
                error: "release failed for keysym 0x61".to_owned(),
            }]
        );
        assert_eq!(error.remaining_held, vec![HeldPortalInput::Keysym(0x61)]);
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(guard.held_inputs(), error.remaining_held.as_slice());
            assert_eq!(guard.last_cleanup_failures(), error.failures.as_slice());
        }
        let mut retry = RecordingSink::new();
        release_all_with_sink(&state, &mut retry).expect("retry succeeds");
        assert_eq!(retry.events, vec![SinkEvent::Keysym(0x61, false)]);
        let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(guard.held_inputs().is_empty());
        assert!(guard.last_cleanup_failures().is_empty());
    }

    #[test]
    fn release_all_with_sink_is_fail_closed_on_revocation() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<PortalCleanupError>();
        assert_error::<PortalTextError>();

        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        {
            let mut guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.record_button(BTN_LEFT, true).expect("left");
            guard.record_keysym(0x61, true).expect("a");
            guard.revoke();
        }
        let mut sink = RecordingSink::new();
        let error = release_all_with_sink(&state, &mut sink).expect_err("revoked cleanup");
        assert!(sink.events.is_empty());
        assert_eq!(error.failures.len(), 2);
        assert_eq!(
            error.remaining_held,
            vec![HeldPortalInput::PointerButton(BTN_LEFT), HeldPortalInput::Keysym(0x61),]
        );
        assert!(error.to_string().contains("no longer valid"));
        {
            let guard = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(guard.held_inputs(), error.remaining_held.as_slice());
            assert_eq!(guard.last_cleanup_failures().len(), 2);
        }

        // Mid-cleanup revocation stops further sends and preserves remaining
        // inputs in their original press order.
        let live_state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        {
            let mut guard = live_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.record_keysym(0x61, true).expect("a");
            guard.record_button(BTN_LEFT, true).expect("left");
            guard.record_keysym(0xffe3, true).expect("ctrl");
        }
        let mut sink = RevokeOnReleaseSink {
            state: Arc::clone(&live_state),
            revoke_on: HeldPortalInput::Keysym(0xffe3),
            events: Vec::new(),
        };
        let error = release_all_with_sink(&live_state, &mut sink).expect_err("mid cleanup revoke");
        assert_eq!(sink.events, vec![SinkEvent::Keysym(0xffe3, false)]);
        assert_eq!(
            error.remaining_held,
            vec![HeldPortalInput::Keysym(0x61), HeldPortalInput::PointerButton(BTN_LEFT),]
        );
        assert_eq!(error.failures.len(), 2);
    }

    #[test]
    fn type_text_reports_unavailable_and_press_dispatch_failures() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            false,
            true,
        )));
        let mut sink = RecordingSink::new();
        let result = type_text_cancellable(&state, &mut sink, "a", &AtomicBool::new(false));
        match result {
            Err(PortalTextError::Unavailable {
                reason,
                delivered_chars,
                total_chars,
            }) => {
                assert!(reason.contains("not granted"));
                assert_eq!(delivered_chars, 0);
                assert_eq!(total_chars, 1);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(sink.events.is_empty());

        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        let mut sink = RecordingSink {
            fail_presses: vec![keysym_for_char('b')],
            ..RecordingSink::new()
        };
        let result = type_text_cancellable(&state, &mut sink, "ab", &AtomicBool::new(false));
        match result {
            Err(PortalTextError::DispatchFailed {
                reason,
                delivered_chars,
                total_chars,
                cleanup_failures,
            }) => {
                assert!(reason.contains("press failed"));
                assert_eq!(delivered_chars, 1);
                assert_eq!(total_chars, 2);
                assert!(cleanup_failures.is_empty());
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(
            sink.events,
            vec![
                SinkEvent::Keysym(keysym_for_char('a'), true),
                SinkEvent::Keysym(keysym_for_char('a'), false),
                SinkEvent::Keysym(keysym_for_char('b'), true),
            ]
        );
        assert!(
            state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .held_inputs()
                .is_empty()
        );
    }

    fn capture_surface(
        id: &str,
        portal_node_id: Option<u32>,
        physical_origin: (i32, i32),
        physical_size: (u32, u32),
        logical_origin: Option<(i32, i32)>,
        logical_size: Option<(i32, i32)>,
    ) -> CaptureSurfaceMapping {
        CaptureSurfaceMapping {
            id: id.to_owned(),
            portal_node_id,
            physical_origin,
            physical_size,
            logical_origin,
            logical_size,
        }
    }

    fn stream_at(
        node_id: u32,
        position: Option<(i32, i32)>,
        size: Option<(i32, i32)>,
        pixel_scale: f64,
    ) -> PortalStreamSpec {
        PortalStreamSpec {
            node_id,
            position,
            size,
            pixel_scale,
        }
    }

    #[test]
    fn capture_resolution_maps_secondary_and_tracked_screens_to_bound_streams() {
        let streams = vec![
            stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0),
            stream_at(8, Some((1920, 0)), Some((1920, 1080)), 1.0),
        ];
        // Non-tracked portal capture: frames are local to the shared screen,
        // but the logical origin still places the right screen at (1920, 0).
        let portal_right = capture_surface(
            "portal-right",
            Some(8),
            (0, 0),
            (1920, 1080),
            Some((1920, 0)),
            Some((1920, 1080)),
        );
        let target = resolve_capture_point_to_portal_stream(std::slice::from_ref(&portal_right), &streams, 100, 100)
            .expect("right screen resolves");
        assert_eq!(target.node_id, 8);
        assert_eq!(target.global_logical, (2020.0, 100.0));
        assert_eq!(target.stream_local, (100.0, 100.0));

        // Plasma capture has no portal node id: bind by unique logical geometry.
        let mut plasma_right = portal_right;
        plasma_right.id = "plasma-right".to_owned();
        plasma_right.portal_node_id = None;
        let target =
            resolve_capture_point_to_portal_stream(&[plasma_right], &streams, 100, 100).expect("geometry-only binding");
        assert_eq!(target.node_id, 8);
        assert_eq!(target.global_logical, (2020.0, 100.0));
        assert_eq!(target.stream_local, (100.0, 100.0));

        // Tracked portal capture: physical layout includes the left screen's
        // 2x native pixels, so the right screen's physical origin is 3840.
        let tracked = vec![
            capture_surface("left", Some(7), (0, 0), (3840, 2160), Some((0, 0)), Some((1920, 1080))),
            capture_surface(
                "right",
                Some(8),
                (3840, 0),
                (1920, 1080),
                Some((1920, 0)),
                Some((1920, 1080)),
            ),
        ];
        let right = resolve_capture_point_to_portal_stream(&tracked, &streams, 3900, 100)
            .expect("tracked right screen resolves");
        assert_eq!(right.node_id, 8);
        assert_eq!(right.global_logical, (1980.0, 100.0));
        assert_eq!(right.stream_local, (60.0, 100.0));

        let left =
            resolve_capture_point_to_portal_stream(&tracked, &streams, 200, 100).expect("tracked left screen resolves");
        assert_eq!(left.node_id, 7);
        assert_eq!(left.global_logical, (100.0, 50.0));
        assert_eq!(left.stream_local, (100.0, 50.0));
    }

    #[test]
    fn capture_resolution_handles_negative_origins_and_mixed_scales() {
        let surfaces = vec![
            capture_surface(
                "left-hidpi",
                Some(31),
                (-3840, 0),
                (3840, 2160),
                Some((-1920, 0)),
                Some((1920, 1080)),
            ),
            capture_surface(
                "right-150",
                Some(32),
                (0, 0),
                (2880, 1620),
                Some((0, 0)),
                Some((1920, 1080)),
            ),
        ];
        let streams = vec![
            stream_at(31, Some((-1920, 0)), Some((1920, 1080)), 2.0),
            stream_at(32, Some((0, 0)), Some((1920, 1080)), 1.0),
        ];
        let left = resolve_capture_point_to_portal_stream(&surfaces, &streams, -3740, 100)
            .expect("negative-origin 2x screen resolves");
        assert_eq!(
            left,
            ResolvedPortalPointerTarget {
                node_id: 31,
                global_logical: (-1870.0, 50.0),
                stream_local: (100.0, 100.0),
            }
        );
        let left_corner =
            resolve_capture_point_to_portal_stream(&surfaces, &streams, -3840, 0).expect("top-left corner resolves");
        assert_eq!(left_corner.global_logical, (-1920.0, 0.0));
        assert_eq!(left_corner.stream_local, (0.0, 0.0));

        let right =
            resolve_capture_point_to_portal_stream(&surfaces, &streams, 300, 150).expect("1.5x screen resolves");
        assert_eq!(
            right,
            ResolvedPortalPointerTarget {
                node_id: 32,
                global_logical: (200.0, 100.0),
                stream_local: (200.0, 100.0),
            }
        );
    }

    #[test]
    fn capture_resolution_fails_closed_on_unknown_or_ambiguous_mapping() {
        let streams = vec![
            stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0),
            stream_at(8, Some((1920, 0)), Some((1920, 1080)), 1.0),
        ];
        let right = capture_surface(
            "right",
            Some(8),
            (0, 0),
            (1920, 1080),
            Some((1920, 0)),
            Some((1920, 1080)),
        );
        let mut missing_origin = right.clone();
        missing_origin.logical_origin = None;
        assert!(resolve_capture_point_to_portal_stream(&[missing_origin], &streams, 10, 10).is_err());
        let mut missing_size = right.clone();
        missing_size.logical_size = None;
        assert!(resolve_capture_point_to_portal_stream(&[missing_size], &streams, 10, 10).is_err());
        let mut zero_logical = right.clone();
        zero_logical.logical_size = Some((0, 1080));
        assert!(resolve_capture_point_to_portal_stream(&[zero_logical], &streams, 10, 10).is_err());
        let zero_physical = capture_surface("zero", Some(8), (0, 0), (0, 0), Some((0, 0)), Some((1920, 1080)));
        assert!(resolve_capture_point_to_portal_stream(&[zero_physical], &streams, 0, 0).is_err());
        assert!(resolve_capture_point_to_portal_stream(std::slice::from_ref(&right), &streams, -1, 10).is_err());
        assert!(resolve_capture_point_to_portal_stream(std::slice::from_ref(&right), &streams, 1920, 10).is_err());

        let overlapping = vec![
            right.clone(),
            capture_surface(
                "overlap",
                Some(7),
                (0, 0),
                (1920, 1080),
                Some((0, 0)),
                Some((1920, 1080)),
            ),
        ];
        assert!(
            resolve_capture_point_to_portal_stream(&overlapping, &streams, 10, 10)
                .expect_err("overlap")
                .contains("overlapping")
        );

        // No matching stream.
        let left_only = vec![stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0)];
        assert!(resolve_capture_point_to_portal_stream(std::slice::from_ref(&right), &left_only, 10, 10).is_err());

        // Ambiguous geometry: two streams claim the same logical rectangle.
        let mut ambiguous = streams.clone();
        ambiguous.push(stream_at(9, Some((1920, 0)), Some((1920, 1080)), 1.0));
        let mut geometry_only = right.clone();
        geometry_only.portal_node_id = None;
        assert!(
            resolve_capture_point_to_portal_stream(std::slice::from_ref(&geometry_only), &ambiguous, 10, 10)
                .expect_err("ambiguous streams")
                .contains("multiple portal streams")
        );

        // A claimed node id must still match the capture surface geometry;
        // never fall back to a different stream when that id exists.
        let mismatched = vec![
            stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0),
            stream_at(8, Some((1920, 0)), Some((1280, 720)), 1.0),
        ];
        assert!(
            resolve_capture_point_to_portal_stream(std::slice::from_ref(&right), &mismatched, 10, 10)
                .expect_err("node geometry mismatch")
                .contains("does not match")
        );

        // A stale portal node id that is absent from the stream list may bind
        // only through a unique exact logical geometry match.
        let mut stale_id = right.clone();
        stale_id.portal_node_id = Some(99);
        let bound =
            resolve_capture_point_to_portal_stream(&[stale_id], &streams, 100, 100).expect("unique geometry fallback");
        assert_eq!(bound.node_id, 8);

        // Invalid stream pixel scale is rejected by map_logical_to_stream.
        let bad_scale = vec![stream_at(8, Some((1920, 0)), Some((1920, 1080)), 0.0)];
        assert!(resolve_capture_point_to_portal_stream(&[right], &bad_scale, 10, 10).is_err());
    }

    #[test]
    fn dispatch_pointer_move_checks_readiness_mapping_and_send_result() {
        let surfaces = vec![capture_surface(
            "right",
            Some(8),
            (0, 0),
            (1920, 1080),
            Some((1920, 0)),
            Some((1920, 1080)),
        )];
        let streams = vec![
            stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0),
            stream_at(8, Some((1920, 0)), Some((1920, 1080)), 1.0),
        ];
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        let mut sent = Vec::new();
        let closure_state = Arc::clone(&state);
        let target =
            dispatch_pointer_move_from_capture(&state, &surfaces, &streams, 100, 100, |node_id, local_x, local_y| {
                assert!(
                    closure_state.try_lock().is_ok(),
                    "state lock must be released before dispatch"
                );
                sent.push((node_id, local_x, local_y));
                Ok(())
            })
            .expect("dispatch resolves");
        assert_eq!(target.node_id, 8);
        assert_eq!(target.global_logical, (2020.0, 100.0));
        assert_eq!(sent, vec![(8, 100.0, 100.0)]);

        let no_pointer = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            false,
        )));
        let mut calls = 0usize;
        assert!(
            dispatch_pointer_move_from_capture(&no_pointer, &surfaces, &streams, 100, 100, |_, _, _| {
                calls += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(calls, 0);

        let revoked = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            true,
            true,
        )));
        revoked.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).revoke();
        let mut calls = 0usize;
        assert!(
            dispatch_pointer_move_from_capture(&revoked, &surfaces, &streams, 100, 100, |_, _, _| {
                calls += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(calls, 0);

        let mut unmapped = surfaces.clone();
        unmapped[0].logical_origin = None;
        let mut calls = 0usize;
        assert!(
            dispatch_pointer_move_from_capture(&state, &unmapped, &streams, 100, 100, |_, _, _| {
                calls += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(calls, 0);

        let send_error = dispatch_pointer_move_from_capture(&state, &surfaces, &streams, 100, 100, |_, _, _| {
            Err("motion rejected".to_owned())
        })
        .expect_err("send failure propagates");
        assert_eq!(send_error, "motion rejected");
    }

    #[test]
    fn dispatch_pointer_move_covers_secondary_negative_and_mixed_scale_screens() {
        let state = Arc::new(Mutex::new(PortalInputSessionState::new(
            InputRouteDecision::PortalDbus,
            false,
            true,
        )));
        let streams = vec![
            stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0),
            stream_at(8, Some((1920, 0)), Some((1920, 1080)), 1.0),
            stream_at(41, Some((-1920, -300)), Some((1920, 1080)), 1.0),
        ];
        // Non-tracked secondary capture: physical frame is local at (0,0),
        // logical origin is (1920,0). Point (100,100) must hit node 8 at
        // stream-local (100,100), never the left stream at node 7.
        let secondary = vec![capture_surface(
            "portal-secondary",
            Some(8),
            (0, 0),
            (1920, 1080),
            Some((1920, 0)),
            Some((1920, 1080)),
        )];
        let mut sent = Vec::new();
        let target =
            dispatch_pointer_move_from_capture(&state, &secondary, &streams, 100, 100, |node_id, local_x, local_y| {
                sent.push((node_id, local_x, local_y));
                Ok(())
            })
            .expect("secondary screen dispatch");
        assert_eq!(target.node_id, 8);
        assert_eq!(sent, vec![(8, 100.0, 100.0)]);
        assert_ne!(target.node_id, 7);

        // Tracked 2x left screen + 1.5x right screen: right physical origin
        // is 3840 (left native width). Target (3840+300, 150) maps to logical
        // (1920+200, 100) and stream-local (200,100).
        let tracked = vec![
            capture_surface(
                "left-2x",
                Some(7),
                (0, 0),
                (3840, 2160),
                Some((0, 0)),
                Some((1920, 1080)),
            ),
            capture_surface(
                "right-150",
                Some(8),
                (3840, 0),
                (2880, 1620),
                Some((1920, 0)),
                Some((1920, 1080)),
            ),
        ];
        assert_eq!(tracked[1].physical_origin, (3840, 0));
        let mut sent = Vec::new();
        let target =
            dispatch_pointer_move_from_capture(&state, &tracked, &streams, 4140, 150, |node_id, local_x, local_y| {
                sent.push((node_id, local_x, local_y));
                Ok(())
            })
            .expect("tracked mixed scale dispatch");
        assert_eq!(
            target,
            ResolvedPortalPointerTarget {
                node_id: 8,
                global_logical: (2120.0, 100.0),
                stream_local: (200.0, 100.0),
            }
        );
        assert_eq!(sent, vec![(8, 200.0, 100.0)]);

        // Negative-origin 1.5x surface: physical (-2880,-450), logical
        // (-1920,-300). Point (-2580,-300) is offset (300,150) physical, hence
        // (200,100) logical -> global (-1720,-200), stream-local (200,100).
        let negative = vec![capture_surface(
            "negative-150",
            Some(41),
            (-2880, -450),
            (2880, 1620),
            Some((-1920, -300)),
            Some((1920, 1080)),
        )];
        let mut sent = Vec::new();
        let target = dispatch_pointer_move_from_capture(
            &state,
            &negative,
            &streams,
            -2580,
            -300,
            |node_id, local_x, local_y| {
                sent.push((node_id, local_x, local_y));
                Ok(())
            },
        )
        .expect("negative origin dispatch");
        assert_eq!(
            target,
            ResolvedPortalPointerTarget {
                node_id: 41,
                global_logical: (-1720.0, -200.0),
                stream_local: (200.0, 100.0),
            }
        );
        assert_eq!(sent, vec![(41, 200.0, 100.0)]);

        // No matching stream fails closed with zero send_motion calls.
        let no_stream = vec![stream_at(7, Some((0, 0)), Some((1920, 1080)), 1.0)];
        let mut calls = 0usize;
        assert!(
            dispatch_pointer_move_from_capture(&state, &secondary, &no_stream, 100, 100, |_, _, _| {
                calls += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(calls, 0);

        // Missing logical origin also fails closed with zero send_motion calls.
        let missing_origin = vec![capture_surface(
            "unmapped",
            Some(8),
            (0, 0),
            (1920, 1080),
            None,
            Some((1920, 1080)),
        )];
        let mut calls = 0usize;
        assert!(
            dispatch_pointer_move_from_capture(&state, &missing_origin, &streams, 10, 10, |_, _, _| {
                calls += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(calls, 0);
    }
}
