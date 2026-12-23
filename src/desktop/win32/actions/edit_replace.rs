// Ported from upstream vercel-labs/agent-desktop (crates/windows/src/actions/edit_replace.rs:1-60)
//!
//! Replacing the text of a native edit control as an edit.
//!
//! `ValuePattern.SetValue` on a user32 Edit or RichEdit control is
//! `WM_SETTEXT`, which clears the control's modify flag and tells its owner
//! nothing, so a document the owner would prompt to save closes without a
//! prompt. Selecting all text and sending `EM_REPLACESEL` is an edit: it sets
//! the modify flag, records undo and sends `EN_CHANGE`. Both messages are sent
//! to the control window with `SendMessageTimeoutW(SMTO_ABORTIFHUNG)`, so no
//! activation, pointer move or focus change happens and a hung owner is
//! bounded by the deadline.

use serde_json::json;
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND},
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetClassNameW, GetWindowThreadProcessId, IsWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    },
};

use super::chain::after_delivery;
use super::delivery_chain::{ActionError, ActionErrorCode, Deadline, DeliveryDisposition};
use crate::desktop::win32::uipi::check_target_integrity;

const EDIT_TOKEN: &str = "edit";
const RICH_EDIT_PREFIX: &str = "richedit";

/// `EM_SETSEL` selects a character range; `(0, -1)` selects the whole text.
pub const EM_SETSEL: u32 = 0x00B1;
/// `EM_REPLACESEL` replaces the selection as one undoable edit.
pub const EM_REPLACESEL: u32 = 0x00C2;
const SELECT_ALL_END: isize = -1;
const CAN_UNDO: usize = 1;
const SEND_TIMEOUT_MS: u128 = 2_000;
const ERROR_TIMEOUT: u32 = 1460;

/// Whether a window class names a user32 Edit or RichEdit control, or a
/// toolkit superclass of one that keeps the class name as a dotted token.
pub fn is_native_edit_class(class: &str) -> bool {
    class.split('.').any(|token| {
        let token = token.to_ascii_lowercase();
        token == EDIT_TOKEN || token.starts_with(RICH_EDIT_PREFIX)
    })
}

/// A native edit control of one verified process and top-level root window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeEditWindow {
    /// Window handle of the Edit/RichEdit control.
    pub hwnd: isize,
    /// Owning process id the handle must still belong to before every message.
    pub expected_pid: u32,
    /// Top-level root window the control must belong to (0 skips root check only
    /// when caller has no root window context).
    pub expected_root_hwnd: isize,
}

impl NativeEditWindow {
    /// Re-verifies the window is open, still belongs to `expected_pid`, still
    /// lives under `expected_root_hwnd` (when non-zero), is still a native edit
    /// class, and clears the fail-closed UIPI integrity pre-flight.
    pub fn verify(&self) -> Result<(), ActionError> {
        if self.hwnd == 0 {
            return Err(ActionError::new(
                ActionErrorCode::InvalidArgs,
                "native edit window handle is null",
            ));
        }
        let hwnd = self.hwnd as HWND;
        // SAFETY: `hwnd` is a caller-supplied window handle value; IsWindow
        // only reads window-manager state for the current desktop.
        if unsafe { IsWindow(hwnd) } == 0 {
            return Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                format!("native edit window {:#x} is no longer open", self.hwnd),
            ));
        }
        let pid = window_process_id(self.hwnd);
        if pid != Some(self.expected_pid) {
            return Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                format!(
                    "native edit window {:#x} belongs to pid {:?}, expected pid {}",
                    self.hwnd, pid, self.expected_pid
                ),
            )
            .with_details(json!({
                "hwnd": self.hwnd,
                "live_pid": pid,
                "expected_pid": self.expected_pid,
            })));
        }
        if self.expected_root_hwnd != 0 {
            let live_root = root_window_of(self.hwnd);
            let expected_root = root_window_of(self.expected_root_hwnd).or(Some(self.expected_root_hwnd));
            if live_root != expected_root {
                return Err(ActionError::new(
                    ActionErrorCode::ActionFailed,
                    format!(
                        "native edit window {:#x} belongs to root window {:?}, expected {:?}",
                        self.hwnd, live_root, expected_root
                    ),
                )
                .with_details(json!({
                    "hwnd": self.hwnd,
                    "live_root_hwnd": live_root,
                    "expected_root_hwnd": expected_root,
                })));
            }
        }
        match window_class_name(self.hwnd) {
            Some(class) if is_native_edit_class(&class) => {}
            Some(class) => {
                return Err(ActionError::new(
                    ActionErrorCode::ActionFailed,
                    format!("window {:#x} class {class:?} is not a native edit class", self.hwnd),
                ));
            }
            None => {
                return Err(ActionError::new(
                    ActionErrorCode::ActionFailed,
                    format!("window {:#x} class name could not be read", self.hwnd),
                ));
            }
        }
        check_target_integrity(self.hwnd, "EM_REPLACESEL")
    }
}

/// Top-level ancestor (`GA_ROOT`) of `hwnd` when `hwnd` is a live window.
pub fn root_window_of(hwnd: isize) -> Option<isize> {
    if hwnd == 0 {
        return None;
    }
    let raw = hwnd as HWND;
    // SAFETY: IsWindow and GetAncestor only read window-manager state.
    if unsafe { IsWindow(raw) } == 0 {
        return None;
    }
    let root = unsafe { GetAncestor(raw, GA_ROOT) };
    let root = if root.is_null() { raw } else { root };
    Some(root as isize)
}

/// The process id that owns `hwnd`, or `None` when the window is gone.
pub fn window_process_id(hwnd: isize) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: `GetWindowThreadProcessId` writes the pid into the valid out
    // pointer; a null hwnd is rejected above.
    let thread = unsafe { GetWindowThreadProcessId(hwnd as HWND, &mut pid) };
    (thread != 0 && pid != 0).then_some(pid)
}

/// The window class name of `hwnd`, or `None` when it cannot be read.
pub fn window_class_name(hwnd: isize) -> Option<String> {
    if hwnd == 0 {
        return None;
    }
    let mut class = [0u16; 256];
    // SAFETY: the buffer is valid for its declared length and hwnd was
    // checked non-zero; GetClassNameW writes at most `class.len()` units.
    let len = unsafe { GetClassNameW(hwnd as HWND, class.as_mut_ptr(), class.len() as i32) };
    (len > 0).then(|| String::from_utf16_lossy(&class[..len as usize]))
}

/// Builds a [`NativeEditWindow`] when `class_name` names a native edit class,
/// the live window handle belongs to `expected_pid`, and (when
/// `expected_root_hwnd` is non-zero) its `GA_ROOT` matches `expected_root_hwnd`.
pub fn from_class_and_handle(
    native_hwnd: Option<isize>,
    expected_pid: u32,
    expected_root_hwnd: isize,
    class_name: Option<&str>,
) -> Option<NativeEditWindow> {
    if expected_pid == 0 || !class_name.is_some_and(is_native_edit_class) {
        return None;
    }
    let hwnd = native_hwnd.filter(|hwnd| *hwnd != 0)?;
    if window_process_id(hwnd) != Some(expected_pid) {
        return None;
    }
    if expected_root_hwnd != 0
        && root_window_of(hwnd) != root_window_of(expected_root_hwnd).or(Some(expected_root_hwnd))
    {
        return None;
    }
    Some(NativeEditWindow {
        hwnd,
        expected_pid,
        expected_root_hwnd,
    })
}

/// Replaces all text with `value` as one undoable edit.
///
/// Rejects a NUL character before touching the control; no window is
/// activated and no focus is taken.
pub fn replace_text(edit: &NativeEditWindow, value: &str, deadline: Deadline) -> Result<bool, ActionError> {
    reject_nul(value)?;
    deadline.ensure_remaining()?;
    edit.verify()?;
    send(edit, EM_SETSEL, 0, SELECT_ALL_END, deadline)?;
    replace_selection(edit, value, deadline)?;
    Ok(true)
}

fn reject_nul(text: &str) -> Result<(), ActionError> {
    if text.contains('\0') {
        return Err(ActionError::new(
            ActionErrorCode::InvalidArgs,
            "A native edit value cannot contain a NUL character",
        )
        .not_delivered());
    }
    Ok(())
}

fn replace_selection(edit: &NativeEditWindow, text: &str, deadline: Deadline) -> Result<(), ActionError> {
    // The selection already moved: a failed re-verification or send is no
    // longer provably "nothing happened".
    edit.verify().map_err(after_delivery)?;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that outlives the
    // synchronous message call; SendMessageTimeoutW copies the text inside the
    // call and SMTO_ABORTIFHUNG bounds a hung owner.
    send(edit, EM_REPLACESEL, CAN_UNDO, wide.as_ptr() as isize, deadline)
        .map(|_| ())
        .map_err(after_delivery)
}

fn send(
    edit: &NativeEditWindow,
    message: u32,
    wparam: usize,
    lparam: isize,
    deadline: Deadline,
) -> Result<usize, ActionError> {
    deadline.ensure_remaining()?;
    let timeout = deadline.remaining().as_millis().clamp(1, SEND_TIMEOUT_MS) as u32;
    let mut result: usize = 0;
    // SAFETY: `edit.hwnd` was verified as a live window of `expected_pid`; the
    // out pointer is valid for the call and the timeout is bounded above.
    let ok = unsafe {
        SendMessageTimeoutW(
            edit.hwnd as HWND,
            message,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            timeout,
            &mut result,
        )
    };
    if ok == 0 {
        // SAFETY: GetLastError reads the thread-local last-error value set by
        // the failed SendMessageTimeoutW immediately above.
        let last = unsafe { GetLastError() };
        let code = if last == ERROR_TIMEOUT {
            ActionErrorCode::DeadlineExceeded
        } else {
            ActionErrorCode::ActionFailed
        };
        // Once SendMessageTimeoutW has dispatched across a window message queue,
        // a 0 return (ERROR_TIMEOUT or ambiguous 0 error when the target is still
        // processing) cannot prove nothing happened: report `Unknown` so callers
        // inspect state rather than replaying a potentially applied edit.
        return Err(ActionError::new(
            code,
            format!(
                "SendMessageTimeoutW(0x{message:04X}) to native edit window {:#x} timed out or failed (GetLastError={last})",
                edit.hwnd
            ),
        )
        .with_details(json!({
            "hwnd": edit.hwnd,
            "message": message,
            "win32_error": last,
            "timeout_ms": timeout,
        }))
        .with_delivery(DeliveryDisposition::Unknown));
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        ptr::{null, null_mut},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, ES_MULTILINE, GetWindowTextLengthW,
            GetWindowTextW, RegisterClassExW, SendMessageW, SetWindowTextW, WM_COMMAND, WNDCLASSEXW, WS_CHILD,
            WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        },
    };

    const EM_GETMODIFY: u32 = 0x00B8;
    const EN_CHANGE_CODE: u32 = 0x0300;

    static EN_CHANGE_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CLASS_COUNTER: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn en_change_count() -> usize {
        EN_CHANGE_COUNT.load(Ordering::SeqCst)
    }

    unsafe extern "system" fn parent_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
            if msg == WM_COMMAND && ((wparam >> 16) & 0xFFFF) as u32 == EN_CHANGE_CODE {
                EN_CHANGE_COUNT.fetch_add(1, Ordering::SeqCst);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(crate) struct EditFixture {
        pub(crate) parent: HWND,
        pub(crate) edit: HWND,
    }

    impl EditFixture {
        pub(crate) fn new(initial: &str) -> Self {
            let class_name = format!(
                "RustCuaEditTestParent{}-{}",
                std::process::id(),
                CLASS_COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let class_w = wide(&class_name);
            let instance = unsafe { GetModuleHandleW(null()) };
            let window_class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(parent_proc),
                hInstance: instance,
                lpszClassName: class_w.as_ptr(),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassExW(&window_class) };
            assert_ne!(atom, 0, "RegisterClassExW failed");
            let title = wide("RustCua edit replacement test");
            let parent = unsafe {
                CreateWindowExW(
                    0,
                    class_w.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    240,
                    120,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                )
            };
            assert!(!parent.is_null(), "CreateWindowExW parent failed");
            let edit_class = wide("EDIT");
            let edit = unsafe {
                CreateWindowExW(
                    0,
                    edit_class.as_ptr(),
                    wide(initial).as_ptr(),
                    WS_CHILD | WS_VISIBLE | ES_MULTILINE as u32 | ES_AUTOHSCROLL as u32,
                    0,
                    0,
                    200,
                    80,
                    parent,
                    null_mut(),
                    instance,
                    null(),
                )
            };
            assert!(!edit.is_null(), "CreateWindowExW edit failed");
            let fixture = Self { parent, edit };
            fixture.set_text(initial);
            fixture
        }

        pub(crate) fn set_text(&self, text: &str) {
            let text = wide(text);
            let ok = unsafe { SetWindowTextW(self.edit, text.as_ptr()) };
            assert_ne!(ok, 0, "SetWindowTextW failed");
        }

        pub(crate) fn text(&self) -> String {
            let len = unsafe { GetWindowTextLengthW(self.edit) };
            assert!(len >= 0, "GetWindowTextLengthW failed");
            let mut buffer = vec![0u16; len as usize + 1];
            let written = unsafe { GetWindowTextW(self.edit, buffer.as_mut_ptr(), buffer.len() as i32) };
            assert!(written >= 0, "GetWindowTextW failed");
            String::from_utf16_lossy(&buffer[..written as usize])
        }

        pub(crate) fn modifier(&self) -> bool {
            unsafe { SendMessageW(self.edit, EM_GETMODIFY, 0, 0) != 0 }
        }

        pub(crate) fn window(&self) -> super::NativeEditWindow {
            super::NativeEditWindow {
                hwnd: self.edit as isize,
                expected_pid: std::process::id(),
                expected_root_hwnd: self.parent as isize,
            }
        }
    }

    impl Drop for EditFixture {
        fn drop(&mut self) {
            unsafe {
                if !self.edit.is_null() {
                    DestroyWindow(self.edit);
                }
                if !self.parent.is_null() {
                    DestroyWindow(self.parent);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::test_support::{EditFixture, en_change_count};
    use super::*;

    #[test]
    fn user32_edit_and_rich_edit_classes_are_native_edits() {
        for class in [
            "Edit",
            "RICHEDIT50W",
            "RichEdit20W",
            "WindowsForms10.EDIT.app.0.141b42a_r6_ad1",
            "WindowsForms10.RichEdit20W.app.0.141b42a_r6_ad1",
        ] {
            assert!(is_native_edit_class(class), "{class}");
        }
    }

    #[test]
    fn other_classes_are_not_native_edits() {
        for class in [
            "",
            "Button",
            "ComboBox",
            "Editor",
            "TextBlock",
            "Chrome_RenderWidgetHostHWND",
            "ComboLBox",
        ] {
            assert!(!is_native_edit_class(class), "{class}");
        }
    }

    #[test]
    fn native_edit_handle_requires_matching_pid_root_window_and_edit_class() {
        let fixture = EditFixture::new("initial");
        let other = EditFixture::new("other");
        let pid = std::process::id();
        let hwnd = fixture.edit as isize;
        let root = fixture.parent as isize;
        let other_root = other.parent as isize;
        assert!(from_class_and_handle(Some(hwnd), pid, root, Some("Edit")).is_some());
        assert!(
            from_class_and_handle(Some(hwnd), pid, other_root, Some("Edit")).is_none(),
            "same-PID sibling top-level window must be rejected"
        );
        assert!(from_class_and_handle(Some(hwnd), pid + 1, root, Some("Edit")).is_none());
        assert!(from_class_and_handle(Some(hwnd), pid, root, Some("Button")).is_none());
        assert!(from_class_and_handle(None, pid, root, Some("Edit")).is_none());
        assert!(from_class_and_handle(Some(0), pid, root, Some("Edit")).is_none());
        assert_eq!(window_process_id(hwnd), Some(pid));
        assert_eq!(root_window_of(hwnd), Some(root));
        assert_eq!(window_class_name(hwnd).as_deref(), Some("Edit"));
        assert!(!fixture.modifier());
    }

    #[test]
    fn replace_text_edits_the_control_in_place_with_dirty_flag_and_en_change() {
        let fixture = EditFixture::new("initial text");
        assert_eq!(fixture.text(), "initial text");
        assert!(!fixture.modifier(), "freshly set text is not modified");
        let before = en_change_count();
        let edit = fixture.window();
        let replaced = replace_text(&edit, "replaced text", Deadline::after(Duration::from_secs(5)))
            .expect("EM_REPLACESEL succeeds on a live edit");
        assert!(replaced);
        assert_eq!(fixture.text(), "replaced text");
        assert!(fixture.modifier(), "EM_REPLACESEL must set the control's modify flag");
        assert!(
            en_change_count() > before,
            "EM_REPLACESEL must notify the owner with EN_CHANGE"
        );
        // A second replacement also replaces the whole previous value.
        replace_text(&edit, "second", Deadline::after(Duration::from_secs(5))).expect("second replacement");
        assert_eq!(fixture.text(), "second");
    }

    #[test]
    fn replace_text_refuses_wrong_pid_and_same_pid_other_window_before_sending() {
        let fixture = EditFixture::new("untouched");
        let other = EditFixture::new("other");
        let before = en_change_count();
        let wrong_pid = NativeEditWindow {
            hwnd: fixture.edit as isize,
            expected_pid: std::process::id() + 1,
            expected_root_hwnd: fixture.parent as isize,
        };
        let error = replace_text(&wrong_pid, "hijacked", Deadline::after(Duration::from_secs(5)))
            .expect_err("pid mismatch must refuse");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(fixture.text(), "untouched");
        assert!(!fixture.modifier());
        assert_eq!(en_change_count(), before);

        let wrong_root = NativeEditWindow {
            hwnd: fixture.edit as isize,
            expected_pid: std::process::id(),
            expected_root_hwnd: other.parent as isize,
        };
        let error = replace_text(&wrong_root, "wrong-window", Deadline::after(Duration::from_secs(5)))
            .expect_err("same-PID different root window must refuse");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(fixture.text(), "untouched");
        assert!(!fixture.modifier());
        assert_eq!(en_change_count(), before);
    }

    #[test]
    fn replace_text_refuses_a_window_that_is_not_a_native_edit() {
        let fixture = EditFixture::new("untouched");
        let parent = NativeEditWindow {
            hwnd: fixture.parent as isize,
            expected_pid: std::process::id(),
            expected_root_hwnd: fixture.parent as isize,
        };
        let error =
            replace_text(&parent, "x", Deadline::after(Duration::from_secs(5))).expect_err("parent is not an edit");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(fixture.text(), "untouched");
    }

    #[test]
    fn replace_text_timeout_during_first_message_reports_unknown_not_not_delivered() {
        use std::ptr::{null, null_mut};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };
        use windows_sys::Win32::{
            Foundation::{LPARAM, LRESULT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_WNDPROC,
                GetMessageW, MSG, PostMessageW, RegisterClassExW, SetWindowLongPtrW, TranslateMessage, WM_QUIT,
                WNDCLASSEXW, WNDPROC, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
            },
        };

        static SLOW_EM_SETSEL_RECEIVED: AtomicUsize = AtomicUsize::new(0);
        static PREV_PROC_ADDR: AtomicUsize = AtomicUsize::new(0);
        static SLOW_SEQ: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn slow_edit_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if msg == EM_SETSEL {
                SLOW_EM_SETSEL_RECEIVED.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(180));
            }
            let prev = PREV_PROC_ADDR.load(Ordering::SeqCst);
            let proc_fn: WNDPROC = unsafe { std::mem::transmute(prev) };
            unsafe { CallWindowProcW(proc_fn, hwnd, msg, wparam, lparam) }
        }

        let (ready_tx, ready_rx) = mpsc::channel::<(isize, isize)>();
        let worker = std::thread::spawn(move || {
            let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
            let class_name = wide(&format!(
                "RustCuaSlowEditParent-{}-{}",
                std::process::id(),
                SLOW_SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let instance = unsafe { GetModuleHandleW(null()) };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            assert_ne!(unsafe { RegisterClassExW(&wc) }, 0);
            let title = wide("slow edit parent");
            let parent = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    200,
                    100,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                )
            };
            let edit_class = wide("EDIT");
            let initial = wide("before");
            let edit = unsafe {
                CreateWindowExW(
                    0,
                    edit_class.as_ptr(),
                    initial.as_ptr(),
                    WS_CHILD | WS_VISIBLE,
                    4,
                    4,
                    160,
                    24,
                    parent,
                    null_mut(),
                    instance,
                    null(),
                )
            };
            let prev = unsafe { SetWindowLongPtrW(edit, GWLP_WNDPROC, slow_edit_proc as *const () as isize) };
            PREV_PROC_ADDR.store(prev as usize, Ordering::SeqCst);
            let _ = ready_tx.send((parent as isize, edit as isize));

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

        let (parent_hwnd, edit_hwnd) = ready_rx.recv_timeout(Duration::from_secs(3)).expect("slow edit ready");
        let before_received = SLOW_EM_SETSEL_RECEIVED.load(Ordering::SeqCst);
        let edit = NativeEditWindow {
            hwnd: edit_hwnd,
            expected_pid: std::process::id(),
            expected_root_hwnd: parent_hwnd,
        };
        let error = replace_text(&edit, "delayed", Deadline::after(Duration::from_millis(40)))
            .expect_err("slow EM_SETSEL must time out");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(
            error.delivery,
            DeliveryDisposition::Unknown,
            "a timed-out SendMessageTimeoutW must report Unknown, never NotDelivered"
        );
        // Give the slow window proc time to finish and confirm it ran once.
        std::thread::sleep(Duration::from_millis(220));
        assert_eq!(SLOW_EM_SETSEL_RECEIVED.load(Ordering::SeqCst), before_received + 1);
        unsafe {
            let _ = PostMessageW(parent_hwnd as HWND, WM_QUIT, 0, 0);
        }
        let _ = worker.join();
    }

    #[test]
    fn replace_text_rejects_nul_characters_without_touching_the_edit() {
        let fixture = EditFixture::new("untouched");
        let edit = fixture.window();
        let error =
            replace_text(&edit, "bad\0value", Deadline::after(Duration::from_secs(5))).expect_err("NUL rejected");
        assert_eq!(error.code, ActionErrorCode::InvalidArgs);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(fixture.text(), "untouched");
        assert!(!fixture.modifier());
    }

    #[test]
    fn replace_text_refuses_an_expired_deadline() {
        let fixture = EditFixture::new("untouched");
        let edit = fixture.window();
        let expired = Deadline::from_instant(Instant::now() - Duration::from_millis(1));
        let error = replace_text(&edit, "late", expired).expect_err("expired deadline");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(fixture.text(), "untouched");
        assert!(!fixture.modifier());
    }
}
