//! How the mark moves: springs that follow the assistant's state. Seconds,
//! degrees, and points on a 34 point mark.

/// What the mark shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarkState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Working,
    Takeover,
    Stopped,
}

/// The level of four bands of sound, from low to high.
pub type Bands = [f64; 4];

/// Stiffness, damping, mass.
type Tune = [f64; 3];

const CORNERS: Tune = [196.0, 26.6, 1.0];
const CENTER: Tune = [225.0, 28.5, 1.0];
const TONE: Tune = [144.0, 23.04, 1.0];
const LINES: Tune = [324.0, 34.56, 1.0];
const LOCK: Tune = [400.0, 37.6, 1.0];
const REST: Tune = [225.0, 26.4, 1.0];
const TURN: Tune = [144.0, 23.04, 1.0];
const WIRE: Tune = [256.0, 30.4, 1.0];
const BRAKE: Tune = [2304.0, 96.0, 1.0];

const IDLE_PERIOD: f64 = 6.24;
const THINK_PERIOD: f64 = 5.28;
const WORK_PERIOD: f64 = 2.08;
const ATTACK: f64 = 0.110;
const RELEASE: f64 = 0.310;
const LISTEN_REACH: f64 = 2.24;
/// An emergency stop is at rest within this.
const STOP_TIME: f64 = 0.062;
const BRAKE_POWER: f64 = 0.40;

/// Below this a level is silence.
pub const SILENCE: f64 = 0.002;

/// The bars of the level meter.
pub const BARS: usize = 17;

fn unit(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

fn breathe(t: f64, period: f64) -> f64 {
    (1.0 - (std::f64::consts::TAU * t / period).cos()) * 0.5
}

fn bell(t: f64, center: f64, width: f64) -> f64 {
    (-((t - center) / width).powi(2)).exp()
}

fn ease(t: f64, start: f64, duration: f64) -> f64 {
    let u = unit((t - start) / duration);
    u * u * u * (10.0 + u * (6.0 * u - 15.0))
}

fn gate(t: f64, from: f64, to: f64, duration: f64) -> f64 {
    ease(t, from, duration) - ease(t, to, duration)
}

/// One level of the microphone as four bands.
pub fn bands(level: f64) -> Bands {
    let level = if level.is_finite() { unit(level) } else { 0.0 };
    if level <= SILENCE {
        return [0.0; 4];
    }
    [0.86, 1.0, 0.92, 0.68].map(|share| unit(level * share))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub x: f64,
    v: f64,
}

impl Spring {
    const fn at(x: f64) -> Self {
        Self { x, v: 0.0 }
    }

    /// Moves toward `goal` for `h` seconds: whether it still moves. `reduce`
    /// jumps there; `brake` is how long ago an emergency stop began.
    fn advance(&mut self, goal: f64, h: f64, tune: Tune, reduce: bool, brake: Option<f64>) -> bool {
        if reduce || brake.is_some_and(|age| age >= STOP_TIME) {
            *self = Self::at(goal);
            return false;
        }
        if self.x == goal && self.v == 0.0 {
            return false;
        }
        let (mut h, mut tune, mut rate) = (h, tune, 1.0);
        if let Some(age) = brake {
            // Time runs faster as the stop nears, so a quarter turn stops over
            // every frame of it and not in the first.
            let u = (age - h).max(0.0);
            let (a, b) = (1.0 - u / STOP_TIME, 1.0 - age / STOP_TIME);
            let slope =
                |q: f64| (BRAKE_POWER + (1.0 - BRAKE_POWER) * q) / q.powf(1.0 + BRAKE_POWER);
            self.v /= slope(a);
            h = age / b.powf(BRAKE_POWER) - u / a.powf(BRAKE_POWER);
            rate = slope(b);
            tune = BRAKE;
        }
        let [k, c, m] = tune;
        let alpha = c / (2.0 * m);
        let w2 = k / m;
        let z = (w2 - alpha * alpha).max(0.0).sqrt() * h;
        let decay = (-alpha * h).exp();
        let cos = decay * z.cos();
        let sin = decay
            * h
            * if z < 1e-4 {
                1.0 - z * z / 6.0 + z.powi(4) / 120.0
            } else {
                z.sin() / z
            };
        let (y, v) = (self.x - goal, self.v);
        self.x = goal + y * cos + (v + alpha * y) * sin;
        self.v = rate * (v * cos - (alpha * v + w2 * y) * sin);
        if (self.x - goal).abs() < 1e-5 && self.v.abs() < 2e-4 {
            *self = Self::at(goal);
            return false;
        }
        true
    }
}

/// Where every part of the mark and the meter is.
#[derive(Clone, Debug, PartialEq)]
pub struct Pose {
    pub left: Spring,
    pub right: Spring,
    pub core: Spring,
    pub gap: Spring,
    pub offset: Spring,
    pub scale: Spring,
    pub tone: Spring,
    pub hole: Spring,
    pub ring: Spring,
    pub flash: Spring,
    pub sweep: Spring,
    pub sight: Spring,
    pub needle: Spring,
    pub needle_alpha: Spring,
    pub lines: [Spring; BARS],
}

/// A bar's height at rest.
fn resting(bar: usize) -> f64 {
    if bar.is_multiple_of(4) { 4.5 } else { 2.0 }
}

impl Default for Pose {
    fn default() -> Self {
        let zero = Spring::at(0.0);
        Self {
            left: zero,
            right: zero,
            core: zero,
            gap: zero,
            offset: zero,
            scale: Spring::at(1.0),
            tone: Spring::at(1.0),
            hole: zero,
            ring: Spring::at(32.0),
            flash: zero,
            sweep: zero,
            sight: zero,
            needle: Spring::at(0.5),
            needle_alpha: zero,
            lines: std::array::from_fn(|i| Spring::at(resting(i))),
        }
    }
}

/// The mark in motion.
#[derive(Clone, Debug, Default)]
pub struct Motion {
    state: MarkState,
    since: f64,
    levels: Bands,
    pub pose: Pose,
    /// The turns when the state began, eased out of rather than dropped.
    entry: [f64; 3],
    settle: f64,
}

/// What a state asks of the parts.
struct Goal {
    gap: f64,
    offset: f64,
    scale: f64,
    tone: f64,
    hole: f64,
    left: f64,
    right: f64,
    core: f64,
    ring: f64,
    flash: f64,
    sweep: f64,
    sight: f64,
    needle: f64,
    visible: f64,
    latch: f64,
}

impl Goal {
    const REST: Goal = Goal {
        gap: 0.0,
        offset: 0.0,
        scale: 1.0,
        tone: 1.0,
        hole: 0.0,
        left: 0.0,
        right: 0.0,
        core: 0.0,
        ring: 32.0,
        flash: 0.0,
        sweep: 0.0,
        sight: 0.0,
        needle: 0.5,
        visible: 0.0,
        latch: 0.0,
    };

    fn of(state: MarkState, t: f64, [lo, mid, hi, air]: Bands) -> Goal {
        let mut g = Goal::REST;
        match state {
            MarkState::Idle => {
                let p = t % IDLE_PERIOD;
                let q = breathe(p, IDLE_PERIOD);
                let (a, b) = (bell(p, 4.18, 0.295), bell(p, 4.29, 0.295));
                g.gap = 0.72 * q - 0.56 * (a + b);
                g.offset = 0.56 * (b - a);
                g.scale = 1.0 - 0.048 * q + 0.092 * bell(p, 4.33, 0.32);
                g.tone = 1.0 - 0.025 * q;
            }
            MarkState::Listening => {
                let a = LISTEN_REACH * (0.59 * lo + 0.41 * mid);
                let b = LISTEN_REACH * (0.72 * hi + 0.28 * air);
                let voice = 0.15 * lo + 0.42 * mid + 0.35 * hi + 0.08 * air;
                g.gap = (a + b) / 2.0;
                let room = g.gap.min(LISTEN_REACH - g.gap).max(0.0);
                g.offset = (1.08 * (a - b)).clamp(-room, room);
                g.scale = 0.93 + 0.21 * voice;
                g.tone = 0.91 + 0.09 * voice;
                g.needle = 0.5 + 0.42 * (2.4 * (hi - mid + 0.62 * (air - lo))).tanh();
                g.visible = 0.72;
            }
            MarkState::Thinking => {
                let p = t % THINK_PERIOD;
                g.left = 90.0 * gate(p, 0.05, 2.78, 1.92);
                g.right = 90.0 * gate(p, 0.27, 2.56, 1.92);
                g.core = 45.0 * gate(p, 0.23, 2.69, 1.86);
                g.gap = 1.21 * (bell(p, 1.16, 0.56) + bell(p, 3.65, 0.56));
                g.scale = 1.0 - 0.13 * gate(p, 0.1, 4.06, 0.88);
                g.sweep = gate(p, 0.36, 2.86, 1.76);
                g.sight = 0.66 * (gate(p, 0.23, 1.92, 0.51) + gate(p, 2.73, 4.42, 0.51));
                g.needle = 0.08 + 0.84 * g.sweep;
                g.visible = 0.78;
            }
            MarkState::Working => {
                let p = t % WORK_PERIOD;
                let beat = (t / WORK_PERIOD).floor();
                let twist =
                    ease(t, 0.0, 0.28) * (std::f64::consts::PI * t / WORK_PERIOD).cos().powi(3);
                g.latch = gate(p, 0.20, 1.03, 0.68);
                g.left = 14.0 * twist;
                g.right = 12.0 * twist;
                g.core = -9.0 * twist;
                g.gap = 0.48 - 1.95 * g.latch;
                g.scale = 0.925 + 0.105 * g.latch;
                g.ring = 32.0 + 21.0 * gate(p, 0.54, 1.48, 0.58);
                g.flash = 0.62 * gate(p, 0.35, 1.09, 0.39);
                let point = |n: f64| 0.12 + 0.19 * (4.0 - (n % 8.0 - 4.0).abs());
                g.needle = point(beat) + (point(beat + 1.0) - point(beat)) * ease(p, 0.31, 0.85);
                g.visible = 0.86;
            }
            MarkState::Takeover => {
                g.gap = 1.8;
                g.hole = 0.64;
                g.scale = 0.91;
                g.tone = 0.90;
            }
            MarkState::Stopped => {
                g.gap = -0.65;
                g.scale = 1.20;
            }
        }
        g
    }
}

impl Motion {
    /// Goes to `state` as of `now`.
    pub fn enter(&mut self, state: MarkState, now: f64) {
        if state == self.state {
            return;
        }
        self.state = state;
        self.since = now;
        self.entry = [self.pose.left.x, self.pose.right.x, self.pose.core.x];
        self.settle = self.entry.iter().fold(0.0_f64, |most, a| most.max(a.abs())) * 0.017;
    }

    /// Moves on by `dt` seconds: whether there is more to come. `reduce` shows
    /// each state at rest.
    pub fn tick(&mut self, now: f64, dt: f64, input: Bands, reduce: bool) -> bool {
        let state = self.state;
        let t = (now - self.since).max(0.0);
        let stop = (state == MarkState::Stopped).then_some(t);
        let listening = state == MarkState::Listening;
        let still = matches!(state, MarkState::Takeover | MarkState::Stopped);

        let mut sounding = false;
        for (level, heard) in self.levels.iter_mut().zip(input) {
            let dx = (if listening { unit(heard) } else { 0.0 }) - *level;
            *level += dx * -(-dt / if dx > 0.0 { ATTACK } else { RELEASE }).exp_m1();
            sounding |= *level > SILENCE || heard > SILENCE;
        }

        let mut g = Goal::of(state, t, self.levels);
        let blend = if stop.is_some() || self.settle == 0.0 {
            1.0
        } else {
            ease(t, 0.0, self.settle)
        };
        let latch = g.latch;
        if state == MarkState::Working {
            g.gap *= blend;
        }
        if reduce && !still {
            g = Goal::REST;
        }
        let entry = self.entry;
        let turn = |i: usize, goal: f64| {
            if reduce {
                0.0
            } else {
                entry[i] * (1.0 - blend) + goal * blend
            }
        };
        let (corners, center) = match state {
            MarkState::Working => (LOCK, LOCK),
            MarkState::Takeover => (REST, CENTER),
            _ => (CORNERS, CENTER),
        };

        let pose = &mut self.pose;
        let mut moving = false;
        for (spring, goal, tune) in [
            (&mut pose.left, turn(0, g.left), TURN),
            (&mut pose.right, turn(1, g.right), TURN),
            (&mut pose.core, turn(2, g.core), TURN),
            (&mut pose.gap, g.gap, corners),
            (&mut pose.offset, g.offset, corners),
            (&mut pose.scale, g.scale, center),
            (&mut pose.tone, g.tone, TONE),
            (&mut pose.hole, g.hole, REST),
            (&mut pose.ring, g.ring, WIRE),
            (&mut pose.flash, g.flash, WIRE),
            (&mut pose.sweep, g.sweep, WIRE),
            (&mut pose.sight, g.sight, WIRE),
            (&mut pose.needle, g.needle, CORNERS),
            (&mut pose.needle_alpha, g.visible, WIRE),
        ] {
            moving |= spring.advance(goal, dt, tune, reduce, stop);
        }
        for (i, line) in pose.lines.iter_mut().enumerate() {
            let q = i as f64 / (BARS - 1) as f64;
            let mut height = resting(i);
            match state {
                MarkState::Listening => {
                    let at = 3.0 * q;
                    let low = at.floor() as usize;
                    let part = at - low as f64;
                    let strength =
                        self.levels[low] * (1.0 - part) + self.levels[(low + 1).min(3)] * part;
                    height = 0.74 * height + 9.2 * strength * (1.0 - 0.26 * (2.0 * q - 1.0).abs());
                }
                MarkState::Takeover => height = if i == 6 || i == 10 { 10.0 } else { 1.4 },
                MarkState::Stopped => height = if i.abs_diff(8) <= 2 { 7.0 } else { 0.0 },
                MarkState::Thinking if !reduce => height += 6.2 * bell(q, g.needle, 0.14),
                MarkState::Working if !reduce => {
                    height += (2.7 + 4.9 * latch) * bell(q, g.needle, 0.105);
                }
                _ => {}
            }
            moving |= line.advance(height, dt, LINES, reduce, stop);
        }
        moving
            || (listening && sounding)
            || (!reduce
                && (blend < 1.0
                    || matches!(
                        state,
                        MarkState::Idle | MarkState::Thinking | MarkState::Working
                    )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: f64 = 1.0 / 60.0;

    fn run(motion: &mut Motion, from: f64, seconds: f64, level: f64) -> bool {
        let mut more = true;
        for i in 1..=(seconds / FRAME) as usize {
            more = motion.tick(from + i as f64 * FRAME, FRAME, bands(level), false);
        }
        more
    }

    #[test]
    fn an_emergency_stop_is_at_rest_at_once() {
        let mut motion = Motion::default();
        motion.enter(MarkState::Thinking, 0.0);
        run(&mut motion, 0.0, 1.5, 0.0);
        assert!(motion.pose.left.x > 20.0, "it turns while it thinks");
        motion.enter(MarkState::Stopped, 1.5);
        assert!(!run(&mut motion, 1.5, 0.1, 0.0), "it moves no more");
        assert_eq!(motion.pose.left.x, 0.0);
        assert_eq!(motion.pose.scale.x, 1.20);
    }

    #[test]
    fn silence_draws_nothing_until_there_is_sound() {
        let mut motion = Motion::default();
        motion.enter(MarkState::Listening, 0.0);
        assert!(!run(&mut motion, 0.0, 4.0, 0.0), "a quiet microphone rests");
        let quiet = motion.pose.lines[8].x;
        assert!(run(&mut motion, 4.0, 1.0, 0.8));
        assert!(motion.pose.lines[8].x > quiet + 3.0);
    }

    #[test]
    fn without_motion_a_state_shows_at_rest() {
        let mut motion = Motion::default();
        motion.enter(MarkState::Working, 0.0);
        assert!(!motion.tick(0.5, FRAME, [0.0; 4], true));
        assert_eq!(motion.pose, Pose::default());
    }

    #[test]
    fn sound_that_is_no_number_is_silence() {
        assert_eq!(bands(f64::NAN), [0.0; 4]);
        assert_eq!(bands(0.001), [0.0; 4]);
        assert_eq!(bands(2.0), [0.86, 1.0, 0.92, 0.68]);
    }
}
