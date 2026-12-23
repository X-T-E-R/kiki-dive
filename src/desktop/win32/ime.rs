//! Non-blocking synchronous Win32 IMM32 guard for virtual-key shortcuts.
//!
//! Unicode text typing (`type_char` / `KEYEVENTF_UNICODE`) already bypasses IME
//! composition, whereas `SendInput` virtual-key shortcuts (`b`, `e`, `[`, `]`,
//! `Ctrl+Shift+N`) pass through the foreground window's CJK IME. When the
//! foreground window's IMM32 IME is open in Chinese/Japanese/Korean native or
//! full-width mode, [`ImeGuard`] synchronously clears the interfering conversion
//! mode bits via `SendMessageTimeoutW(ime_wnd, WM_IME_CONTROL, IMC_SETCONVERSIONMODE,
//! ..., SMTO_ABORTIFHUNG, 50, ...)` and restores the exact original conversion
//! mode on completion without ever mutating the thread's keyboard layout (`HKL`).
//!
//! Every cross-thread window query uses `SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, 50, ...)`
//! so a hung foreground window can never deadlock input injection. Windows
//! without a default IMM32 window (`ImmGetDefaultIMEWnd == null`) return `Ok(None)`
//! safely. If a target window is briefly busy when restoring a previously
//! mutated conversion mode, the unfinished restore is returned as
//! [`PendingImeRestore`] instead of being silently dropped.

use std::ptr::null_mut;
use std::time::Duration;

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        Input::KeyboardAndMouse::GetKeyboardLayout,
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
        },
    },
};

/// Win32 `WM_IME_CONTROL` window message.
pub const WM_IME_CONTROL: u32 = 0x0283;
/// Read IME conversion mode flags (`IMC_GETCONVERSIONMODE`).
pub const IMC_GETCONVERSIONMODE: usize = 0x0001;
/// Write IME conversion mode flags (`IMC_SETCONVERSIONMODE`).
pub const IMC_SETCONVERSIONMODE: usize = 0x0002;
/// Read IME open status (`IMC_GETOPENSTATUS`).
pub const IMC_GETOPENSTATUS: usize = 0x0005;
/// Write IME open status (`IMC_SETOPENSTATUS`).
pub const IMC_SETOPENSTATUS: usize = 0x0006;

/// Half-width alphanumeric mode.
pub const IME_CMODE_ALPHANUMERIC: usize = 0x0000;
/// Native CJK conversion mode (Chinese / Japanese / Korean).
pub const IME_CMODE_NATIVE: usize = 0x0001;
/// Japanese Katakana mode.
pub const IME_CMODE_KATAKANA: usize = 0x0002;
/// Full-width character mode (`［`/`］` instead of `[`/`]`).
pub const IME_CMODE_FULLSHAPE: usize = 0x0008;
/// CJK punctuation mode (`【`/`】`, `，`/`。`).
pub const IME_CMODE_SYMBOL: usize = 0x0400;

/// Conversion-mode bits that cause CJK IMEs to intercept Latin shortcuts or
/// emit full-width characters instead of raw ASCII keys.
pub const IME_INTERFERING_BITS: usize = IME_CMODE_NATIVE | IME_CMODE_KATAKANA | IME_CMODE_FULLSHAPE;

/// Conversion-mode bits cleared when temporarily switching into half-width
/// English mode. Clearing `IME_CMODE_SYMBOL` alongside `IME_CMODE_NATIVE`
/// ensures symbol shortcuts such as `[` and `]` stay ASCII.
pub const IME_ENGLISH_CLEAR_MASK: usize =
    IME_CMODE_NATIVE | IME_CMODE_KATAKANA | IME_CMODE_FULLSHAPE | IME_CMODE_SYMBOL;

/// Upper timeout bound for every `SendMessageTimeoutW` IME probe/write.
pub const IME_SEND_TIMEOUT_MS: u32 = 50;

/// Bounded retry budget for [`PendingImeRestore`] when a window is briefly busy
/// during restore.
pub const MAX_PENDING_RESTORE_RETRIES: u8 = 4;

/// Short settle window before restoring IME after a real keystroke.
///
/// In Win32 `GetMessage` dispatch priority, synchronous `SendMessageTimeoutW`
/// preempts hardware input messages queued by `SendInput`. Waiting one frame
/// (~20 ms) lets the foreground app drain `WM_KEYDOWN`/`WM_KEYUP` under English
/// mode before restoring the user's Chinese IME. Zero delay applies when IME
/// was already closed/English or no keystroke was dispatched.
const RESTORE_SETTLE_DELAY: Duration = Duration::from_millis(20);

const LANG_CHINESE: u16 = 0x04;
const LANG_JAPANESE: u16 = 0x11;
const LANG_KOREAN: u16 = 0x12;

#[link(name = "imm32")]
unsafe extern "system" {
    /// `ImmGetDefaultIMEWnd` lives in `imm32.dll` (`Win32_UI_Input_Ime` is not
    /// enabled in the root crate's `windows-sys` feature set).
    fn ImmGetDefaultIMEWnd(hwnd: HWND) -> HWND;
}

/// Extract the Win32 primary language ID (`PRIMARYLANGID`) from an `HKL`.
#[inline]
pub fn primary_lang_id(hkl: isize) -> u16 {
    ((hkl as usize) & 0x03FF) as u16
}

/// True when `hkl` belongs to a CJK input language (Chinese, Japanese, Korean).
#[inline]
pub fn is_cjk_hkl(hkl: isize) -> bool {
    matches!(primary_lang_id(hkl), LANG_CHINESE | LANG_JAPANESE | LANG_KOREAN)
}

/// True when `conversion_mode` indicates native CJK or full-width input.
#[inline]
pub fn is_native_or_fullwidth(conversion_mode: usize) -> bool {
    (conversion_mode & IME_INTERFERING_BITS) != 0
}

/// True when the IME is both open (`open_status == true`) and configured for
/// native CJK or full-width input.
///
/// A closed IME (`open_status == false`) passes Latin keys straight through even
/// when its conversion-mode register still retains a stale `IME_CMODE_NATIVE`
/// bit. Conversely, Win10/11 Microsoft Pinyin frequently keeps `open_status == true`
/// in English mode while clearing `IME_CMODE_NATIVE`, so both must be checked.
#[inline]
pub fn needs_english_switch(open_status: bool, conversion_mode: usize) -> bool {
    open_status && is_native_or_fullwidth(conversion_mode)
}

/// Clear native, katakana, full-width and CJK-symbol bits from `conversion_mode`.
#[inline]
pub fn english_conversion_mode(conversion_mode: usize) -> usize {
    conversion_mode & !IME_ENGLISH_CLEAR_MASK
}

/// Snapshot of a window's Win32 IME state, collected strictly via non-blocking
/// `SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, 50, ...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImeSnapshot {
    pub hwnd: isize,
    pub thread_id: u32,
    pub hkl: isize,
    pub ime_wnd: Option<isize>,
    pub conversion_mode: Option<usize>,
    pub open_status: Option<bool>,
}

/// Result of attempting to restore a previously mutated IME conversion mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Original IMM32 conversion mode was restored cleanly.
    Restored,
    /// Original window was destroyed or focus moved to an unrelated thread/app;
    /// safely skipped without writing to any unrelated window.
    Skipped,
}

/// Error returned when acquiring an [`ImeGuard`] was aborted by cancellation.
#[derive(Debug)]
pub enum AcquireError {
    /// Cancellation triggered before or during IME preparation; any partial
    /// mutation was either immediately restored (`None`) or retained as a
    /// bounded [`PendingImeRestore`] (`Some`) if the target window timed out.
    Cancelled(Option<PendingImeRestore>),
}

/// Error returned when retrying a [`PendingImeRestore`].
#[derive(Debug)]
pub enum PendingRestoreError {
    /// Target window is still briefly busy; retain and retry later.
    Retryable(PendingImeRestore),
    /// Bounded retry budget was exhausted on an unresponsive target window.
    Exhausted { target_hwnd: isize, reason: String },
}

/// Minimal Win32 IMM32 operations, abstracted so unit tests can exercise all
/// cancellation, busy-timeout, and restore branches without touching the live desktop.
pub(crate) trait ImeOps {
    fn foreground_window(&self) -> Option<isize>;
    fn is_window(&self, hwnd: isize) -> bool;
    fn window_thread_id(&self, hwnd: isize) -> Option<u32>;
    fn keyboard_layout(&self, thread_id: u32) -> Option<isize>;
    fn default_ime_window(&self, hwnd: isize) -> Option<isize>;
    fn send_timeout(&self, hwnd: isize, msg: u32, wparam: usize, lparam: isize, timeout_ms: u32) -> Option<usize>;
}

/// Live Win32 implementation backed by `user32.dll` and `imm32.dll`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Win32ImeOps;

impl ImeOps for Win32ImeOps {
    fn foreground_window(&self) -> Option<isize> {
        // SAFETY: `GetForegroundWindow` takes no pointers and is thread-safe.
        let hwnd = unsafe { GetForegroundWindow() };
        (!hwnd.is_null()).then_some(hwnd as isize)
    }

    fn is_window(&self, hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        // SAFETY: `IsWindow` validates arbitrary handles safely.
        unsafe { IsWindow(hwnd as HWND) != 0 }
    }

    fn window_thread_id(&self, hwnd: isize) -> Option<u32> {
        if hwnd == 0 {
            return None;
        }
        // SAFETY: Passing `null_mut()` for `lpdwProcessId` is documented and valid.
        let tid = unsafe { GetWindowThreadProcessId(hwnd as HWND, null_mut()) };
        (tid != 0).then_some(tid)
    }

    fn keyboard_layout(&self, thread_id: u32) -> Option<isize> {
        // SAFETY: `GetKeyboardLayout` accepts any thread ID and returns null on invalid IDs.
        let hkl = unsafe { GetKeyboardLayout(thread_id) };
        (!hkl.is_null()).then_some(hkl as isize)
    }

    fn default_ime_window(&self, hwnd: isize) -> Option<isize> {
        if hwnd == 0 {
            return None;
        }
        // SAFETY: `ImmGetDefaultIMEWnd` validates `hwnd` and returns null when none exists.
        let ime = unsafe { ImmGetDefaultIMEWnd(hwnd as HWND) };
        (!ime.is_null()).then_some(ime as isize)
    }

    fn send_timeout(&self, hwnd: isize, msg: u32, wparam: usize, lparam: isize, timeout_ms: u32) -> Option<usize> {
        if hwnd == 0 {
            return None;
        }
        let mut result: usize = 0;
        // SAFETY: `result` is a valid stack pointer for the duration of the synchronous
        // timeout-bounded Win32 call; `SMTO_ABORTIFHUNG` prevents deadlocking on hung targets.
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd as HWND,
                msg,
                wparam as WPARAM,
                lparam as LPARAM,
                SMTO_ABORTIFHUNG,
                timeout_ms,
                &mut result,
            )
        };
        (ok != 0).then_some(result)
    }
}

/// Probe a window's keyboard layout and IMM32 IME state without mutating it.
pub fn probe_window_ime(hwnd: isize) -> Option<ImeSnapshot> {
    probe_window_ime_with(&Win32ImeOps, hwnd)
}

fn probe_window_ime_with<B: ImeOps>(backend: &B, hwnd: isize) -> Option<ImeSnapshot> {
    if hwnd == 0 || !backend.is_window(hwnd) {
        return None;
    }
    let thread_id = backend.window_thread_id(hwnd)?;
    let hkl = backend.keyboard_layout(thread_id)?;
    let ime_wnd = backend.default_ime_window(hwnd);
    let (conversion_mode, open_status) = match ime_wnd {
        Some(ime) => {
            let mode = backend.send_timeout(ime, WM_IME_CONTROL, IMC_GETCONVERSIONMODE, 0, IME_SEND_TIMEOUT_MS);
            let open = backend
                .send_timeout(ime, WM_IME_CONTROL, IMC_GETOPENSTATUS, 0, IME_SEND_TIMEOUT_MS)
                .map(|v| v != 0);
            (mode, open)
        }
        None => (None, None),
    };
    Some(ImeSnapshot {
        hwnd,
        thread_id,
        hkl,
        ime_wnd,
        conversion_mode,
        open_status,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SavedConversionMode {
    ime_wnd: isize,
    original_mode: usize,
}

/// Execute one synchronous bounded restore attempt against the original valid window/thread.
fn execute_restore<B: ImeOps>(
    backend: &B,
    target_hwnd: isize,
    thread_id: u32,
    require_same_foreground: bool,
    saved: SavedConversionMode,
) -> Result<RestoreOutcome, String> {
    let restore_hwnd = if require_same_foreground {
        let Some(fg) = backend.foreground_window() else {
            return Ok(RestoreOutcome::Skipped);
        };
        if fg == target_hwnd {
            if !backend.is_window(target_hwnd) {
                return Ok(RestoreOutcome::Skipped);
            }
            target_hwnd
        } else if backend.window_thread_id(fg) == Some(thread_id) && backend.is_window(fg) {
            // Same-thread modal dialog (e.g. Photoshop New Layer opened by Ctrl+Shift+N)
            // shares the thread's IME context; restore it cleanly.
            fg
        } else {
            // Foreground moved to an unrelated window/app: never overwrite user's IME.
            return Ok(RestoreOutcome::Skipped);
        }
    } else {
        if !backend.is_window(target_hwnd) {
            return Ok(RestoreOutcome::Skipped);
        }
        target_hwnd
    };

    let target_ime = backend.default_ime_window(restore_hwnd).unwrap_or(saved.ime_wnd);
    if !backend.is_window(target_ime) {
        return Ok(RestoreOutcome::Skipped);
    }
    match backend.send_timeout(
        target_ime,
        WM_IME_CONTROL,
        IMC_SETCONVERSIONMODE,
        saved.original_mode as isize,
        IME_SEND_TIMEOUT_MS,
    ) {
        Some(_) => Ok(RestoreOutcome::Restored),
        None => Err(format!(
            "SendMessageTimeoutW(IMC_SETCONVERSIONMODE, {:#x}) timed out for ime_wnd {target_ime:#x}",
            saved.original_mode
        )),
    }
}

/// Unfinished IME restore kept when the original target window timed out while
/// restoring. Retried strictly against the original valid window/thread within
/// a bounded retry budget (`MAX_PENDING_RESTORE_RETRIES`).
#[derive(Debug)]
pub struct PendingImeRestore(PendingImeRestoreInner<Win32ImeOps>);

#[derive(Debug)]
struct PendingImeRestoreInner<B: ImeOps> {
    backend: B,
    target_hwnd: isize,
    thread_id: u32,
    require_same_foreground: bool,
    saved: SavedConversionMode,
    remaining_retries: u8,
    last_error: String,
}

impl PendingImeRestore {
    /// Human-readable description of the most recent restore failure.
    pub fn last_error(&self) -> &str {
        &self.0.last_error
    }

    /// Original target window handle this pending restore belongs to.
    pub fn target_hwnd(&self) -> isize {
        self.0.target_hwnd
    }

    /// Remaining bounded retry attempts.
    pub fn remaining_retries(&self) -> u8 {
        self.0.remaining_retries
    }

    /// True when this pending restore belongs to `hwnd` or its same Win32 thread.
    pub fn matches_target(&self, hwnd: isize, thread_id: u32) -> bool {
        self.0.target_hwnd == hwnd || (thread_id != 0 && self.0.thread_id == thread_id)
    }

    /// Attempt one bounded restore against the original valid window/thread.
    pub fn retry(self) -> Result<RestoreOutcome, PendingRestoreError> {
        self.0.retry().map_err(|err| match err {
            PendingRestoreInnerError::Retryable(inner) => PendingRestoreError::Retryable(Self(inner)),
            PendingRestoreInnerError::Exhausted { target_hwnd, reason } => {
                PendingRestoreError::Exhausted { target_hwnd, reason }
            }
        })
    }
}

enum PendingRestoreInnerError<B: ImeOps> {
    Retryable(PendingImeRestoreInner<B>),
    Exhausted { target_hwnd: isize, reason: String },
}

impl<B: ImeOps> PendingImeRestoreInner<B> {
    fn retry(mut self) -> Result<RestoreOutcome, PendingRestoreInnerError<B>> {
        match execute_restore(
            &self.backend,
            self.target_hwnd,
            self.thread_id,
            self.require_same_foreground,
            self.saved,
        ) {
            Ok(outcome) => Ok(outcome),
            Err(reason) => {
                self.last_error = reason.clone();
                if self.remaining_retries > 1 {
                    self.remaining_retries -= 1;
                    Err(PendingRestoreInnerError::Retryable(self))
                } else {
                    Err(PendingRestoreInnerError::Exhausted {
                        target_hwnd: self.target_hwnd,
                        reason,
                    })
                }
            }
        }
    }
}

/// RAII guard that temporarily clears active CJK IMM32 conversion-mode bits on
/// a Win32 window for the lifetime of a shortcut/key chord and restores the
/// exact original conversion mode when completed or dropped.
pub struct ImeGuard(ImeGuardInner<Win32ImeOps>);

struct ImeGuardInner<B: ImeOps> {
    backend: B,
    target_hwnd: isize,
    thread_id: u32,
    require_same_foreground: bool,
    restore_settle: Duration,
    input_dispatched: bool,
    saved: Option<SavedConversionMode>,
}

#[derive(Debug)]
enum AcquireInnerError<B: ImeOps> {
    Cancelled(Option<PendingImeRestoreInner<B>>),
}

impl ImeGuard {
    /// Inspect the current foreground window and, if an open CJK IMM32 IME in
    /// native/full-width mode is active, switch it to half-width English until
    /// this guard is restored or dropped.
    pub fn acquire_for_foreground() -> Option<Self> {
        let hwnd = Win32ImeOps.foreground_window()?;
        Self::acquire_for_foreground_hwnd(hwnd)
    }

    /// Same as [`Self::acquire_for_foreground`] for a foreground `hwnd` already
    /// read by the caller (avoids a duplicate `GetForegroundWindow` call).
    pub fn acquire_for_foreground_hwnd(hwnd: isize) -> Option<Self> {
        match ImeGuardInner::acquire_with(Win32ImeOps, hwnd, true, RESTORE_SETTLE_DELAY, &|| false) {
            Ok(guard) => guard.map(Self),
            Err(AcquireInnerError::Cancelled(_)) => None,
        }
    }

    /// Cancellable foreground guard acquisition used by `Driver::before_key_cancellable`.
    ///
    /// Checks `is_cancelled` before and between every cross-thread `SendMessageTimeoutW`
    /// step. If cancellation fires after a conversion-mode write, immediately restores
    /// without settling before returning `Err(AcquireError::Cancelled)`.
    pub fn acquire_for_foreground_cancellable(
        hwnd: isize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, AcquireError> {
        match ImeGuardInner::acquire_with(Win32ImeOps, hwnd, true, RESTORE_SETTLE_DELAY, is_cancelled) {
            Ok(guard) => Ok(guard.map(Self)),
            Err(AcquireInnerError::Cancelled(pending)) => Err(AcquireError::Cancelled(pending.map(PendingImeRestore))),
        }
    }

    /// Acquire a guard targeting an explicit window handle without requiring it
    /// to be the active foreground window on restore. Useful for directed
    /// window operations and isolated non-activating tests.
    pub fn acquire_for_window(hwnd: isize) -> Option<Self> {
        match ImeGuardInner::acquire_with(Win32ImeOps, hwnd, false, Duration::ZERO, &|| false) {
            Ok(guard) => guard.map(Self),
            Err(AcquireInnerError::Cancelled(_)) => None,
        }
    }

    /// Re-adopt a [`PendingImeRestore`] into an active [`ImeGuard`] when a new
    /// shortcut immediately targets the same window/thread whose prior restore
    /// timed out, preserving the original pre-guard Chinese IME state.
    pub fn from_pending(pending: PendingImeRestore) -> Self {
        let p = pending.0;
        Self(ImeGuardInner {
            backend: p.backend,
            target_hwnd: p.target_hwnd,
            thread_id: p.thread_id,
            require_same_foreground: p.require_same_foreground,
            restore_settle: RESTORE_SETTLE_DELAY,
            input_dispatched: false,
            saved: Some(p.saved),
        })
    }

    /// Record that at least one real keystroke was sent under this guard so
    /// restore allows the target window to drain its input queue first.
    #[inline]
    pub fn mark_input_dispatched(&mut self) {
        self.0.input_dispatched = true;
    }

    /// Skip the post-keystroke settle sleep on restore (used when a key press
    /// was cancelled or failed before dispatching any keystrokes).
    pub fn disarm_settle(&mut self) {
        self.0.input_dispatched = false;
    }

    /// Explicitly restore the original IME conversion mode, returning
    /// [`PendingImeRestore`] if the target window timed out while restoring.
    pub fn try_restore(mut self) -> Result<RestoreOutcome, PendingImeRestore> {
        self.0.try_restore().map_err(PendingImeRestore)
    }
}

impl<B: ImeOps + Clone> ImeGuardInner<B> {
    fn acquire_with(
        backend: B,
        target_hwnd: isize,
        require_same_foreground: bool,
        restore_settle: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, AcquireInnerError<B>> {
        if is_cancelled() {
            return Err(AcquireInnerError::Cancelled(None));
        }
        if target_hwnd == 0 {
            return Ok(None);
        }
        let Some(thread_id) = backend.window_thread_id(target_hwnd) else {
            return Ok(None);
        };
        let Some(original_hkl) = backend.keyboard_layout(thread_id) else {
            return Ok(None);
        };

        // Fast path: non-CJK keyboard layouts need no IME control at all.
        if !is_cjk_hkl(original_hkl) {
            return Ok(None);
        }

        // Pure synchronous IMM32 path: never mutate the thread's HKL via async
        // PostMessageW(WM_INPUTLANGCHANGEREQUEST). Windows without a default
        // IMM32 window return Ok(None) safely without touching any queue.
        let Some(ime_wnd) = backend.default_ime_window(target_hwnd) else {
            return Ok(None);
        };

        let Some(conversion_mode) =
            backend.send_timeout(ime_wnd, WM_IME_CONTROL, IMC_GETCONVERSIONMODE, 0, IME_SEND_TIMEOUT_MS)
        else {
            return if is_cancelled() {
                Err(AcquireInnerError::Cancelled(None))
            } else {
                Ok(None)
            };
        };
        if is_cancelled() {
            return Err(AcquireInnerError::Cancelled(None));
        }

        let Some(open_raw) =
            backend.send_timeout(ime_wnd, WM_IME_CONTROL, IMC_GETOPENSTATUS, 0, IME_SEND_TIMEOUT_MS)
        else {
            return if is_cancelled() {
                Err(AcquireInnerError::Cancelled(None))
            } else {
                Ok(None)
            };
        };
        if is_cancelled() {
            return Err(AcquireInnerError::Cancelled(None));
        }

        // Fast path: IME is closed (even if a stale NATIVE bit lingers) or already
        // in half-width English alphanumeric mode -> zero writes, zero settle delay.
        if !needs_english_switch(open_raw != 0, conversion_mode) {
            return Ok(None);
        }

        let english_mode = english_conversion_mode(conversion_mode);
        let Some(_) = backend.send_timeout(
            ime_wnd,
            WM_IME_CONTROL,
            IMC_SETCONVERSIONMODE,
            english_mode as isize,
            IME_SEND_TIMEOUT_MS,
        ) else {
            return if is_cancelled() {
                Err(AcquireInnerError::Cancelled(None))
            } else {
                Ok(None)
            };
        };

        let guard = Self {
            backend,
            target_hwnd,
            thread_id,
            require_same_foreground,
            restore_settle,
            input_dispatched: false,
            saved: Some(SavedConversionMode {
                ime_wnd,
                original_mode: conversion_mode,
            }),
        };
        if is_cancelled() {
            return Err(AcquireInnerError::Cancelled(guard.restore_immediately_on_cancel()));
        }
        Ok(Some(guard))
    }

    fn restore_immediately_on_cancel(mut self) -> Option<PendingImeRestoreInner<B>> {
        self.input_dispatched = false;
        self.try_restore().err()
    }

    fn try_restore(&mut self) -> Result<RestoreOutcome, PendingImeRestoreInner<B>> {
        let Some(saved) = self.saved.take() else {
            return Ok(RestoreOutcome::Restored);
        };

        if self.input_dispatched && !self.restore_settle.is_zero() {
            std::thread::sleep(self.restore_settle);
        }

        match execute_restore(
            &self.backend,
            self.target_hwnd,
            self.thread_id,
            self.require_same_foreground,
            saved,
        ) {
            Ok(outcome) => Ok(outcome),
            Err(last_error) => Err(PendingImeRestoreInner {
                backend: self.backend.clone(),
                target_hwnd: self.target_hwnd,
                thread_id: self.thread_id,
                require_same_foreground: self.require_same_foreground,
                saved,
                remaining_retries: MAX_PENDING_RESTORE_RETRIES,
                last_error,
            }),
        }
    }
}

impl<B: ImeOps> Drop for ImeGuardInner<B> {
    fn drop(&mut self) {
        let Some(saved) = self.saved.take() else {
            return;
        };

        if self.input_dispatched && !self.restore_settle.is_zero() {
            std::thread::sleep(self.restore_settle);
        }

        if let Err(err) = execute_restore(
            &self.backend,
            self.target_hwnd,
            self.thread_id,
            self.require_same_foreground,
            saved,
        ) {
            tracing::warn!(error = %err, "win32 ImeGuard fallback Drop restore failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ptr::{null, null_mut};
    use std::rc::Rc;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
        PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, TranslateMessage, WM_NULL,
        WS_EX_NOACTIVATE, WS_POPUP,
    };
    use windows_sys::core::w;

    use super::*;

    const ZH_CN_HKL: isize = 0x0804_0804;
    const JA_JP_HKL: isize = 0x0411_0411;
    const KO_KR_HKL: isize = 0x0412_0412;
    const EN_US_HKL: isize = 0x0409_0409;
    const EN_GB_HKL: isize = 0x0809_0809;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct SendOp {
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
        timeout_ms: u32,
    }

    #[derive(Clone, Debug)]
    struct FakeImeState {
        foreground: Option<isize>,
        valid_windows: Vec<isize>,
        threads: Vec<(isize, u32)>,
        layouts_by_thread: Vec<(u32, isize)>,
        ime_windows: Vec<(isize, isize)>,
        conversion_mode: Option<usize>,
        open_status: Option<usize>,
        hung: bool,
        fail_set_mode: bool,
        cancel_after_send_index: Option<(usize, Arc<AtomicBool>)>,
        log: Vec<SendOp>,
    }

    impl FakeImeState {
        fn zh_cn(mode: usize, open: usize) -> Rc<RefCell<Self>> {
            Rc::new(RefCell::new(Self {
                foreground: Some(100),
                valid_windows: vec![100, 200],
                threads: vec![(100, 42)],
                layouts_by_thread: vec![(42, ZH_CN_HKL)],
                ime_windows: vec![(100, 200)],
                conversion_mode: Some(mode),
                open_status: Some(open),
                hung: false,
                fail_set_mode: false,
                cancel_after_send_index: None,
                log: Vec::new(),
            }))
        }
    }

    #[derive(Clone, Debug)]
    struct FakeImeBackend(Rc<RefCell<FakeImeState>>);

    impl ImeOps for FakeImeBackend {
        fn foreground_window(&self) -> Option<isize> {
            self.0.borrow().foreground
        }

        fn is_window(&self, hwnd: isize) -> bool {
            self.0.borrow().valid_windows.contains(&hwnd)
        }

        fn window_thread_id(&self, hwnd: isize) -> Option<u32> {
            self.0.borrow().threads.iter().find(|&&(h, _)| h == hwnd).map(|&(_, t)| t)
        }

        fn keyboard_layout(&self, thread_id: u32) -> Option<isize> {
            self.0
                .borrow()
                .layouts_by_thread
                .iter()
                .find(|&&(t, _)| t == thread_id)
                .map(|&(_, hkl)| hkl)
        }

        fn default_ime_window(&self, hwnd: isize) -> Option<isize> {
            self.0
                .borrow()
                .ime_windows
                .iter()
                .find(|&&(h, _)| h == hwnd)
                .map(|&(_, ime)| ime)
        }

        fn send_timeout(&self, hwnd: isize, msg: u32, wparam: usize, lparam: isize, timeout_ms: u32) -> Option<usize> {
            let mut state = self.0.borrow_mut();
            let send_idx = state.log.len();
            state.log.push(SendOp {
                hwnd,
                msg,
                wparam,
                lparam,
                timeout_ms,
            });
            if let Some((trigger_idx, flag)) = &state.cancel_after_send_index
                && send_idx == *trigger_idx
            {
                flag.store(true, Ordering::SeqCst);
            }
            if state.hung {
                return None;
            }
            if msg == WM_IME_CONTROL {
                match wparam {
                    IMC_GETCONVERSIONMODE => return state.conversion_mode,
                    IMC_GETOPENSTATUS => return state.open_status,
                    IMC_SETCONVERSIONMODE => {
                        if state.fail_set_mode {
                            return None;
                        }
                        state.conversion_mode = Some(lparam as usize);
                        return Some(0);
                    }
                    _ => {}
                }
            }
            None
        }
    }

    #[test]
    fn bitmask_open_status_and_hkl_helpers_classify_correctly() {
        assert!(is_cjk_hkl(ZH_CN_HKL));
        assert!(is_cjk_hkl(JA_JP_HKL));
        assert!(is_cjk_hkl(KO_KR_HKL));
        assert!(!is_cjk_hkl(EN_US_HKL));
        assert!(!is_cjk_hkl(EN_GB_HKL));

        assert!(needs_english_switch(true, IME_CMODE_NATIVE | IME_CMODE_SYMBOL));
        assert_eq!(english_conversion_mode(IME_CMODE_NATIVE | IME_CMODE_SYMBOL), 0);

        // Closed IME retaining stale NATIVE|SYMBOL bits -> MUST NOT switch (WIME-05).
        assert!(!needs_english_switch(false, IME_CMODE_NATIVE | IME_CMODE_SYMBOL));
        assert!(!needs_english_switch(false, IME_CMODE_NATIVE));
        assert!(!needs_english_switch(false, IME_CMODE_FULLSHAPE));

        // Open + half-width English -> MUST NOT switch.
        assert!(!needs_english_switch(true, IME_CMODE_ALPHANUMERIC));
        assert!(!needs_english_switch(true, IME_CMODE_SYMBOL));

        // Open + full-width English -> switch; unrelated bits preserved.
        assert!(needs_english_switch(true, IME_CMODE_FULLSHAPE));
        assert_eq!(english_conversion_mode(IME_CMODE_FULLSHAPE | 0x0100), 0x0100);
    }

    #[test]
    fn closed_ime_and_missing_ime_window_return_none_with_zero_writes() {
        // WIME-05: closed IME with stale 0x401 performs zero SET writes.
        let closed = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 0);
        assert!(
            ImeGuardInner::acquire_with(FakeImeBackend(closed.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .is_none()
        );
        assert_eq!(closed.borrow().conversion_mode, Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL));
        assert!(
            closed
                .borrow()
                .log
                .iter()
                .all(|op| op.wparam != IMC_SETCONVERSIONMODE)
        );

        // WIME-03 subtractive guarantee: window without ImmGetDefaultIMEWnd returns Ok(None)
        // cleanly without touching thread HKL or posting any async message.
        let no_ime = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        no_ime.borrow_mut().ime_windows.clear();
        assert!(
            ImeGuardInner::acquire_with(FakeImeBackend(no_ime.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .is_none()
        );
        assert!(no_ime.borrow().log.is_empty());
        assert_eq!(no_ime.borrow().layouts_by_thread, vec![(42, ZH_CN_HKL)]);
    }

    #[test]
    fn conversion_mode_guard_switches_zh_to_en_and_restores_without_mutating_hkl() {
        let state = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let mut guard =
            ImeGuardInner::acquire_with(FakeImeBackend(state.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .expect("open Chinese IME must acquire guard");
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_ALPHANUMERIC));
        assert_eq!(state.borrow().layouts_by_thread, vec![(42, ZH_CN_HKL)]);
        assert!(state.borrow().log.iter().all(|op| op.timeout_ms == IME_SEND_TIMEOUT_MS));

        assert_eq!(guard.try_restore().ok(), Some(RestoreOutcome::Restored));
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL));
        assert_eq!(state.borrow().layouts_by_thread, vec![(42, ZH_CN_HKL)]);
    }

    #[test]
    fn cancellation_during_probe_aborts_before_write_and_after_write_restores_immediately() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let state = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        state.borrow_mut().cancel_after_send_index = Some((0, Arc::clone(&cancel_flag)));

        let res = ImeGuardInner::acquire_with(
            FakeImeBackend(state.clone()),
            100,
            true,
            Duration::ZERO,
            &|| cancel_flag.load(Ordering::SeqCst),
        );
        assert!(matches!(res, Err(AcquireInnerError::Cancelled(None))));
        assert_eq!(state.borrow().log.len(), 1);
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL));

        let cancel_after_write = Arc::new(AtomicBool::new(false));
        let state2 = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        state2.borrow_mut().cancel_after_send_index = Some((2, Arc::clone(&cancel_after_write)));

        let res2 = ImeGuardInner::acquire_with(
            FakeImeBackend(state2.clone()),
            100,
            true,
            Duration::ZERO,
            &|| cancel_after_write.load(Ordering::SeqCst),
        );
        assert!(matches!(res2, Err(AcquireInnerError::Cancelled(None))));
        assert_eq!(state2.borrow().conversion_mode, Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL));
    }

    #[test]
    fn pending_restore_retries_busy_window_and_bounds_permanently_hung_window() {
        let state = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let mut guard =
            ImeGuardInner::acquire_with(FakeImeBackend(state.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .expect("guard");
        state.borrow_mut().fail_set_mode = true;
        let pending = guard
            .try_restore()
            .expect_err("busy target must return PendingImeRestore instead of silent success");
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_ALPHANUMERIC));

        let pending = match pending.retry() {
            Err(PendingRestoreInnerError::Retryable(p)) => p,
            other => panic!("expected Retryable, got {}", other.is_ok()),
        };

        state.borrow_mut().fail_set_mode = false;
        assert_eq!(pending.retry().ok(), Some(RestoreOutcome::Restored));
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL));

        // Permanently hung window exhausts bounded retry budget and surfaces Exhausted.
        let hung = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let mut guard2 =
            ImeGuardInner::acquire_with(FakeImeBackend(hung.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .expect("guard");
        hung.borrow_mut().fail_set_mode = true;
        let mut pending2 = guard2.try_restore().expect_err("pending");
        let mut exhausted = false;
        for _ in 0..MAX_PENDING_RESTORE_RETRIES {
            match pending2.retry() {
                Err(PendingRestoreInnerError::Retryable(next)) => pending2 = next,
                Err(PendingRestoreInnerError::Exhausted { target_hwnd, .. }) => {
                    assert_eq!(target_hwnd, 100);
                    exhausted = true;
                    break;
                }
                Ok(other) => panic!("unexpected ok on permanently hung window: {other:?}"),
            }
        }
        assert!(exhausted);

        // Unrelated foreground window -> pending retry safely skips without writing.
        let moved = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let mut guard3 =
            ImeGuardInner::acquire_with(FakeImeBackend(moved.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("not cancelled")
                .expect("guard");
        moved.borrow_mut().fail_set_mode = true;
        let pending3 = guard3.try_restore().expect_err("pending");
        {
            let mut s = moved.borrow_mut();
            s.fail_set_mode = false;
            s.foreground = Some(999);
            s.valid_windows.push(999);
            s.threads.push((999, 777));
        }
        assert_eq!(pending3.retry().ok(), Some(RestoreOutcome::Skipped));
        assert_eq!(moved.borrow().conversion_mode, Some(IME_CMODE_ALPHANUMERIC));
    }

    #[test]
    fn hung_window_and_english_mode_degrade_silently_without_mutation() {
        let hung_state = FakeImeState::zh_cn(IME_CMODE_NATIVE, 1);
        hung_state.borrow_mut().hung = true;
        assert!(
            ImeGuardInner::acquire_with(FakeImeBackend(hung_state.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("ok")
                .is_none()
        );
        assert_eq!(hung_state.borrow().log.len(), 1);

        let en_mode = FakeImeState::zh_cn(IME_CMODE_ALPHANUMERIC, 1);
        assert!(
            ImeGuardInner::acquire_with(FakeImeBackend(en_mode.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("ok")
                .is_none()
        );
        assert!(en_mode.borrow().log.iter().all(|op| op.wparam != IMC_SETCONVERSIONMODE));

        let pure_en = FakeImeState::zh_cn(IME_CMODE_NATIVE, 1);
        pure_en.borrow_mut().layouts_by_thread = vec![(42, EN_US_HKL)];
        assert!(
            ImeGuardInner::acquire_with(FakeImeBackend(pure_en.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("ok")
                .is_none()
        );
        assert!(pure_en.borrow().log.is_empty());
    }

    #[test]
    fn drop_skips_restore_when_foreground_switched_to_another_app_but_restores_same_thread_dialog() {
        let state = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let guard = ImeGuardInner::acquire_with(FakeImeBackend(state.clone()), 100, true, Duration::ZERO, &|| false)
            .expect("ok")
            .expect("guard");
        {
            let mut s = state.borrow_mut();
            s.foreground = Some(999);
            s.valid_windows.push(999);
            s.threads.push((999, 777));
        }
        drop(guard);
        assert_eq!(state.borrow().conversion_mode, Some(IME_CMODE_ALPHANUMERIC));

        let modal_state = FakeImeState::zh_cn(IME_CMODE_NATIVE | IME_CMODE_SYMBOL, 1);
        let modal_guard =
            ImeGuardInner::acquire_with(FakeImeBackend(modal_state.clone()), 100, true, Duration::ZERO, &|| false)
                .expect("ok")
                .expect("guard");
        {
            let mut s = modal_state.borrow_mut();
            s.foreground = Some(101);
            s.valid_windows.push(101);
            s.threads.push((101, 42));
            s.ime_windows.push((101, 200));
        }
        drop(modal_guard);
        assert_eq!(
            modal_state.borrow().conversion_mode,
            Some(IME_CMODE_NATIVE | IME_CMODE_SYMBOL)
        );
    }

    struct IsolatedEditPump {
        hwnd: isize,
        pause_pump: Arc<AtomicBool>,
        in_pause: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl IsolatedEditPump {
        fn spawn() -> Self {
            let pause_pump = Arc::new(AtomicBool::new(false));
            let in_pause = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let pause_bg = Arc::clone(&pause_pump);
            let in_pause_bg = Arc::clone(&in_pause);
            let stop_bg = Arc::clone(&stop);
            let (tx, rx) = mpsc::sync_channel::<isize>(1);

            let handle = std::thread::spawn(move || {
                // SAFETY: Valid Win32 class/title wide strings and off-screen non-activating flags.
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE,
                        w!("EDIT"),
                        w!("deskdive-ime-live-probe"),
                        WS_POPUP,
                        -32000,
                        -32000,
                        64,
                        32,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null(),
                    )
                };
                if hwnd.is_null() {
                    let _ = tx.send(0);
                    return;
                }
                let mut msg = MSG::default();
                // SAFETY: Warm up own-thread IMM32 before returning handle.
                unsafe {
                    let ime = ImmGetDefaultIMEWnd(hwnd);
                    if !ime.is_null() {
                        let mut dummy: usize = 0;
                        let _ = SendMessageTimeoutW(
                            ime,
                            WM_IME_CONTROL,
                            IMC_GETCONVERSIONMODE,
                            0,
                            SMTO_ABORTIFHUNG,
                            500,
                            &mut dummy,
                        );
                    }
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                let _ = tx.send(hwnd as isize);
                while !stop_bg.load(Ordering::Acquire) {
                    if pause_bg.load(Ordering::Acquire) {
                        in_pause_bg.store(true, Ordering::Release);
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    in_pause_bg.store(false, Ordering::Release);
                    // SAFETY: Wakes immediately when cross-thread SendMessageTimeoutW arrives.
                    unsafe {
                        let _ = MsgWaitForMultipleObjectsEx(0, null(), 5, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                        if pause_bg.load(Ordering::Acquire) {
                            continue;
                        }
                        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
                in_pause_bg.store(false, Ordering::Release);
                // SAFETY: Destroy the window on its owning thread before exit.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
            });

            let hwnd = rx.recv().expect("isolated EDIT thread died before creating window");
            assert_ne!(hwnd, 0, "CreateWindowExW(EDIT) failed");
            Self {
                hwnd,
                pause_pump,
                in_pause,
                stop,
                handle: Some(handle),
            }
        }

        fn pause_and_wait(&self) {
            self.pause_pump.store(true, Ordering::Release);
            // SAFETY: Posting WM_NULL to our own valid window is a documented wake no-op.
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, WM_NULL, 0, 0);
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            while !self.in_pause.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < deadline, "pump did not enter pause state");
                std::thread::yield_now();
            }
        }

        fn resume_and_wait(&self) {
            self.pause_pump.store(false, Ordering::Release);
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            while self.in_pause.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < deadline, "pump did not resume");
                std::thread::yield_now();
            }
        }
    }

    impl Drop for IsolatedEditPump {
        fn drop(&mut self) {
            self.pause_pump.store(false, Ordering::Release);
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn live_win32_non_activating_edit_window_ime_round_trip_and_busy_recovery() {
        let fg_before = Win32ImeOps.foreground_window();
        let edit = IsolatedEditPump::spawn();
        let hwnd_id = edit.hwnd;
        assert_ne!(
            Win32ImeOps.foreground_window(),
            Some(hwnd_id),
            "non-activating test window must never steal foreground focus"
        );

        let initial = probe_window_ime(hwnd_id).expect("own EDIT window must probe cleanly");
        if !is_cjk_hkl(initial.hkl) {
            return;
        }
        let ime_wnd = initial
            .ime_wnd
            .expect("CJK thread EDIT window must have an ImmGetDefaultIMEWnd");
        let orig_mode = initial
            .conversion_mode
            .expect("IMC_GETCONVERSIONMODE must succeed within 50 ms");
        let orig_open = initial.open_status.unwrap_or(false);
        let chinese_mode = IME_CMODE_NATIVE | IME_CMODE_SYMBOL;

        // 1. WIME-05: closed IME (open=false) retaining stale 0x401 MUST NOT switch.
        assert!(
            Win32ImeOps
                .send_timeout(ime_wnd, WM_IME_CONTROL, IMC_SETOPENSTATUS, 0, IME_SEND_TIMEOUT_MS)
                .is_some()
        );
        assert!(
            Win32ImeOps
                .send_timeout(
                    ime_wnd,
                    WM_IME_CONTROL,
                    IMC_SETCONVERSIONMODE,
                    chinese_mode as isize,
                    IME_SEND_TIMEOUT_MS,
                )
                .is_some()
        );
        let closed_snap = probe_window_ime(hwnd_id).expect("closed probe");
        assert_eq!(closed_snap.open_status, Some(false));
        assert_eq!(closed_snap.conversion_mode, Some(chinese_mode));
        assert!(ImeGuard::acquire_for_window(hwnd_id).is_none());
        assert_eq!(
            probe_window_ime(hwnd_id).and_then(|s| s.conversion_mode),
            Some(chinese_mode)
        );

        // 2. Open IME explicitly (open=true, mode=0x401) -> synchronous IMM32 switch & restore.
        assert!(
            Win32ImeOps
                .send_timeout(ime_wnd, WM_IME_CONTROL, IMC_SETOPENSTATUS, 1, IME_SEND_TIMEOUT_MS)
                .is_some()
        );
        assert!(
            Win32ImeOps
                .send_timeout(
                    ime_wnd,
                    WM_IME_CONTROL,
                    IMC_SETCONVERSIONMODE,
                    chinese_mode as isize,
                    IME_SEND_TIMEOUT_MS,
                )
                .is_some()
        );
        let started = std::time::Instant::now();
        let guard = ImeGuard::acquire_for_window(hwnd_id).expect("open CJK native mode must arm ImeGuard");
        let guarded_snap = probe_window_ime(hwnd_id).expect("guarded probe");
        assert_eq!(guarded_snap.conversion_mode, Some(IME_CMODE_ALPHANUMERIC));
        assert_eq!(guarded_snap.hkl, initial.hkl, "HKL must never be mutated");
        assert_eq!(guard.try_restore().ok(), Some(RestoreOutcome::Restored));
        let elapsed = started.elapsed();

        let restored_snap = probe_window_ime(hwnd_id).expect("restored probe");
        assert_eq!(restored_snap.conversion_mode, Some(chinese_mode));
        assert_eq!(restored_snap.hkl, initial.hkl);

        // 3. WIME-02: busy window (pause message pump 120 ms during restore) -> try_restore
        //    returns PendingImeRestore, then retry recovers exact 0x401 after pump resumes.
        let busy_guard = ImeGuard::acquire_for_window(hwnd_id).expect("open CJK mode must arm busy guard");
        edit.pause_and_wait();
        let busy_started = std::time::Instant::now();
        let pending = busy_guard
            .try_restore()
            .expect_err("120 ms paused pump must surface PendingImeRestore");
        let busy_timeout_elapsed = busy_started.elapsed();
        assert!(busy_timeout_elapsed >= Duration::from_millis(30));

        let remaining_pause = Duration::from_millis(120).saturating_sub(busy_timeout_elapsed);
        if !remaining_pause.is_zero() {
            std::thread::sleep(remaining_pause);
        }
        edit.resume_and_wait();

        assert_eq!(pending.retry().ok(), Some(RestoreOutcome::Restored));
        let recovered_snap = probe_window_ime(hwnd_id).expect("recovered probe");
        assert_eq!(recovered_snap.conversion_mode, Some(chinese_mode));

        // Restore original window state before dropping pump thread.
        let _ = Win32ImeOps.send_timeout(
            ime_wnd,
            WM_IME_CONTROL,
            IMC_SETCONVERSIONMODE,
            orig_mode as isize,
            IME_SEND_TIMEOUT_MS,
        );
        let _ = Win32ImeOps.send_timeout(
            ime_wnd,
            WM_IME_CONTROL,
            IMC_SETOPENSTATUS,
            isize::from(orig_open),
            IME_SEND_TIMEOUT_MS,
        );

        eprintln!(
            "live_ime_round_trip: hkl={:#x} closed_kept={:#x} guarded={:?} restored={:?} busy_timeout={:.2}ms recovered={:?} fast_elapsed={:.2}ms fg_preserved={}",
            initial.hkl,
            chinese_mode,
            guarded_snap.conversion_mode,
            restored_snap.conversion_mode,
            busy_timeout_elapsed.as_secs_f64() * 1000.0,
            recovered_snap.conversion_mode,
            elapsed.as_secs_f64() * 1000.0,
            Win32ImeOps.foreground_window() == fg_before
        );
    }
}
