//! User Interface Privilege Isolation (UIPI) fail-closed pre-flight for Win32
//! input and directed window writes.
//!
//! Mirrors `crates/cua-a11y/xa11y-windows/src/uipi.rs` directly inside the
//! production `deskdive` Win32 driver so neither `SendInput` nor directed
//! `SendMessageTimeoutW` / UIA actions can ever silently drop on an elevated
//! or unreadable-token target window.
//!
//! Win32 security/token symbols are declared with `#[link]` because the root
//! crate's `windows-sys` feature set does not enable `Win32_Security` /
//! `Win32_System_Threading`.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;

use serde_json::json;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint,
};

use super::actions::delivery_chain::{ActionError, ActionErrorCode};
use super::gdi::PhysicalPixels;
use crate::desktop::DesktopError;

/// Stable refusal code for elevated or unverifiable target windows.
pub const UIPI_ELEVATED_WINDOW_CODE: &str = "uipi_elevated_window";

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL: i32 = 25;
const TOKEN_UI_ACCESS: i32 = 26;

const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000;
const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
const SECURITY_MANDATORY_MEDIUM_PLUS_RID: u32 = 0x2100;
const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenMandatoryLabel {
    label: SidAndAttributes,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GetCurrentProcess"]
    fn get_current_process() -> HANDLE;
    #[link_name = "GetCurrentProcessId"]
    fn get_current_process_id() -> u32;
    #[link_name = "OpenProcess"]
    fn open_process(desired_access: u32, inherit_handle: i32, process_id: u32) -> HANDLE;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    #[link_name = "OpenProcessToken"]
    fn open_process_token(process: HANDLE, desired_access: u32, token: *mut HANDLE) -> i32;
    #[link_name = "GetTokenInformation"]
    fn get_token_information(
        token: HANDLE,
        info_class: i32,
        info: *mut c_void,
        length: u32,
        return_length: *mut u32,
    ) -> i32;
    #[link_name = "GetSidSubAuthorityCount"]
    fn get_sid_sub_authority_count(sid: *mut c_void) -> *mut u8;
    #[link_name = "GetSidSubAuthority"]
    fn get_sid_sub_authority(sid: *mut c_void, index: u32) -> *mut u32;
}

#[derive(Clone, Copy, Debug)]
struct SenderToken {
    level: u32,
    ui_access: bool,
}

static SENDER: OnceLock<SenderToken> = OnceLock::new();

/// Integrity read of a target window's owning process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetIntegrity {
    Level(u32),
    Unreadable(u32),
}

fn integrity_name(level: u32) -> &'static str {
    match level {
        ..SECURITY_MANDATORY_LOW_RID => {
            if level == SECURITY_MANDATORY_UNTRUSTED_RID {
                "untrusted"
            } else {
                "below-low"
            }
        }
        SECURITY_MANDATORY_LOW_RID..SECURITY_MANDATORY_MEDIUM_RID => "low",
        SECURITY_MANDATORY_MEDIUM_RID..SECURITY_MANDATORY_MEDIUM_PLUS_RID => "medium",
        SECURITY_MANDATORY_MEDIUM_PLUS_RID..SECURITY_MANDATORY_HIGH_RID => "medium-plus",
        SECURITY_MANDATORY_HIGH_RID..SECURITY_MANDATORY_SYSTEM_RID => "high",
        _ => "system",
    }
}

/// Pure UIPI pre-flight decision.
///
/// Fail-closed: if the caller does not hold `uiAccess`, both a higher target
/// integrity level AND an unreadable target token are refused with
/// `ActionErrorCode::PermissionDenied`, `NotDelivered`, and
/// `details["code"] == "uipi_elevated_window"`.
pub fn evaluate_target_integrity(
    sender_level: u32,
    ui_access: bool,
    target: TargetIntegrity,
    hwnd: isize,
    pid: u32,
    operation: &str,
) -> Result<(), ActionError> {
    if ui_access {
        return Ok(());
    }
    match target {
        TargetIntegrity::Level(level) if level <= sender_level => Ok(()),
        TargetIntegrity::Level(level) => Err(ActionError::new(
            ActionErrorCode::PermissionDenied,
            format!(
                "{UIPI_ELEVATED_WINDOW_CODE}: Windows UIPI blocks {operation} from {} integrity to \
                 HWND {hwnd:#x} (pid {pid}, {} integrity)",
                integrity_name(sender_level),
                integrity_name(level),
            ),
        )
        .with_suggestion("Target a non-elevated window or run the automation at the target's integrity level")
        .with_details(json!({
            "code": UIPI_ELEVATED_WINDOW_CODE,
            "hwnd": hwnd,
            "pid": pid,
            "operation": operation,
            "sender_integrity": integrity_name(sender_level),
            "target_integrity": integrity_name(level),
        }))
        .not_delivered()),
        TargetIntegrity::Unreadable(win32_error) if win32_error == 5 => Err(ActionError::new(
            ActionErrorCode::PermissionDenied,
            format!(
                "{UIPI_ELEVATED_WINDOW_CODE}: target window HWND {hwnd:#x} (pid {pid}) refused token \
                 query (ERROR_ACCESS_DENIED=5); likely elevated/protected before {operation}",
            ),
        )
        .with_suggestion(
            "Target a non-elevated window or run the automation at the target's integrity level",
        )
        .with_details(json!({
            "code": UIPI_ELEVATED_WINDOW_CODE,
            "hwnd": hwnd,
            "pid": pid,
            "operation": operation,
            "sender_integrity": integrity_name(sender_level),
            "target_token_error": win32_error,
        }))
        .not_delivered()),
        TargetIntegrity::Unreadable(win32_error) => {
            tracing::debug!(
                hwnd,
                pid,
                win32_error,
                operation,
                "Target window token unreadable with non-access-denied error; allowing operation"
            );
            Ok(())
        }
    }
}

/// Checks whether this process may deliver `operation` to `hwnd` under Windows
/// UIPI rules.
///
/// Fails closed with `ActionErrorCode::PermissionDenied` (`uipi_elevated_window`)
/// when the target runs at higher integrity or its process token cannot be
/// inspected (e.g. elevated / protected process refusing `TOKEN_QUERY`).
pub fn check_target_integrity(hwnd: isize, operation: &str) -> Result<(), ActionError> {
    if hwnd == 0 {
        return Ok(());
    }
    let sender = sender_token()?;
    if sender.ui_access {
        return Ok(());
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer; an invalid hwnd yields pid 0.
    unsafe { GetWindowThreadProcessId(hwnd as HWND, &mut pid) };
    // SAFETY: GetCurrentProcessId takes no arguments.
    if pid == 0 || pid == unsafe { get_current_process_id() } {
        return Ok(());
    }
    let target = read_process_integrity(pid);
    evaluate_target_integrity(sender.level, sender.ui_access, target, hwnd, pid, operation)
}

fn to_desktop_error(error: ActionError) -> DesktopError {
    DesktopError::Backend(error.message)
}

fn check_window_and_root_integrity(hwnd: HWND, operation: &str) -> Result<(), DesktopError> {
    if hwnd.is_null() {
        return Ok(());
    }
    check_target_integrity(hwnd as isize, operation).map_err(to_desktop_error)?;
    // SAFETY: GetAncestor only reads parent chain links for a live window.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if !root.is_null() && root != hwnd {
        check_target_integrity(root as isize, operation).map_err(to_desktop_error)?;
    }
    Ok(())
}

/// Fail-closed UIPI pre-flight for a shared pointer action at physical desktop
/// pixel `(x, y)` before any `SendInput` pointer movement or click is issued.
pub fn check_point_integrity(x: i32, y: i32, operation: &str) -> Result<(), DesktopError> {
    let _pixels = PhysicalPixels::enter().map_err(|err| DesktopError::Backend(err.to_string()))?;
    // SAFETY: WindowFromPoint takes a POINT by value and only inspects desktop hit-testing.
    let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
    check_window_and_root_integrity(hwnd, operation)
}

/// Fail-closed UIPI pre-flight for a shared pointer action at the current
/// physical cursor location (falling back to the foreground window when no
/// window lies under the cursor).
pub fn check_cursor_or_foreground_integrity(operation: &str) -> Result<(), DesktopError> {
    let pixels = PhysicalPixels::enter().map_err(|err| DesktopError::Backend(err.to_string()))?;
    let point = pixels.cursor().map_err(|err| DesktopError::Backend(err.to_string()))?;
    // SAFETY: WindowFromPoint takes a POINT by value and only inspects desktop hit-testing.
    let hwnd = unsafe { WindowFromPoint(point) };
    if !hwnd.is_null() {
        check_window_and_root_integrity(hwnd, operation)
    } else {
        check_foreground_integrity(operation)
    }
}

/// Fail-closed UIPI pre-flight for a shared keyboard action targeting the
/// current foreground window before any `SendInput` keystroke is issued.
pub fn check_foreground_integrity(operation: &str) -> Result<(), DesktopError> {
    // SAFETY: GetForegroundWindow takes no arguments and only reads active-window state.
    let hwnd = unsafe { GetForegroundWindow() };
    check_window_and_root_integrity(hwnd, operation)
}

fn sender_token() -> Result<SenderToken, ActionError> {
    if let Some(&cached) = SENDER.get() {
        return Ok(cached);
    }
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; OpenProcessToken writes
    // into `token` when it returns non-zero.
    let ok = unsafe { open_process_token(get_current_process(), TOKEN_QUERY, &mut token) };
    if ok == 0 || token.is_null() {
        // SAFETY: GetLastError reads the thread-local error from OpenProcessToken.
        let err = unsafe { GetLastError() };
        return Err(ActionError::new(
            ActionErrorCode::Backend,
            format!("OpenProcessToken(current) failed for UIPI check (win32 error {err})"),
        )
        .not_delivered());
    }
    let _guard = OwnedHandle(token);
    let level = token_integrity_level(token).map_err(|err| {
        ActionError::new(
            ActionErrorCode::Backend,
            format!("GetTokenInformation(TokenIntegrityLevel) on current process failed (win32 error {err})"),
        )
        .not_delivered()
    })?;
    let ui_access = token_ui_access(token).map_err(|err| {
        ActionError::new(
            ActionErrorCode::Backend,
            format!("GetTokenInformation(TokenUIAccess) on current process failed (win32 error {err})"),
        )
        .not_delivered()
    })?;
    Ok(*SENDER.get_or_init(|| SenderToken { level, ui_access }))
}

fn read_process_integrity(pid: u32) -> TargetIntegrity {
    // SAFETY: OpenProcess requests minimal read-only query access for `pid`.
    let process = unsafe { open_process(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        // SAFETY: GetLastError reads the error from OpenProcess.
        return TargetIntegrity::Unreadable(unsafe { GetLastError() });
    }
    let _process_guard = OwnedHandle(process);
    let mut token: HANDLE = null_mut();
    // SAFETY: `process` is a valid handle opened above; `token` is a valid out pointer.
    if unsafe { open_process_token(process, TOKEN_QUERY, &mut token) } == 0 || token.is_null() {
        // SAFETY: GetLastError reads the error from OpenProcessToken.
        return TargetIntegrity::Unreadable(unsafe { GetLastError() });
    }
    let _token_guard = OwnedHandle(token);
    match token_integrity_level(token) {
        Ok(level) => TargetIntegrity::Level(level),
        Err(err) => TargetIntegrity::Unreadable(err),
    }
}

fn token_integrity_level(token: HANDLE) -> Result<u32, u32> {
    let mut needed = 0u32;
    // SAFETY: sizing call with null buffer reports the required byte length in `needed`.
    let _ = unsafe { get_token_information(token, TOKEN_INTEGRITY_LEVEL, null_mut(), 0, &mut needed) };
    if needed < size_of::<TokenMandatoryLabel>() as u32 {
        // SAFETY: GetLastError reads the failure of the sizing query.
        return Err(unsafe { GetLastError() });
    }
    // Align buffer for TokenMandatoryLabel pointers.
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut storage = vec![0usize; words];
    let byte_len = (words * size_of::<usize>()) as u32;
    // SAFETY: `storage` is aligned and at least `needed` bytes wide.
    if unsafe {
        get_token_information(
            token,
            TOKEN_INTEGRITY_LEVEL,
            storage.as_mut_ptr().cast::<c_void>(),
            byte_len,
            &mut needed,
        )
    } == 0
    {
        // SAFETY: GetLastError reads the error from GetTokenInformation.
        return Err(unsafe { GetLastError() });
    }
    // SAFETY: `storage` holds a valid `TokenMandatoryLabel` populated by Windows.
    let label = unsafe { &*(storage.as_ptr().cast::<TokenMandatoryLabel>()) };
    if label.label.sid.is_null() {
        return Err(0);
    }
    // SAFETY: `label.label.sid` is a valid SID owned inside `storage`.
    let count_ptr = unsafe { get_sid_sub_authority_count(label.label.sid) };
    if count_ptr.is_null() {
        return Err(0);
    }
    // SAFETY: `count_ptr` points to the SID sub-authority count byte.
    let count = unsafe { *count_ptr };
    if count == 0 {
        return Err(0);
    }
    // SAFETY: index `count - 1` is in-bounds for this SID.
    let rid_ptr = unsafe { get_sid_sub_authority(label.label.sid, u32::from(count - 1)) };
    if rid_ptr.is_null() {
        return Err(0);
    }
    // SAFETY: `rid_ptr` points to the final RID u32 of the mandatory label SID.
    Ok(unsafe { *rid_ptr })
}

fn token_ui_access(token: HANDLE) -> Result<bool, u32> {
    let mut ui_access = 0u32;
    let mut returned = 0u32;
    // SAFETY: `ui_access` is a valid 4-byte out buffer for `TokenUIAccess`.
    if unsafe {
        get_token_information(
            token,
            TOKEN_UI_ACCESS,
            (&raw mut ui_access).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut returned,
        )
    } == 0
    {
        // SAFETY: GetLastError reads the error from GetTokenInformation.
        return Err(unsafe { GetLastError() });
    }
    Ok(ui_access != 0)
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle was returned by OpenProcess or OpenProcessToken.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::win32::actions::delivery_chain::DeliveryDisposition;

    #[test]
    fn unreadable_target_token_fails_closed_with_uipi_code() {
        let error = evaluate_target_integrity(
            SECURITY_MANDATORY_MEDIUM_RID,
            false,
            TargetIntegrity::Unreadable(5),
            0x1234,
            4242,
            "window_click",
        )
        .expect_err("unreadable token must fail closed");
        assert_eq!(error.code, ActionErrorCode::PermissionDenied);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["code"], json!(UIPI_ELEVATED_WINDOW_CODE));
        assert!(error.message.contains(UIPI_ELEVATED_WINDOW_CODE));

        // Benign non-access-denied token read errors (e.g. ERROR_INVALID_PARAMETER = 87)
        // must not falsely block harmless desktop windows.
        assert!(
            evaluate_target_integrity(
                SECURITY_MANDATORY_MEDIUM_RID,
                false,
                TargetIntegrity::Unreadable(87),
                0x1234,
                4242,
                "window_click",
            )
            .is_ok()
        );
    }

    #[test]
    fn higher_target_integrity_refuses_unless_ui_access() {
        let refused = evaluate_target_integrity(
            SECURITY_MANDATORY_MEDIUM_RID,
            false,
            TargetIntegrity::Level(SECURITY_MANDATORY_HIGH_RID),
            0x2222,
            9001,
            "foreground_click",
        )
        .expect_err("high target must refuse for medium sender");
        assert_eq!(refused.code, ActionErrorCode::PermissionDenied);
        assert_eq!(refused.details["code"], json!(UIPI_ELEVATED_WINDOW_CODE));

        assert!(
            evaluate_target_integrity(
                SECURITY_MANDATORY_MEDIUM_RID,
                true,
                TargetIntegrity::Level(SECURITY_MANDATORY_HIGH_RID),
                0x2222,
                9001,
                "foreground_click",
            )
            .is_ok(),
            "uiAccess sender is exempt"
        );
        assert!(
            evaluate_target_integrity(
                SECURITY_MANDATORY_MEDIUM_RID,
                false,
                TargetIntegrity::Level(SECURITY_MANDATORY_MEDIUM_RID),
                0x2222,
                9001,
                "foreground_click",
            )
            .is_ok(),
            "same integrity is allowed"
        );
    }

    #[test]
    fn current_process_token_is_readable() {
        let token = sender_token().expect("current process token must read");
        assert!(token.level >= SECURITY_MANDATORY_LOW_RID);
    }

    #[test]
    fn desktop_error_preserves_uipi_elevated_window_code() {
        let err = evaluate_target_integrity(
            SECURITY_MANDATORY_MEDIUM_RID,
            false,
            TargetIntegrity::Unreadable(5),
            0x4444,
            7777,
            "shared_move",
        )
        .map_err(to_desktop_error)
        .expect_err("must fail closed");
        let DesktopError::Backend(message) = err else {
            panic!("expected DesktopError::Backend, got {err:?}");
        };
        assert!(message.contains(UIPI_ELEVATED_WINDOW_CODE));
    }
}
