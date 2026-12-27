//! Real native Win32 receiver fixture process for WU-1.1 discriminant experiments.
//!
//! Every window here is an independent OS process creating genuine native Win32 windows and
//! controls. Cross-process tests driven by `cua-wu11-harness` exercise real UI Automation
//! (`WM_GETOBJECT`), real `SetForegroundWindow`, and real `SendInput` against these windows —
//! never an in-memory fake object.
//!
//! Modes (`--mode`):
//! - `foreground-a`: `WS_OVERLAPPEDWINDOW | WS_VISIBLE` window containing a multiline `EDIT`
//!   prefilled with `USER_FOREGROUND_SELECTION_LINE_1\r\nKEEP_ME_INTACT` and selection `(5, 25)`.
//!   Counts `WM_ACTIVATE` / edit `WM_KILLFOCUS`; `WM_APP + 1` atomically dumps live HWNDs,
//!   `EM_GETSEL`, `WM_GETTEXT` and counters to `--state-file`.
//! - `background-form-b`: `WS_OVERLAPPEDWINDOW` shown without activation
//!   (`SetWindowPos(SWP_SHOWWINDOW | SWP_NOACTIVATE)`, so it never steals the foreground). Contains native `EDIT` (ID 1001, `"INITIAL_VALUE"`) and `BUTTON` (ID 1002,
//!   `"Save Form"`). `BN_CLICKED` reads the live EDIT text and `EM_GETMODIFY` and writes a JSON
//!   save file to `--save-path`. `WM_APP + 10` destroys and recreates the EDIT at the same
//!   position with the same ID/title/style, writing `{old_edit_hwnd, new_edit_hwnd,
//!   rebuild_count}` to `--state-file`.
//! - `canvas-b`: self-drawn native window with no child controls (no UIA Invoke/Value/Toggle
//!   patterns) painting a multi-color pattern for PrintWindow/WGC capture verification. Every
//!   real `WM_LBUTTONDOWN` / `WM_MOUSEMOVE` / `WM_LBUTTONUP` is appended as a JSON line to
//!   `--event-log` and flushed.
//!
//! On startup each mode prints one JSON ready line (`{hwnd, ...}`) to stdout and flushes it.

#[cfg(not(target_os = "windows"))]
fn main() -> std::process::ExitCode {
    eprintln!("cua-win32-fixture requires a Windows host");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    fixture::main()
}

#[cfg(target_os = "windows")]
mod fixture {
    use std::{
        ffi::c_void,
        fs::{self, OpenOptions},
        io::{self, Write},
        path::{Path, PathBuf},
        ptr::null_mut,
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
        },
    };

    use clap::{Parser, ValueEnum};
    use cua_testkit::protocol::{
        BUTTON_CONTROL_ID, CanvasEventEntry, CanvasReady, CanvasRect, EDIT_CONTROL_ID, FOREGROUND_A_INITIAL_SEL,
        FOREGROUND_A_INITIAL_TEXT, FORM_B_INITIAL_TEXT, FORM_LABEL_TITLE, ForegroundAReady, ForegroundAState,
        ForegroundATimelineEntry, FormBReady, FormBRebuildState, FormBSaveFile, MSG_KILLFOCUS, MSG_LBUTTONDOWN,
        MSG_LBUTTONUP, MSG_MOUSEMOVE, SAVE_BUTTON_TITLE, WM_APP_DUMP_FOREGROUND_A, WM_APP_REBUILD_EDIT_B,
        WM_APP_SET_PEER_HWND_A,
    };
    use serde::Serialize;
    use windows::{
        Win32::{
            Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::Gdi::{
                BeginPaint, COLOR_WINDOW, ClientToScreen, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HBRUSH,
                HDC, HGDIOBJ, PAINTSTRUCT, ScreenToClient, UpdateWindow,
            },
            System::{
                LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount, Threading::GetCurrentProcessId,
            },
            UI::{
                Controls::{EM_GETMODIFY, EM_GETSEL, EM_SETSEL},
                HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
                Input::KeyboardAndMouse::SetFocus,
                WindowsAndMessaging::{
                    BN_CLICKED, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CallWindowProcW, CreateWindowExW,
                    DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE,
                    ES_WANTRETURN, GW_HWNDNEXT, GWL_STYLE, GWLP_WNDPROC, GetClientRect, GetForegroundWindow,
                    GetMessageW, GetWindow, GetWindowLongW, GetWindowRect, HICON, HMENU, HWND_BOTTOM, IDC_ARROW,
                    LoadCursorW, MSG, PostQuitMessage, RegisterClassExW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
                    SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
                    ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_COMMAND, WM_DESTROY,
                    WM_ERASEBKGND, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
                    WM_MOUSEMOVE, WM_PAINT, WM_SETFOCUS, WNDCLASS_STYLES, WNDCLASSEXW, WNDPROC, WS_BORDER, WS_CHILD,
                    WS_EX_CLIENTEDGE, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
                },
            },
        },
        core::{PCWSTR, w},
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum Mode {
        ForegroundA,
        BackgroundFormB,
        CanvasB,
    }

    #[derive(Debug, Parser)]
    #[command(name = "cua-win32-fixture", about = "Real native Win32 receiver window fixture")]
    struct Args {
        #[arg(long, value_enum)]
        mode: Mode,
        #[arg(long)]
        title: String,
        #[arg(long)]
        state_file: Option<PathBuf>,
        #[arg(long)]
        save_path: Option<PathBuf>,
        #[arg(long)]
        event_log: Option<PathBuf>,
        #[arg(long)]
        timeline_log: Option<PathBuf>,
        #[arg(long, default_value_t = 100, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, default_value_t = 100, allow_hyphen_values = true)]
        y: i32,
        #[arg(long, default_value_t = 640)]
        w: i32,
        #[arg(long, default_value_t = 420)]
        h: i32,
    }

    struct FixtureConfig {
        mode: Mode,
        state_file: Option<PathBuf>,
        save_path: Option<PathBuf>,
        event_log: Option<PathBuf>,
        timeline_log: Option<PathBuf>,
    }

    const WINDOW_CLASS_NAME: PCWSTR = w!("CuaTestkitFixtureWnd");
    const MK_LBUTTON_MASK: usize = 0x0001;

    static CONFIG: OnceLock<FixtureConfig> = OnceLock::new();
    static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
    static PEER_HWND: AtomicIsize = AtomicIsize::new(0);
    static EDIT_HWND: AtomicIsize = AtomicIsize::new(0);
    static BUTTON_HWND: AtomicIsize = AtomicIsize::new(0);
    static PREV_EDIT_PROC: Mutex<WNDPROC> = Mutex::new(None);
    static KILL_FOCUS_COUNT: AtomicU32 = AtomicU32::new(0);
    static ACTIVATE_COUNT: AtomicU32 = AtomicU32::new(0);
    static SAVE_COUNT: AtomicU32 = AtomicU32::new(0);
    static REBUILD_COUNT: AtomicU32 = AtomicU32::new(0);
    static OLD_EDIT_HWND: AtomicU64 = AtomicU64::new(0);
    /// Set when the first foreground-a state dump completes. Until then every WM_SETFOCUS
    /// re-selects the contract range so focus churn before measurement cannot perturb it; after
    /// it, a focus change is left observable in the selection.
    static MEASUREMENT_STARTED: AtomicBool = AtomicBool::new(false);

    pub fn main() -> std::process::ExitCode {
        let args = Args::parse();
        match run(args) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cua-win32-fixture error: {error}");
                std::process::ExitCode::from(2)
            }
        }
    }

    fn run(args: Args) -> Result<(), String> {
        // SAFETY: lives for the whole process; best effort so window geometry is in physical pixels.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

        let config = FixtureConfig {
            mode: args.mode,
            state_file: args.state_file.clone(),
            save_path: args.save_path.clone(),
            event_log: args.event_log.clone(),
            timeline_log: args.timeline_log.clone(),
        };
        match args.mode {
            Mode::ForegroundA => {
                if config.state_file.is_none() {
                    return Err("--state-file is required for --mode foreground-a".to_owned());
                }
            }
            Mode::BackgroundFormB => {
                if config.state_file.is_none() {
                    return Err("--state-file is required for --mode background-form-b".to_owned());
                }
                if config.save_path.is_none() {
                    return Err("--save-path is required for --mode background-form-b".to_owned());
                }
            }
            Mode::CanvasB => {
                if config.event_log.is_none() {
                    return Err("--event-log is required for --mode canvas-b".to_owned());
                }
            }
        }
        let _ = CONFIG.set(config);

        let instance = module_instance()?;
        match args.mode {
            Mode::ForegroundA => run_foreground_a(instance, &args),
            Mode::BackgroundFormB => run_background_form_b(instance, &args),
            Mode::CanvasB => run_canvas_b(instance, &args),
        }
    }

    fn config() -> Result<&'static FixtureConfig, String> {
        CONFIG.get().ok_or_else(|| "fixture not initialized".to_owned())
    }

    fn mode() -> Mode {
        CONFIG.get().map_or(Mode::CanvasB, |config| config.mode)
    }

    fn current_pid() -> u32 {
        // SAFETY: GetCurrentProcessId has no preconditions.
        unsafe { GetCurrentProcessId() }
    }

    fn module_instance() -> Result<HINSTANCE, String> {
        // SAFETY: a null module name requests the current process image base, always valid.
        let module =
            unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|error| format!("GetModuleHandleW: {error}"))?;
        Ok(HINSTANCE(module.0))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hwnd_value(hwnd: HWND) -> u64 {
        hwnd.0 as usize as u64
    }

    fn hwnd_from_u64(raw: u64) -> HWND {
        HWND(raw as usize as *mut c_void)
    }

    fn register_window_class(instance: HINSTANCE, background: HBRUSH) -> Result<(), String> {
        // SAFETY: IDC_ARROW is a system resource; no handle ownership is transferred.
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(|error| format!("LoadCursorW: {error}"))?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
            lpfnWndProc: Some(main_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: HICON(null_mut()),
            hCursor: cursor,
            hbrBackground: background,
            lpszMenuName: PCWSTR::null(),
            lpszClassName: WINDOW_CLASS_NAME,
            hIconSm: HICON(null_mut()),
        };
        // SAFETY: `class` is a fully initialized WNDCLASSEXW that outlives this call.
        let atom = unsafe { RegisterClassExW(&raw const class) };
        if atom == 0 {
            return Err(format!("RegisterClassExW failed: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    fn system_background_brush() -> HBRUSH {
        // System color brushes are pseudo handles obtained by adding one to the index.
        HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut c_void)
    }

    /// Shows a hidden top-level window at the bottom of the Z-order without activating it.
    ///
    /// `SetWindowPos(HWND_BOTTOM, SWP_SHOWWINDOW | SWP_NOACTIVATE)` places the background window
    /// behind the active foreground window (so Z-order genuinely has Foreground A above Background
    /// Form B) and avoids `ShowWindow`'s first-call startup-info activation redirect.
    fn show_no_activate(hwnd: HWND) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        // SAFETY: `hwnd` is a live top-level window created by this process; `HWND_BOTTOM` places
        // it at the bottom of the non-topmost Z-order without activating it.
        let _ = unsafe { SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, flags) };
    }

    fn create_top_level(
        instance: HINSTANCE,
        title: &str,
        style: WINDOW_STYLE,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<HWND, String> {
        let title_wide = wide(title);
        let window_name = PCWSTR(title_wide.as_ptr());
        // SAFETY: all pointers reference live null-terminated UTF-16 buffers for the duration
        // of the call; the parent and menu are null for a top-level window.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                WINDOW_CLASS_NAME,
                window_name,
                style,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| format!("CreateWindowExW(top-level): {error}"))?;
        if hwnd.0.is_null() {
            return Err("CreateWindowExW(top-level) returned a null HWND".to_owned());
        }
        Ok(hwnd)
    }

    struct ControlSpec<'a> {
        class: PCWSTR,
        text: &'a str,
        style: WINDOW_STYLE,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: HWND,
        id: usize,
    }

    fn create_control(instance: HINSTANCE, spec: ControlSpec<'_>) -> Result<HWND, String> {
        let text_wide = wide(spec.text);
        let window_name = PCWSTR(text_wide.as_ptr());
        let menu = HMENU(spec.id as *mut c_void);
        // SAFETY: pointers reference live buffers; parent and control-id menu are valid handles.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CLIENTEDGE,
                spec.class,
                window_name,
                spec.style,
                spec.x,
                spec.y,
                spec.width,
                spec.height,
                Some(spec.parent),
                Some(menu),
                Some(instance),
                None,
            )
        }
        .map_err(|error| format!("CreateWindowExW(control {}): {error}", spec.id))?;
        if hwnd.0.is_null() {
            return Err(format!("CreateWindowExW(control {}) returned a null HWND", spec.id));
        }
        Ok(hwnd)
    }

    fn print_ready<T: Serialize>(ready: &T) -> Result<(), String> {
        let line = serde_json::to_string(ready).map_err(|error| error.to_string())?;
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{line}").map_err(|error| error.to_string())?;
        stdout.flush().map_err(|error| error.to_string())
    }

    fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
        let temp = path.with_extension(format!("tmp-{}", current_pid()));
        fs::write(&temp, &bytes).map_err(|error| format!("write {}: {error}", temp.display()))?;
        fs::rename(&temp, path).map_err(|error| format!("rename to {}: {error}", path.display()))
    }

    fn read_window_text(hwnd: HWND) -> String {
        // SAFETY: WM_GETTEXTLENGTH accepts no pointers and returns the text length.
        let length = unsafe { SendMessageW(hwnd, WM_GETTEXTLENGTH, None, None) }.0.max(0) as usize;
        let mut buffer = vec![0u16; length + 1];
        let capacity = buffer.len();
        // SAFETY: the buffer is valid for `capacity` UTF-16 units and gets NUL terminated.
        let copied = unsafe {
            SendMessageW(
                hwnd,
                WM_GETTEXT,
                Some(WPARAM(capacity)),
                Some(LPARAM(buffer.as_mut_ptr() as isize)),
            )
        }
        .0
        .max(0) as usize;
        let copied = copied.min(capacity);
        String::from_utf16_lossy(&buffer[..copied])
    }

    fn get_edit_selection(edit: HWND) -> (u32, u32) {
        let mut start: u32 = 0;
        let mut end: u32 = 0;
        // SAFETY: both pointers reference live u32 locals for the duration of the message.
        let packed = unsafe {
            SendMessageW(
                edit,
                EM_GETSEL,
                Some(WPARAM((&raw mut start) as usize)),
                Some(LPARAM((&raw mut end) as isize)),
            )
        }
        .0 as u32;
        let low = packed & 0xFFFF;
        let high = (packed >> 16) & 0xFFFF;
        let start = if start == 0 { low } else { start };
        let end = if end == 0 { high } else { end };
        (start, end)
    }

    fn install_edit_subclass(edit: HWND) -> Result<(), String> {
        let new_proc: WNDPROC = Some(edit_subclass_proc);
        let raw = new_proc.map_or(0, |proc_fn| proc_fn as usize) as isize;
        // SAFETY: replaces the EDIT window procedure with our extern "system" thunk.
        let previous = unsafe { SetWindowLongPtrW(edit, GWLP_WNDPROC, raw) };
        if previous == 0 {
            return Err(format!(
                "SetWindowLongPtrW(GWLP_WNDPROC) failed: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `previous` is the non-null WNDPROC installed by the system EDIT class.
        let previous_proc: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(previous) };
        *PREV_EDIT_PROC.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = previous_proc;
        Ok(())
    }

    /// # Safety
    /// Called by the OS window procedure dispatcher with a valid HWND belonging to this process.
    unsafe extern "system" fn edit_subclass_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        edit_subclass_dispatch(hwnd, msg, wparam, lparam)
    }

    fn is_above_peer_in_z_order(main_hwnd: HWND, peer_hwnd: HWND) -> bool {
        if peer_hwnd.0.is_null() {
            return true;
        }
        let mut cursor = main_hwnd;
        // Walk down the Z-order (`GW_HWNDNEXT`). Encountering `peer_hwnd` proves `main_hwnd`
        // sits strictly above `peer_hwnd` in the live window stack.
        for _ in 0..4096 {
            // SAFETY: GetWindow only inspects window-manager Z-order links.
            let Ok(next) = (unsafe { GetWindow(cursor, GW_HWNDNEXT) }) else {
                return false;
            };
            if next.0.is_null() {
                return false;
            }
            if next == peer_hwnd {
                return true;
            }
            cursor = next;
        }
        false
    }

    fn append_foreground_timeline(edit_hwnd: HWND, msg_name: &str, mouse_lparam: Option<LPARAM>) -> Result<(), String> {
        let Some(path) = CONFIG.get().and_then(|cfg| cfg.timeline_log.as_ref()) else {
            return Ok(());
        };
        let (client_x, client_y, screen_x, screen_y) = if let Some(lparam) = mouse_lparam {
            let (cx, cy) = lparam_client_point(lparam);
            let mut pt = POINT { x: cx, y: cy };
            // SAFETY: converts the edit client point into physical screen pixels.
            if !(unsafe { ClientToScreen(edit_hwnd, &mut pt) }).as_bool() {
                return Err(format!("ClientToScreen(edit) failed: {}", io::Error::last_os_error()));
            }
            (cx, cy, pt.x, pt.y)
        } else {
            (-1, -1, -1, -1)
        };
        let (sel_start, sel_end) = get_edit_selection(edit_hwnd);
        let main_hwnd = hwnd_from_u64(MAIN_HWND.load(Ordering::SeqCst) as u64);
        let peer_hwnd = hwnd_from_u64(PEER_HWND.load(Ordering::SeqCst) as u64);
        // SAFETY: GetForegroundWindow has no preconditions and only reads active-window state.
        let foreground = unsafe { GetForegroundWindow() };
        // SAFETY: GetTickCount has no preconditions; shares the timeline clock with Form B.
        let tick_ms = unsafe { GetTickCount() };
        let entry = ForegroundATimelineEntry {
            msg: msg_name.to_owned(),
            screen_x,
            screen_y,
            client_x,
            client_y,
            sel_start,
            sel_end,
            foreground_hwnd: hwnd_value(foreground),
            a_above_b: is_above_peer_in_z_order(main_hwnd, peer_hwnd),
            kill_focus_count: KILL_FOCUS_COUNT.load(Ordering::SeqCst),
            tick_ms,
        };
        let line = serde_json::to_string(&entry).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("open {}: {error}", path.display()))?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())
    }

    fn edit_subclass_dispatch(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_KILLFOCUS {
            KILL_FOCUS_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        let previous: WNDPROC = *PREV_EDIT_PROC.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = match previous {
            // SAFETY: `previous` is the original EDIT window procedure captured at subclass time.
            Some(proc_fn) => unsafe { CallWindowProcW(Some(proc_fn), hwnd, msg, wparam, lparam) },
            // SAFETY: fallback default processing for a valid window handle.
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        };
        if mode() == Mode::ForegroundA {
            let timeline_event = match msg {
                WM_LBUTTONDOWN => Some((MSG_LBUTTONDOWN, Some(lparam))),
                WM_MOUSEMOVE if (wparam.0 & MK_LBUTTON_MASK) != 0 => Some((MSG_MOUSEMOVE, Some(lparam))),
                WM_LBUTTONUP => Some((MSG_LBUTTONUP, Some(lparam))),
                WM_KILLFOCUS => Some((MSG_KILLFOCUS, None)),
                _ => None,
            };
            if let Some((name, mouse_lparam)) = timeline_event
                && let Err(error) = append_foreground_timeline(hwnd, name, mouse_lparam)
            {
                eprintln!("foreground-a timeline log failed: {error}");
            }
        }
        result
    }

    /// # Safety
    /// Called by the OS window procedure dispatcher with a valid HWND belonging to this process.
    unsafe extern "system" fn main_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        dispatch(hwnd, msg, wparam, lparam)
    }

    fn dispatch(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_SETFOCUS if mode() == Mode::ForegroundA => {
                let edit = hwnd_from_u64(EDIT_HWND.load(Ordering::SeqCst) as u64);
                if !edit.0.is_null() {
                    // SAFETY: focuses the live EDIT control of this window.
                    let _ = unsafe { SetFocus(Some(edit)) };
                    if !MEASUREMENT_STARTED.load(Ordering::SeqCst) {
                        // SAFETY: selects the contract character range in the live EDIT control.
                        let _ = unsafe {
                            SendMessageW(
                                edit,
                                EM_SETSEL,
                                Some(WPARAM(FOREGROUND_A_INITIAL_SEL.0 as usize)),
                                Some(LPARAM(FOREGROUND_A_INITIAL_SEL.1 as isize)),
                            )
                        };
                    }
                }
                return LRESULT(0);
            }
            WM_ACTIVATE if mode() == Mode::ForegroundA => {
                ACTIVATE_COUNT.fetch_add(1, Ordering::SeqCst);
            }
            WM_APP_DUMP_FOREGROUND_A if mode() == Mode::ForegroundA => {
                if let Err(error) = dump_foreground_a_state() {
                    eprintln!("foreground-a state dump failed: {error}");
                }
                return LRESULT(0);
            }
            WM_APP_SET_PEER_HWND_A if mode() == Mode::ForegroundA => {
                PEER_HWND.store(wparam.0 as isize, Ordering::SeqCst);
                return LRESULT(0);
            }
            WM_COMMAND if mode() == Mode::BackgroundFormB => {
                let id = wparam.0 & 0xFFFF;
                let notification = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if id == BUTTON_CONTROL_ID && notification == BN_CLICKED {
                    if let Err(error) = handle_save_click() {
                        eprintln!("form-b save failed: {error}");
                    }
                    return LRESULT(0);
                }
            }
            WM_APP_REBUILD_EDIT_B if mode() == Mode::BackgroundFormB => {
                if let Err(error) = handle_rebuild_edit() {
                    eprintln!("form-b rebuild failed: {error}");
                }
                return LRESULT(0);
            }
            WM_ERASEBKGND if mode() == Mode::CanvasB => return LRESULT(1),
            WM_PAINT if mode() == Mode::CanvasB => {
                paint_canvas(hwnd);
                return LRESULT(0);
            }
            WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP if mode() == Mode::CanvasB => {
                let name = if msg == WM_LBUTTONDOWN {
                    MSG_LBUTTONDOWN
                } else if msg == WM_LBUTTONUP {
                    MSG_LBUTTONUP
                } else {
                    MSG_MOUSEMOVE
                };
                if let Err(error) = log_canvas_mouse(hwnd, name, lparam) {
                    eprintln!("canvas-b event log failed: {error}");
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                // SAFETY: standard message-loop termination for this UI thread.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }
        // SAFETY: default processing for a valid window handle and message.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn run_message_loop() -> i32 {
        let mut message = MSG::default();
        loop {
            // SAFETY: `message` is a valid writable MSG for the current thread.
            let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
            if result.0 <= 0 {
                break;
            }
            // SAFETY: translates keyboard messages addressed to the current thread.
            let _ = unsafe { TranslateMessage(&raw const message) };
            // SAFETY: dispatches the retrieved message to its window procedure.
            unsafe { DispatchMessageW(&raw const message) };
        }
        0
    }

    fn run_foreground_a(instance: HINSTANCE, args: &Args) -> Result<(), String> {
        register_window_class(instance, system_background_brush())?;
        let hwnd = create_top_level(
            instance,
            &args.title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            args.x,
            args.y,
            args.w,
            args.h,
        )?;
        MAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        let edit_style = WINDOW_STYLE(
            (WS_CHILD | WS_VISIBLE).0
                | ES_MULTILINE as u32
                | ES_AUTOVSCROLL as u32
                | ES_WANTRETURN as u32
                | WS_VSCROLL.0,
        );
        let edit = create_control(
            instance,
            ControlSpec {
                class: w!("EDIT"),
                text: FOREGROUND_A_INITIAL_TEXT,
                style: edit_style,
                x: 12,
                y: 12,
                width: (args.w - 48).max(80),
                height: (args.h - 80).max(60),
                parent: hwnd,
                id: EDIT_CONTROL_ID,
            },
        )?;
        EDIT_HWND.store(edit.0 as isize, Ordering::SeqCst);
        install_edit_subclass(edit)?;

        // SAFETY: standard show sequence for a live top-level window.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNORMAL) };
        // SAFETY: asks the shell to make this window foreground; the harness also verifies it.
        let _ = unsafe { SetForegroundWindow(hwnd) };
        // SAFETY: focuses the live EDIT control; the parent handles WM_SETFOCUS the same way.
        let _ = unsafe { SetFocus(Some(edit)) };
        // SAFETY: selects the contract character range in the live EDIT control.
        let _ = unsafe {
            SendMessageW(
                edit,
                EM_SETSEL,
                Some(WPARAM(FOREGROUND_A_INITIAL_SEL.0 as usize)),
                Some(LPARAM(FOREGROUND_A_INITIAL_SEL.1 as isize)),
            )
        };
        // SAFETY: forces an initial WM_PAINT for a live window.
        let _ = unsafe { UpdateWindow(hwnd) };

        let edit_rect = canvas_client_rect(edit)?;
        let ready = ForegroundAReady {
            hwnd: hwnd_value(hwnd),
            edit_hwnd: hwnd_value(edit),
            pid: current_pid(),
            edit_rect,
        };
        print_ready(&ready)?;
        run_message_loop();
        Ok(())
    }

    fn dump_foreground_a_state() -> Result<(), String> {
        let cfg = config()?;
        let path = cfg
            .state_file
            .as_ref()
            .ok_or_else(|| "missing --state-file".to_owned())?;
        let hwnd = hwnd_from_u64(MAIN_HWND.load(Ordering::SeqCst) as u64);
        let edit = hwnd_from_u64(EDIT_HWND.load(Ordering::SeqCst) as u64);
        let (sel_start, sel_end) = get_edit_selection(edit);
        let text = read_window_text(edit);
        // The measurement has started: from here on a focus change must stay visible in the
        // selection instead of being masked by the pre-measurement restore above.
        MEASUREMENT_STARTED.store(true, Ordering::SeqCst);
        // SAFETY: returns the current foreground window or null; no preconditions.
        let foreground = unsafe { GetForegroundWindow() };
        // SAFETY: GetTickCount has no preconditions.
        let tick_ms = unsafe { GetTickCount() };
        let state = ForegroundAState {
            hwnd: hwnd_value(hwnd),
            edit_hwnd: hwnd_value(edit),
            sel_start,
            sel_end,
            text,
            kill_focus_count: KILL_FOCUS_COUNT.load(Ordering::SeqCst),
            activate_count: ACTIVATE_COUNT.load(Ordering::SeqCst),
            foreground_hwnd: hwnd_value(foreground),
            tick_ms,
        };
        write_json_atomic(path, &state)
    }

    fn run_background_form_b(instance: HINSTANCE, args: &Args) -> Result<(), String> {
        register_window_class(instance, system_background_brush())?;
        // No WS_VISIBLE at creation so the window never activates before `show_no_activate`.
        let hwnd = create_top_level(
            instance,
            &args.title,
            WS_OVERLAPPEDWINDOW,
            args.x,
            args.y,
            args.w,
            args.h,
        )?;
        MAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        let label = create_control(
            instance,
            ControlSpec {
                class: w!("STATIC"),
                text: FORM_LABEL_TITLE,
                style: WINDOW_STYLE((WS_CHILD | WS_VISIBLE).0),
                x: 16,
                y: 16,
                width: 200,
                height: 22,
                parent: hwnd,
                id: 1000,
            },
        )?;
        let _ = label;

        let edit_style = WINDOW_STYLE((WS_CHILD | WS_VISIBLE).0 | ES_AUTOHSCROLL as u32 | WS_BORDER.0);
        let edit = create_control(
            instance,
            ControlSpec {
                class: w!("EDIT"),
                text: FORM_B_INITIAL_TEXT,
                style: edit_style,
                x: 16,
                y: 44,
                width: (args.w - 60).max(120),
                height: 28,
                parent: hwnd,
                id: EDIT_CONTROL_ID,
            },
        )?;
        EDIT_HWND.store(edit.0 as isize, Ordering::SeqCst);

        let button_style = WINDOW_STYLE((WS_CHILD | WS_VISIBLE).0 | BS_PUSHBUTTON as u32);
        let button = create_control(
            instance,
            ControlSpec {
                class: w!("BUTTON"),
                text: SAVE_BUTTON_TITLE,
                style: button_style,
                x: 16,
                y: 88,
                width: 140,
                height: 34,
                parent: hwnd,
                id: BUTTON_CONTROL_ID,
            },
        )?;
        BUTTON_HWND.store(button.0 as isize, Ordering::SeqCst);

        // Shows the window without activating it or stealing the foreground.
        show_no_activate(hwnd);
        // SAFETY: paints the non-activating window once.
        let _ = unsafe { UpdateWindow(hwnd) };

        let ready = FormBReady {
            hwnd: hwnd_value(hwnd),
            edit_hwnd: hwnd_value(edit),
            button_hwnd: hwnd_value(button),
            pid: current_pid(),
        };
        print_ready(&ready)?;
        run_message_loop();
        Ok(())
    }

    fn handle_save_click() -> Result<(), String> {
        let cfg = config()?;
        let path = cfg.save_path.as_ref().ok_or_else(|| "missing --save-path".to_owned())?;
        let edit = hwnd_from_u64(EDIT_HWND.load(Ordering::SeqCst) as u64);
        let text = read_window_text(edit);
        // SAFETY: EM_GETMODIFY takes no pointers and returns the live modification flag.
        let modified = unsafe { SendMessageW(edit, EM_GETMODIFY, None, None) }.0 != 0;
        let save_count = SAVE_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
        // SAFETY: GetTickCount has no preconditions; shares the timeline clock with Foreground A.
        let tick_ms = unsafe { GetTickCount() };
        let save = FormBSaveFile {
            text,
            modified,
            save_count,
            edit_hwnd: hwnd_value(edit),
            tick_ms,
        };
        write_json_atomic(path, &save)
    }

    fn client_rect_of_child(parent: HWND, child: HWND) -> Result<(i32, i32, i32, i32), String> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid writable RECT; both handles are live windows.
        unsafe { GetWindowRect(child, &mut rect) }.map_err(|error| format!("GetWindowRect(EDIT): {error}"))?;
        let mut top_left = POINT {
            x: rect.left,
            y: rect.top,
        };
        let mut bottom_right = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        // SAFETY: converts live screen coordinates into the parent client space.
        if !(unsafe { ScreenToClient(parent, &mut top_left) }).as_bool() {
            return Err(format!(
                "ScreenToClient(top-left) failed: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: converts live screen coordinates into the parent client space.
        if !(unsafe { ScreenToClient(parent, &mut bottom_right) }).as_bool() {
            return Err(format!(
                "ScreenToClient(bottom-right) failed: {}",
                io::Error::last_os_error()
            ));
        }
        Ok((
            top_left.x,
            top_left.y,
            (bottom_right.x - top_left.x).max(10),
            (bottom_right.y - top_left.y).max(10),
        ))
    }

    fn handle_rebuild_edit() -> Result<(), String> {
        let cfg = config()?;
        let path = cfg
            .state_file
            .as_ref()
            .ok_or_else(|| "missing --state-file".to_owned())?;
        let parent = hwnd_from_u64(MAIN_HWND.load(Ordering::SeqCst) as u64);
        let old = hwnd_from_u64(EDIT_HWND.load(Ordering::SeqCst) as u64);
        let preserved_text = read_window_text(old);
        // SAFETY: reads the WS_CHILD style bits of the live EDIT control.
        let style_bits = unsafe { GetWindowLongW(old, GWL_STYLE) } as u32;
        let (x, y, width, height) = client_rect_of_child(parent, old)?;
        let old_raw = hwnd_value(old);
        // SAFETY: destroys the live child EDIT control owned by this thread.
        unsafe { DestroyWindow(old) }.map_err(|error| format!("DestroyWindow(EDIT): {error}"))?;

        let instance = module_instance()?;
        let new_edit = create_control(
            instance,
            ControlSpec {
                class: w!("EDIT"),
                text: &preserved_text,
                style: WINDOW_STYLE(style_bits),
                x,
                y,
                width,
                height,
                parent,
                id: EDIT_CONTROL_ID,
            },
        )?;
        install_edit_subclass(new_edit)?;
        EDIT_HWND.store(new_edit.0 as isize, Ordering::SeqCst);
        OLD_EDIT_HWND.store(old_raw, Ordering::SeqCst);
        let rebuild_count = REBUILD_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
        let state = FormBRebuildState {
            old_edit_hwnd: old_raw,
            new_edit_hwnd: hwnd_value(new_edit),
            rebuild_count,
        };
        write_json_atomic(path, &state)
    }

    fn run_canvas_b(instance: HINSTANCE, args: &Args) -> Result<(), String> {
        register_window_class(instance, HBRUSH(null_mut()))?;
        let hwnd = create_top_level(
            instance,
            &args.title,
            WS_OVERLAPPEDWINDOW,
            args.x,
            args.y,
            args.w,
            args.h,
        )?;
        MAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        // Shows the window without activating it or stealing the foreground.
        show_no_activate(hwnd);
        // SAFETY: forces the first WM_PAINT so the canvas content exists before capture tests.
        let _ = unsafe { UpdateWindow(hwnd) };

        let rect = canvas_client_rect(hwnd)?;
        let ready = CanvasReady {
            hwnd: hwnd_value(hwnd),
            pid: current_pid(),
            rect,
        };
        print_ready(&ready)?;
        run_message_loop();
        Ok(())
    }

    fn canvas_client_rect(hwnd: HWND) -> Result<CanvasRect, String> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a writable RECT and `hwnd` is a live window.
        unsafe { GetClientRect(hwnd, &mut rect) }.map_err(|error| format!("GetClientRect(canvas): {error}"))?;
        let mut origin = POINT { x: 0, y: 0 };
        // SAFETY: maps the client origin to screen physical pixels.
        if !(unsafe { ClientToScreen(hwnd, &mut origin) }).as_bool() {
            return Err(format!("ClientToScreen(canvas) failed: {}", io::Error::last_os_error()));
        }
        Ok(CanvasRect {
            left: origin.x,
            top: origin.y,
            width: (rect.right - rect.left).max(0) as u32,
            height: (rect.bottom - rect.top).max(0) as u32,
        })
    }

    fn lparam_client_point(lparam: LPARAM) -> (i32, i32) {
        let raw = lparam.0;
        let x = (raw & 0xFFFF) as u16 as i16 as i32;
        let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
        (x, y)
    }

    fn log_canvas_mouse(hwnd: HWND, msg_name: &str, lparam: LPARAM) -> Result<(), String> {
        let cfg = config()?;
        let path = cfg.event_log.as_ref().ok_or_else(|| "missing --event-log".to_owned())?;
        let (client_x, client_y) = lparam_client_point(lparam);
        let mut point = POINT {
            x: client_x,
            y: client_y,
        };
        // SAFETY: converts the message's client point into screen physical pixels.
        if !(unsafe { ClientToScreen(hwnd, &mut point) }).as_bool() {
            return Err(format!("ClientToScreen(mouse) failed: {}", io::Error::last_os_error()));
        }
        // SAFETY: GetTickCount has no preconditions.
        let tick_ms = unsafe { GetTickCount() };
        let entry = CanvasEventEntry {
            msg: msg_name.to_owned(),
            screen_x: point.x,
            screen_y: point.y,
            client_x,
            client_y,
            tick_ms,
        };
        let line = serde_json::to_string(&entry).map_err(|error| error.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("open {}: {error}", path.display()))?;
        writeln!(file, "{line}").map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())
    }

    const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
        COLORREF((red as u32) | ((green as u32) << 8) | ((blue as u32) << 16))
    }

    fn fill_solid(hdc: HDC, left: i32, top: i32, width: i32, height: i32, color: COLORREF) {
        let rect = RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        // SAFETY: creates an owned GDI solid brush from a plain color value.
        let brush = unsafe { CreateSolidBrush(color) };
        if brush.0.is_null() {
            return;
        }
        // SAFETY: `rect` and `brush` are valid GDI arguments; the brush is deleted right after.
        unsafe {
            FillRect(hdc, &raw const rect, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
    }

    fn paint_canvas(hwnd: HWND) {
        let mut paint = PAINTSTRUCT::default();
        // SAFETY: standard GDI paint acquisition for the window being painted.
        let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
        if hdc.0.is_null() {
            return;
        }
        let mut rect = RECT::default();
        // SAFETY: writes the current client rectangle into `rect`.
        if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
            // SAFETY: pairs with the successful BeginPaint above.
            let _ = unsafe { EndPaint(hwnd, &paint) };
            return;
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width > 0 && height > 0 {
            // Deep teal background: clearly non-black for capture validation.
            fill_solid(hdc, 0, 0, width, height, rgb(18, 52, 86));
            let palette = [
                rgb(220, 68, 72),
                rgb(244, 180, 62),
                rgb(72, 196, 128),
                rgb(64, 132, 224),
                rgb(236, 236, 240),
                rgb(168, 92, 232),
            ];
            let columns = 3;
            let rows = 2;
            let gap = 8;
            let cell_w = ((width - gap * (columns + 1)) / columns).max(1);
            let cell_h = ((height - gap * (rows + 1)) / rows).max(1);
            let mut index = 0usize;
            for row in 0..rows {
                for column in 0..columns {
                    let color = palette
                        .get(index % palette.len())
                        .copied()
                        .unwrap_or(rgb(236, 236, 240));
                    let left = gap + column * (cell_w + gap);
                    let top = gap + row * (cell_h + gap);
                    fill_solid(hdc, left, top, cell_w, cell_h, color);
                    index += 1;
                }
            }
            // A bright diagonal-ish stripe band across the middle for visual verification.
            fill_solid(
                hdc,
                gap,
                (height / 2 - 4).max(0),
                (width - gap * 2).max(1),
                8,
                rgb(255, 255, 255),
            );
        }
        // SAFETY: pairs with the successful BeginPaint above.
        let _ = unsafe { EndPaint(hwnd, &paint) };
    }
}
