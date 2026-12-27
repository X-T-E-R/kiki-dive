//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/pixel/framebuffer.rs`, trimmed to RGBA/CopyRect
//! payloads (JPEG/H.264/thumbnail support removed).
//!
//! Client-side framebuffer: an RGBA8888 image the decoded rects are applied
//! to. All geometry is clipped defensively, a malformed rect can never write
//! out of bounds.

use crate::rfb::vnc_core::types::{DecodedRect, RectPayload};

pub struct Framebuffer {
    width: u16,
    height: u16,
    /// RGBA8888, row-major, `width * height * 4` bytes.
    data: Vec<u8>,
}

fn opaque_black(len_px: usize) -> Vec<u8> {
    [0u8, 0, 0, 255].repeat(len_px)
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            data: opaque_black(width as usize * height as usize),
        }
    }

    /// Resize, preserving overlapping content (top-left anchored).
    pub fn resize(&mut self, width: u16, height: u16) {
        if width == self.width && height == self.height {
            return;
        }
        let mut new_data = opaque_black(width as usize * height as usize);
        let copy_w = self.width.min(width) as usize;
        let copy_h = self.height.min(height) as usize;
        for y in 0..copy_h {
            let src = (y * self.width as usize) * 4;
            let dst = (y * width as usize) * 4;
            new_data[dst..dst + copy_w * 4].copy_from_slice(&self.data[src..src + copy_w * 4]);
        }
        self.width = width;
        self.height = height;
        self.data = new_data;
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// RGBA8888, row-major, len = `width * height * 4`.
    pub fn as_rgba(&self) -> &[u8] {
        &self.data
    }

    /// Apply a decoded rectangle. Out-of-bounds regions are clipped.
    pub fn apply(&mut self, decoded: &DecodedRect) {
        let r = decoded.rect;
        match &decoded.payload {
            RectPayload::Rgba(pixels) => {
                self.blit_rgba(r.x, r.y, r.width, r.height, pixels);
            }
            RectPayload::CopyRect { src_x, src_y } => {
                self.copy_rect(*src_x, *src_y, r.x, r.y, r.width, r.height);
            }
        }
    }

    /// Copy a `width x height` RGBA block (tightly packed) to (x, y), clipped.
    fn blit_rgba(&mut self, x: u16, y: u16, width: u16, height: u16, pixels: &[u8]) {
        let fb_w = self.width as usize;
        let fb_h = self.height as usize;
        let x = x as usize;
        let y = y as usize;
        if x >= fb_w || y >= fb_h {
            return;
        }
        let src_stride = width as usize * 4;
        let copy_w = (width as usize).min(fb_w - x);
        let copy_h = (height as usize).min(fb_h - y);
        for row in 0..copy_h {
            let src = row * src_stride;
            if src + copy_w * 4 > pixels.len() {
                break; // short payload, never read OOB
            }
            let dst = ((y + row) * fb_w + x) * 4;
            self.data[dst..dst + copy_w * 4].copy_from_slice(&pixels[src..src + copy_w * 4]);
        }
    }

    /// CopyRect, overlap-safe and allocation-free.
    fn copy_rect(
        &mut self,
        src_x: u16,
        src_y: u16,
        dst_x: u16,
        dst_y: u16,
        width: u16,
        height: u16,
    ) {
        let fb_w = self.width as usize;
        let fb_h = self.height as usize;
        let (sx, sy) = (src_x as usize, src_y as usize);
        let (dx, dy) = (dst_x as usize, dst_y as usize);
        if sx >= fb_w || sy >= fb_h || dx >= fb_w || dy >= fb_h {
            return;
        }
        let w = (width as usize).min(fb_w - sx).min(fb_w - dx);
        let h = (height as usize).min(fb_h - sy).min(fb_h - dy);
        if w == 0 || h == 0 {
            return;
        }
        let row_bytes = w * 4;
        let mut copy_row = |row: usize| {
            let src = ((sy + row) * fb_w + sx) * 4;
            let dst = ((dy + row) * fb_w + dx) * 4;
            self.data.copy_within(src..src + row_bytes, dst);
        };
        if dy > sy {
            for row in (0..h).rev() {
                copy_row(row);
            }
        } else {
            for row in 0..h {
                copy_row(row);
            }
        }
    }
}
