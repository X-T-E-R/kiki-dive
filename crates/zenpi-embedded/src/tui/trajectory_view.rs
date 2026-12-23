//! Theme-driven line & section formatters for [`crate::tui::trajectory`].
//!
//! Pure formatting & Ratatui `Line` builders with zero hardcoded ANSI palette
//! colors (100% [`TuiTheme`] + [`crate::tui::cells`]).

use std::fmt::Write as _;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::synergy::agent_graph::AgentStatus;
use crate::synergy::tokens::AccentToken;
use crate::trajectory::{
    CacheSeverity, RecordKind, RecordStatus, Trajectory, TrajectoryRecord, format_duration_ms,
    format_offset_ms, format_tokens,
};
use crate::tui::cells::{ScrollbarMetrics, render_slim_scrollbar, truncate_end};
use crate::tui::theme::{
    Attention, AttentionGlyphSet, BadgeKind, StatusTone, TuiTheme, badge_glyph,
};
use crate::tui::trajectory::{AgentSource, render_timeline_bar};

pub(crate) const fn pick(selected: bool, active: Style, normal: Style) -> Style {
    if selected { active } else { normal }
}

const fn status_label(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Running => "running",
        AgentStatus::WaitingApproval => "approval",
        AgentStatus::Idle => "idle",
        AgentStatus::Green => "done",
        AgentStatus::Red => "failed",
        AgentStatus::Disconnected => "offline",
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_row_line(
    source: &AgentSource,
    load_error: Option<&str>,
    bounds: (Option<u64>, Option<u64>),
    active: bool,
    sel: bool,
    width: usize,
    bar_w: usize,
    origin: u64,
    horizon: u64,
    theme: &TuiTheme,
) -> Line<'static> {
    let base = pick(sel, theme.active_row_style(), theme.elevated_style());
    let name = truncate_end(&format!("{}{}", source.tree, source.name), 16);
    let pad = " ".repeat(16usize.saturating_sub(name.width()));
    let att = Attention::from_agent_status(source.status, false);
    let st_st = pick(sel, base, theme.attention_style(att));
    let glyph = badge_glyph(att, AttentionGlyphSet::Symbols);
    let pfx = if sel { "> " } else { "  " };
    let mut spans = vec![
        Span::styled(format!("{pfx}{name}{pad} "), base),
        Span::styled(
            format!("{glyph} {:<8} ", status_label(source.status)),
            st_st,
        ),
    ];
    let (start, stop) = bounds;
    match (&source.trajectory, load_error) {
        (Some(traj), _) => {
            let s = &traj.stats;
            let cache = s
                .cache_hit_ratio()
                .map_or_else(|| "n/a".into(), |r| format!("{:.0}%", r * 100.0));
            let (kv, kv_st) = match (s.requests, s.kv_issues()) {
                (0, _) => ("-".to_owned(), theme.dim_style()),
                (_, 0) => ("✓".to_owned(), theme.ok_style()),
                (_, n) if s.misses > 0 => (format!("✗{n}"), theme.error_style()),
                (_, n) => (format!("⚠{n}"), theme.warn_style()),
            };
            let dur = start.zip(stop).map_or_else(
                || "-".into(),
                |(x, y)| format_duration_ms(y.saturating_sub(x)),
            );
            let toks = format_tokens(s.total_tokens());
            let bar = render_timeline_bar(start, stop, active, origin, horizon, bar_w);
            spans.push(Span::styled(
                format!(
                    "{:>5} {:>5} {:>8} {:>6} ",
                    traj.turns.len(),
                    s.requests,
                    toks,
                    cache
                ),
                base,
            ));
            spans.push(Span::styled(format!("{kv:>5}"), pick(sel, base, kv_st)));
            spans.push(Span::styled(format!(" {dur:>9}  "), base));
            spans.push(Span::styled(bar, st_st.add_modifier(Modifier::BOLD)));
        }
        (None, Some(err)) => {
            let txt = truncate_end(&format!("unavailable: {err}"), width.saturating_sub(28));
            spans.push(Span::styled(txt, pick(sel, base, theme.error_style())));
        }
        (None, None) if source.session.is_none() => {
            spans.push(Span::styled(
                "no worker journal · coordination node",
                pick(sel, base, theme.dim_style()),
            ));
        }
        (None, None) => {
            let bar = render_timeline_bar(start, stop, active, origin, horizon, bar_w);
            let txt = format!(
                "{:>5} {:>5} {:>8} {:>6} {:>5} {:>9}  {bar}",
                "-", "-", "-", "-", "-", "lazy"
            );
            spans.push(Span::styled(txt, pick(sel, base, theme.dim_style())));
        }
    }
    Line::from(spans).style(base)
}

pub(crate) fn record_line(
    r: &TrajectoryRecord,
    origin: u64,
    width: usize,
    matched: bool,
    sel: bool,
    theme: &TuiTheme,
) -> Line<'static> {
    let base = pick(sel, theme.active_row_style(), theme.elevated_style());
    let off = format_offset_ms(r.timestamp_ms, origin);
    let prefix = format!("  #{:<4} +{off} {:<9} ", r.index, r.kind.label());
    let metrics = match r.usage {
        Some(u) => {
            let (i, o) = (
                format_tokens(u.input_tokens),
                format_tokens(u.output_tokens),
            );
            let mut t = if width >= 90 {
                format!("{i} in · {o} out")
            } else {
                format!("{i}/{o}")
            };
            if let Some(ratio) = r.cache_ratio() {
                let _ = write!(t, " ⚡{:.0}%", ratio * 100.0);
            }
            t
        }
        None if r.kind.is_request() => "no usage".into(),
        None => format!("~{}", format_tokens(r.estimated_tokens())),
    };
    let mark = r.cache.as_ref().and_then(|v| match v.severity {
        CacheSeverity::Ok => None,
        CacheSeverity::Info => Some(("ℹ", theme.status_style(StatusTone::Info))),
        CacheSeverity::Warn => Some(("⚠", theme.warn_style())),
        CacheSeverity::Miss => Some(("✗", theme.error_style())),
    });
    let status = match r.status {
        RecordStatus::Error => Some(("✗ ", theme.error_style())),
        RecordStatus::InProgress => Some(("… ", theme.warn_style())),
        RecordStatus::Success => None,
    };
    let fixed = prefix.width() + usize::from(status.is_some()) * 2 + 2 + metrics.width() + 2;
    let sum_w = width.saturating_sub(fixed);
    let summary = truncate_end(&r.summary, sum_w);
    let pad = " ".repeat(sum_w.saturating_sub(summary.width()) + 2);
    let (num, kind_lbl) = prefix.split_at(prefix.find(r.kind.label()).unwrap_or(0));
    let sum_st = if matched {
        theme.badge_style(BadgeKind::Warn)
    } else if sel {
        base
    } else if r.status == RecordStatus::Error {
        theme.error_style()
    } else {
        base
    };
    let mut spans = vec![
        Span::styled(num.to_owned(), pick(sel, base, theme.dim_style())),
        Span::styled(
            kind_lbl.to_owned(),
            pick(sel, base, kind_style(r.kind, theme)),
        ),
    ];
    if let Some((sym, st)) = status {
        spans.push(Span::styled(sym, pick(sel, base, st)));
    }
    spans.push(Span::styled(summary, sum_st));
    spans.push(Span::styled(pad, base));
    spans.push(Span::styled(metrics, pick(sel, base, theme.dim_style())));
    match mark {
        Some((sym, st)) => spans.push(Span::styled(
            format!(" {sym}"),
            pick(sel, base, st.add_modifier(Modifier::BOLD)),
        )),
        None => spans.push(Span::styled("  ", base)),
    }
    Line::from(spans).style(base)
}

fn kind_style(kind: RecordKind, theme: &TuiTheme) -> Style {
    let fg = match kind {
        RecordKind::User | RecordKind::Steer => theme.accent_token_color(AccentToken::Teal),
        RecordKind::Assistant => theme.resolve_color(theme.tokens().ok),
        RecordKind::ToolCall => theme.accent_token_color(AccentToken::Orchid),
        RecordKind::ToolResult => theme.accent_token_color(AccentToken::Amber),
        RecordKind::System => theme.resolve_color(theme.tokens().info),
    };
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

pub(crate) fn inspector_line_style(text: &str, theme: &TuiTheme) -> Style {
    if text.starts_with("──") {
        Style::default()
            .fg(theme.focus_accent_color())
            .add_modifier(Modifier::BOLD)
    } else if text.starts_with("Verdict: warning") {
        theme.warn_style()
    } else if text.starts_with("Verdict: miss") || text.starts_with("Error") {
        theme.error_style()
    } else if text.starts_with("Hint:") {
        theme.dim_style()
    } else {
        theme.elevated_style()
    }
}

pub(crate) fn help_lines(theme: &TuiTheme) -> Vec<Line<'static>> {
    const ROWS: &[(&str, &str)] = &[
        ("Navigation", ""),
        ("  1/a · 2 · 3/Enter", "Agents · Records · Inspector"),
        ("  Esc · q/Ctrl-C", "Up one level / Close viewer"),
        ("  ↑↓ j k · PgUp/Dn · g/G", "Move cursor / scroll"),
        ("Records & Search", ""),
        (
            "  Space · / · n/N · c",
            "Fold turn · Search · Next/Prev · Next KV issue",
        ),
        ("Inspector & Agents", ""),
        (
            "  Tab/S-Tab · ←→ · y",
            "Content/Metrics/Raw · Prev/Next record · Copy",
        ),
        ("  R", "Reload worker journal (<= 4 MiB)"),
        ("KV Marks", ""),
        (
            "  ⚡n% · ⚠ · ✗ · ℹ",
            "Cache hit % · Prefix break · Miss · Compaction",
        ),
        ("", "press any key to return"),
    ];
    let kst = Style::default().fg(theme.focus_accent_color());
    let hst = Style::default()
        .fg(theme.adaptive().text_fg)
        .add_modifier(Modifier::BOLD);
    ROWS.iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::styled(*k, hst)
            } else {
                Line::from(vec![
                    Span::styled(format!("{k:<26}"), kst),
                    Span::styled(*d, theme.elevated_style()),
                ])
            }
        })
        .collect()
}

pub(crate) fn stats_line(t: &Trajectory, width: usize) -> String {
    let s = &t.stats;
    let kv = match (s.requests, s.kv_issues()) {
        (0, _) => "KV n/a".to_owned(),
        (_, 0) => "KV ✓".to_owned(),
        (_, n) => format!("KV {n} issue(s)"),
    };
    let ttft = s.avg_ttft_ms.map_or_else(|| "-".into(), format_duration_ms);
    let (inp, out) = (
        format_tokens(s.input_tokens),
        format_tokens(s.output_tokens),
    );
    if width < 110 {
        let c = s
            .cache_hit_ratio()
            .map_or_else(|| "n/a".into(), |r| format!("{:.0}%", r * 100.0));
        return format!(
            "Σ {} req · {inp}/{out} · cache {c} · TTFT {ttft} · {kv}",
            s.requests
        );
    }
    let (cr, cw, reas) = (
        format_tokens(s.cache_read_tokens),
        format_tokens(s.cache_write_tokens),
        format_tokens(s.reasoning_tokens),
    );
    let c = s.cache_hit_ratio().map_or_else(
        || "cache n/a".into(),
        |r| format!("cache read {cr} write {cw} ({:.0}% of input)", r * 100.0),
    );
    format!(
        "Σ {} req · in {inp} · out {out} · reasoning {reas} · {c} · avg TTFT {ttft} · {kv}",
        s.requests
    )
}

pub(crate) fn content_section(r: &TrajectoryRecord) -> String {
    let mut text = format!("Type: {} · #{} · turn {}", r.kind.label(), r.index, r.turn);
    if let Some(tool) = &r.tool_name {
        let _ = write!(text, " · tool {tool}");
    }
    if let Some(model) = &r.model {
        let _ = write!(text, " · model {model}");
    }
    text.push_str(match r.status {
        RecordStatus::Success => " · ok",
        RecordStatus::Error => " · error",
        RecordStatus::InProgress => " · in progress",
    });
    if let Some(err) = &r.error {
        let _ = write!(text, "\nError: {err}");
    }
    if let Some(calls) = r
        .metadata
        .as_ref()
        .and_then(|m| m.get("tool_calls"))
        .and_then(|v| v.as_array())
    {
        text.push_str("\n\n── Tool calls ──");
        for c in calls {
            let _ = write!(
                text,
                "\n{} {}",
                c["name"].as_str().unwrap_or("tool"),
                c["arguments"]
            );
        }
    }
    let body = serde_json::from_str::<serde_json::Value>(&r.detail)
        .ok()
        .filter(|v| v.is_object() || v.is_array())
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| r.detail.clone());
    if !body.trim().is_empty() {
        let _ = write!(text, "\n\n── Content ──\n{body}");
    }
    text
}

pub(crate) fn metrics_section(r: &TrajectoryRecord, origin: u64) -> String {
    let ts = crate::b3::unix_ms_to_rfc3339(r.timestamp_ms);
    let off = format_offset_ms(r.timestamp_ms, origin);
    let mut out = format!("Recorded: {ts} (+{off})\n");
    match r.usage {
        Some(u) => {
            let _ = writeln!(
                out,
                "Tokens:   input {}  output {}  reasoning {}  total {}",
                u.input_tokens, u.output_tokens, u.reasoning_tokens, u.total_tokens
            );
            let ratio = r.cache_ratio().map_or_else(
                || "not reported".into(),
                |x| format!("{:.1}% hit", x * 100.0),
            );
            let uncached = u.input_tokens.saturating_sub(u.cache_read_tokens);
            let _ = writeln!(
                out,
                "Cache:    read {}  write {}  uncached {uncached}  ({ratio})",
                u.cache_read_tokens, u.cache_write_tokens
            );
        }
        None if r.kind.is_request() => out.push_str("Tokens:   provider reported no usage\n"),
        None => {
            let _ = writeln!(
                out,
                "Tokens:   ~{} (estimated from content)",
                r.estimated_tokens()
            );
        }
    }
    if let Some(req) = &r.request {
        let ttft = req.ttft_ms().map_or_else(|| "-".into(), format_duration_ms);
        let rate = r
            .usage
            .and_then(|u| req.throughput(u.output_tokens))
            .map_or_else(|| "-".into(), |x| format!("{x:.0} tok/s"));
        let dur = format_duration_ms(req.duration_ms());
        let shared = match (req.shared_turns, req.previous_context_turns) {
            (Some(s), Some(p)) => format!("{s} of previous {p} turns shared"),
            _ => "no previous request in this process".into(),
        };
        let _ = write!(
            out,
            "Timing:   TTFT {ttft}  total {dur}  decode {rate}\n\n── Prompt prefix ──\nInstructions digest  {}\nTools digest         {}\nContext turns        {} ({shared})\n",
            req.instructions_digest, req.tools_digest, req.context_turns
        );
    } else if r.kind.is_request() {
        out.push_str("Timing:   not recorded (journal predates request metadata)\n");
    }
    if let Some(v) = &r.cache {
        let label = match v.severity {
            CacheSeverity::Ok => "ok",
            CacheSeverity::Info => "info",
            CacheSeverity::Warn => "warning",
            CacheSeverity::Miss => "miss",
        };
        let _ = write!(out, "\n── KV cache ──\nVerdict: {label} — {}\n", v.message);
        if let Some(hint) = v.hint {
            let _ = writeln!(out, "Hint:    {hint}");
        }
    }
    if let Some(err) = &r.error {
        let _ = write!(out, "\nError:   {err}\n");
    }
    out.trim_end().to_owned()
}

pub(crate) fn draw_scrollbar(
    gutter: u16,
    track: Rect,
    visible: usize,
    total: usize,
    scroll: usize,
    theme: &TuiTheme,
    buf: &mut Buffer,
) {
    if gutter == 0 || total <= visible || track.height == 0 {
        return;
    }
    let off = total.saturating_sub(visible).saturating_sub(scroll);
    let m = ScrollbarMetrics::compute(visible, total, off, track.height);
    render_slim_scrollbar(track, m.as_ref(), true, theme, buf);
}

pub(crate) fn fill_area(buf: &mut Buffer, area: Rect, style: Style) {
    let clip = area.intersection(*buf.area());
    for y in clip.y..clip.bottom() {
        for x in clip.x..clip.right() {
            buf[(x, y)].set_symbol(" ").set_style(style);
        }
    }
}
