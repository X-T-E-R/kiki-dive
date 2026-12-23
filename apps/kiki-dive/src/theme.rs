//! The palette. Every color carries its light and its dark tone, so the
//! platform switches them with the appearance.

use nsh_core::element::{AdaptiveColor, Rgba, rgb, rgba};

const fn tone(light: Rgba, dark: Rgba) -> AdaptiveColor {
    AdaptiveColor {
        light: light.to_hsla(),
        dark: dark.to_hsla(),
    }
}

const fn alpha(hex: u32, alpha: f32) -> Rgba {
    rgba(hex << 8 | (alpha * 255.0 + 0.5) as u32)
}

/// The interface is in Simplified Chinese whatever the system's language, which
/// would otherwise pick the characters' font.
pub const TEXT: &str = if cfg!(target_os = "macos") {
    "system-ui, PingFang SC"
} else {
    "Segoe UI, Microsoft YaHei UI"
};
pub const MONO: &str = if cfg!(target_os = "macos") {
    "Menlo, PingFang SC"
} else {
    "Consolas, Microsoft YaHei UI"
};

/// Nothing.
pub const CLEAR: AdaptiveColor = tone(rgba(0), rgba(0));

pub const CANVAS: AdaptiveColor = tone(rgb(0xf5f5f7), rgb(0x0b0c0e));
pub const SIDEBAR: AdaptiveColor = tone(rgb(0xededf0), rgb(0x101114));
pub const SURFACE: AdaptiveColor = tone(rgb(0xffffff), rgb(0x15171b));
pub const SURFACE_SUBTLE: AdaptiveColor = tone(rgb(0xf4f4f6), rgb(0x1c1e24));
/// Under the pointer.
pub const WASH: AdaptiveColor = tone(alpha(0x18181b, 0.04), alpha(0xffffff, 0.045));
/// Selected, or a control's empty track.
pub const WASH_STRONG: AdaptiveColor = tone(alpha(0x18181b, 0.085), alpha(0xffffff, 0.095));

pub const INK: AdaptiveColor = tone(rgb(0x18181b), rgb(0xf4f4f5));
pub const INK_SECONDARY: AdaptiveColor = tone(rgb(0x52525b), rgb(0xa1a1aa));
pub const INK_FAINT: AdaptiveColor = tone(rgb(0x77777d), rgb(0x85858e));

pub const LINE: AdaptiveColor = tone(alpha(0x18181b, 0.08), alpha(0xffffff, 0.075));
pub const LINE_STRONG: AdaptiveColor = tone(alpha(0x18181b, 0.16), alpha(0xffffff, 0.15));

/// A filled control: the primary button, a switch that is on.
pub const CONTROL: AdaptiveColor = tone(rgb(0x18181b), rgb(0xf4f4f5));
pub const CONTROL_HOVER: AdaptiveColor = tone(rgb(0x27272a), rgb(0xe4e4e7));
/// On [`CONTROL`].
pub const ON_CONTROL: AdaptiveColor = tone(rgb(0xffffff), rgb(0x141518));

pub const ACCENT_WASH: AdaptiveColor = tone(alpha(0x18181b, 0.05), alpha(0xffffff, 0.07));

pub const OK: AdaptiveColor = tone(rgb(0x16a34a), rgb(0x4ade80));
pub const WARN: AdaptiveColor = tone(rgb(0xb45309), rgb(0xfbbf24));
pub const WARN_WASH: AdaptiveColor = tone(alpha(0xb45309, 0.09), alpha(0xfbbf24, 0.12));
pub const TEAL: AdaptiveColor = tone(rgb(0x0f766e), rgb(0x2dd4bf));
pub const DANGER: AdaptiveColor = tone(rgb(0xbe123c), rgb(0xfb7185));
pub const DANGER_LINE: AdaptiveColor = tone(alpha(0xbe123c, 0.35), alpha(0xfb7185, 0.42));
pub const DANGER_WASH: AdaptiveColor = tone(alpha(0xbe123c, 0.08), alpha(0xfb7185, 0.13));

/// Log output.
pub const CONSOLE: AdaptiveColor = tone(rgb(0x111215), rgb(0x0c0d10));
pub const ON_CONSOLE: AdaptiveColor = tone(rgb(0xe4e4e7), rgb(0xe4e4e7));

/// The capsule's own palette: opaque paper, one warm accent.
pub mod frame {
    use super::{AdaptiveColor, rgb, tone};

    pub const PAPER: AdaptiveColor = tone(rgb(0xfaf8f4), rgb(0x17191c));
    pub const INK: AdaptiveColor = tone(rgb(0x1b1a17), rgb(0xeeeae2));
    pub const SOFT: AdaptiveColor = tone(rgb(0xf1efe9), rgb(0x272b2f));
    pub const LINE: AdaptiveColor = tone(rgb(0xddd9d0), rgb(0x363d40));
    pub const BORDER: AdaptiveColor = tone(rgb(0xc3beb3), rgb(0x51595e));
    pub const MUTED: AdaptiveColor = tone(rgb(0x646057), rgb(0xb5bbb9));
    pub const GHOST: AdaptiveColor = tone(rgb(0x8c877b), rgb(0x909997));
    pub const HOT: AdaptiveColor = tone(rgb(0xc8401a), rgb(0xeb946f));
    pub const STOP: AdaptiveColor = tone(rgb(0xb9331d), rgb(0xff8971));
    pub const FIELD: AdaptiveColor = tone(rgb(0xfffefa), rgb(0x212428));
}
