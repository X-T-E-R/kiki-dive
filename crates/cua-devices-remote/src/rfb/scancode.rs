//! Thin Dive key-name / chord alias layer over the ported
//! `vnc_core::input` keysym and XT scancode tables.
//!
//! Every keysym and scancode value comes from
//! `crate::rfb::vnc_core::input::{keysym, scancode}`; this module only maps
//! Dive's key-token spelling (e.g. `"Ctrl"`, `"kp_plus"`, `"esc"`) onto the
//! physical DOM `KeyboardEvent.code` that the ported tables are keyed by.
//!
//! Deliberately contains NO danger-key filtering: every key and chord
//! (including `Ctrl+Alt+Delete` and `Ctrl+Alt+F1`) is resolved and dispatched
//! verbatim.

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::error::{RemoteDriverError, UnicodeCapabilityDetail};
use crate::rfb::vnc_core::input::keysym as xk;
use crate::rfb::vnc_core::input::{code_to_keysym, code_to_xt_scancode};

/// X11 keysyms for non-character keys, re-exported from the ported keysym
/// table under the historical names used by this crate.
pub mod keysyms {
    use super::xk;
    pub const BACK_SPACE: u32 = xk::XK_BACKSPACE;
    pub const TAB: u32 = xk::XK_TAB;
    pub const RETURN: u32 = xk::XK_RETURN;
    pub const ESCAPE: u32 = xk::XK_ESCAPE;
    pub const INSERT: u32 = xk::XK_INSERT;
    pub const DELETE: u32 = xk::XK_DELETE;
    pub const HOME: u32 = xk::XK_HOME;
    pub const END: u32 = xk::XK_END;
    pub const PAGE_UP: u32 = xk::XK_PAGE_UP;
    pub const PAGE_DOWN: u32 = xk::XK_PAGE_DOWN;
    pub const LEFT: u32 = xk::XK_LEFT;
    pub const UP: u32 = xk::XK_UP;
    pub const RIGHT: u32 = xk::XK_RIGHT;
    pub const DOWN: u32 = xk::XK_DOWN;
    pub const F1: u32 = xk::XK_F1;
    pub const F2: u32 = xk::XK_F1 + 1;
    pub const F3: u32 = xk::XK_F1 + 2;
    pub const F4: u32 = xk::XK_F1 + 3;
    pub const F5: u32 = xk::XK_F1 + 4;
    pub const F6: u32 = xk::XK_F1 + 5;
    pub const F7: u32 = xk::XK_F1 + 6;
    pub const F8: u32 = xk::XK_F1 + 7;
    pub const F9: u32 = xk::XK_F1 + 8;
    pub const F10: u32 = xk::XK_F1 + 9;
    pub const F11: u32 = xk::XK_F1 + 10;
    pub const F12: u32 = xk::XK_F1 + 11;
    pub const SHIFT_LEFT: u32 = xk::XK_SHIFT_L;
    pub const SHIFT_RIGHT: u32 = xk::XK_SHIFT_R;
    pub const CONTROL_LEFT: u32 = xk::XK_CONTROL_L;
    pub const CONTROL_RIGHT: u32 = xk::XK_CONTROL_R;
    pub const CAPS_LOCK: u32 = xk::XK_CAPS_LOCK;
    pub const META_LEFT: u32 = xk::XK_META_L;
    pub const META_RIGHT: u32 = xk::XK_META_R;
    pub const ALT_LEFT: u32 = xk::XK_ALT_L;
    pub const ALT_RIGHT: u32 = xk::XK_ALT_R;
    pub const SUPER_LEFT: u32 = xk::XK_SUPER_L;
    pub const SUPER_RIGHT: u32 = xk::XK_SUPER_R;
    pub const MENU: u32 = xk::XK_MENU;
    pub const PRINT: u32 = xk::XK_PRINT;
    pub const SYS_REQ: u32 = xk::XK_SYS_REQ;
    pub const SCROLL_LOCK: u32 = xk::XK_SCROLL_LOCK;
    pub const PAUSE: u32 = xk::XK_PAUSE;
    pub const NUM_LOCK: u32 = xk::XK_NUM_LOCK;
    pub const KEYPAD_ENTER: u32 = xk::XK_KP_ENTER;
    pub const KEYPAD_MULTIPLY: u32 = xk::XK_KP_MULTIPLY;
    pub const KEYPAD_ADD: u32 = xk::XK_KP_ADD;
    pub const KEYPAD_SUBTRACT: u32 = xk::XK_KP_SUBTRACT;
    pub const KEYPAD_DECIMAL: u32 = xk::XK_KP_DECIMAL;
    pub const KEYPAD_DIVIDE: u32 = xk::XK_KP_DIVIDE;
    pub const KEYPAD_0: u32 = xk::XK_KP_0;
    pub const KEYPAD_1: u32 = xk::XK_KP_0 + 1;
    pub const KEYPAD_2: u32 = xk::XK_KP_0 + 2;
    pub const KEYPAD_3: u32 = xk::XK_KP_0 + 3;
    pub const KEYPAD_4: u32 = xk::XK_KP_0 + 4;
    pub const KEYPAD_5: u32 = xk::XK_KP_0 + 5;
    pub const KEYPAD_6: u32 = xk::XK_KP_0 + 6;
    pub const KEYPAD_7: u32 = xk::XK_KP_0 + 7;
    pub const KEYPAD_8: u32 = xk::XK_KP_0 + 8;
    pub const KEYPAD_9: u32 = xk::XK_KP_0 + 9;
    pub const SPACE: u32 = xk::XK_SPACE;
}

/// A resolved physical/key keysym descriptor for RFB input dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RfbKey {
    pub name: &'static str,
    pub keysym: u32,
    pub xt_scancode: u32,
    pub is_modifier: bool,
}

/// Result of mapping a single ASCII character to an RFB keystroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AsciiRfbKey {
    pub keysym: u32,
    pub xt_scancode: u32,
    pub shift: bool,
}

/// All DOM `KeyboardEvent.code` values whose keysym table entry is a
/// printable ASCII character, used to reverse-map symbols to physical keys.
const PRINTABLE_DOM_CODES: &[&str] = &[
    "Digit1",
    "Digit2",
    "Digit3",
    "Digit4",
    "Digit5",
    "Digit6",
    "Digit7",
    "Digit8",
    "Digit9",
    "Digit0",
    "Minus",
    "Equal",
    "BracketLeft",
    "BracketRight",
    "Backslash",
    "Semicolon",
    "Quote",
    "Backquote",
    "Comma",
    "Period",
    "Slash",
    "Space",
    "KeyA",
    "KeyB",
    "KeyC",
    "KeyD",
    "KeyE",
    "KeyF",
    "KeyG",
    "KeyH",
    "KeyI",
    "KeyJ",
    "KeyK",
    "KeyL",
    "KeyM",
    "KeyN",
    "KeyO",
    "KeyP",
    "KeyQ",
    "KeyR",
    "KeyS",
    "KeyT",
    "KeyU",
    "KeyV",
    "KeyW",
    "KeyX",
    "KeyY",
    "KeyZ",
];

const LETTER_NAMES: [&str; 26] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
    "s", "t", "u", "v", "w", "x", "y", "z",
];
const DIGIT_NAMES: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
const FKEY_NAMES: [&str; 12] = [
    "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
];

fn unicode_unsupported(reason: String) -> RemoteDriverError {
    RemoteDriverError::UnicodeInputUnsupported {
        target_id: "rfb".to_owned(),
        reason: format!(
            "Unicode / non-ASCII input is unsupported on this RFB target without ExtendedClipboard or Guest Agent: {reason}."
        ),
        capabilities: UnicodeCapabilityDetail::default(),
    }
}

fn key_from_dom_unshifted(name: &'static str, dom: &str, is_modifier: bool) -> Option<RfbKey> {
    if !is_modifier && code_to_xt_scancode(dom).is_none() {
        return None;
    }
    // Modifier keys have no shifted variant; their base keysym is fixed.
    let keysym = code_to_keysym(dom, false)?;
    let xt_scancode = code_to_xt_scancode(dom)?;
    Some(RfbKey {
        name,
        keysym,
        xt_scancode,
        is_modifier,
    })
}

/// Static alias table: Dive canonical key token -> (name, DOM code, modifier).
fn alias_entry(alias: &str) -> Option<(&'static str, &'static str, bool)> {
    Some(match alias {
        // Modifiers
        "shift" | "lshift" | "shift_l" | "shiftleft" => ("shift", "ShiftLeft", true),
        "rshift" | "shift_r" | "shiftright" => ("rshift", "ShiftRight", true),
        "ctrl" | "control" | "lctrl" | "ctrl_l" | "controlleft" => {
            ("ctrl", "ControlLeft", true)
        }
        "rctrl" | "ctrl_r" | "controlright" => ("rctrl", "ControlRight", true),
        "alt" | "lalt" | "alt_l" | "altleft" | "option" => ("alt", "AltLeft", true),
        "ralt" | "alt_r" | "altright" | "altgr" => ("ralt", "AltRight", true),
        "win" | "lwin" | "meta" | "meta_l" | "super" | "super_l" | "superleft" | "cmd"
        | "command" => ("win", "MetaLeft", true),
        "rwin" | "meta_r" | "super_r" | "superright" => ("rwin", "MetaRight", true),
        // Control & whitespace
        "esc" | "escape" => ("esc", "Escape", false),
        "backspace" | "bksp" => ("backspace", "Backspace", false),
        "tab" => ("tab", "Tab", false),
        "enter" | "return" | "ret" => ("enter", "Enter", false),
        "space" | "spacebar" | "spc" => ("space", "Space", false),
        "capslock" | "caps_lock" => ("capslock", "CapsLock", false),
        "numlock" | "num_lock" => ("numlock", "NumLock", false),
        "scrolllock" | "scroll_lock" => ("scrolllock", "ScrollLock", false),
        // Navigation & extended keys
        "home" => ("home", "Home", false),
        "up" | "arrowup" => ("up", "ArrowUp", false),
        "pageup" | "pgup" => ("pageup", "PageUp", false),
        "left" | "arrowleft" => ("left", "ArrowLeft", false),
        "right" | "arrowright" => ("right", "ArrowRight", false),
        "end" => ("end", "End", false),
        "down" | "arrowdown" => ("down", "ArrowDown", false),
        "pagedown" | "pgdn" => ("pagedown", "PageDown", false),
        "insert" | "ins" => ("insert", "Insert", false),
        "delete" | "del" => ("delete", "Delete", false),
        // System & application
        "printscreen" | "prtsc" | "print" => ("printscreen", "PrintScreen", false),
        "pause" | "break" => ("pause", "Pause", false),
        "menu" | "apps" | "contextmenu" | "compose" => ("menu", "ContextMenu", false),
        // Punctuation
        "-" | "minus" => ("minus", "Minus", false),
        "=" | "equal" => ("equal", "Equal", false),
        "[" | "bracketleft" | "bracket_left" => ("bracket_left", "BracketLeft", false),
        "]" | "bracketright" | "bracket_right" => ("bracket_right", "BracketRight", false),
        ";" | "semicolon" => ("semicolon", "Semicolon", false),
        "'" | "quote" | "apostrophe" => ("apostrophe", "Quote", false),
        "`" | "backquote" | "grave" | "grave_accent" => ("grave_accent", "Backquote", false),
        "\\" | "backslash" => ("backslash", "Backslash", false),
        "," | "comma" => ("comma", "Comma", false),
        "." | "period" | "dot" => ("dot", "Period", false),
        "/" | "slash" => ("slash", "Slash", false),
        // Keypad
        "kp_0" | "numpad0" => ("kp_0", "Numpad0", false),
        "kp_1" | "numpad1" => ("kp_1", "Numpad1", false),
        "kp_2" | "numpad2" => ("kp_2", "Numpad2", false),
        "kp_3" | "numpad3" => ("kp_3", "Numpad3", false),
        "kp_4" | "numpad4" => ("kp_4", "Numpad4", false),
        "kp_5" | "numpad5" => ("kp_5", "Numpad5", false),
        "kp_6" | "numpad6" => ("kp_6", "Numpad6", false),
        "kp_7" | "numpad7" => ("kp_7", "Numpad7", false),
        "kp_8" | "numpad8" => ("kp_8", "Numpad8", false),
        "kp_9" | "numpad9" => ("kp_9", "Numpad9", false),
        "kp_multiply" | "numpadmultiply" => ("kp_multiply", "NumpadMultiply", false),
        "kp_subtract" | "numpadsubtract" => ("kp_subtract", "NumpadSubtract", false),
        "kp_add" | "numpadadd" => ("kp_add", "NumpadAdd", false),
        "kp_decimal" | "numpaddecimal" => ("kp_decimal", "NumpadDecimal", false),
        "kp_enter" | "numpadenter" => ("kp_enter", "NumpadEnter", false),
        "kp_divide" | "numpaddivide" => ("kp_divide", "NumpadDivide", false),
        _ => return None,
    })
}

fn key_from_alias(alias: &str) -> Option<RfbKey> {
    // Single lowercase letters and digits map to DOM `KeyX` / `DigitN` codes;
    // f1..f12 map to `F1`..`F12`. Only names and spellings live here, never
    // wire values.
    let bytes = alias.as_bytes();
    if bytes.len() == 1 {
        let b = bytes[0];
        if b.is_ascii_lowercase() {
            let dom = format!("Key{}", alias.to_ascii_uppercase());
            return key_from_dom_unshifted(LETTER_NAMES[usize::from(b - b'a')], &dom, false);
        }
        if b.is_ascii_digit() {
            // DOM code spelling is `Digit<digit>`; never splice the ASCII byte
            // value (that produced `Digit49` and missed the ported tables).
            let dom = format!("Digit{alias}");
            return key_from_dom_unshifted(DIGIT_NAMES[usize::from(b - b'0')], &dom, false);
        }
    }
    if let Some(n) = alias.strip_prefix('f').and_then(|r| r.parse::<usize>().ok())
        && (1..=12).contains(&n)
    {
        let dom = format!("F{n}");
        return key_from_dom_unshifted(FKEY_NAMES[n - 1], &dom, false);
    }
    let (name, dom, is_modifier) = alias_entry(alias)?;
    key_from_dom_unshifted(name, dom, is_modifier)
}

fn modifier_from_alias(alias: &'static str) -> RfbKey {
    key_from_alias(alias).unwrap_or(RfbKey {
        name: alias,
        keysym: 0,
        xt_scancode: 0,
        is_modifier: true,
    })
}

/// `ShiftLeft` descriptor, the first half of any shifted key token.
pub static SHIFT_LEFT_KEY: LazyLock<RfbKey> = LazyLock::new(|| modifier_from_alias("shift"));

/// All modifier keys, released conservatively on reconnect/disconnect paths.
pub static ALL_MODIFIER_KEYS: LazyLock<[RfbKey; 8]> = LazyLock::new(|| {
    [
        modifier_from_alias("shift"),
        modifier_from_alias("rshift"),
        modifier_from_alias("ctrl"),
        modifier_from_alias("rctrl"),
        modifier_from_alias("alt"),
        modifier_from_alias("ralt"),
        modifier_from_alias("win"),
        modifier_from_alias("rwin"),
    ]
});

fn plus_key() -> RfbKey {
    RfbKey {
        name: "plus",
        keysym: code_to_keysym("Equal", true).unwrap_or(keysyms::KEYPAD_ADD),
        xt_scancode: code_to_xt_scancode("Equal").unwrap_or(0),
        is_modifier: false,
    }
}

fn sysrq_key() -> RfbKey {
    RfbKey {
        name: "sysrq",
        keysym: keysyms::SYS_REQ,
        xt_scancode: code_to_xt_scancode("PrintScreen").unwrap_or(0),
        is_modifier: false,
    }
}

/// Resolve a single printable ASCII character (already known to be 0x20..=0x7e)
/// to its base DOM code, using the ported keysym/scancode tables.
fn dom_code_for_unshifted_char(cp: u32) -> Option<&'static str> {
    PRINTABLE_DOM_CODES.iter().copied().find(|dom| {
        code_to_keysym(dom, false) == Some(cp) && code_to_xt_scancode(dom).is_some()
    })
}

/// Resolve a shifted printable ASCII symbol (e.g. `!`, `+`, `?`) to the DOM
/// code whose shifted keysym equals `cp` and whose base keysym differs.
fn shifted_dom_code_for_char(cp: u32) -> Option<&'static str> {
    PRINTABLE_DOM_CODES.iter().copied().find(|dom| {
        code_to_keysym(dom, true) == Some(cp)
            && code_to_keysym(dom, false) != Some(cp)
            && code_to_xt_scancode(dom).is_some()
    })
}

/// Returns true when every character in `text` is a supported ASCII character for
/// direct XT keystrokes.
#[must_use]
pub fn is_ascii_only_text(text: &str) -> bool {
    text.bytes()
        .all(|b| matches!(b, 0x08 | 0x09 | 0x0a | 0x0d) || (0x20..=0x7e).contains(&b))
}

/// Maps a single ASCII character to `{ keysym, xt_scancode, shift }`.
///
/// Returns [`RemoteDriverError::UnicodeInputUnsupported`] for non-ASCII
/// characters.
pub fn ascii_char_to_rfb_key(ch: char) -> Result<AsciiRfbKey, RemoteDriverError> {
    let cp = ch as u32;
    if cp == 0x0a || cp == 0x0d {
        return Ok(AsciiRfbKey {
            keysym: keysyms::RETURN,
            xt_scancode: code_to_xt_scancode("Enter").unwrap_or(0),
            shift: false,
        });
    }
    if cp == 0x09 {
        return Ok(AsciiRfbKey {
            keysym: keysyms::TAB,
            xt_scancode: code_to_xt_scancode("Tab").unwrap_or(0),
            shift: false,
        });
    }
    if cp == 0x08 {
        return Ok(AsciiRfbKey {
            keysym: keysyms::BACK_SPACE,
            xt_scancode: code_to_xt_scancode("Backspace").unwrap_or(0),
            shift: false,
        });
    }
    if !(0x20..=0x7e).contains(&cp) {
        let reason = format!("character {:?} (U+{:04X})", ch, cp);
        return Err(unicode_unsupported(reason));
    }

    if ch.is_ascii_lowercase() {
        let dom = dom_code_for_unshifted_char(cp).ok_or_else(|| {
            RemoteDriverError::InvalidArguments(format!("Unsupported RFB key: {ch:?}"))
        })?;
        return Ok(AsciiRfbKey {
            keysym: cp,
            xt_scancode: code_to_xt_scancode(dom).unwrap_or(0),
            shift: false,
        });
    }
    if ch.is_ascii_uppercase() {
        let lower_cp = ch.to_ascii_lowercase() as u32;
        let dom = PRINTABLE_DOM_CODES
            .iter()
            .copied()
            .find(|dom| {
                code_to_keysym(dom, true) == Some(cp)
                    && code_to_keysym(dom, false) == Some(lower_cp)
                    && code_to_xt_scancode(dom).is_some()
            })
            .ok_or_else(|| {
                RemoteDriverError::InvalidArguments(format!("Unsupported RFB key: {ch:?}"))
            })?;
        return Ok(AsciiRfbKey {
            keysym: cp,
            xt_scancode: code_to_xt_scancode(dom).unwrap_or(0),
            shift: true,
        });
    }
    if ch.is_ascii_digit() {
        let dom = dom_code_for_unshifted_char(cp).ok_or_else(|| {
            RemoteDriverError::InvalidArguments(format!("Unsupported RFB key: {ch:?}"))
        })?;
        return Ok(AsciiRfbKey {
            keysym: cp,
            xt_scancode: code_to_xt_scancode(dom).unwrap_or(0),
            shift: false,
        });
    }
    if let Some(dom) = dom_code_for_unshifted_char(cp) {
        return Ok(AsciiRfbKey {
            keysym: cp,
            xt_scancode: code_to_xt_scancode(dom).unwrap_or(0),
            shift: false,
        });
    }
    if let Some(dom) = shifted_dom_code_for_char(cp) {
        return Ok(AsciiRfbKey {
            keysym: cp,
            xt_scancode: code_to_xt_scancode(dom).unwrap_or(0),
            shift: true,
        });
    }

    Err(unicode_unsupported(format!(
        "character {:?} (U+{:04X})",
        ch, cp
    )))
}

fn shifted_symbol_name(cp: u32) -> &'static str {
    match cp {
        0x21 => "!",
        0x40 => "@",
        0x23 => "#",
        0x24 => "$",
        0x25 => "%",
        0x5e => "^",
        0x26 => "&",
        0x2a => "*",
        0x28 => "(",
        0x29 => ")",
        0x5f => "_",
        0x2b => "plus",
        0x7b => "{",
        0x7d => "}",
        0x3a => ":",
        0x22 => "\"",
        0x7e => "~",
        0x7c => "|",
        0x3c => "<",
        0x3e => ">",
        0x3f => "?",
        _ => "symbol",
    }
}

/// Resolves a single key token into an ordered list of RFB key entries
/// (usually 1, or `[shift, key]` for shifted symbols like `"+"`).
pub fn resolve_key_token(token: &str) -> Result<Vec<RfbKey>, RemoteDriverError> {
    let raw = token.trim();
    if raw.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "Empty RFB key token.".to_owned(),
        ));
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "plus" || raw == "+" {
        return Ok(vec![*SHIFT_LEFT_KEY, plus_key()]);
    }
    if lower == "sysrq" {
        return Ok(vec![sysrq_key()]);
    }
    if let Some(entry) = key_from_alias(lower.as_str()) {
        return Ok(vec![entry]);
    }
    let mut chars = raw.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let cp = ch as u32;
        if cp <= 0x7e {
            if let Some(dom) = shifted_dom_code_for_char(cp) {
                let xt_scancode = code_to_xt_scancode(dom).unwrap_or(0);
                return Ok(vec![
                    *SHIFT_LEFT_KEY,
                    RfbKey {
                        name: shifted_symbol_name(cp),
                        keysym: cp,
                        xt_scancode,
                        is_modifier: false,
                    },
                ]);
            }
        } else {
            return Err(unicode_unsupported(format!("key token {raw:?}")));
        }
    } else if let Some(first) = raw.chars().next() {
        if (first as u32) > 0x7e {
            return Err(unicode_unsupported(format!("key token {raw:?}")));
        }
    }
    Err(RemoteDriverError::InvalidArguments(format!(
        "Unsupported RFB key token: {raw:?}"
    )))
}

/// Normalizes a key chord string (e.g. `"Ctrl+Alt+Delete"`, `"Win+R"`, `"+"`)
/// into ordered RFB key descriptors.
pub fn normalize_rfb_key_chord(chord: &str) -> Result<Vec<RfbKey>, RemoteDriverError> {
    let raw = chord.trim();
    if raw.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "RFB key chord string cannot be empty.".to_owned(),
        ));
    }
    let tokens: Vec<String> = if raw == "+" {
        vec!["+".to_owned()]
    } else if let Some(prefix) = raw.strip_suffix("++") {
        let mut parts: Vec<String> = prefix
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        parts.push("+".to_owned());
        parts
    } else {
        raw.split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    if tokens.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "Invalid RFB key chord: {raw:?}"
        )));
    }

    let mut out = Vec::new();
    let mut seen_mod: HashSet<u32> = HashSet::new();
    let mut seen_key: HashSet<(u32, u32)> = HashSet::new();
    for tok in &tokens {
        for entry in resolve_key_token(tok)? {
            if entry.is_modifier {
                if !seen_mod.insert(entry.xt_scancode) {
                    continue;
                }
            } else if !seen_key.insert((entry.xt_scancode, entry.keysym)) {
                continue;
            }
            out.push(entry);
        }
    }
    Ok(out)
}
