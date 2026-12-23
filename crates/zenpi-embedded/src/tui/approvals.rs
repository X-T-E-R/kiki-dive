//! Single authoritative Approval Review component (`ZPT-007`).
//!
//! Usable BOTH inside an `Approvals` Bento pane ([`ApprovalPresentation::Pane`])
//! and as a centered blocking modal inspector ([`ApprovalPresentation::BlockingModal`])
//! invoked from Chat or Dashboard Approve.
//!
//! Safety invariants enforced unconditionally:
//! - Default-deny focus on every presented request.
//! - Full correlation metadata (`request_id`, `turn_id`, `call_id`, `preview_digest`).
//! - When `stale_preview == true`, `ApproveOnce` and `ApproveRemember` are
//!   hard-disabled and the user is explicitly prompted to refresh or deny.
//! - Explicit 2-step confirmation before emitting `ApproveRemember` (disabled for
//!   `BlueprintWorker` origins).
//! - Optional denial feedback input routed back to the model.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::approval::{ApprovalDecision, ApprovalRequest, ApprovalResponse};
use crate::synergy::bridge::{ApprovalReply, PendingBridgeApproval};
use crate::tools::{ToolOrigin, ToolPreview, ToolSideEffect};
use crate::tui::cells::{
    PaneBorderItem, PaneBorderStyle, PaneBordersConfig, ScrollbarMetrics, render_pane_borders,
    render_slim_scrollbar, scrollbar_gutter_width, truncate_end,
};
use crate::tui::overlay::{
    ModalStackSpec, OverlayKind, apply_backdrop_dim, centered_popup_rect, modal_stack_areas,
};
use crate::tui::theme::{BadgeKind, TuiTheme};

/// Where the approval review component is currently rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ApprovalPresentation {
    #[default]
    Pane,
    BlockingModal,
}

/// Interactive confirmation stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ApprovalStage {
    #[default]
    Select,
    ConfirmRemember,
    DenyFeedback,
}

/// Focusable decision choices; default is always [`Self::Deny`] (fail-closed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ApprovalOption {
    #[default]
    Deny,
    ApproveOnce,
    ApproveRemember,
    RefreshStale,
}

/// Authoritative pending approval item displayed by [`ApprovalInspectorState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalItem {
    pub request_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool: String,
    pub side_effect: ToolSideEffect,
    pub origin: ToolOrigin,
    pub preview_digest: String,
    pub stale_preview: bool,
    pub summary: String,
    pub diff_path: Option<String>,
    pub diff_patch: Option<String>,
    pub diff_truncated: bool,
    pub diff_bytes: Option<(usize, usize)>,
    pub project_label: Option<String>,
}

impl ApprovalItem {
    /// Construct from a local [`ApprovalRequest`] with computed SHA-256 digest.
    pub fn from_request(req: &ApprovalRequest, project_label: Option<String>) -> Self {
        let digest = req.digest().unwrap_or_default();
        let (diff_path, diff_patch, diff_truncated, diff_bytes) = match req.preview.as_ref() {
            Some(ToolPreview::Diff {
                path,
                patch,
                truncated,
                before_bytes,
                after_bytes,
                ..
            }) => (
                Some(path.clone()),
                Some(patch.clone()),
                *truncated,
                Some((*before_bytes, *after_bytes)),
            ),
            None => (None, None, false, None),
        };
        let redacted = crate::security::redact_json(&req.arguments, &[]);
        let summary = if diff_patch.is_none()
            && let Some(cmd) = redacted.get("command").and_then(serde_json::Value::as_str)
        {
            cmd.to_owned()
        } else {
            redacted.to_string()
        };
        Self {
            request_id: req.request_id.clone(),
            turn_id: req.turn_id.clone(),
            call_id: req.call_id.clone(),
            tool: req.tool.clone(),
            side_effect: req.side_effect,
            origin: req.origin,
            preview_digest: digest,
            stale_preview: false,
            summary,
            diff_path,
            diff_patch,
            diff_truncated,
            diff_bytes,
            project_label,
        }
    }

    /// Compact `+N -M lines` diff summary line when a file diff preview is attached.
    pub fn diff_summary(&self) -> Option<String> {
        let path = self.diff_path.as_deref()?;
        let patch = self.diff_patch.as_deref()?;
        let added = patch
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .count();
        let removed = patch
            .lines()
            .filter(|l| l.starts_with('-') && !l.starts_with("---"))
            .count();
        match self.diff_bytes {
            Some((before, after)) => Some(format!(
                "{path} · +{added} -{removed} lines · {before} → {after} bytes"
            )),
            None => Some(format!("{path} · +{added} -{removed} lines")),
        }
    }

    /// Construct from a headless bridge [`PendingBridgeApproval`].
    pub fn from_bridge(
        pending: &PendingBridgeApproval,
        turn_id: impl Into<String>,
        call_id: impl Into<String>,
        project_label: Option<String>,
    ) -> Self {
        Self {
            request_id: pending.request_id.clone(),
            turn_id: turn_id.into(),
            call_id: call_id.into(),
            tool: pending.tool.clone(),
            side_effect: ToolSideEffect::CommandExecution,
            origin: ToolOrigin::AgentTool,
            preview_digest: pending.digest.clone(),
            stale_preview: pending.stale_preview,
            summary: pending.summary.clone(),
            diff_path: None,
            diff_patch: None,
            diff_truncated: false,
            diff_bytes: None,
            project_label,
        }
    }

    pub const fn can_approve(&self) -> bool {
        !self.stale_preview && !self.preview_digest.is_empty()
    }

    pub const fn can_remember(&self) -> bool {
        self.can_approve() && !matches!(self.origin, ToolOrigin::BlueprintWorker)
    }

    /// Verify preview digest against live digest; flips `stale_preview = true` on drift.
    pub fn verify_digest(&mut self, live_digest: &str) -> bool {
        if self.preview_digest != live_digest {
            self.stale_preview = true;
            false
        } else {
            !self.stale_preview
        }
    }
}

/// Typed action emitted by [`ApprovalInspectorState::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalUiAction {
    None,
    ApproveOnce {
        request_id: String,
        turn_id: String,
        call_id: String,
        preview_digest: String,
    },
    ApproveRemember {
        request_id: String,
        turn_id: String,
        call_id: String,
        preview_digest: String,
    },
    Deny {
        request_id: String,
        turn_id: String,
        call_id: String,
        preview_digest: String,
        feedback: Option<String>,
    },
    RefreshStale {
        request_id: String,
    },
    Dismiss,
}

impl ApprovalUiAction {
    /// Convert an approval decision action into a local [`ApprovalResponse`].
    pub fn to_approval_response(&self) -> Option<ApprovalResponse> {
        match self {
            Self::ApproveOnce { request_id, .. } => Some(ApprovalResponse {
                request_id: request_id.clone(),
                decision: ApprovalDecision::Allow,
                remember: false,
                message: None,
            }),
            Self::ApproveRemember { request_id, .. } => Some(ApprovalResponse {
                request_id: request_id.clone(),
                decision: ApprovalDecision::Allow,
                remember: true,
                message: None,
            }),
            Self::Deny {
                request_id,
                feedback,
                ..
            } => Some(ApprovalResponse {
                request_id: request_id.clone(),
                decision: ApprovalDecision::Deny,
                remember: false,
                message: feedback.clone(),
            }),
            _ => None,
        }
    }

    /// Convert an approval decision action into a headless bridge [`ApprovalReply`].
    pub fn to_bridge_reply(&self) -> Option<ApprovalReply> {
        match self {
            Self::ApproveOnce {
                request_id,
                preview_digest,
                ..
            } => Some(ApprovalReply {
                request_id: request_id.clone(),
                digest: preview_digest.clone(),
                decision: ApprovalDecision::Allow,
                remember: false,
                note: None,
            }),
            Self::ApproveRemember {
                request_id,
                preview_digest,
                ..
            } => Some(ApprovalReply {
                request_id: request_id.clone(),
                digest: preview_digest.clone(),
                decision: ApprovalDecision::Allow,
                remember: true,
                note: None,
            }),
            Self::Deny {
                request_id,
                preview_digest,
                feedback,
                ..
            } => Some(ApprovalReply {
                request_id: request_id.clone(),
                digest: preview_digest.clone(),
                decision: ApprovalDecision::Deny,
                remember: false,
                note: feedback.clone(),
            }),
            _ => None,
        }
    }
}

/// Stateful Approval Review inspector shared between Bento pane and BlockingModal.
#[derive(Clone, Debug)]
pub struct ApprovalInspectorState {
    queue: Vec<ApprovalItem>,
    selected_index: usize,
    selected_option: ApprovalOption,
    stage: ApprovalStage,
    feedback_buffer: String,
    diff_scroll: usize,
    last_diff_rows: usize,
    last_diff_viewport: usize,
    expanded: bool,
    background_pending_count: usize,
    unicode: bool,
}

impl Default for ApprovalInspectorState {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            selected_index: 0,
            selected_option: ApprovalOption::Deny,
            stage: ApprovalStage::Select,
            feedback_buffer: String::new(),
            diff_scroll: 0,
            last_diff_rows: 0,
            last_diff_viewport: 0,
            expanded: true,
            background_pending_count: 0,
            unicode: true,
        }
    }
}

impl ApprovalInspectorState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn queue(&self) -> &[ApprovalItem] {
        &self.queue
    }

    pub fn current(&self) -> Option<&ApprovalItem> {
        self.queue.get(self.selected_index)
    }

    pub fn current_mut(&mut self) -> Option<&mut ApprovalItem> {
        self.queue.get_mut(self.selected_index)
    }

    pub const fn selected_option(&self) -> ApprovalOption {
        self.selected_option
    }

    pub const fn stage(&self) -> ApprovalStage {
        self.stage
    }

    pub fn feedback_text(&self) -> &str {
        &self.feedback_buffer
    }

    pub const fn background_pending_count(&self) -> usize {
        self.background_pending_count
    }

    pub fn set_background_pending_count(&mut self, count: usize) {
        self.background_pending_count = count;
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    pub const fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Preselect a safe option from bare composer `y`/`n` shorthand without auto-approving.
    /// Returns `true` when the active preview is stale (and never selects Approve).
    pub fn preselect_from_shorthand(&mut self, allow: bool) -> bool {
        self.stage = ApprovalStage::Select;
        self.feedback_buffer.clear();
        let can_approve = self.current().is_some_and(ApprovalItem::can_approve);
        if !can_approve {
            self.selected_option = if allow {
                ApprovalOption::RefreshStale
            } else {
                ApprovalOption::Deny
            };
            true
        } else {
            self.selected_option = if allow {
                ApprovalOption::ApproveOnce
            } else {
                ApprovalOption::Deny
            };
            false
        }
    }

    /// Push a pending approval; always resets decision selection to default-deny.
    pub fn push_item(&mut self, item: ApprovalItem) {
        if let Some(existing) = self.queue.iter_mut().find(|q| {
            q.request_id == item.request_id
                && q.turn_id == item.turn_id
                && q.call_id == item.call_id
        }) {
            *existing = item;
        } else {
            self.queue.push(item);
        }
        if self.queue.len() == 1 {
            self.reset_item_controls();
        }
    }

    pub fn mark_stale(&mut self, request_id: &str) -> bool {
        let Some(item) = self.queue.iter_mut().find(|q| q.request_id == request_id) else {
            return false;
        };
        item.stale_preview = true;
        if self.current().is_some_and(|c| c.request_id == request_id) {
            self.selected_option = ApprovalOption::Deny;
            self.stage = ApprovalStage::Select;
        }
        true
    }

    pub fn remove_request(&mut self, request_id: &str) -> bool {
        let before = self.queue.len();
        self.queue.retain(|q| q.request_id != request_id);
        if self.queue.len() != before {
            self.selected_index = self.selected_index.min(self.queue.len().saturating_sub(1));
            self.reset_item_controls();
            true
        } else {
            false
        }
    }

    fn reset_item_controls(&mut self) {
        self.selected_option = ApprovalOption::Deny;
        self.stage = ApprovalStage::Select;
        self.feedback_buffer.clear();
        self.diff_scroll = 0;
        self.expanded = true;
    }

    fn available_options(item: &ApprovalItem) -> Vec<ApprovalOption> {
        if item.stale_preview || !item.can_approve() {
            vec![ApprovalOption::RefreshStale, ApprovalOption::Deny]
        } else if item.can_remember() {
            vec![
                ApprovalOption::ApproveOnce,
                ApprovalOption::ApproveRemember,
                ApprovalOption::Deny,
            ]
        } else {
            vec![ApprovalOption::ApproveOnce, ApprovalOption::Deny]
        }
    }

    fn choice_label(opt: ApprovalOption, item: &ApprovalItem) -> String {
        match opt {
            ApprovalOption::ApproveOnce => "Yes".into(),
            ApprovalOption::ApproveRemember => {
                format!("Yes, and don't ask again for {}", item.tool)
            }
            ApprovalOption::Deny if item.stale_preview || !item.can_approve() => "No, deny".into(),
            ApprovalOption::Deny => "No, and tell zenpi what to do differently".into(),
            ApprovalOption::RefreshStale => "Refresh stale preview [R]".into(),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ApprovalUiAction {
        let Some(cur) = self.current().cloned() else {
            return if key.code == KeyCode::Esc {
                ApprovalUiAction::Dismiss
            } else {
                ApprovalUiAction::None
            };
        };

        // Ensure stale or non-rememberable items can never keep a forbidden option focused.
        let allowed = Self::available_options(&cur);
        if !allowed.contains(&self.selected_option) {
            self.selected_option = ApprovalOption::Deny;
        }

        let has_mod = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        match self.stage {
            ApprovalStage::ConfirmRemember => match key.code {
                KeyCode::Enter if !has_mod => {
                    self.stage = ApprovalStage::Select;
                    if !cur.can_remember() {
                        return ApprovalUiAction::RefreshStale {
                            request_id: cur.request_id,
                        };
                    }
                    ApprovalUiAction::ApproveRemember {
                        request_id: cur.request_id,
                        turn_id: cur.turn_id,
                        call_id: cur.call_id,
                        preview_digest: cur.preview_digest,
                    }
                }
                KeyCode::Char('y' | 'Y') if !has_mod => {
                    self.stage = ApprovalStage::Select;
                    if !cur.can_remember() {
                        return ApprovalUiAction::RefreshStale {
                            request_id: cur.request_id,
                        };
                    }
                    ApprovalUiAction::ApproveRemember {
                        request_id: cur.request_id,
                        turn_id: cur.turn_id,
                        call_id: cur.call_id,
                        preview_digest: cur.preview_digest,
                    }
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') if !has_mod => {
                    self.stage = ApprovalStage::Select;
                    self.selected_option = ApprovalOption::Deny;
                    ApprovalUiAction::None
                }
                _ => ApprovalUiAction::None,
            },
            ApprovalStage::DenyFeedback => match key.code {
                KeyCode::Esc => {
                    self.stage = ApprovalStage::Select;
                    self.feedback_buffer.clear();
                    ApprovalUiAction::None
                }
                KeyCode::Enter => {
                    let text = self.feedback_buffer.trim().to_owned();
                    self.stage = ApprovalStage::Select;
                    self.feedback_buffer.clear();
                    ApprovalUiAction::Deny {
                        request_id: cur.request_id,
                        turn_id: cur.turn_id,
                        call_id: cur.call_id,
                        preview_digest: cur.preview_digest,
                        feedback: (!text.is_empty()).then_some(text),
                    }
                }
                KeyCode::Backspace => {
                    if let Some((idx, _)) = self.feedback_buffer.grapheme_indices(true).next_back()
                    {
                        self.feedback_buffer.truncate(idx);
                    }
                    ApprovalUiAction::None
                }
                KeyCode::Char(ch) if !has_mod && !ch.is_control() => {
                    if self.feedback_buffer.len() < 512 {
                        self.feedback_buffer.push(ch);
                    }
                    ApprovalUiAction::None
                }
                _ => ApprovalUiAction::None,
            },
            ApprovalStage::Select => match key.code {
                KeyCode::Esc => ApprovalUiAction::Dismiss,
                KeyCode::Left | KeyCode::BackTab => {
                    let pos = allowed
                        .iter()
                        .position(|o| *o == self.selected_option)
                        .unwrap_or(0);
                    self.selected_option = allowed[(pos + allowed.len() - 1) % allowed.len()];
                    ApprovalUiAction::None
                }
                KeyCode::Right | KeyCode::Tab => {
                    let pos = allowed
                        .iter()
                        .position(|o| *o == self.selected_option)
                        .unwrap_or(0);
                    self.selected_option = allowed[(pos + 1) % allowed.len()];
                    ApprovalUiAction::None
                }
                KeyCode::Up | KeyCode::Char('k') if !has_mod => {
                    let pos = allowed
                        .iter()
                        .position(|o| *o == self.selected_option)
                        .unwrap_or(0);
                    self.selected_option = allowed[pos.saturating_sub(1)];
                    ApprovalUiAction::None
                }
                KeyCode::Down | KeyCode::Char('j') if !has_mod => {
                    let pos = allowed
                        .iter()
                        .position(|o| *o == self.selected_option)
                        .unwrap_or(0);
                    self.selected_option = allowed[(pos + 1).min(allowed.len() - 1)];
                    ApprovalUiAction::None
                }
                KeyCode::Char('v') if !has_mod => {
                    self.expanded = !self.expanded;
                    ApprovalUiAction::None
                }
                KeyCode::Char(digit @ '1'..='3') if !has_mod => {
                    let idx = usize::from(digit as u8 - b'1');
                    let Some(choice) = allowed.get(idx).copied() else {
                        return ApprovalUiAction::None;
                    };
                    match choice {
                        ApprovalOption::ApproveOnce => {
                            if !cur.can_approve() {
                                self.selected_option = ApprovalOption::RefreshStale;
                                return ApprovalUiAction::None;
                            }
                            self.selected_option = ApprovalOption::ApproveOnce;
                            ApprovalUiAction::ApproveOnce {
                                request_id: cur.request_id,
                                turn_id: cur.turn_id,
                                call_id: cur.call_id,
                                preview_digest: cur.preview_digest,
                            }
                        }
                        ApprovalOption::ApproveRemember => {
                            if !cur.can_remember() {
                                return ApprovalUiAction::None;
                            }
                            // Strictly enforce 2-step ConfirmRemember before permanent grant.
                            self.selected_option = ApprovalOption::ApproveRemember;
                            self.stage = ApprovalStage::ConfirmRemember;
                            ApprovalUiAction::None
                        }
                        ApprovalOption::Deny => {
                            self.selected_option = ApprovalOption::Deny;
                            ApprovalUiAction::Deny {
                                request_id: cur.request_id,
                                turn_id: cur.turn_id,
                                call_id: cur.call_id,
                                preview_digest: cur.preview_digest,
                                feedback: None,
                            }
                        }
                        ApprovalOption::RefreshStale => {
                            self.selected_option = ApprovalOption::RefreshStale;
                            ApprovalUiAction::RefreshStale {
                                request_id: cur.request_id,
                            }
                        }
                    }
                }
                KeyCode::Home => {
                    self.expanded = true;
                    self.diff_scroll = 0;
                    ApprovalUiAction::None
                }
                KeyCode::End => {
                    self.expanded = true;
                    self.diff_scroll = usize::MAX;
                    ApprovalUiAction::None
                }
                KeyCode::PageUp => {
                    self.expanded = true;
                    self.diff_scroll = self
                        .diff_scroll
                        .saturating_sub(self.last_diff_viewport.max(4));
                    ApprovalUiAction::None
                }
                KeyCode::PageDown => {
                    self.expanded = true;
                    self.scroll_diff_down(self.last_diff_viewport.max(4));
                    ApprovalUiAction::None
                }
                KeyCode::Char('[') if !has_mod && self.queue.len() > 1 => {
                    self.selected_index =
                        (self.selected_index + self.queue.len() - 1) % self.queue.len();
                    self.reset_item_controls();
                    ApprovalUiAction::None
                }
                KeyCode::Char(']') if !has_mod && self.queue.len() > 1 => {
                    self.selected_index = (self.selected_index + 1) % self.queue.len();
                    self.reset_item_controls();
                    ApprovalUiAction::None
                }
                KeyCode::Char('R') if !has_mod => ApprovalUiAction::RefreshStale {
                    request_id: cur.request_id,
                },
                KeyCode::Char('y' | 'a') if !has_mod => {
                    if !cur.can_approve() {
                        // Hard-disabled when stale_preview == true!
                        self.selected_option = ApprovalOption::RefreshStale;
                        return ApprovalUiAction::None;
                    }
                    ApprovalUiAction::ApproveOnce {
                        request_id: cur.request_id,
                        turn_id: cur.turn_id,
                        call_id: cur.call_id,
                        preview_digest: cur.preview_digest,
                    }
                }
                KeyCode::Char('r') if !has_mod => {
                    if !cur.can_remember() {
                        return ApprovalUiAction::None;
                    }
                    self.selected_option = ApprovalOption::ApproveRemember;
                    self.stage = ApprovalStage::ConfirmRemember;
                    ApprovalUiAction::None
                }
                KeyCode::Char('d' | 'f') if !has_mod => {
                    self.selected_option = ApprovalOption::Deny;
                    self.stage = ApprovalStage::DenyFeedback;
                    ApprovalUiAction::None
                }
                KeyCode::Char('n') if !has_mod => ApprovalUiAction::Deny {
                    request_id: cur.request_id,
                    turn_id: cur.turn_id,
                    call_id: cur.call_id,
                    preview_digest: cur.preview_digest,
                    feedback: None,
                },
                KeyCode::Enter => match self.selected_option {
                    ApprovalOption::Deny => ApprovalUiAction::Deny {
                        request_id: cur.request_id,
                        turn_id: cur.turn_id,
                        call_id: cur.call_id,
                        preview_digest: cur.preview_digest,
                        feedback: None,
                    },
                    ApprovalOption::ApproveOnce => {
                        if !cur.can_approve() {
                            return ApprovalUiAction::RefreshStale {
                                request_id: cur.request_id,
                            };
                        }
                        ApprovalUiAction::ApproveOnce {
                            request_id: cur.request_id,
                            turn_id: cur.turn_id,
                            call_id: cur.call_id,
                            preview_digest: cur.preview_digest,
                        }
                    }
                    ApprovalOption::ApproveRemember => {
                        if !cur.can_remember() {
                            return ApprovalUiAction::None;
                        }
                        self.stage = ApprovalStage::ConfirmRemember;
                        ApprovalUiAction::None
                    }
                    ApprovalOption::RefreshStale => ApprovalUiAction::RefreshStale {
                        request_id: cur.request_id,
                    },
                },
                _ => ApprovalUiAction::None,
            },
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        match ev.kind {
            MouseEventKind::ScrollUp => self.diff_scroll = self.diff_scroll.saturating_sub(3),
            MouseEventKind::ScrollDown => self.scroll_diff_down(3),
            _ => {}
        }
    }

    fn scroll_diff_down(&mut self, delta: usize) {
        let max = self.last_diff_rows.saturating_sub(self.last_diff_viewport);
        self.diff_scroll = self.diff_scroll.saturating_add(delta).min(max);
    }

    /// Render either inside a Bento pane or as a centered [`OverlayKind::BlockingModal`].
    pub fn render(
        &mut self,
        area: Rect,
        presentation: ApprovalPresentation,
        theme: &TuiTheme,
        focused: bool,
        buf: &mut Buffer,
    ) -> Option<Rect> {
        let clipped = area.intersection(*buf.area());
        if clipped.width == 0 || clipped.height == 0 {
            return None;
        }
        let inner = match presentation {
            ApprovalPresentation::Pane => {
                fill_area(buf, clipped, theme.canvas_style());
                clipped
            }
            ApprovalPresentation::BlockingModal => {
                apply_backdrop_dim(OverlayKind::BlockingModal, clipped, buf);
                let desired_w = (clipped.width * 4 / 5).clamp(44, 104);
                let desired_h = if self.expanded {
                    (clipped.height * 4 / 5).clamp(14, 34)
                } else {
                    12.min(clipped.height.saturating_sub(2).max(4))
                };
                let outer = centered_popup_rect(clipped, desired_w, desired_h)?;
                fill_area(buf, outer, theme.elevated_style());
                let title = self
                    .current()
                    .map(|c| format!("Approval · {}", c.tool))
                    .unwrap_or_else(|| "Approvals".into());
                let item = PaneBorderItem {
                    rect: outer,
                    focused: true,
                    title: Some(title),
                };
                let bstyle = PaneBorderStyle {
                    config: PaneBordersConfig::Always,
                    outer_borders: true,
                    pane_gaps: false,
                    unicode: self.unicode,
                };
                render_pane_borders(outer, &[item], bstyle, theme, buf);
                Rect::new(
                    outer.x + 1,
                    outer.y + 1,
                    outer.width.saturating_sub(2),
                    outer.height.saturating_sub(2),
                )
            }
        };

        let Some(cur) = self.current().cloned() else {
            let msg = if self.background_pending_count > 0 {
                format!(
                    "No approvals in active project (+{} in other projects)",
                    self.background_pending_count
                )
            } else {
                "No pending approvals".into()
            };
            buf.set_stringn(
                inner.x + 1,
                inner.y,
                truncate_end(&msg, usize::from(inner.width.saturating_sub(1))),
                usize::from(inner.width),
                theme.dim_style(),
            );
            return Some(inner);
        };

        let options = Self::available_options(&cur);
        let cramped = inner.height < 10;
        let actions_height = match self.stage {
            ApprovalStage::Select if cramped => 1,
            ApprovalStage::Select => (options.len() as u16).saturating_add(2),
            ApprovalStage::ConfirmRemember | ApprovalStage::DenyFeedback => 1,
        };
        let stack = modal_stack_areas(
            inner,
            ModalStackSpec {
                header_height: if cur.stale_preview || cur.diff_truncated {
                    2
                } else {
                    1
                },
                footer_height: 1,
                actions_height,
                gap: 0,
            },
        );

        // Header: tool + correlation metadata + background project badge.
        let short_dig = &cur.preview_digest[..cur.preview_digest.len().min(10)];
        let mut hdr = format!(
            "{}  id:{} turn:{} call:{} sha:{short_dig}",
            cur.tool, cur.request_id, cur.turn_id, cur.call_id
        );
        if self.queue.len() > 1 {
            hdr.push_str(&format!(
                "  [{}/{}]",
                self.selected_index + 1,
                self.queue.len()
            ));
        }
        buf.set_stringn(
            stack.header.x,
            stack.header.y,
            truncate_end(&hdr, usize::from(stack.header.width)),
            usize::from(stack.header.width),
            Style::default()
                .fg(theme.adaptive().text_fg)
                .add_modifier(Modifier::BOLD),
        );
        if self.background_pending_count > 0 && stack.header.width > 20 {
            let badge = format!(" +{} other ", self.background_pending_count);
            let bw = UnicodeWidthStr::width(badge.as_str()) as u16;
            if bw < stack.header.width {
                buf.set_stringn(
                    stack.header.right() - bw,
                    stack.header.y,
                    badge,
                    usize::from(bw),
                    theme.badge_style(BadgeKind::Warn),
                );
            }
        }
        if cur.stale_preview && stack.header.height >= 2 {
            let warn = " STALE PREVIEW — Approve disabled; press R to refresh or n to deny ";
            let wtext = truncate_end(warn, usize::from(stack.header.width));
            buf.set_stringn(
                stack.header.x,
                stack.header.y + 1,
                wtext,
                usize::from(stack.header.width),
                theme.badge_style(BadgeKind::Error),
            );
        } else if cur.diff_truncated && stack.header.height >= 2 {
            let warn = " Preview truncated — review carefully before approving ";
            let wtext = truncate_end(warn, usize::from(stack.header.width));
            buf.set_stringn(
                stack.header.x,
                stack.header.y + 1,
                wtext,
                usize::from(stack.header.width),
                theme.badge_style(BadgeKind::Warn),
            );
        }

        // Scrollable diff/preview content area (collapsed when `v` hides diff).
        if self.expanded {
            self.render_preview_content(&cur, stack.content, theme, focused, buf);
        } else if stack.content.height > 0 {
            let line = cur
                .diff_summary()
                .unwrap_or_else(|| format!("{} {}", cur.tool, cur.summary));
            buf.set_stringn(
                stack.content.x,
                stack.content.y,
                truncate_end(&line, usize::from(stack.content.width)),
                usize::from(stack.content.width),
                Style::default().fg(theme.adaptive().text_fg),
            );
        }

        // Footer: stage prompt or compact diff/command summary.
        if let Some(footer) = stack.footer {
            match self.stage {
                ApprovalStage::ConfirmRemember => {
                    let msg = format!(
                        "Confirm remember grant for `{}`? (Enter/y confirm, Esc cancel)",
                        cur.tool
                    );
                    buf.set_stringn(
                        footer.x,
                        footer.y,
                        truncate_end(&msg, usize::from(footer.width)),
                        usize::from(footer.width),
                        theme.warn_style().add_modifier(Modifier::BOLD),
                    );
                }
                ApprovalStage::DenyFeedback => {
                    let msg = format!("Denial reason: {}_", self.feedback_buffer);
                    buf.set_stringn(
                        footer.x,
                        footer.y,
                        truncate_end(&msg, usize::from(footer.width)),
                        usize::from(footer.width),
                        Style::default().fg(theme.focus_accent_color()),
                    );
                }
                ApprovalStage::Select => {
                    let summary = cur.diff_summary().unwrap_or_else(|| cur.summary.clone());
                    let toggle = if self.expanded {
                        "v hide details"
                    } else {
                        "v show details"
                    };
                    let hint = format!("{summary} · {toggle}");
                    buf.set_stringn(
                        footer.x,
                        footer.y,
                        truncate_end(&hint, usize::from(footer.width)),
                        usize::from(footer.width),
                        theme.dim_style(),
                    );
                }
            }
        }

        // Claude-Code numbered choice list (default-deny cursor; stale hard-disables allow).
        if let Some(actions) = stack.actions {
            self.render_choices(&cur, &options, actions, cramped, theme, buf);
        }
        Some(inner)
    }

    fn render_choices(
        &self,
        cur: &ApprovalItem,
        options: &[ApprovalOption],
        actions: Rect,
        cramped: bool,
        theme: &TuiTheme,
        buf: &mut Buffer,
    ) {
        let w = usize::from(actions.width);
        if w == 0 || actions.height == 0 {
            return;
        }
        match self.stage {
            ApprovalStage::ConfirmRemember => {
                let txt = "Enter / y confirm permanent remember · Esc / n cancel";
                buf.set_stringn(
                    actions.x,
                    actions.y,
                    truncate_end(txt, w),
                    w,
                    theme.dim_style(),
                );
                return;
            }
            ApprovalStage::DenyFeedback => {
                let txt = "Type optional note for model · Enter deny · Esc back";
                buf.set_stringn(
                    actions.x,
                    actions.y,
                    truncate_end(txt, w),
                    w,
                    theme.dim_style(),
                );
                return;
            }
            ApprovalStage::Select => {}
        }
        let cursor = if self.unicode { "❯" } else { ">" };
        if cramped || actions.height < 3 {
            let line = options
                .iter()
                .enumerate()
                .map(|(i, opt)| {
                    let short = match opt {
                        ApprovalOption::ApproveOnce => "Yes [y]",
                        ApprovalOption::ApproveRemember => "Remember [r]",
                        ApprovalOption::Deny => "Deny [n/d]",
                        ApprovalOption::RefreshStale => "Refresh [R]",
                    };
                    let mark = if *opt == self.selected_option {
                        cursor
                    } else {
                        ""
                    };
                    format!("{mark}{}. {short}", i + 1)
                })
                .collect::<Vec<_>>()
                .join(" · ");
            buf.set_stringn(
                actions.x,
                actions.y,
                truncate_end(&line, w),
                w,
                theme.warn_style(),
            );
            return;
        }
        let prompt = if cur.stale_preview || !cur.can_approve() {
            "Stale preview — refresh or deny?"
        } else {
            "Do you want to proceed?"
        };
        let prompt_style = if cur.stale_preview || !cur.can_approve() {
            theme.error_style()
        } else {
            Style::default()
                .fg(theme.adaptive().text_fg)
                .add_modifier(Modifier::BOLD)
        };
        buf.set_stringn(
            actions.x,
            actions.y,
            truncate_end(prompt, w),
            w,
            prompt_style,
        );

        let mut y = actions.y.saturating_add(1);
        for (i, opt) in options.iter().enumerate() {
            if y >= actions.bottom() {
                break;
            }
            let selected = *opt == self.selected_option;
            let text = format!(
                "{} {}. {}",
                if selected { cursor } else { " " },
                i + 1,
                Self::choice_label(*opt, cur)
            );
            let st = if selected {
                theme.active_row_style()
            } else {
                Style::default().fg(theme.adaptive().text_fg)
            };
            if selected {
                for x in actions.x..actions.right() {
                    buf[(x, y)].set_symbol(" ").set_style(st);
                }
            }
            buf.set_stringn(actions.x, y, truncate_end(&text, w), w, st);
            y = y.saturating_add(1);
        }
        if y < actions.bottom() {
            let hint = if cur.stale_preview || !cur.can_approve() {
                "↑↓/1-2 choose · Enter confirm · Refresh [R] · Deny [n/d] · v details · Esc later"
            } else if cur.can_remember() {
                "↑↓/1-3 choose · Enter confirm · y approve · Remember [r] · Deny [n/d] · v details · Esc later"
            } else {
                "↑↓/1-2 choose · Enter confirm · y approve · Deny [n/d] · v details · Esc later"
            };
            buf.set_stringn(actions.x, y, truncate_end(hint, w), w, theme.dim_style());
        }
    }

    fn render_preview_content(
        &mut self,
        cur: &ApprovalItem,
        area: Rect,
        theme: &TuiTheme,
        focused: bool,
        buf: &mut Buffer,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let body = cur.diff_patch.as_deref().unwrap_or(&cur.summary);
        let text = if body.is_empty() {
            "(no diff preview)"
        } else {
            body
        };
        let gutter = scrollbar_gutter_width(true, false, area.width);
        let text_w = usize::from(area.width.saturating_sub(gutter).max(1));
        let vis = usize::from(area.height);
        let win = crate::render::render_plain_window(text, text_w, self.diff_scroll, vis);
        self.last_diff_rows = win.total_lines;
        self.last_diff_viewport = vis;
        self.diff_scroll = win.offset;

        for (i, line) in win.lines.iter().enumerate() {
            let y = area.y + i as u16;
            let raw: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let style = diff_line_style(&raw, theme);
            buf.set_stringn(area.x, y, &raw, text_w, style);
        }

        if gutter > 0 {
            let max_off = win.total_lines.saturating_sub(vis);
            let offset_from_bottom = max_off.saturating_sub(self.diff_scroll);
            let metrics =
                ScrollbarMetrics::compute(vis, win.total_lines, offset_from_bottom, area.height);
            let track = Rect::new(area.right() - 1, area.y, 1, area.height);
            render_slim_scrollbar(track, metrics.as_ref(), focused, theme, buf);
        }
    }
}

fn diff_line_style(line: &str, theme: &TuiTheme) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        theme.ok_style()
    } else if line.starts_with('-') && !line.starts_with("---") {
        theme.error_style()
    } else if line.starts_with("@@") {
        Style::default()
            .fg(theme.focus_accent_color())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.adaptive().text_fg)
    }
}

fn fill_area(buf: &mut Buffer, area: Rect, style: Style) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            buf[(x, y)].set_symbol(" ").set_style(style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    fn sample_item(stale: bool) -> ApprovalItem {
        ApprovalItem {
            request_id: "req-42".into(),
            turn_id: "turn-7".into(),
            call_id: "call-9".into(),
            tool: "edit".into(),
            side_effect: ToolSideEffect::WorkspaceWrite,
            origin: ToolOrigin::AgentTool,
            preview_digest: "a".repeat(64),
            stale_preview: stale,
            summary: "edit src/slash.rs".into(),
            diff_path: Some("src/slash.rs".into()),
            diff_patch: Some("@@ -1,2 +1,2 @@\n-old line\n+new line\n".into()),
            diff_truncated: false,
            diff_bytes: Some((10, 10)),
            project_label: Some("zenpi".into()),
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn default_deny_and_stale_preview_hard_disables_all_approve_actions() {
        let mut st = ApprovalInspectorState::new();
        st.push_item(sample_item(true));
        // Default selection is always Deny.
        assert_eq!(st.selected_option(), ApprovalOption::Deny);

        // Pressing 'y', 'a', 'r' while stale_preview == true MUST NEVER approve!
        assert_eq!(
            st.handle_key(key(KeyCode::Char('y'))),
            ApprovalUiAction::None
        );
        assert_eq!(
            st.handle_key(key(KeyCode::Char('a'))),
            ApprovalUiAction::None
        );
        assert_eq!(
            st.handle_key(key(KeyCode::Char('r'))),
            ApprovalUiAction::None
        );

        // Cycling options only reaches Deny and RefreshStale (never ApproveOnce/ApproveRemember).
        let _ = st.handle_key(key(KeyCode::Right));
        assert!(matches!(
            st.selected_option(),
            ApprovalOption::Deny | ApprovalOption::RefreshStale
        ));
        // Pressing R requests stale refresh explicitly.
        assert_eq!(
            st.handle_key(key(KeyCode::Char('R'))),
            ApprovalUiAction::RefreshStale {
                request_id: "req-42".into()
            }
        );

        // Digest verification drift automatically flips stale_preview = true.
        let mut fresh = sample_item(false);
        assert!(!fresh.verify_digest("wrong_digest"));
        assert!(fresh.stale_preview);
    }

    #[test]
    fn remember_requires_explicit_second_confirm_and_deny_supports_feedback() {
        let mut st = ApprovalInspectorState::new();
        st.push_item(sample_item(false));
        st.set_background_pending_count(2);

        // Step 1: 'r' enters ConfirmRemember without approving yet.
        assert_eq!(
            st.handle_key(key(KeyCode::Char('r'))),
            ApprovalUiAction::None
        );
        assert_eq!(st.stage(), ApprovalStage::ConfirmRemember);
        // Step 2: Enter confirms ApproveRemember.
        let act = st.handle_key(key(KeyCode::Enter));
        assert!(matches!(act, ApprovalUiAction::ApproveRemember { .. }));
        assert!(act.to_approval_response().unwrap().remember);
        assert!(act.to_bridge_reply().unwrap().remember);

        // Denial feedback stage captures typed operator feedback.
        assert_eq!(
            st.handle_key(key(KeyCode::Char('d'))),
            ApprovalUiAction::None
        );
        assert_eq!(st.stage(), ApprovalStage::DenyFeedback);
        for ch in "use safe helper".chars() {
            st.handle_key(key(KeyCode::Char(ch)));
        }
        let denied = st.handle_key(key(KeyCode::Enter));
        assert_eq!(
            denied,
            ApprovalUiAction::Deny {
                request_id: "req-42".into(),
                turn_id: "turn-7".into(),
                call_id: "call-9".into(),
                preview_digest: "a".repeat(64),
                feedback: Some("use safe helper".into()),
            }
        );

        // Renders cleanly in both Pane and BlockingModal (with DIM backdrop + bg badge).
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let area = Rect::new(0, 0, 90, 24);
        let mut modal_buf = Buffer::empty(area);
        st.render(
            area,
            ApprovalPresentation::BlockingModal,
            &theme,
            true,
            &mut modal_buf,
        );
        assert!(modal_buf[(0, 0)].modifier.contains(Modifier::DIM));
        let txt: String = (0..24)
            .map(|y| {
                (0..90)
                    .map(|x| modal_buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(txt.contains("+2 other"));
        assert!(txt.contains("+new line"));
    }
}
