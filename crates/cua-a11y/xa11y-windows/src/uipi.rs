//! User Interface Privilege Isolation (UIPI) pre-flight for `SendInput`.
//!
//! Windows discards synthesized input aimed at a window whose process runs at
//! a higher integrity level than the sender (an elevated app, for a normal
//! caller), and `SendInput` still reports every event as sent. Without a check
//! the input backend would report success for input that never arrived
//! (tenet 1), so [`check_target`] compares the two integrity levels before
//! anything is posted and refuses with [`Error::PermissionDenied`] naming both.

#![cfg(target_os = "windows")]

use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUIAccess, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextW, GetWindowThreadProcessId};

use xa11y_core::{Error, Result};

/// Error code marking a UIPI refusal in [`Error::PermissionDenied`]'s
/// instructions. Kept stable for callers and plugins that branch on the
/// elevated-window condition.
pub const UIPI_ELEVATED_WINDOW_CODE: &str = "uipi_elevated_window";

/// The calling process's integrity level and whether it holds `uiAccess`
/// (which exempts it from UIPI). Read once: a process token's integrity level
/// cannot change after the process starts.
#[derive(Clone, Copy)]
struct Sender {
    level: u32,
    ui_access: bool,
}

/// The sender's levels, once read successfully. A failed read is not cached,
/// so a transient failure does not disable every later check.
static SENDER: OnceLock<Sender> = OnceLock::new();

fn sender() -> Result<Sender> {
    if let Some(sender) = SENDER.get() {
        return Ok(*sender);
    }
    // Keep the HRESULT with the message (tenet 6).
    let fail = |e: windows::core::Error| {
        Error::platform(
            i64::from(e.code().0),
            format!(
                "reading this process's integrity level for the UIPI check failed: {} \
             (HRESULT {:#010x})",
                e.message(),
                e.code().0
            ),
        )
    };
    let token = ProcessToken::current().map_err(fail)?;
    let sender = Sender {
        level: token.integrity_level().map_err(fail)?,
        ui_access: token.ui_access().map_err(fail)?,
    };
    Ok(*SENDER.get_or_init(|| sender))
}

/// The integrity read of a target window: its level, or the HRESULT that
/// prevented reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetIntegrity {
    Level(u32),
    Unreadable(u32),
}

/// Pure decision function for the UIPI pre-flight: decide whether input from
/// a sender at `sender_level` (holding `ui_access` or not) may reach the
/// target window described by `hwnd` / `window_title` / `pid`.
///
/// Fail-closed: an unreadable target integrity level is refused with
/// [`Error::PermissionDenied`], because UIPI may silently discard the input
/// while `SendInput` still reports success. Every refusal names
/// [`UIPI_ELEVATED_WINDOW_CODE`], the target HWND, its PID and — for an
/// unreadable token — the failed HRESULT.
pub(crate) fn evaluate_target_integrity(
    sender_level: u32,
    ui_access: bool,
    target: TargetIntegrity,
    hwnd: HWND,
    window_title: &str,
    pid: u32,
    input: &str,
) -> Result<()> {
    if ui_access {
        return Ok(());
    }
    let window = format!("HWND {:#x} \"{window_title}\" (pid {pid})", hwnd.0 as usize);
    match target {
        TargetIntegrity::Level(level) if !blocked_by_uipi(sender_level, ui_access, level) => Ok(()),
        TargetIntegrity::Level(level) => Err(Error::PermissionDenied {
            instructions: format!(
                "{}: Windows UIPI discards {input} sent from this process ({} integrity) to \
                 {window} ({} integrity), and SendInput would still report success. Run the \
                 automation at the target's integrity level or higher (for an elevated app, run \
                 it elevated), or target a non-elevated window.",
                UIPI_ELEVATED_WINDOW_CODE,
                integrity_name(sender_level),
                integrity_name(level),
            ),
        }),
        TargetIntegrity::Unreadable(hresult) => Err(Error::PermissionDenied {
            instructions: format!(
                "{}: the target window {window} does not allow this process to read its \
                 integrity level (token read failed with HRESULT {hresult:#010x}), so Windows \
                 UIPI could silently discard {input} sent from this process ({} integrity) while \
                 SendInput still reports success. Failing closed: run the automation at the \
                 target's integrity level or higher, or verify the target window's access.",
                UIPI_ELEVATED_WINDOW_CODE,
                integrity_name(sender_level),
            ),
        }),
    }
}

/// Refuse input that UIPI would silently discard.
///
/// `hwnd` is the window the input will reach: the foreground window for
/// keyboard input, the window under the pointer for mouse input. A null HWND
/// (no foreground window, nothing under the point) has no process to compare
/// against, so there is nothing for UIPI to block.
///
/// Input is refused when the target is *positively known* to run at a higher
/// integrity level than this process, and also — fail-closed — when the
/// target's integrity level cannot be read (for example a protected process
/// refusing `TOKEN_QUERY`). `SendInput` reports success even when UIPI drops
/// the input, so an unverifiable target is refused rather than sent to. A
/// sender holding `uiAccess` is exempt and passes.
pub fn check_target(hwnd: HWND, input: &str) -> Result<()> {
    if hwnd.0.is_null() {
        return Ok(());
    }
    let sender = sender()?;
    if sender.ui_access {
        return Ok(());
    }

    let mut pid = 0u32;
    // SAFETY: `pid` outlives the call; a stale HWND yields pid 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    // pid 0: the window closed between finding it and this read, so there is
    // no process left for UIPI to protect. Our own process is never above us.
    // SAFETY: no arguments.
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return Ok(());
    }
    let target = match ProcessToken::of_pid(pid).and_then(|t| t.integrity_level()) {
        Ok(level) => TargetIntegrity::Level(level),
        Err(e) => TargetIntegrity::Unreadable(e.code().0 as u32),
    };
    evaluate_target_integrity(
        sender.level,
        sender.ui_access,
        target,
        hwnd,
        &window_text(hwnd),
        pid,
        input,
    )
}

/// Diagnose a failed UIA call only when we can establish an integrity gap.
/// If either token is unreadable, keep the original UIA failure.
pub(crate) fn higher_integrity_target(pid: u32) -> Option<(u32, u32)> {
    let sender = sender().ok()?;
    let target = ProcessToken::of_pid(pid)
        .and_then(|t| t.integrity_level())
        .ok()?;
    blocked_by_uipi(sender.level, sender.ui_access, target).then_some((sender.level, target))
}

/// UIPI drops input sent to a higher integrity level, unless the sender
/// holds `uiAccess`.
pub(crate) fn blocked_by_uipi(sender: u32, ui_access: bool, target: u32) -> bool {
    !ui_access && target > sender
}

/// The `SECURITY_MANDATORY_*_RID` name of an integrity level.
pub(crate) fn integrity_name(level: u32) -> String {
    let name = match level {
        0x0000 => "untrusted",
        0x1000 => "low",
        0x2000 => "medium",
        0x2100 => "medium-plus",
        0x3000 => "high",
        0x4000 => "system",
        0x5000 => "protected",
        _ => return format!("level {level:#x}"),
    };
    name.to_string()
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a valid, writable buffer for the call's duration.
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    // 0 is both "untitled" and "failed"; the HWND printed alongside
    // identifies the window either way.
    String::from_utf16_lossy(&buf[..usize::try_from(len).unwrap_or(0).min(buf.len())])
}

/// An open process token, closed on drop.
struct ProcessToken(HANDLE);

impl ProcessToken {
    fn current() -> windows::core::Result<Self> {
        // SAFETY: the pseudo-handle from GetCurrentProcess needs no closing.
        Self::open(unsafe { GetCurrentProcess() })
    }

    fn of_pid(pid: u32) -> windows::core::Result<Self> {
        // SAFETY: plain Win32 call; the handle is closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?;
        let token = Self::open(process);
        // SAFETY: `process` is a real handle we own. Its close result does not
        // affect the token (which holds its own reference), so it is ignored.
        let _ = unsafe { CloseHandle(process) };
        token
    }

    fn open(process: HANDLE) -> windows::core::Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: `token` outlives the call.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }?;
        Ok(Self(token))
    }

    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> windows::core::Result<Vec<u64>> {
        let mut len = 0u32;
        // SAFETY: a size query with no buffer; it fails with
        // ERROR_INSUFFICIENT_BUFFER and fills `len`, which is all we need.
        let _ = unsafe { GetTokenInformation(self.0, class, None, 0, &mut len) };
        // u64 storage keeps the buffer aligned for the structs read out of it.
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        // SAFETY: `buf` holds at least `len` bytes.
        unsafe {
            GetTokenInformation(
                self.0,
                class,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * 8) as u32,
                &mut len,
            )
        }?;
        Ok(buf)
    }

    fn integrity_level(&self) -> windows::core::Result<u32> {
        let buf = self.info(TokenIntegrityLevel)?;
        // SAFETY: GetTokenInformation(TokenIntegrityLevel) wrote a
        // TOKEN_MANDATORY_LABEL at the start of the aligned buffer, and its
        // SID points into the same buffer, which is alive for these reads.
        // An integrity SID always has exactly one sub-authority, the RID.
        unsafe {
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = label.Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            Ok(*GetSidSubAuthority(sid, u32::from(count.saturating_sub(1))))
        }
    }

    fn ui_access(&self) -> windows::core::Result<bool> {
        let buf = self.info(TokenUIAccess)?;
        // TokenUIAccess is a DWORD flag.
        Ok(buf[0] as u32 != 0)
    }
}

impl Drop for ProcessToken {
    fn drop(&mut self) {
        // SAFETY: we own the token handle. Nothing to do if closing fails.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn higher_target_is_blocked_unless_ui_access() {
        assert!(blocked_by_uipi(0x2000, false, 0x3000));
        assert!(!blocked_by_uipi(0x2000, true, 0x3000));
    }

    #[test]
    fn same_or_lower_target_is_not_blocked() {
        assert!(!blocked_by_uipi(0x2000, false, 0x2000));
        assert!(!blocked_by_uipi(0x3000, false, 0x2000));
        assert!(!blocked_by_uipi(0x2000, false, 0x1000));
    }

    #[test]
    fn integrity_levels_are_named() {
        assert_eq!(integrity_name(0x2000), "medium");
        assert_eq!(integrity_name(0x3000), "high");
        assert_eq!(integrity_name(0x2100), "medium-plus");
        assert_eq!(integrity_name(0x1234), "level 0x1234");
    }

    #[test]
    fn this_process_has_a_readable_integrity_level() {
        let token = ProcessToken::current().expect("own token opens");
        let level = token.integrity_level().expect("own integrity level reads");
        assert!(level <= 0x5000, "{level:#x}");
        token.ui_access().expect("own uiAccess flag reads");
    }

    #[test]
    fn a_null_target_window_passes() {
        assert!(check_target(HWND::default(), "keyboard input").is_ok());
    }

    fn synthetic_hwnd(raw: usize) -> HWND {
        HWND(raw as *mut core::ffi::c_void)
    }

    #[test]
    fn evaluate_target_integrity_allows_same_or_lower_integrity() {
        let hwnd = synthetic_hwnd(0x1234);
        for target in [0x2000u32, 0x1000] {
            assert!(evaluate_target_integrity(
                0x2000,
                false,
                TargetIntegrity::Level(target),
                hwnd,
                "App",
                4321,
                "keyboard input",
            )
            .is_ok());
        }
        assert!(evaluate_target_integrity(
            0x3000,
            false,
            TargetIntegrity::Level(0x2000),
            hwnd,
            "App",
            4321,
            "keyboard input",
        )
        .is_ok());
    }

    #[test]
    fn evaluate_target_integrity_refuses_a_higher_integrity_target() {
        let hwnd = synthetic_hwnd(0x4567);
        let err = evaluate_target_integrity(
            0x2000,
            false,
            TargetIntegrity::Level(0x3000),
            hwnd,
            "Elevated App",
            4321,
            "keyboard input",
        )
        .expect_err("an elevated target must be refused");
        let Error::PermissionDenied { instructions } = &err else {
            panic!("expected PermissionDenied, got {err:?}");
        };
        assert!(
            instructions.contains(UIPI_ELEVATED_WINDOW_CODE),
            "{instructions}"
        );
        assert!(instructions.contains("0x4567"), "{instructions}");
        assert!(instructions.contains("pid 4321"), "{instructions}");
        assert!(instructions.contains("high integrity"), "{instructions}");
    }

    #[test]
    fn evaluate_target_integrity_fails_closed_when_the_target_is_unreadable() {
        let hwnd = synthetic_hwnd(0x89ab);
        let err = evaluate_target_integrity(
            0x2000,
            false,
            TargetIntegrity::Unreadable(0x8007_0005),
            hwnd,
            "Protected App",
            9876,
            "keyboard input",
        )
        .expect_err("an unreadable target must be refused, not sent to");
        let Error::PermissionDenied { instructions } = &err else {
            panic!("expected PermissionDenied, got {err:?}");
        };
        assert!(
            instructions.contains(UIPI_ELEVATED_WINDOW_CODE),
            "{instructions}"
        );
        assert!(instructions.contains("0x89ab"), "{instructions}");
        assert!(instructions.contains("pid 9876"), "{instructions}");
        assert!(
            instructions.contains("0x80070005"),
            "the failed HRESULT must be named: {instructions}"
        );
    }

    #[test]
    fn evaluate_target_integrity_allows_everything_for_ui_access_senders() {
        let hwnd = synthetic_hwnd(0x1000);
        for target in [
            TargetIntegrity::Level(0x3000),
            TargetIntegrity::Level(0x4000),
            TargetIntegrity::Unreadable(0x8007_0005),
        ] {
            assert!(evaluate_target_integrity(
                0x2000,
                true,
                target,
                hwnd,
                "Elevated App",
                42,
                "keyboard input",
            )
            .is_ok());
        }
    }
}
