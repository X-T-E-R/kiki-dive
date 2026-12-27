//! Ported from DeskVNC (https://github.com/psmux/DeskVNC) crates/vnc-core/src/input/mod.rs
//!
//! Input mapping and wire encoding: keysyms, XT scancodes, pointer events,
//! and pressed-key tracking (PRD/06).
//!
//! All encoders here are pure functions producing complete client-to-server
//! RFB messages (message type byte included), big-endian.

pub mod keysym;
pub mod scancode;

pub use keysym::*;
pub use scancode::code_to_xt_scancode;

/// Pointer button-mask bits (PRD/06 §1.1). The base wire mask is a u8; bits
/// 8/9 are our extension carrying Back/Forward for the ExtendedMouseButtons
/// pseudo-encoding (−316).
pub mod buttons {
    pub const LEFT: u16 = 1 << 0;
    pub const MIDDLE: u16 = 1 << 1;
    pub const RIGHT: u16 = 1 << 2;
    pub const WHEEL_UP: u16 = 1 << 3;
    pub const WHEEL_DOWN: u16 = 1 << 4;
    pub const WHEEL_LEFT: u16 = 1 << 5;
    pub const WHEEL_RIGHT: u16 = 1 << 6;
    /// Bit 7 is the legacy Back button, reused as the extended-message marker
    /// once ExtendedMouseButtons has been negotiated.
    pub const LEGACY_BACK: u16 = 1 << 7;
    /// Back, when using [`crate::input::encode_extended_pointer_event`].
    pub const BACK: u16 = 1 << 8;
    /// Forward, when using [`crate::input::encode_extended_pointer_event`].
    pub const FORWARD: u16 = 1 << 9;
}

/// KeyEvent (message 4): `[4, down, pad, pad, keysym:u32]`.
pub fn encode_key_event(keysym: u32, down: bool) -> [u8; 8] {
    let k = keysym.to_be_bytes();
    [4, down as u8, 0, 0, k[0], k[1], k[2], k[3]]
}

/// PointerEvent (message 5): `[5, mask:u8, x:u16, y:u16]`.
///
/// The standard wire mask is a u8; we accept a u16 so callers can hold
/// extended-button state in one value, but only the low byte is written here.
/// Use [`encode_extended_pointer_event`] once ExtendedMouseButtons (−316) has
/// been negotiated and Back/Forward are involved.
pub fn encode_pointer_event(x: u16, y: u16, mask: u16) -> [u8; 6] {
    let xb = x.to_be_bytes();
    let yb = y.to_be_bytes();
    [5, (mask & 0xff) as u8, xb[0], xb[1], yb[0], yb[1]]
}

/// Extended PointerEvent for ExtendedMouseButtons (−316): bit 7 of the wire
/// mask is set as the extension marker and one extra byte follows
/// (bit 0 = Back, bit 1 = Forward), taken from mask bits 8/9.
pub fn encode_extended_pointer_event(x: u16, y: u16, mask: u16) -> Vec<u8> {
    let xb = x.to_be_bytes();
    let yb = y.to_be_bytes();
    let low = ((mask & 0x7f) as u8) | 0x80;
    let extra = ((mask >> 8) & 0x03) as u8;
    vec![5, low, xb[0], xb[1], yb[0], yb[1], extra]
}

/// QEMU Extended Key Event (message 255, submessage 0):
/// `[255, 0, down:u16, keysym:u32, keycode:u32]` where keycode is an XT set-1
/// scancode (see [`code_to_xt_scancode`]).
pub fn encode_qemu_key_event(keysym: u32, keycode: u32, down: bool) -> [u8; 12] {
    let d = (down as u16).to_be_bytes();
    let k = keysym.to_be_bytes();
    let c = keycode.to_be_bytes();
    [
        255, 0, d[0], d[1], k[0], k[1], k[2], k[3], c[0], c[1], c[2], c[3],
    ]
}

/// Unicode codepoint -> keysym.
///
/// ASCII printable and Latin-1 high range map directly (keysym == codepoint);
/// a handful of control characters map to their TTY keysyms; everything else
/// uses the `0x01000000 + codepoint` rule (PRD/06 §2.1).
pub fn char_to_keysym(c: char) -> u32 {
    let cp = c as u32;
    match cp {
        0x20..=0x7e | 0xa0..=0xff => cp,
        0x08 => XK_BACKSPACE,
        0x09 => XK_TAB,
        0x0a | 0x0d => XK_RETURN,
        0x1b => XK_ESCAPE,
        0x7f => XK_DELETE,
        _ => UNICODE_KEYSYM_OFFSET + cp,
    }
}

/// Tracks keysyms we believe are currently held down on the server, so we can
/// release everything on blur/disconnect (the stuck-modifier fix, PRD/06 §2.1).
#[derive(Debug, Default)]
pub struct PressedKeys {
    /// Insertion-ordered; no duplicates.
    keys: Vec<u32>,
}

impl PressedKeys {
    pub fn new() -> Self {
        Self { keys: Vec::new() }
    }

    /// Record a key-down. Idempotent (client-side auto-repeat sends repeated
    /// downs).
    pub fn press(&mut self, keysym: u32) {
        if !self.keys.contains(&keysym) {
            self.keys.push(keysym);
        }
    }

    /// Record a key-up.
    pub fn release(&mut self, keysym: u32) {
        self.keys.retain(|&k| k != keysym);
    }

    /// Remove and return every held key, most-recently-pressed first, so
    /// chords unwind in reverse order (character before modifier).
    pub fn drain_all(&mut self) -> Vec<u32> {
        let mut out = std::mem::take(&mut self.keys);
        out.reverse();
        out
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}
