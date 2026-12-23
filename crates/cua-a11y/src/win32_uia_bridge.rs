//! Windows single-UIA-instance action and hit-corroboration bridge.
//!
//! [`Win32UiaBridge`] borrows the one `xa11y_windows::WindowsProvider` the
//! process owns and routes every read and write through that provider's
//! single `IUIAutomation` client and handle table. It never creates a second
//! UI Automation instance, focuses elements only through the provider's
//! explicit `Provider::focus` verb (`SetFocus`, never a synthetic click), and
//! never reads a secure field's value (`IsPassword` is consulted before any
//! read).
//!
//! The bridge implements [`SavedRefResolver`] over
//! `WindowsProvider::{window_root_element, resolve_cached_element_alive}` and
//! exposes the primitive-level helpers the root crate's `UiaValueBackend` /
//! `UiaClickBackend` adapters forward to.

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetWindowThreadProcessId, IsWindow, WindowFromPoint,
};
use xa11y_core::{ElementData, Error as A11yError, NodeIdentity, Provider, Role};
use xa11y_windows::{WindowsProvider, check_target as check_uipi_hwnd};

use crate::resolve::{ResolveError, SavedRef, SavedRefResolver};

/// Maximum number of elements one window observation may visit before the
/// observation is refused as incomplete (a truncated walk must never decide a
/// capture proof).
const MAX_ENUMERATED_ELEMENTS: usize = 50_000;
/// Maximum tree depth walked for one window observation.
const MAX_WALK_DEPTH: usize = 64;

/// A neutral element target addressed by the action helpers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeTarget {
    /// Top-level (or host) window the element belongs to.
    pub window_hwnd: isize,
    /// Owning process id of the element.
    pub pid: u32,
    /// Provider element handle from the captured `ElementData`.
    pub handle: u64,
}

/// The two opinions about the window owning a physical screen point: the UIA
/// element at the point (its pid and root window) and Win32
/// `WindowFromPoint` + `GetAncestor(GA_ROOT)` + `GetWindowThreadProcessId`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeHitIdentity {
    pub uia_pid: Option<u32>,
    pub uia_root: Option<isize>,
    pub win32_root: Option<isize>,
    pub win32_pid: Option<u32>,
}

/// Errors returned by the bridge helpers.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    /// Target window or process is protected by UIPI (elevated or unreadable token).
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// The element no longer names a live platform node (or belongs to a different window).
    #[error("element stale: {0}")]
    Stale(String),
    /// The element has no such affordance; the delivery ladder may fall
    /// through to its next rung.
    #[error("affordance not supported: {0}")]
    NotSupported(String),
    /// A platform call failed.
    #[error("backend error: {0}")]
    Backend(String),
}

impl From<A11yError> for BridgeError {
    fn from(error: A11yError) -> Self {
        match error {
            A11yError::PermissionDenied { instructions } => BridgeError::PermissionDenied(instructions),
            A11yError::ElementStale { reason, element } => BridgeError::Stale(format!("{reason}: {element}")),
            A11yError::ActionNotSupported { action, role } => {
                BridgeError::NotSupported(format!("{action} not supported on {role}"))
            }
            A11yError::TextValueNotSupported => BridgeError::NotSupported("TextValueNotSupported".to_string()),
            other => BridgeError::Backend(other.to_string()),
        }
    }
}

impl From<BridgeError> for ResolveError {
    fn from(error: BridgeError) -> Self {
        match error {
            BridgeError::Stale(message) => ResolveError::StaleRef(message),
            BridgeError::PermissionDenied(message)
            | BridgeError::NotSupported(message)
            | BridgeError::Backend(message) => ResolveError::Backend(message),
        }
    }
}

/// Bridge over the process's single UI Automation provider.
#[derive(Clone, Copy)]
pub struct Win32UiaBridge<'a>(&'a WindowsProvider);

impl<'a> Win32UiaBridge<'a> {
    /// Wraps an already-constructed provider; no UIA client is created here.
    pub const fn new(provider: &'a WindowsProvider) -> Self {
        Self(provider)
    }

    /// The single provider this bridge borrows.
    pub const fn provider(&self) -> &'a WindowsProvider {
        self.0
    }

    fn probe(target: &BridgeTarget) -> ElementData {
        let mut element = ElementData::for_role(Role::Unknown);
        element.handle = target.handle;
        element.pid = Some(target.pid);
        element
    }

    /// The element's own native window handle, or `None` for a windowless
    /// element.
    pub fn native_window_handle(&self, target: &BridgeTarget) -> Result<Option<isize>, BridgeError> {
        Ok(self.0.native_window_handle(&Self::probe(target))?)
    }

    /// The nearest native window of the element (its own or an ancestor's).
    pub fn host_window_handle(&self, target: &BridgeTarget) -> Result<Option<isize>, BridgeError> {
        Ok(self.0.host_window_handle(&Self::probe(target))?)
    }

    /// The element's Win32 window class name, when it reports one.
    pub fn element_class_name(&self, target: &BridgeTarget) -> Result<Option<String>, BridgeError> {
        Ok(self.0.element_class_name(&Self::probe(target))?)
    }

    /// Whether UIA marks the element as secure text (`IsPassword`).
    pub fn is_password_element(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        Ok(self.0.is_password_element(&Self::probe(target))?)
    }

    /// Whether the element has a writable `ValuePattern`.
    pub fn value_pattern_writable(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        Ok(self.0.value_pattern_writable(&Self::probe(target))?)
    }

    /// Whether the element has a writable `RangeValuePattern`.
    pub fn range_value_pattern_writable(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        Ok(self.0.range_value_pattern_writable(&Self::probe(target))?)
    }

    /// Fail-closed UIPI target integrity pre-flight via `xa11y-windows`.
    pub fn check_uipi_target(&self, hwnd: isize, operation: &str) -> Result<(), BridgeError> {
        if hwnd == 0 {
            return Ok(());
        }
        Ok(check_uipi_hwnd(HWND(hwnd as *mut core::ffi::c_void), operation)?)
    }

    /// Verifies that `target`'s host window belongs to `target.window_hwnd`
    /// (rejecting same-PID sibling windows) and clears UIPI integrity pre-flight.
    pub fn verify_target_window_and_uipi(&self, target: &BridgeTarget, operation: &str) -> Result<(), BridgeError> {
        if target.window_hwnd != 0 {
            self.check_uipi_target(target.window_hwnd, operation)?;
            if let Some(host) = self.host_window_handle(target)? {
                if !hwnd_belongs_to_target(host, target.pid, target.window_hwnd) {
                    return Err(BridgeError::Stale(format!(
                        "target handle {:#x} host window {host:#x} does not belong to window {:#x} (pid {})",
                        target.handle, target.window_hwnd, target.pid
                    )));
                }
            }
        }
        Ok(())
    }

    /// `ValuePattern.SetValue` through the provider's single UIA client.
    ///
    /// `Ok(false)` means the element exposes no writable ValuePattern; other
    /// failures are errors and stop the delivery chain.
    pub fn set_value_pattern(&self, target: &BridgeTarget, value: &str) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "ValuePattern.SetValue")?;
        match Provider::set_value(self.0, &Self::probe(target), value) {
            Ok(()) => Ok(true),
            Err(A11yError::TextValueNotSupported) | Err(A11yError::ActionNotSupported { .. }) => Ok(false),
            Err(error) => Err(BridgeError::from(error)),
        }
    }

    /// `RangeValuePattern.SetValue` through the provider's single UIA client.
    pub fn set_range_value_pattern(&self, target: &BridgeTarget, value: f64) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "RangeValuePattern.SetValue")?;
        match Provider::set_numeric_value(self.0, &Self::probe(target), value) {
            Ok(()) => Ok(true),
            Err(A11yError::ActionNotSupported { .. }) => Ok(false),
            Err(error) => Err(BridgeError::from(error)),
        }
    }

    /// `LegacyIAccessible.SetValue`.
    pub fn set_legacy_value(&self, target: &BridgeTarget, value: &str) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "LegacyIAccessible.SetValue")?;
        Ok(self.0.set_legacy_value(&Self::probe(target), value)?)
    }

    /// `IsPassword`-gated ValuePattern read back; `Ok(None)` when withheld.
    pub fn read_value_gated(&self, target: &BridgeTarget) -> Result<Option<String>, BridgeError> {
        Ok(self.0.read_value_gated(&Self::probe(target))?)
    }

    /// `IsPassword`-gated RangeValuePattern read back.
    pub fn read_numeric_value(&self, target: &BridgeTarget) -> Result<Option<f64>, BridgeError> {
        Ok(self.0.read_numeric_value(&Self::probe(target))?)
    }

    /// Whether `InvokePattern` is currently advertised.
    pub fn invoke_pattern_available(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        Ok(self.0.invoke_pattern_available(&Self::probe(target))?)
    }

    /// Runs `InvokePattern.Invoke` (only when that pattern is advertised).
    /// `Ok(false)` means nothing was invoked.
    pub fn invoke(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "InvokePattern.Invoke")?;
        let probe = Self::probe(target);
        if !self.0.invoke_pattern_available(&probe)? {
            return Ok(false);
        }
        match Provider::press(self.0, &probe) {
            Ok(()) => Ok(true),
            Err(A11yError::ActionNotSupported { .. }) | Err(A11yError::TextValueNotSupported) => Ok(false),
            Err(error) => Err(BridgeError::from(error)),
        }
    }

    /// Moves keyboard focus to `target` through the provider's explicit
    /// `Provider::focus` verb (`IUIAutomationElement::SetFocus`) and reads the
    /// fresh focused state and identity back from the same UIA provider.
    ///
    /// Returns `Ok(true)` only when the exact same node (matched by live
    /// UIA identity) reports `focused == true` after the call. `Ok(false)`
    /// means the call completed but focus could not be confirmed on that
    /// node. This never synthesizes a click or changes the element's value.
    pub fn focus_element(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "focus")?;
        let probe = Self::probe(target);
        let identity = self.0.resolve_cached_element_alive(&probe)?;
        Provider::focus(self.0, &probe).map_err(BridgeError::from)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
        loop {
            match self.fresh_focused_state(target, &identity) {
                Ok(Some(true)) => return Ok(true),
                Ok(Some(false) | None) => {
                    if std::time::Instant::now() >= deadline {
                        return Ok(false);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // `Provider::focus` already succeeded; a post-focus tree-readback
                // error must surface as unverified delivery rather than
                // `not_executed / executed: 0` (D07).
                Err(_) => return Ok(false),
            }
        }
    }

    /// Reads the live [`NodeIdentity`] of `target` after the same window
    /// ownership and UIPI checks used by actions. `element_pid` overrides the
    /// probe's owning-application pid so hosted windows compare consistently
    /// with the identity captured at snapshot time.
    pub fn live_identity_for(
        &self,
        target: &BridgeTarget,
        element_pid: Option<u32>,
    ) -> Result<NodeIdentity, BridgeError> {
        self.verify_target_window_and_uipi(target, "identity")?;
        let mut probe = Self::probe(target);
        if let Some(pid) = element_pid {
            probe.pid = Some(pid);
        }
        Ok(self.0.resolve_cached_element_alive(&probe)?)
    }

    /// Walks a fresh cached snapshot of `target.window_hwnd` looking for the
    /// node whose live provider identity equals `expected`, then returns its
    /// freshly sampled keyboard-focus state.
    fn fresh_focused_state(
        &self,
        target: &BridgeTarget,
        expected: &NodeIdentity,
    ) -> Result<Option<bool>, BridgeError> {
        const MAX_VERIFY_ELEMENTS: usize = 4096;
        const MAX_VERIFY_DEPTH: usize = 48;
        let root = self.0.window_root_element(target.window_hwnd)?;
        let mut stack = vec![(root, 0usize)];
        let mut visited = 0usize;
        while let Some((element, depth)) = stack.pop() {
            visited += 1;
            if visited > MAX_VERIFY_ELEMENTS {
                return Ok(None);
            }
            if let Ok(identity) = Provider::identity(self.0, &element)
                && identity == *expected
            {
                return Ok(Some(element.states.focused));
            }
            if depth >= MAX_VERIFY_DEPTH {
                continue;
            }
            match self.0.get_children(Some(&element)) {
                Ok(children) => {
                    for child in children.into_iter().rev() {
                        stack.push((child, depth + 1));
                    }
                }
                Err(A11yError::ElementStale { .. }) => {}
                Err(error) => return Err(BridgeError::from(error)),
            }
        }
        Ok(None)
    }

    /// The element's MSAA default action when it is its sole primary
    /// activation, else `None`.
    pub fn legacy_default_action(&self, target: &BridgeTarget) -> Result<Option<String>, BridgeError> {
        Ok(self.0.legacy_default_action(&Self::probe(target))?)
    }

    /// Performs `LegacyIAccessible.DoDefaultAction` when it is the element's
    /// primary activation.
    pub fn perform_legacy_default_action(&self, target: &BridgeTarget) -> Result<bool, BridgeError> {
        self.verify_target_window_and_uipi(target, "LegacyIAccessible.DoDefaultAction")?;
        Ok(self.0.perform_legacy_default_action(&Self::probe(target))?)
    }

    /// The native edit window of `target` when its class is a user32 Edit or
    /// RichEdit class, it has its own native window, its live process id
    /// matches `target.pid`, and its `GA_ROOT` matches `target.window_hwnd`.
    pub fn native_edit_window(&self, target: &BridgeTarget) -> Result<Option<(isize, u32)>, BridgeError> {
        let Some(class) = self.element_class_name(target)? else {
            return Ok(None);
        };
        if !is_native_edit_class(&class) {
            return Ok(None);
        }
        let Some(hwnd) = self.native_window_handle(target)? else {
            return Ok(None);
        };
        Ok(hwnd_belongs_to_target(hwnd, target.pid, target.window_hwnd).then_some((hwnd, target.pid)))
    }

    /// The native button window of `target` when its class is a user32 Button
    /// class (or dotted WinForms superclass), it has its own native window,
    /// its live process id matches `target.pid`, and its `GA_ROOT` matches
    /// `target.window_hwnd` (rejecting same-PID sibling windows).
    pub fn native_button_window(&self, target: &BridgeTarget) -> Result<Option<(isize, u32)>, BridgeError> {
        let Some(class) = self.element_class_name(target)? else {
            return Ok(None);
        };
        if !is_native_button_class(&class) {
            return Ok(None);
        }
        let Some(hwnd) = self.native_window_handle(target)? else {
            return Ok(None);
        };
        Ok(hwnd_belongs_to_target(hwnd, target.pid, target.window_hwnd).then_some((hwnd, target.pid)))
    }

    /// Both opinions of the window owning physical screen point `(x, y)`: UIA
    /// `ElementFromPoint` on this provider's single automation client, and
    /// Win32 `WindowFromPoint` + `GetAncestor(GA_ROOT)` under a per-monitor
    /// V2 DPI scope.
    pub fn hit_identity(&self, x: i32, y: i32) -> Result<BridgeHitIdentity, BridgeError> {
        let _dpi = PhysicalDpiScope::enter();
        let (uia_pid, uia_root) = match self.0.element_from_point_identity(x, y)? {
            Some((pid, root, _element)) => (Some(pid), root),
            None => (None, None),
        };
        let (win32_root, win32_pid) = win32_point_owner(x, y);
        Ok(BridgeHitIdentity {
            uia_pid,
            uia_root,
            win32_root,
            win32_pid,
        })
    }
}

impl SavedRefResolver for Win32UiaBridge<'_> {
    fn resolve_strict(&self, entry: &SavedRef) -> Result<(ElementData, NodeIdentity), ResolveError> {
        let Some(handle) = entry.element_handle else {
            return Err(ResolveError::StaleRef(format!(
                "saved ref on window {:#x} carries no provider handle",
                entry.window_hwnd
            )));
        };
        let mut probe = ElementData::for_role(entry.role);
        probe.handle = handle;
        probe.pid = Some(entry.pid);
        probe.name = entry.name.clone();
        match self.0.resolve_cached_element_alive(&probe) {
            Ok(identity) => Ok((probe, identity)),
            Err(error) => Err(map_provider_error_for_resolve(error)),
        }
    }

    fn enumerate_window_elements(
        &self,
        window_hwnd: isize,
        pid: u32,
    ) -> Result<Vec<(ElementData, NodeIdentity)>, ResolveError> {
        let root = self
            .0
            .window_root_element(window_hwnd)
            .map_err(map_provider_error_for_resolve)?;
        if let Some(root_pid) = root.pid
            && root_pid != pid
        {
            return Err(ResolveError::StaleRef(format!(
                "window {window_hwnd:#x} now belongs to pid {root_pid}, expected pid {pid}"
            )));
        }
        let mut out = Vec::new();
        let mut stack = vec![(root, 0usize)];
        let mut visited = 0usize;
        while let Some((element, depth)) = stack.pop() {
            visited += 1;
            if visited > MAX_ENUMERATED_ELEMENTS {
                return Err(ResolveError::Backend(format!(
                    "observation of window {window_hwnd:#x} exceeded {MAX_ENUMERATED_ELEMENTS} elements; refusing an incomplete capture proof"
                )));
            }
            match self.0.identity(&element) {
                Ok(identity) => out.push((element.clone(), identity)),
                Err(A11yError::ElementStale { .. }) => {}
                Err(error) => return Err(map_provider_error_for_resolve(error)),
            }
            if depth >= MAX_WALK_DEPTH {
                continue;
            }
            let children = self
                .0
                .get_children(Some(&element))
                .map_err(map_provider_error_for_resolve)?;
            for child in children {
                stack.push((child, depth + 1));
            }
        }
        Ok(out)
    }
}

fn map_provider_error_for_resolve(error: A11yError) -> ResolveError {
    match error {
        A11yError::ElementStale { .. } => ResolveError::StaleRef(error.to_string()),
        other => ResolveError::Backend(other.to_string()),
    }
}

/// Whether `class` names a user32 Edit or RichEdit control, or a toolkit
/// superclass that keeps the class name as a dotted token.
pub fn is_native_edit_class(class: &str) -> bool {
    class.split('.').any(|token| {
        let token = token.to_ascii_lowercase();
        token == "edit" || token.starts_with("richedit")
    })
}

/// Whether `class` names a user32 Button control, or a toolkit superclass
/// that keeps `"BUTTON"` as a dotted token.
pub fn is_native_button_class(class: &str) -> bool {
    class.split('.').any(|token| token.eq_ignore_ascii_case("button"))
}

fn window_process_id(hwnd: isize) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: GetWindowThreadProcessId writes into the valid out pointer.
    let thread = unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut core::ffi::c_void), Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some(pid)
}

/// Top-level root ancestor (`GA_ROOT`) of `hwnd` when `hwnd` is a live window.
pub fn root_window_of(hwnd: isize) -> Option<isize> {
    if hwnd == 0 {
        return None;
    }
    let raw = HWND(hwnd as *mut core::ffi::c_void);
    // SAFETY: IsWindow only inspects window-manager validity for `raw`.
    if !unsafe { IsWindow(Some(raw)) }.as_bool() {
        return None;
    }
    // SAFETY: GetAncestor only reads parent chain links for a live window.
    let root = unsafe { GetAncestor(raw, GA_ROOT) };
    let root = if root.0.is_null() { raw } else { root };
    Some(root.0 as isize)
}

/// Returns `true` only when `hwnd` is a live window owned by `expected_pid`
/// whose `GA_ROOT` equals `expected_root_hwnd`'s `GA_ROOT`.
pub fn hwnd_belongs_to_target(hwnd: isize, expected_pid: u32, expected_root_hwnd: isize) -> bool {
    if hwnd == 0 || expected_pid == 0 || expected_root_hwnd == 0 {
        return false;
    }
    if window_process_id(hwnd) != Some(expected_pid) {
        return false;
    }
    let expected_root = root_window_of(expected_root_hwnd).or(Some(expected_root_hwnd));
    root_window_of(hwnd) == expected_root
}

/// The Win32 owner of a physical screen point: root window and pid.
fn win32_point_owner(x: i32, y: i32) -> (Option<isize>, Option<u32>) {
    // SAFETY: WindowFromPoint and GetAncestor only read window-manager state
    // under the per-monitor V2 DPI scope entered by the caller.
    let under = unsafe { WindowFromPoint(POINT { x, y }) };
    if under.0.is_null() {
        return (None, None);
    }
    // SAFETY: GetAncestor walks up the window tree from a handle returned by
    // WindowFromPoint; a null result is handled below by keeping `under`.
    let root = unsafe { GetAncestor(under, GA_ROOT) };
    let root = if root.0.is_null() { under } else { root };
    let raw = root.0 as isize;
    (Some(raw), window_process_id(raw))
}

/// RAII per-monitor V2 DPI scope for the Win32 hit test in this module.
struct PhysicalDpiScope(Option<DPI_AWARENESS_CONTEXT>);

impl PhysicalDpiScope {
    fn enter() -> Self {
        // SAFETY: SetThreadDpiAwarenessContext switches only the calling
        // thread and returns the previous context to restore on drop.
        let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self((!previous.0.is_null()).then_some(previous))
    }
}

impl Drop for PhysicalDpiScope {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            // SAFETY: restoring the exact context returned by enter().
            unsafe {
                let _ = SetThreadDpiAwarenessContext(previous);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_edit_classes_match_user32_and_dotted_toolkit_tokens() {
        for class in [
            "Edit",
            "RICHEDIT50W",
            "RichEdit20W",
            "WindowsForms10.EDIT.app.0.141b42a_r6_ad1",
            "WindowsForms10.RichEdit20W.app.0.141b42a_r6_ad1",
        ] {
            assert!(is_native_edit_class(class), "{class}");
        }
        for class in ["", "Button", "ComboBox", "Editor", "Chrome_RenderWidgetHostHWND"] {
            assert!(!is_native_edit_class(class), "{class}");
        }
    }

    #[test]
    fn native_button_classes_match_user32_and_dotted_toolkit_tokens() {
        for class in ["Button", "BUTTON", "WindowsForms10.BUTTON.app.0.141b42a_r6_ad1"] {
            assert!(is_native_button_class(class), "{class}");
        }
        for class in ["", "Edit", "ButtonBar", "Chrome_RenderWidgetHostHWND"] {
            assert!(!is_native_button_class(class), "{class}");
        }
    }

    #[test]
    fn provider_stale_errors_map_to_stale_ref_and_others_to_backend() {
        let stale = map_provider_error_for_resolve(A11yError::stale(xa11y_core::StaleReason::Removed, "button Save"));
        assert!(matches!(stale, ResolveError::StaleRef(_)), "{stale:?}");
        let backend = map_provider_error_for_resolve(A11yError::platform(-1, "COM failure"));
        assert!(matches!(backend, ResolveError::Backend(_)), "{backend:?}");
        let bridge_stale: ResolveError = BridgeError::Stale("gone".into()).into();
        assert!(matches!(bridge_stale, ResolveError::StaleRef(_)));
        let bridge_unsupported: ResolveError = BridgeError::NotSupported("none".into()).into();
        assert!(matches!(bridge_unsupported, ResolveError::Backend(_)));
    }

    #[test]
    fn null_hwnd_has_no_process_id() {
        assert_eq!(window_process_id(0), None);
        assert_eq!(root_window_of(0), None);
        assert!(!hwnd_belongs_to_target(0, 1, 1));
    }

    #[test]
    fn permission_denied_preserves_uipi_error_variant() {
        let err = BridgeError::from(A11yError::PermissionDenied {
            instructions: format!("{}: blocked", xa11y_windows::UIPI_ELEVATED_WINDOW_CODE),
        });
        assert!(matches!(err, BridgeError::PermissionDenied(ref msg) if msg.contains("uipi_elevated_window")));
    }

    #[test]
    fn same_pid_sibling_window_fails_root_ownership_check() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_CHILD, WS_POPUP,
        };
        use windows::core::w;

        // SAFETY: creates two off-screen top-level windows and one child button
        // in this process, verifies root ownership, and destroys them.
        let win_a = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("win_a"),
                WS_POPUP,
                -32000,
                -32000,
                100,
                60,
                None,
                None,
                None,
                None,
            )
        }
        .expect("win_a");
        // SAFETY: creates a second off-screen top-level window in this process.
        let win_b = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("win_b"),
                WS_POPUP,
                -32000,
                -32000,
                100,
                60,
                None,
                None,
                None,
                None,
            )
        }
        .expect("win_b");
        // SAFETY: creates a child button owned by `win_a` in this process.
        let btn_a = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Save"),
                WS_CHILD,
                4,
                4,
                40,
                20,
                Some(win_a),
                None,
                None,
                None,
            )
        }
        .expect("btn_a");

        let pid = std::process::id();
        assert!(hwnd_belongs_to_target(btn_a.0 as isize, pid, win_a.0 as isize));
        assert!(
            !hwnd_belongs_to_target(btn_a.0 as isize, pid, win_b.0 as isize),
            "control in window A must never satisfy same-PID window B target"
        );
        assert!(!hwnd_belongs_to_target(btn_a.0 as isize, pid + 1, win_a.0 as isize));

        // SAFETY: destroys the two test windows created by this test thread.
        unsafe {
            let _ = DestroyWindow(win_b);
            let _ = DestroyWindow(win_a);
        }
    }
}
