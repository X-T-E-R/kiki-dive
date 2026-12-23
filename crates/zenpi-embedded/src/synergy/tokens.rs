//! Pure, terminal-independent `DesignTokens` mirrored from `zenterm-view-api`.
//!
//! Provides exact Dark and Light RGB values, the six perceptually uniform
//! OKLCH-derived workspace accents, TrueColor -> xterm-256 fallback mapping,
//! and terminal color-depth detection without depending on any UI crate.

use serde::{Deserialize, Serialize};

/// Token schema version matching `zenterm-view-api`.
pub const TOKENS_VERSION: u32 = 1;

/// Opaque 8-bit sRGB color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// Construct an opaque color from `0xRRGGBB`.
    pub const fn hex(rgb: u32) -> Self {
        Self((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
    }

    pub const fn to_tuple(self) -> (u8, u8, u8) {
        (self.0, self.1, self.2)
    }

    pub fn to_hex_string(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }

    /// Alpha-composite `self` at `alpha` (`0.0..=1.0`) over opaque `bg`.
    pub fn over(self, alpha: f32, bg: Rgb) -> Rgb {
        let a = alpha.clamp(0.0, 1.0);
        let mix = |fg: u8, b: u8| (f32::from(fg) * a + f32::from(b) * (1.0 - a)).round() as u8;
        Rgb(mix(self.0, bg.0), mix(self.1, bg.1), mix(self.2, bg.2))
    }

    /// WCAG relative luminance.
    pub fn luminance(self) -> f64 {
        fn channel(c: u8) -> f64 {
            let v = f64::from(c) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.0) + 0.7152 * channel(self.1) + 0.0722 * channel(self.2)
    }

    /// WCAG contrast ratio between two opaque colors.
    pub fn contrast(self, other: Rgb) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// Convert to the nearest xterm-256 palette index.
    pub fn to_ansi256(self) -> u8 {
        rgb_to_ansi256(self)
    }
}

/// Perceptual OKLCH color (`l` in `0..=1`, `c` chroma, `h` degrees).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Oklch {
    pub l: f64,
    pub c: f64,
    pub h: f64,
}

impl Oklch {
    pub const fn new(l: f64, c: f64, h: f64) -> Self {
        Self { l, c, h }
    }

    pub fn to_linear_srgb(self) -> [f64; 3] {
        let rad = self.h.to_radians();
        let (a, b) = (self.c * rad.cos(), self.c * rad.sin());
        let l_ = self.l + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
        let m_ = self.l - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
        let s_ = self.l - 0.089_484_177_5 * a - 1.291_485_548_0 * b;
        let (l, m, s) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
        [
            4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
            -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
            -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s,
        ]
    }

    pub fn in_srgb_gamut(self) -> bool {
        self.to_linear_srgb()
            .iter()
            .all(|v| (-1e-4..=1.0 + 1e-4).contains(v))
    }

    pub fn to_rgb(self) -> Rgb {
        let enc = |v: f64| {
            let v = v.clamp(0.0, 1.0);
            let e = if v <= 0.003_130_8 {
                12.92 * v
            } else {
                1.055 * v.powf(1.0 / 2.4) - 0.055
            };
            (e * 255.0).round() as u8
        };
        let [r, g, b] = self.to_linear_srgb();
        Rgb(enc(r), enc(g), enc(b))
    }
}

/// Curated Layer-1 workspace accents matching `zenterm-view-api`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccentToken {
    Sage,
    Cobalt,
    Amber,
    Orchid,
    Teal,
    Coral,
}

impl AccentToken {
    pub const ALL: [Self; 6] = [
        Self::Sage,
        Self::Cobalt,
        Self::Amber,
        Self::Orchid,
        Self::Teal,
        Self::Coral,
    ];

    pub const fn hue(self) -> f64 {
        match self {
            Self::Sage => 145.0,
            Self::Cobalt => 255.0,
            Self::Amber => 75.0,
            Self::Orchid => 320.0,
            Self::Teal => 195.0,
            Self::Coral => 30.0,
        }
    }

    pub const fn chroma(self) -> f64 {
        match self {
            Self::Sage | Self::Teal => 0.090,
            Self::Cobalt | Self::Amber | Self::Orchid => 0.110,
            Self::Coral => 0.120,
        }
    }

    pub fn nth(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Sage => "sage",
            Self::Cobalt => "cobalt",
            Self::Amber => "amber",
            Self::Orchid => "orchid",
            Self::Teal => "teal",
            Self::Coral => "coral",
        }
    }
}

/// Active theme polarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

/// Output color capability of the host terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorDepth {
    TrueColor,
    Ansi256,
    Mono,
}

/// Resolved terminal-ready color value with zero UI-crate coupling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedColor {
    Rgb(u8, u8, u8),
    Ansi256(u8),
    Default,
}

/// Detect terminal color depth from `COLORTERM`, `TERM`, and `NO_COLOR`.
///
/// Honors `NO_COLOR` (any non-empty value disables color).
pub fn detect_color_depth(
    colorterm: Option<&str>,
    term: Option<&str>,
    no_color: Option<&str>,
) -> ColorDepth {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return ColorDepth::Mono;
    }
    if let Some(ct) = colorterm {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("truecolor") || lower.contains("24bit") {
            return ColorDepth::TrueColor;
        }
    }
    let Some(t) = term else {
        return ColorDepth::Mono;
    };
    let lower = t.to_ascii_lowercase();
    if lower.is_empty() || lower == "dumb" {
        ColorDepth::Mono
    } else if lower.contains("direct") {
        ColorDepth::TrueColor
    } else {
        ColorDepth::Ansi256
    }
}

/// Map an arbitrary sRGB color to the nearest xterm-256 index (`16..=255`).
pub fn rgb_to_ansi256(rgb: Rgb) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

    fn nearest_cube(v: u8) -> (usize, i32) {
        let mut best_idx = 0;
        let mut best_dist = i32::MAX;
        for (i, &c) in CUBE.iter().enumerate() {
            let d = (i32::from(v) - i32::from(c)).abs();
            if d < best_dist {
                best_dist = d;
                best_idx = i;
            }
        }
        (best_idx, best_dist)
    }

    let (ri, _) = nearest_cube(rgb.0);
    let (gi, _) = nearest_cube(rgb.1);
    let (bi, _) = nearest_cube(rgb.2);
    let cube_idx = 16 + (36 * ri + 6 * gi + bi) as u8;
    let cube_dist = sq_dist(rgb, Rgb(CUBE[ri], CUBE[gi], CUBE[bi]));

    let avg = (f32::from(rgb.0) + f32::from(rgb.1) + f32::from(rgb.2)) / 3.0;
    let gray_step = ((avg - 8.0) / 10.0).round().clamp(0.0, 23.0) as u8;
    let gray_level = 8 + gray_step * 10;
    let gray_idx = 232 + gray_step;
    let gray_dist = sq_dist(rgb, Rgb(gray_level, gray_level, gray_level));

    if gray_dist < cube_dist {
        gray_idx
    } else {
        cube_idx
    }
}

fn sq_dist(a: Rgb, b: Rgb) -> i32 {
    let dr = i32::from(a.0) - i32::from(b.0);
    let dg = i32::from(a.1) - i32::from(b.1);
    let db = i32::from(a.2) - i32::from(b.2);
    dr * dr + dg * dg + db * db
}

/// Complete flattened token palette mirroring `zenterm-view-api::DesignTokens`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DesignTokens {
    pub version: u32,
    pub mode: ThemeMode,
    pub bg_window: Rgb,
    pub bg_rail: Rgb,
    pub bg_l2: Rgb,
    pub bg_canvas: Rgb,
    pub bg_surface: Rgb,
    pub bg_elevated: Rgb,
    pub hover: Rgb,
    pub selected: Rgb,
    pub text: Rgb,
    pub text_secondary: Rgb,
    pub text_muted: Rgb,
    pub on_accent: Rgb,
    pub accent: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub error: Rgb,
    pub info: Rgb,
    pub ok_bg: Rgb,
    pub warn_bg: Rgb,
    pub error_bg: Rgb,
    pub hairline: Rgb,
    pub hairline_strong: Rgb,
    pub focus_ring: Rgb,
    pub badge_bg: Rgb,
    pub accent_lightness: f64,
}

impl DesignTokens {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
        }
    }

    /// Exact `zenterm-view-api::DesignTokens::dark()` palette.
    pub fn dark() -> Self {
        let l1_rail = Rgb::hex(0x121417);
        let l2_strip = Rgb::hex(0x18191d);
        let canvas = Rgb::hex(0x1d1e21);
        let ok = Rgb::hex(0x5aca94);
        let warn = Rgb::hex(0xe9b452);
        let error = Rgb::hex(0xed7668);
        let info = Rgb::hex(0x6aa7f4);
        Self {
            version: TOKENS_VERSION,
            mode: ThemeMode::Dark,
            bg_window: Rgb::hex(0x0d0e11),
            bg_rail: l1_rail,
            bg_l2: l2_strip,
            bg_canvas: canvas,
            bg_surface: Rgb::hex(0x212326),
            bg_elevated: Rgb::hex(0x2a2e36),
            hover: Rgb::hex(0x282a2e),
            selected: Rgb::hex(0xffffff).over(0.09, canvas),
            text: Rgb::hex(0xe6e8ec),
            text_secondary: Rgb::hex(0xb4b7be),
            text_muted: Rgb::hex(0x83868e),
            on_accent: Rgb::hex(0x101214),
            accent: info,
            ok,
            warn,
            error,
            info,
            ok_bg: ok.over(0.16, canvas),
            warn_bg: warn.over(0.16, canvas),
            error_bg: error.over(0.16, canvas),
            hairline: Rgb::hex(0xffffff).over(0.08, canvas),
            hairline_strong: Rgb::hex(0xffffff).over(0.10, canvas),
            focus_ring: info,
            badge_bg: error.over(0.16, l2_strip),
            accent_lightness: 0.72,
        }
    }

    /// Exact `zenterm-view-api::DesignTokens::light()` palette.
    pub fn light() -> Self {
        let l1_rail = Rgb::hex(0xe6e8eb);
        let l2_strip = Rgb::hex(0xf0f2f4);
        let canvas = Rgb::hex(0xfbfcfd);
        let ok = Rgb::hex(0x21895d);
        let warn = Rgb::hex(0xb77610);
        let error = Rgb::hex(0xc0453b);
        let info = Rgb::hex(0x2971c6);
        Self {
            version: TOKENS_VERSION,
            mode: ThemeMode::Light,
            bg_window: Rgb::hex(0xebedef),
            bg_rail: l1_rail,
            bg_l2: l2_strip,
            bg_canvas: canvas,
            bg_surface: Rgb::hex(0xf5f6f8),
            bg_elevated: Rgb::hex(0xffffff),
            hover: Rgb::hex(0xdee0e4),
            selected: Rgb::hex(0x000000).over(0.07, canvas),
            text: Rgb::hex(0x1f2227),
            text_secondary: Rgb::hex(0x4d5057),
            text_muted: Rgb::hex(0x6b6f76),
            on_accent: Rgb::hex(0xffffff),
            accent: info,
            ok,
            warn,
            error,
            info,
            ok_bg: ok.over(0.14, canvas),
            warn_bg: warn.over(0.14, canvas),
            error_bg: error.over(0.14, canvas),
            hairline: Rgb::hex(0x000000).over(0.08, canvas),
            hairline_strong: Rgb::hex(0x000000).over(0.10, canvas),
            focus_ring: info,
            badge_bg: error.over(0.14, l2_strip),
            accent_lightness: 0.58,
        }
    }

    /// Workspace accent color by index (wraps modulo 6).
    pub fn accent(&self, index: usize) -> Rgb {
        self.accent_token(AccentToken::nth(index))
    }

    /// Workspace accent color for a named token.
    pub fn accent_token(&self, token: AccentToken) -> Rgb {
        self.accent_oklch(token).to_rgb()
    }

    /// Workspace accent in OKLCH space.
    pub fn accent_oklch(&self, token: AccentToken) -> Oklch {
        Oklch::new(self.accent_lightness, token.chroma(), token.hue())
    }

    /// Inactive pane header text color (`0.6` opacity over `bg_surface`).
    pub fn inactive_header_text(&self) -> Rgb {
        self.text_secondary.over(0.6, self.bg_surface)
    }

    /// Resolve a token color for the active terminal [`ColorDepth`].
    pub fn resolve(&self, color: Rgb, depth: ColorDepth) -> ResolvedColor {
        match depth {
            ColorDepth::TrueColor => ResolvedColor::Rgb(color.0, color.1, color.2),
            ColorDepth::Ansi256 => ResolvedColor::Ansi256(rgb_to_ansi256(color)),
            ColorDepth::Mono => ResolvedColor::Default,
        }
    }

    /// Resolve a workspace accent index for the active [`ColorDepth`].
    pub fn resolve_accent(&self, index: usize, depth: ColorDepth) -> ResolvedColor {
        self.resolve(self.accent(index), depth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn dark_and_light_match_zenterm_exact_hex() {
        let d = DesignTokens::dark();
        assert_eq!(d.version, TOKENS_VERSION);
        assert_eq!(d.bg_window, Rgb::hex(0x0d0e11));
        assert_eq!(d.bg_rail, Rgb::hex(0x121417));
        assert_eq!(d.bg_l2, Rgb::hex(0x18191d));
        assert_eq!(d.bg_canvas, Rgb::hex(0x1d1e21));
        assert_eq!(d.bg_surface, Rgb::hex(0x212326));
        assert_eq!(d.bg_elevated, Rgb::hex(0x2a2e36));
        assert_eq!(d.hover, Rgb::hex(0x282a2e));
        assert_eq!(d.text, Rgb::hex(0xe6e8ec));
        assert_eq!(d.text_secondary, Rgb::hex(0xb4b7be));
        assert_eq!(d.text_muted, Rgb::hex(0x83868e));
        assert_eq!(d.ok, Rgb::hex(0x5aca94));
        assert_eq!(d.warn, Rgb::hex(0xe9b452));
        assert_eq!(d.error, Rgb::hex(0xed7668));
        assert_eq!(d.info, Rgb::hex(0x6aa7f4));
        assert_eq!(d.focus_ring, d.info);
        assert_eq!(d.accent, d.info);

        let l = DesignTokens::light();
        assert_eq!(l.bg_window, Rgb::hex(0xebedef));
        assert_eq!(l.bg_rail, Rgb::hex(0xe6e8eb));
        assert_eq!(l.bg_l2, Rgb::hex(0xf0f2f4));
        assert_eq!(l.bg_canvas, Rgb::hex(0xfbfcfd));
        assert_eq!(l.bg_surface, Rgb::hex(0xf5f6f8));
        assert_eq!(l.bg_elevated, Rgb::hex(0xffffff));
        assert_eq!(l.hover, Rgb::hex(0xdee0e4));
        assert_eq!(l.text, Rgb::hex(0x1f2227));
        assert_eq!(l.text_secondary, Rgb::hex(0x4d5057));
        assert_eq!(l.text_muted, Rgb::hex(0x6b6f76));
        assert_eq!(l.ok, Rgb::hex(0x21895d));
        assert_eq!(l.warn, Rgb::hex(0xb77610));
        assert_eq!(l.error, Rgb::hex(0xc0453b));
        assert_eq!(l.info, Rgb::hex(0x2971c6));
        assert_eq!(l.focus_ring, l.info);
    }

    #[test]
    fn accents_match_oklch_canon_and_stay_in_gamut() {
        let d = DesignTokens::dark();
        let l = DesignTokens::light();
        let expected = [
            (0x81b482, 0x578859),
            (0x74a7e8, 0x4b7cba),
            (0xcd9a50, 0xa07020),
            (0xc38ecf, 0x9764a3),
            (0x57b6b6, 0x238b8b),
            (0xe68677, 0xb65c4e),
        ];
        let close = |a: Rgb, b: Rgb| {
            (i32::from(a.0) - i32::from(b.0)).abs() <= 2
                && (i32::from(a.1) - i32::from(b.1)).abs() <= 2
                && (i32::from(a.2) - i32::from(b.2)).abs() <= 2
        };
        for (idx, (dh, lh)) in expected.iter().enumerate() {
            let token = AccentToken::nth(idx);
            assert!(d.accent_oklch(token).in_srgb_gamut());
            assert!(l.accent_oklch(token).in_srgb_gamut());
            assert!(close(d.accent(idx), Rgb::hex(*dh)));
            assert!(close(l.accent(idx), Rgb::hex(*lh)));
        }
        assert_eq!(d.accent(0), d.accent(6));
        let uniq: HashSet<_> = (0..6).map(|i| d.accent(i)).collect();
        assert_eq!(uniq.len(), 6);
    }

    #[test]
    fn surfaces_step_up_and_meet_wcag_contrast() {
        for t in [DesignTokens::dark(), DesignTokens::light()] {
            assert!(t.bg_rail.luminance() < t.bg_l2.luminance());
            assert!(t.bg_l2.luminance() < t.bg_canvas.luminance());
            for bg in [t.bg_canvas, t.bg_rail, t.bg_l2, t.bg_surface] {
                assert!(t.text.contrast(bg) >= 7.0);
                assert!(t.text_secondary.contrast(bg) >= 4.5);
            }
            for c in [t.ok, t.warn, t.error] {
                assert!(c.contrast(t.bg_canvas) >= 3.0);
            }
        }
    }

    #[test]
    fn ansi256_mapping_handles_cube_and_grayscale() {
        assert_eq!(rgb_to_ansi256(Rgb(0, 0, 0)), 16);
        assert_eq!(rgb_to_ansi256(Rgb(255, 255, 255)), 231);
        assert_eq!(rgb_to_ansi256(Rgb(255, 0, 0)), 196);
        assert_eq!(rgb_to_ansi256(Rgb(0, 255, 0)), 46);
        assert_eq!(rgb_to_ansi256(Rgb(0, 0, 255)), 21);
        let mid = rgb_to_ansi256(Rgb(128, 128, 128));
        assert!(
            (232..=255).contains(&mid),
            "expected grayscale ramp, got {mid}"
        );
        for tokens in [DesignTokens::dark(), DesignTokens::light()] {
            let idx = tokens.ok.to_ansi256();
            assert!(idx >= 16);
        }
    }

    #[test]
    fn detect_color_depth_respects_no_color_and_env() {
        assert_eq!(
            detect_color_depth(Some("truecolor"), Some("xterm-256color"), Some("1")),
            ColorDepth::Mono
        );
        assert_eq!(
            detect_color_depth(Some("truecolor"), Some("xterm-256color"), Some("")),
            ColorDepth::TrueColor
        );
        assert_eq!(
            detect_color_depth(Some("24bit"), Some("screen"), None),
            ColorDepth::TrueColor
        );
        assert_eq!(
            detect_color_depth(None, Some("xterm-direct"), None),
            ColorDepth::TrueColor
        );
        assert_eq!(
            detect_color_depth(None, Some("xterm-256color"), None),
            ColorDepth::Ansi256
        );
        assert_eq!(
            detect_color_depth(None, Some("dumb"), None),
            ColorDepth::Mono
        );
        assert_eq!(detect_color_depth(None, None, None), ColorDepth::Mono);
    }

    #[test]
    fn resolve_switches_cleanly_by_color_depth() {
        let t = DesignTokens::dark();
        assert_eq!(
            t.resolve(t.accent, ColorDepth::TrueColor),
            ResolvedColor::Rgb(0x6a, 0xa7, 0xf4)
        );
        assert_eq!(
            t.resolve(t.accent, ColorDepth::Ansi256),
            ResolvedColor::Ansi256(rgb_to_ansi256(t.accent))
        );
        assert_eq!(
            t.resolve(t.accent, ColorDepth::Mono),
            ResolvedColor::Default
        );
    }
}
