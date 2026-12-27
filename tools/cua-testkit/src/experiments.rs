//! The four WU-1.1 real-host discriminant experiments.
//!
//! Every experiment drives real separate `cua-win32-fixture` receiver processes through the
//! production `deskdive` / `cua-a11y` paths and reads outcomes back from state files, JSONL
//! receiver logs, capture frames, and Win32 state — never from the acting code's own return
//! values alone. Sanitized reports contain fixture geometry, wire payloads, and assertion
//! outcomes only: no user home paths, credentials, or clipboard contents.
//!
//! Experiments are serialized by the caller (`cua-wu11-harness` runs them one at a time on an
//! interactive Windows desktop).

use std::{
    ffi::c_void,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use crate::protocol::{
    CanvasEventEntry, CanvasReady, EXP2_APPROVAL_TOKEN, FOREGROUND_A_INITIAL_SEL, FOREGROUND_A_INITIAL_TEXT,
    FORM_B_INITIAL_TEXT, FORM_B_SAVE_PAYLOAD, ForegroundAReady, ForegroundAState, ForegroundATimelineEntry, FormBReady,
    FormBRebuildState, FormBSaveFile, MSG_KILLFOCUS, MSG_LBUTTONDOWN, MSG_LBUTTONUP, MSG_MOUSEMOVE, SAVE_BUTTON_TITLE,
    WM_APP_DUMP_FOREGROUND_A, WM_APP_REBUILD_EDIT_B, WM_APP_SET_PEER_HWND_A,
};
use cua_a11y::resolve::{RefLanding, ResolveError, enforce_approval_continuity, resolve_saved_ref_landing};
use cua_contract::{MouseButton, OperationMode};
use deskdive::desktop::win32::actions::delivery_chain::{
    ActionError, ActionErrorCode, ActionStep, Deadline, InteractionPolicy,
};
use deskdive::desktop::win32::actions::value_write::EDIT_REPLACE_LABEL;
use deskdive::desktop::win32::actions::window_click::{
    FOREGROUND_CLICK_LABEL, INVOKE_LABEL, LEGACY_LABEL, NATIVE_BUTTON_CLICK_LABEL, deliver_window_click,
};
use deskdive::desktop::win32::actions::{AuthorizedTarget, TargetLanding, UiaTarget};
use deskdive::desktop::win32::capture::capture_window_with_extensions;
use deskdive::desktop::{CaptureRequest, DesktopBackend, DesktopError, NormPoint, Primitive, Win32Desktop};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
    HWND_NOTOPMOST, HWND_TOPMOST, SMTO_ABORTIFHUNG, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindow,
};

use crate::bridge::{
    A11yCaptureExtensions, ProviderBridge, automation_id_of, class_name_of, find_button_named, find_edit,
};
use crate::e2e::{AssertionRecord, ExperimentReport, ExperimentReportBuilder};
use crate::log_parse::{DragStopCriteria, analyze_click, analyze_drag_stop, parse_canvas_events};
use cua_a11y::{A11yError, ElementData};

/// How long one experiment waits for a fixture's ready line.
const FIXTURE_READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Runs the selected experiments in order and returns one report per experiment number.
pub async fn run_selected(selected: &[u8], evidence_dir: &Path) -> Vec<(u8, ExperimentReport)> {
    // SAFETY: process-wide DPI awareness; every coordinate read below is in physical pixels
    // (fixture client rectangles, cursor position, screen points).
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let root = std::path::absolute(evidence_dir).unwrap_or_else(|_| evidence_dir.to_path_buf());
    let mut reports = Vec::with_capacity(selected.len());
    for experiment in selected {
        let report = match experiment {
            1 => run_exp1(&root).await,
            2 => run_exp2(&root).await,
            3 => run_exp3(&root).await,
            4 => run_exp4(&root).await,
            other => {
                let mut builder = ExperimentReportBuilder::new(format!("wu11-exp{other}-unsupported"));
                builder.gap_reason(format!("experiment {other} is not defined in WU-1.1"));
                builder.finish()
            }
        };
        reports.push((*experiment, report));
        // Let the OS finish destroying the previous experiment's fixture windows.
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    reports
}

// ---------------------------------------------------------------------------
// Fixture process management
// ---------------------------------------------------------------------------

struct FixtureChild {
    label: String,
    child: Child,
    ready_line: String,
}

impl FixtureChild {
    fn spawn(label: &str, args: &[&str]) -> Result<Self, String> {
        let binary = fixture_binary()?;
        let mut child = Command::new(&binary)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| format!("{label}: spawn {} failed: {error}", binary.display()))?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{label}: fixture stdout pipe unavailable"));
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let first = reader.read_line(&mut line).map(|_| line);
            let _ = sender.send(first);
            // Drain whatever else the fixture prints so it can never block on a full pipe.
            let mut sink = String::new();
            loop {
                sink.clear();
                match reader.read_line(&mut sink) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
        let ready_line = match receiver.recv_timeout(FIXTURE_READY_TIMEOUT) {
            Ok(Ok(line)) => line.trim_end_matches(['\r', '\n']).to_owned(),
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{label}: reading ready line failed: {error}"));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{label}: fixture did not print a ready line within {FIXTURE_READY_TIMEOUT:?}"
                ));
            }
        };
        if ready_line.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{label}: fixture exited before printing a ready line"));
        }
        Ok(Self {
            label: label.to_owned(),
            child,
            ready_line,
        })
    }

    fn ready<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_str(&self.ready_line)
            .map_err(|error| format!("{}: invalid ready line {:?}: {error}", self.label, self.ready_line))
    }
}

impl Drop for FixtureChild {
    fn drop(&mut self) {
        // Best-effort teardown: a failed experiment never leaves a fixture window behind.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture_binary() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("CUA_WU11_FIXTURE_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "CUA_WU11_FIXTURE_BIN points at a missing file: {}",
            path.display()
        ));
    }
    let file_name = "cua-win32-fixture.exe";
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(file_name));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("debug").join(file_name));
            candidates.push(parent.join("release").join(file_name));
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for profile in ["debug", "release"] {
        candidates.push(manifest.join("target").join(profile).join(file_name));
        candidates.push(
            manifest
                .join("..")
                .join("..")
                .join("target")
                .join(profile)
                .join(file_name),
        );
    }
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    let searched = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "cua-win32-fixture binary not found; build it with `cargo build --bins` in tools/cua-testkit or set CUA_WU11_FIXTURE_BIN (searched: {searched})"
    ))
}

// ---------------------------------------------------------------------------
// Win32 host helpers
// ---------------------------------------------------------------------------

fn hwnd_from_raw(raw: u64) -> HWND {
    HWND(raw as usize as *mut c_void)
}

fn hwnd_to_raw(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

fn foreground_window() -> u64 {
    // SAFETY: GetForegroundWindow takes no arguments and only reads window-manager state.
    hwnd_to_raw(unsafe { GetForegroundWindow() })
}

fn cursor_position() -> Result<(i32, i32), String> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` is a valid writable POINT for the duration of the call.
    unsafe { GetCursorPos(&raw mut point) }.map_err(|error| format!("GetCursorPos failed: {error}"))?;
    Ok((point.x, point.y))
}

fn clipboard_sequence() -> u32 {
    // SAFETY: GetClipboardSequenceNumber takes no arguments and reads a global counter only.
    unsafe { GetClipboardSequenceNumber() }
}

fn left_button_is_down() -> bool {
    // SAFETY: GetAsyncKeyState takes a virtual-key code by value.
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    (state as u16 & 0x8000) != 0
}

fn send_message(hwnd_raw: u64, msg: u32, wparam: usize, lparam: isize, timeout_ms: u32) -> Result<usize, String> {
    let mut result: usize = 0;
    // SAFETY: synchronous send to a window handle owned by a live fixture process, bounded by
    // `timeout_ms`, with a valid out pointer for the message result.
    let answered = unsafe {
        SendMessageTimeoutW(
            hwnd_from_raw(hwnd_raw),
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result),
        )
    };
    if answered.0 == 0 {
        return Err(format!(
            "SendMessageTimeoutW(msg={msg:#x}) to window {hwnd_raw:#x} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(result)
}

fn wait_for_foreground(target: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if foreground_window() == target {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Brings `target` to the foreground with the least invasive route that works: attach to the
/// current foreground thread's input queue, request foreground, then a brief topmost flip.
fn force_foreground(target: u64) -> bool {
    if foreground_window() == target {
        return true;
    }
    let target_window = hwnd_from_raw(target);
    let mut target_pid: u32 = 0;
    // SAFETY: `target_pid` is a valid out-pointer for the duration of the call.
    let _ = unsafe { GetWindowThreadProcessId(target_window, Some(&mut target_pid)) };
    if target_pid != 0 {
        // SAFETY: grants only the target fixture process permission to become foreground,
        // never `ASFW_ANY` (which would unlock background windows to steal foreground).
        let _ = unsafe { AllowSetForegroundWindow(target_pid) };
    }
    // SAFETY: shows the live top-level window without changing its size or position.
    let _ = unsafe { ShowWindow(target_window, SW_SHOW) };
    // SAFETY: brings the live top-level window to the top of the z-order.
    let _ = unsafe { BringWindowToTop(target_window) };

    // SAFETY: reads the current foreground window handle.
    let foreground = unsafe { GetForegroundWindow() };
    // SAFETY: passes a null pid pointer; the function only reads thread ownership.
    let foreground_thread = unsafe { GetWindowThreadProcessId(foreground, None) };
    // SAFETY: returns the calling thread id.
    let current_thread = unsafe { GetCurrentThreadId() };
    // SAFETY: attaches the calling thread's input queue to the foreground thread so
    // SetForegroundWindow is permitted for this thread.
    let attached = foreground_thread != 0
        && foreground_thread != current_thread
        && unsafe { AttachThreadInput(current_thread, foreground_thread, true) }.as_bool();
    // SAFETY: requests the foreground window change for a live top-level window.
    let _ = unsafe { SetForegroundWindow(target_window) };
    // SAFETY: focuses the target window while input queues are attached.
    let _ = unsafe { SetFocus(Some(target_window)) };
    if attached {
        // SAFETY: detaches the input queues attached above.
        let _ = unsafe { AttachThreadInput(current_thread, foreground_thread, false) };
    }
    if wait_for_foreground(target, Duration::from_millis(1200)) {
        return true;
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
    // SAFETY: raises the live window briefly so a foreground request is permitted.
    let _ = unsafe { SetWindowPos(target_window, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
    // SAFETY: immediately removes the topmost bit again, leaving only the z-order raise.
    let _ = unsafe { SetWindowPos(target_window, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags) };
    // SAFETY: requests the foreground window change for a live top-level window.
    let _ = unsafe { SetForegroundWindow(target_window) };
    wait_for_foreground(target, Duration::from_millis(1200))
}

fn reset_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove stale {} failed: {error}", path.display())),
    }
}

fn wait_json<T: DeserializeOwned>(path: &Path, timeout: Duration) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let last_error = match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<T>(&bytes) {
                Ok(value) => return Ok(value),
                Err(error) => format!("{} is not valid JSON yet: {error}", path.display()),
            },
            Err(error) => format!("{} is not readable yet: {error}", path.display()),
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {timeout:?} waiting for delivery: {last_error}"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_canvas_events(path: &Path) -> Result<Vec<CanvasEventEntry>, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse_canvas_events(&text).map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("read {} failed: {error}", path.display())),
    }
}

fn read_foreground_timeline(path: &Path) -> Result<Vec<ForegroundATimelineEntry>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("read {} failed: {error}", path.display())),
    };
    let mut entries = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: ForegroundATimelineEntry =
            serde_json::from_str(trimmed).map_err(|error| format!("{}:{}: {error}", path.display(), idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

fn tick_ms_now() -> u32 {
    // SAFETY: GetTickCount has no preconditions; matches fixture GetTickCount timeline.
    unsafe { GetTickCount() }
}

/// Returns `true` when `later` is at or after `earlier` on the wrapping 32-bit `GetTickCount` clock.
fn tick_ge(later: u32, earlier: u32) -> bool {
    later.wrapping_sub(earlier) < 0x8000_0000
}

struct LeftButtonGuard<'a> {
    desktop: &'a Win32Desktop,
    pressed: bool,
}

impl<'a> LeftButtonGuard<'a> {
    fn new(desktop: &'a Win32Desktop) -> Self {
        Self {
            desktop,
            pressed: false,
        }
    }

    fn mark_pressed(&mut self) {
        self.pressed = true;
    }

    fn mark_released(&mut self) {
        self.pressed = false;
    }
}

impl Drop for LeftButtonGuard<'_> {
    fn drop(&mut self) {
        if self.pressed {
            let _ = self.desktop.release_button_in_place(MouseButton::Left);
        }
    }
}

fn dump_foreground_a(hwnd_raw: u64, state_path: &Path) -> Result<ForegroundAState, String> {
    reset_file(state_path)?;
    send_message(hwnd_raw, WM_APP_DUMP_FOREGROUND_A, 0, 0, 3000)?;
    wait_json(state_path, Duration::from_millis(1500))
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("create {} failed: {error}", path.display()))
}

fn open_provider(builder: &mut ExperimentReportBuilder) -> Result<ProviderBridge, String> {
    match ProviderBridge::new() {
        Ok(bridge) => Ok(bridge),
        Err(error) => {
            builder.gap_reason(format!("UI Automation host unavailable: {error}"));
            Err(error)
        }
    }
}

fn step_labels(steps: &[ActionStep]) -> Vec<String> {
    steps.iter().map(|step| step.label().to_owned()).collect()
}

fn steps_json(steps: &[ActionStep]) -> Value {
    Value::Array(
        steps
            .iter()
            .map(|step| {
                json!({
                    "label": step.label(),
                    "mechanism": step.mechanism(),
                    "outcome": step.outcome(),
                })
            })
            .collect(),
    )
}

fn action_error_json(error: &ActionError) -> Value {
    serde_json::to_value(error).unwrap_or_else(|_| json!({ "message": error.message }))
}

fn resolve_error_json(error: &ResolveError) -> Value {
    let variant = match error {
        ResolveError::StaleRef(_) => "stale_ref",
        ResolveError::AmbiguousTarget { .. } => "ambiguous_target",
        ResolveError::UnprovenCapture(_) => "unproven_capture",
        ResolveError::ApprovalInvalidatedOnReplacement { .. } => "approval_invalidated_on_replacement",
        ResolveError::Backend(_) => "backend",
    };
    json!({ "variant": variant, "message": error.to_string() })
}

fn element_summary(element: &ElementData) -> Value {
    json!({
        "handle": element.handle,
        "role": element.role,
        "name": element.name,
        "value": element.value,
        "class_name": class_name_of(element),
        "automation_id": automation_id_of(element),
        "pid": element.pid,
        "bounds": element.bounds,
    })
}

fn snapshot_summary(controls: &[ElementData]) -> Value {
    Value::Array(controls.iter().map(element_summary).collect())
}

fn action_error_from_a11y(error: A11yError, context: &str) -> String {
    format!("{context}: {error}")
}

// ---------------------------------------------------------------------------
// Experiment 1: background directed save + foreground window intact + WinIO capture
// ---------------------------------------------------------------------------

async fn run_exp1(root: &Path) -> ExperimentReport {
    let mut builder = ExperimentReportBuilder::new("wu11-exp1-background-directed-save-foreground-intact");
    match exp1_body(&mut builder, root).await {
        Ok(readback) => {
            builder.readback(readback);
        }
        Err(error) => {
            builder.readback(json!({ "error": error }));
            builder.assertion(AssertionRecord::new("experiment_completed", false).detail(error));
        }
    }
    builder.finish()
}

async fn exp1_body(builder: &mut ExperimentReportBuilder, root: &Path) -> Result<Value, String> {
    let dir = root.join("exp1");
    ensure_dir(&dir)?;
    let state_path = dir.join("foreground_a_state.json");
    let timeline_path = dir.join("foreground_a_timeline.jsonl");
    let save_path = dir.join("form_b_save.json");
    let capture_path = dir.join("winio_form_b_capture.png");
    reset_file(&state_path)?;
    reset_file(&timeline_path)?;
    reset_file(&save_path)?;
    reset_file(&capture_path)?;

    builder.inputs(json!({
        "experiment": "background directed save concurrent with real foreground drag-selection (down -> moves -> up) and same-timeline readback",
        "operation_mode": "background_strict",
        "foreground_a": {
            "initial_text": FOREGROUND_A_INITIAL_TEXT,
            "initial_selection": [FOREGROUND_A_INITIAL_SEL.0, FOREGROUND_A_INITIAL_SEL.1],
            "dynamic_drag": "real Win32 SendInput left-button drag across line 1 spanning background write+click+save",
        },
        "form_b": {
            "initial_text": FORM_B_INITIAL_TEXT,
            "save_button": SAVE_BUTTON_TITLE,
            "payload": FORM_B_SAVE_PAYLOAD,
        },
        "capture": "deskdive capture_window_with_extensions + cua-a11y WgcDxgiCaptureHost",
    }));

    let desktop = match Win32Desktop::new() {
        Ok(desktop) => desktop,
        Err(DesktopError::Unavailable(reason)) => {
            builder.gap_reason(format!("Win32 desktop unavailable: {reason}"));
            return Err(format!("Win32 desktop unavailable: {reason}"));
        }
        Err(error) => return Err(format!("Win32Desktop::new failed: {error}")),
    };
    let observation = match desktop.observe(CaptureRequest::default()).await {
        Ok(observation) => observation,
        Err(DesktopError::Unavailable(reason)) => {
            builder.gap_reason(format!("desktop observation unavailable: {reason}"));
            return Err(format!("desktop.observe unavailable: {reason}"));
        }
        Err(error) => return Err(format!("desktop.observe failed: {error}")),
    };
    let bounds = observation.bounds;
    let observation_id = observation.observation_id;

    let primary_monitor = observation
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| observation.monitors.first())
        .cloned();
    let alt_monitor = primary_monitor.as_ref().and_then(|primary| {
        observation
            .monitors
            .iter()
            .find(|m| {
                m.id != primary.id
                    && (m.bounds.x < 0 || m.bounds.y < 0)
                    && (m.scale_factor - primary.scale_factor).abs() > 1e-3
            })
            .or_else(|| {
                observation
                    .monitors
                    .iter()
                    .find(|m| m.id != primary.id && (m.bounds.x < 0 || m.bounds.y < 0))
            })
            .or_else(|| {
                observation
                    .monitors
                    .iter()
                    .find(|m| m.id != primary.id && (m.scale_factor - primary.scale_factor).abs() > 1e-3)
            })
            .cloned()
    });
    let (form_b_x, form_b_y, form_b_w, form_b_h) = match &alt_monitor {
        Some(alt) => (alt.bounds.x + 80, alt.bounds.y + 80, 480, 210),
        None => (280, 170, 450, 190),
    };
    let placed_on_negative_origin = form_b_x < 0 || form_b_y < 0;
    let placed_on_mixed_dpi = match (&primary_monitor, &alt_monitor) {
        (Some(p), Some(a)) => (p.scale_factor - a.scale_factor).abs() > 1e-3,
        _ => false,
    };

    let has_negative_origin = observation
        .monitors
        .iter()
        .any(|monitor| monitor.bounds.x < 0 || monitor.bounds.y < 0);
    let distinct_scales: Vec<f64> = {
        let mut scales: Vec<f64> = observation.monitors.iter().map(|m| m.scale_factor).collect();
        scales.sort_by(|a, b| a.total_cmp(b));
        scales.dedup_by(|a, b| (*a - *b).abs() < 1e-3);
        scales
    };
    let has_mixed_dpi = distinct_scales.len() > 1;
    let topology_disclosure = json!({
        "monitor_count": observation.monitors.len(),
        "monitors": observation.monitors,
        "has_negative_origin_monitor": has_negative_origin,
        "has_mixed_dpi_monitors": has_mixed_dpi,
        "foreground_a_monitor": primary_monitor.as_ref().map(|m| json!({ "id": m.id, "scale_factor": m.scale_factor, "bounds": m.bounds })),
        "form_b_monitor": alt_monitor.as_ref().or(primary_monitor.as_ref()).map(|m| json!({ "id": m.id, "scale_factor": m.scale_factor, "bounds": m.bounds })),
        "form_b_spawn_rect": [form_b_x, form_b_y, form_b_w, form_b_h],
        "placed_on_negative_origin": placed_on_negative_origin,
        "placed_on_mixed_dpi": placed_on_mixed_dpi,
        "mixed_dpi_and_negative_origin_dual_window_live_test": if placed_on_negative_origin && placed_on_mixed_dpi {
            "pass_exercised_live"
        } else {
            "gap"
        },
        "gap_note": if placed_on_negative_origin && placed_on_mixed_dpi {
            Value::Null
        } else {
            json!(format!(
                "Host physical display topology has {} monitor(s), distinct scale_factors={distinct_scales:?}, has_negative_origin={has_negative_origin}, has_mixed_dpi={has_mixed_dpi}; dual-window cross-negative-origin/mixed-DPI live placement is honestly reported as Gap on this host.",
                observation.monitors.len()
            ))
        },
    });

    let state_arg = state_path.to_string_lossy().into_owned();
    let timeline_arg = timeline_path.to_string_lossy().into_owned();
    let save_arg = save_path.to_string_lossy().into_owned();
    let a = FixtureChild::spawn(
        "foreground-a",
        &[
            "--mode",
            "foreground-a",
            "--title",
            "WU11 Foreground A",
            "--x",
            "40",
            "--y",
            "40",
            "--w",
            "560",
            "--h",
            "380",
            "--state-file",
            state_arg.as_str(),
            "--timeline-log",
            timeline_arg.as_str(),
        ],
    )?;
    let a_ready: ForegroundAReady = a.ready()?;

    let engaged = force_foreground(a_ready.hwnd);
    builder.assertion(
        AssertionRecord::new("foreground_a_engaged", engaged)
            .expected(json!(true))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_window()) })),
    );
    if !engaged {
        return Err("could not engage Foreground A as the foreground window".to_owned());
    }
    let a_before = dump_foreground_a(a_ready.hwnd, &state_path)?;
    builder.artifact("exp1/foreground_a_state.json");
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_initial_selection",
            a_before.sel_start == FOREGROUND_A_INITIAL_SEL.0 && a_before.sel_end == FOREGROUND_A_INITIAL_SEL.1,
        )
        .expected(json!([FOREGROUND_A_INITIAL_SEL.0, FOREGROUND_A_INITIAL_SEL.1]))
        .observed(json!([a_before.sel_start, a_before.sel_end])),
    );
    builder.assertion(
        AssertionRecord::new("foreground_a_initial_text", a_before.text == FOREGROUND_A_INITIAL_TEXT)
            .expected(json!(FOREGROUND_A_INITIAL_TEXT))
            .observed(json!(a_before.text)),
    );

    let form_b_x_arg = form_b_x.to_string();
    let form_b_y_arg = form_b_y.to_string();
    let form_b_w_arg = form_b_w.to_string();
    let form_b_h_arg = form_b_h.to_string();
    let b = FixtureChild::spawn(
        "background-form-b",
        &[
            "--mode",
            "background-form-b",
            "--title",
            "WU11 Background Form B",
            "--x",
            form_b_x_arg.as_str(),
            "--y",
            form_b_y_arg.as_str(),
            "--w",
            form_b_w_arg.as_str(),
            "--h",
            form_b_h_arg.as_str(),
            "--state-file",
            state_arg.as_str(),
            "--save-path",
            save_arg.as_str(),
        ],
    )?;
    let b_ready: FormBReady = b.ready()?;
    send_message(a_ready.hwnd, WM_APP_SET_PEER_HWND_A, b_ready.hwnd as usize, 0, 3000)?;

    // Give the window manager time to either activate Form B (it must not) or settle.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let foreground_before = foreground_window();
    let clipboard_before = clipboard_sequence();
    builder.assertion(
        AssertionRecord::new("form_b_launch_kept_foreground_a", foreground_before == a_ready.hwnd)
            .expected(json!(format!("{:#x}", a_ready.hwnd)))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_before) })),
    );

    let bridge = open_provider(builder)?;
    let provider = bridge.provider();
    let auto_set_focus = provider
        .auto_set_focus()
        .map_err(|error| action_error_from_a11y(error, "auto_set_focus"))?;
    let connection_timeout = provider
        .connection_timeout_ms()
        .map_err(|error| action_error_from_a11y(error, "connection_timeout_ms"))?;
    let transaction_timeout = provider
        .transaction_timeout_ms()
        .map_err(|error| action_error_from_a11y(error, "transaction_timeout_ms"))?;
    builder.assertion(
        AssertionRecord::new("provider_auto_set_focus_off", !auto_set_focus)
            .expected(json!(false))
            .observed(json!(auto_set_focus)),
    );
    builder.assertion(
        AssertionRecord::new(
            "provider_connection_timeout_2000ms",
            connection_timeout == cua_a11y::xa11y_windows::UIA_CONNECTION_TIMEOUT_MS,
        )
        .expected(json!(cua_a11y::xa11y_windows::UIA_CONNECTION_TIMEOUT_MS))
        .observed(json!(connection_timeout)),
    );
    builder.assertion(
        AssertionRecord::new(
            "provider_transaction_timeout_2000ms",
            transaction_timeout == cua_a11y::xa11y_windows::UIA_DEFAULT_TRANSACTION_TIMEOUT_MS,
        )
        .expected(json!(cua_a11y::xa11y_windows::UIA_DEFAULT_TRANSACTION_TIMEOUT_MS))
        .observed(json!(transaction_timeout)),
    );

    let controls = bridge.snapshot_window(b_ready.hwnd as isize)?;
    let edit = find_edit(&controls).cloned().ok_or_else(|| {
        format!(
            "no edit control in Form B snapshot ({} elements: {})",
            controls.len(),
            snapshot_summary(&controls)
        )
    })?;
    let button = find_button_named(&controls, SAVE_BUTTON_TITLE)
        .cloned()
        .ok_or_else(|| {
            format!(
                "no '{SAVE_BUTTON_TITLE}' button in Form B snapshot ({} elements: {})",
                controls.len(),
                snapshot_summary(&controls)
            )
        })?;
    builder.assertion(
        AssertionRecord::new("form_b_controls_discovered", true)
            .expected(json!(["edit", "button"]))
            .observed(json!({
                "edit": element_summary(&edit),
                "button": element_summary(&button),
            })),
    );

    let edit_target = AuthorizedTarget::authorize(
        UiaTarget {
            window_hwnd: b_ready.hwnd as isize,
            pid: b_ready.pid,
            handle: edit.handle,
        },
        TargetLanding::Original,
        None,
    )
    .map_err(|error| format!("authorize Form B edit failed: {error}"))?;
    let button_target = AuthorizedTarget::authorize(
        UiaTarget {
            window_hwnd: b_ready.hwnd as isize,
            pid: b_ready.pid,
            handle: button.handle,
        },
        TargetLanding::Original,
        None,
    )
    .map_err(|error| format!("authorize Form B button failed: {error}"))?;
    let button_point = button.bounds.map_or((0, 0), |rect| {
        (rect.x + rect.width as i32 / 2, rect.y + rect.height as i32 / 2)
    });
    let foreground_after_snapshot = foreground_window();

    // Begin real dynamic foreground drag-selection inside Foreground A's EDIT control:
    //   WM_LBUTTONDOWN -> 5 drag moves -> [mid-drag background Form B write + Save click] -> 9 drag moves -> WM_LBUTTONUP.
    let drag_y = a_ready.edit_rect.top + 8;
    let drag_start_x = a_ready.edit_rect.left + 8;
    let drag_span = ((a_ready.edit_rect.width as i32 * 55) / 100).clamp(160, 280);
    let drag_end_x = drag_start_x + drag_span;
    let total_steps: i32 = 14;
    let mid_split_step: i32 = 5;

    let start_norm = NormPoint::from_pixel(bounds, drag_start_x, drag_y)
        .map_err(|error| format!("NormPoint::from_pixel(drag_start) failed: {error}"))?;
    desktop
        .apply(
            observation_id,
            Primitive::Move { point: start_norm },
            CancellationToken::new(),
        )
        .await
        .map_err(|error| format!("pre-position cursor on Foreground A edit failed: {error}"))?;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let mut drag_guard = LeftButtonGuard::new(&desktop);
    desktop
        .apply(
            observation_id,
            Primitive::Press {
                button: MouseButton::Left,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(|error| format!("Foreground A drag press failed: {error}"))?;
    drag_guard.mark_pressed();
    tokio::time::sleep(Duration::from_millis(30)).await;

    for step in 1..=mid_split_step {
        let x = drag_start_x + (drag_span * step) / total_steps;
        let pt = NormPoint::from_pixel(bounds, x, drag_y)
            .map_err(|error| format!("NormPoint::from_pixel(step {step}) failed: {error}"))?;
        desktop
            .apply(observation_id, Primitive::Move { point: pt }, CancellationToken::new())
            .await
            .map_err(|error| format!("Foreground A drag move step {step} failed: {error}"))?;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // While left button is physically held down and Foreground A's EDIT holds mouse capture,
    // deliver Background Form B value write and Save click through the production Win32Desktop entrypoints.
    let cursor_before_bg = cursor_position()?;
    let left_down_before_bg = left_button_is_down();
    let bg_write_start_tick_ms = tick_ms_now();
    let policy = InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict);
    let write_result = desktop.deliver_directed_value(
        &bridge,
        &edit_target,
        FORM_B_SAVE_PAYLOAD,
        policy,
        Deadline::after(Duration::from_secs(5)),
    );
    let foreground_after_write = foreground_window();

    let click_result = desktop.deliver_directed_click(
        &bridge,
        &button_target,
        button_point,
        MouseButton::Left,
        policy,
        Deadline::after(Duration::from_secs(5)),
    );
    let foreground_after_click = foreground_window();

    let save = if click_result.is_ok() {
        match wait_json::<FormBSaveFile>(&save_path, Duration::from_secs(3)) {
            Ok(save) => Some(save),
            Err(error) => {
                builder.assertion(AssertionRecord::new("form_b_save_file_written", false).detail(error));
                None
            }
        }
    } else {
        None
    };
    let bg_click_end_tick_ms = tick_ms_now();
    let cursor_after_bg = cursor_position()?;
    let left_down_after_bg = left_button_is_down();

    // Continue the live drag-selection across the second half of line 1 and release.
    for step in (mid_split_step + 1)..=total_steps {
        let x = drag_start_x + (drag_span * step) / total_steps;
        let pt = NormPoint::from_pixel(bounds, x, drag_y)
            .map_err(|error| format!("NormPoint::from_pixel(step {step}) failed: {error}"))?;
        desktop
            .apply(observation_id, Primitive::Move { point: pt }, CancellationToken::new())
            .await
            .map_err(|error| format!("Foreground A drag move step {step} failed: {error}"))?;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    desktop
        .apply(
            observation_id,
            Primitive::Release {
                button: MouseButton::Left,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(|error| format!("Foreground A drag release failed: {error}"))?;
    drag_guard.mark_released();

    tokio::time::sleep(Duration::from_millis(120)).await;
    let foreground_after = foreground_window();
    let clipboard_after = clipboard_sequence();
    let a_after = dump_foreground_a(a_ready.hwnd, &state_path)?;
    let timeline = read_foreground_timeline(&timeline_path)?;
    if timeline_path.exists() {
        builder.artifact("exp1/foreground_a_timeline.jsonl");
    }

    let (write_steps, write_error) = match &write_result {
        Ok(steps) => (Some(steps.clone()), None),
        Err(error) => (None, Some(action_error_json(error))),
    };
    let write_labels = write_steps.as_deref().map(step_labels).unwrap_or_default();
    builder.assertion(
        AssertionRecord::new("background_value_write_delivered", write_result.is_ok())
            .expected(json!("ok"))
            .observed(json!({ "steps": write_labels, "error": write_error })),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_value_write_used_native_edit_replace",
            write_labels.first().map(String::as_str) == Some(EDIT_REPLACE_LABEL),
        )
        .expected(json!(EDIT_REPLACE_LABEL))
        .observed(json!(write_labels)),
    );

    let (click_steps, click_error) = match &click_result {
        Ok(steps) => (Some(steps.clone()), None),
        Err(error) => (None, Some(action_error_json(error))),
    };
    let click_labels = click_steps.as_deref().map(step_labels).unwrap_or_default();
    builder.assertion(
        AssertionRecord::new("background_button_click_delivered", click_result.is_ok())
            .expected(json!("ok"))
            .observed(
                json!({ "point": [button_point.0, button_point.1], "steps": click_labels, "error": click_error }),
            ),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_button_click_used_semantic_pattern",
            click_steps.as_deref().is_some_and(|steps| {
                steps.iter().any(|step| {
                    step.label() == NATIVE_BUTTON_CLICK_LABEL
                        || step.label() == INVOKE_LABEL
                        || step.label() == LEGACY_LABEL
                })
            }),
        )
        .expected(json!([NATIVE_BUTTON_CLICK_LABEL, INVOKE_LABEL, LEGACY_LABEL]))
        .observed(json!(click_labels)),
    );

    if let Some(save) = &save {
        builder.artifact("exp1/form_b_save.json");
        builder.assertion(
            AssertionRecord::new(
                "form_b_save_file_written",
                save.text == FORM_B_SAVE_PAYLOAD
                    && save.modified
                    && save.save_count == 1
                    && save.edit_hwnd == b_ready.edit_hwnd,
            )
            .expected(json!({
                "text": FORM_B_SAVE_PAYLOAD,
                "modified": true,
                "save_count": 1,
                "edit_hwnd": format!("{:#x}", b_ready.edit_hwnd),
            }))
            .observed(json!(save)),
        );
        builder.assertion(
            AssertionRecord::new("form_b_saved_payload_readback", save.text == FORM_B_SAVE_PAYLOAD)
                .expected(json!(FORM_B_SAVE_PAYLOAD))
                .observed(json!({ "text": save.text })),
        );
    }

    // Analyze same-timeline foreground drag-selection trajectory.
    let drag_down = timeline.iter().find(|entry| entry.msg == MSG_LBUTTONDOWN);
    let drag_up = timeline.iter().rfind(|entry| entry.msg == MSG_LBUTTONUP);
    let move_count = timeline.iter().filter(|entry| entry.msg == MSG_MOUSEMOVE).count();
    let kill_focus_events = timeline.iter().filter(|entry| entry.msg == MSG_KILLFOCUS).count();
    let max_sel_before_bg = timeline
        .iter()
        .filter(|entry| tick_ge(bg_write_start_tick_ms, entry.tick_ms))
        .map(|entry| entry.sel_end.saturating_sub(entry.sel_start))
        .max()
        .unwrap_or(0);
    let final_drag_sel_width = drag_up
        .map(|entry| entry.sel_end.saturating_sub(entry.sel_start))
        .unwrap_or(0);
    let all_timeline_fg_and_z_ok = !timeline.is_empty()
        && timeline
            .iter()
            .all(|entry| entry.foreground_hwnd == a_ready.hwnd && entry.a_above_b && entry.kill_focus_count == 0);
    let bg_inside_drag = match (drag_down, drag_up, &save) {
        (Some(down), Some(up), Some(save)) => {
            tick_ge(bg_write_start_tick_ms, down.tick_ms)
                && tick_ge(save.tick_ms, down.tick_ms)
                && tick_ge(up.tick_ms, save.tick_ms)
                && tick_ge(up.tick_ms, bg_click_end_tick_ms)
        }
        _ => false,
    };

    builder.assertion(
        AssertionRecord::new(
            "foreground_drag_recorded_down_moves_up",
            drag_down.is_some() && drag_up.is_some() && move_count >= 8 && kill_focus_events == 0,
        )
        .expected(json!({ "down": true, "up": true, "move_count": ">=8", "kill_focus_events": 0 }))
        .observed(json!({
            "down": drag_down.is_some(),
            "up": drag_up.is_some(),
            "move_count": move_count,
            "kill_focus_events": kill_focus_events,
            "timeline_len": timeline.len(),
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_drag_selection_grew_continuously_across_background_save",
            max_sel_before_bg > 0 && final_drag_sel_width > max_sel_before_bg,
        )
        .expected(json!("0 < max_sel_before_bg < final_drag_sel_width"))
        .observed(json!({
            "max_sel_before_bg": max_sel_before_bg,
            "final_drag_sel_width": final_drag_sel_width,
            "drag_down_sel": drag_down.map(|e| [e.sel_start, e.sel_end]),
            "drag_up_sel": drag_up.map(|e| [e.sel_start, e.sel_end]),
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_save_occurred_strictly_inside_foreground_drag",
            bg_inside_drag,
        )
        .expected(json!(
            "drag_down.tick_ms <= bg_write_start_tick_ms <= save.tick_ms <= drag_up.tick_ms"
        ))
        .observed(json!({
            "drag_down_tick_ms": drag_down.map(|e| e.tick_ms),
            "bg_write_start_tick_ms": bg_write_start_tick_ms,
            "form_b_save_tick_ms": save.as_ref().map(|s| s.tick_ms),
            "bg_click_end_tick_ms": bg_click_end_tick_ms,
            "drag_up_tick_ms": drag_up.map(|e| e.tick_ms),
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "timeline_foreground_focus_and_z_order_intact_throughout",
            all_timeline_fg_and_z_ok,
        )
        .expected(
            json!({ "foreground_hwnd": format!("{:#x}", a_ready.hwnd), "a_above_b": true, "kill_focus_count": 0 }),
        )
        .observed(json!({
            "timeline_entries": timeline.len(),
            "all_ok": all_timeline_fg_and_z_ok,
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_window_unchanged_after_background_save",
            foreground_after == foreground_before && foreground_after == a_ready.hwnd,
        )
        .expected(json!({ "foreground_hwnd": format!("{:#x}", a_ready.hwnd) }))
        .observed(json!({
            "before": format!("{:#x}", foreground_before),
            "after_write": format!("{:#x}", foreground_after_write),
            "after_click": format!("{:#x}", foreground_after_click),
            "after": format!("{:#x}", foreground_after),
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_final_selection_matches_dynamic_drag",
            drag_up.is_some_and(|up| {
                a_after.sel_start == up.sel_start
                    && a_after.sel_end == up.sel_end
                    && a_after.sel_end > a_after.sel_start
            }),
        )
        .expected(json!(drag_up.map(|up| [up.sel_start, up.sel_end])))
        .observed(json!([a_after.sel_start, a_after.sel_end])),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_text_intact",
            a_after.text == FOREGROUND_A_INITIAL_TEXT && a_after.text == a_before.text,
        )
        .expected(json!(FOREGROUND_A_INITIAL_TEXT))
        .observed(json!(a_after.text)),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_edit_never_lost_focus",
            a_after.kill_focus_count == a_before.kill_focus_count,
        )
        .expected(json!({ "kill_focus_count": a_before.kill_focus_count }))
        .observed(json!({
            "before": a_before.kill_focus_count,
            "after": a_after.kill_focus_count,
        })),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_reported_itself_foreground",
            a_after.foreground_hwnd == a_ready.hwnd,
        )
        .expected(json!(format!("{:#x}", a_ready.hwnd)))
        .observed(json!({ "foreground_hwnd": format!("{:#x}", a_after.foreground_hwnd) })),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_delivery_kept_cursor_and_drag_button_held",
            cursor_after_bg == cursor_before_bg && left_down_before_bg && left_down_after_bg,
        )
        .expected(json!({
            "cursor": [cursor_before_bg.0, cursor_before_bg.1],
            "left_down_before_bg": true,
            "left_down_after_bg": true,
        }))
        .observed(json!({
            "cursor_before_bg": [cursor_before_bg.0, cursor_before_bg.1],
            "cursor_after_bg": [cursor_after_bg.0, cursor_after_bg.1],
            "left_down_before_bg": left_down_before_bg,
            "left_down_after_bg": left_down_after_bg,
        })),
    );
    builder.assertion(
        AssertionRecord::new("clipboard_sequence_unchanged", clipboard_after == clipboard_before)
            .expected(json!(clipboard_before))
            .observed(json!(clipboard_after)),
    );

    let capture_result = capture_window_with_extensions(b_ready.hwnd as isize, &A11yCaptureExtensions);
    let capture_readback = match capture_result {
        Ok(frame) => {
            let (width, height) = frame.image.dimensions();
            let total = u64::from(width) * u64::from(height);
            let mut non_black = 0u64;
            for pixel in frame.image.pixels() {
                let [red, green, blue, _alpha] = pixel.0;
                if u32::from(red) + u32::from(green) + u32::from(blue) > 30 {
                    non_black += 1;
                }
            }
            let non_black_ratio = if total == 0 {
                0.0
            } else {
                non_black as f64 / total as f64
            };
            let save_result = frame.image.save(&capture_path);
            let saved_bytes = fs::metadata(&capture_path).map(|meta| meta.len()).unwrap_or(0);
            if save_result.is_ok() && saved_bytes > 0 {
                builder.artifact("exp1/winio_form_b_capture.png");
            }
            builder.assertion(
                AssertionRecord::new("capture_frame_non_empty_dimensions", width > 0 && height > 0)
                    .expected(json!("width > 0 and height > 0"))
                    .observed(json!({ "width": width, "height": height })),
            );
            builder.assertion(
                AssertionRecord::new(
                    "capture_geometry_matches_frame",
                    frame.geometry.width == width as i32 && frame.geometry.height == height as i32,
                )
                .expected(json!({ "width": width, "height": height }))
                .observed(json!({
                    "left": frame.geometry.left,
                    "top": frame.geometry.top,
                    "width": frame.geometry.width,
                    "height": frame.geometry.height,
                })),
            );
            builder.assertion(
                AssertionRecord::new("capture_frame_not_mostly_black", non_black_ratio > 0.5)
                    .expected(json!("non_black_ratio > 0.5"))
                    .observed(json!(non_black_ratio)),
            );
            builder.assertion(
                AssertionRecord::new("capture_png_saved", save_result.is_ok() && saved_bytes > 0)
                    .expected(json!("non-empty png"))
                    .observed(json!({
                        "saved": save_result.is_ok(),
                        "bytes": saved_bytes,
                        "error": save_result.err().map(|error| error.to_string()),
                    })),
            );
            if placed_on_negative_origin {
                builder.assertion(
                    AssertionRecord::new(
                        "capture_geometry_preserved_negative_origin_monitor",
                        frame.geometry.left < 0 || frame.geometry.top < 0,
                    )
                    .expected(json!("frame.geometry.left < 0 or frame.geometry.top < 0"))
                    .observed(json!({
                        "left": frame.geometry.left,
                        "top": frame.geometry.top,
                        "spawn_rect": [form_b_x, form_b_y, form_b_w, form_b_h],
                    })),
                );
            }
            json!({
                "backend": frame.backend,
                "source": frame.source,
                "geometry": frame.geometry,
                "width": width,
                "height": height,
                "non_black_ratio": non_black_ratio,
                "png_bytes": saved_bytes,
                "artifact": "exp1/winio_form_b_capture.png",
            })
        }
        Err(error) => {
            builder.assertion(
                AssertionRecord::new("capture_window_succeeded", false)
                    .expected(json!("captured frame"))
                    .detail(error.to_string()),
            );
            json!({ "error": error.to_string() })
        }
    };

    Ok(json!({
        "foreground_a_ready": a_ready,
        "foreground_a_before": a_before,
        "foreground_a_after": a_after,
        "foreground_a_timeline_summary": {
            "artifact": "exp1/foreground_a_timeline.jsonl",
            "entry_count": timeline.len(),
            "move_count": move_count,
            "kill_focus_events": kill_focus_events,
            "drag_start_px": [drag_start_x, drag_y],
            "drag_end_px": [drag_end_x, drag_y],
            "drag_down": drag_down,
            "drag_up": drag_up,
            "max_sel_before_bg": max_sel_before_bg,
            "final_drag_sel_width": final_drag_sel_width,
            "bg_write_start_tick_ms": bg_write_start_tick_ms,
            "form_b_save_tick_ms": save.as_ref().map(|s| s.tick_ms),
            "bg_click_end_tick_ms": bg_click_end_tick_ms,
            "all_timeline_fg_and_z_ok": all_timeline_fg_and_z_ok,
        },
        "foreground_hwnd_before": format!("{:#x}", foreground_before),
        "foreground_hwnd_after_snapshot": format!("{:#x}", foreground_after_snapshot),
        "foreground_hwnd_after_write": format!("{:#x}", foreground_after_write),
        "foreground_hwnd_after_click": format!("{:#x}", foreground_after_click),
        "foreground_hwnd_after": format!("{:#x}", foreground_after),
        "cursor_before_bg": [cursor_before_bg.0, cursor_before_bg.1],
        "cursor_after_bg": [cursor_after_bg.0, cursor_after_bg.1],
        "left_down_before_bg": left_down_before_bg,
        "left_down_after_bg": left_down_after_bg,
        "clipboard_sequence_before": clipboard_before,
        "clipboard_sequence_after": clipboard_after,
        "uia_provider": {
            "auto_set_focus": auto_set_focus,
            "connection_timeout_ms": connection_timeout,
            "transaction_timeout_ms": transaction_timeout,
        },
        "form_b": {
            "ready": b_ready,
            "controls": snapshot_summary(&controls),
        },
        "directed_write": {
            "operation_mode": "background_strict",
            "steps": write_steps.as_deref().map(steps_json),
            "error": write_error,
        },
        "directed_click": {
            "operation_mode": "background_strict",
            "point": [button_point.0, button_point.1],
            "steps": click_steps.as_deref().map(steps_json),
            "error": click_error,
        },
        "form_b_save": save,
        "capture": capture_readback,
        "topology_disclosure": topology_disclosure,
    }))
}

// ---------------------------------------------------------------------------
// Experiment 2: replacement landing + approval continuity invalidation
// ---------------------------------------------------------------------------

async fn run_exp2(root: &Path) -> ExperimentReport {
    let mut builder = ExperimentReportBuilder::new("wu11-exp2-saved-ref-replacement-approval-invalidated");
    match exp2_body(&mut builder, root).await {
        Ok(readback) => {
            builder.readback(readback);
        }
        Err(error) => {
            builder.readback(json!({ "error": error }));
            builder.assertion(AssertionRecord::new("experiment_completed", false).detail(error));
        }
    }
    builder.finish()
}

async fn exp2_body(builder: &mut ExperimentReportBuilder, root: &Path) -> Result<Value, String> {
    let dir = root.join("exp2");
    ensure_dir(&dir)?;
    let state_path = dir.join("form_b_rebuild_state.json");
    let save_path = dir.join("unused_save.json");
    reset_file(&state_path)?;
    reset_file(&save_path)?;

    builder.inputs(json!({
        "experiment": "saved-ref replacement landing and approval continuity invalidation",
        "approval_token": EXP2_APPROVAL_TOKEN,
        "rebuild_message": "WM_APP + 10 destroys and recreates the EDIT control",
    }));

    let state_arg = state_path.to_string_lossy().into_owned();
    let save_arg = save_path.to_string_lossy().into_owned();
    let b = FixtureChild::spawn(
        "background-form-b",
        &[
            "--mode",
            "background-form-b",
            "--title",
            "WU11 Replacement Form B",
            "--x",
            "280",
            "--y",
            "180",
            "--w",
            "450",
            "--h",
            "190",
            "--state-file",
            state_arg.as_str(),
            "--save-path",
            save_arg.as_str(),
        ],
    )?;
    let b_ready: FormBReady = b.ready()?;

    let foreground_before = foreground_window();
    let bridge = open_provider(builder)?;
    let controls = bridge.snapshot_window(b_ready.hwnd as isize)?;
    let edit = find_edit(&controls).cloned().ok_or_else(|| {
        format!(
            "no edit control in Form B snapshot ({} elements: {})",
            controls.len(),
            snapshot_summary(&controls)
        )
    })?;

    let (saved, match_count) = bridge.capture_saved_ref(
        b_ready.hwnd as isize,
        b_ready.pid,
        &edit,
        Some(EXP2_APPROVAL_TOKEN.to_owned()),
    )?;
    let predicate = saved.predicate();
    builder.assertion(
        AssertionRecord::new(
            "saved_ref_capture_proof_unique",
            saved.capture_proof_unique && match_count == 1,
        )
        .expected(json!({ "capture_proof_unique": true, "match_count": 1 }))
        .observed(json!({
            "capture_proof_unique": saved.capture_proof_unique,
            "match_count": match_count,
        })),
    );
    builder.assertion(
        AssertionRecord::new("saved_ref_has_retained_identity", saved.retained_identity.is_some())
            .expected(json!(true))
            .observed(json!(saved.retained_identity.is_some())),
    );
    builder.assertion(
        AssertionRecord::new("saved_ref_records_stable_fields", predicate.non_role_field_count() >= 1)
            .expected(json!("non_role_field_count >= 1"))
            .observed(json!({
                "non_role_field_count": predicate.non_role_field_count(),
                "class_name": saved.class_name,
                "automation_id": saved.automation_id,
                "name": saved.name,
            })),
    );

    let first = resolve_saved_ref_landing(&bridge, &saved);
    let first_readback = match &first {
        Ok(resolved) => json!({
            "landing": resolved.landing,
            "identity": resolved.identity.to_string(),
            "element": element_summary(&resolved.element),
        }),
        Err(error) => json!({ "error": resolve_error_json(error) }),
    };
    let first_is_original = match &first {
        Ok(resolved) => {
            resolved.landing == RefLanding::Original && saved.retained_identity.as_ref() == Some(&resolved.identity)
        }
        Err(_) => false,
    };
    builder.assertion(
        AssertionRecord::new("first_resolution_lands_on_original", first_is_original)
            .expected(json!("original with retained identity"))
            .observed(first_readback.clone()),
    );
    let first_approval_ok = match &first {
        Ok(resolved) => enforce_approval_continuity(resolved.landing, saved.approval_token.as_deref()).is_ok(),
        Err(_) => false,
    };
    builder.assertion(
        AssertionRecord::new("first_resolution_approval_continuity_allowed", first_approval_ok)
            .expected(json!(true))
            .observed(json!(first_approval_ok)),
    );
    let Ok(first_resolved) = &first else {
        return Ok(json!({
            "saved_ref": {
                "window_hwnd": format!("{:#x}", saved.window_hwnd),
                "pid": saved.pid,
                "role": saved.role,
                "name": saved.name,
                "automation_id": saved.automation_id,
                "class_name": saved.class_name,
                "capture_proof_unique": saved.capture_proof_unique,
                "match_count": match_count,
                "approval_token": saved.approval_token,
            },
            "first_resolution": first_readback,
            "rebuild": null,
            "second_resolution": null,
        }));
    };
    let old_identity = first_resolved.identity.clone();

    let rebuild_send = send_message(b_ready.hwnd, WM_APP_REBUILD_EDIT_B, 0, 0, 5000);
    builder.assertion(
        AssertionRecord::new("rebuild_message_delivered", rebuild_send.is_ok())
            .expected(json!("ok"))
            .observed(json!({
                "result": rebuild_send.as_ref().ok(),
                "error": rebuild_send.as_ref().err(),
            })),
    );
    if let Err(error) = &rebuild_send {
        return Err(error.clone());
    }
    let rebuild: FormBRebuildState = wait_json(&state_path, Duration::from_secs(2))?;
    builder.artifact("exp2/form_b_rebuild_state.json");
    builder.assertion(
        AssertionRecord::new(
            "rebuild_replaced_edit_window",
            rebuild.rebuild_count == 1
                && rebuild.old_edit_hwnd == b_ready.edit_hwnd
                && rebuild.new_edit_hwnd != rebuild.old_edit_hwnd
                && rebuild.new_edit_hwnd != 0,
        )
        .expected(json!({
            "rebuild_count": 1,
            "old_edit_hwnd": format!("{:#x}", b_ready.edit_hwnd),
            "new_edit_hwnd": "different non-zero handle",
        }))
        .observed(json!(rebuild)),
    );
    // Let the UIA provider observe the destroyed window before re-resolution.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let second = resolve_saved_ref_landing(&bridge, &saved);
    let second_readback = match &second {
        Ok(resolved) => json!({
            "landing": resolved.landing,
            "identity": resolved.identity.to_string(),
            "element": element_summary(&resolved.element),
        }),
        Err(error) => json!({ "error": resolve_error_json(error) }),
    };
    let second_is_replacement = match &second {
        Ok(resolved) => {
            resolved.landing == RefLanding::Replacement
                && resolved.identity != old_identity
                && saved.retained_identity.as_ref() != Some(&resolved.identity)
        }
        Err(_) => false,
    };
    builder.assertion(
        AssertionRecord::new(
            "second_resolution_lands_on_replacement_with_new_identity",
            second_is_replacement,
        )
        .expected(json!("replacement with a new identity"))
        .observed(second_readback.clone()),
    );
    let (second_native, second_native_error) = match &second {
        Ok(resolved) => match bridge.native_window_handle_of(&resolved.element) {
            Ok(native) => (native, None),
            Err(error) => (None, Some(error)),
        },
        Err(_) => (None, None),
    };
    builder.assertion(
        AssertionRecord::new(
            "replacement_element_points_at_rebuilt_edit_window",
            second_native == Some(rebuild.new_edit_hwnd as isize),
        )
        .expected(json!(format!("{:#x}", rebuild.new_edit_hwnd)))
        .observed(json!({
            "native_hwnd": second_native.map(|hwnd| format!("{hwnd:#x}")),
            "error": second_native_error,
        })),
    );
    let (approval_rejected, approval_readback) = match &second {
        Ok(resolved) => match enforce_approval_continuity(resolved.landing, saved.approval_token.as_deref()) {
            Ok(()) => (false, json!({ "ok": true, "landing": resolved.landing })),
            Err(error) => (
                matches!(error, ResolveError::ApprovalInvalidatedOnReplacement { .. }),
                json!({
                    "ok": false,
                    "landing": resolved.landing,
                    "error": resolve_error_json(&error),
                }),
            ),
        },
        Err(error) => (
            false,
            json!({ "ok": false, "resolution_error": resolve_error_json(error) }),
        ),
    };
    builder.assertion(
        AssertionRecord::new("replacement_invalidates_saved_approval", approval_rejected)
            .expected(json!("ApprovalInvalidatedOnReplacement"))
            .observed(approval_readback.clone()),
    );
    // Also exercise the mandatory production action gate directly (both `Win32AutomationHost::resolve_for_action`
    // and `deskdive::desktop::win32::actions::AuthorizedTarget::authorize`), proving zero write on rebuild.
    let host_gate = bridge.resolve_for_action(&saved);
    let host_gate_rejected = matches!(host_gate, Err(ResolveError::ApprovalInvalidatedOnReplacement { .. }));
    builder.assertion(
        AssertionRecord::new(
            "production_resolve_for_action_blocks_replacement_approval",
            host_gate_rejected,
        )
        .expected(json!("Err(ApprovalInvalidatedOnReplacement)"))
        .observed(match &host_gate {
            Ok(auth) => json!({ "ok": true, "landing": auth.landing() }),
            Err(error) => json!({ "ok": false, "error": resolve_error_json(error) }),
        }),
    );
    let driver_gate_rejected = match &second {
        Ok(resolved) => AuthorizedTarget::authorize(
            UiaTarget {
                window_hwnd: b_ready.hwnd as isize,
                pid: b_ready.pid,
                handle: resolved.element.handle,
            },
            TargetLanding::Replacement,
            saved.approval_token.as_deref(),
        )
        .is_err_and(|error| error.code == ActionErrorCode::PermissionDenied),
        Err(_) => false,
    };
    builder.assertion(
        AssertionRecord::new(
            "production_authorized_target_blocks_replacement_approval",
            driver_gate_rejected,
        )
        .expected(json!("Err(PermissionDenied)"))
        .observed(json!(driver_gate_rejected)),
    );
    let rebuilt_text_after_refusal = match &second {
        Ok(resolved) => bridge
            .bridge()
            .read_value_gated(&cua_a11y::win32_uia_bridge::BridgeTarget {
                window_hwnd: b_ready.hwnd as isize,
                pid: b_ready.pid,
                handle: resolved.element.handle,
            })
            .ok()
            .flatten(),
        Err(_) => None,
    };
    builder.assertion(
        AssertionRecord::new(
            "rebuilt_edit_remained_untouched_after_refusal",
            rebuilt_text_after_refusal.as_deref() == Some(FORM_B_INITIAL_TEXT),
        )
        .expected(json!(FORM_B_INITIAL_TEXT))
        .observed(json!(rebuilt_text_after_refusal)),
    );
    let foreground_after = foreground_window();

    Ok(json!({
        "saved_ref": {
            "window_hwnd": format!("{:#x}", saved.window_hwnd),
            "pid": saved.pid,
            "element_handle": saved.element_handle,
            "role": saved.role,
            "name": saved.name,
            "automation_id": saved.automation_id,
            "class_name": saved.class_name,
            "capture_proof_unique": saved.capture_proof_unique,
            "match_count": match_count,
            "non_role_field_count": predicate.non_role_field_count(),
            "approval_token": saved.approval_token,
            "retained_identity": saved.retained_identity.as_ref().map(ToString::to_string),
        },
        "form_b_ready": b_ready,
        "first_resolution": first_readback,
        "rebuild": rebuild,
        "second_resolution": second_readback,
        "second_element_native_hwnd": second_native.map(|hwnd| format!("{hwnd:#x}")),
        "second_element_native_hwnd_error": second_native_error,
        "approval_continuity_on_replacement": approval_readback,
        "production_host_gate_rejected": host_gate_rejected,
        "production_driver_gate_rejected": driver_gate_rejected,
        "rebuilt_text_after_refusal": rebuilt_text_after_refusal,
        "foreground_before": format!("{:#x}", foreground_before),
        "foreground_after": format!("{:#x}", foreground_after),
    }))
}

// ---------------------------------------------------------------------------
// Experiment 3: tree-less canvas strict denial vs foreground corroborated click
// ---------------------------------------------------------------------------

async fn run_exp3(root: &Path) -> ExperimentReport {
    let mut builder = ExperimentReportBuilder::new("wu11-exp3-treeless-canvas-strict-vs-foreground-click");
    match exp3_body(&mut builder, root).await {
        Ok(readback) => {
            builder.readback(readback);
        }
        Err(error) => {
            builder.readback(json!({ "error": error }));
            builder.assertion(AssertionRecord::new("experiment_completed", false).detail(error));
        }
    }
    builder.finish()
}

async fn exp3_body(builder: &mut ExperimentReportBuilder, root: &Path) -> Result<Value, String> {
    let dir = root.join("exp3");
    ensure_dir(&dir)?;
    let state_path = dir.join("foreground_a_state.json");
    let event_log = dir.join("canvas_events.jsonl");
    reset_file(&state_path)?;
    reset_file(&event_log)?;

    builder.inputs(json!({
        "experiment": "tree-less canvas: background_strict PolicyDenied with zero side effects, then foreground dual-corroborated click",
        "strict_operation_mode": "background_strict",
        "foreground_operation_mode": "foreground",
        "click_point": "canvas client center",
    }));

    let state_arg = state_path.to_string_lossy().into_owned();
    let event_arg = event_log.to_string_lossy().into_owned();
    let a = FixtureChild::spawn(
        "foreground-a",
        &[
            "--mode",
            "foreground-a",
            "--title",
            "WU11 Foreground A",
            "--x",
            "40",
            "--y",
            "40",
            "--w",
            "520",
            "--h",
            "360",
            "--state-file",
            state_arg.as_str(),
        ],
    )?;
    let a_ready: ForegroundAReady = a.ready()?;

    let engaged_a = force_foreground(a_ready.hwnd);
    builder.assertion(
        AssertionRecord::new("foreground_a_engaged", engaged_a)
            .expected(json!(true))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_window()) })),
    );
    if !engaged_a {
        return Err("could not engage Foreground A as the foreground window".to_owned());
    }
    let a_before = dump_foreground_a(a_ready.hwnd, &state_path)?;
    builder.artifact("exp3/foreground_a_state.json");
    builder.assertion(
        AssertionRecord::new(
            "foreground_a_initial_selection",
            a_before.sel_start == FOREGROUND_A_INITIAL_SEL.0 && a_before.sel_end == FOREGROUND_A_INITIAL_SEL.1,
        )
        .expected(json!([FOREGROUND_A_INITIAL_SEL.0, FOREGROUND_A_INITIAL_SEL.1]))
        .observed(json!([a_before.sel_start, a_before.sel_end])),
    );

    let canvas = FixtureChild::spawn(
        "canvas-b",
        &[
            "--mode",
            "canvas-b",
            "--title",
            "WU11 Canvas B",
            "--event-log",
            event_arg.as_str(),
            "--x",
            "200",
            "--y",
            "180",
            "--w",
            "560",
            "--h",
            "380",
        ],
    )?;
    let canvas_ready: CanvasReady = canvas.ready()?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let foreground_before = foreground_window();
    let cursor_before = cursor_position()?;
    let clipboard_before = clipboard_sequence();
    builder.assertion(
        AssertionRecord::new("canvas_launch_kept_foreground_a", foreground_before == a_ready.hwnd)
            .expected(json!(format!("{:#x}", a_ready.hwnd)))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_before) })),
    );
    let center = canvas_ready.rect.center();
    let center_client = canvas_ready.rect.to_client(center);
    builder.assertion(
        AssertionRecord::new(
            "click_point_inside_canvas_client",
            canvas_ready.rect.contains(center.0, center.1),
        )
        .expected(json!("inside"))
        .observed(json!({
            "center_screen": [center.0, center.1],
            "center_client": [center_client.0, center_client.1],
            "rect": canvas_ready.rect,
        })),
    );

    let bridge = open_provider(builder)?;
    let root_element = bridge.window_root(canvas_ready.hwnd as isize)?;
    let canvas_target = UiaTarget {
        window_hwnd: canvas_ready.hwnd as isize,
        pid: canvas_ready.pid,
        handle: root_element.handle,
    };

    let strict_policy = InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict);
    let strict_result = deliver_window_click(
        &bridge,
        &canvas_target,
        center,
        MouseButton::Left,
        strict_policy,
        Deadline::after(Duration::from_secs(3)),
    );
    let strict_readback = match &strict_result {
        Ok(steps) => json!({ "ok": true, "steps": steps_json(steps) }),
        Err(error) => json!({ "ok": false, "error": action_error_json(error) }),
    };
    let strict_denied = matches!(
        &strict_result,
        Err(error) if error.code == ActionErrorCode::PolicyDenied
    );
    builder.assertion(
        AssertionRecord::new("background_strict_canvas_click_policy_denied", strict_denied)
            .expected(json!({ "code": "policy_denied" }))
            .observed(strict_readback.clone()),
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let events_after_strict = read_canvas_events(&event_log)?;
    let strict_click = analyze_click(&events_after_strict, center);
    let strict_click_json = serde_json::to_value(&strict_click).unwrap_or(Value::Null);
    builder.assertion(
        AssertionRecord::new(
            "background_strict_canvas_click_delivered_zero_clicks",
            strict_click.down_count == 0 && strict_click.up_count == 0,
        )
        .expected(json!({ "down_count": 0, "up_count": 0 }))
        .observed(strict_click_json.clone()),
    );
    let cursor_after_strict = cursor_position()?;
    let foreground_after_strict = foreground_window();
    builder.assertion(
        AssertionRecord::new(
            "background_strict_canvas_click_did_not_move_pointer",
            cursor_after_strict == cursor_before,
        )
        .expected(json!([cursor_before.0, cursor_before.1]))
        .observed(json!([cursor_after_strict.0, cursor_after_strict.1])),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_strict_canvas_click_preserved_foreground",
            foreground_after_strict == a_ready.hwnd,
        )
        .expected(json!(format!("{:#x}", a_ready.hwnd)))
        .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_after_strict) })),
    );
    builder.assertion(
        AssertionRecord::new(
            "background_strict_canvas_click_preserved_clipboard",
            clipboard_sequence() == clipboard_before,
        )
        .expected(json!(clipboard_before))
        .observed(json!(clipboard_sequence())),
    );

    let engaged_canvas = force_foreground(canvas_ready.hwnd);
    builder.assertion(
        AssertionRecord::new("canvas_foreground_engaged", engaged_canvas)
            .expected(json!(true))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_window()) })),
    );
    if !engaged_canvas {
        return Err("could not bring Canvas B to the foreground".to_owned());
    }
    tokio::time::sleep(Duration::from_millis(120)).await;

    let foreground_policy = InteractionPolicy::from_operation_mode(OperationMode::Foreground);
    let foreground_result = deliver_window_click(
        &bridge,
        &canvas_target,
        center,
        MouseButton::Left,
        foreground_policy,
        Deadline::after(Duration::from_secs(5)),
    );
    let foreground_readback = match &foreground_result {
        Ok(steps) => json!({ "ok": true, "steps": steps_json(steps) }),
        Err(error) => json!({ "ok": false, "error": action_error_json(error) }),
    };
    let foreground_labels = foreground_result
        .as_ref()
        .map(|steps| step_labels(steps))
        .unwrap_or_default();
    builder.assertion(
        AssertionRecord::new("foreground_canvas_click_delivered", foreground_result.is_ok())
            .expected(json!("ok"))
            .observed(foreground_readback.clone()),
    );
    builder.assertion(
        AssertionRecord::new(
            "foreground_canvas_click_used_shared_foreground_rung",
            foreground_labels.iter().any(|label| label == FOREGROUND_CLICK_LABEL),
        )
        .expected(json!(FOREGROUND_CLICK_LABEL))
        .observed(json!(foreground_labels)),
    );

    let poll_deadline = Instant::now() + Duration::from_secs(2);
    let events_after_foreground = loop {
        match read_canvas_events(&event_log) {
            Ok(events) => {
                if analyze_click(&events, center).has_paired_click || Instant::now() >= poll_deadline {
                    break events;
                }
            }
            Err(error) => {
                // A read may catch the receiver mid-append; retry until the deadline.
                if Instant::now() >= poll_deadline {
                    return Err(error);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let click = analyze_click(&events_after_foreground, center);
    let click_json = serde_json::to_value(&click).unwrap_or(Value::Null);
    builder.assertion(
        AssertionRecord::new(
            "canvas_received_paired_down_up_click",
            click.has_paired_click && click.down_count >= 1 && click.up_count >= 1,
        )
        .expected(json!({ "has_paired_click": true, "down_count": ">=1", "up_count": ">=1" }))
        .observed(click_json.clone()),
    );
    builder.assertion(
        AssertionRecord::new(
            "click_down_near_expected_point",
            click.down_to_expected_px.is_some_and(|distance| distance <= 3.0),
        )
        .expected(json!("<= 3 px"))
        .observed(json!(click.down_to_expected_px)),
    );
    builder.assertion(
        AssertionRecord::new(
            "click_up_near_expected_point",
            click.up_to_expected_px.is_some_and(|distance| distance <= 3.0),
        )
        .expected(json!("<= 3 px"))
        .observed(json!(click.up_to_expected_px)),
    );
    builder.assertion(
        AssertionRecord::new(
            "click_up_within_4px_of_down",
            click.up_to_down_px.is_some_and(|distance| distance <= 4.0),
        )
        .expected(json!("<= 4 px"))
        .observed(json!(click.up_to_down_px)),
    );
    let offsets_consistent = events_after_foreground.iter().all(|event| {
        (event.screen_x - event.client_x - canvas_ready.rect.left).abs() <= 1
            && (event.screen_y - event.client_y - canvas_ready.rect.top).abs() <= 1
    });
    builder.assertion(
        AssertionRecord::new("canvas_event_screen_client_offsets_consistent", offsets_consistent)
            .expected(json!("screen - client == rect origin"))
            .observed(json!({ "rect": canvas_ready.rect, "events": events_after_foreground.len() })),
    );
    let down_client = click.down.map(|down| canvas_ready.rect.to_client(down.as_tuple()));
    builder.assertion(
        AssertionRecord::new(
            "click_landed_inside_canvas_at_client_center",
            down_client.is_some_and(|(client_x, client_y)| {
                (client_x - center_client.0).abs() <= 3 && (client_y - center_client.1).abs() <= 3
            }),
        )
        .expected(json!([center_client.0, center_client.1]))
        .observed(json!(down_client)),
    );

    let a_after = dump_foreground_a(a_ready.hwnd, &state_path)?;
    if event_log.exists() {
        builder.artifact("exp3/canvas_events.jsonl");
    }

    Ok(json!({
        "canvas": {
            "ready": canvas_ready,
            "root_element": element_summary(&root_element),
            "center_screen": [center.0, center.1],
            "center_client": [center_client.0, center_client.1],
        },
        "foreground_a_before": a_before,
        "foreground_a_after": a_after,
        "strict_delivery": strict_readback,
        "strict_click_analysis": strict_click_json,
        "events_after_strict": events_after_strict,
        "cursor_before": [cursor_before.0, cursor_before.1],
        "cursor_after_strict": [cursor_after_strict.0, cursor_after_strict.1],
        "foreground_before_strict": format!("{:#x}", foreground_before),
        "foreground_after_strict": format!("{:#x}", foreground_after_strict),
        "clipboard_sequence_before": clipboard_before,
        "foreground_delivery": foreground_readback,
        "click_analysis": click_json,
        "events_after_foreground": events_after_foreground,
        "foreground_after_foreground_click": format!("{:#x}", foreground_window()),
    }))
}

// ---------------------------------------------------------------------------
// Experiment 4: drag cancellation stops in place (no pull-back)
// ---------------------------------------------------------------------------

async fn run_exp4(root: &Path) -> ExperimentReport {
    let mut builder = ExperimentReportBuilder::new("wu11-exp4-drag-cancel-stops-in-place");
    match exp4_body(&mut builder, root).await {
        Ok(readback) => {
            builder.readback(readback);
        }
        Err(error) => {
            builder.readback(json!({ "error": error }));
            builder.assertion(AssertionRecord::new("experiment_completed", false).detail(error));
        }
    }
    builder.finish()
}

async fn exp4_body(builder: &mut ExperimentReportBuilder, root: &Path) -> Result<Value, String> {
    let dir = root.join("exp4");
    ensure_dir(&dir)?;
    let event_log = dir.join("canvas_events.jsonl");
    reset_file(&event_log)?;

    builder.inputs(json!({
        "experiment": "desktop backend drag cancellation stops in place without pulling back to origin",
        "drag_primitive": "deskdive::desktop::Primitive::Drag with a CancellationToken",
        "cancel_rule": "cancel as soon as the receiver log shows WM_LBUTTONDOWN and at least 2 WM_MOUSEMOVE",
    }));

    let event_arg = event_log.to_string_lossy().into_owned();
    let canvas = FixtureChild::spawn(
        "canvas-b",
        &[
            "--mode",
            "canvas-b",
            "--title",
            "WU11 Canvas B",
            "--event-log",
            event_arg.as_str(),
            "--x",
            "60",
            "--y",
            "60",
            "--w",
            "900",
            "--h",
            "460",
        ],
    )?;
    let canvas_ready: CanvasReady = canvas.ready()?;

    let engaged = force_foreground(canvas_ready.hwnd);
    builder.assertion(
        AssertionRecord::new("canvas_foreground_engaged", engaged)
            .expected(json!(true))
            .observed(json!({ "foreground_hwnd": format!("{:#x}", foreground_window()) })),
    );
    if !engaged {
        return Err("could not bring Canvas B to the foreground".to_owned());
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    let desktop = match Win32Desktop::new() {
        Ok(desktop) => desktop,
        Err(DesktopError::Unavailable(reason)) => {
            builder.gap_reason(format!("Win32 desktop unavailable: {reason}"));
            return Err(format!("Win32 desktop unavailable: {reason}"));
        }
        Err(error) => return Err(format!("Win32Desktop::new failed: {error}")),
    };
    let observation = match desktop.observe(CaptureRequest::default()).await {
        Ok(observation) => observation,
        Err(DesktopError::Unavailable(reason)) => {
            builder.gap_reason(format!("desktop observation unavailable: {reason}"));
            return Err(format!("desktop.observe unavailable: {reason}"));
        }
        Err(error) => {
            builder.assertion(
                AssertionRecord::new("desktop_observation_available", false)
                    .expected(json!("captured observation"))
                    .detail(error.to_string()),
            );
            return Err(format!("desktop.observe failed: {error}"));
        }
    };
    let bounds = observation.bounds;
    let observation_id = observation.observation_id;
    builder.assertion(
        AssertionRecord::new(
            "desktop_observation_available",
            bounds.width >= canvas_ready.rect.width && bounds.height >= canvas_ready.rect.height,
        )
        .expected(json!("desktop bounds cover the canvas"))
        .observed(json!({ "bounds": bounds, "canvas_rect": canvas_ready.rect })),
    );

    let origin = (
        canvas_ready.rect.left + (canvas_ready.rect.width as i32 * 18) / 100,
        canvas_ready.rect.top + (canvas_ready.rect.height as i32 * 55) / 100,
    );
    let target = (
        canvas_ready.rect.left + (canvas_ready.rect.width as i32 * 82) / 100,
        canvas_ready.rect.top + (canvas_ready.rect.height as i32 * 55) / 100,
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_endpoints_inside_canvas_client",
            canvas_ready.rect.contains(origin.0, origin.1) && canvas_ready.rect.contains(target.0, target.1),
        )
        .expected(json!("both endpoints inside the canvas client rect"))
        .observed(json!({ "origin": [origin.0, origin.1], "target": [target.0, target.1], "rect": canvas_ready.rect })),
    );
    let from = NormPoint::from_pixel(bounds, origin.0, origin.1)
        .map_err(|error| format!("NormPoint::from_pixel(origin) failed: {error}"))?;
    let to = NormPoint::from_pixel(bounds, target.0, target.1)
        .map_err(|error| format!("NormPoint::from_pixel(target) failed: {error}"))?;

    let move_result = desktop
        .apply(
            observation_id,
            Primitive::Move { point: from },
            CancellationToken::new(),
        )
        .await;
    builder.assertion(
        AssertionRecord::new("pointer_prepositioned_at_drag_origin", move_result.is_ok())
            .expected(json!("ok"))
            .observed(match &move_result {
                Ok(receipt) => json!({ "observation_id": receipt.observation_id }),
                Err(error) => json!({ "error": error.to_string() }),
            }),
    );
    if let Err(error) = &move_result {
        return Err(format!("pointer move to drag origin failed: {error}"));
    }
    let mut cursor_at_origin = false;
    let mut last_cursor = cursor_position()?;
    let cursor_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if (last_cursor.0 - origin.0).abs() <= 2 && (last_cursor.1 - origin.1).abs() <= 2 {
            cursor_at_origin = true;
            break;
        }
        if Instant::now() >= cursor_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        last_cursor = cursor_position()?;
    }
    builder.assertion(
        AssertionRecord::new("cursor_at_drag_origin_before_drag", cursor_at_origin)
            .expected(json!([origin.0, origin.1]))
            .observed(json!([last_cursor.0, last_cursor.1])),
    );
    if !cursor_at_origin {
        return Err(format!(
            "cursor did not reach the drag origin {origin:?} (currently {last_cursor:?})"
        ));
    }

    let token = CancellationToken::new();
    let drag_desktop = desktop.clone();
    let drag_token = token.clone();
    let drag_handle = tokio::spawn(async move {
        drag_desktop
            .apply(
                observation_id,
                Primitive::Drag {
                    from,
                    to,
                    button: MouseButton::Left,
                },
                drag_token,
            )
            .await
    });

    let cancel_deadline = Instant::now() + Duration::from_secs(3);
    let mut cancel_triggered = false;
    let mut events_at_cancel: Vec<CanvasEventEntry> = Vec::new();
    loop {
        let events = match read_canvas_events(&event_log) {
            Ok(events) => events,
            Err(error) => {
                // A read may catch the receiver mid-append; retry until the deadline.
                if Instant::now() >= cancel_deadline {
                    token.cancel();
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(4)).await;
                continue;
            }
        };
        if let Some(down_index) = events.iter().position(|event| event.msg == MSG_LBUTTONDOWN) {
            let moves_after_down = events[down_index + 1..]
                .iter()
                .filter(|event| event.msg == MSG_MOUSEMOVE)
                .count();
            if moves_after_down >= 2 {
                events_at_cancel = events;
                token.cancel();
                cancel_triggered = true;
                break;
            }
        }
        if Instant::now() >= cancel_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    // Never leave the drag task running if the receiver log never reached the cancel rule.
    token.cancel();
    let drag_outcome = match drag_handle.await {
        Ok(result) => result,
        Err(join_error) => Err(DesktopError::Backend(format!("drag task join failed: {join_error}"))),
    };
    let drag_readback = match &drag_outcome {
        Ok(receipt) => json!({
            "outcome": "completed",
            "observation_id": receipt.observation_id,
        }),
        Err(error) => json!({
            "outcome": "error",
            "error": error.to_string(),
        }),
    };
    builder.assertion(
        AssertionRecord::new(
            "drag_was_cancelled",
            matches!(&drag_outcome, Err(DesktopError::Cancelled)),
        )
        .expected(json!("DesktopError::Cancelled"))
        .observed(drag_readback.clone()),
    );
    builder.assertion(
        AssertionRecord::new("cancel_triggered_from_receiver_log", cancel_triggered)
            .expected(json!(true))
            .observed(json!({
                "events_at_cancel": events_at_cancel.len(),
                "moves_at_cancel": events_at_cancel
                    .iter()
                    .filter(|event| event.msg == MSG_MOUSEMOVE)
                    .count(),
            })),
    );

    // Let the receiver drain the button-up message emitted by the cancel release.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let events = read_canvas_events(&event_log)?;
    let criteria = DragStopCriteria::for_origin(origin);
    let analysis = analyze_drag_stop(&events, &criteria);
    let analysis_json = serde_json::to_value(&analysis).unwrap_or(Value::Null);
    builder.assertion(
        AssertionRecord::new("drag_stop_analysis_valid", analysis.valid)
            .expected(json!(true))
            .observed(analysis_json.clone()),
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_down_near_origin",
            analysis.down_to_origin_px.is_some_and(|distance| distance <= 4.0),
        )
        .expected(json!("<= 4 px"))
        .observed(json!(analysis.down_to_origin_px)),
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_at_least_two_moves_between_down_and_up",
            analysis.move_count_between_down_and_up >= 2,
        )
        .expected(json!(">= 2"))
        .observed(json!(analysis.move_count_between_down_and_up)),
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_up_at_last_move",
            analysis.up_to_last_move_px.is_some_and(|distance| distance <= 4.0),
        )
        .expected(json!("<= 4 px"))
        .observed(json!(analysis.up_to_last_move_px)),
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_up_not_pulled_back_to_origin",
            analysis.up_to_origin_px.is_some_and(|distance| distance >= 15.0),
        )
        .expected(json!(">= 15 px"))
        .observed(json!(analysis.up_to_origin_px)),
    );
    builder.assertion(
        AssertionRecord::new(
            "drag_last_move_not_pulled_back_to_origin",
            analysis.last_move_to_origin_px.is_some_and(|distance| distance >= 15.0),
        )
        .expected(json!(">= 15 px"))
        .observed(json!(analysis.last_move_to_origin_px)),
    );
    let offsets_consistent = events.iter().all(|event| {
        (event.screen_x - event.client_x - canvas_ready.rect.left).abs() <= 1
            && (event.screen_y - event.client_y - canvas_ready.rect.top).abs() <= 1
    });
    builder.assertion(
        AssertionRecord::new("canvas_event_screen_client_offsets_consistent", offsets_consistent)
            .expected(json!("screen - client == rect origin"))
            .observed(json!({ "rect": canvas_ready.rect, "events": events.len() })),
    );
    let left_button_down = left_button_is_down();
    builder.assertion(
        AssertionRecord::new("left_button_released_after_cancel", !left_button_down)
            .expected(json!(false))
            .observed(json!(left_button_down)),
    );
    if event_log.exists() {
        builder.artifact("exp4/canvas_events.jsonl");
    }

    Ok(json!({
        "canvas": canvas_ready,
        "desktop_bounds": bounds,
        "observation_id": observation_id,
        "origin_screen": [origin.0, origin.1],
        "target_screen": [target.0, target.1],
        "from_norm": [from.x, from.y],
        "to_norm": [to.x, to.y],
        "cancel_triggered_from_receiver_log": cancel_triggered,
        "events_at_cancel": events_at_cancel,
        "drag_outcome": drag_readback,
        "drag_analysis": analysis_json,
        "event_count": events.len(),
        "events": events,
        "left_button_down_after": left_button_down,
        "cursor_after": cursor_position().ok(),
        "foreground_after": format!("{:#x}", foreground_window()),
    }))
}
