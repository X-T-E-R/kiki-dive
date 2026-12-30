//! Ultra-subtle opt-in hairline frost edge breathing mist.
//!
//! Disabled by default (`InputFeedbackConfig.edge_glow = false`) so the desktop
//! stays 100% true-color and non-intrusive. Even when explicitly enabled, the
//! rim is capped to a delicate 2–6 px frost mist (`max_alpha <= 48`), never
//! dyeing the screen border bright blue.

use divekit_contract::OverlaySessionState;
use tiny_skia::{ColorU8, Pixmap};

const BREATH_PERIOD_SECS: f32 = 3.6;
const BREATH_MIN_ALPHA: f32 = 0.45;
const MAX_HAIRLINE_ALPHA: f32 = 46.0;
const MAX_HAIRLINE_EXTENT_PX: u32 = 6;

#[must_use]
pub const fn state_glow_rgb(state: OverlaySessionState) -> Option<[u8; 3]> {
    match state {
        OverlaySessionState::Idle => None,
        // Neutral cool frost mist (achromatic, never bright blue)
        OverlaySessionState::Working => Some([186, 194, 204]),
        // Warm parchment sand mist
        OverlaySessionState::Confirming => Some([212, 184, 140]),
        // Muted sage mist
        OverlaySessionState::Takeover => Some([148, 188, 178]),
        // Stopped must commit a true 0-pixel clear frame before dropping to 0 Hz Idle (H05).
        OverlaySessionState::Stopped => None,
    }
}

/// Breathing multiplier in `[BREATH_MIN_ALPHA, 1.0]`.
#[must_use]
pub fn breath_factor(elapsed_secs: f32, state: OverlaySessionState) -> f32 {
    match state {
        OverlaySessionState::Idle => 0.0,
        OverlaySessionState::Working => {
            let phase = (1.0 + (2.0 * std::f32::consts::PI * elapsed_secs / BREATH_PERIOD_SECS).cos()) * 0.5;
            BREATH_MIN_ALPHA + (1.0 - BREATH_MIN_ALPHA) * phase
        }
        OverlaySessionState::Confirming => {
            let phase = (1.0 + (2.0 * std::f32::consts::PI * elapsed_secs / 2.2).cos()) * 0.5;
            0.58 + 0.42 * phase
        }
        OverlaySessionState::Takeover => {
            if elapsed_secs > 1.5 {
                0.24
            } else {
                0.78 - (elapsed_secs / 1.5) * 0.54
            }
        }
        OverlaySessionState::Stopped => 0.0,
    }
}

/// The moment of each state's cycle that [`breath_factor`] shows when the glow
/// must not pulse: full strength, or the resting level after a takeover.
#[must_use]
pub const fn still_secs(state: OverlaySessionState) -> f32 {
    match state {
        OverlaySessionState::Takeover => 2.0,
        _ => 0.0,
    }
}

/// Delicate frosted hairline falloff capped at `MAX_HAIRLINE_ALPHA` (<= 48).
#[must_use]
pub fn feathered_edge_alpha(depth: u32, extent: u32) -> u8 {
    if extent <= 1 || depth >= extent {
        return 0;
    }
    let ratio = 1.0 - (depth as f32 / extent as f32);
    (MAX_HAIRLINE_ALPHA * ratio.powf(1.6))
        .round()
        .clamp(0.0, MAX_HAIRLINE_ALPHA) as u8
}

/// Render an ultra-fine 2–6 px frost mist around `pixmap` without touching the workspace.
pub fn render_edge_glow(
    pixmap: &mut Pixmap,
    state: OverlaySessionState,
    extent_px: u16,
    elapsed_secs: f32,
) {
    let Some([r, g, b]) = state_glow_rgb(state) else {
        return;
    };
    let factor = breath_factor(elapsed_secs, state);
    if factor <= 0.01 {
        return;
    }

    let w = pixmap.width();
    let h = pixmap.height();
    let extent = u32::from(extent_px)
        .clamp(2, MAX_HAIRLINE_EXTENT_PX)
        .min(w / 2)
        .min(h / 2);
    if extent <= 1 {
        return;
    }

    let pixels = pixmap.pixels_mut();
    let blend_pixel = |px: &mut tiny_skia::PremultipliedColorU8, depth: u32| {
        let base_a = feathered_edge_alpha(depth, extent);
        let a = ((f32::from(base_a) * factor).round()).clamp(0.0, MAX_HAIRLINE_ALPHA) as u8;
        if a == 0 {
            return;
        }
        let src = ColorU8::from_rgba(r, g, b, a).premultiply();
        let inv_a = 255u16 - u16::from(src.alpha());
        let out_r = u16::from(src.red()) + (u16::from(px.red()) * inv_a + 127) / 255;
        let out_g = u16::from(src.green()) + (u16::from(px.green()) * inv_a + 127) / 255;
        let out_b = u16::from(src.blue()) + (u16::from(px.blue()) * inv_a + 127) / 255;
        let out_a = u16::from(src.alpha()) + (u16::from(px.alpha()) * inv_a + 127) / 255;
        if let Some(pm) = tiny_skia::PremultipliedColorU8::from_rgba(
            out_r.min(255) as u8,
            out_g.min(255) as u8,
            out_b.min(255) as u8,
            out_a.min(255) as u8,
        ) {
            *px = pm;
        }
    };

    for y in 0..extent {
        let row_top = (y * w) as usize;
        let row_bot = ((h - 1 - y) * w) as usize;
        for x in 0..w {
            let side_depth = x.min(w - 1 - x);
            let d = y.min(side_depth);
            blend_pixel(&mut pixels[row_top + x as usize], d);
            blend_pixel(&mut pixels[row_bot + x as usize], d);
        }
    }

    for y in extent..(h - extent) {
        let row = (y * w) as usize;
        for x in 0..extent {
            blend_pixel(&mut pixels[row + x as usize], x);
            blend_pixel(&mut pixels[row + (w - 1 - x) as usize], x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feathered_glow_peaks_at_edge_and_leaves_center_untouched() {
        let mut pixmap = Pixmap::new(320, 200).expect("pixmap");
        render_edge_glow(&mut pixmap, OverlaySessionState::Working, 3, 0.0);

        let edge = pixmap.pixel(0, 100).expect("edge pixel");
        assert!(edge.alpha() > 0 && edge.alpha() <= 48, "hairline mist must stay <= 48 alpha");

        let center = pixmap.pixel(160, 100).expect("center pixel");
        assert_eq!(center.alpha(), 0);
    }
}
