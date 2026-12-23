//! Ratatui theme adapter over [`crate::synergy::tokens::DesignTokens`] with
//! host-adaptive WCAG 2.1 contrast repair and unified 5-state calm [`Attention`].
//!
//! Converts terminal-independent sRGB/OKLCH tokens (and probed host terminal
//! palettes from [`crate::tui::probe::HostTerminalPalette`]) into `ratatui::style`
//! values for TrueColor, xterm-256, and `NO_COLOR`/Mono terminals without
//! relying on legacy named terminal palette colors.

use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;

use crate::synergy::ConnectionPhase;
use crate::synergy::agent_graph::AgentStatus;
use crate::synergy::tokens::{
    AccentToken, ColorDepth, DesignTokens, ResolvedColor, Rgb, ThemeMode, detect_color_depth,
};
use crate::tui::probe::{HostTerminalPalette, infer_polarity_bt601};

const BLACK: Rgb = Rgb::hex(0x000000);
const WHITE: Rgb = Rgb::hex(0xffffff);

/// WCAG 2.1 relative luminance (`0.0` black ..= `1.0` white).
pub fn wcag_relative_luminance(rgb: Rgb) -> f64 {
    rgb.luminance()
}

/// WCAG 2.1 contrast ratio (`1.0` identical ..= `21.0` black-on-white).
pub fn wcag_contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    a.contrast(b)
}

/// Linear sRGB channel blend moving `base` toward `target` by `weight_pct` (`0..=100`).
pub fn blend_rgb(base: Rgb, target: Rgb, weight_pct: u8) -> Rgb {
    let w = f32::from(weight_pct.min(100)) / 100.0;
    target.over(w, base)
}

/// Synthesize a hue-preserving active-row tint over `bg` for text color `fg`.
///
/// Reuses `ansi8` directly if it already satisfies `contrast(bg, c) >= 1.3` and
/// `contrast(fg, c) >= 4.5`. Otherwise sweeps `w` in `{10%, 15%, ..., 95%}`
/// blending `bg` toward `fg`, choosing the first candidate with
/// `contrast(bg, c) >= 1.3` AND `contrast(fg, c) >= 4.5` (relaxing to `3.0`
/// only if `4.5` is unattainable across the sweep).
pub fn synthesize_active_row_tint(bg: Rgb, fg: Rgb, ansi8: Option<Rgb>) -> Rgb {
    if let Some(c) = ansi8
        && wcag_contrast_ratio(bg, c) >= 1.3
        && wcag_contrast_ratio(fg, c) >= 4.5
    {
        return c;
    }
    for min_fg in [4.5_f64, 3.0_f64] {
        for w in (10u8..=95).step_by(5) {
            let candidate = blend_rgb(bg, fg, w);
            if wcag_contrast_ratio(bg, candidate) >= 1.3
                && wcag_contrast_ratio(fg, candidate) >= min_fg
            {
                return candidate;
            }
        }
    }
    let fallback_target = if wcag_relative_luminance(bg) < 0.5 {
        WHITE
    } else {
        BLACK
    };
    blend_rgb(bg, fallback_target, 20)
}

/// Pick a high-contrast foreground color on `fill`: prefers `preferred` when
/// `wcag_contrast_ratio(preferred, fill) >= 4.5`, else picks `#000000` or
/// `#ffffff` whichever achieves the higher WCAG contrast ratio.
pub fn contrasting_foreground(fill: Rgb, preferred: Rgb) -> Rgb {
    if wcag_contrast_ratio(preferred, fill) >= 4.5 {
        return preferred;
    }
    if wcag_contrast_ratio(BLACK, fill) >= wcag_contrast_ratio(WHITE, fill) {
        BLACK
    } else {
        WHITE
    }
}

/// Compute host-adaptive selection `(fg, bg)` colors by blending `bg` 28%
/// toward `#ffffff` (when luminance `< 0.5`) or `#000000` (when `>= 0.5`),
/// then choosing `#000000` or `#ffffff` foreground maximizing WCAG contrast.
pub fn host_adaptive_selection(bg: Rgb) -> (Rgb, Rgb) {
    let target = if wcag_relative_luminance(bg) < 0.5 {
        WHITE
    } else {
        BLACK
    };
    let sel_bg = blend_rgb(bg, target, 28);
    let sel_fg = if wcag_contrast_ratio(BLACK, sel_bg) >= wcag_contrast_ratio(WHITE, sel_bg) {
        BLACK
    } else {
        WHITE
    };
    (sel_fg, sel_bg)
}

/// Semantic status tone for pane headers, agent dots, and tab indicators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusTone {
    Idle,
    Running,
    WaitingApproval,
    Ok,
    Warn,
    Error,
    Info,
    Disconnected,
    Reconnecting,
}

impl StatusTone {
    /// Map a transport-agnostic [`ConnectionPhase`] onto a visual tone.
    pub const fn from_connection_phase(phase: ConnectionPhase) -> Self {
        match phase {
            ConnectionPhase::Connected => Self::Ok,
            ConnectionPhase::Connecting | ConnectionPhase::Handshaking => Self::Info,
            ConnectionPhase::HostKeyPrompt => Self::WaitingApproval,
            ConnectionPhase::Reconnecting { .. } => Self::Reconnecting,
            ConnectionPhase::Disconnected => Self::Disconnected,
            ConnectionPhase::Failed => Self::Error,
        }
    }
}

/// Unified 5-state calm agent attention taxonomy (`Blocked > DoneUnseen > Working > IdleSeen > Unknown`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Attention {
    Blocked,
    DoneUnseen,
    Working,
    IdleSeen,
    #[default]
    Unknown,
}

impl Attention {
    /// Attention escalation priority (`Blocked=4 > DoneUnseen=3 > Working=2 > IdleSeen=1 > Unknown=0`).
    pub const fn priority(self) -> u8 {
        match self {
            Self::Blocked => 4,
            Self::DoneUnseen => 3,
            Self::Working => 2,
            Self::IdleSeen => 1,
            Self::Unknown => 0,
        }
    }

    /// Return the higher-priority state between `self` and `other` (for collapsed group bubbling).
    pub const fn escalate(self, other: Self) -> Self {
        if other.priority() > self.priority() {
            other
        } else {
            self
        }
    }

    /// Canonical lowercase label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::DoneUnseen => "done",
            Self::Working => "working",
            Self::IdleSeen => "idle",
            Self::Unknown => "unknown",
        }
    }

    /// Map a live [`AgentStatus`] plus whether the user has already seen its
    /// completion (`seen`) onto the 5-state calm attention taxonomy.
    pub const fn from_agent_status(status: AgentStatus, seen: bool) -> Self {
        match status {
            AgentStatus::WaitingApproval | AgentStatus::Red => Self::Blocked,
            AgentStatus::Running => Self::Working,
            AgentStatus::Idle | AgentStatus::Green => {
                if seen {
                    Self::IdleSeen
                } else {
                    Self::DoneUnseen
                }
            }
            AgentStatus::Disconnected => Self::Unknown,
        }
    }
}

/// Glyph palette for [`Attention`] badges (`Dots` default vs colorblind-safe `Symbols`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AttentionGlyphSet {
    #[default]
    Dots,
    Symbols,
}

/// Renderable glyph for a calm [`Attention`] state in the chosen glyph set.
pub const fn badge_glyph(attention: Attention, set: AttentionGlyphSet) -> &'static str {
    match set {
        AttentionGlyphSet::Dots => match attention {
            Attention::Blocked | Attention::DoneUnseen | Attention::Working => "●",
            Attention::IdleSeen => "○",
            Attention::Unknown => "·",
        },
        AttentionGlyphSet::Symbols => match attention {
            Attention::Blocked => "×",
            Attention::DoneUnseen => "✓",
            Attention::Working => "◐",
            Attention::IdleSeen => "○",
            Attention::Unknown => "·",
        },
    }
}

/// Visual role of a compact chrome pill or badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BadgeKind {
    Attention,
    Ssh,
    Env,
    Branch,
    BranchDirty,
    Mode,
    Cwd,
    Ok,
    Warn,
    Error,
    Info,
    Action,
}

/// Host-adapted, WCAG-repaired Ratatui color palette layered onto [`TuiTheme`].
#[derive(Clone, Debug, PartialEq)]
pub struct AdaptivePalette {
    pub native_canvas: bool,
    pub canvas_bg: Color,
    pub sidebar_bg: Color,
    pub text_fg: Color,
    pub active_row_bg: Color,
    pub active_row_rgb: Rgb,
    pub accent: Color,
    pub accent_rgb: Rgb,
    pub accent_fg: Color,
    pub accent_fg_rgb: Rgb,
    pub fill_fg: Color,
    pub fill_fg_rgb: Rgb,
    pub overlay0: Color,
    pub overlay1: Color,
    pub surface_dim: Color,
    pub selection_fg: Color,
    pub selection_fg_rgb: Rgb,
    pub selection_bg: Color,
    pub selection_bg_rgb: Rgb,
    pub resize_accent: Color,
    pub attention_blocked: Color,
    pub attention_done: Color,
    pub attention_working: Color,
    pub attention_idle: Color,
    pub attention_unknown: Color,
    pub host_bg_rgb: Rgb,
    pub host_fg_rgb: Rgb,
}

impl AdaptivePalette {
    fn from_tokens(tokens: &DesignTokens, depth: ColorDepth, native_canvas: bool) -> Self {
        Self::from_host(
            tokens,
            depth,
            &HostTerminalPalette::default(),
            native_canvas,
        )
    }

    fn from_host(
        tokens: &DesignTokens,
        depth: ColorDepth,
        host: &HostTerminalPalette,
        native_canvas: bool,
    ) -> Self {
        let resolve = |rgb: Rgb| TuiTheme::resolved_to_color(tokens.resolve(rgb, depth));
        let bg_rgb = host.bg.unwrap_or(tokens.bg_canvas);
        let fg_rgb = host.fg.unwrap_or(tokens.text);

        let (canvas_bg, sidebar_bg, text_fg) = if native_canvas || depth == ColorDepth::Mono {
            (Color::Reset, Color::Reset, Color::Reset)
        } else {
            (resolve(bg_rgb), resolve(tokens.bg_rail), resolve(fg_rgb))
        };

        let active_row_rgb = synthesize_active_row_tint(bg_rgb, fg_rgb, host.ansi[8]);
        let active_row_bg = resolve(active_row_rgb);

        let accent_rgb = host.ansi[4].unwrap_or(tokens.accent);
        let accent = resolve(accent_rgb);
        let accent_fg_rgb = contrasting_foreground(accent_rgb, bg_rgb);
        let accent_fg = resolve(accent_fg_rgb);

        let warn_rgb = pick_readable(host.ansi[3], tokens.warn, bg_rgb);
        let fill_fg_rgb = contrasting_foreground(warn_rgb, bg_rgb);
        let fill_fg = resolve(fill_fg_rgb);

        let muted0_candidate = host.ansi[7].unwrap_or(tokens.text_muted);
        let muted1_candidate = host.ansi[15].unwrap_or(tokens.text_secondary);
        let overlay0 = rescue_muted(
            muted0_candidate,
            bg_rgb,
            fg_rgb,
            native_canvas,
            depth,
            tokens,
        );
        let overlay1 = rescue_muted(
            muted1_candidate,
            bg_rgb,
            fg_rgb,
            native_canvas,
            depth,
            tokens,
        );
        let surface_dim_rgb = if host.bg.is_some() {
            blend_rgb(bg_rgb, fg_rgb, 14)
        } else {
            tokens.hairline_strong
        };
        let surface_dim = resolve(surface_dim_rgb);

        let (selection_fg_rgb, selection_bg_rgb) = host_adaptive_selection(bg_rgb);
        let selection_fg = resolve(selection_fg_rgb);
        let selection_bg = resolve(selection_bg_rgb);

        let resize_rgb = pick_readable(
            host.ansi[5],
            tokens.accent_token(AccentToken::Orchid),
            bg_rgb,
        );
        let blocked_rgb = pick_readable(host.ansi[1], tokens.error, bg_rgb);
        let done_rgb = pick_readable(host.ansi[6], tokens.accent_token(AccentToken::Teal), bg_rgb);
        let idle_rgb = pick_readable(host.ansi[2], tokens.ok, bg_rgb);

        Self {
            native_canvas,
            canvas_bg,
            sidebar_bg,
            text_fg,
            active_row_bg,
            active_row_rgb,
            accent,
            accent_rgb,
            accent_fg,
            accent_fg_rgb,
            fill_fg,
            fill_fg_rgb,
            overlay0,
            overlay1,
            surface_dim,
            selection_fg,
            selection_fg_rgb,
            selection_bg,
            selection_bg_rgb,
            resize_accent: resolve(resize_rgb),
            attention_blocked: resolve(blocked_rgb),
            attention_done: resolve(done_rgb),
            attention_working: resolve(warn_rgb),
            attention_idle: resolve(idle_rgb),
            attention_unknown: overlay0,
            host_bg_rgb: bg_rgb,
            host_fg_rgb: fg_rgb,
        }
    }
}

fn pick_readable(host_candidate: Option<Rgb>, fallback: Rgb, bg: Rgb) -> Rgb {
    host_candidate
        .filter(|&c| wcag_contrast_ratio(c, bg) >= 3.0)
        .unwrap_or(fallback)
}

fn rescue_muted(
    candidate: Rgb,
    bg: Rgb,
    readable_fg: Rgb,
    native_canvas: bool,
    depth: ColorDepth,
    tokens: &DesignTokens,
) -> Color {
    if depth == ColorDepth::Mono {
        return Color::Reset;
    }
    if wcag_contrast_ratio(candidate, bg) >= 3.0 {
        return TuiTheme::resolved_to_color(tokens.resolve(candidate, depth));
    }
    if native_canvas {
        Color::Reset
    } else {
        TuiTheme::resolved_to_color(tokens.resolve(readable_fg, depth))
    }
}

/// Ratatui-ready theme resolved from [`DesignTokens`] for a specific mode and depth.
#[derive(Clone, Debug, PartialEq)]
pub struct TuiTheme {
    mode: ThemeMode,
    depth: ColorDepth,
    tokens: DesignTokens,
    adaptive: AdaptivePalette,
}

impl Default for TuiTheme {
    fn default() -> Self {
        Self::new(ThemeMode::Dark, ColorDepth::TrueColor)
    }
}

impl TuiTheme {
    /// Build a theme for the given polarity and terminal color depth.
    pub fn new(mode: ThemeMode, depth: ColorDepth) -> Self {
        let tokens = DesignTokens::for_mode(mode);
        let adaptive = AdaptivePalette::from_tokens(&tokens, depth, false);
        Self {
            mode,
            depth,
            tokens,
            adaptive,
        }
    }

    /// Build a theme by probing `COLORTERM`, `TERM`, and `NO_COLOR`.
    pub fn from_env(mode: ThemeMode) -> Self {
        let colorterm = std::env::var("COLORTERM").ok();
        let term = std::env::var("TERM").ok();
        let no_color = std::env::var("NO_COLOR").ok();
        let depth = detect_color_depth(colorterm.as_deref(), term.as_deref(), no_color.as_deref());
        Self::new(mode, depth)
    }

    /// Adapt this theme to a probed [`HostTerminalPalette`] using WCAG 2.1 contrast
    /// repair. When `native_canvas` is `true`, canvas and sidebar backgrounds use
    /// `Color::Reset` so panes float seamlessly on the host terminal background.
    pub fn adapt_to_host(&self, host: &HostTerminalPalette, native_canvas: bool) -> Self {
        let mode = host.bg.map(infer_polarity_bt601).unwrap_or(self.mode);
        let tokens = DesignTokens::for_mode(mode);
        let adaptive = AdaptivePalette::from_host(&tokens, self.depth, host, native_canvas);
        Self {
            mode,
            depth: self.depth,
            tokens,
            adaptive,
        }
    }

    /// Active polarity (`Dark` or `Light`).
    pub const fn mode(&self) -> ThemeMode {
        self.mode
    }

    /// Active terminal color capability (`TrueColor`, `Ansi256`, or `Mono`).
    pub const fn depth(&self) -> ColorDepth {
        self.depth
    }

    /// Underlying pure design tokens.
    pub const fn tokens(&self) -> &DesignTokens {
        &self.tokens
    }

    /// WCAG-repaired host-adaptive color palette.
    pub const fn adaptive(&self) -> &AdaptivePalette {
        &self.adaptive
    }

    /// Whether canvas & sidebar inherit the host terminal background (`Color::Reset`).
    pub const fn is_native_canvas(&self) -> bool {
        self.adaptive.native_canvas
    }

    /// Explicitly switch polarity and recompute tokens.
    pub fn set_mode(&mut self, mode: ThemeMode) {
        self.mode = mode;
        self.tokens = DesignTokens::for_mode(mode);
        self.adaptive =
            AdaptivePalette::from_tokens(&self.tokens, self.depth, self.adaptive.native_canvas);
    }

    /// Flip between Dark and Light polarity and return the new mode.
    pub fn toggle_mode(&mut self) -> ThemeMode {
        let next = match self.mode {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
        self.set_mode(next);
        next
    }

    /// Return a copy of this theme adapted to a different [`ColorDepth`].
    pub fn with_depth(&self, depth: ColorDepth) -> Self {
        let mut next = Self::new(self.mode, depth);
        if self.adaptive.native_canvas {
            next.adaptive = AdaptivePalette::from_tokens(&next.tokens, depth, true);
        }
        next
    }

    /// Convert a [`ResolvedColor`] into a Ratatui [`Color`].
    pub const fn resolved_to_color(color: ResolvedColor) -> Color {
        match color {
            ResolvedColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
            ResolvedColor::Ansi256(idx) => Color::Indexed(idx),
            ResolvedColor::Default => Color::Reset,
        }
    }

    /// Resolve an arbitrary token RGB color for the active color depth.
    pub fn resolve_color(&self, rgb: Rgb) -> Color {
        Self::resolved_to_color(self.tokens.resolve(rgb, self.depth))
    }

    /// Workspace OKLCH accent color by index (wraps modulo 6).
    pub fn accent_color(&self, idx: usize) -> Color {
        Self::resolved_to_color(self.tokens.resolve_accent(idx, self.depth))
    }

    /// Workspace OKLCH accent color by named token.
    pub fn accent_token_color(&self, token: AccentToken) -> Color {
        self.resolve_color(self.tokens.accent_token(token))
    }

    /// High-contrast foreground intended for text on the active accent fill.
    pub const fn accent_foreground(&self) -> Color {
        self.adaptive.accent_fg
    }

    /// High-contrast foreground intended for warning/semantic banners (never white-on-yellow).
    pub const fn fill_foreground(&self) -> Color {
        self.adaptive.fill_fg
    }

    /// High-contrast foreground computed for an arbitrary banner fill `Rgb`.
    pub fn fill_foreground_for(&self, fill: Rgb) -> Color {
        self.resolve_color(contrasting_foreground(fill, self.adaptive.host_bg_rgb))
    }

    /// Canvas background color (`Color::Reset` when `native_canvas == true`).
    pub const fn canvas_bg(&self) -> Color {
        self.adaptive.canvas_bg
    }

    /// Sidebar background color (`Color::Reset` when `native_canvas == true`).
    pub const fn sidebar_bg(&self) -> Color {
        self.adaptive.sidebar_bg
    }

    /// Quiet border / muted metadata color (rescued when contrast `< 3.0`).
    pub const fn overlay0_color(&self) -> Color {
        self.adaptive.overlay0
    }

    /// Secondary text / focused scrollbar thumb color (rescued when contrast `< 3.0`).
    pub const fn overlay1_color(&self) -> Color {
        self.adaptive.overlay1
    }

    /// Subtle hairline / unfocused scrollbar track color.
    pub const fn surface_dim_color(&self) -> Color {
        self.adaptive.surface_dim
    }

    /// Focused pane border and mode pill accent color.
    pub const fn focus_accent_color(&self) -> Color {
        self.adaptive.accent
    }

    /// Resize mode pill accent color.
    pub const fn resize_accent_color(&self) -> Color {
        self.adaptive.resize_accent
    }

    /// Hue-preserving active-row highlight style (`contrast(bg) >= 1.3`, `contrast(fg) >= 4.5`).
    pub fn active_row_style(&self) -> Style {
        if self.depth == ColorDepth::Mono {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
                .fg(self.adaptive.text_fg)
                .bg(self.adaptive.active_row_bg)
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Calm uniform host-adaptive selection band (`28%` blend, strips noisy syntax modifiers).
    pub fn selection_style(&self) -> Style {
        if self.depth == ColorDepth::Mono {
            Style::reset().add_modifier(Modifier::REVERSED)
        } else {
            Style::reset()
                .fg(self.adaptive.selection_fg)
                .bg(self.adaptive.selection_bg)
        }
    }

    /// Style for a unified 5-state calm [`Attention`] indicator.
    pub fn attention_style(&self, attention: Attention) -> Style {
        let (fg, modifier) = match attention {
            Attention::Blocked => (self.adaptive.attention_blocked, Modifier::BOLD),
            Attention::DoneUnseen => (self.adaptive.attention_done, Modifier::BOLD),
            Attention::Working => (self.adaptive.attention_working, Modifier::empty()),
            Attention::IdleSeen => (self.adaptive.attention_idle, Modifier::empty()),
            Attention::Unknown => (self.adaptive.attention_unknown, Modifier::empty()),
        };
        let mut style = Style::default().fg(fg).add_modifier(modifier);
        if self.depth == ColorDepth::Mono {
            match attention {
                Attention::Blocked => style = style.add_modifier(Modifier::UNDERLINED),
                Attention::Unknown => style = style.add_modifier(Modifier::DIM),
                _ => {}
            }
        }
        style
    }

    /// Background style for the outer window gutter.
    pub fn window_style(&self) -> Style {
        self.surface_pair(self.tokens.text, self.tokens.bg_window)
    }

    /// Background style for the Layer-1 workspace bar.
    pub fn rail_style(&self) -> Style {
        self.surface_pair(self.tokens.text_secondary, self.tokens.bg_rail)
    }

    /// Background style for the Layer-2 page/worktree strip.
    pub fn l2_style(&self) -> Style {
        self.surface_pair(self.tokens.text_secondary, self.tokens.bg_l2)
    }

    /// Background style for the primary canvas surface.
    pub fn canvas_style(&self) -> Style {
        if self.adaptive.native_canvas {
            Style::default()
                .fg(self.adaptive.text_fg)
                .bg(self.adaptive.canvas_bg)
        } else {
            self.surface_pair(self.tokens.text, self.tokens.bg_canvas)
        }
    }

    /// Background style for standard pane surfaces.
    pub fn surface_style(&self) -> Style {
        self.surface_pair(self.tokens.text, self.tokens.bg_surface)
    }

    /// Background style for floating popovers and tooltips.
    pub fn elevated_style(&self) -> Style {
        self.surface_pair(self.tokens.text, self.tokens.bg_elevated)
    }

    /// Hover highlight style.
    pub fn hover_style(&self) -> Style {
        self.surface_pair(self.tokens.text, self.tokens.hover)
    }

    /// Connector glyph (`└`) style linking Layer-1 to Layer-2.
    pub fn connector_style(&self) -> Style {
        let mut s = Style::default().fg(self.resolve_color(self.tokens.hairline_strong));
        if self.depth != ColorDepth::Mono {
            s = s.bg(self.resolve_color(self.tokens.bg_l2));
        } else {
            s = s.add_modifier(Modifier::DIM);
        }
        s
    }

    /// Border style for focused vs unfocused panes.
    pub fn border_style(&self, focused: bool) -> Style {
        let color = if focused {
            self.tokens.focus_ring
        } else {
            self.tokens.hairline_strong
        };
        let mut style = Style::default().fg(self.resolve_color(color));
        if self.depth != ColorDepth::Mono {
            style = style.bg(self.resolve_color(self.tokens.bg_surface));
        }
        if focused {
            style = style.add_modifier(Modifier::BOLD);
        } else if self.depth == ColorDepth::Mono {
            style = style.add_modifier(Modifier::DIM);
        }
        style
    }

    /// Pane header title style matching focused contrast vs dimmed inactive text.
    pub fn pane_title_style(&self, focused: bool) -> Style {
        if focused {
            self.surface_pair(self.tokens.text, self.tokens.bg_surface)
                .add_modifier(Modifier::BOLD)
        } else {
            let mut style =
                self.surface_pair(self.tokens.inactive_header_text(), self.tokens.bg_surface);
            if self.depth == ColorDepth::Mono {
                style = style.add_modifier(Modifier::DIM);
            }
            style
        }
    }

    /// Semantic status indicator style.
    pub fn status_style(&self, status: StatusTone) -> Style {
        let (fg, modifier) = match status {
            StatusTone::Idle => (self.tokens.text_muted, Modifier::empty()),
            StatusTone::Running => (self.tokens.info, Modifier::BOLD),
            StatusTone::WaitingApproval => (self.tokens.warn, Modifier::BOLD),
            StatusTone::Ok => (self.tokens.ok, Modifier::empty()),
            StatusTone::Warn | StatusTone::Reconnecting => (self.tokens.warn, Modifier::empty()),
            StatusTone::Error => (self.tokens.error, Modifier::BOLD),
            StatusTone::Info => (self.tokens.info, Modifier::empty()),
            StatusTone::Disconnected => (self.tokens.text_muted, Modifier::DIM),
        };
        let mut style = Style::default()
            .fg(self.resolve_color(fg))
            .add_modifier(modifier);
        if self.depth == ColorDepth::Mono
            && matches!(status, StatusTone::Error | StatusTone::WaitingApproval)
        {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        style
    }

    /// Styled pill/badge for Layer-1/Layer-2 metadata chips.
    pub fn badge_style(&self, kind: BadgeKind) -> Style {
        let (fg, bg, modifier) = match kind {
            BadgeKind::Attention => (self.tokens.error, self.tokens.badge_bg, Modifier::BOLD),
            BadgeKind::Ssh => (
                self.tokens.info,
                self.tokens.info.over(0.16, self.tokens.bg_rail),
                Modifier::BOLD,
            ),
            BadgeKind::Env => (
                self.tokens.warn,
                self.tokens.warn.over(0.16, self.tokens.bg_rail),
                Modifier::BOLD,
            ),
            BadgeKind::Branch => (
                self.tokens.text_secondary,
                self.tokens.bg_surface,
                Modifier::empty(),
            ),
            BadgeKind::BranchDirty => (self.tokens.warn, self.tokens.bg_surface, Modifier::BOLD),
            BadgeKind::Mode => (
                self.tokens.accent,
                self.tokens.accent.over(0.16, self.tokens.bg_l2),
                Modifier::BOLD,
            ),
            BadgeKind::Cwd => (self.tokens.text_muted, self.tokens.bg_l2, Modifier::empty()),
            BadgeKind::Ok => (self.tokens.ok, self.tokens.ok_bg, Modifier::empty()),
            BadgeKind::Warn => (self.tokens.warn, self.tokens.warn_bg, Modifier::empty()),
            BadgeKind::Error => (self.tokens.error, self.tokens.error_bg, Modifier::BOLD),
            BadgeKind::Info => (
                self.tokens.info,
                self.tokens.info.over(0.16, self.tokens.bg_canvas),
                Modifier::empty(),
            ),
            BadgeKind::Action => (
                self.tokens.text_secondary,
                self.tokens.hover,
                Modifier::empty(),
            ),
        };
        let mut style = self.surface_pair(fg, bg).add_modifier(modifier);
        if self.depth == ColorDepth::Mono && matches!(kind, BadgeKind::Attention | BadgeKind::Mode)
        {
            style = style.add_modifier(Modifier::REVERSED);
        }
        style
    }

    /// Style for Layer-1/Layer-2 tabs across active, hovered, and idle states.
    pub fn tab_style(&self, active: bool, hovered: bool) -> Style {
        if active {
            let mut style = self
                .surface_pair(self.tokens.text, self.tokens.selected)
                .add_modifier(Modifier::BOLD);
            if self.depth == ColorDepth::Mono {
                style = style.add_modifier(Modifier::REVERSED);
            }
            style
        } else if hovered {
            let mut style = self.surface_pair(self.tokens.text, self.tokens.hover);
            if self.depth == ColorDepth::Mono {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            style
        } else {
            self.surface_pair(self.tokens.text_secondary, self.tokens.bg_l2)
        }
    }

    /// Neutral chip style for path, counter, and secondary metadata pills.
    pub fn chip_style(&self) -> Style {
        self.surface_pair(self.tokens.text_secondary, self.tokens.bg_surface)
    }

    /// Muted/secondary hint text style (rescued automatically when host contrast `< 3.0`).
    pub fn dim_style(&self) -> Style {
        let mut style = Style::default().fg(self.adaptive.overlay0);
        if self.depth == ColorDepth::Mono {
            style = style.add_modifier(Modifier::DIM);
        }
        style
    }

    /// Semantic error foreground style.
    pub fn error_style(&self) -> Style {
        let mut style = Style::default()
            .fg(self.resolve_color(self.tokens.error))
            .add_modifier(Modifier::BOLD);
        if self.depth == ColorDepth::Mono {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        style
    }

    /// Semantic success foreground style.
    pub fn ok_style(&self) -> Style {
        Style::default().fg(self.resolve_color(self.tokens.ok))
    }

    /// Semantic warning foreground style.
    pub fn warn_style(&self) -> Style {
        Style::default().fg(self.resolve_color(self.tokens.warn))
    }

    /// Inline rename editor text style.
    pub fn rename_input_style(&self) -> Style {
        let mut style = self
            .surface_pair(self.tokens.text, self.tokens.bg_elevated)
            .add_modifier(Modifier::BOLD);
        if self.depth == ColorDepth::Mono {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        style
    }

    /// Select the appropriate pane border set for focus and Unicode capability.
    pub const fn pane_border_set(focused: bool, unicode: bool) -> border::Set<'static> {
        if !unicode {
            ascii_border_set()
        } else if focused {
            heavy_focus_border_set()
        } else {
            rounded_border_set()
        }
    }

    fn surface_pair(&self, fg: Rgb, bg: Rgb) -> Style {
        let style = Style::default().fg(self.resolve_color(fg));
        if self.depth == ColorDepth::Mono {
            style
        } else {
            style.bg(self.resolve_color(bg))
        }
    }
}

/// Crisp rounded Unicode border set (`╭─╮│╰─╯`) for resting panes and cards.
pub const fn rounded_border_set() -> border::Set<'static> {
    border::ROUNDED
}

/// Crisp heavy Unicode border set (`┏━┓┃┗━┛`) for the focused pane ring.
pub const fn heavy_focus_border_set() -> border::Set<'static> {
    border::THICK
}

/// Plain ASCII fallback border set (`+-+|`) for non-Unicode terminals.
pub const fn ascii_border_set() -> border::Set<'static> {
    border::Set {
        top_left: "+",
        top_right: "+",
        bottom_left: "+",
        bottom_right: "+",
        vertical_left: "|",
        vertical_right: "|",
        horizontal_top: "-",
        horizontal_bottom: "-",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truecolor_and_ansi256_match_design_tokens() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let tokens = DesignTokens::for_mode(mode);
            let tc = TuiTheme::new(mode, ColorDepth::TrueColor);
            let c256 = TuiTheme::new(mode, ColorDepth::Ansi256);
            let mono = TuiTheme::new(mode, ColorDepth::Mono);

            assert_eq!(
                tc.border_style(true).fg,
                Some(Color::Rgb(
                    tokens.focus_ring.0,
                    tokens.focus_ring.1,
                    tokens.focus_ring.2
                ))
            );
            assert_eq!(
                c256.border_style(true).fg,
                Some(Color::Indexed(tokens.focus_ring.to_ansi256()))
            );
            assert_eq!(mono.border_style(true).fg, Some(Color::Reset));
            assert!(
                mono.tab_style(true, false)
                    .add_modifier
                    .contains(Modifier::REVERSED)
            );
            assert!(
                tc.pane_title_style(true)
                    .add_modifier
                    .contains(Modifier::BOLD)
            );
            assert!(
                !tc.pane_title_style(false)
                    .add_modifier
                    .contains(Modifier::BOLD)
            );
        }
    }

    #[test]
    fn toggle_mode_flips_between_dark_and_light_tokens() {
        let mut theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        assert_eq!(theme.mode(), ThemeMode::Dark);
        let dark_canvas = theme.canvas_style().bg;

        assert_eq!(theme.toggle_mode(), ThemeMode::Light);
        assert_eq!(theme.mode(), ThemeMode::Light);
        assert_ne!(theme.canvas_style().bg, dark_canvas);

        assert_eq!(theme.toggle_mode(), ThemeMode::Dark);
        assert_eq!(theme.canvas_style().bg, dark_canvas);
    }

    #[test]
    fn accent_palette_wraps_six_distinct_colors() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let colors: Vec<_> = (0..6).map(|i| theme.accent_color(i)).collect();
        for i in 0..6 {
            for j in (i + 1)..6 {
                assert_ne!(colors[i], colors[j], "accent {i} and {j} must differ");
            }
        }
        assert_eq!(theme.accent_color(0), theme.accent_color(6));
    }

    #[test]
    fn semantic_styles_and_connection_phase_mapping() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        assert_eq!(
            theme.ok_style().fg,
            Some(theme.resolve_color(theme.tokens().ok))
        );
        assert_eq!(
            theme.warn_style().fg,
            Some(theme.resolve_color(theme.tokens().warn))
        );
        assert_eq!(
            theme.error_style().fg,
            Some(theme.resolve_color(theme.tokens().error))
        );
        assert_eq!(
            StatusTone::from_connection_phase(ConnectionPhase::Connected),
            StatusTone::Ok
        );
        assert_eq!(
            StatusTone::from_connection_phase(ConnectionPhase::Reconnecting {
                attempt: 2,
                next_retry_ms: 4_000,
            }),
            StatusTone::Reconnecting
        );
        assert_eq!(
            StatusTone::from_connection_phase(ConnectionPhase::HostKeyPrompt),
            StatusTone::WaitingApproval
        );
        assert_eq!(
            StatusTone::from_connection_phase(ConnectionPhase::Failed),
            StatusTone::Error
        );
        assert_eq!(
            theme.badge_style(BadgeKind::Attention).fg,
            Some(theme.resolve_color(theme.tokens().error))
        );
        assert_eq!(
            theme.chip_style().fg,
            Some(theme.resolve_color(theme.tokens().text_secondary))
        );
        assert_eq!(
            theme.dim_style().fg,
            Some(theme.resolve_color(theme.tokens().text_muted))
        );
    }

    #[test]
    fn border_sets_provide_rounded_heavy_and_ascii_glyphs() {
        assert_eq!(rounded_border_set().top_left, "╭");
        assert_eq!(heavy_focus_border_set().top_left, "┏");
        assert_eq!(ascii_border_set().top_left, "+");
        assert_eq!(TuiTheme::pane_border_set(true, true).top_left, "┏");
        assert_eq!(TuiTheme::pane_border_set(false, true).top_left, "╭");
        assert_eq!(TuiTheme::pane_border_set(true, false).top_left, "+");
    }

    #[test]
    fn from_env_constructs_valid_theme() {
        let theme = TuiTheme::from_env(ThemeMode::Dark);
        assert_eq!(theme.mode(), ThemeMode::Dark);
        assert!(matches!(
            theme.depth(),
            ColorDepth::TrueColor | ColorDepth::Ansi256 | ColorDepth::Mono
        ));
        let ansi = theme.with_depth(ColorDepth::Ansi256);
        assert_eq!(ansi.depth(), ColorDepth::Ansi256);
        assert!(matches!(
            ansi.status_style(StatusTone::Info).fg,
            Some(Color::Indexed(_))
        ));
    }

    #[test]
    fn wcag_host_adaptation_repairs_active_row_muted_fill_and_selection() {
        // Hostile light terminal: bright yellow warn, nearly-invisible ANSI 7 gray,
        // dark blue accent, broken ANSI 8 bright-black colliding with text.
        let mut light_host = HostTerminalPalette {
            fg: Some(Rgb::hex(0x14171a)),
            bg: Some(Rgb::hex(0xfbfcfd)),
            ansi: [None; 16],
        };
        light_host.ansi[3] = Some(Rgb::hex(0xfacc15)); // yellow warning banner
        light_host.ansi[4] = Some(Rgb::hex(0x1d4ed8)); // deep cobalt accent
        light_host.ansi[7] = Some(Rgb::hex(0xe5e7eb)); // invisible gray on light bg (< 3.0)
        light_host.ansi[8] = Some(Rgb::hex(0x1f2328)); // colliding dark gray

        let base = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let adapted = base.adapt_to_host(&light_host, true);

        // Polarity flips to Light and native canvas inherits Color::Reset.
        assert_eq!(adapted.mode(), ThemeMode::Light);
        assert!(adapted.is_native_canvas());
        assert_eq!(adapted.canvas_bg(), Color::Reset);
        assert_eq!(adapted.sidebar_bg(), Color::Reset);
        assert_eq!(adapted.canvas_style().bg, Some(Color::Reset));

        // Active-row tint preserves hue & meets contrast(bg) >= 1.3 and contrast(fg) >= 4.5.
        let row_rgb = adapted.adaptive().active_row_rgb;
        assert!(wcag_contrast_ratio(light_host.bg.unwrap(), row_rgb) >= 1.3);
        assert!(wcag_contrast_ratio(light_host.fg.unwrap(), row_rgb) >= 4.5);

        // Decoupled accent_fg (light on cobalt) vs fill_fg (dark on yellow — never white-on-yellow).
        let accent_fg_rgb = adapted.adaptive().accent_fg_rgb;
        let fill_fg_rgb = adapted.adaptive().fill_fg_rgb;
        assert!(wcag_contrast_ratio(accent_fg_rgb, Rgb::hex(0x1d4ed8)) >= 4.5);
        assert!(wcag_contrast_ratio(fill_fg_rgb, adapted.tokens().warn) >= 4.5);
        assert_ne!(accent_fg_rgb, fill_fg_rgb);
        // Explicit yellow fill also yields dark foreground.
        assert_eq!(
            adapted.fill_foreground_for(Rgb::hex(0xfacc15)),
            Color::Rgb(0, 0, 0)
        );

        // Invisible muted ANSI 7 (< 3.0 contrast on light bg) is rescued to Color::Reset.
        assert_eq!(adapted.overlay0_color(), Color::Reset);
        assert_eq!(adapted.dim_style().fg, Some(Color::Reset));

        // 28%-blend selection highlight maximizes WCAG contrast on both Light and Dark.
        let sel_bg = adapted.adaptive().selection_bg_rgb;
        let sel_fg = adapted.adaptive().selection_fg_rgb;
        assert_eq!(sel_bg, blend_rgb(light_host.bg.unwrap(), BLACK, 28));
        assert!(wcag_contrast_ratio(sel_fg, sel_bg) >= 7.0);

        let dark_host = HostTerminalPalette {
            fg: Some(Rgb::hex(0xe6e8ec)),
            bg: Some(Rgb::hex(0x16181d)),
            ansi: [None; 16],
        };
        let dark_adapted = base.adapt_to_host(&dark_host, false);
        let dark_sel_bg = dark_adapted.adaptive().selection_bg_rgb;
        let dark_sel_fg = dark_adapted.adaptive().selection_fg_rgb;
        assert_eq!(dark_sel_bg, blend_rgb(dark_host.bg.unwrap(), WHITE, 28));
        assert!(wcag_contrast_ratio(dark_sel_fg, dark_sel_bg) >= 4.5);
    }

    #[test]
    fn active_row_tint_relaxes_to_3_0_only_when_4_5_impossible() {
        // Low-contrast host pair (contrast ~4.65): 4.5 with >=1.3 bg band is impossible,
        // so sweep cleanly falls back to >= 3.0.
        let bg = Rgb::hex(0xfdf6e3);
        let fg = Rgb::hex(0x657b83);
        let tint = synthesize_active_row_tint(bg, fg, None);
        assert!(wcag_contrast_ratio(bg, tint) >= 1.3);
        assert!(wcag_contrast_ratio(fg, tint) >= 3.0);
    }

    #[test]
    fn attention_taxonomy_priorities_glyphs_and_status_mapping() {
        assert_eq!(
            [
                Attention::Blocked.priority(),
                Attention::DoneUnseen.priority(),
                Attention::Working.priority(),
                Attention::IdleSeen.priority(),
                Attention::Unknown.priority(),
            ],
            [4, 3, 2, 1, 0]
        );
        assert_eq!(
            Attention::IdleSeen.escalate(Attention::DoneUnseen),
            Attention::DoneUnseen
        );
        assert_eq!(
            Attention::DoneUnseen.escalate(Attention::Blocked),
            Attention::Blocked
        );

        for (status, seen, expected) in [
            (AgentStatus::WaitingApproval, true, Attention::Blocked),
            (AgentStatus::Red, false, Attention::Blocked),
            (AgentStatus::Idle, false, Attention::DoneUnseen),
            (AgentStatus::Idle, true, Attention::IdleSeen),
            (AgentStatus::Running, false, Attention::Working),
            (AgentStatus::Disconnected, true, Attention::Unknown),
        ] {
            assert_eq!(Attention::from_agent_status(status, seen), expected);
        }

        for (att, dot, sym) in [
            (Attention::Blocked, "●", "×"),
            (Attention::DoneUnseen, "●", "✓"),
            (Attention::Working, "●", "◐"),
            (Attention::IdleSeen, "○", "○"),
            (Attention::Unknown, "·", "·"),
        ] {
            assert_eq!(badge_glyph(att, AttentionGlyphSet::Dots), dot);
            assert_eq!(badge_glyph(att, AttentionGlyphSet::Symbols), sym);
        }

        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        assert_ne!(
            theme.attention_style(Attention::DoneUnseen).fg,
            theme.attention_style(Attention::IdleSeen).fg
        );
        assert!(
            theme
                .attention_style(Attention::Blocked)
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }
}
