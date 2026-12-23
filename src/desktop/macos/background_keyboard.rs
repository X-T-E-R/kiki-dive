// Ported from upstream vercel-labs/agent-desktop (crates/macos/src/actions/background_keyboard.rs:1-74)
// Ported from upstream vercel-labs/agent-desktop (crates/macos/src/input/keyboard/keyboard_event.rs:8-12,41-92,219-260)

//! Keyboard input for an element that already holds its application's
//! keyboard focus. The key events go to the application's process only: the
//! application is not activated, and the user's own keyboard input is not
//! touched. Nothing is sent unless the element is the focus holder, and that
//! is confirmed again before every chunk and every key, so nothing lands in
//! another element.

use std::fmt;

/// Maximum UTF-16 code units carried by one Unicode key-event pair.
pub const TEXT_CHUNK_UTF16: usize = 32;

/// Maximum UTF-16 code units accepted for one text payload.
pub const MAX_TEXT_UTF16: usize = 1_000_000;

/// Budgeted delivery time for one text chunk.
pub const TEXT_CHUNK_BUDGET_MS: u64 = 400;

/// Process identity, including a start token that distinguishes a reused pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: i32,
    pub start_token: u64,
}

/// The window and element that must still hold keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusTarget {
    pub process: ProcessIdentity,
    pub window_id: u32,
    pub element_id: u64,
}

/// Why process-directed keyboard delivery stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundKeyboardError {
    /// The Accessibility permission was revoked before or during delivery.
    PermissionRevoked {
        setting: &'static str,
        delivered_chunks: usize,
        total_chunks: usize,
    },
    /// The target process is gone or its start token no longer matches.
    ProcessExited {
        pid: i32,
        delivered_chunks: usize,
        total_chunks: usize,
    },
    /// The application's focused window is not the requested target window.
    WindowMismatch {
        expected_window_id: u32,
        actual_window_id: Option<u32>,
        delivered_chunks: usize,
        total_chunks: usize,
    },
    /// The target element stopped holding focus inside the target window.
    FocusLost {
        delivered_chunks: usize,
        total_chunks: usize,
    },
    /// The text payload exceeds [`MAX_TEXT_UTF16`] UTF-16 code units.
    TextTooLarge,
    /// The remaining deadline cannot cover the planned chunks.
    DeadlineExceeded {
        delivered_chunks: usize,
        total_chunks: usize,
        required_ms: u64,
        remaining_ms: u64,
    },
    /// The PID-targeted sink rejected a chunk or chord.
    SinkFailed {
        reason: String,
        delivered_chunks: usize,
        total_chunks: usize,
    },
}

impl BackgroundKeyboardError {
    /// The delivered chunk prefix and planned total carried by this failure.
    ///
    /// Returns `None` only for [`BackgroundKeyboardError::TextTooLarge`], which
    /// fails before a chunk plan exists.
    pub fn delivered_prefix(&self) -> Option<(usize, usize)> {
        match self {
            Self::PermissionRevoked {
                delivered_chunks,
                total_chunks,
                ..
            }
            | Self::ProcessExited {
                delivered_chunks,
                total_chunks,
                ..
            }
            | Self::WindowMismatch {
                delivered_chunks,
                total_chunks,
                ..
            }
            | Self::FocusLost {
                delivered_chunks,
                total_chunks,
            }
            | Self::DeadlineExceeded {
                delivered_chunks,
                total_chunks,
                ..
            }
            | Self::SinkFailed {
                delivered_chunks,
                total_chunks,
                ..
            } => Some((*delivered_chunks, *total_chunks)),
            Self::TextTooLarge => None,
        }
    }
}

impl fmt::Display for BackgroundKeyboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionRevoked {
                setting,
                delivered_chunks,
                total_chunks,
            } => write!(
                f,
                "{setting} permission is no longer granted: {delivered_chunks} of {total_chunks} chunks delivered"
            ),
            Self::ProcessExited {
                pid,
                delivered_chunks,
                total_chunks,
            } => write!(
                f,
                "Process {pid} exited before PID-targeted keyboard delivery completed: {delivered_chunks} of {total_chunks} chunks delivered"
            ),
            Self::WindowMismatch {
                expected_window_id,
                actual_window_id,
                delivered_chunks,
                total_chunks,
            } => write!(
                f,
                "Focused window changed: expected {expected_window_id}, actual {actual_window_id:?} with {delivered_chunks} of {total_chunks} chunks delivered"
            ),
            Self::FocusLost {
                delivered_chunks,
                total_chunks,
            } => write!(
                f,
                "Target element lost keyboard focus after {delivered_chunks} of {total_chunks} chunks"
            ),
            Self::TextTooLarge => write!(f, "Text input must not exceed {MAX_TEXT_UTF16} UTF-16 code units"),
            Self::DeadlineExceeded {
                delivered_chunks,
                total_chunks,
                required_ms,
                remaining_ms,
            } => write!(
                f,
                "Text cannot be delivered within the remaining deadline: {delivered_chunks} of {total_chunks} chunks delivered, {required_ms} ms required, {remaining_ms} ms remaining"
            ),
            Self::SinkFailed {
                reason,
                delivered_chunks,
                total_chunks,
            } => write!(
                f,
                "PID-targeted keyboard sink failed after {delivered_chunks} of {total_chunks} chunks: {reason}"
            ),
        }
    }
}

impl std::error::Error for BackgroundKeyboardError {}

/// What a completed guarded text delivery actually sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundDeliveryReport {
    pub delivered_chunks: usize,
    pub total_chunks: usize,
    pub target_pid: i32,
    pub target_window_id: u32,
}

/// Live host checks performed before every process-directed keyboard step.
pub trait FocusGuard {
    /// Whether Accessibility permission is currently granted.
    fn accessibility_granted(&self) -> bool;
    /// Whether `identity` still names the same live process instance.
    fn process_alive(&self, identity: ProcessIdentity) -> bool;
    /// The focused window and element of `pid`'s application, when focused.
    fn focused_window_and_element(&self, pid: i32) -> Option<(u32, u64)>;
}

/// Process-directed key event sink. Implementations post only to `pid` and
/// never activate the application or touch the user's foreground focus.
pub trait PidKeySink {
    fn send_utf16_chunk(&mut self, pid: i32, chunk: &[u16]) -> Result<(), String>;
    fn send_key_chord(&mut self, pid: i32, chord: &[String]) -> Result<(), String>;
}

/// Whether `target` is the element its application reports as its keyboard
/// focus. The application does not have to be active.
pub fn holds_focus(guard: &impl FocusGuard, target: FocusTarget) -> Result<bool, BackgroundKeyboardError> {
    if !guard.accessibility_granted() {
        return Err(BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: 0,
        });
    }
    if target.process.pid <= 0 || !guard.process_alive(target.process) {
        return Ok(false);
    }
    Ok(guard.focused_window_and_element(target.process.pid) == Some((target.window_id, target.element_id)))
}

/// Distinguishes a changed window from a changed or missing focused element.
///
/// A missing focused window/element (`None`) is reported as focus loss, while
/// a different window is reported as a window mismatch.
fn verify_focus(
    guard: &impl FocusGuard,
    target: FocusTarget,
    delivered_chunks: usize,
    total_chunks: usize,
) -> Result<(), BackgroundKeyboardError> {
    let Some((actual_window_id, actual_element_id)) = guard.focused_window_and_element(target.process.pid) else {
        return Err(BackgroundKeyboardError::FocusLost {
            delivered_chunks,
            total_chunks,
        });
    };
    if actual_window_id != target.window_id {
        return Err(BackgroundKeyboardError::WindowMismatch {
            expected_window_id: target.window_id,
            actual_window_id: Some(actual_window_id),
            delivered_chunks,
            total_chunks,
        });
    }
    if actual_element_id != target.element_id {
        return Err(BackgroundKeyboardError::FocusLost {
            delivered_chunks,
            total_chunks,
        });
    }
    Ok(())
}

/// Types `text` into `target`, re-checking permission, process liveness, and
/// the focused window and element before every chunk.
pub fn type_text_guarded(
    guard: &impl FocusGuard,
    sink: &mut impl PidKeySink,
    target: FocusTarget,
    text: &str,
    remaining_ms: u64,
) -> Result<BackgroundDeliveryReport, BackgroundKeyboardError> {
    if !guard.accessibility_granted() {
        return Err(BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: planned_chunk_count(text).unwrap_or(0),
        });
    }
    let total_chunks = preflight_text(text, remaining_ms)?;
    let chunks = text_chunks(text)?;
    let pid = target.process.pid;
    let mut delivered_chunks = 0_usize;
    for chunk in &chunks {
        if !guard.accessibility_granted() {
            return Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks,
                total_chunks,
            });
        }
        if pid <= 0 || !guard.process_alive(target.process) {
            return Err(BackgroundKeyboardError::ProcessExited {
                pid,
                delivered_chunks,
                total_chunks,
            });
        }
        verify_focus(guard, target, delivered_chunks, total_chunks)?;
        if let Err(reason) = sink.send_utf16_chunk(pid, chunk) {
            return Err(BackgroundKeyboardError::SinkFailed {
                reason,
                delivered_chunks,
                total_chunks,
            });
        }
        delivered_chunks += 1;
    }
    Ok(BackgroundDeliveryReport {
        delivered_chunks,
        total_chunks,
        target_pid: pid,
        target_window_id: target.window_id,
    })
}

/// Sends `chord` to `target`, which must still hold keyboard focus.
pub fn press_chord_guarded(
    guard: &impl FocusGuard,
    sink: &mut impl PidKeySink,
    target: FocusTarget,
    chord: &[String],
) -> Result<(), BackgroundKeyboardError> {
    if !guard.accessibility_granted() {
        return Err(BackgroundKeyboardError::PermissionRevoked {
            setting: "Accessibility",
            delivered_chunks: 0,
            total_chunks: 1,
        });
    }
    let pid = target.process.pid;
    if pid <= 0 || !guard.process_alive(target.process) {
        return Err(BackgroundKeyboardError::ProcessExited {
            pid,
            delivered_chunks: 0,
            total_chunks: 1,
        });
    }
    verify_focus(guard, target, 0, 1)?;
    sink.send_key_chord(pid, chord)
        .map_err(|reason| BackgroundKeyboardError::SinkFailed {
            reason,
            delivered_chunks: 0,
            total_chunks: 1,
        })
}

/// Number of Unicode key-event chunks `text` will be split into, rejecting a
/// payload above [`MAX_TEXT_UTF16`] UTF-16 code units.
pub fn planned_chunk_count(text: &str) -> Result<usize, BackgroundKeyboardError> {
    let mut units = 0_usize;
    let mut chunks = 0_usize;
    let mut current = 0_usize;
    for character in text.chars() {
        let encoded = character.len_utf16();
        units = units
            .checked_add(encoded)
            .ok_or(BackgroundKeyboardError::TextTooLarge)?;
        if units > MAX_TEXT_UTF16 {
            return Err(BackgroundKeyboardError::TextTooLarge);
        }
        if current > 0 && current + encoded > TEXT_CHUNK_UTF16 {
            chunks += 1;
            current = 0;
        }
        current += encoded;
    }
    Ok(chunks + usize::from(current > 0))
}

/// Splits `text` into UTF-16 chunks of at most [`TEXT_CHUNK_UTF16`] units
/// without ever splitting a surrogate pair.
pub fn text_chunks(text: &str) -> Result<Vec<Vec<u16>>, BackgroundKeyboardError> {
    let _ = planned_chunk_count(text)?;
    let mut chunks = Vec::new();
    let mut current = Vec::with_capacity(TEXT_CHUNK_UTF16);
    for character in text.chars() {
        let mut encoded = [0_u16; 2];
        let encoded = character.encode_utf16(&mut encoded);
        if !current.is_empty() && current.len() + encoded.len() > TEXT_CHUNK_UTF16 {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(encoded);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

/// Rejects payloads that are too large or cannot fit the remaining deadline
/// before any key event is prepared.
pub fn preflight_text(text: &str, remaining_ms: u64) -> Result<usize, BackgroundKeyboardError> {
    let total_chunks = planned_chunk_count(text)?;
    let required_ms = u64::try_from(total_chunks)
        .ok()
        .and_then(|chunks| chunks.checked_mul(TEXT_CHUNK_BUDGET_MS))
        .ok_or(BackgroundKeyboardError::TextTooLarge)?;
    if required_ms > remaining_ms {
        return Err(BackgroundKeyboardError::DeadlineExceeded {
            delivered_chunks: 0,
            total_chunks,
            required_ms,
            remaining_ms,
        });
    }
    Ok(total_chunks)
}

// `CGEvent::post_to_pid` is gated behind core-graphics' optional `elcapitan`
// feature, which the workspace dependency does not enable. Declare the same
// CoreGraphics entry point directly, as `src/desktop/macos.rs` does for other
// feature-gated CoreGraphics functions.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn CGEventPostToPid(pid: i32, event: CGEventRef);
}

/// Process-directed Quartz keyboard sink. Events are posted only to the
/// target pid; the application is not activated and the user's foreground
/// keyboard focus is not touched.
// UNTESTED: requires live macOS WindowServer and Accessibility permission
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct QuartzPidKeySink;

/// Delay between chord key-event steps, matching `keyboard_event.rs:8`.
#[cfg(target_os = "macos")]
const KEY_SETTLE: std::time::Duration = std::time::Duration::from_millis(4);

#[cfg(target_os = "macos")]
use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, KeyCode};
#[cfg(target_os = "macos")]
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
#[cfg(target_os = "macos")]
use core_graphics::sys::CGEventRef;
#[cfg(target_os = "macos")]
use foreign_types::ForeignType;

#[cfg(target_os = "macos")]
impl QuartzPidKeySink {
    pub fn new() -> Self {
        Self
    }

    fn event_source() -> Result<CGEventSource, String> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|()| "Failed to create keyboard CGEventSource".to_owned())
    }

    fn post_to_pid(pid: i32, event: &CGEvent) {
        // SAFETY: `event.as_ptr()` is a live, non-null CGEventRef owned by
        // `event`; `CGEventPostToPid` only reads it for this call.
        unsafe { CGEventPostToPid(pid, event.as_ptr()) };
    }

    fn send_unicode_chunk(pid: i32, chunk: &[u16]) -> Result<(), String> {
        let source = Self::event_source()?;
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)
            .map_err(|()| "CGEvent::new_keyboard_event failed".to_owned())?;
        down.set_flags(CGEventFlags::empty());
        down.set_string_from_utf16_unchecked(chunk);
        let up = CGEvent::new_keyboard_event(source, 0, false)
            .map_err(|()| "CGEvent::new_keyboard_event failed".to_owned())?;
        up.set_flags(CGEventFlags::empty());
        Self::post_to_pid(pid, &down);
        Self::post_to_pid(pid, &up);
        Ok(())
    }

    fn send_chord(pid: i32, chord: &[String]) -> Result<(), String> {
        let keys = parse_chord(chord)?;
        let source = Self::event_source()?;
        let mut flags = CGEventFlags::empty();
        let mut downs = Vec::with_capacity(keys.len());
        for key in &keys {
            if let Some(flag) = key.modifier {
                flags |= flag;
            }
            let event = CGEvent::new_keyboard_event(source.clone(), key.code, true)
                .map_err(|()| "CGEvent::new_keyboard_event failed".to_owned())?;
            if key.modifier.is_some() {
                event.set_type(CGEventType::FlagsChanged);
            }
            event.set_flags(flags);
            downs.push(event);
        }
        let mut ups = Vec::with_capacity(keys.len());
        for key in keys.iter().rev() {
            if let Some(flag) = key.modifier {
                flags &= !flag;
            }
            let event = CGEvent::new_keyboard_event(source.clone(), key.code, false)
                .map_err(|()| "CGEvent::new_keyboard_event failed".to_owned())?;
            if key.modifier.is_some() {
                event.set_type(CGEventType::FlagsChanged);
            }
            event.set_flags(flags);
            ups.push(event);
        }
        for event in &downs {
            Self::post_to_pid(pid, event);
        }
        std::thread::sleep(KEY_SETTLE);
        for (index, event) in ups.iter().enumerate() {
            if index > 0 {
                std::thread::sleep(KEY_SETTLE);
            }
            Self::post_to_pid(pid, event);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl PidKeySink for QuartzPidKeySink {
    fn send_utf16_chunk(&mut self, pid: i32, chunk: &[u16]) -> Result<(), String> {
        if pid <= 0 {
            return Err(format!("Invalid target pid: {pid}"));
        }
        Self::send_unicode_chunk(pid, chunk)
    }

    fn send_key_chord(&mut self, pid: i32, chord: &[String]) -> Result<(), String> {
        if pid <= 0 {
            return Err(format!("Invalid target pid: {pid}"));
        }
        Self::send_chord(pid, chord)
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChordKey {
    code: u16,
    modifier: Option<CGEventFlags>,
}

#[cfg(target_os = "macos")]
fn parse_chord(chord: &[String]) -> Result<Vec<ChordKey>, String> {
    if chord.is_empty() {
        return Err("Key chord must not be empty".to_owned());
    }
    chord
        .iter()
        .map(|name| {
            let code = key_code(name).ok_or_else(|| format!("Unknown key: '{name}'"))?;
            Ok(ChordKey {
                code,
                modifier: modifier_flag(name),
            })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn key_code(name: &str) -> Option<u16> {
    let lower = name.to_ascii_lowercase();
    if lower.len() == 1 && lower != "\0" {
        // ANSI positions from Carbon Events.h, matching `MacDesktop::keycode`.
        const ANSI: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
        if let Some(code) = ANSI.find(lower.as_str()) {
            return u16::try_from(code).ok();
        }
    }
    let code = match lower.as_str() {
        "cmd" | "command" | "meta" | "super" | "win" => KeyCode::COMMAND,
        "shift" => KeyCode::SHIFT,
        "option" | "alt" => KeyCode::OPTION,
        "ctrl" | "control" => KeyCode::CONTROL,
        "fn" => KeyCode::FUNCTION,
        "return" | "enter" => KeyCode::RETURN,
        "space" | " " => KeyCode::SPACE,
        "tab" => KeyCode::TAB,
        "backspace" => KeyCode::DELETE,
        "delete" | "del" => KeyCode::FORWARD_DELETE,
        "esc" | "escape" => KeyCode::ESCAPE,
        "home" => KeyCode::HOME,
        "end" => KeyCode::END,
        "pageup" | "page_up" => KeyCode::PAGE_UP,
        "pagedown" | "page_down" => KeyCode::PAGE_DOWN,
        "up" | "arrowup" => KeyCode::UP_ARROW,
        "down" | "arrowdown" => KeyCode::DOWN_ARROW,
        "left" | "arrowleft" => KeyCode::LEFT_ARROW,
        "right" | "arrowright" => KeyCode::RIGHT_ARROW,
        "`" => KeyCode::ANSI_GRAVE,
        "f1" => KeyCode::F1,
        "f2" => KeyCode::F2,
        "f3" => KeyCode::F3,
        "f4" => KeyCode::F4,
        "f5" => KeyCode::F5,
        "f6" => KeyCode::F6,
        "f7" => KeyCode::F7,
        "f8" => KeyCode::F8,
        "f9" => KeyCode::F9,
        "f10" => KeyCode::F10,
        "f11" => KeyCode::F11,
        "f12" => KeyCode::F12,
        _ => return None,
    };
    Some(code)
}

#[cfg(target_os = "macos")]
fn modifier_flag(name: &str) -> Option<CGEventFlags> {
    match name.to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "win" => Some(CGEventFlags::CGEventFlagCommand),
        "shift" => Some(CGEventFlags::CGEventFlagShift),
        "option" | "alt" => Some(CGEventFlags::CGEventFlagAlternate),
        "ctrl" | "control" => Some(CGEventFlags::CGEventFlagControl),
        "fn" => Some(CGEventFlags::CGEventFlagSecondaryFn),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    fn target() -> FocusTarget {
        FocusTarget {
            process: ProcessIdentity {
                pid: 4242,
                start_token: 77,
            },
            window_id: 0x1111,
            element_id: 0x2222,
        }
    }

    fn focus_of(target: FocusTarget) -> Option<(u32, u64)> {
        Some((target.window_id, target.element_id))
    }

    fn next_bool(queue: &RefCell<VecDeque<bool>>) -> bool {
        let mut queue = queue.borrow_mut();
        if queue.len() > 1
            && let Some(value) = queue.pop_front()
        {
            return value;
        }
        queue.front().copied().unwrap_or(false)
    }

    fn next_focus(queue: &RefCell<VecDeque<Option<(u32, u64)>>>) -> Option<(u32, u64)> {
        let mut queue = queue.borrow_mut();
        if queue.len() > 1
            && let Some(value) = queue.pop_front()
        {
            return value;
        }
        queue.front().copied().flatten()
    }

    struct MockGuard {
        granted: RefCell<VecDeque<bool>>,
        alive: RefCell<VecDeque<bool>>,
        focus: RefCell<VecDeque<Option<(u32, u64)>>>,
        access_reads: Cell<usize>,
        alive_reads: Cell<usize>,
        focus_reads: Cell<usize>,
        last_identity: Cell<Option<ProcessIdentity>>,
        last_focus_pid: Cell<Option<i32>>,
    }

    impl MockGuard {
        fn new(focus: Option<(u32, u64)>) -> Self {
            Self {
                granted: RefCell::new(VecDeque::from([true])),
                alive: RefCell::new(VecDeque::from([true])),
                focus: RefCell::new(VecDeque::from([focus])),
                access_reads: Cell::new(0),
                alive_reads: Cell::new(0),
                focus_reads: Cell::new(0),
                last_identity: Cell::new(None),
                last_focus_pid: Cell::new(None),
            }
        }

        fn with_granted(self, values: impl IntoIterator<Item = bool>) -> Self {
            *self.granted.borrow_mut() = values.into_iter().collect();
            self
        }

        fn with_alive(self, values: impl IntoIterator<Item = bool>) -> Self {
            *self.alive.borrow_mut() = values.into_iter().collect();
            self
        }

        fn with_focus(self, values: impl IntoIterator<Item = Option<(u32, u64)>>) -> Self {
            *self.focus.borrow_mut() = values.into_iter().collect();
            self
        }
    }

    impl FocusGuard for MockGuard {
        fn accessibility_granted(&self) -> bool {
            self.access_reads.set(self.access_reads.get() + 1);
            next_bool(&self.granted)
        }

        fn process_alive(&self, identity: ProcessIdentity) -> bool {
            self.alive_reads.set(self.alive_reads.get() + 1);
            self.last_identity.set(Some(identity));
            next_bool(&self.alive)
        }

        fn focused_window_and_element(&self, pid: i32) -> Option<(u32, u64)> {
            self.focus_reads.set(self.focus_reads.get() + 1);
            self.last_focus_pid.set(Some(pid));
            next_focus(&self.focus)
        }
    }

    struct RecordingSink {
        chunks: Vec<(i32, Vec<u16>)>,
        chords: Vec<(i32, Vec<String>)>,
        chunk_attempts: usize,
        chord_attempts: usize,
        fail_chunk_at: Option<usize>,
        fail_chord: bool,
        reason: &'static str,
    }

    impl Default for RecordingSink {
        fn default() -> Self {
            Self {
                chunks: Vec::new(),
                chords: Vec::new(),
                chunk_attempts: 0,
                chord_attempts: 0,
                fail_chunk_at: None,
                fail_chord: false,
                reason: "sink rejected input",
            }
        }
    }

    impl RecordingSink {
        fn failing_chunk(at: usize) -> Self {
            Self {
                fail_chunk_at: Some(at),
                reason: "chunk rejected by sink",
                ..Self::default()
            }
        }

        fn failing_chord() -> Self {
            Self {
                fail_chord: true,
                reason: "chord rejected by sink",
                ..Self::default()
            }
        }
    }

    impl PidKeySink for RecordingSink {
        fn send_utf16_chunk(&mut self, pid: i32, chunk: &[u16]) -> Result<(), String> {
            self.chunk_attempts += 1;
            if self.fail_chunk_at == Some(self.chunk_attempts) {
                return Err(self.reason.to_owned());
            }
            self.chunks.push((pid, chunk.to_vec()));
            Ok(())
        }

        fn send_key_chord(&mut self, pid: i32, chord: &[String]) -> Result<(), String> {
            self.chord_attempts += 1;
            if self.fail_chord {
                return Err(self.reason.to_owned());
            }
            self.chords.push((pid, chord.to_vec()));
            Ok(())
        }
    }

    fn assert_chunks_roundtrip(chunks: &[Vec<u16>], expected: &str) {
        for chunk in chunks {
            assert!(!chunk.is_empty(), "chunks must never be empty");
            assert!(
                chunk.len() <= TEXT_CHUNK_UTF16,
                "chunk of {} units exceeds limit",
                chunk.len()
            );
            let first = chunk.first().copied().unwrap_or(0);
            let last = chunk.last().copied().unwrap_or(0);
            assert!(!(0xDC00..=0xDFFF).contains(&first), "chunk starts with a low surrogate");
            assert!(!(0xD800..=0xDBFF).contains(&last), "chunk ends with a high surrogate");
        }
        let units: Vec<u16> = chunks.iter().flat_map(|chunk| chunk.iter().copied()).collect();
        let roundtrip = String::from_utf16(&units).expect("chunks must form valid UTF-16");
        assert_eq!(roundtrip, expected);
    }

    #[test]
    fn text_chunks_start_new_chunk_before_a_surrogate_pair_at_31_units() {
        let text = format!("{}😀tail", "a".repeat(TEXT_CHUNK_UTF16 - 1));
        let chunks = text_chunks(&text).expect("text fits chunking limits");

        assert_eq!(planned_chunk_count(&text), Ok(chunks.len()));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 31);
        assert!(chunks[0].iter().all(|&unit| unit == u16::from(b'a')));
        assert_eq!(chunks[1][0..2], [0xD83D, 0xDE00], "😀 surrogate pair");
        assert_eq!(chunks[1].len(), 6);
        assert_chunks_roundtrip(&chunks, &text);
    }

    #[test]
    fn text_chunks_fit_a_surrogate_pair_into_exactly_32_units() {
        let text = format!("{}😀b", "a".repeat(TEXT_CHUNK_UTF16 - 2));
        let chunks = text_chunks(&text).expect("text fits chunking limits");

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), TEXT_CHUNK_UTF16);
        assert_eq!(chunks[0][30..32], [0xD83D, 0xDE00]);
        assert_eq!(chunks[1], vec![u16::from(b'b')]);
        assert_chunks_roundtrip(&chunks, &text);
    }

    #[test]
    fn text_chunks_preserve_unicode_without_splitting_surrogates() {
        let text = format!("{}😀tail", "a".repeat(TEXT_CHUNK_UTF16 - 1));
        let chunks = text_chunks(&text).expect("text fits chunking limits");
        assert_chunks_roundtrip(&chunks, &text);
    }

    #[test]
    fn text_chunks_boundaries_for_ascii_and_surrogate_only_text() {
        let cases = [
            (String::new(), 0_usize),
            ("a".repeat(TEXT_CHUNK_UTF16), 1),
            ("a".repeat(TEXT_CHUNK_UTF16 + 1), 2),
            ("😀".repeat(TEXT_CHUNK_UTF16 / 2), 1),
            ("😀".repeat(TEXT_CHUNK_UTF16 / 2 + 1), 2),
            ("a🦀b".to_string(), 1),
        ];
        for (text, expected_chunks) in cases {
            let chunks = text_chunks(&text).expect("text fits chunking limits");
            assert_eq!(chunks.len(), expected_chunks, "text length {}", text.len());
            assert_eq!(planned_chunk_count(&text), Ok(expected_chunks));
            assert_chunks_roundtrip(&chunks, &text);
        }
        assert_eq!(text_chunks("").expect("empty text is valid"), Vec::<Vec<u16>>::new());
        assert_eq!(planned_chunk_count(""), Ok(0));
    }

    #[test]
    fn oversized_text_is_rejected_before_input() {
        let oversized = "x".repeat(MAX_TEXT_UTF16 + 1);
        assert_eq!(
            planned_chunk_count(&oversized),
            Err(BackgroundKeyboardError::TextTooLarge)
        );
        assert_eq!(text_chunks(&oversized), Err(BackgroundKeyboardError::TextTooLarge));
        assert_eq!(
            preflight_text(&oversized, u64::MAX),
            Err(BackgroundKeyboardError::TextTooLarge)
        );

        let surrogate_heavy = "😀".repeat(MAX_TEXT_UTF16 / 2 + 1);
        assert!(surrogate_heavy.encode_utf16().count() > MAX_TEXT_UTF16);
        assert_eq!(
            planned_chunk_count(&surrogate_heavy),
            Err(BackgroundKeyboardError::TextTooLarge)
        );
        assert_eq!(
            text_chunks(&surrogate_heavy),
            Err(BackgroundKeyboardError::TextTooLarge)
        );
    }

    #[test]
    fn text_at_the_exact_utf16_limit_is_accepted() {
        let largest = "x".repeat(MAX_TEXT_UTF16);
        assert_eq!(planned_chunk_count(&largest), Ok(MAX_TEXT_UTF16 / TEXT_CHUNK_UTF16));
        let required = TEXT_CHUNK_BUDGET_MS * (MAX_TEXT_UTF16 / TEXT_CHUNK_UTF16) as u64;
        assert_eq!(
            preflight_text(&largest, required),
            Ok(MAX_TEXT_UTF16 / TEXT_CHUNK_UTF16)
        );
        assert_eq!(
            preflight_text(&largest, required - 1),
            Err(BackgroundKeyboardError::DeadlineExceeded {
                delivered_chunks: 0,
                total_chunks: MAX_TEXT_UTF16 / TEXT_CHUNK_UTF16,
                required_ms: required,
                remaining_ms: required - 1,
            })
        );
    }

    #[test]
    fn preflight_rejects_impossible_deadline_with_exact_plan() {
        assert_eq!(
            preflight_text("payload", TEXT_CHUNK_BUDGET_MS - 1),
            Err(BackgroundKeyboardError::DeadlineExceeded {
                delivered_chunks: 0,
                total_chunks: 1,
                required_ms: TEXT_CHUNK_BUDGET_MS,
                remaining_ms: TEXT_CHUNK_BUDGET_MS - 1,
            })
        );
        assert_eq!(preflight_text("payload", TEXT_CHUNK_BUDGET_MS), Ok(1));

        let two_chunks = "a".repeat(TEXT_CHUNK_UTF16 + 1);
        assert_eq!(preflight_text(&two_chunks, 2 * TEXT_CHUNK_BUDGET_MS), Ok(2));
        assert_eq!(
            preflight_text(&two_chunks, 2 * TEXT_CHUNK_BUDGET_MS - 1),
            Err(BackgroundKeyboardError::DeadlineExceeded {
                delivered_chunks: 0,
                total_chunks: 2,
                required_ms: 2 * TEXT_CHUNK_BUDGET_MS,
                remaining_ms: 2 * TEXT_CHUNK_BUDGET_MS - 1,
            })
        );
    }

    #[test]
    fn holds_focus_requires_granted_permission_alive_process_and_exact_target() {
        let target = target();
        let guard = MockGuard::new(focus_of(target));
        assert_eq!(holds_focus(&guard, target), Ok(true));
        assert_eq!(guard.focus_reads.get(), 1);
        assert_eq!(guard.last_focus_pid.get(), Some(target.process.pid));

        let wrong_window = MockGuard::new(Some((target.window_id + 1, target.element_id)));
        assert_eq!(holds_focus(&wrong_window, target), Ok(false));

        let wrong_element = MockGuard::new(Some((target.window_id, target.element_id + 1)));
        assert_eq!(holds_focus(&wrong_element, target), Ok(false));

        let no_focus = MockGuard::new(None);
        assert_eq!(holds_focus(&no_focus, target), Ok(false));

        let revoked = MockGuard::new(focus_of(target)).with_granted([false]);
        let error = holds_focus(&revoked, target).expect_err("revoked permission must fail");
        assert_eq!(
            error,
            BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 0,
            }
        );
        assert_eq!(error.delivered_prefix(), Some((0, 0)));
        assert_eq!(revoked.focus_reads.get(), 0);
    }

    #[test]
    fn holds_focus_refuses_invalid_pid_and_exited_process_without_reading_focus() {
        let target = target();
        for pid in [0, -7] {
            let guard = MockGuard::new(focus_of(target));
            let invalid = FocusTarget {
                process: ProcessIdentity {
                    pid,
                    start_token: target.process.start_token,
                },
                ..target
            };
            assert_eq!(holds_focus(&guard, invalid), Ok(false));
            assert_eq!(guard.alive_reads.get(), 0);
            assert_eq!(guard.focus_reads.get(), 0);
        }

        let exited = MockGuard::new(focus_of(target)).with_alive([false]);
        assert_eq!(holds_focus(&exited, target), Ok(false));
        assert_eq!(exited.alive_reads.get(), 1);
        assert_eq!(exited.focus_reads.get(), 0);
    }

    #[test]
    fn type_text_delivers_all_chunks_and_reports_totals() {
        let text = format!("{}😀{}", "a".repeat(31), "b".repeat(38));
        let expected_chunks = text_chunks(&text).expect("text fits chunking limits");
        assert_eq!(expected_chunks.len(), 3);
        let target = target();
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::default();

        let report = type_text_guarded(&guard, &mut sink, target, &text, 3 * TEXT_CHUNK_BUDGET_MS)
            .expect("guarded delivery succeeds");

        assert_eq!(
            report,
            BackgroundDeliveryReport {
                delivered_chunks: 3,
                total_chunks: 3,
                target_pid: target.process.pid,
                target_window_id: target.window_id,
            }
        );
        assert_eq!(sink.chunk_attempts, 3);
        assert_eq!(
            sink.chunks.iter().map(|(_, chunk)| chunk.clone()).collect::<Vec<_>>(),
            expected_chunks
        );
        assert!(sink.chunks.iter().all(|(pid, _)| *pid == target.process.pid));
        assert_eq!(guard.access_reads.get(), 4, "initial check plus one per chunk");
        assert_eq!(guard.alive_reads.get(), 3);
        assert_eq!(guard.focus_reads.get(), 3, "focus re-verified before every chunk");
        assert_eq!(guard.last_identity.get(), Some(target.process));
        assert_eq!(guard.last_focus_pid.get(), Some(target.process.pid));
        assert_chunks_roundtrip(
            &sink.chunks.iter().map(|(_, chunk)| chunk.clone()).collect::<Vec<_>>(),
            &text,
        );
    }

    #[test]
    fn empty_text_preflights_and_delivers_zero_chunks() {
        let target = target();
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::default();

        let report = type_text_guarded(&guard, &mut sink, target, "", 0).expect("empty text needs no budget");

        assert_eq!(
            report,
            BackgroundDeliveryReport {
                delivered_chunks: 0,
                total_chunks: 0,
                target_pid: target.process.pid,
                target_window_id: target.window_id,
            }
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 0);

        let revoked = MockGuard::new(focus_of(target)).with_granted([false]);
        assert_eq!(
            type_text_guarded(&revoked, &mut sink, target, "", 0),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 0,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
    }

    #[test]
    fn type_text_preflight_errors_send_nothing() {
        let target = target();
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::default();

        let oversized = "x".repeat(MAX_TEXT_UTF16 + 1);
        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &oversized, u64::MAX),
            Err(BackgroundKeyboardError::TextTooLarge)
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 0);

        let two_chunks = "a".repeat(TEXT_CHUNK_UTF16 + 1);
        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &two_chunks, 100),
            Err(BackgroundKeyboardError::DeadlineExceeded {
                delivered_chunks: 0,
                total_chunks: 2,
                required_ms: 2 * TEXT_CHUNK_BUDGET_MS,
                remaining_ms: 100,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 0);

        let revoked = MockGuard::new(focus_of(target)).with_granted([false]);
        assert_eq!(
            type_text_guarded(&revoked, &mut sink, target, &oversized, u64::MAX),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 0,
            })
        );
        assert_eq!(
            type_text_guarded(&revoked, &mut sink, target, &two_chunks, 100),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 2,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
    }

    #[test]
    fn type_text_stops_on_mid_stream_element_focus_drift() {
        let target = target();
        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        let guard = MockGuard::new(focus_of(target)).with_focus([
            Some((target.window_id, target.element_id)),
            Some((target.window_id, target.element_id)),
            Some((target.window_id, target.element_id + 9)),
        ]);
        let mut sink = RecordingSink::default();

        let error = type_text_guarded(&guard, &mut sink, target, &text, u64::MAX).expect_err("focus drift must abort");
        assert_eq!(
            error,
            BackgroundKeyboardError::FocusLost {
                delivered_chunks: 2,
                total_chunks: 3,
            }
        );
        assert_eq!(sink.chunk_attempts, 2, "third chunk must not reach the sink");
        assert_eq!(sink.chunks.len(), 2);
        assert_eq!(guard.focus_reads.get(), 3);
    }

    #[test]
    fn type_text_stops_when_focus_disappears_mid_stream() {
        let target = target();
        let text = "a".repeat(TEXT_CHUNK_UTF16 + 1);
        let guard = MockGuard::new(focus_of(target)).with_focus([Some((target.window_id, target.element_id)), None]);
        let mut sink = RecordingSink::default();

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::FocusLost {
                delivered_chunks: 1,
                total_chunks: 2,
            })
        );
        assert_eq!(sink.chunk_attempts, 1);
        assert_eq!(sink.chunks.len(), 1);
    }

    #[test]
    fn type_text_stops_on_wrong_window_before_first_chunk() {
        let target = target();
        let wrong_window = target.window_id + 55;
        let guard = MockGuard::new(Some((wrong_window, target.element_id)));
        let mut sink = RecordingSink::default();

        let error =
            type_text_guarded(&guard, &mut sink, target, "hello", u64::MAX).expect_err("wrong window must abort");
        assert_eq!(
            error,
            BackgroundKeyboardError::WindowMismatch {
                expected_window_id: target.window_id,
                actual_window_id: Some(wrong_window),
                delivered_chunks: 0,
                total_chunks: 1,
            }
        );
        assert_eq!(error.delivered_prefix(), Some((0, 1)));
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 1);
    }

    #[test]
    fn type_text_stops_on_wrong_window_mid_stream() {
        let target = target();
        let wrong_window = target.window_id + 55;
        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        let guard = MockGuard::new(focus_of(target)).with_focus([
            Some((target.window_id, target.element_id)),
            Some((wrong_window, target.element_id)),
        ]);
        let mut sink = RecordingSink::default();

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::WindowMismatch {
                expected_window_id: target.window_id,
                actual_window_id: Some(wrong_window),
                delivered_chunks: 1,
                total_chunks: 3,
            })
        );
        assert_eq!(sink.chunks.len(), 1);
        assert_eq!(sink.chunk_attempts, 1);
    }

    #[test]
    fn type_text_stops_on_permission_revocation_before_first_chunk() {
        let target = target();
        let guard = MockGuard::new(focus_of(target)).with_granted([true, false]);
        let mut sink = RecordingSink::default();

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, "hello", u64::MAX),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 1,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 0);
        assert_eq!(guard.access_reads.get(), 2);

        let revoked_upfront = MockGuard::new(focus_of(target)).with_granted([false]);
        assert_eq!(
            type_text_guarded(&revoked_upfront, &mut sink, target, "hello", u64::MAX),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 0,
                total_chunks: 1,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(revoked_upfront.focus_reads.get(), 0);
        assert_eq!(revoked_upfront.alive_reads.get(), 0);
    }

    #[test]
    fn type_text_stops_on_permission_revocation_mid_stream() {
        let target = target();
        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        let guard = MockGuard::new(focus_of(target)).with_granted([true, true, false]);
        let mut sink = RecordingSink::default();

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 1,
                total_chunks: 3,
            })
        );
        assert_eq!(sink.chunk_attempts, 1);
        assert_eq!(sink.chunks.len(), 1);
        assert_eq!(guard.access_reads.get(), 3);
        assert_eq!(guard.focus_reads.get(), 1);
    }

    #[test]
    fn type_text_stops_on_process_exit() {
        let target = target();
        let guard = MockGuard::new(focus_of(target)).with_alive([false]);
        let mut sink = RecordingSink::default();

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, "hello", u64::MAX),
            Err(BackgroundKeyboardError::ProcessExited {
                pid: target.process.pid,
                delivered_chunks: 0,
                total_chunks: 1,
            })
        );
        assert_eq!(sink.chunk_attempts, 0);
        assert_eq!(guard.focus_reads.get(), 0);

        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        let mid_exit = MockGuard::new(focus_of(target)).with_alive([true, false]);
        assert_eq!(
            type_text_guarded(&mid_exit, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::ProcessExited {
                pid: target.process.pid,
                delivered_chunks: 1,
                total_chunks: 3,
            })
        );
        assert_eq!(sink.chunk_attempts, 1);
        assert_eq!(sink.chunks.len(), 1);
        assert_eq!(mid_exit.alive_reads.get(), 2);
    }

    #[test]
    fn type_text_reports_non_positive_pid_as_process_exited() {
        let target = target();
        for pid in [0, -1] {
            let guard = MockGuard::new(focus_of(target));
            let invalid = FocusTarget {
                process: ProcessIdentity {
                    pid,
                    start_token: target.process.start_token,
                },
                ..target
            };
            let mut sink = RecordingSink::default();
            assert_eq!(
                type_text_guarded(&guard, &mut sink, invalid, "hello", u64::MAX),
                Err(BackgroundKeyboardError::ProcessExited {
                    pid,
                    delivered_chunks: 0,
                    total_chunks: 1,
                })
            );
            assert_eq!(sink.chunk_attempts, 0);
            assert_eq!(guard.alive_reads.get(), 0);
            assert_eq!(guard.focus_reads.get(), 0);
        }
    }

    #[test]
    fn type_text_reports_sink_failure_with_delivered_prefix() {
        let target = target();
        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::failing_chunk(2);

        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::SinkFailed {
                reason: "chunk rejected by sink".to_owned(),
                delivered_chunks: 1,
                total_chunks: 3,
            })
        );
        assert_eq!(sink.chunk_attempts, 2);
        assert_eq!(sink.chunks.len(), 1);
        assert_eq!(guard.focus_reads.get(), 2);

        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::failing_chunk(1);
        assert_eq!(
            type_text_guarded(&guard, &mut sink, target, &text, u64::MAX),
            Err(BackgroundKeyboardError::SinkFailed {
                reason: "chunk rejected by sink".to_owned(),
                delivered_chunks: 0,
                total_chunks: 3,
            })
        );
        assert_eq!(sink.chunk_attempts, 1);
        assert!(sink.chunks.is_empty());
    }

    #[test]
    fn press_chord_guarded_sends_to_target_pid_when_focus_holds() {
        let target = target();
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::default();
        let chord = vec!["cmd".to_owned(), "c".to_owned()];

        assert_eq!(press_chord_guarded(&guard, &mut sink, target, &chord), Ok(()));
        assert_eq!(sink.chord_attempts, 1);
        assert_eq!(sink.chords, vec![(target.process.pid, chord)]);
        assert_eq!(guard.access_reads.get(), 1);
        assert_eq!(guard.alive_reads.get(), 1);
        assert_eq!(guard.focus_reads.get(), 1);
        assert_eq!(guard.last_focus_pid.get(), Some(target.process.pid));
        assert_eq!(guard.last_identity.get(), Some(target.process));
    }

    #[test]
    fn press_chord_guarded_aborts_on_guard_failures() {
        let target = target();
        let wrong_window = target.window_id + 7;
        let chord = vec!["ctrl".to_owned(), "shift".to_owned(), "esc".to_owned()];
        let cases = [
            (
                MockGuard::new(focus_of(target)).with_granted([false]),
                BackgroundKeyboardError::PermissionRevoked {
                    setting: "Accessibility",
                    delivered_chunks: 0,
                    total_chunks: 1,
                },
            ),
            (
                MockGuard::new(focus_of(target)).with_alive([false]),
                BackgroundKeyboardError::ProcessExited {
                    pid: target.process.pid,
                    delivered_chunks: 0,
                    total_chunks: 1,
                },
            ),
            (
                MockGuard::new(Some((wrong_window, target.element_id))),
                BackgroundKeyboardError::WindowMismatch {
                    expected_window_id: target.window_id,
                    actual_window_id: Some(wrong_window),
                    delivered_chunks: 0,
                    total_chunks: 1,
                },
            ),
            (
                MockGuard::new(Some((target.window_id, target.element_id + 1))),
                BackgroundKeyboardError::FocusLost {
                    delivered_chunks: 0,
                    total_chunks: 1,
                },
            ),
            (
                MockGuard::new(None),
                BackgroundKeyboardError::FocusLost {
                    delivered_chunks: 0,
                    total_chunks: 1,
                },
            ),
        ];
        for (guard, expected) in cases {
            let mut sink = RecordingSink::default();
            assert_eq!(press_chord_guarded(&guard, &mut sink, target, &chord), Err(expected));
            assert_eq!(sink.chord_attempts, 0);
            assert!(sink.chords.is_empty());
        }
    }

    #[test]
    fn press_chord_guarded_reports_invalid_pid_and_sink_failure() {
        let target = target();
        let invalid = FocusTarget {
            process: ProcessIdentity {
                pid: 0,
                start_token: target.process.start_token,
            },
            ..target
        };
        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::default();
        let chord = vec!["Meta".to_owned(), "v".to_owned()];
        assert_eq!(
            press_chord_guarded(&guard, &mut sink, invalid, &chord),
            Err(BackgroundKeyboardError::ProcessExited {
                pid: 0,
                delivered_chunks: 0,
                total_chunks: 1,
            })
        );
        assert_eq!(sink.chord_attempts, 0);

        let guard = MockGuard::new(focus_of(target));
        let mut sink = RecordingSink::failing_chord();
        assert_eq!(
            press_chord_guarded(&guard, &mut sink, target, &chord),
            Err(BackgroundKeyboardError::SinkFailed {
                reason: "chord rejected by sink".to_owned(),
                delivered_chunks: 0,
                total_chunks: 1,
            })
        );
        assert_eq!(sink.chord_attempts, 1);
        assert!(sink.chords.is_empty());
    }

    #[test]
    fn error_display_names_the_failure_and_progress() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<BackgroundKeyboardError>();

        let cases = [
            (
                BackgroundKeyboardError::PermissionRevoked {
                    setting: "Accessibility",
                    delivered_chunks: 1,
                    total_chunks: 3,
                },
                "1 of 3",
            ),
            (
                BackgroundKeyboardError::ProcessExited {
                    pid: 42,
                    delivered_chunks: 0,
                    total_chunks: 2,
                },
                "42",
            ),
            (
                BackgroundKeyboardError::WindowMismatch {
                    expected_window_id: 7,
                    actual_window_id: Some(9),
                    delivered_chunks: 2,
                    total_chunks: 4,
                },
                "2 of 4",
            ),
            (
                BackgroundKeyboardError::FocusLost {
                    delivered_chunks: 2,
                    total_chunks: 5,
                },
                "2 of 5",
            ),
            (BackgroundKeyboardError::TextTooLarge, "1000000"),
            (
                BackgroundKeyboardError::DeadlineExceeded {
                    delivered_chunks: 0,
                    total_chunks: 2,
                    required_ms: 800,
                    remaining_ms: 100,
                },
                "800",
            ),
            (
                BackgroundKeyboardError::SinkFailed {
                    reason: "boom".to_owned(),
                    delivered_chunks: 1,
                    total_chunks: 3,
                },
                "boom",
            ),
        ];
        for (error, needle) in cases {
            let message = error.to_string();
            assert!(message.contains(needle), "{message:?} should mention {needle:?}");
        }
    }

    #[test]
    fn delivered_prefix_reports_progress_for_every_chunked_failure() {
        let cases = [
            (
                BackgroundKeyboardError::PermissionRevoked {
                    setting: "Accessibility",
                    delivered_chunks: 1,
                    total_chunks: 3,
                },
                Some((1, 3)),
            ),
            (
                BackgroundKeyboardError::ProcessExited {
                    pid: 42,
                    delivered_chunks: 0,
                    total_chunks: 2,
                },
                Some((0, 2)),
            ),
            (
                BackgroundKeyboardError::WindowMismatch {
                    expected_window_id: 7,
                    actual_window_id: Some(9),
                    delivered_chunks: 2,
                    total_chunks: 4,
                },
                Some((2, 4)),
            ),
            (
                BackgroundKeyboardError::FocusLost {
                    delivered_chunks: 1,
                    total_chunks: 5,
                },
                Some((1, 5)),
            ),
            (
                BackgroundKeyboardError::DeadlineExceeded {
                    delivered_chunks: 0,
                    total_chunks: 2,
                    required_ms: 800,
                    remaining_ms: 100,
                },
                Some((0, 2)),
            ),
            (
                BackgroundKeyboardError::SinkFailed {
                    reason: "boom".to_owned(),
                    delivered_chunks: 1,
                    total_chunks: 3,
                },
                Some((1, 3)),
            ),
            (BackgroundKeyboardError::TextTooLarge, None),
        ];
        for (error, expected) in cases {
            let prefix = error.delivered_prefix();
            assert_eq!(prefix, expected, "{error:?}");
        }
    }

    #[test]
    fn mid_stream_permission_exit_and_window_failures_report_exact_progress() {
        let target = target();
        let text = "a".repeat(2 * TEXT_CHUNK_UTF16 + 6);
        assert_eq!(text_chunks(&text).expect("fits limits").len(), 3);

        let guard = MockGuard::new(focus_of(target)).with_granted([true, true, false]);
        let mut sink = RecordingSink::default();
        let error = type_text_guarded(&guard, &mut sink, target, &text, u64::MAX).expect_err("revocation aborts");
        assert_eq!(
            error,
            BackgroundKeyboardError::PermissionRevoked {
                setting: "Accessibility",
                delivered_chunks: 1,
                total_chunks: 3,
            }
        );
        assert_eq!(error.delivered_prefix(), Some((1, 3)));
        assert_eq!(sink.chunks.len(), 1);

        let guard = MockGuard::new(focus_of(target)).with_alive([true, false]);
        let mut sink = RecordingSink::default();
        let error = type_text_guarded(&guard, &mut sink, target, &text, u64::MAX).expect_err("process exit aborts");
        assert_eq!(
            error,
            BackgroundKeyboardError::ProcessExited {
                pid: target.process.pid,
                delivered_chunks: 1,
                total_chunks: 3,
            }
        );
        assert_eq!(error.delivered_prefix(), Some((1, 3)));
        assert_eq!(sink.chunks.len(), 1);

        let wrong_window = target.window_id + 55;
        let guard = MockGuard::new(focus_of(target)).with_focus([
            Some((target.window_id, target.element_id)),
            Some((wrong_window, target.element_id)),
        ]);
        let mut sink = RecordingSink::default();
        let error = type_text_guarded(&guard, &mut sink, target, &text, u64::MAX).expect_err("window change aborts");
        assert_eq!(
            error,
            BackgroundKeyboardError::WindowMismatch {
                expected_window_id: target.window_id,
                actual_window_id: Some(wrong_window),
                delivered_chunks: 1,
                total_chunks: 3,
            }
        );
        assert_eq!(error.delivered_prefix(), Some((1, 3)));
        assert_eq!(sink.chunks.len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn quartz_chord_key_mapping_matches_the_workspace_keycode_table() {
        assert_eq!(key_code("Cmd"), Some(KeyCode::COMMAND));
        assert_eq!(key_code("C"), Some(KeyCode::ANSI_C));
        assert_eq!(key_code("Backspace"), Some(KeyCode::DELETE));
        assert_eq!(key_code("Delete"), Some(KeyCode::FORWARD_DELETE));
        assert_eq!(key_code("F12"), Some(KeyCode::F12));
        assert_eq!(key_code("`"), Some(KeyCode::ANSI_GRAVE));
        assert_eq!(key_code("not-a-key"), None);
        assert_eq!(modifier_flag("Meta"), Some(CGEventFlags::CGEventFlagCommand));

        assert_eq!(parse_chord(&[]), Err("Key chord must not be empty".to_owned()));
        assert_eq!(
            parse_chord(&["cmd".to_owned(), "not-a-key".to_owned()]),
            Err("Unknown key: 'not-a-key'".to_owned())
        );
        let keys =
            parse_chord(&["Ctrl".to_owned(), "shift".to_owned(), "esc".to_owned()]).expect("known keys form a chord");
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].modifier, Some(CGEventFlags::CGEventFlagControl));
        assert_eq!(keys[1].modifier, Some(CGEventFlags::CGEventFlagShift));
        assert_eq!(keys[2].code, KeyCode::ESCAPE);
        assert_eq!(keys[2].modifier, None);
    }
}
