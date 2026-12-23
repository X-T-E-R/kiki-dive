// Ported from upstream vercel-labs/agent-desktop (crates/windows/src/actions/window_click.rs:33-78)
//!
//! A click at a physical screen point delivered through UI Automation only
//! when the element offers a semantic activation pattern; no synthetic input,
//! no pointer move, no focus change. When the target is a tree-less canvas
//! with no UIA interaction pattern, the only remaining rung is a shared
//! foreground click that declares `FocusSteal` + `PointerMove`: under
//! `BackgroundStrict` that rung is withheld and the call returns `PolicyDenied`
//! with zero pointer movement and zero focus change; under `Foreground` it is
//! admitted only after the point's owner is corroborated by both UIA and
//! Win32, and another window covering the point is `Covered`.

use cua_contract::MouseButton;
use serde::{Deserialize, Serialize};
use serde_json::json;
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND, POINT},
    UI::{
        Input::KeyboardAndMouse::IsWindowEnabled,
        WindowsAndMessaging::{
            GA_ROOT, GWL_STYLE, GetAncestor, GetDlgCtrlID, GetParent, GetWindowLongW, GetWindowThreadProcessId,
            IsWindow, IsWindowVisible, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COMMAND, WindowFromPoint,
        },
    },
};

use super::UiaTarget;
use super::chain::{SHARED_FOREGROUND_EFFECTS, offered, rung_with_effects};
use super::delivery_chain::{
    ActionError, ActionErrorCode, ActionStep, Deadline, DeliveryDisposition, DeliveryOutcome, InteractionPolicy,
    StepMechanism, execute_chain,
};
use super::edit_replace::{root_window_of, window_class_name, window_process_id};
use crate::desktop::win32::gdi::PhysicalPixels;
use crate::desktop::win32::uipi::check_target_integrity;

pub const NATIVE_BUTTON_CLICK_LABEL: &str = "Win32.WM_COMMAND_BN_CLICKED";
pub const INVOKE_LABEL: &str = "InvokePattern.Invoke";
pub const LEGACY_LABEL: &str = "LegacyIAccessible.DoDefaultAction";
pub const FOREGROUND_CLICK_LABEL: &str = "SharedForeground.Click";

const BS_TYPEMASK: u32 = 0x0000_000F;
const BS_DEFPUSHBUTTON: u32 = 0x0000_0001;
const SEND_TIMEOUT_MS: u128 = 2_000;
const ERROR_TIMEOUT: u32 = 1460;

/// Whether a window class names a user32 `Button` control, or a toolkit
/// superclass that keeps `"BUTTON"` as a dotted token.
pub fn is_native_button_class(class: &str) -> bool {
    class.split('.').any(|token| token.eq_ignore_ascii_case("button"))
}

/// Sends a standard user32 push-button notification (`WM_COMMAND` with
/// `BN_CLICKED = 0`) directly to the button's verified same-process parent
/// window via `SendMessageTimeoutW(SMTO_ABORTIFHUNG)`.
///
/// On Windows 11, both UIA `InvokePattern.Invoke` and MSAA
/// `LegacyIAccessible.DoDefaultAction` on a standard user32 `BUTTON` post
/// `BM_CLICK`, whose default window procedure calls `SetFocus` and activates
/// the background parent window. Direct `WM_COMMAND(BN_CLICKED)` delivers the
/// exact standard push-button command notification with zero focus change,
/// zero window activation and zero pointer movement.
///
/// Returns `Ok(false)` (without sending any message) whenever `hwnd` is not a
/// live, visible, enabled, same-PID standard push button (`BS_PUSHBUTTON` /
/// `BS_DEFPUSHBUTTON`) with a live same-PID parent and positive `u16` control
/// id, allowing non-push buttons (checkboxes, radios, split buttons) to fall
/// through to UIA patterns cleanly.
pub fn click_native_push_button(
    hwnd: isize,
    expected_pid: u32,
    expected_root_hwnd: isize,
    deadline: Deadline,
) -> Result<bool, ActionError> {
    if hwnd == 0 || expected_pid == 0 || expected_root_hwnd == 0 {
        return Ok(false);
    }
    let button_hwnd = hwnd as HWND;
    // SAFETY: IsWindow, IsWindowVisible and IsWindowEnabled only read
    // window-manager state for the caller-supplied handle.
    if unsafe { IsWindow(button_hwnd) } == 0
        || unsafe { IsWindowVisible(button_hwnd) } == 0
        || unsafe { IsWindowEnabled(button_hwnd) } == 0
    {
        return Ok(false);
    }
    if window_process_id(hwnd) != Some(expected_pid) {
        return Ok(false);
    }
    let expected_root = root_window_of(expected_root_hwnd).or(Some(expected_root_hwnd));
    if root_window_of(hwnd) != expected_root {
        return Ok(false);
    }
    if !window_class_name(hwnd).is_some_and(|class| is_native_button_class(&class)) {
        return Ok(false);
    }
    // SAFETY: GetWindowLongW(GWL_STYLE) reads the window's style bitmask.
    let style = unsafe { GetWindowLongW(button_hwnd, GWL_STYLE) } as u32;
    if (style & BS_TYPEMASK) > BS_DEFPUSHBUTTON {
        return Ok(false);
    }
    // SAFETY: GetParent reads the button's parent window handle.
    let parent = unsafe { GetParent(button_hwnd) };
    if parent.is_null() || unsafe { IsWindow(parent) } == 0 {
        return Ok(false);
    }
    if window_process_id(parent as isize) != Some(expected_pid) {
        return Ok(false);
    }
    if root_window_of(parent as isize) != expected_root {
        return Ok(false);
    }
    // SAFETY: GetDlgCtrlID reads the child control's integer identifier.
    let raw_id = unsafe { GetDlgCtrlID(button_hwnd) };
    let Ok(ctrl_id) = u16::try_from(raw_id) else {
        return Ok(false);
    };
    if ctrl_id == 0 {
        return Ok(false);
    }
    check_target_integrity(parent as isize, "WM_COMMAND(BN_CLICKED)")?;
    deadline.ensure_remaining()?;
    let timeout = deadline.remaining().as_millis().clamp(1, SEND_TIMEOUT_MS) as u32;
    let mut result: usize = 0;
    // BN_CLICKED is 0, so MAKEWPARAM(ctrl_id, BN_CLICKED) == ctrl_id as usize.
    // SAFETY: `parent` and `button_hwnd` were just verified as live windows of
    // `expected_pid` under `expected_root_hwnd`, `result` is a valid out
    // pointer, and SMTO_ABORTIFHUNG bounds a hung owner by `timeout`.
    let ok = unsafe {
        SendMessageTimeoutW(
            parent,
            WM_COMMAND,
            usize::from(ctrl_id),
            hwnd,
            SMTO_ABORTIFHUNG,
            timeout,
            &mut result,
        )
    };
    if ok == 0 {
        // SAFETY: GetLastError reads the thread-local error from the failed
        // SendMessageTimeoutW call immediately above.
        let last = unsafe { GetLastError() };
        let code = if last == ERROR_TIMEOUT {
            ActionErrorCode::DeadlineExceeded
        } else {
            ActionErrorCode::ActionFailed
        };
        // A timed-out or zero return from SendMessageTimeoutW cannot prove the
        // target window never executed the command (e.g. a slow save handler):
        // report `Unknown` so upper layers inspect state instead of replaying.
        return Err(ActionError::new(
            code,
            format!(
                "SendMessageTimeoutW(WM_COMMAND, BN_CLICKED) for button {hwnd:#x} timed out or failed (GetLastError={last})"
            ),
        )
        .with_details(json!({
            "hwnd": hwnd,
            "parent_hwnd": parent as isize,
            "ctrl_id": ctrl_id,
            "win32_error": last,
            "timeout_ms": timeout,
        }))
        .with_delivery(DeliveryDisposition::Unknown));
    }
    Ok(true)
}

const CLICK_SUGGESTION: &str =
    "Refresh the snapshot and retry, or target an element that advertises Invoke or a Legacy default action.";

/// The two opinions about the window that owns a screen point: what UI
/// Automation's hit element reports, and what Win32's `WindowFromPoint`
/// reports. WPF, WinUI and Chromium content hosts one tree in one native
/// window, so its UI Automation hit has no window handle of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitIdentity {
    pub uia_pid: Option<u32>,
    pub uia_root: Option<isize>,
    pub win32_root: Option<isize>,
    pub win32_pid: Option<u32>,
}

/// Admit a click at a point only when UIA and Win32 agree the point belongs to
/// `target_hwnd` of `target_pid`.
pub fn admit_hit(identity: HitIdentity, target_pid: u32, target_hwnd: isize) -> Result<(), ActionError> {
    if identity.uia_pid.is_some_and(|pid| pid != target_pid) {
        return Err(covered(
            "Another application's window covers this point of the window",
            identity,
        ));
    }
    if identity.uia_root.is_some_and(|root| root != target_hwnd) {
        return Err(covered("Another window covers this point of the window", identity));
    }
    if identity.win32_root.is_some_and(|root| root != target_hwnd) {
        if identity.win32_pid.is_some_and(|pid| pid != target_pid) {
            return Err(covered(
                "Another application's window covers this point of the window",
                identity,
            ));
        }
        return Err(covered("Another window covers this point of the window", identity));
    }
    let owned = identity.uia_pid == Some(target_pid)
        && (identity.uia_root == Some(target_hwnd)
            || (identity.uia_root.is_none() && identity.win32_root == Some(target_hwnd)));
    if owned {
        return Ok(());
    }
    Err(ActionError::new(
        ActionErrorCode::ActionFailed,
        "The window at this point could not be established",
    )
    .with_suggestion("Read the window again, or click a ref from a fresh snapshot")
    .not_delivered()
    .with_details(json!({
        "hit": identity,
        "target_pid": target_pid,
        "target_hwnd": target_hwnd,
    })))
}

fn covered(message: &'static str, identity: HitIdentity) -> ActionError {
    ActionError::new(ActionErrorCode::Covered, message)
        .with_suggestion("Bring the target window to the foreground or click an uncovered point")
        .not_delivered()
        .with_details(json!({ "hit": identity }))
}

/// The owner of a physical screen point according to Win32: the root window
/// returned by `GetAncestor(WindowFromPoint(point), GA_ROOT)` and its process
/// id, both `None` when no window covers the point or the metrics scope cannot
/// be entered.
///
/// // UNTESTED: the live hit test needs a real on-screen window at the queried
/// point; `admit_hit` is covered by unit tests and the host dual-window
/// experiment exercises this live path.
pub fn win32_point_owner(x: i32, y: i32) -> (Option<isize>, Option<u32>) {
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return (None, None);
    };
    let point = POINT { x, y };
    // SAFETY: WindowFromPoint and GetAncestor only read window-manager state
    // for the current physical desktop context entered above.
    let under = unsafe { WindowFromPoint(point) };
    if under.is_null() {
        return (None, None);
    }
    let root = unsafe { GetAncestor(under, GA_ROOT) };
    let root = if root.is_null() { under } else { root };
    let mut pid = 0u32;
    // SAFETY: GetWindowThreadProcessId writes into the valid out pointer.
    unsafe { GetWindowThreadProcessId(root, &mut pid) };
    (Some(root as isize), (pid != 0).then_some(pid))
}

/// UI Automation activation access and shared foreground click delivery for
/// window-relative clicks, backed by the single UIA instance
/// (`cua_a11y::win32_uia_bridge::Win32UiaBridge`).
///
/// Probes (`invoke_pattern_available`, `legacy_default_action`) are read-only.
/// `invoke` and `perform_legacy_default_action` run without taking the
/// foreground (`SetAutoSetFocus(false)`). `hit_identity` and `foreground_click`
/// are only reached from the shared-foreground rung, which the policy gates.
pub trait UiaClickBackend {
    /// Fail-closed UIPI integrity pre-flight for `target.window_hwnd`.
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        check_target_integrity(target.window_hwnd, operation)
    }

    /// Native Win32 button `(hwnd, expected_pid)` when `target` is backed by a
    /// standard user32 `Button` control belonging to `target.window_hwnd`.
    /// Default returns `Ok(None)`.
    fn native_button_handle(&self, _target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
        Ok(None)
    }

    /// Delivers a no-focus `WM_COMMAND(BN_CLICKED)` notification for a native
    /// Win32 push button owned by `expected_root_hwnd`. Default calls
    /// [`click_native_push_button`].
    fn click_native_button(
        &self,
        hwnd: isize,
        expected_pid: u32,
        expected_root_hwnd: isize,
        deadline: Deadline,
    ) -> Result<bool, ActionError> {
        click_native_push_button(hwnd, expected_pid, expected_root_hwnd, deadline)
    }

    /// Whether `InvokePattern` is advertised.
    fn invoke_pattern_available(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// Runs `InvokePattern.Invoke`. `Ok(true)` delivered, `Ok(false)` absent.
    fn invoke(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// The element's LegacyIAccessible default action text, when it names one.
    fn legacy_default_action(&self, target: &UiaTarget) -> Result<Option<String>, ActionError>;

    /// Runs `LegacyIAccessible.DoDefaultAction`. `Ok(true)` delivered,
    /// `Ok(false)` absent.
    fn perform_legacy_default_action(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// Both opinions of the window owning physical screen point `(x, y)`: the
    /// UIA element at the point (pid + root window) and `win32_point_owner`.
    fn hit_identity(&self, x: i32, y: i32) -> Result<HitIdentity, ActionError>;

    /// Shared foreground click at physical screen point `(x, y)`. Only called
    /// from the rung declaring `FocusSteal` + `PointerMove`.
    fn foreground_click(&self, x: i32, y: i32, button: MouseButton, deadline: Deadline) -> Result<(), ActionError>;
}

/// Delivers a window click at physical screen point `point` with `button`.
///
/// Semantic rungs (`InvokePattern.Invoke`, `LegacyIAccessible.DoDefaultAction`)
/// take no foreground and run under every policy. A tree-less canvas without
/// a UIA interaction pattern leaves only the shared foreground rung, which
/// declares `FocusSteal` + `PointerMove`: `BackgroundStrict` returns
/// `PolicyDenied` naming the withheld mechanism with zero pointer movement,
/// zero focus change and zero hit test; `Preferred`/`Foreground` corroborate
/// the point owner with `admit_hit` and then invoke `foreground_click`.
pub fn deliver_window_click(
    backend: &dyn UiaClickBackend,
    target: &UiaTarget,
    point: (i32, i32),
    button: MouseButton,
    policy: InteractionPolicy,
    deadline: Deadline,
) -> Result<Vec<ActionStep>, ActionError> {
    backend.verify_target_uipi(target, "window_click")?;
    // Primary semantic activation (`WM_COMMAND_BN_CLICKED`, `InvokePattern.Invoke`,
    // `LegacyIAccessible.DoDefaultAction`) is strictly left-button semantics:
    // right/middle clicks must never silently activate a primary button (such as
    // Save) and instead require an authorised shared-foreground click.
    let is_primary_left = button == MouseButton::Left;
    let native_button = if is_primary_left {
        backend.native_button_handle(target)?
    } else {
        None
    };
    let invokable = is_primary_left && backend.invoke_pattern_available(target)?;
    let default_action = if is_primary_left {
        backend.legacy_default_action(target)?
    } else {
        None
    };
    let legacy_available = default_action
        .as_deref()
        .is_some_and(|action| !action.trim().is_empty());
    let (x, y) = point;
    let mut native_push = || {
        let Some((hwnd, expected_pid)) = native_button else {
            return Ok(DeliveryOutcome::NotDelivered);
        };
        if !backend.click_native_button(hwnd, expected_pid, target.window_hwnd, deadline)? {
            return Ok(DeliveryOutcome::NotDelivered);
        }
        Ok(DeliveryOutcome::DeliveredUnverified)
    };
    let mut invoke = || {
        if !backend.invoke(target)? {
            return Ok(DeliveryOutcome::NotDelivered);
        }
        Ok(DeliveryOutcome::DeliveredUnverified)
    };
    let mut legacy = || {
        if !backend.perform_legacy_default_action(target)? {
            return Ok(DeliveryOutcome::NotDelivered);
        }
        Ok(DeliveryOutcome::DeliveredUnverified)
    };
    let mut shared_click = || {
        let identity = backend.hit_identity(x, y)?;
        admit_hit(identity, target.pid, target.window_hwnd)?;
        backend.foreground_click(x, y, button, deadline)?;
        Ok(DeliveryOutcome::DeliveredUnverified)
    };
    execute_chain(
        &mut offered([
            rung_with_effects(
                NATIVE_BUTTON_CLICK_LABEL,
                native_button.is_some(),
                &[],
                StepMechanism::SemanticApi,
                &mut native_push,
            ),
            rung_with_effects(INVOKE_LABEL, invokable, &[], StepMechanism::SemanticApi, &mut invoke),
            rung_with_effects(
                LEGACY_LABEL,
                legacy_available,
                &[],
                StepMechanism::SemanticApi,
                &mut legacy,
            ),
            rung_with_effects(
                FOREGROUND_CLICK_LABEL,
                true,
                SHARED_FOREGROUND_EFFECTS,
                StepMechanism::PhysicalSynthetic,
                &mut shared_click,
            ),
        ]),
        policy,
        deadline,
        CLICK_SUGGESTION,
    )
}

/// Performs a shared foreground click at physical `(x, y)` through the Win32
/// input ledger: moves the pointer, presses `button`, releases it.
///
/// // UNTESTED: drives the real system pointer; requires a host window at the
/// point and is covered by the dual-window host experiment, not unit tests.
pub fn win32_foreground_click(
    target_hwnd: isize,
    x: i32,
    y: i32,
    button: MouseButton,
    deadline: Deadline,
) -> Result<(), ActionError> {
    check_target_integrity(target_hwnd, "foreground_click")?;
    deadline.ensure_remaining()?;
    crate::desktop::win32::input::move_to(x, y).map_err(|error| {
        ActionError::new(
            ActionErrorCode::Backend,
            format!("foreground click pointer move failed: {error}"),
        )
        .not_delivered()
    })?;
    deadline.ensure_remaining().map_err(|error| {
        ActionError::new(
            ActionErrorCode::DeadlineExceeded,
            format!("{}; the pointer was moved but no button was pressed", error.message),
        )
        .not_delivered()
    })?;
    crate::desktop::win32::input::button(button, true).map_err(|error| {
        ActionError::new(
            ActionErrorCode::Backend,
            format!("foreground click button down failed: {error}"),
        )
        .unknown_delivery()
    })?;
    crate::desktop::win32::input::button(button, false).map_err(|error| {
        ActionError::new(
            ActionErrorCode::Backend,
            format!("foreground click button up failed after button down: {error}"),
        )
        .delivered_unverified()
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use cua_contract::OperationMode;
    use serde_json::Value;

    use super::*;
    use crate::desktop::win32::actions::delivery_chain::DeliveryDisposition;

    const TARGET_PID: u32 = 4;
    const TARGET_HWND: isize = 77;
    const OTHER_HWND: isize = 99;

    fn identity(uia: (Option<u32>, Option<isize>), win32: (Option<isize>, Option<u32>)) -> HitIdentity {
        HitIdentity {
            uia_pid: uia.0,
            uia_root: uia.1,
            win32_root: win32.0,
            win32_pid: win32.1,
        }
    }

    #[test]
    fn a_hit_of_the_target_process_and_window_is_admitted() {
        let hit = identity(
            (Some(TARGET_PID), Some(TARGET_HWND)),
            (Some(TARGET_HWND), Some(TARGET_PID)),
        );
        assert!(admit_hit(hit, TARGET_PID, TARGET_HWND).is_ok());
    }

    #[test]
    fn a_uia_hit_with_no_window_handle_is_admitted_when_win32_names_the_target() {
        let hit = identity((Some(TARGET_PID), None), (Some(TARGET_HWND), Some(TARGET_PID)));
        assert!(admit_hit(hit, TARGET_PID, TARGET_HWND).is_ok());
    }

    #[test]
    fn another_process_covering_the_point_is_covered() {
        let hit = identity((Some(9), Some(OTHER_HWND)), (Some(OTHER_HWND), Some(9)));
        let error = admit_hit(hit, TARGET_PID, TARGET_HWND).expect_err("covered");
        assert_eq!(error.code, ActionErrorCode::Covered);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert!(error.message.contains("Another application"));
    }

    #[test]
    fn a_uia_hit_of_another_window_is_covered() {
        let hit = identity(
            (Some(TARGET_PID), Some(OTHER_HWND)),
            (Some(TARGET_HWND), Some(TARGET_PID)),
        );
        let error = admit_hit(hit, TARGET_PID, TARGET_HWND).expect_err("another window");
        assert_eq!(error.code, ActionErrorCode::Covered);
        assert!(error.message.contains("Another window"));
    }

    #[test]
    fn a_win32_hit_of_another_window_is_covered() {
        let hit = identity((Some(TARGET_PID), None), (Some(OTHER_HWND), Some(TARGET_PID)));
        let error = admit_hit(hit, TARGET_PID, TARGET_HWND).expect_err("another window");
        assert_eq!(error.code, ActionErrorCode::Covered);
        assert!(error.message.contains("Another window"));
    }

    #[test]
    fn a_win32_hit_of_another_application_is_covered() {
        let hit = identity((Some(TARGET_PID), None), (Some(OTHER_HWND), Some(9)));
        let error = admit_hit(hit, TARGET_PID, TARGET_HWND).expect_err("another application");
        assert_eq!(error.code, ActionErrorCode::Covered);
        assert!(error.message.contains("Another application"));
    }

    #[test]
    fn an_unestablished_owner_is_not_covered() {
        let hit = identity((Some(TARGET_PID), None), (None, None));
        let error = admit_hit(hit, TARGET_PID, TARGET_HWND).expect_err("unestablished");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert!(!error.message.contains("covers"));
        let nothing = admit_hit(HitIdentity::default(), TARGET_PID, TARGET_HWND);
        assert_eq!(nothing.expect_err("nothing").code, ActionErrorCode::ActionFailed);
    }

    #[derive(Default)]
    struct FakeClickBackend {
        uipi_error: Option<ActionError>,
        native_button: Option<(isize, u32)>,
        native_button_result: Option<Result<bool, ActionError>>,
        invoke_available: bool,
        invoke_result: Option<Result<bool, ActionError>>,
        default_action: Option<String>,
        legacy_result: Option<Result<bool, ActionError>>,
        hit: Option<Result<HitIdentity, ActionError>>,
        click_result: Option<Result<(), ActionError>>,
        native_button_calls: Cell<u32>,
        invoke_calls: Cell<u32>,
        legacy_calls: Cell<u32>,
        hit_calls: Cell<u32>,
        click_calls: Cell<u32>,
        last_click: RefCell<Option<(i32, i32, MouseButton)>>,
    }

    impl UiaClickBackend for FakeClickBackend {
        fn verify_target_uipi(&self, _target: &UiaTarget, _operation: &str) -> Result<(), ActionError> {
            match &self.uipi_error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }

        fn native_button_handle(&self, _target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
            Ok(self.native_button)
        }

        fn click_native_button(
            &self,
            _hwnd: isize,
            _expected_pid: u32,
            _expected_root_hwnd: isize,
            _deadline: Deadline,
        ) -> Result<bool, ActionError> {
            self.native_button_calls.set(self.native_button_calls.get() + 1);
            self.native_button_result.clone().unwrap_or(Ok(false))
        }

        fn invoke_pattern_available(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            Ok(self.invoke_available)
        }

        fn invoke(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            self.invoke_calls.set(self.invoke_calls.get() + 1);
            self.invoke_result.clone().unwrap_or(Ok(false))
        }

        fn legacy_default_action(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
            Ok(self.default_action.clone())
        }

        fn perform_legacy_default_action(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            self.legacy_calls.set(self.legacy_calls.get() + 1);
            self.legacy_result.clone().unwrap_or(Ok(false))
        }

        fn hit_identity(&self, _x: i32, _y: i32) -> Result<HitIdentity, ActionError> {
            self.hit_calls.set(self.hit_calls.get() + 1);
            self.hit.clone().unwrap_or(Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                "no hit configured",
            )))
        }

        fn foreground_click(
            &self,
            x: i32,
            y: i32,
            button: MouseButton,
            _deadline: Deadline,
        ) -> Result<(), ActionError> {
            self.click_calls.set(self.click_calls.get() + 1);
            *self.last_click.borrow_mut() = Some((x, y, button));
            self.click_result.clone().unwrap_or(Ok(()))
        }
    }

    fn target() -> UiaTarget {
        UiaTarget {
            window_hwnd: TARGET_HWND,
            pid: TARGET_PID,
            handle: 3,
        }
    }

    fn deadline() -> Deadline {
        Deadline::after(std::time::Duration::from_secs(5))
    }

    fn matching_hit() -> HitIdentity {
        identity(
            (Some(TARGET_PID), Some(TARGET_HWND)),
            (Some(TARGET_HWND), Some(TARGET_PID)),
        )
    }

    #[test]
    fn a_semantic_invoke_delivers_without_touching_pointer_or_focus() {
        let backend = FakeClickBackend {
            invoke_available: true,
            invoke_result: Some(Ok(true)),
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        for mode in [
            OperationMode::BackgroundStrict,
            OperationMode::Preferred,
            OperationMode::Foreground,
        ] {
            let steps = deliver_window_click(
                &backend,
                &target(),
                (10, 20),
                MouseButton::Left,
                InteractionPolicy::from_operation_mode(mode),
                deadline(),
            )
            .expect("semantic invoke");
            assert_eq!(steps.len(), 1);
            assert_eq!(steps[0].label, INVOKE_LABEL);
            assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredUnverified);
            assert_eq!(backend.hit_calls.get(), 0);
            assert_eq!(backend.click_calls.get(), 0);
        }
        assert_eq!(backend.invoke_calls.get(), 3);
        assert_eq!(backend.legacy_calls.get(), 0);
    }

    #[test]
    fn a_legacy_default_action_delivers_when_invoke_is_absent_or_declines() {
        let backend = FakeClickBackend {
            invoke_available: false,
            default_action: Some("Open".into()),
            legacy_result: Some(Ok(true)),
            ..Default::default()
        };
        let steps = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect("legacy action");
        assert_eq!(steps[0].label, LEGACY_LABEL);
        assert_eq!(backend.invoke_calls.get(), 0);
        assert_eq!(backend.hit_calls.get(), 0);
        assert_eq!(backend.click_calls.get(), 0);

        let declining = FakeClickBackend {
            invoke_available: true,
            invoke_result: Some(Ok(false)),
            default_action: Some("Activate".into()),
            legacy_result: Some(Ok(true)),
            ..Default::default()
        };
        let steps = deliver_window_click(
            &declining,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect("legacy fallback");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].label, INVOKE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::NotDelivered);
        assert_eq!(steps[1].label, LEGACY_LABEL);
        assert_eq!(declining.click_calls.get(), 0);
    }

    #[test]
    fn a_treeless_canvas_in_background_strict_is_policy_denied_with_zero_pointer_or_focus_work() {
        let backend = FakeClickBackend {
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        let error = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect_err("strict refuses shared foreground click");
        assert_eq!(error.code, ActionErrorCode::PolicyDenied);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["mechanisms"], json!([FOREGROUND_CLICK_LABEL]));
        assert_eq!(error.details["foreground_effect"], json!(true));
        assert_eq!(
            error.details["withheld_mechanisms"][0]["effects"],
            json!(["focus_steal", "pointer_move"])
        );
        assert_eq!(error.details["operation_mode"], json!("background_strict"));
        assert_eq!(backend.invoke_calls.get() + backend.legacy_calls.get(), 0);
        assert_eq!(
            backend.hit_calls.get(),
            0,
            "nothing may even hit-test once the rung is withheld"
        );
        assert_eq!(backend.click_calls.get(), 0, "zero pointer/focus effect");
    }

    #[test]
    fn a_treeless_canvas_in_foreground_delivers_after_dual_owner_admission() {
        let backend = FakeClickBackend {
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        let steps = deliver_window_click(
            &backend,
            &target(),
            (123, 456),
            MouseButton::Right,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect("foreground click");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].label, FOREGROUND_CLICK_LABEL);
        assert_eq!(steps[0].mechanism, StepMechanism::PhysicalSynthetic);
        assert!(steps[0].outcome.settles());
        assert_eq!(backend.hit_calls.get(), 1);
        assert_eq!(backend.click_calls.get(), 1);
        assert_eq!(*backend.last_click.borrow(), Some((123, 456, MouseButton::Right)));
    }

    #[test]
    fn a_treeless_canvas_in_preferred_still_delivers_via_the_authorised_fallback() {
        let backend = FakeClickBackend {
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        let steps = deliver_window_click(
            &backend,
            &target(),
            (1, 2),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::Preferred),
            deadline(),
        )
        .expect("preferred fallback");
        assert_eq!(steps[0].label, FOREGROUND_CLICK_LABEL);
        assert_eq!(backend.click_calls.get(), 1);
    }

    #[test]
    fn a_covered_point_in_foreground_is_refused_before_any_click() {
        for hit in [
            identity((Some(9), Some(OTHER_HWND)), (Some(OTHER_HWND), Some(9))),
            identity(
                (Some(TARGET_PID), Some(OTHER_HWND)),
                (Some(TARGET_HWND), Some(TARGET_PID)),
            ),
            identity((Some(TARGET_PID), None), (Some(OTHER_HWND), Some(9))),
        ] {
            let backend = FakeClickBackend {
                hit: Some(Ok(hit)),
                ..Default::default()
            };
            let error = deliver_window_click(
                &backend,
                &target(),
                (10, 20),
                MouseButton::Left,
                InteractionPolicy::from_operation_mode(OperationMode::Foreground),
                deadline(),
            )
            .expect_err("covered point");
            assert_eq!(error.code, ActionErrorCode::Covered);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
            assert_eq!(backend.click_calls.get(), 0);
        }
    }

    #[test]
    fn an_unestablished_point_owner_in_foreground_is_refused_before_any_click() {
        let backend = FakeClickBackend {
            hit: Some(Ok(identity((Some(TARGET_PID), None), (None, None)))),
            ..Default::default()
        };
        let error = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect_err("unestablished");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(backend.click_calls.get(), 0);
    }

    #[test]
    fn an_hit_identity_backend_error_stops_before_the_click() {
        let backend = FakeClickBackend {
            hit: Some(Err(ActionError::new(
                ActionErrorCode::Backend,
                "UIA element from point failed",
            ))),
            ..Default::default()
        };
        let error = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect_err("hit backend error");
        assert_eq!(error.code, ActionErrorCode::Backend);
        assert_eq!(backend.click_calls.get(), 0);
    }

    #[test]
    fn foreground_click_error_is_propagated_and_stops_the_chain() {
        let backend = FakeClickBackend {
            hit: Some(Ok(matching_hit())),
            click_result: Some(Err(
                ActionError::new(ActionErrorCode::Backend, "SendInput failed").delivered_unverified()
            )),
            ..Default::default()
        };
        let error = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect_err("click failed");
        assert_eq!(error.code, ActionErrorCode::Backend);
        assert_eq!(error.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(backend.click_calls.get(), 1);
    }

    #[test]
    fn hit_identity_serializes_both_opinions() {
        let hit = matching_hit();
        let value: Value = serde_json::to_value(hit).unwrap();
        assert_eq!(value["uia_pid"], json!(TARGET_PID));
        assert_eq!(value["uia_root"], json!(TARGET_HWND));
        assert_eq!(value["win32_root"], json!(TARGET_HWND));
        assert_eq!(value["win32_pid"], json!(TARGET_PID));
    }

    #[test]
    fn native_button_class_matches_user32_and_winforms() {
        for class in ["Button", "BUTTON", "WindowsForms10.BUTTON.app.0.141b42a_r6_ad1"] {
            assert!(is_native_button_class(class), "{class}");
        }
        for class in ["", "Edit", "ButtonBar", "Chrome_RenderWidgetHostHWND"] {
            assert!(!is_native_button_class(class), "{class}");
        }
    }

    #[test]
    fn primary_activation_rungs_are_left_button_only_and_right_middle_refuse_in_background_strict() {
        let backend = FakeClickBackend {
            native_button: Some((0x1234, TARGET_PID)),
            native_button_result: Some(Ok(true)),
            invoke_available: true,
            invoke_result: Some(Ok(true)),
            default_action: Some("Press".into()),
            legacy_result: Some(Ok(true)),
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        let left_steps = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect("native button left click");
        assert_eq!(left_steps.len(), 1);
        assert_eq!(left_steps[0].label, NATIVE_BUTTON_CLICK_LABEL);
        assert_eq!(backend.native_button_calls.get(), 1);
        assert_eq!(backend.invoke_calls.get(), 0);
        assert_eq!(backend.legacy_calls.get(), 0);

        for non_primary in [MouseButton::Right, MouseButton::Middle] {
            let error = deliver_window_click(
                &backend,
                &target(),
                (10, 20),
                non_primary,
                InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
                deadline(),
            )
            .expect_err("right/middle click must refuse in BackgroundStrict rather than activating primary action");
            assert_eq!(error.code, ActionErrorCode::PolicyDenied);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        }
        assert_eq!(backend.native_button_calls.get(), 1);
        assert_eq!(backend.invoke_calls.get(), 0);
        assert_eq!(backend.legacy_calls.get(), 0);
        assert_eq!(backend.click_calls.get(), 0);

        let fg_right = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Right,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect("foreground right click");
        assert_eq!(fg_right[0].label, FOREGROUND_CLICK_LABEL);
        assert_eq!(backend.invoke_calls.get(), 0);
        assert_eq!(backend.legacy_calls.get(), 0);
        assert_eq!(backend.click_calls.get(), 1);
        assert_eq!(*backend.last_click.borrow(), Some((10, 20, MouseButton::Right)));
    }

    #[test]
    fn unreadable_uipi_target_refuses_click_with_zero_activation_or_input() {
        use crate::desktop::win32::uipi::{TargetIntegrity, UIPI_ELEVATED_WINDOW_CODE, evaluate_target_integrity};

        let uipi_err =
            evaluate_target_integrity(0x2000, false, TargetIntegrity::Unreadable(5), 0x77, 4, "window_click")
                .expect_err("unreadable token must fail closed");
        let backend = FakeClickBackend {
            uipi_error: Some(uipi_err),
            native_button: Some((0x1234, TARGET_PID)),
            native_button_result: Some(Ok(true)),
            invoke_available: true,
            invoke_result: Some(Ok(true)),
            hit: Some(Ok(matching_hit())),
            ..Default::default()
        };
        let error = deliver_window_click(
            &backend,
            &target(),
            (10, 20),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::Foreground),
            deadline(),
        )
        .expect_err("UIPI failure must block click");
        assert_eq!(error.code, ActionErrorCode::PermissionDenied);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["code"], json!(UIPI_ELEVATED_WINDOW_CODE));
        assert_eq!(backend.native_button_calls.get(), 0);
        assert_eq!(backend.invoke_calls.get(), 0);
        assert_eq!(backend.hit_calls.get(), 0);
        assert_eq!(backend.click_calls.get(), 0);
    }

    #[test]
    fn native_push_button_sends_wm_command_without_activation_and_skips_checkboxes() {
        use std::{
            ptr::{null, null_mut},
            sync::atomic::{AtomicUsize, Ordering},
        };
        use windows_sys::Win32::{
            Foundation::{LPARAM, LRESULT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                BS_AUTOCHECKBOX, BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW,
                WM_ACTIVATE, WM_SETFOCUS, WNDCLASSEXW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
                WS_VISIBLE,
            },
        };

        const PUSH_ID: usize = 4201;
        const CHECK_ID: usize = 4202;
        static PUSH_CLICKS: AtomicUsize = AtomicUsize::new(0);
        static CHECK_CLICKS: AtomicUsize = AtomicUsize::new(0);
        static ACTIVATIONS: AtomicUsize = AtomicUsize::new(0);
        static CLASS_SEQ: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            unsafe {
                match msg {
                    WM_COMMAND if ((wparam >> 16) & 0xFFFF) == 0 => match wparam & 0xFFFF {
                        PUSH_ID => {
                            PUSH_CLICKS.fetch_add(1, Ordering::SeqCst);
                        }
                        CHECK_ID => {
                            CHECK_CLICKS.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    },
                    WM_ACTIVATE if (wparam & 0xFFFF) != 0 => {
                        ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
                    }
                    WM_SETFOCUS => {
                        ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }

        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
        let class_name = wide(&format!(
            "RustCuaNativeButtonTest-{}-{}",
            std::process::id(),
            CLASS_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let instance = unsafe { GetModuleHandleW(null()) };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        assert_ne!(unsafe { RegisterClassExW(&wc) }, 0);
        let title = wide("RustCua native button test");
        let parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                -32000,
                -32000,
                160,
                80,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        assert!(!parent.is_null());
        let btn_class = wide("BUTTON");
        let push_label = wide("Save");
        let push_btn = unsafe {
            CreateWindowExW(
                0,
                btn_class.as_ptr(),
                push_label.as_ptr(),
                WS_CHILD | WS_VISIBLE | (BS_PUSHBUTTON as u32),
                8,
                8,
                60,
                24,
                parent,
                PUSH_ID as _,
                instance,
                null(),
            )
        };
        let check_label = wide("Auto");
        let check_btn = unsafe {
            CreateWindowExW(
                0,
                btn_class.as_ptr(),
                check_label.as_ptr(),
                WS_CHILD | WS_VISIBLE | (BS_AUTOCHECKBOX as u32),
                76,
                8,
                60,
                24,
                parent,
                CHECK_ID as _,
                instance,
                null(),
            )
        };
        assert!(!push_btn.is_null() && !check_btn.is_null());

        let pid = std::process::id();
        let parent_hwnd = parent as isize;
        let other_parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                -32000,
                -32000,
                160,
                80,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        assert!(!other_parent.is_null());
        let before_clicks = PUSH_CLICKS.load(Ordering::SeqCst);
        let before_activations = ACTIVATIONS.load(Ordering::SeqCst);

        // Wrong PID must be refused without sending.
        assert!(
            !click_native_push_button(push_btn as isize, pid.wrapping_add(1), parent_hwnd, deadline())
                .expect("wrong pid returns false")
        );
        // Same-PID different top-level window must be refused without sending (W11-01).
        assert!(
            !click_native_push_button(push_btn as isize, pid, other_parent as isize, deadline())
                .expect("same-PID sibling window returns false")
        );
        // Checkbox must fall through (Ok(false)), never firing BN_CLICKED here.
        assert!(
            !click_native_push_button(check_btn as isize, pid, parent_hwnd, deadline())
                .expect("checkbox returns false")
        );
        assert_eq!(CHECK_CLICKS.load(Ordering::SeqCst), 0);

        // Real Save button through deliver_window_click: Right-click in BackgroundStrict
        // must refuse with save_count == 0; Left-click delivers save_count == 1 (W11-02).
        struct RealButtonBackend {
            button_hwnd: isize,
            pid: u32,
        }
        impl UiaClickBackend for RealButtonBackend {
            fn native_button_handle(&self, _target: &UiaTarget) -> Result<Option<(isize, u32)>, ActionError> {
                Ok(Some((self.button_hwnd, self.pid)))
            }
            fn invoke_pattern_available(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                Ok(true)
            }
            fn invoke(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                panic!("InvokePattern must not run for Right-click or after native Left-click")
            }
            fn legacy_default_action(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
                Ok(Some("Press".into()))
            }
            fn perform_legacy_default_action(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
                panic!("Legacy must not run for Right-click or after native Left-click")
            }
            fn hit_identity(&self, _x: i32, _y: i32) -> Result<HitIdentity, ActionError> {
                panic!("BackgroundStrict must not hit-test")
            }
            fn foreground_click(&self, _x: i32, _y: i32, _b: MouseButton, _d: Deadline) -> Result<(), ActionError> {
                panic!("BackgroundStrict must not foreground click")
            }
        }
        let real_backend = RealButtonBackend {
            button_hwnd: push_btn as isize,
            pid,
        };
        let real_target = UiaTarget {
            window_hwnd: parent_hwnd,
            pid,
            handle: 1,
        };
        let right_err = deliver_window_click(
            &real_backend,
            &real_target,
            (0, 0),
            MouseButton::Right,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect_err("right click on Save button must refuse");
        assert_eq!(right_err.code, ActionErrorCode::PolicyDenied);
        assert_eq!(
            PUSH_CLICKS.load(Ordering::SeqCst),
            before_clicks,
            "right-click save_count must stay 0"
        );

        let left_steps = deliver_window_click(
            &real_backend,
            &real_target,
            (0, 0),
            MouseButton::Left,
            InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict),
            deadline(),
        )
        .expect("left click on Save button delivers");
        assert_eq!(left_steps[0].label, NATIVE_BUTTON_CLICK_LABEL);
        assert_eq!(PUSH_CLICKS.load(Ordering::SeqCst), before_clicks + 1);
        assert_eq!(ACTIVATIONS.load(Ordering::SeqCst), before_activations);

        unsafe {
            DestroyWindow(other_parent);
            DestroyWindow(parent);
        }
    }

    #[test]
    fn slow_save_parent_timeout_reports_unknown_and_executes_once() {
        use std::ptr::{null, null_mut};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };
        use std::time::Duration;
        use windows_sys::Win32::{
            Foundation::{LPARAM, LRESULT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
                PostMessageW, RegisterClassExW, TranslateMessage, WM_QUIT, WNDCLASSEXW, WS_CHILD, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
            },
        };

        const SLOW_SAVE_ID: usize = 4301;
        static SLOW_SAVE_COUNT: AtomicUsize = AtomicUsize::new(0);
        static SLOW_BTN_SEQ: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn slow_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if msg == WM_COMMAND && ((wparam >> 16) & 0xFFFF) == 0 && (wparam & 0xFFFF) == SLOW_SAVE_ID {
                SLOW_SAVE_COUNT.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(180));
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let (tx, rx) = mpsc::channel::<(isize, isize)>();
        let worker = std::thread::spawn(move || {
            let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
            let class_name = wide(&format!(
                "RustCuaSlowSaveBtn-{}-{}",
                std::process::id(),
                SLOW_BTN_SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let instance = unsafe { GetModuleHandleW(null()) };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(slow_proc),
                hInstance: instance,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            assert_ne!(unsafe { RegisterClassExW(&wc) }, 0);
            let title = wide("slow save parent");
            let parent = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    -32000,
                    -32000,
                    160,
                    80,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                )
            };
            let btn_class = wide("BUTTON");
            let label = wide("Save");
            let button = unsafe {
                CreateWindowExW(
                    0,
                    btn_class.as_ptr(),
                    label.as_ptr(),
                    WS_CHILD | WS_VISIBLE | (BS_PUSHBUTTON as u32),
                    8,
                    8,
                    60,
                    24,
                    parent,
                    SLOW_SAVE_ID as _,
                    instance,
                    null(),
                )
            };
            let _ = tx.send((parent as isize, button as isize));
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                if msg.message == WM_QUIT {
                    break;
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            unsafe {
                DestroyWindow(parent);
            }
        });

        let (parent_hwnd, button_hwnd) = rx.recv_timeout(Duration::from_secs(3)).expect("slow save window ready");
        let before = SLOW_SAVE_COUNT.load(Ordering::SeqCst);
        let error = click_native_push_button(
            button_hwnd,
            std::process::id(),
            parent_hwnd,
            Deadline::after(Duration::from_millis(40)),
        )
        .expect_err("slow save handler must time out");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(
            error.delivery,
            DeliveryDisposition::Unknown,
            "timed-out WM_COMMAND must report Unknown, never NotDelivered"
        );
        std::thread::sleep(Duration::from_millis(220));
        assert_eq!(
            SLOW_SAVE_COUNT.load(Ordering::SeqCst),
            before + 1,
            "slow handler executed exactly once"
        );
        unsafe {
            let _ = PostMessageW(parent_hwnd as HWND, WM_QUIT, 0, 0);
        }
        let _ = worker.join();
    }
}
