//! Typed live pane registry and Bento inner-rect dispatcher (`ZPT-007`).
//!
//! Replaces all legacy `"-"` placeholder panes with 5 real live coding pane
//! kinds ([`LivePaneKind`]) and cleanly maps every v1 [`PresetKind`] wire slot
//! set onto its active live panes via [`LivePaneFilter`].

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};

use crate::pty_shell::PtyShell;
use crate::synergy::bento::{LivePaneFilter, PaneCapabilities, PaneId, PresetKind};
use crate::tui::approvals::{ApprovalInspectorState, ApprovalPresentation};
use crate::tui::cells::scrollbar_gutter_width;
use crate::tui::composer::ComposerState;
use crate::tui::files::FilesPaneState;
use crate::tui::palette::PaletteState;
use crate::tui::pty::{PtyFrameSnapshot, PtyPaneState};
use crate::tui::sessions::SessionsPaneState;
use crate::tui::theme::TuiTheme;
use crate::tui::transcript::TranscriptState;

/// Authoritative set of live coding panes rendered inside BentoBox slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LivePaneKind {
    Chat,
    FilesDiff,
    Approvals,
    Sessions,
    PtyShell,
}

impl LivePaneKind {
    pub const ALL: [Self; 5] = [
        Self::Chat,
        Self::FilesDiff,
        Self::Approvals,
        Self::Sessions,
        Self::PtyShell,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::FilesDiff => "Files & Diff",
            Self::Approvals => "Approvals",
            Self::Sessions => "Sessions",
            Self::PtyShell => "Terminal",
        }
    }

    pub const fn canonical_slot_id(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::FilesDiff => "files_diff",
            Self::Approvals => "approvals",
            Self::Sessions => "sessions",
            Self::PtyShell => "pty_shell",
        }
    }
}

/// Authoritative mapping from v1 [`PresetKind`] wire slots to live panes.
///
/// Unavailable/retired wire slots (such as `arch`, `gantt`, `execution` in Goal,
/// etc.) are omitted from visible geometry via [`live_filter_for_preset`] while
/// preserving 100% v1 `BentoLayoutSpec` serialization compatibility.
pub const fn preset_live_panes(kind: PresetKind) -> &'static [(PaneId, LivePaneKind)] {
    match kind {
        PresetKind::Project => &[
            (PaneId::ProjectConversation, LivePaneKind::Chat),
            (PaneId::Execution, LivePaneKind::FilesDiff),
            (PaneId::Terminal, LivePaneKind::PtyShell),
        ],
        PresetKind::Goal => &[(PaneId::GoalConversation, LivePaneKind::Chat)],
        PresetKind::Learn => &[
            (PaneId::LearnConversation, LivePaneKind::Chat),
            (PaneId::LearnMapping, LivePaneKind::FilesDiff),
        ],
        PresetKind::Review => &[
            (PaneId::ReviewConversation, LivePaneKind::Chat),
            (PaneId::Diff, LivePaneKind::FilesDiff),
            (PaneId::ApprovalQueue, LivePaneKind::Approvals),
        ],
        PresetKind::Session => &[
            (PaneId::SessionList, LivePaneKind::Sessions),
            (PaneId::SessionConversation, LivePaneKind::Chat),
        ],
    }
}

/// Build the [`LivePaneFilter`] keeping only live panes for `kind`.
pub fn live_filter_for_preset(kind: PresetKind, capabilities: PaneCapabilities) -> LivePaneFilter {
    LivePaneFilter::only(
        capabilities,
        preset_live_panes(kind).iter().map(|(pane_id, _)| *pane_id),
    )
}

/// Resolve a canonical or v1 wire slot name to its [`LivePaneKind`].
pub fn resolve_slot_kind(slot_id: &str) -> Option<LivePaneKind> {
    match slot_id {
        "chat"
        | "project_conversation"
        | "goal_conversation"
        | "learn_conversation"
        | "review_conversation"
        | "session_conversation" => Some(LivePaneKind::Chat),
        "files" | "files_diff" | "diff" | "execution" | "learn_mapping" | "evidence" => {
            Some(LivePaneKind::FilesDiff)
        }
        "approvals" | "approval_queue" => Some(LivePaneKind::Approvals),
        "sessions" | "session_list" => Some(LivePaneKind::Sessions),
        "pty" | "pty_shell" | "terminal" | "shell" => Some(LivePaneKind::PtyShell),
        _ => None,
    }
}

/// Maps stable Bento slot/node IDs to typed [`LivePaneKind`] entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LivePaneRegistry {
    slots: BTreeMap<String, LivePaneKind>,
}

impl LivePaneRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a registry seeded with all live panes for `preset`.
    pub fn for_preset(preset: PresetKind) -> Self {
        let mut reg = Self::new();
        for &(pane_id, kind) in preset_live_panes(preset) {
            reg.register(pane_id.as_str(), kind);
        }
        reg
    }

    pub fn register(&mut self, slot_id: impl Into<String>, kind: LivePaneKind) {
        self.slots.insert(slot_id.into(), kind);
    }

    pub fn unregister(&mut self, slot_id: &str) -> Option<LivePaneKind> {
        self.slots.remove(slot_id)
    }

    pub fn kind_of(&self, slot_id: &str) -> Option<LivePaneKind> {
        self.slots
            .get(slot_id)
            .copied()
            .or_else(|| resolve_slot_kind(slot_id))
    }

    pub fn slot_for_kind(&self, kind: LivePaneKind) -> Option<&str> {
        self.slots
            .iter()
            .find_map(|(id, k)| (*k == kind).then_some(id.as_str()))
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn entries(&self) -> &BTreeMap<String, LivePaneKind> {
        &self.slots
    }
}

/// Borrowed mutable live pane states passed into [`render_live_pane`].
pub struct LivePaneStates<'a> {
    pub transcript: &'a mut TranscriptState,
    pub composer: &'a mut ComposerState,
    pub palette: &'a mut PaletteState,
    pub files: &'a mut FilesPaneState,
    pub approvals: &'a mut ApprovalInspectorState,
    pub sessions: &'a mut SessionsPaneState,
    pub pty_state: &'a mut PtyPaneState,
    pub pty_shell: Option<&'a PtyShell>,
    pub pty_snapshot: Option<&'a PtyFrameSnapshot>,
}

/// Render outcome returned by [`render_live_pane`], including active cursor anchor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LivePaneRenderOutcome {
    pub kind: Option<LivePaneKind>,
    pub content_area: Rect,
    pub gutter_width: u16,
    pub cursor_position: Option<(u16, u16)>,
}

/// Dispatch any [`LivePaneKind`] cleanly into a Bento inner [`Rect`],
/// respecting [`scrollbar_gutter_width`] (including `?1049h` alt-screen reclaim).
pub fn render_live_pane(
    kind: LivePaneKind,
    inner: Rect,
    theme: &TuiTheme,
    focused: bool,
    states: &mut LivePaneStates<'_>,
    buf: &mut Buffer,
) -> LivePaneRenderOutcome {
    if inner.width == 0 || inner.height == 0 {
        return LivePaneRenderOutcome::default();
    }
    match kind {
        LivePaneKind::Chat => {
            let gutter = scrollbar_gutter_width(true, false, inner.width);
            let comp_h = states
                .composer
                .desired_height(inner.width)
                .min(inner.height.saturating_sub(1).max(1));
            let transcript_h = inner.height.saturating_sub(comp_h);
            let transcript_area = Rect::new(inner.x, inner.y, inner.width, transcript_h);
            let composer_area = Rect::new(inner.x, inner.y + transcript_h, inner.width, comp_h);

            if transcript_h > 0 {
                states
                    .transcript
                    .render(transcript_area, theme, focused, buf);
            }
            states.composer.render(composer_area, theme, focused, buf);
            if states.palette.is_open() {
                let _ = states.palette.render(composer_area, inner, theme, buf);
            }
            let cursor_position = if focused {
                states.composer.composer_cursor_position(composer_area)
            } else {
                None
            };
            LivePaneRenderOutcome {
                kind: Some(kind),
                content_area: inner,
                gutter_width: gutter,
                cursor_position,
            }
        }
        LivePaneKind::FilesDiff => {
            let gutter = scrollbar_gutter_width(true, false, inner.width);
            states.files.render(inner, theme, focused, buf);
            LivePaneRenderOutcome {
                kind: Some(kind),
                content_area: inner,
                gutter_width: gutter,
                cursor_position: None,
            }
        }
        LivePaneKind::Approvals => {
            let gutter = scrollbar_gutter_width(true, false, inner.width);
            let _ = states
                .approvals
                .render(inner, ApprovalPresentation::Pane, theme, focused, buf);
            LivePaneRenderOutcome {
                kind: Some(kind),
                content_area: inner,
                gutter_width: gutter,
                cursor_position: None,
            }
        }
        LivePaneKind::Sessions => {
            let gutter = scrollbar_gutter_width(true, false, inner.width);
            states.sessions.render(inner, theme, focused, buf);
            LivePaneRenderOutcome {
                kind: Some(kind),
                content_area: inner,
                gutter_width: gutter,
                cursor_position: None,
            }
        }
        LivePaneKind::PtyShell => {
            let out = if let Some(shell) = states.pty_shell {
                states
                    .pty_state
                    .render_pty(shell, inner, theme, focused, buf)
            } else if let Some(snap) = states.pty_snapshot {
                states
                    .pty_state
                    .render_snapshot(snap, inner, theme, focused, buf)
            } else {
                let empty = PtyFrameSnapshot {
                    lines: vec!["(no active shell attached)".into()],
                    total_lines: 1,
                    cursor: (0, 0),
                    in_alt_screen: false,
                    running: false,
                    cwd_label: None,
                };
                states
                    .pty_state
                    .render_snapshot(&empty, inner, theme, focused, buf)
            };
            LivePaneRenderOutcome {
                kind: Some(kind),
                content_area: out.content_area,
                gutter_width: out.gutter_width,
                cursor_position: out.cursor_position,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};
    use crate::tui::transcript::TranscriptRole;

    #[test]
    fn preset_live_pane_mappings_match_v4_contract_without_stubs() {
        let expected: [(PresetKind, &[LivePaneKind]); 5] = [
            (
                PresetKind::Project,
                &[
                    LivePaneKind::Chat,
                    LivePaneKind::FilesDiff,
                    LivePaneKind::PtyShell,
                ],
            ),
            (PresetKind::Goal, &[LivePaneKind::Chat]),
            (
                PresetKind::Learn,
                &[LivePaneKind::Chat, LivePaneKind::FilesDiff],
            ),
            (
                PresetKind::Review,
                &[
                    LivePaneKind::Chat,
                    LivePaneKind::FilesDiff,
                    LivePaneKind::Approvals,
                ],
            ),
            (
                PresetKind::Session,
                &[LivePaneKind::Sessions, LivePaneKind::Chat],
            ),
        ];
        for (preset, want) in expected {
            let got: Vec<LivePaneKind> =
                preset_live_panes(preset).iter().map(|(_, k)| *k).collect();
            assert_eq!(got.as_slice(), want, "preset {preset:?} mapping mismatch");
            let reg = LivePaneRegistry::for_preset(preset);
            assert_eq!(reg.len(), want.len());
            let filter = live_filter_for_preset(
                preset,
                PaneCapabilities {
                    browser: false,
                    terminal: true,
                },
            );
            assert_eq!(filter.enabled_panes.as_ref().unwrap().len(), want.len());
        }
    }

    #[test]
    fn render_live_pane_dispatches_all_five_kinds_cleanly() {
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let mut transcript = TranscriptState::new();
        transcript.push_message(TranscriptRole::User, "hi live pane");
        let mut composer = ComposerState::new("p1");
        let mut palette = PaletteState::new();
        let mut files = FilesPaneState::new();
        let mut approvals = ApprovalInspectorState::new();
        let mut sessions = SessionsPaneState::new();
        let mut pty_state = PtyPaneState::new();
        let alt_snap = PtyFrameSnapshot {
            lines: vec!["vim alt".into()],
            total_lines: 5,
            cursor: (3, 0),
            in_alt_screen: true,
            running: true,
            cwd_label: None,
        };

        let mut states = LivePaneStates {
            transcript: &mut transcript,
            composer: &mut composer,
            palette: &mut palette,
            files: &mut files,
            approvals: &mut approvals,
            sessions: &mut sessions,
            pty_state: &mut pty_state,
            pty_shell: None,
            pty_snapshot: Some(&alt_snap),
        };

        let area = Rect::new(0, 0, 60, 14);
        for kind in LivePaneKind::ALL {
            let mut buf = Buffer::empty(area);
            let out = render_live_pane(kind, area, &theme, true, &mut states, &mut buf);
            assert_eq!(out.kind, Some(kind));
            if kind == LivePaneKind::Chat {
                assert!(out.cursor_position.is_some());
            }
            if kind == LivePaneKind::PtyShell {
                // Alt-screen snapshot reclaims right scrollbar gutter!
                assert_eq!(out.gutter_width, 0);
            }
        }
    }
}
