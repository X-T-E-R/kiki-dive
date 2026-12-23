use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
#[cfg(all(feature = "byok", feature = "i18n"))]
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc;

use windows_sys::Win32::{
    Foundation::{LRESULT, POINT, WAIT_FAILED, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::Input::KeyboardAndMouse::*,
};

use super::*;
use hotkey_claims::{HeldKeys, Route};
#[cfg(all(feature = "byok", feature = "i18n"))]
use win32_plan::overlay_presses::{self, OverlayPress};
use win32_plan::{absolute, is_extended_key, symbol_keys};

/// Tag stamped into `dwExtraInfo` on every input event Kiki injects via `SendInput`.
/// The low-level mouse and keyboard hooks short-circuit on this tag so Kiki's own
/// synthetic input never reaches the coexistence tracker or the input stream.
pub const KIKI_SYNTHETIC_INPUT_TAG: usize = 0x4444_5645;

/// Returns `true` when `extra_info` carries Kiki's own `SendInput` tag.
#[inline]
pub fn is_own_synthetic_tag(extra_info: usize) -> bool {
    extra_info == KIKI_SYNTHETIC_INPUT_TAG
}

const MARKER: usize = KIKI_SYNTHETIC_INPUT_TAG;

/// Physical key names frozen to match `src/control/coexistence.rs` (`PHYSICAL_KEY_*`).
pub const PHYSICAL_KEY_ALT: &str = "Alt";
pub const PHYSICAL_KEY_CTRL: &str = "Ctrl";
pub const PHYSICAL_KEY_SHIFT: &str = "Shift";
pub const PHYSICAL_KEY_META: &str = "Meta";
pub const PHYSICAL_KEY_ESCAPE: &str = "Escape";

fn vk_to_key_name(vk: u32) -> Option<&'static str> {
    match vk {
        x if x == u32::from(VK_BACK) => Some("Backspace"),
        x if x == u32::from(VK_TAB) => Some("Tab"),
        x if x == u32::from(VK_RETURN) => Some("Enter"),
        x if x == u32::from(VK_PAUSE) => Some("Pause"),
        x if x == u32::from(VK_ESCAPE) => Some("Escape"),
        x if x == u32::from(VK_SPACE) => Some("Space"),
        x if x == u32::from(VK_PRIOR) => Some("PageUp"),
        x if x == u32::from(VK_NEXT) => Some("PageDown"),
        x if x == u32::from(VK_END) => Some("End"),
        x if x == u32::from(VK_HOME) => Some("Home"),
        x if x == u32::from(VK_LEFT) => Some("Left"),
        x if x == u32::from(VK_UP) => Some("Up"),
        x if x == u32::from(VK_RIGHT) => Some("Right"),
        x if x == u32::from(VK_DOWN) => Some("Down"),
        x if x == u32::from(VK_SNAPSHOT) => Some("PrintScreen"),
        x if x == u32::from(VK_INSERT) => Some("Insert"),
        x if x == u32::from(VK_DELETE) => Some("Delete"),
        x if x == u32::from(VK_SCROLL) => Some("ScrollLock"),
        x if x == u32::from(VK_F1) => Some("F1"),
        x if x == u32::from(VK_F2) => Some("F2"),
        x if x == u32::from(VK_F3) => Some("F3"),
        x if x == u32::from(VK_F4) => Some("F4"),
        x if x == u32::from(VK_F5) => Some("F5"),
        x if x == u32::from(VK_F6) => Some("F6"),
        x if x == u32::from(VK_F7) => Some("F7"),
        x if x == u32::from(VK_F8) => Some("F8"),
        x if x == u32::from(VK_F9) => Some("F9"),
        x if x == u32::from(VK_F10) => Some("F10"),
        x if x == u32::from(VK_F11) => Some("F11"),
        x if x == u32::from(VK_F12) => Some("F12"),
        x if x == u32::from(VK_F13) => Some("F13"),
        x if x == u32::from(VK_F14) => Some("F14"),
        x if x == u32::from(VK_F15) => Some("F15"),
        x if x == u32::from(VK_F16) => Some("F16"),
        x if x == u32::from(VK_F17) => Some("F17"),
        x if x == u32::from(VK_F18) => Some("F18"),
        x if x == u32::from(VK_F19) => Some("F19"),
        x if x == u32::from(VK_F20) => Some("F20"),
        x if x == u32::from(VK_F21) => Some("F21"),
        x if x == u32::from(VK_F22) => Some("F22"),
        x if x == u32::from(VK_F23) => Some("F23"),
        x if x == u32::from(VK_F24) => Some("F24"),
        x if x == u32::from(VK_OEM_1) => Some(";"),
        x if x == u32::from(VK_OEM_PLUS) => Some("="),
        x if x == u32::from(VK_OEM_COMMA) => Some(","),
        x if x == u32::from(VK_OEM_MINUS) => Some("-"),
        x if x == u32::from(VK_OEM_PERIOD) => Some("."),
        x if x == u32::from(VK_OEM_2) => Some("/"),
        x if x == u32::from(VK_OEM_3) => Some("`"),
        x if x == u32::from(VK_OEM_4) => Some("["),
        x if x == u32::from(VK_OEM_5) => Some("\\"),
        x if x == u32::from(VK_OEM_6) => Some("]"),
        x if x == u32::from(VK_OEM_7) => Some("'"),
        0x30 => Some("0"),
        0x31 => Some("1"),
        0x32 => Some("2"),
        0x33 => Some("3"),
        0x34 => Some("4"),
        0x35 => Some("5"),
        0x36 => Some("6"),
        0x37 => Some("7"),
        0x38 => Some("8"),
        0x39 => Some("9"),
        0x41 => Some("A"),
        0x42 => Some("B"),
        0x43 => Some("C"),
        0x44 => Some("D"),
        0x45 => Some("E"),
        0x46 => Some("F"),
        0x47 => Some("G"),
        0x48 => Some("H"),
        0x49 => Some("I"),
        0x4A => Some("J"),
        0x4B => Some("K"),
        0x4C => Some("L"),
        0x4D => Some("M"),
        0x4E => Some("N"),
        0x4F => Some("O"),
        0x50 => Some("P"),
        0x51 => Some("Q"),
        0x52 => Some("R"),
        0x53 => Some("S"),
        0x54 => Some("T"),
        0x55 => Some("U"),
        0x56 => Some("V"),
        0x57 => Some("W"),
        0x58 => Some("X"),
        0x59 => Some("Y"),
        0x5A => Some("Z"),
        _ => None,
    }
}

fn is_non_printable_shortcut_key(vk: u32) -> bool {
    !(0x30..=0x39).contains(&vk)
        && !(0x41..=0x5A).contains(&vk)
        && !matches!(
            vk,
            x if x == u32::from(VK_OEM_1)
                || x == u32::from(VK_OEM_PLUS)
                || x == u32::from(VK_OEM_COMMA)
                || x == u32::from(VK_OEM_MINUS)
                || x == u32::from(VK_OEM_PERIOD)
                || x == u32::from(VK_OEM_2)
                || x == u32::from(VK_OEM_3)
                || x == u32::from(VK_OEM_4)
                || x == u32::from(VK_OEM_5)
                || x == u32::from(VK_OEM_6)
                || x == u32::from(VK_OEM_7)
        )
}

// A later mouse-down must not overwrite an earlier Stop or Cancel
// while the HUD thread is still waiting to dispatch its messages.
#[cfg(all(feature = "byok", feature = "i18n"))]
static OVERLAY_PRESSES: Mutex<VecDeque<OverlayPress>> = Mutex::new(VecDeque::new());

#[cfg(all(feature = "byok", feature = "i18n"))]
pub(crate) fn take_overlay_press(hwnd: HWND, x: i32, y: i32) -> Option<Instant> {
    let mut point = POINT { x, y };
    unsafe {
        if InSendMessageEx(null()) != ISMEX_NOSEND
            || windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut point) == 0
        {
            return None;
        }
        overlay_presses::take(
            &mut OVERLAY_PRESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
            hwnd as usize,
            GetMessageTime() as u32,
            point.x,
            point.y,
        )
    }
}

// Clicks of a multi-click carry timestamps measured from the first press. Windows
// recognises a double-click by the time between presses, and other programs' mouse
// hooks can delay each SendInput by hundreds of milliseconds; without these stamps
// a double-click can arrive as two single clicks.
static CLICK_INDEX: AtomicU8 = AtomicU8::new(0);
static CLICK_BASE: AtomicU32 = AtomicU32::new(0);
const CLICK_STEP_MS: u32 = 60;
const RELEASE_AFTER_MS: u32 = 10;

pub(super) fn click_count(index: u8) {
    if index == 1 {
        let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() };
        CLICK_BASE.store(now, Ordering::SeqCst);
    }
    CLICK_INDEX.store(index, Ordering::SeqCst);
}

fn click_time(pressed: bool) -> u32 {
    match CLICK_INDEX.load(Ordering::SeqCst) {
        0 => 0,
        index => CLICK_BASE
            .load(Ordering::SeqCst)
            .wrapping_add(u32::from(index - 1) * CLICK_STEP_MS)
            .wrapping_add(if pressed { 0 } else { RELEASE_AFTER_MS }),
    }
}

#[cfg(all(feature = "byok", feature = "i18n"))]
pub(crate) fn is_own_input() -> bool {
    is_own_synthetic_tag(unsafe { GetMessageExtraInfo() as usize })
}

fn send(inputs: &[INPUT]) -> Result<(), DesktopError> {
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) } as usize;
    if sent != inputs.len() {
        let error = io::Error::last_os_error();
        // The only batches are Unicode down/up pairs. Release a partial pair
        // here, since the outer driver cannot track individual UTF-16 units.
        if sent % 2 == 1 {
            unsafe { SendInput(1, &inputs[sent], size_of::<INPUT>() as i32) };
        }
        let operation = format!("SendInput ({sent}/{})", inputs.len());
        return Err(DesktopError::Backend(if error.raw_os_error() == Some(0) {
            operation
        } else {
            format!("{operation}: {error}")
        }));
    }
    Ok(())
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> Result<(), DesktopError> {
    mouse_at(dx, dy, data, flags, 0)
}

fn mouse_at(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS, time: u32) -> Result<(), DesktopError> {
    send(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time,
                dwExtraInfo: MARKER,
            },
        },
    }])
}

pub(super) fn move_to(x: i32, y: i32) -> Result<(), DesktopError> {
    // Keep the thread in the same physical coordinate space for the metrics
    // lookup and SendInput, including when a Tokio worker changes between moves.
    let pixels = PhysicalPixels::enter().map_err(backend)?;
    let bounds = pixels.workspace().map_err(backend)?;
    mouse(
        absolute(x, bounds.x, bounds.width)?,
        absolute(y, bounds.y, bounds.height)?,
        0,
        MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
    )
}

pub(super) fn button(button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
    let flags = match (button, pressed) {
        (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    };
    mouse_at(0, 0, 0, flags, click_time(pressed))
}

/// Builds the in-place emergency button-up `INPUT` for `button`.
///
/// An emergency stop releases whatever is held **where the pointer is**: no
/// pointer relocation to the drag origin (see the anti-pattern in
/// upstream vercel-labs/agent-desktop `crates/windows/src/input/drag_state.rs:57-64`), no
/// `MOUSEEVENTF_MOVE` and no `MOUSEEVENTF_ABSOLUTE`. Only the matching
/// `*UP` flag is set, with `dx = 0`, `dy = 0` and the own-input marker so the
/// low-level watcher classifies the release as synthetic.
pub(crate) fn build_in_place_button_up_input(button: MouseButton) -> INPUT {
    let flags = match button {
        MouseButton::Left => MOUSEEVENTF_LEFTUP,
        MouseButton::Right => MOUSEEVENTF_RIGHTUP,
        MouseButton::Middle => MOUSEEVENTF_MIDDLEUP,
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MARKER,
            },
        },
    }
}

/// Emergency-stops a held mouse button in place without moving the pointer.
///
/// Sends exactly one `MOUSEEVENTF_LEFTUP` / `RIGHTUP` / `MIDDLEUP` event with
/// `dx = 0`, `dy = 0`, never `MOUSEEVENTF_MOVE` or `MOUSEEVENTF_ABSOLUTE`, so
/// an aborted drag releases at its current location instead of pulling the
/// pointer back to the origin.
// UNTESTED: `SendInput` drives the live input desktop; unit tests pin the
// constructed `INPUT` flags and the host emergency-stop experiment verifies
// the live release.
pub fn release_button_in_place(button: MouseButton) -> Result<(), DesktopError> {
    send(&[build_in_place_button_up_input(button)])
}

pub(super) fn wheel(delta: i32) -> Result<(), DesktopError> {
    mouse(0, 0, (delta * WHEEL_DELTA as i32) as u32, MOUSEEVENTF_WHEEL)
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MARKER,
            },
        },
    }
}

/// Unassigned virtual-key code injected as AutoHotkey's `#MenuMaskKey` before a
/// bare modifier release so Windows / Microsoft Pinyin will not toggle IME mode
/// or activate a window menu bar.
pub(crate) const VK_MASK_KEY: u16 = 0xE8;

/// Normalize modifier aliases referring to the same physical key into one
/// canonical ledger name while keeping Left and Right physical modifiers
/// strictly independent (WIME-04).
pub(crate) fn canonical_key_name(key: &str) -> Cow<'_, str> {
    match key.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "lctrl" | "lcontrol" | "leftctrl" | "leftcontrol" | "controlleft" => {
            Cow::Borrowed("Ctrl")
        }
        "rctrl" | "rcontrol" | "rightctrl" | "rightcontrol" | "controlright" => Cow::Borrowed("RCtrl"),
        "alt" | "lalt" | "leftalt" | "altleft" => Cow::Borrowed("Alt"),
        "ralt" | "rightalt" | "altright" | "altgr" => Cow::Borrowed("RAlt"),
        "shift" | "lshift" | "leftshift" | "shiftleft" => Cow::Borrowed("Shift"),
        "rshift" | "rightshift" | "shiftright" => Cow::Borrowed("RShift"),
        "super" | "meta" | "win" | "windows" | "lwin" | "lsuper" | "lmeta" | "leftwin" | "metaleft" => {
            Cow::Borrowed("Win")
        }
        "rwin" | "rsuper" | "rmeta" | "rightwin" | "metaright" => Cow::Borrowed("RWin"),
        _ => Cow::Borrowed(key),
    }
}

fn named_key(key: &str) -> Option<u16> {
    Some(match key.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "lctrl" | "lcontrol" | "leftctrl" | "leftcontrol" | "controlleft" => VK_LCONTROL,
        "rctrl" | "rcontrol" | "rightctrl" | "rightcontrol" | "controlright" => VK_RCONTROL,
        "alt" | "lalt" | "leftalt" | "altleft" => VK_LMENU,
        "ralt" | "rightalt" | "altright" | "altgr" => VK_RMENU,
        "shift" | "lshift" | "leftshift" | "shiftleft" => VK_LSHIFT,
        "rshift" | "rightshift" | "shiftright" => VK_RSHIFT,
        "super" | "meta" | "win" | "windows" | "lwin" | "lsuper" | "lmeta" | "leftwin" | "metaleft" => VK_LWIN,
        "rwin" | "rsuper" | "rmeta" | "rightwin" | "metaright" => VK_RWIN,
        "esc" | "escape" => VK_ESCAPE,
        "return" | "enter" => VK_RETURN,
        "tab" => VK_TAB,
        "backspace" => VK_BACK,
        "space" => VK_SPACE,
        "home" => VK_HOME,
        "end" => VK_END,
        "insert" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "left" | "arrowleft" => VK_LEFT,
        "right" | "arrowright" => VK_RIGHT,
        "up" | "arrowup" => VK_UP,
        "down" | "arrowdown" => VK_DOWN,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "capslock" => VK_CAPITAL,
        // Key names such as Ctrl+C are case insensitive.
        name if name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic() => {
            u16::from(name.as_bytes()[0].to_ascii_uppercase())
        }
        name => {
            let number = name.strip_prefix('f')?.parse::<u16>().ok()?;
            if !(1..=24).contains(&number) {
                return None;
            }
            VK_F1 + number - 1
        }
    })
}

#[inline]
fn normalize_modifier_vk(vk: u16) -> u16 {
    match vk {
        VK_SHIFT => VK_LSHIFT,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU => VK_LMENU,
        other => other,
    }
}

#[inline]
fn modifier_vk_matches(held_vk: u16, generic_vk: u16) -> bool {
    match generic_vk {
        VK_SHIFT => matches!(held_vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT),
        VK_CONTROL => matches!(held_vk, VK_CONTROL | VK_LCONTROL | VK_RCONTROL),
        VK_MENU => matches!(held_vk, VK_MENU | VK_LMENU | VK_RMENU),
        other => held_vk == other,
    }
}

#[inline]
pub(crate) fn is_ime_trigger_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
    )
}

fn mask_key_inputs() -> [INPUT; 2] {
    [
        keyboard(VK_MASK_KEY, 0, 0),
        keyboard(VK_MASK_KEY, 0, KEYEVENTF_KEYUP),
    ]
}

fn send_mask_key() -> Result<(), DesktopError> {
    send(&mask_key_inputs())
}

/// Tracks whether held `Shift` / `Ctrl` / `Alt` modifiers have seen any
/// accompanying non-modifier key before release.
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct ModifierMaskTracker {
    bare_modifier_armed: bool,
}

impl ModifierMaskTracker {
    pub(crate) fn on_press_vk(&mut self, vk: u16) {
        self.bare_modifier_armed = is_ime_trigger_modifier_vk(vk);
    }

    pub(crate) fn take_mask_before_release(&mut self, vk: u16) -> bool {
        if self.bare_modifier_armed && is_ime_trigger_modifier_vk(vk) {
            self.bare_modifier_armed = false;
            true
        } else {
            false
        }
    }

    pub(crate) fn reset(&mut self) {
        self.bare_modifier_armed = false;
    }
}

#[derive(Default, Clone, Copy)]
struct Stroke {
    vk: u16,
    scan: u32,
}

impl Stroke {
    fn send(self, pressed: bool) -> Result<(), DesktopError> {
        let mut flags = if pressed { 0 } else { KEYEVENTF_KEYUP };
        if is_extended_key(self.vk, self.scan) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        send(&[keyboard(self.vk, self.scan as u16 & 0xff, flags)])
    }
}

#[derive(Default)]
enum ImeSession {
    #[default]
    Unprepared,
    PreparedNoop,
    Guarded(ime::ImeGuard),
}

impl ImeSession {
    fn is_prepared(&self) -> bool {
        !matches!(self, Self::Unprepared)
    }

    fn mark_input_dispatched(&mut self) {
        if let Self::Guarded(guard) = self {
            guard.mark_input_dispatched();
        }
    }

    fn take_guard(&mut self) -> Option<ime::ImeGuard> {
        match std::mem::take(self) {
            Self::Guarded(guard) => Some(guard),
            Self::Unprepared | Self::PreparedNoop => None,
        }
    }
}

// One driver "key" may include layout-dependent modifiers. Keep the exact
// strokes until release, even if focus or keyboard layout changes mid-chord.
#[derive(Default)]
pub(super) struct Keys {
    inner: win32_plan::Keys<Stroke>,
    mask: ModifierMaskTracker,
    ime_session: ImeSession,
    pending_restore: Option<ime::PendingImeRestore>,
}

impl Keys {
    pub(super) fn held(&self, key: &str) -> bool {
        let canonical = canonical_key_name(key);
        self.inner.held(&canonical)
    }

    fn has_held_strokes(&self) -> bool {
        self.inner.strokes().next().is_some()
    }

    pub(super) fn ime_is_prepared(&self) -> bool {
        self.ime_session.is_prepared()
    }

    pub(super) fn install_prepared_ime(&mut self, guard: Option<ime::ImeGuard>) {
        self.ime_session = match guard {
            Some(guard) => ImeSession::Guarded(guard),
            None => ImeSession::PreparedNoop,
        };
    }

    /// Re-adopt a pending restore targeting the same foreground window/thread
    /// directly into the new session so back-to-back shortcuts never lose the
    /// original pre-guard Chinese IME state.
    pub(super) fn adopt_pending_restore_for(&mut self, hwnd: isize, thread_id: u32) -> bool {
        if let Some(pending) = self.pending_restore.as_ref()
            && pending.matches_target(hwnd, thread_id)
            && let Some(pending) = self.pending_restore.take()
        {
            self.ime_session = ImeSession::Guarded(ime::ImeGuard::from_pending(pending));
            return true;
        }
        false
    }

    pub(super) fn take_pending_restore(&mut self) -> Option<ime::PendingImeRestore> {
        self.pending_restore.take()
    }

    pub(super) fn stash_pending_restore(&mut self, pending: ime::PendingImeRestore) {
        self.pending_restore = Some(pending);
    }

    /// Extract any idle IME guard and pending restore so `release_backend_inputs`
    /// can perform bounded cross-thread restoration outside `self.keys.lock()`.
    pub(super) fn take_ime_for_cleanup(&mut self) -> (Option<ime::ImeGuard>, Option<ime::PendingImeRestore>) {
        let guard = if !self.has_held_strokes() {
            self.mask.reset();
            self.ime_session.take_guard()
        } else {
            None
        };
        let pending = self.pending_restore.take();
        (guard, pending)
    }

    fn finish_ime_session(&mut self, allow_settle: bool) {
        if let Some(mut guard) = self.ime_session.take_guard() {
            if !allow_settle {
                guard.disarm_settle();
            }
            if let Err(pending) = guard.try_restore() {
                tracing::warn!(
                    target_hwnd = pending.target_hwnd(),
                    error = %pending.last_error(),
                    "win32 IME restore timed out; retaining bounded pending restore"
                );
                self.pending_restore = Some(pending);
            }
        }
    }

    fn resolve(&self, key: &str, layout: HKL) -> Option<Vec<u16>> {
        if let Some(vk) = named_key(key) {
            return Some(vec![vk]);
        }
        let mut units = key.encode_utf16();
        let ch = units.next()?;
        if units.next().is_some() || ch < 0x20 {
            return None;
        }
        // SAFETY: `VkKeyScanW` / `VkKeyScanExW` take pure value parameters.
        let code = unsafe {
            if layout.is_null() {
                VkKeyScanW(ch)
            } else {
                VkKeyScanExW(ch, layout)
            }
        };
        symbol_keys(code, |vk| {
            self.inner.strokes().any(|stroke| modifier_vk_matches(stroke.vk, vk))
                // SAFETY: `GetAsyncKeyState` accepts any virtual-key code.
                || unsafe { GetAsyncKeyState(vk.into()) < 0 }
        })
        .map(|vks| vks.into_iter().map(normalize_modifier_vk).collect())
    }

    pub(super) fn set(&mut self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let canonical = canonical_key_name(key).into_owned();
        let invalid = || DesktopError::InvalidInput(key.to_owned());
        if !pressed {
            if self.inner.held(&canonical) {
                let mut mask = self.mask;
                let result = self.inner.release(&canonical, |stroke| {
                    if mask.take_mask_before_release(stroke.vk) {
                        // Best-effort mask injection: never block releasing a held modifier.
                        if let Err(err) = send_mask_key() {
                            tracing::debug!(error = %err, "win32 modifier mask key SendInput failed");
                        }
                    }
                    stroke.send(false)
                });
                self.mask = mask;
                if !self.has_held_strokes() {
                    self.mask.reset();
                    self.finish_ime_session(true);
                }
                return result;
            }
            // SAFETY: Read-only Win32 queries of foreground window and thread keyboard layout.
            let layout = unsafe {
                let thread = GetWindowThreadProcessId(GetForegroundWindow(), null_mut());
                GetKeyboardLayout(thread)
            };
            let keys = self.resolve(&canonical, layout).ok_or_else(invalid)?;
            for vk in keys.into_iter().rev() {
                let stroke = Stroke {
                    vk,
                    // SAFETY: `MapVirtualKeyExW` accepts any virtual-key code and HKL.
                    scan: unsafe { MapVirtualKeyExW(vk.into(), MAPVK_VK_TO_VSC_EX, layout) },
                };
                stroke.send(false)?;
            }
            if !self.has_held_strokes() {
                self.mask.reset();
                self.finish_ime_session(true);
            }
            return Ok(());
        }

        // SAFETY: Read-only Win32 queries of foreground window and thread keyboard layout.
        let (hwnd, layout) = unsafe {
            let hwnd = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(hwnd, null_mut());
            (hwnd, GetKeyboardLayout(thread))
        };
        // Normal `Driver` calls prepare IME in `before_key_cancellable` before the
        // final cancellation check; only direct `Keys::set` callers fall back here.
        if !self.ime_session.is_prepared() {
            let guard = ime::ImeGuard::acquire_for_foreground_hwnd(hwnd as isize);
            self.install_prepared_ime(guard);
        }

        // Thread HKL is never mutated by IMM32 ImeGuard; resolve VK + modifiers
        // and scan codes directly against the foreground thread's true `layout`.
        let keys = match self.resolve(&canonical, layout) {
            Some(keys) => keys,
            None => {
                if !self.has_held_strokes() {
                    self.mask.reset();
                    self.finish_ime_session(false);
                }
                return Err(invalid());
            }
        };
        let strokes = keys.into_iter().map(|vk| Stroke {
            vk,
            // SAFETY: `MapVirtualKeyExW` accepts any virtual-key code and HKL.
            scan: unsafe { MapVirtualKeyExW(vk.into(), MAPVK_VK_TO_VSC_EX, layout) },
        });
        let mut mask = self.mask;
        let mut dispatched_any = false;
        let result = self.inner.press(&canonical, strokes, |stroke, down| {
            if down {
                stroke.send(true)?;
                dispatched_any = true;
                mask.on_press_vk(stroke.vk);
                Ok(())
            } else {
                if mask.take_mask_before_release(stroke.vk) {
                    if let Err(err) = send_mask_key() {
                        tracing::debug!(error = %err, "win32 modifier mask key SendInput failed during unwind");
                    }
                }
                stroke.send(false)
            }
        });
        self.mask = mask;
        if dispatched_any {
            self.ime_session.mark_input_dispatched();
        }
        if result.is_err() && !self.has_held_strokes() {
            self.mask.reset();
            self.finish_ime_session(dispatched_any);
        }
        result
    }
}

pub(super) fn type_char(ch: char) -> Result<(), DesktopError> {
    send(unicode_pairs(ch, &mut [INPUT::default(); 4]))
}

fn unicode_pairs(ch: char, inputs: &mut [INPUT; 4]) -> &[INPUT] {
    let mut written = 0;
    for &unit in ch.encode_utf16(&mut [0; 2]).iter() {
        inputs[written] = keyboard(0, unit, KEYEVENTF_UNICODE);
        inputs[written + 1] = keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
        written += 2;
    }
    &inputs[..written]
}

struct Watch {
    tx: input_queue::InputSender,
    claims: Arc<HotkeyClaims>,
    held: Cell<HeldKeys>,
    own_window_in_front: fn() -> bool,
    /// Tick count of the newest event either hook has seen.
    last_event: Cell<u32>,
    cursor: Cell<POINT>,
    escape_down: Cell<bool>,
    lctrl_down: Cell<bool>,
    rctrl_down: Cell<bool>,
    ctrl_down: Cell<bool>,
    lmenu_down: Cell<bool>,
    rmenu_down: Cell<bool>,
    menu_down: Cell<bool>,
    lshift_down: Cell<bool>,
    rshift_down: Cell<bool>,
    shift_down: Cell<bool>,
    lwin_down: Cell<bool>,
    rwin_down: Cell<bool>,
    synth_lmenu_down: Cell<bool>,
    synth_rmenu_down: Cell<bool>,
    synth_menu_down: Cell<bool>,
}

impl Watch {
    fn new(tx: input_queue::InputSender, claims: Arc<HotkeyClaims>, cursor: POINT) -> Self {
        Self {
            tx,
            claims,
            held: Cell::default(),
            own_window_in_front,
            last_event: Cell::new(last_input_tick().unwrap_or_default()),
            cursor: Cell::new(cursor),
            escape_down: Cell::new(false),
            lctrl_down: Cell::new(false),
            rctrl_down: Cell::new(false),
            ctrl_down: Cell::new(false),
            lmenu_down: Cell::new(false),
            rmenu_down: Cell::new(false),
            menu_down: Cell::new(false),
            lshift_down: Cell::new(false),
            rshift_down: Cell::new(false),
            shift_down: Cell::new(false),
            lwin_down: Cell::new(false),
            rwin_down: Cell::new(false),
            synth_lmenu_down: Cell::new(false),
            synth_rmenu_down: Cell::new(false),
            synth_menu_down: Cell::new(false),
        }
    }

    fn ctrl_down(&self) -> bool {
        self.lctrl_down.get() || self.rctrl_down.get() || self.ctrl_down.get()
    }

    fn alt_down(&self) -> bool {
        self.lmenu_down.get() || self.rmenu_down.get() || self.menu_down.get()
    }

    fn shift_down(&self) -> bool {
        self.lshift_down.get() || self.rshift_down.get() || self.shift_down.get()
    }

    fn meta_down(&self) -> bool {
        self.lwin_down.get() || self.rwin_down.get()
    }

    fn modifier_down(&self) -> bool {
        self.ctrl_down() || self.alt_down() || self.shift_down() || self.meta_down()
    }

    /// Input went by unseen, so any key may have come up. One still down reports
    /// itself again by repeating.
    fn forget_held_keys(&self) {
        for down in [
            &self.escape_down,
            &self.lctrl_down,
            &self.rctrl_down,
            &self.ctrl_down,
            &self.lmenu_down,
            &self.rmenu_down,
            &self.menu_down,
            &self.lshift_down,
            &self.rshift_down,
            &self.shift_down,
            &self.lwin_down,
            &self.rwin_down,
        ] {
            down.set(false);
        }
        self.held.take();
    }

    fn synthetic_alt_down(&self) -> bool {
        self.synth_lmenu_down.get() || self.synth_rmenu_down.get() || self.synth_menu_down.get()
    }

    fn format_physical_chord(&self, key_name: &str, physical_alt_context: bool) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if self.ctrl_down() {
            parts.push("Ctrl");
        }
        if physical_alt_context {
            parts.push("Alt");
        }
        if self.shift_down() {
            parts.push("Shift");
        }
        if self.meta_down() {
            parts.push("Meta");
        }
        parts.push(key_name);
        parts.join("+")
    }
}

/// A shortcut is recorded by pressing it in a window of this process, bound or
/// not, so those windows get every key.
fn own_window_in_front() -> bool {
    let mut process = 0;
    // SAFETY: Read-only queries; without a foreground window `process` stays 0.
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
        process == GetCurrentProcessId()
    }
}

// Both low-level hooks execute on the thread which installed them. Keep
// callbacks short and never wait for the controller to consume an event.
thread_local! {
    static WATCH: OnceCell<Watch> = const { OnceCell::new() };
}

fn source(flags: u32, injected: u32, marker: usize) -> InputSource {
    if flags & injected != 0 || is_own_synthetic_tag(marker) {
        InputSource::Synthetic
    } else {
        InputSource::Physical
    }
}

impl Watch {
    fn emit(&self, source: InputSource, kind: InputKind) {
        self.tx.send(InputEvent {
            server_time_ms: None,
            source,
            at: Instant::now(),
            kind,
        });
    }

    fn on_mouse(&self, message: u32, event: &MSLLHOOKSTRUCT) {
        self.last_event.set(event.time);
        // Track both sources so the next hardware delta never includes a
        // preceding SendInput jump.
        let previous = self.cursor.replace(event.pt);
        // Skip Kiki's own synthetic events at the hook layer (same contract as
        // `PhysicalInputMonitor.swift:222-238`): they still advance `cursor` above
        // so the next physical move has an honest delta, but they never query
        // `WindowFromPoint` and never enter the input stream.
        if is_own_synthetic_tag(event.dwExtraInfo) {
            return;
        }
        let origin = source(event.flags, LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED, event.dwExtraInfo);
        let kind = match message {
            WM_MOUSEMOVE => InputKind::Motion {
                dx: f64::from(event.pt.x) - f64::from(previous.x),
                dy: f64::from(event.pt.y) - f64::from(previous.y),
            },
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let raw = i32::from((event.mouseData >> 16) as i16);
                let steps = raw / WHEEL_DELTA as i32;
                InputKind::Scroll {
                    delta: if steps == 0 { raw.signum() } else { steps },
                }
            }
            _ => {
                let button = match message {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                    _ => return,
                };
                #[cfg(all(feature = "byok", feature = "i18n"))]
                let at = Instant::now();
                // Windows may dispatch the hook in a virtualized DPI context,
                // even though the watcher entered per-monitor mode at startup.
                let window = PhysicalPixels::enter()
                    .map(|_pixels| unsafe { WindowFromPoint(event.pt) })
                    .unwrap_or(null_mut());
                let on_overlay = unsafe { !GetPropW(window, PILL_PROPERTY).is_null() };
                #[cfg(all(feature = "byok", feature = "i18n"))]
                if message == WM_LBUTTONDOWN && on_overlay && origin == InputSource::Physical {
                    overlay_presses::record(
                        &mut OVERLAY_PRESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
                        OverlayPress {
                            window: window as usize,
                            time: event.time,
                            x: event.pt.x,
                            y: event.pt.y,
                            at,
                        },
                    );
                }
                InputKind::Button {
                    button,
                    pressed: matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN),
                    on_overlay,
                }
            }
        };
        self.emit(origin, kind);
    }

    fn route(&self, source: InputSource, event: &KBDLLHOOKSTRUCT, pressed: bool, reported: &str) -> Route {
        let mut held = self.held.get();
        let route = held.route(&self.claims, source, event.vkCode as u8, pressed, reported, || {
            self.tx.is_closed() || (self.own_window_in_front)()
        });
        self.held.set(held);
        route
    }

    fn on_key(&self, event: &KBDLLHOOKSTRUCT) -> Route {
        self.last_event.set(event.time);
        let pressed = event.flags & LLKHF_UP == 0;
        // Skip Kiki's own synthetic keystrokes at the hook layer. Keep synthetic
        // Alt bookkeeping current so a later physical chord still cannot be
        // spoofed by our injected modifiers, but never emit the event, pollute
        // physical modifier state, or touch `escape_down`.
        if is_own_synthetic_tag(event.dwExtraInfo) {
            if event.vkCode == u32::from(VK_LMENU) {
                self.synth_lmenu_down.set(pressed);
            } else if event.vkCode == u32::from(VK_RMENU) {
                self.synth_rmenu_down.set(pressed);
            } else if event.vkCode == u32::from(VK_MENU) {
                self.synth_menu_down.set(pressed);
            }
            return Route::Pass;
        }
        let src = source(event.flags, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED, event.dwExtraInfo);
        let escape = event.vkCode == u32::from(VK_ESCAPE);
        // Auto-repeat from one held Escape must not count as a second tap.
        if escape && src == InputSource::Physical && self.escape_down.replace(pressed) && pressed {
            return self.route(src, event, pressed, PHYSICAL_KEY_ESCAPE);
        }
        // Track physical modifiers separately from synthetic injected keys so
        // physical E-stop chords (default Ctrl+Alt+Shift+Backspace or any user-rebound
        // shortcut) work reliably without synthetic modifiers contaminating them and
        // without capturing unmodified ordinary text typing.
        let modifier_key: Option<&'static str> = if event.vkCode == u32::from(VK_LCONTROL) {
            if src == InputSource::Physical {
                self.lctrl_down.set(pressed);
            }
            Some(PHYSICAL_KEY_CTRL)
        } else if event.vkCode == u32::from(VK_RCONTROL) {
            if src == InputSource::Physical {
                self.rctrl_down.set(pressed);
            }
            Some(PHYSICAL_KEY_CTRL)
        } else if event.vkCode == u32::from(VK_CONTROL) {
            if src == InputSource::Physical {
                self.ctrl_down.set(pressed);
            }
            Some(PHYSICAL_KEY_CTRL)
        } else if event.vkCode == u32::from(VK_LMENU) {
            if src == InputSource::Physical {
                self.lmenu_down.set(pressed);
            } else {
                self.synth_lmenu_down.set(pressed);
            }
            Some(PHYSICAL_KEY_ALT)
        } else if event.vkCode == u32::from(VK_RMENU) {
            if src == InputSource::Physical {
                self.rmenu_down.set(pressed);
            } else {
                self.synth_rmenu_down.set(pressed);
            }
            Some(PHYSICAL_KEY_ALT)
        } else if event.vkCode == u32::from(VK_MENU) {
            if src == InputSource::Physical {
                self.menu_down.set(pressed);
            } else {
                self.synth_menu_down.set(pressed);
            }
            Some(PHYSICAL_KEY_ALT)
        } else if event.vkCode == u32::from(VK_LSHIFT) {
            if src == InputSource::Physical {
                self.lshift_down.set(pressed);
            }
            Some(PHYSICAL_KEY_SHIFT)
        } else if event.vkCode == u32::from(VK_RSHIFT) {
            if src == InputSource::Physical {
                self.rshift_down.set(pressed);
            }
            Some(PHYSICAL_KEY_SHIFT)
        } else if event.vkCode == u32::from(VK_SHIFT) {
            if src == InputSource::Physical {
                self.shift_down.set(pressed);
            }
            Some(PHYSICAL_KEY_SHIFT)
        } else if event.vkCode == u32::from(VK_LWIN) {
            if src == InputSource::Physical {
                self.lwin_down.set(pressed);
            }
            Some(PHYSICAL_KEY_META)
        } else if event.vkCode == u32::from(VK_RWIN) {
            if src == InputSource::Physical {
                self.rwin_down.set(pressed);
            }
            Some(PHYSICAL_KEY_META)
        } else {
            None
        };

        let physical_alt_context =
            self.alt_down() || (!self.synthetic_alt_down() && event.flags & LLKHF_ALTDOWN != 0);
        let any_physical_mod =
            self.ctrl_down() || physical_alt_context || self.shift_down() || self.meta_down();

        let key: String = if let Some(mod_name) = modifier_key {
            mod_name.to_owned()
        } else if escape && !any_physical_mod {
            PHYSICAL_KEY_ESCAPE.to_owned()
        } else if src == InputSource::Physical {
            if let Some(key_name) = vk_to_key_name(event.vkCode) {
                if any_physical_mod {
                    self.format_physical_chord(key_name, physical_alt_context)
                } else if is_non_printable_shortcut_key(event.vkCode) {
                    key_name.to_owned()
                } else {
                    "Key".to_owned()
                }
            } else {
                "Key".to_owned()
            }
        } else {
            "Key".to_owned()
        };
        let route = self.route(src, event, pressed, &key);
        self.emit(src, InputKind::Key { key, pressed });
        route
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        WATCH.with(|watch| {
            if let Some(watch) = watch.get() {
                watch.on_mouse(wp as u32, unsafe { &*(lp as *const MSLLHOOKSTRUCT) });
            }
        });
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

/// Asks the listener's loop to mask the modifiers of a claimed hotkey. The hook
/// itself must not call `SendInput`, which waits for every other hook.
const MASK_MODIFIERS: u32 = WM_APP;

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mut route = Route::Pass;
    if code == HC_ACTION as i32 {
        WATCH.with(|watch| {
            if let Some(watch) = watch.get() {
                route = watch.on_key(unsafe { &*(lp as *const KBDLLHOOKSTRUCT) });
            }
        });
    }
    if route == Route::Claim {
        // SAFETY: Posts plain values to this thread's own queue.
        unsafe { PostThreadMessageW(GetCurrentThreadId(), MASK_MODIFIERS, 0, 0) };
    }
    // A claimed key still goes to the hooks behind this one: another listener of
    // ours may be waiting for it. Only the program in front must not get it.
    let next = unsafe { CallNextHookEx(null_mut(), code, wp, lp) };
    if route == Route::Pass { next } else { 1 }
}

pub(super) struct Hooks([HHOOK; 2]);

impl Hooks {
    pub(super) fn install() -> io::Result<Self> {
        let mut hooks = Self([null_mut(); 2]);
        let module = unsafe { GetModuleHandleW(null()) };
        let callbacks: [(WINDOWS_HOOK_ID, HOOKPROC); 2] =
            [(WH_MOUSE_LL, Some(mouse_hook)), (WH_KEYBOARD_LL, Some(key_hook))];
        for (handle, (id, callback)) in hooks.0.iter_mut().zip(callbacks) {
            *handle = unsafe { SetWindowsHookExW(id, callback, module, 0) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for handle in self.0 {
            if !handle.is_null() {
                unsafe { UnhookWindowsHookEx(handle) };
            }
        }
    }
}

/// Windows silently removes a low-level hook whose callback was once too slow.
/// System input that no hook has seen for this long means that happened.
const HOOK_SILENCE_MS: u32 = 2_000;
const HOOK_CHECK: std::time::Duration = std::time::Duration::from_millis(500);

fn last_input_tick() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a valid, correctly sized LASTINPUTINFO for the call.
    (unsafe { GetLastInputInfo(&mut info) } != 0).then_some(info.dwTime)
}

fn watch(
    tx: &input_queue::InputSender,
    claims: Arc<HotkeyClaims>,
    ready: &mpsc::SyncSender<()>,
) -> io::Result<()> {
    let pixels = PhysicalPixels::enter()?;
    let cursor = pixels.cursor()?;
    WATCH.with(|state| {
        let _ = state.set(Watch::new(tx.clone(), claims, cursor));
    });
    let mut hooks = Hooks::install()?;
    let _ = ready.send(());
    let mut msg = MSG::default();
    let mut checked = std::time::Instant::now();
    while !tx.is_closed() {
        // Low-level events wake the thread immediately. The timeout only
        // bounds teardown after the stream has been dropped.
        unsafe {
            if MsgWaitForMultipleObjectsEx(0, null(), 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE) == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                if msg.message == MASK_MODIFIERS && msg.hwnd.is_null() {
                    mask_held_modifiers();
                    continue;
                }
                DispatchMessageW(&msg);
            }
        }
        if checked.elapsed() < HOOK_CHECK {
            continue;
        }
        checked = std::time::Instant::now();
        let missed = last_input_tick().filter(|&tick| {
            WATCH.with(|watch| {
                watch.get().is_some_and(|watch| {
                    input_queue::hooks_missed_input(watch.last_event.get(), tick, HOOK_SILENCE_MS)
                })
            })
        });
        if let Some(tick) = missed {
            // The secure desktop hides its input from hooks too, so this can
            // also run with healthy hooks. Reinstalling those is harmless.
            drop(std::mem::replace(&mut hooks, Hooks::install()?));
            WATCH.with(|watch| {
                if let Some(watch) = watch.get() {
                    watch.last_event.set(tick);
                    watch.forget_held_keys();
                }
            });
        }
    }
    Ok(())
}

/// Without the key it went with, a modifier coming up on its own would open the
/// menu bar or the Start menu, or switch the input language.
fn mask_held_modifiers() {
    if WATCH.with(|watch| watch.get().is_some_and(Watch::modifier_down))
        && let Err(err) = send_mask_key()
    {
        tracing::debug!(error = %err, "win32 modifier mask key SendInput failed after a hotkey");
    }
}

/// Listens to physical input, and keeps the hotkeys in `claims` to itself.
pub(super) fn events(claims: Arc<HotkeyClaims>) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    let (tx, stream) = input_queue::channel();
    let (ready, installed) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("deskdive-input".into())
        .spawn(move || {
            if let Err(error) = watch(&tx, claims, &ready) {
                tx.fail(DesktopError::Backend(error.to_string()));
            }
        });
    if let Err(error) = thread {
        return Box::pin(futures::stream::once(async move { Err(backend(error)) }));
    }
    // events() must return only after the hooks can observe the first action.
    let _ = installed.recv();
    stream
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_place_button_up_only_releases_the_button_at_the_current_pointer() {
        for (button, expected_flag) in [
            (MouseButton::Left, MOUSEEVENTF_LEFTUP),
            (MouseButton::Right, MOUSEEVENTF_RIGHTUP),
            (MouseButton::Middle, MOUSEEVENTF_MIDDLEUP),
        ] {
            let input = build_in_place_button_up_input(button);
            assert_eq!(input.r#type, INPUT_MOUSE);
            let mouse = unsafe { input.Anonymous.mi };
            assert_eq!(mouse.dwFlags, expected_flag, "{button:?}");
            assert_eq!(mouse.dx, 0, "dx must not displace the pointer");
            assert_eq!(mouse.dy, 0, "dy must not displace the pointer");
            assert_eq!(mouse.mouseData, 0);
            assert_eq!(mouse.time, 0);
            assert_eq!(mouse.dwExtraInfo, KIKI_SYNTHETIC_INPUT_TAG);
            assert!(is_own_synthetic_tag(mouse.dwExtraInfo));
            // No move, no absolute positioning, no virtual-desktop jump, no
            // button-down of any kind: only the matching UP flag is set.
            assert_eq!(
                mouse.dwFlags & (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK),
                0,
                "{button:?}"
            );
            assert_eq!(
                mouse.dwFlags & (MOUSEEVENTF_LEFTDOWN | MOUSEEVENTF_RIGHTDOWN | MOUSEEVENTF_MIDDLEDOWN),
                0,
                "{button:?}"
            );
            match button {
                MouseButton::Left => {
                    assert_eq!(mouse.dwFlags, MOUSEEVENTF_LEFTUP);
                    assert_eq!(mouse.dwFlags & MOUSEEVENTF_RIGHTUP, 0);
                    assert_eq!(mouse.dwFlags & MOUSEEVENTF_MIDDLEUP, 0);
                }
                MouseButton::Right => {
                    assert_eq!(mouse.dwFlags, MOUSEEVENTF_RIGHTUP);
                    assert_eq!(mouse.dwFlags & MOUSEEVENTF_LEFTUP, 0);
                }
                MouseButton::Middle => {
                    assert_eq!(mouse.dwFlags, MOUSEEVENTF_MIDDLEUP);
                    assert_eq!(mouse.dwFlags & MOUSEEVENTF_LEFTUP, 0);
                }
            }
        }
    }

    #[test]
    fn released_in_place_release_does_not_touch_move_or_absolute_flags() {
        // Static proof: the pure builder never emits a move/absolute flag and
        // never reuses `move_to`'s absolute encoding for the release.
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            let mouse = unsafe { build_in_place_button_up_input(button).Anonymous.mi };
            assert_eq!(mouse.dwFlags & MOUSEEVENTF_MOVE, 0);
            assert_eq!(mouse.dwFlags & MOUSEEVENTF_ABSOLUTE, 0);
            assert_eq!((mouse.dx, mouse.dy), (0, 0));
        }
    }

    #[test]
    fn injected_flags_and_own_marker_each_identify_synthetic_events() {
        assert_eq!(KIKI_SYNTHETIC_INPUT_TAG, 0x4444_5645);
        assert_eq!(MARKER, KIKI_SYNTHETIC_INPUT_TAG);
        assert!(is_own_synthetic_tag(KIKI_SYNTHETIC_INPUT_TAG));
        assert!(!is_own_synthetic_tag(0));
        assert!(!is_own_synthetic_tag(LLMHF_INJECTED as usize));
        assert_eq!(source(0, LLMHF_INJECTED, MARKER), InputSource::Synthetic);
        assert_eq!(source(LLMHF_INJECTED, LLMHF_INJECTED, 0), InputSource::Synthetic);
        assert_eq!(source(LLKHF_INJECTED, LLKHF_INJECTED, 0), InputSource::Synthetic);
        assert_eq!(source(LLKHF_UP, LLKHF_INJECTED, 0), InputSource::Physical);
    }

    #[test]
    fn unicode_pairs_release_each_tagged_utf16_unit() {
        for ch in ['A', '字', '🌊'] {
            let mut buffer = [INPUT::default(); 4];
            let inputs = unicode_pairs(ch, &mut buffer);
            assert_eq!(inputs.len(), ch.len_utf16() * 2);
            for (pair, unit) in inputs.as_chunks::<2>().0.iter().zip(ch.encode_utf16(&mut [0; 2])) {
                for (input, flags) in pair
                    .iter()
                    .zip([KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP])
                {
                    assert_eq!(input.r#type, INPUT_KEYBOARD);
                    let event = unsafe { input.Anonymous.ki };
                    assert_eq!(
                        (event.wVk, event.wScan, event.dwFlags, event.dwExtraInfo),
                        (0, *unit, flags, KIKI_SYNTHETIC_INPUT_TAG)
                    );
                }
            }
        }
    }

    #[test]
    fn arrow_and_navigation_keys_are_extended_without_e0_prefix() {
        // Scan codes as returned by MapVirtualKeyW(MAPVK_VK_TO_VSC_EX) on
        // Windows 11: no 0xE0 prefix, shared with the numeric keypad.
        for (vk, scan_code) in [
            (VK_LEFT, 0x004b),
            (VK_UP, 0x0048),
            (VK_RIGHT, 0x004d),
            (VK_DOWN, 0x0050),
            (VK_HOME, 0x0047),
            (VK_END, 0x004f),
            (VK_PRIOR, 0x0049),
            (VK_NEXT, 0x0051),
            (VK_INSERT, 0x0052),
            (VK_DELETE, 0x0053),
        ] {
            assert!(is_extended_key(vk, scan_code), "vk {vk:#x}");
        }
        // Keys that do carry the prefix stay extended via the scan code.
        assert!(is_extended_key(VK_LWIN, 0xe05b));
        // Ordinary keys are not extended.
        assert!(!is_extended_key(u16::from(b'A'), 0x001e));
        assert!(!is_extended_key(VK_RETURN, 0x001c));
        assert!(!is_extended_key(VK_ESCAPE, 0x0001));
        assert!(!is_extended_key(VK_F1, 0x003b));
        assert!(!is_extended_key(VK_SPACE, 0x0039));
    }

    #[test]
    fn held_escape_is_one_tap_until_physical_release() {
        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT::default());
        let mut event = KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE),
            ..Default::default()
        };
        for flags in [0, 0, LLKHF_UP | LLKHF_INJECTED, 0, LLKHF_UP, 0] {
            event.flags = flags;
            watch.on_key(&event);
        }
        let taps = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| {
                matches!(event, Ok(InputEvent {
                source: InputSource::Physical, kind: InputKind::Key { key, pressed: true }, ..
            }) if key == "Escape")
            })
            .count();
        assert_eq!(taps, 2);
    }

    #[test]
    fn physical_estop_chords_respect_default_and_rebound_bindings_and_ignore_synthetic() {
        use crate::control::coexistence::{PhysicalInputAction, PhysicalInputTracker};
        use cua_contract::{CoexistencePolicy, SessionState};

        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT::default());
        let policy = CoexistencePolicy::default();
        assert!(!policy.auto_yield);
        let mut tracker = PhysicalInputTracker::default();

        let eval_all = |rx: &mut input_queue::Unread,
                        tracker: &mut PhysicalInputTracker|
         -> Vec<(InputSource, String, bool, PhysicalInputAction)> {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(Result::ok)
                .map(|event| {
                    let action = tracker.evaluate(&policy, &event, SessionState::Running, true, false, false);
                    let (key, pressed) = match event.kind {
                        InputKind::Key { key, pressed } => (key, pressed),
                        _ => unreachable!("key hook emits only key events"),
                    };
                    (event.source, key, pressed, action)
                })
                .collect()
        };

        // 1. Ordinary unmodified typing ('A', 'T') never leaks characters and never stops under auto_yield=false.
        for vk in [u32::from(b'A'), u32::from(b'T')] {
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: vk,
                flags: 0,
                ..Default::default()
            });
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: vk,
                flags: LLKHF_UP,
                ..Default::default()
            });
        }
        let ordinary = eval_all(&mut rx, &mut tracker);
        assert_eq!(ordinary.len(), 4);
        assert!(ordinary.iter().all(|(src, key, _, action)| {
            *src == InputSource::Physical && key == "Key" && *action == PhysicalInputAction::Ignore
        }));

        // 2. Single Escape does not stop under auto_yield=false.
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE),
            flags: 0,
            ..Default::default()
        });
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE),
            flags: 0, // held auto-repeat must be suppressed
            ..Default::default()
        });
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE),
            flags: LLKHF_UP,
            ..Default::default()
        });
        let single_esc = eval_all(&mut rx, &mut tracker);
        assert_eq!(single_esc.len(), 2);
        assert!(
            single_esc
                .iter()
                .all(|(_, key, _, action)| key == "Escape" && *action == PhysicalInputAction::Ignore)
        );

        // 3. Synthetic modifiers & synthetic E-stop chord are marked Synthetic, never trigger Stop,
        //    and never pollute physical modifier states.
        for vk in [u32::from(VK_LCONTROL), u32::from(VK_LMENU), u32::from(VK_LSHIFT), u32::from(VK_BACK)] {
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: vk,
                flags: LLKHF_INJECTED,
                ..Default::default()
            });
        }
        // Kiki's own tagged key event is filtered at the hook layer before reaching rx.
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_BACK),
            flags: 0,
            dwExtraInfo: KIKI_SYNTHETIC_INPUT_TAG,
            ..Default::default()
        });
        let synthetic = eval_all(&mut rx, &mut tracker);
        assert_eq!(
            synthetic.len(),
            4,
            "own synthetic-tag key must not enter rx: {synthetic:?}"
        );
        assert!(
            synthetic
                .iter()
                .all(|(src, _, _, action)| *src == InputSource::Synthetic && *action == PhysicalInputAction::Ignore)
        );
        assert!(!watch.ctrl_down() && !watch.alt_down() && !watch.shift_down());
        assert!(watch.synthetic_alt_down());

        // Mixed-source regression: while synthetic Alt is held, physical 'T' with LLKHF_ALTDOWN
        // does not become a physical Alt chord.
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(b'T'),
            flags: LLKHF_ALTDOWN,
            ..Default::default()
        });
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_LMENU),
            flags: LLKHF_INJECTED | LLKHF_UP,
            ..Default::default()
        });
        let mixed = eval_all(&mut rx, &mut tracker);
        assert_eq!(mixed[0].1, "Key");
        assert_eq!(mixed[0].3, PhysicalInputAction::Ignore);
        assert!(!watch.synthetic_alt_down());

        // 4. Physical Alt+T is NOT a hardcoded E-stop.
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(VK_LMENU), flags: 0, ..Default::default() });
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(b'T'), flags: 0, ..Default::default() });
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(b'T'), flags: LLKHF_UP, ..Default::default() });
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(VK_LMENU), flags: LLKHF_UP, ..Default::default() });
        let alt_t = eval_all(&mut rx, &mut tracker);
        assert_eq!(alt_t[1].1, "Alt+T");
        assert!(alt_t.iter().all(|(_, _, _, action)| *action == PhysicalInputAction::Ignore));

        // 5. Real physical default E-stop (Ctrl+Alt+Shift+Backspace) triggers Stop even when auto_yield=false!
        let mut authority = crate::control::Authority::new();
        let initial_epoch = authority.epoch();
        let lease = authority
            .acquire(crate::control::GrantOwner::Mcp, None, std::time::Instant::now())
            .expect("mcp lease");
        let origin = crate::control::ProposalOrigin {
            session_id: "gap-01".into(),
            epoch: lease.epoch,
            generation_id: 1,
            turn_id: 1,
        };
        assert!(authority.permits(&origin));

        for vk in [u32::from(VK_LCONTROL), u32::from(VK_LMENU), u32::from(VK_LSHIFT), u32::from(VK_BACK)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: 0, ..Default::default() });
        }
        for vk in [u32::from(VK_BACK), u32::from(VK_LSHIFT), u32::from(VK_LMENU), u32::from(VK_LCONTROL)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: LLKHF_UP, ..Default::default() });
        }
        let default_estop = eval_all(&mut rx, &mut tracker);
        assert!(
            default_estop.iter().any(|(_, key, pressed, action)| {
                key == "Ctrl+Alt+Shift+Backspace" && *pressed && *action == PhysicalInputAction::Stop
            }),
            "default physical Ctrl+Alt+Shift+Backspace must emit chord and trigger Stop: {default_estop:?}"
        );

        // 6. Rebound custom E-stop (Ctrl+Shift+F12): old default no longer stops, new binding DOES stop!
        tracker.set_estop_hotkey(Some("Shift+Ctrl+F12"));
        for vk in [u32::from(VK_LCONTROL), u32::from(VK_LMENU), u32::from(VK_LSHIFT), u32::from(VK_BACK)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: 0, ..Default::default() });
        }
        for vk in [u32::from(VK_BACK), u32::from(VK_LSHIFT), u32::from(VK_LMENU), u32::from(VK_LCONTROL)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: LLKHF_UP, ..Default::default() });
        }
        let old_chord = eval_all(&mut rx, &mut tracker);
        assert!(
            old_chord.iter().all(|(_, _, _, action)| *action == PhysicalInputAction::Ignore),
            "old default chord must not fire after rebind: {old_chord:?}"
        );

        for vk in [u32::from(VK_RCONTROL), u32::from(VK_RSHIFT), u32::from(VK_F12)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: 0, ..Default::default() });
        }
        for vk in [u32::from(VK_F12), u32::from(VK_RSHIFT), u32::from(VK_RCONTROL)] {
            watch.on_key(&KBDLLHOOKSTRUCT { vkCode: vk, flags: LLKHF_UP, ..Default::default() });
        }
        let rebound_estop = eval_all(&mut rx, &mut tracker);
        assert!(
            rebound_estop.iter().any(|(_, key, pressed, action)| {
                key == "Ctrl+Shift+F12" && *pressed && *action == PhysicalInputAction::Stop
            }),
            "rebound Ctrl+Shift+F12 must trigger Stop: {rebound_estop:?}"
        );

        // 7. Double-Escape within 350ms triggers Stop when enabled and revokes authority.
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(VK_ESCAPE), flags: 0, ..Default::default() });
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(VK_ESCAPE), flags: LLKHF_UP, ..Default::default() });
        watch.on_key(&KBDLLHOOKSTRUCT { vkCode: u32::from(VK_ESCAPE), flags: 0, ..Default::default() });
        let dbl_esc = eval_all(&mut rx, &mut tracker);
        assert!(dbl_esc.iter().any(|(_, _, _, action)| *action == PhysicalInputAction::Stop));
        authority.revoke();
        assert!(authority.epoch().0 > initial_epoch.0);
        assert!(!authority.permits(&origin), "revoked epoch must reject prior proposals");
    }

    #[test]
    fn named_key_maps_left_and_right_modifiers_and_matches_symbol_keys() {
        assert_eq!(named_key("ctrl"), Some(VK_LCONTROL));
        assert_eq!(named_key("Control"), Some(VK_LCONTROL));
        assert_eq!(named_key("lctrl"), Some(VK_LCONTROL));
        assert_eq!(named_key("rctrl"), Some(VK_RCONTROL));
        assert_eq!(named_key("shift"), Some(VK_LSHIFT));
        assert_eq!(named_key("lshift"), Some(VK_LSHIFT));
        assert_eq!(named_key("rshift"), Some(VK_RSHIFT));
        assert_eq!(named_key("alt"), Some(VK_LMENU));
        assert_eq!(named_key("lalt"), Some(VK_LMENU));
        assert_eq!(named_key("ralt"), Some(VK_RMENU));
        assert_eq!(named_key("altgr"), Some(VK_RMENU));
        assert_eq!(named_key("win"), Some(VK_LWIN));
        assert_eq!(named_key("rwin"), Some(VK_RWIN));

        // Held VK_LSHIFT must suppress generic VK_SHIFT from win32_plan::symbol_keys.
        assert!(modifier_vk_matches(VK_LSHIFT, VK_SHIFT));
        assert!(modifier_vk_matches(VK_RSHIFT, VK_SHIFT));
        assert!(modifier_vk_matches(VK_LCONTROL, VK_CONTROL));
        assert!(modifier_vk_matches(VK_LMENU, VK_MENU));
        assert!(!modifier_vk_matches(VK_LSHIFT, VK_CONTROL));

        let shifted_one = symbol_keys(0x0131, |vk| modifier_vk_matches(VK_LSHIFT, vk))
            .expect("Shift+1 with LSHIFT already held");
        assert_eq!(shifted_one, vec![0x31]);

        let normalized: Vec<u16> = symbol_keys(0x0131, |_| false)
            .expect("Shift+1 unheld")
            .into_iter()
            .map(normalize_modifier_vk)
            .collect();
        assert_eq!(normalized, vec![VK_LSHIFT, 0x31]);

        let altgr: Vec<u16> = symbol_keys(0x0651, |_| false)
            .expect("AltGr symbol")
            .into_iter()
            .map(normalize_modifier_vk)
            .collect();
        assert_eq!(altgr, vec![VK_LCONTROL, VK_RMENU, 0x51]);
    }

    #[test]
    fn mask_key_inputs_emit_unassigned_vk_e8_down_up_with_own_marker() {
        let inputs = mask_key_inputs();
        assert_eq!(inputs.len(), 2);
        for (input, expected_flags) in inputs.iter().zip([0, KEYEVENTF_KEYUP]) {
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            // SAFETY: `input.r#type == INPUT_KEYBOARD`.
            let ki = unsafe { input.Anonymous.ki };
            assert_eq!(
                (ki.wVk, ki.wScan, ki.dwFlags, ki.dwExtraInfo),
                (VK_MASK_KEY, 0, expected_flags, KIKI_SYNTHETIC_INPUT_TAG)
            );
        }
    }

    #[test]
    fn bare_modifier_release_injects_mask_key_while_primary_key_chord_does_not() {
        #[derive(Debug, PartialEq, Eq)]
        struct Ev(u16, bool);

        fn run_sequence(ops: &[(&str, &[u16], bool)], fail_on_vk: Option<u16>) -> Vec<Ev> {
            let mut keys: win32_plan::Keys<u16> = win32_plan::Keys::default();
            let mut mask = ModifierMaskTracker::default();
            let mut events = Vec::new();
            for &(name, vks, down) in ops {
                if down {
                    let _ = keys.press(name, vks.iter().copied(), |vk, pressed| {
                        if pressed {
                            if fail_on_vk == Some(vk) {
                                return Err(());
                            }
                            events.push(Ev(vk, true));
                            mask.on_press_vk(vk);
                            Ok(())
                        } else {
                            if mask.take_mask_before_release(vk) {
                                events.push(Ev(VK_MASK_KEY, true));
                                events.push(Ev(VK_MASK_KEY, false));
                            }
                            events.push(Ev(vk, false));
                            Ok(())
                        }
                    });
                } else {
                    let _ = keys.release(name, |vk| {
                        if mask.take_mask_before_release(vk) {
                            events.push(Ev(VK_MASK_KEY, true));
                            events.push(Ev(VK_MASK_KEY, false));
                        }
                        events.push(Ev(vk, false));
                        Ok::<(), ()>(())
                    });
                    if keys.strokes().next().is_none() {
                        mask.reset();
                    }
                }
            }
            events
        }

        // 1. Bare Shift press + release injects 0xE8 down+up before LSHIFT up.
        assert_eq!(
            run_sequence(&[("Shift", &[VK_LSHIFT], true), ("Shift", &[], false)], None),
            vec![
                Ev(VK_LSHIFT, true),
                Ev(VK_MASK_KEY, true),
                Ev(VK_MASK_KEY, false),
                Ev(VK_LSHIFT, false),
            ]
        );

        // 2. Emergency cancel mid-chord (Ctrl+Shift pressed, then released without primary key):
        //    injects 0xE8 once before releasing LSHIFT, preventing Ctrl+Shift & Shift IME toggle.
        assert_eq!(
            run_sequence(
                &[
                    ("Ctrl", &[VK_LCONTROL], true),
                    ("Shift", &[VK_LSHIFT], true),
                    ("Shift", &[], false),
                    ("Ctrl", &[], false),
                ],
                None,
            ),
            vec![
                Ev(VK_LCONTROL, true),
                Ev(VK_LSHIFT, true),
                Ev(VK_MASK_KEY, true),
                Ev(VK_MASK_KEY, false),
                Ev(VK_LSHIFT, false),
                Ev(VK_LCONTROL, false),
            ]
        );

        // 3. Bare Alt press + release injects 0xE8 before LMENU up (prevents menu-bar trap).
        assert_eq!(
            run_sequence(&[("Alt", &[VK_LMENU], true), ("Alt", &[], false)], None),
            vec![
                Ev(VK_LMENU, true),
                Ev(VK_MASK_KEY, true),
                Ev(VK_MASK_KEY, false),
                Ev(VK_LMENU, false),
            ]
        );

        // 4. Normal chord Ctrl+Shift+N emits ZERO mask keys.
        let chord = run_sequence(
            &[
                ("Ctrl", &[VK_LCONTROL], true),
                ("Shift", &[VK_LSHIFT], true),
                ("n", &[u16::from(b'N')], true),
                ("n", &[], false),
                ("Shift", &[], false),
                ("Ctrl", &[], false),
            ],
            None,
        );
        assert!(
            chord.iter().all(|e| e.0 != VK_MASK_KEY),
            "normal chord must not inject mask key: {chord:?}"
        );
        assert_eq!(
            chord,
            vec![
                Ev(VK_LCONTROL, true),
                Ev(VK_LSHIFT, true),
                Ev(u16::from(b'N'), true),
                Ev(u16::from(b'N'), false),
                Ev(VK_LSHIFT, false),
                Ev(VK_LCONTROL, false),
            ]
        );

        // 5. Single primary key ('b') emits ZERO mask keys.
        assert_eq!(
            run_sequence(&[("b", &[u16::from(b'B')], true), ("b", &[], false)], None),
            vec![Ev(u16::from(b'B'), true), Ev(u16::from(b'B'), false)]
        );

        // 6. Partial-press failure mid-symbol (LSHIFT succeeded, '1' failed -> unwind) masks LSHIFT.
        assert_eq!(
            run_sequence(&[("!", &[VK_LSHIFT, 0x31], true)], Some(0x31)),
            vec![
                Ev(VK_LSHIFT, true),
                Ev(VK_MASK_KEY, true),
                Ev(VK_MASK_KEY, false),
                Ev(VK_LSHIFT, false),
            ]
        );
    }

    #[test]
    fn canonical_modifier_aliases_pair_in_ledger_while_keeping_left_and_right_distinct() {
        // WIME-04: equivalent physical aliases normalize identically, while L/R stay distinct.
        assert_eq!(canonical_key_name("ShiftLeft"), "Shift");
        assert_eq!(canonical_key_name("shift"), "Shift");
        assert_eq!(canonical_key_name("LShift"), "Shift");
        assert_eq!(canonical_key_name("ShiftRight"), "RShift");
        assert_eq!(canonical_key_name("rshift"), "RShift");
        assert_eq!(canonical_key_name("control"), "Ctrl");
        assert_eq!(canonical_key_name("ControlLeft"), "Ctrl");
        assert_eq!(canonical_key_name("ControlRight"), "RCtrl");
        assert_eq!(canonical_key_name("LeftAlt"), "Alt");
        assert_eq!(canonical_key_name("AltGr"), "RAlt");
        assert_eq!(canonical_key_name("MetaLeft"), "Win");
        assert_eq!(canonical_key_name("MetaRight"), "RWin");
        assert_eq!(canonical_key_name("a"), "a");

        // Simulate KeyDown("ShiftLeft") -> KeyUp("shift") through the canonicalized ledger:
        // must hit held-release path, emit 0xE8 mask once, and zero out held strokes.
        let mut ledger: win32_plan::Keys<u16> = win32_plan::Keys::default();
        let mut mask = ModifierMaskTracker::default();
        let mut emitted = Vec::new();

        let press_name = canonical_key_name("ShiftLeft").into_owned();
        let press_vk = named_key(&press_name).expect("ShiftLeft VK");
        ledger
            .press(&press_name, [press_vk], |vk, down| {
                emitted.push((vk, down));
                if down {
                    mask.on_press_vk(vk);
                }
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(ledger.held(&canonical_key_name("shift")));
        assert!(!ledger.held(&canonical_key_name("ShiftRight")));

        let release_name = canonical_key_name("shift").into_owned();
        ledger
            .release(&release_name, |vk| {
                if mask.take_mask_before_release(vk) {
                    emitted.push((VK_MASK_KEY, true));
                    emitted.push((VK_MASK_KEY, false));
                }
                emitted.push((vk, false));
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(
            ledger.strokes().next().is_none(),
            "ShiftLeft down + shift up must empty the held stroke ledger"
        );
        assert_eq!(
            emitted,
            vec![
                (VK_LSHIFT, true),
                (VK_MASK_KEY, true),
                (VK_MASK_KEY, false),
                (VK_LSHIFT, false),
            ]
        );

        // Distinct Left + Right Shift must NOT alias each other.
        let l_name = canonical_key_name("ShiftLeft").into_owned();
        let r_name = canonical_key_name("ShiftRight").into_owned();
        ledger
            .press(&l_name, [VK_LSHIFT], |_, _| Ok::<(), ()>(()))
            .unwrap();
        ledger
            .press(&r_name, [VK_RSHIFT], |_, _| Ok::<(), ()>(()))
            .unwrap();
        ledger
            .release(&canonical_key_name("shift"), |_| Ok::<(), ()>(()))
            .unwrap();
        assert!(!ledger.held(&l_name));
        assert!(ledger.held(&r_name));
        ledger
            .release(&canonical_key_name("rshift"), |_| Ok::<(), ()>(()))
            .unwrap();
        assert!(ledger.strokes().next().is_none());
    }

    #[test]
    fn r2_win32_oem_punctuation_keys_map_to_chords_and_do_not_leak_bare_typing() {
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_2)), Some("/"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_5)), Some("\\"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_MINUS)), Some("-"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_PLUS)), Some("="));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_4)), Some("["));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_6)), Some("]"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_1)), Some(";"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_7)), Some("'"));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_COMMA)), Some(","));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_PERIOD)), Some("."));
        assert_eq!(vk_to_key_name(u32::from(VK_OEM_3)), Some("`"));

        // Bare printable punctuation must not be flagged as a standalone non-printable shortcut key.
        assert!(!is_non_printable_shortcut_key(u32::from(VK_OEM_2)));
        assert!(!is_non_printable_shortcut_key(0x31));

        // Simulate physical `Ctrl+/` and `Ctrl+Shift+1` through the real Win32 hook `Watch::on_key`.
        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT { x: 0, y: 0 });
        let make_ev = |vk: u16| KBDLLHOOKSTRUCT {
            vkCode: u32::from(vk),
            scanCode: 0,
            flags: 0,
            time: 0,
            dwExtraInfo: 0,
        };
        watch.on_key(&make_ev(VK_LCONTROL));
        let _ = rx.try_recv().expect("ctrl event");
        watch.on_key(&make_ev(VK_OEM_2));
        let slash_chord = rx.try_recv().expect("slash chord event").expect("ok event");
        match slash_chord.kind {
            InputKind::Key { key, pressed } => {
                assert!(pressed);
                assert_eq!(key, "Ctrl+/");
            }
            other => panic!("expected Ctrl+/ key event, got {other:?}"),
        }
        watch.on_key(&make_ev(VK_LSHIFT));
        let _ = rx.try_recv().expect("shift event");
        watch.on_key(&make_ev(0x31));
        let digit_chord = rx.try_recv().expect("digit chord event").expect("ok event");
        match digit_chord.kind {
            InputKind::Key { key, pressed } => {
                assert!(pressed);
                assert_eq!(key, "Ctrl+Shift+1");
            }
            other => panic!("expected Ctrl+Shift+1 key event, got {other:?}"),
        }
    }

    #[test]
    fn own_synthetic_tag_events_short_circuit_in_mouse_and_key_hooks() {
        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT { x: 900, y: 600 });

        let tagged_mouse = |message: u32, mouse_data: u32, flags: u32| {
            watch.on_mouse(
                message,
                &MSLLHOOKSTRUCT {
                    pt: POINT { x: 900, y: 600 },
                    mouseData: mouse_data,
                    flags,
                    time: 0,
                    dwExtraInfo: KIKI_SYNTHETIC_INPUT_TAG,
                },
            );
        };
        // Real SendInput sets LLMHF_INJECTED alongside our tag; also cover the tag alone.
        for flags in [LLMHF_INJECTED, 0] {
            tagged_mouse(WM_MOUSEMOVE, 0, flags);
            tagged_mouse(WM_LBUTTONDOWN, 0, flags);
            tagged_mouse(WM_LBUTTONUP, 0, flags);
            tagged_mouse(WM_RBUTTONDOWN, 0, flags);
            tagged_mouse(WM_MOUSEWHEEL, ((WHEEL_DELTA as i32) << 16) as u32, flags);
        }
        assert!(
            rx.try_recv().is_err(),
            "own synthetic mouse move/click/wheel must be filtered in the hook"
        );

        let tagged_key = |vk: u16, flags: u32| {
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: u32::from(vk),
                flags,
                dwExtraInfo: KIKI_SYNTHETIC_INPUT_TAG,
                ..Default::default()
            });
        };
        for flags in [LLKHF_INJECTED, 0] {
            // Double Escape, Backspace and modifiers from our own injection must never reach rx.
            tagged_key(VK_ESCAPE, flags);
            tagged_key(VK_ESCAPE, flags | LLKHF_UP);
            tagged_key(VK_ESCAPE, flags);
            tagged_key(VK_BACK, flags);
            tagged_key(VK_LCONTROL, flags);
            tagged_key(VK_LSHIFT, flags);
            tagged_key(VK_LMENU, flags);
            tagged_key(VK_LMENU, flags | LLKHF_UP);
        }
        assert!(
            rx.try_recv().is_err(),
            "own synthetic keyboard event must be filtered in the hook"
        );
        assert!(
            !watch.escape_down.get(),
            "own synthetic Escape must not touch escape_down"
        );
        assert!(
            !watch.ctrl_down() && !watch.alt_down() && !watch.shift_down(),
            "own synthetic modifiers must not pollute physical modifier state"
        );
        assert!(
            !watch.synthetic_alt_down(),
            "own synthetic Alt release must still clear synthetic Alt bookkeeping"
        );
    }

    #[test]
    fn own_synthetic_cursor_jump_keeps_next_physical_move_delta_honest() {
        use crate::control::coexistence::{PhysicalInputAction, PhysicalInputTracker};
        use cua_contract::{CoexistencePolicy, SessionState};

        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT { x: 10, y: 10 });
        let policy = CoexistencePolicy {
            auto_yield: true,
            ..Default::default()
        };
        let mut tracker = PhysicalInputTracker::default();

        // Own synthetic move jumps the cursor from (10, 10) to (900, 600).
        watch.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: 900, y: 600 },
                flags: LLMHF_INJECTED,
                dwExtraInfo: KIKI_SYNTHETIC_INPUT_TAG,
                ..Default::default()
            },
        );
        assert!(rx.try_recv().is_err(), "own synthetic jump must not reach the tracker");

        // A real 2px physical move right after the jump must only report dx=2, dy=0.
        watch.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: 902, y: 600 },
                flags: 0,
                dwExtraInfo: 0,
                ..Default::default()
            },
        );
        let event = rx.try_recv().expect("physical motion event").expect("ok event");
        assert_eq!(event.source, InputSource::Physical);
        match event.kind {
            InputKind::Motion { dx, dy } => {
                assert_eq!(
                    (dx, dy),
                    (2.0, 0.0),
                    "physical delta must not include the preceding synthetic jump"
                );
            }
            other => panic!("expected motion, got {other:?}"),
        }
        assert!(rx.try_recv().is_err());

        // 2px stays below deadband_px (6), so auto_yield does not misread it as human takeover.
        assert_eq!(
            tracker.evaluate(&policy, &event, SessionState::Running, true, false, false),
            PhysicalInputAction::Ignore
        );
    }

    fn listening(tracker: &crate::control::PhysicalInputTracker) -> (Watch, input_queue::Unread) {
        let (tx, rx) = input_queue::unread();
        let mut watch = Watch::new(tx, tracker.claims(), POINT::default());
        watch.own_window_in_front = || false;
        (watch, rx)
    }

    fn feed(watch: &Watch, vk: u16, flags: u32) -> Route {
        watch.on_key(&KBDLLHOOKSTRUCT {
            vkCode: u32::from(vk),
            flags,
            ..Default::default()
        })
    }

    #[test]
    fn the_emergency_stop_is_kept_from_the_program_in_front_and_still_stops() {
        use crate::control::{PhysicalInputAction, PhysicalInputTracker};
        let mut tracker = PhysicalInputTracker::default();
        let (watch, mut rx) = listening(&tracker);
        for vk in [VK_LCONTROL, VK_LMENU, VK_LSHIFT] {
            assert_eq!(feed(&watch, vk, 0), Route::Pass);
        }
        assert_eq!(feed(&watch, VK_BACK, 0), Route::Claim);
        assert!(watch.modifier_down(), "their releases need the mask key");
        let stops = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(Result::ok)
            .filter(|event| {
                tracker.evaluate(
                    &Default::default(),
                    event,
                    crate::control::SessionState::Running,
                    true,
                    false,
                    false,
                ) == PhysicalInputAction::Stop
            })
            .count();
        assert_eq!(stops, 1);

        assert_eq!(feed(&watch, VK_BACK, 0), Route::Withhold);
        for vk in [VK_LSHIFT, VK_LMENU, VK_LCONTROL] {
            assert_eq!(feed(&watch, vk, LLKHF_UP), Route::Pass);
        }
        assert_eq!(feed(&watch, VK_BACK, LLKHF_UP), Route::Withhold);
        assert_eq!(feed(&watch, VK_BACK, 0), Route::Pass, "a plain Backspace edits");
        assert!(!watch.modifier_down());
    }

    #[test]
    fn injected_chords_and_double_escape_reach_the_program_in_front() {
        let tracker = crate::control::PhysicalInputTracker::default();
        let (watch, _rx) = listening(&tracker);
        for vk in [VK_LCONTROL, VK_LMENU, VK_LSHIFT] {
            feed(&watch, vk, 0);
        }
        for flags in [LLKHF_INJECTED, LLKHF_INJECTED | LLKHF_UP] {
            assert_eq!(feed(&watch, VK_BACK, flags), Route::Pass);
        }
        for vk in [VK_LCONTROL, VK_LMENU, VK_LSHIFT] {
            feed(&watch, vk, LLKHF_UP);
        }
        for flags in [0, 0, LLKHF_UP, 0, LLKHF_UP] {
            assert_eq!(feed(&watch, VK_ESCAPE, flags), Route::Pass);
        }
    }

    #[test]
    fn a_shortcut_pressed_in_our_own_window_or_after_the_listener_left_passes() {
        let tracker = crate::control::PhysicalInputTracker::default();
        let chord = [VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_BACK];
        let (mut recording, _rx) = listening(&tracker);
        recording.own_window_in_front = || true;
        let (closed, rx) = listening(&tracker);
        drop(rx);
        for watch in [&recording, &closed] {
            for vk in chord {
                assert_eq!(feed(watch, vk, 0), Route::Pass);
            }
        }
    }

    #[test]
    fn releases_lost_in_a_gap_do_not_turn_later_typing_into_hotkeys() {
        let mut tracker = crate::control::PhysicalInputTracker::default();
        tracker.set_hotkeys_config(None, Some("Alt+T"), None, None, std::time::Duration::ZERO);
        let t = u16::from(b'T');
        let (watch, _rx) = listening(&tracker);
        feed(&watch, VK_LMENU, 0);
        assert_eq!(feed(&watch, t, 0), Route::Claim);
        watch.forget_held_keys();
        assert_eq!(feed(&watch, t, 0), Route::Pass);
    }

    #[test]
    fn physical_mouse_double_escape_and_estop_chord_still_pass_and_stop() {
        use crate::control::coexistence::{PhysicalInputAction, PhysicalInputTracker};
        use cua_contract::{CoexistencePolicy, SessionState};

        let (tx, mut rx) = input_queue::unread();
        let watch = Watch::new(tx, Arc::default(), POINT { x: 10, y: 10 });
        let policy = CoexistencePolicy {
            auto_yield: true,
            ..Default::default()
        };
        let mut tracker = PhysicalInputTracker::default();
        let eval_all = |rx: &mut input_queue::Unread,
                        tracker: &mut PhysicalInputTracker|
         -> Vec<(InputSource, InputKind, PhysicalInputAction)> {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(Result::ok)
                .map(|event| {
                    let action = tracker.evaluate(&policy, &event, SessionState::Running, true, false, false);
                    (event.source, event.kind, action)
                })
                .collect()
        };

        // 1. Physical mouse move above deadband passes through and pauses a running job.
        watch.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: 110, y: 110 },
                flags: 0,
                dwExtraInfo: 0,
                ..Default::default()
            },
        );
        let moved = eval_all(&mut rx, &mut tracker);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].0, InputSource::Physical);
        assert_eq!(moved[0].1, InputKind::Motion { dx: 100.0, dy: 100.0 });
        assert_eq!(moved[0].2, PhysicalInputAction::Pause);

        // 2. Physical left button down passes through as Physical.
        watch.on_mouse(
            WM_LBUTTONDOWN,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: 110, y: 110 },
                flags: 0,
                dwExtraInfo: 0,
                ..Default::default()
            },
        );
        let clicked = eval_all(&mut rx, &mut tracker);
        assert_eq!(clicked.len(), 1);
        assert_eq!(clicked[0].0, InputSource::Physical);
        match clicked[0].1 {
            InputKind::Button {
                button,
                pressed,
                on_overlay,
            } => {
                assert_eq!(button, MouseButton::Left);
                assert!(pressed);
                let expected = if on_overlay {
                    PhysicalInputAction::Ignore
                } else {
                    PhysicalInputAction::Pause
                };
                assert_eq!(clicked[0].2, expected);
            }
            ref other => panic!("expected button event, got {other:?}"),
        }

        // 3. Third-party injected mouse move (not our tag) still enters as Synthetic and is ignored.
        watch.on_mouse(
            WM_MOUSEMOVE,
            &MSLLHOOKSTRUCT {
                pt: POINT { x: 700, y: 300 },
                flags: LLMHF_INJECTED,
                dwExtraInfo: 0,
                ..Default::default()
            },
        );
        let foreign = eval_all(&mut rx, &mut tracker);
        assert_eq!(foreign.len(), 1);
        assert_eq!(foreign[0].0, InputSource::Synthetic);
        assert_eq!(foreign[0].2, PhysicalInputAction::Ignore);

        // 4. Physical double Escape still reaches the tracker and triggers Stop.
        for flags in [0, LLKHF_UP, 0] {
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: u32::from(VK_ESCAPE),
                flags,
                dwExtraInfo: 0,
                ..Default::default()
            });
        }
        let escapes = eval_all(&mut rx, &mut tracker);
        assert_eq!(
            escapes.len(),
            3,
            "physical double Escape must pass through: {escapes:?}"
        );
        assert!(
            escapes.iter().all(|(src, kind, _)| *src == InputSource::Physical
                && matches!(kind, InputKind::Key { key, .. } if key == "Escape")),
            "double Escape must stay physical: {escapes:?}"
        );
        assert!(
            escapes
                .iter()
                .any(|(_, _, action)| *action == PhysicalInputAction::Stop),
            "physical double Escape must trigger Stop: {escapes:?}"
        );

        // 5. Physical default E-stop chord Ctrl+Alt+Shift+Backspace still triggers Stop.
        for vk in [VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_BACK] {
            watch.on_key(&KBDLLHOOKSTRUCT {
                vkCode: u32::from(vk),
                flags: 0,
                dwExtraInfo: 0,
                ..Default::default()
            });
        }
        let chord = eval_all(&mut rx, &mut tracker);
        assert!(
            chord.iter().any(|(src, kind, action)| {
                *src == InputSource::Physical
                    && matches!(kind, InputKind::Key { key, pressed: true } if key == "Ctrl+Alt+Shift+Backspace")
                    && *action == PhysicalInputAction::Stop
            }),
            "physical Ctrl+Alt+Shift+Backspace must emit chord and trigger Stop: {chord:?}"
        );
    }
}
