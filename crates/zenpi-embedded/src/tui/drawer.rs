//! Real typed-effect Agent Action Drawer (`ZPT-008`).

use ratatui::widgets::{Block, Widget};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use thiserror::Error;
use unicode_width::UnicodeWidthStr;

use crate::approval::ApprovalDecision;
use crate::synergy::{ConnectionPhase, agent_graph::AgentNodeDto, bridge::*};
use crate::tui::approvals::{ApprovalInspectorState, ApprovalItem};
use crate::tui::chrome::truncate_end_width;
use crate::tui::dag::{attention_glyph, kind_short, write_span};
use crate::tui::theme::{Attention, AttentionGlyphSet, BadgeKind, TuiTheme};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingApproval {
    pub request_id: String,
    pub preview_hash: String,
    pub prompt: String,
    pub stale_preview: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentPreview {
    pub tail_lines: Vec<String>,
    pub pending_approval: Option<PendingApproval>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DrawerAction {
    #[default]
    Peek,
    Attach,
    Approve,
    Deny,
    Steer,
    Retry,
    Cancel,
}
impl DrawerAction {
    pub const ALL: [Self; 7] = [
        Self::Peek,
        Self::Attach,
        Self::Approve,
        Self::Deny,
        Self::Steer,
        Self::Retry,
        Self::Cancel,
    ];
    pub const fn label(self) -> &'static str {
        [
            "Peek", "Attach", "Approve", "Deny", "Steer", "Retry", "Cancel",
        ][self as usize]
    }
    pub const fn hotkey(self) -> char {
        ['p', 'a', 'y', 'n', 's', 'r', 'x'][self as usize]
    }
    pub(crate) fn from_hotkey(ch: char) -> Option<Self> {
        let lo = ch.to_ascii_lowercase();
        Self::ALL.into_iter().find(|a| a.hotkey() == lo)
    }
    pub(crate) fn step(self, d: isize) -> Self {
        Self::ALL[(self as isize + d).rem_euclid(7) as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DrawerApprovalGuardError {
    #[error("stale preview `{0}` ({1}) — approve blocked")]
    StalePreviewBlocked(String, String),
    #[error("missing preview digest for `{0}`")]
    MissingDigest(String),
}

/// Real typed side-effects emitted by the Dashboard & Action Drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardEffect {
    Peek(String),
    Attach(String),
    OpenApprovalInspector {
        agent_id: String,
        request_id: String,
        preview_digest: String,
        stale: bool,
    },
    DenyApproval {
        agent_id: String,
        request_id: String,
        feedback: Option<String>,
    },
    Steer(SteerRequest),
    Cancel(CancelRequest),
    AcknowledgeDone {
        agent_id: String,
        completion_seq: u64,
    },
    Retry(String),
    ReconnectHost(String),
}
impl DashboardEffect {
    /// Route `OpenApprovalInspector` directly into [`ApprovalInspectorState`].
    pub fn route_to_inspector(
        &self,
        tool: &str,
        sum: &str,
        insp: &mut ApprovalInspectorState,
    ) -> bool {
        let Self::OpenApprovalInspector {
            agent_id: id,
            request_id: rid,
            preview_digest: d,
            stale,
        } = self
        else {
            return false;
        };
        let p = PendingBridgeApproval {
            request_id: rid.clone(),
            digest: d.clone(),
            tool: tool.into(),
            summary: sum.into(),
            stale_preview: *stale,
        };
        let (tid, cid) = (format!("turn-{id}"), format!("call-{rid}"));
        insp.push_item(ApprovalItem::from_bridge(&p, tid, cid, Some(id.clone())));
        true
    }

    /// Route bridge-executable effects directly to [`AgentBridge`].
    pub fn dispatch_to_bridge(
        &self,
        br: &mut dyn AgentBridge,
        digest: Option<&str>,
    ) -> Result<Option<BridgeCommandReceipt>, BridgeError> {
        match self {
            Self::Steer(r) => br.steer(r.clone()).map(Some),
            Self::Cancel(r) => br.cancel(r.clone()).map(Some),
            Self::DenyApproval {
                agent_id: id,
                request_id: rid,
                feedback: fb,
            } => {
                let r = ApprovalReply {
                    request_id: rid.clone(),
                    digest: digest.unwrap_or("deny").into(),
                    decision: ApprovalDecision::Deny,
                    remember: false,
                    note: fb.clone(),
                };
                br.approve(id, r).map(Some)
            }
            Self::Attach(id) => br.attach(id).map(|_| None),
            Self::Peek(id) => br.peek(id).map(|_| None),
            _ => Ok(None),
        }
    }
}

/// Hard-block guard verifying whether a pending approval can be approved directly.
pub fn try_direct_approve(ap: &PendingApproval) -> Result<ApprovalReply, DrawerApprovalGuardError> {
    let (id, dig) = (ap.request_id.clone(), ap.preview_hash.clone());
    if ap.stale_preview {
        return Err(DrawerApprovalGuardError::StalePreviewBlocked(id, dig));
    }
    if dig.trim().is_empty() {
        return Err(DrawerApprovalGuardError::MissingDigest(id));
    }
    Ok(ApprovalReply {
        request_id: id,
        digest: dig,
        decision: ApprovalDecision::Allow,
        remember: false,
        note: None,
    })
}

/// Build a typed [`DashboardEffect`]; Approve always routes to inspector (`stale` blocks direct approve).
pub fn build_drawer_effect(
    act: DrawerAction,
    ag: &AgentNodeDto,
    pv: Option<&AgentPreview>,
    note: Option<&str>,
) -> DashboardEffect {
    use {DashboardEffect as E, DrawerAction as A};
    let ap = pv.and_then(|p| p.pending_approval.as_ref());
    let agent_id = ag.id.clone();
    let request_id = ap.map(|a| a.request_id.clone()).unwrap_or_default();
    match act {
        A::Peek => E::Peek(agent_id),
        A::Attach => E::Attach(agent_id),
        A::Retry => E::Retry(agent_id),
        A::Approve => E::OpenApprovalInspector {
            agent_id,
            request_id,
            preview_digest: ap.map(|a| a.preview_hash.clone()).unwrap_or_default(),
            stale: ap.is_some_and(|a| a.stale_preview),
        },
        A::Deny => E::DenyApproval {
            agent_id,
            request_id,
            feedback: note
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Into::into),
        },
        A::Steer => E::Steer(SteerRequest {
            agent_id,
            text: note.unwrap_or_default().into(),
            expected_turn_id: ag.session_ref.clone(),
            request_id: None,
        }),
        A::Cancel => E::Cancel(CancelRequest {
            target_id: ag.session_ref.clone().unwrap_or_else(|| agent_id.clone()),
            agent_id,
            request_id: None,
            reason: Some("operator cancel".into()),
        }),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawerHitRects {
    pub rect: Option<Rect>,
    pub close: Option<Rect>,
    pub actions: Vec<(Rect, DrawerAction)>,
}
pub fn split_for_drawer(b: Rect) -> (Rect, Option<Rect>) {
    let (x, y, w, h) = (b.x, b.y, b.width, b.height);
    if w >= 104 {
        let dw = (w.min(200) * 36 / 100).clamp(40, 56).min(w - 32);
        let cv = Rect::new(x, y, w - dw, h);
        (cv, Some(Rect::new(cv.right(), y, dw, h)))
    } else {
        let dh = [h.min(7), (h / 2).clamp(8, 11)][usize::from(h >= 16)];
        let cv = Rect::new(x, y, w, h - dh);
        (cv, Some(Rect::new(x, cv.bottom(), w, dh)))
    }
}

const fn phase_short(p: ConnectionPhase) -> &'static str {
    use ConnectionPhase as P;
    match p {
        P::Connected => "ok",
        P::Connecting | P::Handshaking => "conn",
        P::HostKeyPrompt => "host_key",
        P::Reconnecting { .. } => "reconn",
        P::Disconnected => "disc",
        P::Failed => "fail",
    }
}

struct RowW<'a>(&'a mut Buffer, u16, u16, u16, u16, bool);
impl RowW<'_> {
    fn put(&mut self, s: &str, st: Style) {
        if !s.is_empty() && self.3 < self.4 {
            let line = truncate_end_width(s, usize::from(self.2 - self.1), self.5);
            write_span(self.0, self.1, self.3, self.2, &line, st);
            self.3 += 1;
        }
    }
}

/// Render the selected agent's compact detail drawer and return its hitboxes.
pub fn render_agent_drawer(
    ag: &AgentNodeDto,
    pv: Option<&AgentPreview>,
    m: (
        Attention,
        Option<ConnectionPhase>,
        DrawerAction,
        bool,
        AttentionGlyphSet,
    ),
    t: &TuiTheme,
    rect: Rect,
    buf: &mut Buffer,
) -> DrawerHitRects {
    use BadgeKind as B;
    let mut hits = DrawerHitRects::default();
    if rect.width < 12 || rect.height < 5 {
        return hits;
    }
    hits.rect = Some(rect);
    let (att, conn, foc, uni, gs) = m;
    let (bg, bs) = (t.elevated_style(), TuiTheme::pane_border_set(false, uni));
    let blk = Block::bordered().border_set(bs).style(bg);
    blk.border_style(t.border_style(true)).render(rect, buf);
    let (ix, ir, y0) = (rect.x + 1, rect.right() - 1, rect.y + 1);
    let clbl = ["[x]", "[×]"][usize::from(uni)];
    let (cw, cx) = (clbl.width() as u16, ir - clbl.width() as u16);
    write_span(buf, cx, y0, ir, clbl, t.badge_style(B::Action));
    hits.close = Some(Rect::new(cx, y0, cw, 1));
    let (lim, g) = (cx - 1, attention_glyph(att, gs, uni));
    let hx = write_span(buf, ix, y0, lim, g, t.attention_style(att)) + 1;
    let ttl = truncate_end_width(&ag.label, usize::from(lim.saturating_sub(hx)), uni);
    write_span(buf, hx, y0, lim, &ttl, bg.add_modifier(Modifier::BOLD));
    let rows = (76usize.div_ceil(usize::from(ir - ix)) as u16).clamp(1, 3);
    let bot = rect.bottom().saturating_sub(1 + rows);
    let mut w = RowW(buf, ix, ir, y0 + 1, bot, uni);
    let (al, st, kd) = (att.label(), ag.status.as_str(), kind_short(ag.kind));
    w.put(&format!("id:{} {al} ({st}) {kd}", ag.id), bg);
    let md = ["headless", "attached_pty", "remote_ssh"][ag.runtime_mode as usize];
    let cn = conn.map(phase_short).unwrap_or("local");
    let ss = ag.session_ref.as_deref().unwrap_or("-");
    w.put(
        &format!("{md} {}/{} sess:{ss} conn:{cn}", ag.host, ag.worktree),
        t.dim_style(),
    );
    w.put(&ag.summary, bg);
    let ap = pv.and_then(|p| p.pending_approval.as_ref());
    let stale = ap.is_some_and(|a| a.stale_preview);
    if let Some(a) = ap {
        let sh = &a.preview_hash[..a.preview_hash.len().min(10)];
        let mk = ["!", "⚠"][usize::from(uni)];
        let (msg, bk) = if stale {
            (format!("{mk} STALE PREVIEW hash:{sh} (blocked)"), B::Error)
        } else {
            (format!("! APPROVAL {} hash:{sh}", a.request_id), B::Warn)
        };
        w.put(&msg, t.badge_style(bk));
        w.put(&a.prompt, bg);
    }
    let tail = pv.map_or(&[][..], |p| &p.tail_lines);
    if tail.is_empty() {
        w.put("(no tail - press p to Peek)", t.dim_style());
    } else {
        let av = usize::from(bot.saturating_sub(w.3)).max(1);
        for l in &tail[tail.len().saturating_sub(av)..] {
            w.put(l, bg);
        }
    }
    let (mut bx, mut by, max_y) = (ix, bot, rect.bottom() - 1);
    for act in DrawerAction::ALL {
        let x = ["", "!"][usize::from(act == DrawerAction::Approve && stale)];
        let lbl = format!("[{} {}{x}]", act.hotkey(), act.label());
        if bx > ix && bx + lbl.width() as u16 > ir {
            (bx, by) = (ix, by + 1);
        }
        if by >= max_y {
            break;
        }
        let st = if foc == act {
            t.tab_style(true, false)
        } else if act == DrawerAction::Approve && stale {
            t.badge_style(B::Error).add_modifier(Modifier::CROSSED_OUT)
        } else {
            t.badge_style(B::Action)
        };
        let end = write_span(buf, bx, by, ir, &lbl, st);
        hits.actions.push((Rect::new(bx, by, end - bx, 1), act));
        bx = end + 1;
    }
    hits
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::agent_graph::{AgentKind, AgentStatus};
    use crate::tui::approvals::ApprovalUiAction;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn drawer_effects_bridge_dispatch_and_stale_hard_block() {
        use {DashboardEffect as E, DrawerAction as A, DrawerApprovalGuardError as G};
        let mut ag = AgentNodeDto::default();
        (ag.id, ag.label, ag.kind) = ("a-1".into(), "worker-1".into(), AgentKind::ZenpiHeadless);
        (ag.host, ag.worktree, ag.summary) = ("gpu-01".into(), "feat/v4".into(), "edit".into());
        (ag.status, ag.attention, ag.session_ref) =
            (AgentStatus::WaitingApproval, 1, Some("sess-a1".into()));
        let ap = |r: &str, h: &str, p: &str, s| PendingApproval {
            request_id: r.into(),
            preview_hash: h.into(),
            prompt: p.into(),
            stale_preview: s,
        };
        let (mut pv, mut pv_s) = (AgentPreview::default(), AgentPreview::default());
        pv.tail_lines.push("ran cargo check".into());
        pv.pending_approval = Some(ap("apr-1", "deadbeef01", "edit", false));
        let mk = |a, n| build_drawer_effect(a, &ag, Some(&pv), n);
        assert_eq!(mk(A::Peek, None), E::Peek("a-1".into()));
        assert_eq!(mk(A::Attach, None), E::Attach("a-1".into()));
        let mut br = HeadlessAgentBridge::new();
        br.register_agent("a-1", AgentStatus::Running, Some("sess-a1".into()), 10);
        br.attach("a-1").unwrap();
        let r1 = mk(A::Steer, Some("go")).dispatch_to_bridge(&mut br, None);
        let r2 = mk(A::Cancel, None).dispatch_to_bridge(&mut br, None);
        assert_eq!(r1.unwrap().unwrap().command_type, "steer");
        assert_eq!(r2.unwrap().unwrap().command_type, "cancel");
        let dn = mk(A::Deny, Some("no"));
        assert!(matches!(dn, E::DenyApproval { feedback: Some(ref f), .. } if f == "no"));
        let (st, ok) = (ap("apr-s", "badc0ffe01", "rm?", true), try_direct_approve);
        assert!(matches!(ok(&st), Err(G::StalePreviewBlocked(..))));
        pv_s.pending_approval = Some(st);
        let eff = build_drawer_effect(A::Approve, &ag, Some(&pv_s), None);
        assert!(matches!(eff, E::OpenApprovalInspector { stale: true, .. }));
        let mut insp = ApprovalInspectorState::new();
        assert!(eff.route_to_inspector("bash", "rm?", &mut insp));
        assert!(!insp.current().unwrap().can_approve());
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(insp.handle_key(y), ApprovalUiAction::None);
        let (area, ph) = (Rect::new(0, 0, 52, 14), Some(ConnectionPhase::Connected));
        let (mut buf, gs) = (Buffer::empty(area), AttentionGlyphSet::Symbols);
        let m = (Attention::Blocked, ph, A::Peek, true, gs);
        let hits = render_agent_drawer(&ag, Some(&pv_s), m, &TuiTheme::default(), area, &mut buf);
        let txt: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert_eq!(hits.actions.len(), A::ALL.len());
        assert!(txt.contains("STALE PREVIEW") && txt.contains("sess:sess-a1") && txt.contains('×'));
    }
}
