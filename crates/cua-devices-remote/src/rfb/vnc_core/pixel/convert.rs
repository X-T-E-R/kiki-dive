//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/remote-pixel/src/convert.rs` (RFB half only: colour map, raw pixel
//! value assembly, scaling, RGBA conversion; the RDP row/image converter and
//! destination abstraction are not ported).

use crate::rfb::vnc_core::pixel::format::PixelFormat;

/// Server colour map (SetColourMapEntries, RFB §7.6.2), used when the pixel
/// format is not true-colour.
#[derive(Debug, Clone)]
pub struct ColourMap {
    entries: [[u8; 3]; 256],
}

impl Default for ColourMap {
    fn default() -> Self {
        // Grayscale identity ramp, a sane fallback if a buggy server sends
        // indexed pixels before the map.
        let mut entries = [[0u8; 3]; 256];
        for (i, e) in entries.iter_mut().enumerate() {
            *e = [i as u8; 3];
        }
        Self { entries }
    }
}

impl ColourMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install entries starting at `first`. Out-of-range entries are ignored.
    pub fn set_entries(&mut self, first: usize, rgb: &[[u8; 3]]) {
        for (i, e) in rgb.iter().enumerate() {
            if let Some(slot) = self.entries.get_mut(first + i) {
                *slot = *e;
            }
        }
    }

    #[inline]
    pub fn lookup(&self, index: u8) -> [u8; 3] {
        self.entries[index as usize]
    }
}

/// Assemble a raw pixel value from `len` bytes honouring endianness.
#[inline]
pub fn raw_pixel_value(bytes: &[u8], big_endian: bool) -> u32 {
    let mut v: u32 = 0;
    if big_endian {
        for &b in bytes {
            v = (v << 8) | b as u32;
        }
    } else {
        for &b in bytes.iter().rev() {
            v = (v << 8) | b as u32;
        }
    }
    v
}

/// Scale a channel value in `0..=max` to `0..=255` with rounding.
#[inline]
pub fn scale_channel(c: u32, max: u16) -> u8 {
    if max == 0 {
        0
    } else {
        ((c * 255 + (max as u32) / 2) / max as u32) as u8
    }
}

/// Convert one raw pixel value (already endian-assembled) to RGBA.
#[inline]
pub fn value_to_rgba(v: u32, pf: &PixelFormat, map: Option<&ColourMap>) -> [u8; 4] {
    if pf.true_colour {
        let r = scale_channel((v >> pf.red_shift) & pf.red_max as u32, pf.red_max);
        let g = scale_channel((v >> pf.green_shift) & pf.green_max as u32, pf.green_max);
        let b = scale_channel((v >> pf.blue_shift) & pf.blue_max as u32, pf.blue_max);
        [r, g, b, 255]
    } else {
        let idx = (v & 0xff) as u8;
        let [r, g, b] = match map {
            Some(m) => m.lookup(idx),
            None => [idx; 3],
        };
        [r, g, b, 255]
    }
}

/// Convert one raw wire pixel (`pf.bytes_per_pixel()` bytes) to RGBA.
#[inline]
pub fn pixel_to_rgba(bytes: &[u8], pf: &PixelFormat, map: Option<&ColourMap>) -> [u8; 4] {
    value_to_rgba(raw_pixel_value(bytes, pf.big_endian), pf, map)
}

/// Convert `count` packed wire pixels to RGBA8888.
///
/// The output is always `count * 4` bytes; if `src` is shorter than
/// `count * bytes_per_pixel` the remainder is opaque black.
pub fn convert_to_rgba(src: &[u8], pf: &PixelFormat, count: usize) -> Vec<u8> {
    convert_to_rgba_mapped(src, pf, count, None)
}

/// Largest channel `max` for which the scaling division is hoisted into a
/// lookup table. Covers every real-world layout (5/6/8/10-bit channels).
const LUT_LEN: usize = 1024;
/// Below this pixel count, building the tables costs more than it saves.
const LUT_MIN_PIXELS: usize = 512;

/// Per-channel `0..=max` -> `0..=255` tables.
struct ChannelLuts {
    r: [u8; LUT_LEN],
    g: [u8; LUT_LEN],
    b: [u8; LUT_LEN],
}

impl ChannelLuts {
    fn build(pf: &PixelFormat) -> Option<Self> {
        let (rm, gm, bm) = (pf.red_max, pf.green_max, pf.blue_max);
        if rm as usize >= LUT_LEN || gm as usize >= LUT_LEN || bm as usize >= LUT_LEN {
            return None;
        }
        let mut luts = Self {
            r: [0; LUT_LEN],
            g: [0; LUT_LEN],
            b: [0; LUT_LEN],
        };
        for (max, lut) in [(rm, &mut luts.r), (gm, &mut luts.g), (bm, &mut luts.b)] {
            for (c, slot) in lut.iter_mut().enumerate().take(max as usize + 1) {
                *slot = scale_channel(c as u32, max);
            }
        }
        Some(luts)
    }
}

/// Endian-assemble each `bpp`-byte wire pixel and write `f(value)` to `dst`.
#[inline]
fn map_pixels<F: Fn(u32) -> [u8; 4]>(src: &[u8], dst: &mut [u8], bpp: usize, be: bool, f: F) {
    macro_rules! walk {
        ($n:expr, $get:expr) => {{
            let get = $get;
            for (s, d) in src
                .chunks_exact($n)
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                d.copy_from_slice(&f(get(s)));
            }
        }};
    }
    match (bpp, be) {
        (1, _) => walk!(1, |s: &[u8]| s[0] as u32),
        (2, false) => walk!(2, |s: &[u8]| u16::from_le_bytes([s[0], s[1]]) as u32),
        (2, true) => walk!(2, |s: &[u8]| u16::from_be_bytes([s[0], s[1]]) as u32),
        (3, false) => walk!(3, |s: &[u8]| u32::from_le_bytes([s[0], s[1], s[2], 0])),
        (3, true) => walk!(3, |s: &[u8]| u32::from_be_bytes([0, s[0], s[1], s[2]])),
        (4, false) => walk!(4, |s: &[u8]| u32::from_le_bytes([s[0], s[1], s[2], s[3]])),
        (4, true) => walk!(4, |s: &[u8]| u32::from_be_bytes([s[0], s[1], s[2], s[3]])),
        _ => {}
    }
}

/// True for 32bpp little-endian BGRA, the format we always try to negotiate.
#[inline]
fn is_canonical_bgra(pf: &PixelFormat) -> bool {
    pf.true_colour
        && pf.bits_per_pixel == 32
        && !pf.big_endian
        && pf.red_max == 255
        && pf.green_max == 255
        && pf.blue_max == 255
        && pf.red_shift == 16
        && pf.green_shift == 8
        && pf.blue_shift == 0
}

/// As [`convert_to_rgba`] but with an optional colour map for indexed mode.
pub fn convert_to_rgba_mapped(
    src: &[u8],
    pf: &PixelFormat,
    count: usize,
    map: Option<&ColourMap>,
) -> Vec<u8> {
    let bpp = pf.bytes_per_pixel();
    let mut out = vec![0u8; count * 4];
    if bpp == 0 || bpp > 4 {
        return out;
    }
    let n = count.min(src.len() / bpp);
    // Pixels the (short) input does not cover stay opaque black.
    for i in n..count {
        out[i * 4 + 3] = 255;
    }
    if n == 0 {
        return out;
    }
    let src = &src[..n * bpp];
    let dst = &mut out[..n * 4];

    // Fast path: 32bpp little-endian BGRA, a pure byte swizzle.
    if is_canonical_bgra(pf) {
        for (s, d) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        return out;
    }

    // Indexed colour: collapse the map into one 256-entry RGBA table.
    if !pf.true_colour {
        let mut table = [[0u8; 4]; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let [r, g, b] = match map {
                Some(m) => m.lookup(i as u8),
                None => [i as u8; 3],
            };
            *slot = [r, g, b, 255];
        }
        map_pixels(src, dst, bpp, pf.big_endian, |v| table[(v & 0xff) as usize]);
        return out;
    }

    let (rs, gs, bs) = (pf.red_shift, pf.green_shift, pf.blue_shift);
    let (rm, gm, bm) = (pf.red_max as u32, pf.green_max as u32, pf.blue_max as u32);

    // 8-bit channels need no rescaling: `scale_channel(c, 255) == c`.
    if rm == 255 && gm == 255 && bm == 255 {
        map_pixels(src, dst, bpp, pf.big_endian, |v| {
            [
                ((v >> rs) & 255) as u8,
                ((v >> gs) & 255) as u8,
                ((v >> bs) & 255) as u8,
                255,
            ]
        });
        return out;
    }

    // Narrow channels: hoist the three per-pixel divisions into tables.
    if n >= LUT_MIN_PIXELS {
        if let Some(luts) = ChannelLuts::build(pf) {
            map_pixels(src, dst, bpp, pf.big_endian, |v| {
                [
                    luts.r[((v >> rs) & rm) as usize & (LUT_LEN - 1)],
                    luts.g[((v >> gs) & gm) as usize & (LUT_LEN - 1)],
                    luts.b[((v >> bs) & bm) as usize & (LUT_LEN - 1)],
                    255,
                ]
            });
            return out;
        }
    }

    map_pixels(src, dst, bpp, pf.big_endian, |v| {
        [
            scale_channel((v >> rs) & rm, pf.red_max),
            scale_channel((v >> gs) & gm, pf.green_max),
            scale_channel((v >> bs) & bm, pf.blue_max),
            255,
        ]
    });
    out
}
