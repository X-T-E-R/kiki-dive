//! Pure host terminal color & appearance probing protocol parser and state machine.
//!
//! Implements OSC 10/11/4 color queries, CSI `?996n` / `?2031h` / `?997` dark/light
//! appearance probing, BT.601 integer luma polarity inference, and the 750 ms
//! anti-flicker polarity sync hold (`AppearanceSyncHold`) without a live TTY.

use std::time::{Duration, Instant};

use crate::synergy::tokens::{Rgb, ThemeMode};

/// Maximum bytes buffered for a single OSC or CSI response sequence.
pub const MAX_PROBE_SEQUENCE_BYTES: usize = 256;

/// Anti-flicker hold duration waiting for a matching `OSC 11` background color
/// after an OS dark/light `CSI ?997` signal arrives.
pub const APPEARANCE_SYNC_HOLD: Duration = Duration::from_millis(750);

/// `OSC 10;?` query for the host terminal foreground color (ST terminated).
pub const OSC_QUERY_FG: &[u8] = b"\x1b]10;?\x1b\\";
/// `OSC 11;?` query for the host terminal background color (ST terminated).
pub const OSC_QUERY_BG: &[u8] = b"\x1b]11;?\x1b\\";
/// `CSI ?996n` query for the current host terminal Dark/Light appearance.
pub const CSI_QUERY_APPEARANCE: &[u8] = b"\x1b[?996n";
/// `CSI ?2031h` enables unsolicited `CSI ?997` Dark/Light change notifications.
pub const CSI_SUBSCRIBE_APPEARANCE: &[u8] = b"\x1b[?2031h";
/// `CSI ?2031l` disables unsolicited `CSI ?997` Dark/Light change notifications.
pub const CSI_UNSUBSCRIBE_APPEARANCE: &[u8] = b"\x1b[?2031l";

/// Build an `OSC 4;<idx>;?` query for a single indexed palette color.
pub fn query_palette_index(idx: u8) -> Vec<u8> {
    format!("\x1b]4;{idx};?\x1b\\").into_bytes()
}

/// Build the initial host terminal probe burst (`CSI ?996n`, `OSC 10;?`,
/// `OSC 11;?`, and optionally `OSC 4;0..=15;?`).
pub fn build_initial_probe(include_ansi16: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(if include_ansi16 { 256 } else { 32 });
    out.extend_from_slice(CSI_QUERY_APPEARANCE);
    out.extend_from_slice(OSC_QUERY_FG);
    out.extend_from_slice(OSC_QUERY_BG);
    if include_ansi16 {
        for idx in 0u8..16 {
            out.extend_from_slice(&query_palette_index(idx));
        }
    }
    out
}

/// Probed host terminal colors (`OSC 10`, `OSC 11`, and ANSI 0..15 via `OSC 4`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostTerminalPalette {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub ansi: [Option<Rgb>; 16],
}

impl HostTerminalPalette {
    pub fn apply_response(&mut self, response: ProbeResponse) {
        match response {
            ProbeResponse::Foreground(rgb) => self.fg = Some(rgb),
            ProbeResponse::Background(rgb) => self.bg = Some(rgb),
            ProbeResponse::PaletteColor { index, color } => {
                if let Some(slot) = self.ansi.get_mut(usize::from(index)) {
                    *slot = Some(color);
                }
            }
            ProbeResponse::Appearance(_) => {}
        }
    }

    pub fn inferred_mode(&self) -> Option<ThemeMode> {
        self.bg.map(infer_polarity_bt601)
    }
}

/// Decoded terminal response emitted by [`TerminalProbeParser`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResponse {
    Foreground(Rgb),
    Background(Rgb),
    PaletteColor { index: u8, color: Rgb },
    Appearance(ThemeMode),
}

/// Infer Dark/Light polarity via BT.601 integer luma:
/// `299*R + 587*G + 114*B >= 128_000 => Light`, else `Dark`.
pub const fn infer_polarity_bt601(rgb: Rgb) -> ThemeMode {
    let luma = 299u32 * (rgb.0 as u32) + 587u32 * (rgb.1 as u32) + 114u32 * (rgb.2 as u32);
    if luma >= 128_000 {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    }
}

/// Parse `rgb:r/g/b` (1–4 hex digits per channel, scaled `(v*255 + max/2) / max`)
/// or `#rgb` / `#rrggbb` / `#rrrrggggbbbb` into 8-bit [`Rgb`].
pub fn parse_osc_color(spec: &str) -> Option<Rgb> {
    let trimmed = spec.trim();
    if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("rgb:") {
        let mut parts = trimmed[4..].split('/');
        let (r, g, b) = (
            scale_hex_channel(parts.next()?)?,
            scale_hex_channel(parts.next()?)?,
            scale_hex_channel(parts.next()?)?,
        );
        return parts.next().is_none().then_some(Rgb(r, g, b));
    }
    let hex = trimmed.strip_prefix('#')?;
    if !hex.is_ascii() || !matches!(hex.len(), 3 | 6 | 12) {
        return None;
    }
    let cw = hex.len() / 3;
    Some(Rgb(
        scale_hex_channel(&hex[..cw])?,
        scale_hex_channel(&hex[cw..2 * cw])?,
        scale_hex_channel(&hex[2 * cw..])?,
    ))
}

fn scale_hex_channel(hex: &str) -> Option<u8> {
    if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    let max = (1u32 << (4 * hex.len())) - 1;
    Some(((val * 255 + max / 2) / max) as u8)
}

#[derive(Clone, Debug, Default)]
enum ParserState {
    #[default]
    Ground,
    Esc,
    Osc(Vec<u8>),
    OscEsc(Vec<u8>),
    Csi(Vec<u8>),
}

/// Strict bounded incremental parser for `OSC 10/11/4` (ST or BEL) and `CSI ?997`.
#[derive(Clone, Debug, Default)]
pub struct TerminalProbeParser {
    state: ParserState,
}

impl TerminalProbeParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.state = ParserState::Ground;
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<ProbeResponse> {
        let mut out = Vec::new();
        for &byte in bytes {
            self.step(byte, &mut out);
        }
        out
    }

    fn step(&mut self, byte: u8, out: &mut Vec<ProbeResponse>) {
        self.state = match std::mem::take(&mut self.state) {
            ParserState::Ground => {
                if byte == 0x1b {
                    ParserState::Esc
                } else {
                    ParserState::Ground
                }
            }
            ParserState::Esc => match byte {
                b']' => ParserState::Osc(Vec::new()),
                b'[' => ParserState::Csi(Vec::new()),
                0x1b => ParserState::Esc,
                _ => ParserState::Ground,
            },
            ParserState::Osc(mut buf) => match byte {
                0x07 => {
                    parse_osc_payload(&buf, out);
                    ParserState::Ground
                }
                0x1b => ParserState::OscEsc(buf),
                0x00..=0x1f => ParserState::Ground,
                _ if buf.len() < MAX_PROBE_SEQUENCE_BYTES => {
                    buf.push(byte);
                    ParserState::Osc(buf)
                }
                _ => ParserState::Ground,
            },
            ParserState::OscEsc(buf) => match byte {
                b'\\' => {
                    parse_osc_payload(&buf, out);
                    ParserState::Ground
                }
                b']' => ParserState::Osc(Vec::new()),
                b'[' => ParserState::Csi(Vec::new()),
                0x1b => ParserState::Esc,
                _ => ParserState::Ground,
            },
            ParserState::Csi(mut buf) => match byte {
                0x40..=0x7e => {
                    if buf.len() < MAX_PROBE_SEQUENCE_BYTES {
                        buf.push(byte);
                        if let Some(resp) = parse_csi_payload(&buf) {
                            out.push(resp);
                        }
                    }
                    ParserState::Ground
                }
                0x20..=0x3f if buf.len() < MAX_PROBE_SEQUENCE_BYTES => {
                    buf.push(byte);
                    ParserState::Csi(buf)
                }
                0x1b => ParserState::Esc,
                _ => ParserState::Ground,
            },
        };
    }
}

/// One-shot convenience parser over a complete probe response buffer.
pub fn parse_probe_responses(bytes: &[u8]) -> Vec<ProbeResponse> {
    TerminalProbeParser::new().feed(bytes)
}

fn parse_osc_payload(payload: &[u8], out: &mut Vec<ProbeResponse>) {
    let Ok(text) = std::str::from_utf8(payload) else {
        return;
    };
    let Some((code, rest)) = text.split_once(';') else {
        return;
    };
    match code {
        "10" => {
            if let Some(rgb) = parse_osc_color(rest) {
                out.push(ProbeResponse::Foreground(rgb));
            }
        }
        "11" => {
            if let Some(rgb) = parse_osc_color(rest) {
                out.push(ProbeResponse::Background(rgb));
            }
        }
        "4" => {
            let mut parts = rest.split(';');
            while let (Some(idx_s), Some(col_s)) = (parts.next(), parts.next()) {
                if let (Ok(index), Some(color)) = (idx_s.parse::<u8>(), parse_osc_color(col_s)) {
                    out.push(ProbeResponse::PaletteColor { index, color });
                }
            }
        }
        _ => {}
    }
}

fn parse_csi_payload(payload: &[u8]) -> Option<ProbeResponse> {
    match payload {
        b"?997;1n" => Some(ProbeResponse::Appearance(ThemeMode::Dark)),
        b"?997;2n" => Some(ProbeResponse::Appearance(ThemeMode::Light)),
        _ => None,
    }
}

/// 750 ms anti-flicker polarity transition hold (`CSI ?997` -> matching `OSC 11`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppearanceSyncHold {
    committed: ThemeMode,
    pending: Option<(ThemeMode, Instant)>,
}

impl AppearanceSyncHold {
    pub const fn new(initial: ThemeMode) -> Self {
        Self {
            committed: initial,
            pending: None,
        }
    }

    pub const fn committed_mode(&self) -> ThemeMode {
        self.committed
    }

    pub const fn pending_mode(&self) -> Option<ThemeMode> {
        match self.pending {
            Some((mode, _)) => Some(mode),
            None => None,
        }
    }

    pub const fn is_holding(&self) -> bool {
        self.pending.is_some()
    }

    pub const fn deadline(&self) -> Option<Instant> {
        match self.pending {
            Some((_, deadline)) => Some(deadline),
            None => None,
        }
    }

    /// Record `CSI ?997`: commits immediately if `current_bg` already matches `reported`,
    /// else holds up to [`APPEARANCE_SYNC_HOLD`] (750 ms) awaiting a matching `OSC 11`.
    pub fn on_appearance_signal(
        &mut self,
        reported: ThemeMode,
        current_bg: Option<Rgb>,
        now: Instant,
    ) -> Option<ThemeMode> {
        if reported == self.committed {
            self.pending = None;
            return None;
        }
        if current_bg.map(infer_polarity_bt601) == Some(reported) {
            self.committed = reported;
            self.pending = None;
            return Some(reported);
        }
        self.pending = Some((reported, now + APPEARANCE_SYNC_HOLD));
        None
    }

    /// Record `OSC 11` background RGB; releases a held flip as soon as polarity matches.
    pub fn on_background_rgb(&mut self, bg: Rgb, now: Instant) -> Option<ThemeMode> {
        let inferred = infer_polarity_bt601(bg);
        if let Some((pending_mode, deadline)) = self.pending {
            if inferred == pending_mode || now >= deadline {
                self.committed = pending_mode;
                self.pending = None;
                return Some(pending_mode);
            }
            return None;
        }
        if inferred != self.committed {
            self.committed = inferred;
            return Some(inferred);
        }
        None
    }

    /// Release any held transition whose 750 ms deadline has elapsed.
    pub fn poll(&mut self, now: Instant) -> Option<ThemeMode> {
        let (pending_mode, deadline) = self.pending?;
        if now >= deadline {
            self.committed = pending_mode;
            self.pending = None;
            Some(pending_mode)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_emitters_and_color_parser_match_protocol() {
        assert_eq!(OSC_QUERY_FG, b"\x1b]10;?\x1b\\");
        assert_eq!(OSC_QUERY_BG, b"\x1b]11;?\x1b\\");
        assert_eq!(query_palette_index(4), b"\x1b]4;4;?\x1b\\");
        assert_eq!(CSI_QUERY_APPEARANCE, b"\x1b[?996n");
        assert_eq!(CSI_SUBSCRIBE_APPEARANCE, b"\x1b[?2031h");
        assert_eq!(CSI_UNSUBSCRIBE_APPEARANCE, b"\x1b[?2031l");
        let burst = build_initial_probe(true);
        assert!(burst.starts_with(CSI_QUERY_APPEARANCE) && burst.ends_with(b"\x1b]4;15;?\x1b\\"));

        for (spec, expected) in [
            ("rgb:f/0/8", Some(Rgb(255, 0, 136))),
            ("rgb:1d/1e/21", Some(Rgb(0x1d, 0x1e, 0x21))),
            ("rgb:fff/800/000", Some(Rgb(255, 128, 0))),
            ("rgb:ffff/8080/0000", Some(Rgb(255, 128, 0))),
            ("#f08", Some(Rgb(255, 0, 136))),
            ("#1d1e21", Some(Rgb(0x1d, 0x1e, 0x21))),
            ("#ffff80800000", Some(Rgb(255, 128, 0))),
            ("rgb:12345/0/0", None),
            ("rgb:ff/ff", None),
            ("rgb:ff/ff/ff/ff", None),
            ("#1234", None),
            ("#zzzzzz", None),
        ] {
            assert_eq!(parse_osc_color(spec), expected, "spec={spec}");
        }
    }

    #[test]
    fn incremental_parser_handles_st_bel_csi_chunks_and_oversized_noise() {
        let mut parser = TerminalProbeParser::new();
        let stream = concat!(
            "noise\x1b]10;rgb:e6e6/e8e8/ecec\x07\x1b]11;rgb:1d1d/1e1e/2121\x1b\\",
            "\x1b]4;8;#555555\x07\x1b]4;4;rgb:6a/a7/f4;7;#cccccc\x1b\\",
            "\x1b[?997;1n\x1b[?997;2n",
        );
        let responses: Vec<_> = stream
            .as_bytes()
            .chunks(3)
            .flat_map(|c| parser.feed(c))
            .collect();
        assert_eq!(responses.len(), 7);
        assert_eq!(responses[5], ProbeResponse::Appearance(ThemeMode::Dark));
        assert_eq!(responses[6], ProbeResponse::Appearance(ThemeMode::Light));

        let mut palette = HostTerminalPalette::default();
        for resp in responses {
            palette.apply_response(resp);
        }
        assert_eq!(palette.fg, Some(Rgb(0xe6, 0xe8, 0xec)));
        assert_eq!(palette.bg, Some(Rgb(0x1d, 0x1e, 0x21)));
        assert_eq!(palette.ansi[4], Some(Rgb(0x6a, 0xa7, 0xf4)));
        assert_eq!(palette.ansi[8], Some(Rgb(0x55, 0x55, 0x55)));
        assert_eq!(palette.inferred_mode(), Some(ThemeMode::Dark));

        let mut oversized = b"\x1b]11;".to_vec();
        oversized.extend(std::iter::repeat_n(b'a', MAX_PROBE_SEQUENCE_BYTES + 64));
        oversized.extend_from_slice(b"\x1b[?997;2n");
        assert_eq!(
            parse_probe_responses(&oversized),
            vec![ProbeResponse::Appearance(ThemeMode::Light)]
        );
    }

    #[test]
    fn bt601_polarity_and_750ms_sync_hold_are_exact() {
        assert_eq!(infer_polarity_bt601(Rgb(127, 127, 127)), ThemeMode::Dark);
        assert_eq!(infer_polarity_bt601(Rgb(128, 128, 128)), ThemeMode::Light);
        assert_eq!(infer_polarity_bt601(Rgb(0, 218, 0)), ThemeMode::Dark);
        assert_eq!(infer_polarity_bt601(Rgb(0, 219, 0)), ThemeMode::Light);

        let t0 = Instant::now();
        let mut hold = AppearanceSyncHold::new(ThemeMode::Light);
        let (light_bg, dark_bg) = (Rgb(250, 250, 250), Rgb(24, 26, 30));

        assert_eq!(
            hold.on_appearance_signal(ThemeMode::Dark, Some(light_bg), t0),
            None
        );
        assert!(hold.is_holding() && hold.committed_mode() == ThemeMode::Light);
        assert_eq!(
            hold.on_background_rgb(light_bg, t0 + Duration::from_millis(200)),
            None
        );
        assert_eq!(
            hold.on_background_rgb(dark_bg, t0 + Duration::from_millis(250)),
            Some(ThemeMode::Dark)
        );
        assert!(!hold.is_holding() && hold.committed_mode() == ThemeMode::Dark);

        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            hold.on_appearance_signal(ThemeMode::Light, Some(dark_bg), t1),
            None
        );
        assert_eq!(hold.poll(t1 + Duration::from_millis(749)), None);
        assert_eq!(hold.poll(t1 + APPEARANCE_SYNC_HOLD), Some(ThemeMode::Light));
        assert!(!hold.is_holding() && hold.committed_mode() == ThemeMode::Light);
    }
}
