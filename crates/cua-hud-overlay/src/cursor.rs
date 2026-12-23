//! Spring-driven synthetic cursor kinematics and 14 semantic cursor shapes.
//!
//! Directly ports the critically damped spring, velocity heading tilt, comet
//! stretch, and click press-compression squash from
//! `upstream Luckycat133/lucky-skydive (Sources/DesktopControl/SkydiveCursorOverlay.swift:217-300)`,
//! combined with the 14 semantic cursor roles from
//! `upstream trycua/cua (libs/cua-driver/rust/crates/cursor-overlay)`.

use cua_contract::{CursorSemantic, CursorStyle};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

#[derive(Clone, Copy, Debug)]
pub struct TrailNode {
    pub x: f32,
    pub y: f32,
    pub age_secs: f32,
    pub speed: f32,
}

/// Critically damped cursor motion physics (independent of monitor refresh rate).
#[derive(Clone, Debug)]
pub struct CursorMotion {
    pub target_x: f32,
    pub target_y: f32,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub angle: f32,
    pub angular_vel: f32,
    pub placed: bool,
    pub semantic: CursorSemantic,
    pub trail: Vec<TrailNode>,
    pub press_age_secs: Option<f32>,
    pub breath_secs: f32,
}

impl Default for CursorMotion {
    fn default() -> Self {
        Self {
            target_x: 0.0,
            target_y: 0.0,
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            angle: 0.0,
            angular_vel: 0.0,
            placed: false,
            semantic: CursorSemantic::Arrow,
            trail: Vec::with_capacity(32),
            press_age_secs: None,
            breath_secs: 0.0,
        }
    }
}

impl CursorMotion {
    const STIFFNESS: f32 = 460.0;
    const DAMPING: f32 = 38.0;
    const HEADING_STIFFNESS: f32 = 240.0;
    const HEADING_DAMPING: f32 = 26.0;
    const MAX_TILT: f32 = 0.42;
    const MAX_STRETCH: f32 = 0.22;
    const TRAIL_SPACING: f32 = 3.5;
    const TRAIL_CAPACITY: usize = 28;
    const PRESS_DURATION: f32 = 0.42;
    const REST_HEADING: f32 = -std::f32::consts::FRAC_PI_4 * 3.0; // atan2(-1, -1)

    pub fn move_to(&mut self, x: f32, y: f32, semantic: CursorSemantic) {
        self.semantic = semantic;
        if !self.placed {
            self.x = x;
            self.y = y;
            self.target_x = x;
            self.target_y = y;
            self.placed = true;
            return;
        }
        self.target_x = x;
        self.target_y = y;
    }

    /// Be at the target now, with no chase, tilt, trail or press squash.
    pub fn settle(&mut self) {
        self.x = self.target_x;
        self.y = self.target_y;
        self.vx = 0.0;
        self.vy = 0.0;
        self.angle = 0.0;
        self.angular_vel = 0.0;
        self.press_age_secs = None;
        self.trail.clear();
    }

    pub fn trigger_press(&mut self) {
        self.press_age_secs = Some(0.0);
    }

    /// Break the silk trail when jumping across monitors or stopping so no line
    /// stretches across virtual-desktop dead voids.
    pub fn clear_trail(&mut self) {
        self.trail.clear();
    }

    #[must_use]
    pub fn speed(&self) -> f32 {
        self.vx.hypot(self.vy)
    }

    #[must_use]
    pub fn stretch(&self) -> f32 {
        (self.speed() / 3200.0).min(Self::MAX_STRETCH)
    }

    #[must_use]
    pub fn motion_angle(&self) -> f32 {
        self.vy.atan2(self.vx)
    }

    #[must_use]
    pub fn press_amount(&self) -> f32 {
        let Some(t) = self.press_age_secs else {
            return 0.0;
        };
        if !(0.0..Self::PRESS_DURATION).contains(&t) {
            return 0.0;
        }
        let attack = 0.06;
        if t < attack {
            let p = t / attack;
            1.0 - (1.0 - p).powi(2)
        } else {
            let r = t - attack;
            (-r * 11.0).exp() * (r * 26.0).cos()
        }
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        if !self.placed {
            return false;
        }
        let dist = (self.target_x - self.x).hypot(self.target_y - self.y);
        dist > 0.35
            || self.speed() > 4.0
            || self.angle.abs() > 0.005
            || !self.trail.is_empty()
            || self.press_age_secs.is_some()
    }

    /// Advance spring chase, heading tilt, comet trail, and press squash by `dt` seconds.
    /// Sub-steps at `<= 1/120 s` so explicit Euler stays critically damped and never
    /// oscillates on slow frames or fixed-cap refresh rates.
    pub fn step(&mut self, dt: f32, trail_lifetime_secs: f32, trail_enabled: bool) {
        if !self.placed {
            return;
        }
        let total_dt = dt.clamp(0.001, 0.05);
        const MAX_SUBSTEP: f32 = 1.0 / 120.0;
        let substeps = ((total_dt / MAX_SUBSTEP).ceil() as u32).clamp(1, 8);
        let sub_dt = total_dt / substeps as f32;

        for _ in 0..substeps {
            self.breath_secs += sub_dt;

            // 1. Critically damped spring chase
            let dx = self.target_x - self.x;
            let dy = self.target_y - self.y;
            self.vx += (dx * Self::STIFFNESS - self.vx * Self::DAMPING) * sub_dt;
            self.vy += (dy * Self::STIFFNESS - self.vy * Self::DAMPING) * sub_dt;
            self.x += self.vx * sub_dt;
            self.y += self.vy * sub_dt;

            // 2. Heading tilt along lateral motion
            let speed = self.speed();
            let speed_factor = (speed / 1400.0).min(1.0);
            let desired = if speed > 8.0 {
                (self.motion_angle() - Self::REST_HEADING).sin() * Self::MAX_TILT * speed_factor
            } else {
                0.0
            };
            self.angular_vel +=
                ((desired - self.angle) * Self::HEADING_STIFFNESS - self.angular_vel * Self::HEADING_DAMPING)
                    * sub_dt;
            self.angle += self.angular_vel * sub_dt;
        }

        let dt = total_dt;
        let speed = self.speed();

        // 3. Comet trail lifecycle
        for node in &mut self.trail {
            node.age_secs += dt;
        }
        self.trail.retain(|n| n.age_secs < trail_lifetime_secs);

        if trail_enabled && speed > 18.0 {
            let should_push = self
                .trail
                .last()
                .map_or(true, |last| (last.x - self.x).hypot(last.y - self.y) >= Self::TRAIL_SPACING);
            if should_push {
                self.trail.push(TrailNode {
                    x: self.x,
                    y: self.y,
                    age_secs: 0.0,
                    speed,
                });
                if self.trail.len() > Self::TRAIL_CAPACITY {
                    let excess = self.trail.len() - Self::TRAIL_CAPACITY;
                    self.trail.drain(0..excess);
                }
            }
        }

        // 4. Press compression lifecycle
        if let Some(t) = self.press_age_secs {
            let next = t + dt;
            if next >= Self::PRESS_DURATION {
                self.press_age_secs = None;
            } else {
                self.press_age_secs = Some(next);
            }
        }

        // 5. Snap sub-pixel residual error to settle cleanly to 0 Hz idle
        if (self.target_x - self.x).hypot(self.target_y - self.y) < 0.35
            && self.speed() < 4.0
            && self.angle.abs() < 0.005
        {
            self.x = self.target_x;
            self.y = self.target_y;
            self.vx = 0.0;
            self.vy = 0.0;
            self.angle = 0.0;
            self.angular_vel = 0.0;
        }
    }
}

/// Colors applied to the synthetic cursor (overridable by Tier-1 UI packs).
#[derive(Clone, Copy, Debug)]
pub struct CursorPalette {
    pub fill: Color,
    pub stroke: Color,
    pub glow: Color,
    pub trail: Color,
}

impl CursorPalette {
    #[must_use]
    pub fn for_style(style: CursorStyle) -> Self {
        match style {
            // Soft frosted-ivory pointer with refined charcoal hairline (#27272A)
            CursorStyle::SkydiveDart => Self {
                fill: Color::from_rgba8(252, 252, 253, 246),
                stroke: Color::from_rgba8(39, 39, 42, 224),
                glow: Color::from_rgba8(113, 113, 122, 42),
                trail: Color::from_rgba8(113, 113, 122, 68),
            },
            // Frosted pearl mist with muted slate stroke
            CursorStyle::CuaCyan => Self {
                fill: Color::from_rgba8(245, 248, 251, 244),
                stroke: Color::from_rgba8(51, 65, 85, 224),
                glow: Color::from_rgba8(100, 116, 139, 46),
                trail: Color::from_rgba8(100, 116, 139, 72),
            },
            CursorStyle::RippleOnly => Self {
                fill: Color::TRANSPARENT,
                stroke: Color::TRANSPARENT,
                glow: Color::from_rgba8(113, 113, 122, 36),
                trail: Color::from_rgba8(113, 113, 122, 54),
            },
        }
    }
}

/// Render whisper-soft silk trail and rounded frosted pointer into `pixmap`.
pub fn render_cursor(
    pixmap: &mut Pixmap,
    motion: &CursorMotion,
    style: CursorStyle,
    size_px: f32,
    trail_lifetime_secs: f32,
    draw_cursor: bool,
    draw_trail: bool,
    palette: CursorPalette,
) {
    if !motion.placed {
        return;
    }

    // 1. Delicate low-opacity silk trail (1.5 px tapered fade)
    if draw_trail && motion.trail.len() >= 2 {
        for pair in motion.trail.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let life = (1.0 - (b.age_secs / trail_lifetime_secs.max(0.05))).clamp(0.0, 1.0);
            let alpha = (palette.trail.alpha() * life * life).clamp(0.0, 0.28);
            if alpha <= 0.008 {
                continue;
            }
            let mut pb = PathBuilder::new();
            pb.move_to(a.x, a.y);
            pb.line_to(b.x, b.y);
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.set_color(
                    Color::from_rgba(
                        palette.trail.red(),
                        palette.trail.green(),
                        palette.trail.blue(),
                        alpha,
                    )
                    .unwrap_or(palette.trail),
                );
                let stroke = Stroke {
                    width: (1.5 * life).max(0.75),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
            }
        }
    }

    if !draw_cursor || style == CursorStyle::RippleOnly {
        return;
    }

    // 2. Whisper-soft ambient contact mist under pointer
    let aura_r = size_px * 0.56;
    let mut aura_pb = PathBuilder::new();
    aura_pb.push_circle(motion.x + size_px * 0.24, motion.y + size_px * 0.30, aura_r);
    if let Some(aura_path) = aura_pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(
            Color::from_rgba(
                palette.glow.red(),
                palette.glow.green(),
                palette.glow.blue(),
                palette.glow.alpha() * 0.28,
            )
            .unwrap_or(palette.glow),
        );
        pixmap.fill_path(&aura_path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    // 3. Transform with gentle tilt, subtle stretch, and click press
    let press = motion.press_amount();
    let squash_x = 1.0 + press * 0.10;
    let squash_y = 1.0 - press * 0.12;
    let stretch = 1.0 + motion.stretch() * 0.55;
    let scale = size_px / 24.0;

    let transform = Transform::from_translate(motion.x, motion.y)
        .pre_rotate(motion.angle.to_degrees() * 0.65)
        .pre_scale(scale * squash_x, scale * squash_y * stretch);

    // 4. Screen Studio / Figma rounded soft wing pointer (zero sharp spiky black triangle)
    let mut wing = PathBuilder::new();
    wing.move_to(2.0, 0.8);
    wing.quad_to(0.4, 0.2, 0.8, 2.0);
    wing.line_to(5.4, 19.6);
    wing.quad_to(6.0, 21.8, 7.6, 20.0);
    wing.line_to(10.8, 14.4);
    wing.quad_to(11.4, 13.4, 12.6, 13.1);
    wing.line_to(18.6, 11.4);
    wing.quad_to(20.8, 10.7, 19.0, 9.3);
    wing.close();

    if let Some(path) = wing.finish() {
        // Multi-layer diffused ambient shadow
        for (dx, dy, alpha) in [(1.4, 3.2, 18u8), (0.7, 1.6, 28u8)] {
            let mut shadow_paint = Paint::default();
            shadow_paint.anti_alias = true;
            shadow_paint.set_color_rgba8(15, 23, 42, alpha);
            pixmap.fill_path(
                &path,
                &shadow_paint,
                FillRule::Winding,
                transform.post_translate(dx, dy),
                None,
            );
        }

        let mut fill_paint = Paint::default();
        fill_paint.anti_alias = true;
        fill_paint.set_color(palette.fill);
        pixmap.fill_path(&path, &fill_paint, FillRule::Winding, transform, None);

        let mut stroke_paint = Paint::default();
        stroke_paint.anti_alias = true;
        stroke_paint.set_color(palette.stroke);
        let stroke = Stroke {
            width: 1.25,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
    }

    // Whisper-light frosted micro-indicator only for non-default semantics (not Arrow/Pointer)
    if !matches!(motion.semantic, CursorSemantic::Arrow | CursorSemantic::Pointer) {
        render_semantic_glyph(
            pixmap,
            motion.x + size_px * 0.72,
            motion.y + size_px * 0.72,
            motion.semantic,
            palette.stroke,
        );
    }
}

fn render_semantic_glyph(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    semantic: CursorSemantic,
    ink: Color,
) {
    if matches!(semantic, CursorSemantic::Arrow | CursorSemantic::Pointer) {
        return;
    }
    let mut badge = PathBuilder::new();
    badge.push_circle(cx, cy, 5.5);
    if let Some(path) = badge.finish() {
        let mut bg = Paint::default();
        bg.anti_alias = true;
        bg.set_color_rgba8(255, 255, 255, 232);
        pixmap.fill_path(&path, &bg, FillRule::Winding, Transform::identity(), None);

        let mut ring = Paint::default();
        ring.anti_alias = true;
        ring.set_color_rgba8(39, 39, 42, 48);
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &ring, &stroke, Transform::identity(), None);
    }

    let mut glyph = PathBuilder::new();
    match semantic {
        CursorSemantic::IBeam => {
            glyph.move_to(cx, cy - 2.8);
            glyph.line_to(cx, cy + 2.8);
            glyph.move_to(cx - 1.6, cy - 2.8);
            glyph.line_to(cx + 1.6, cy - 2.8);
            glyph.move_to(cx - 1.6, cy + 2.8);
            glyph.line_to(cx + 1.6, cy + 2.8);
        }
        CursorSemantic::Crosshair | CursorSemantic::Move => {
            glyph.move_to(cx - 2.6, cy);
            glyph.line_to(cx + 2.6, cy);
            glyph.move_to(cx, cy - 2.6);
            glyph.line_to(cx, cy + 2.6);
        }
        CursorSemantic::Zoom => {
            glyph.push_circle(cx - 0.6, cy - 0.6, 2.0);
            glyph.move_to(cx + 0.9, cy + 0.9);
            glyph.line_to(cx + 2.8, cy + 2.8);
        }
        CursorSemantic::NotAllowed => {
            glyph.move_to(cx - 2.2, cy - 2.2);
            glyph.line_to(cx + 2.2, cy + 2.2);
        }
        _ => {
            glyph.push_circle(cx, cy, 1.6);
        }
    }
    if let Some(path) = glyph.finish() {
        let mut p = Paint::default();
        p.anti_alias = true;
        p.set_color(ink);
        let stroke = Stroke {
            width: 1.15,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &p, &stroke, Transform::identity(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_chases_target_stretches_and_settles_to_idle() {
        let mut m = CursorMotion::default();
        m.move_to(100.0, 100.0, CursorSemantic::Arrow);
        assert!(!m.is_animating());

        m.move_to(420.0, 280.0, CursorSemantic::Pointer);
        assert!(m.is_animating());

        let mut max_stretch = 0.0_f32;
        for _ in 0..80 {
            m.step(1.0 / 60.0, 0.34, true);
            max_stretch = max_stretch.max(m.stretch());
        }
        assert!(max_stretch > 0.05, "cursor should stretch during fast travel");
        assert!((m.x - 420.0).abs() < 1.0);
        assert!((m.y - 280.0).abs() < 1.0);

        // Continue stepping until trail decays and cursor settles to 0 Hz idle
        for _ in 0..40 {
            m.step(1.0 / 60.0, 0.34, true);
        }
        assert!(!m.is_animating());
    }
}
