//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/remote-pixel/src/format.rs` (RFB `PixelFormat` half only; RDP
//! `Format` removed) plus the RGBA8888 canonical format constant.

/// The RFB wire pixel format (RFB §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub depth: u8,
    pub big_endian: bool,
    pub true_colour: bool,
    pub red_max: u16,
    pub green_max: u16,
    pub blue_max: u16,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

impl PixelFormat {
    /// 32bpp true colour, little endian, BGRA byte order in memory.
    pub const fn bgra8888() -> Self {
        Self {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_colour: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
        }
    }

    /// 32bpp true colour, little endian, RGBA byte order in memory: the
    /// canonical format this client requests so raw wire bytes can be
    /// interpreted as RGBA8888 with no channel swizzle.
    pub const RGBA8888: Self = Self {
        bits_per_pixel: 32,
        depth: 24,
        big_endian: false,
        true_colour: true,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 0,
        green_shift: 8,
        blue_shift: 16,
    };

    /// 8-bit palette (256 colours).
    pub const fn palette8() -> Self {
        Self {
            bits_per_pixel: 8,
            depth: 8,
            big_endian: false,
            true_colour: false,
            red_max: 0,
            green_max: 0,
            blue_max: 0,
            red_shift: 0,
            green_shift: 0,
            blue_shift: 0,
        }
    }

    /// 16-bit true colour, 5 bits red, 6 green, 5 blue.
    pub const fn rgb565() -> Self {
        Self {
            bits_per_pixel: 16,
            depth: 16,
            big_endian: false,
            true_colour: true,
            red_max: 31,
            green_max: 63,
            blue_max: 31,
            red_shift: 11,
            green_shift: 5,
            blue_shift: 0,
        }
    }

    /// rgb222: 64 colours.
    pub const fn rgb222() -> Self {
        Self {
            bits_per_pixel: 8,
            depth: 6,
            big_endian: false,
            true_colour: true,
            red_max: 3,
            green_max: 3,
            blue_max: 3,
            red_shift: 4,
            green_shift: 2,
            blue_shift: 0,
        }
    }

    pub fn bytes_per_pixel(&self) -> usize {
        (self.bits_per_pixel as usize) / 8
    }
}
