//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/types.rs` and the RFB-relevant parts of
//! `crates/remote-core/src/{geometry,events}.rs`.

pub use crate::rfb::vnc_core::pixel::format::PixelFormat;

// ---------------------------------------------------------------------------
// Encodings (RFB §7.8 / rfbproto.h)
// ---------------------------------------------------------------------------
pub mod encoding {
    pub const RAW: i32 = 0;
    pub const COPY_RECT: i32 = 1;
    pub const ZLIB: i32 = 6;

    // pseudo-encodings
    pub const PSEUDO_DESKTOP_SIZE: i32 = -223;
    pub const PSEUDO_LAST_RECT: i32 = -224;
    pub const PSEUDO_QEMU_LED_STATE: i32 = -261;
    pub const PSEUDO_QEMU_EXT_KEY_EVENT: i32 = -258;
    pub const PSEUDO_CURSOR: i32 = -239;
    pub const PSEUDO_X_CURSOR: i32 = -240;
    pub const PSEUDO_CURSOR_WITH_ALPHA: i32 = -314;
    pub const PSEUDO_DESKTOP_NAME: i32 = -307;
    pub const PSEUDO_EXTENDED_DESKTOP_SIZE: i32 = -308;
    pub const PSEUDO_FENCE: i32 = -312;
    pub const PSEUDO_CONTINUOUS_UPDATES: i32 = -313;
    pub const PSEUDO_EXTENDED_MOUSE_BUTTONS: i32 = -316;
    pub const PSEUDO_EXTENDED_CLIPBOARD: i32 = 0xc0a1_e5ce_u32 as i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn area(&self) -> usize {
        self.width as usize * self.height as usize
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Decoded rectangle payload (trimmed to Raw/Zlib RGBA and CopyRect).
#[derive(Debug, Clone)]
pub enum RectPayload {
    /// Tightly packed RGBA8888, `rect.width * rect.height * 4` bytes.
    Rgba(Vec<u8>),
    /// Copy from elsewhere in the framebuffer.
    CopyRect { src_x: u16, src_y: u16 },
}

#[derive(Debug, Clone)]
pub struct DecodedRect {
    pub rect: Rect,
    pub payload: RectPayload,
}

#[derive(Debug, Clone)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// RGBA8888.
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenInfo {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
    pub primary: bool,
}
