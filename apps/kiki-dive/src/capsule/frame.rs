//! The mark and the level meter, drawn from one motion.

use nsh_core::{canvas::FillRule, prelude::*, time::Instant};

use super::{
    motion::{BARS, MarkState, Motion, Pose, SILENCE, bands},
    status::{Power, Status},
};
use crate::{store::Store, theme::frame};

/// The mark is drawn on 100 by 100 units.
const UNITS: f32 = 100.0;
/// Room around the mark for corners that turn, as a share of its side.
const MARGIN: f32 = 0.14;

const TOP_LEFT: &str = "M6.25 6.25H62.5V29.375H29.375V62.5H6.25Z";
const BOTTOM_RIGHT: &str = "M37.5 93.75H93.75V37.5H70.625V70.625H37.5Z";
const DASH: &str = "M36 46.2h28a3.8 3.8 0 0 1 0 7.6H36a3.8 3.8 0 0 1 0-7.6Z";

/// One motion for every mark and meter of the capsule. It moves while the
/// assistant is on and the capsule shows.
#[derive(Clone, Copy)]
pub struct Frame {
    store: Store,
    status: Memo<Status>,
    motion: Stored<Motion>,
    pose: Signal<Pose>,
    began: Stored<Instant>,
    running: Stored<bool>,
    /// The motion outlives the effect that wakes it.
    owner: Owner,
}

impl Frame {
    pub fn new(store: Store, status: Memo<Status>) -> Self {
        let this = Self {
            store,
            status,
            motion: stored(Motion::default()),
            pose: signal(Pose::default()),
            began: stored(nsh_core::time::now()),
            running: stored(false),
            owner: Owner::current(),
        };
        let shown = computed(move || store.capsule.with(|c| c.visible));
        let state = computed(move || status.with(|s| (s.mark, s.power)));
        let sounds = computed(move || store.assistant.with(|a| f64::from(a.audio_level) > SILENCE));
        effect(move || {
            let (mark, _) = state.get();
            let _ = (sounds.get(), store.still.get());
            if shown.get() {
                untracked(|| this.wake(mark));
            }
        });
        this
    }

    fn wake(self, mark: MarkState) {
        let now = nsh_core::time::now();
        let seconds = self.seconds(now);
        self.motion.with(|m| m.enter(mark, seconds));
        if self.running.get() || !self.step(now, 0.0) {
            return;
        }
        self.running.replace(true);
        let moving = async move {
            let mut last = now;
            loop {
                let now = next_frame().await;
                let dt = now.saturating_duration_since(last).as_secs_f64().min(0.1);
                last = now;
                if !untracked(|| self.step(now, dt)) {
                    break;
                }
            }
            self.running.replace(false);
        };
        self.owner.run(|| {
            spawn(moving);
        });
    }

    fn seconds(self, now: Instant) -> f64 {
        now.saturating_duration_since(self.began.get())
            .as_secs_f64()
    }

    /// Draws the next frame: whether another follows.
    fn step(self, now: Instant, dt: f64) -> bool {
        let live = self.status.with(|s| s.power == Power::On);
        let level = self.store.assistant.with(|a| f64::from(a.audio_level));
        let reduce = !live || self.store.still.get();
        let seconds = self.seconds(now);
        let (more, pose) = self.motion.with(|m| {
            let more = m.tick(seconds, dt, bands(level), reduce);
            (more, m.pose.clone())
        });
        self.pose.set(pose);
        more && live && self.store.capsule.with(|c| c.visible)
    }

    /// The mark, `side` points large.
    pub fn mark(self, side: f32) -> CanvasView {
        let margin = (side * MARGIN).ceil();
        let status = self.status;
        let look = computed(move || status.with(|s| (s.power, s.estop)));
        canvas(move || {
            let (power, estop) = look.get();
            self.pose
                .with(|pose| draw_mark(pose, power, estop, side, margin))
        })
        .size(px(side + 2.0 * margin))
        .m(px(-margin))
        .flex_shrink_0()
        .pointer_events(PointerEvents::None)
    }

    /// The level of the microphone, `width` by `height` points.
    pub fn meter(self, width: f32, height: f32) -> CanvasView {
        let status = self.status;
        let look = computed(move || status.with(|s| (s.power == Power::On, s.estop)));
        canvas(move || {
            let (on, estop) = look.get();
            self.pose
                .with(|pose| draw_meter(pose, on, estop, width, height))
        })
        .w(px(width))
        .h(px(height))
        .flex_shrink_0()
        .pointer_events(PointerEvents::None)
    }
}

fn unit(v: f64) -> f32 {
    v.clamp(0.0, 1.0) as f32
}

fn draw_mark(pose: &Pose, power: Power, estop: bool, side: f32, margin: f32) -> Painter {
    let confirmed = power != Power::Unconfirmed;
    let stopped = estop && confirmed;
    let on = power == Power::On;
    let dash = power == Power::Off && !stopped;

    let ink = color(match power {
        Power::Unconfirmed => frame::GHOST,
        Power::Off if !stopped => frame::MUTED,
        _ => frame::INK,
    });
    let heart = color(match power {
        _ if stopped => frame::STOP,
        Power::Off | Power::Stopping => frame::MUTED,
        _ => frame::HOT,
    });
    let heart_alpha = match power {
        Power::Unconfirmed => 0.0,
        Power::Starting => 0.78,
        Power::Stopping => 0.55,
        _ => unit(pose.tone.x),
    };

    // Points on a 34 point mark, in units; larger marks move less than they grow.
    let reach = UNITS / (68.0 * side.max(34.0)).sqrt();
    let (left, right, core, gap, offset) = if on || stopped {
        (
            pose.left.x as f32,
            pose.right.x as f32,
            pose.core.x as f32,
            pose.gap.x as f32,
            pose.offset.x as f32,
        )
    } else {
        let gap = match power {
            Power::Starting => 1.35,
            Power::Stopping => -0.35,
            _ => 0.0,
        };
        (0.0, 0.0, 0.0, gap, 0.0)
    };
    let half = UNITS / 2.0;
    let turned = |painter: Painter, degrees: f32, shift: f32| {
        painter
            .save()
            .translate(half, half)
            .rotate(degrees.to_radians())
            .translate(shift - half, shift - half)
    };

    let mut painter = Painter::new()
        .translate(margin, margin)
        .scale(side / UNITS, side / UNITS)
        .fill_color(ink);
    painter = turned(painter, left, -(gap + offset) * reach)
        .fill_svg(TOP_LEFT)
        .restore();
    painter = turned(painter, right, (gap - offset) * reach)
        .fill_svg(BOTTOM_RIGHT)
        .restore();

    if heart_alpha > 0.0 {
        painter = turned(painter, core, 0.0)
            .fill_color(heart)
            .global_alpha(heart_alpha);
        painter = if dash {
            painter.fill_svg(DASH)
        } else {
            let radius = 12.5 * pose.scale.x as f32;
            draw_heart(painter, radius, radius * pose.hole.x as f32)
        };
        painter = painter.restore();
    }

    // One point wide at every size.
    let hairline = UNITS / side;
    if on {
        let (flash, sight) = (unit(pose.flash.x), unit(pose.sight.x));
        painter = painter.stroke_color(heart).line_width(hairline);
        if flash > 0.0 {
            let ring = pose.ring.x as f32;
            painter = painter
                .global_alpha(flash)
                .stroke_rect(square(half - ring / 2.0, ring));
        }
        if sight > 0.0 {
            let x = 23.0 + 54.0 * unit(pose.sweep.x);
            painter = painter
                .global_alpha(sight)
                .begin_path()
                .move_to(x - 10.0, x + 10.0)
                .line_to(x + 10.0, x - 10.0)
                .stroke();
        }
    }
    if !confirmed {
        painter = painter
            .stroke_color(color(frame::MUTED))
            .line_width(5.0)
            .line_dash(&[px(7.0), px(5.0)])
            .begin_path()
            .round_rect(square(38.0, 24.0), px(4.0))
            .stroke();
    }
    painter
}

fn square(at: f32, side: f32) -> Bounds<Points> {
    bounds(point(px(at), px(at)), size(px(side), px(side)))
}

/// A square of half side `radius`, with one of half side `hole` cut out.
fn draw_heart(painter: Painter, radius: f32, hole: f32) -> Painter {
    let half = UNITS / 2.0;
    let painter = painter
        .begin_path()
        .rect(square(half - radius, 2.0 * radius));
    if hole <= 0.0001 {
        return painter.fill();
    }
    painter
        .rect(square(half - hole, 2.0 * hole))
        .fill_with(FillRule::EvenOdd)
}

fn draw_meter(pose: &Pose, on: bool, estop: bool, width: f32, height: f32) -> Painter {
    // Drawn on 47 by 18 units, whole and in the middle.
    const WIDE: f32 = 47.0;
    const HIGH: f32 = 18.0;
    let scale = (width / WIDE).min(height / HIGH);
    let live = on || estop;
    let mut painter = Painter::new()
        .translate((width - WIDE * scale) / 2.0, (height - HIGH * scale) / 2.0)
        .scale(scale, scale)
        .fill_color(color(match (estop, live) {
            (true, _) => frame::STOP,
            (_, true) => frame::HOT,
            _ => frame::GHOST,
        }))
        .begin_path();
    for i in 0..BARS {
        let bar = if live {
            pose.lines[i].x.max(0.0) as f32
        } else {
            1.6
        };
        painter = painter.round_rect(
            bounds(
                point(px(1.22 + i as f32 * 2.7), px((HIGH - bar) / 2.0)),
                size(px(1.36), px(bar)),
            ),
            px(0.42_f32.min(bar / 2.0)),
        );
    }
    painter = painter.fill();
    let needle = unit(pose.needle_alpha.x);
    if on && needle > 0.0 {
        let x = 1.9 + 43.2 * unit(pose.needle.x);
        painter = painter
            .stroke_color(color(frame::INK))
            .line_width(1.0 / scale)
            .global_alpha(needle)
            .begin_path()
            .move_to(x, 1.0)
            .line_to(x, 17.0)
            .move_to(x - 2.0, 17.0)
            .line_to(x + 2.0, 17.0)
            .stroke();
    }
    painter
}
