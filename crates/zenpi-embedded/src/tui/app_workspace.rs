//! Workspace/project/subtab delegation, layout bridge, PTY helpers, and bounded
//! file-completion / OSC-52 clipboard utilities for [`TuiState`] (`ZPT-009`).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::approval::ApprovalMode;
use crate::pty_shell::PtyShell;
use crate::synergy::bento::{LayoutModel, PageViewMode, PaneCapabilities, PaneId, TabId};
use crate::tui::approvals::{ApprovalInspectorState, ApprovalItem};
use crate::tui::bento::BentoSlotRecord;
use crate::tui::composer::BusyState;
use crate::tui::navigator::{NavigatorEntry, NavigatorEntryKind, NavigatorMode, NavigatorState};
use crate::tui::overlay::{ToastAnchor, ToastItem, ToastTone};
use crate::tui::panes::{live_filter_for_preset, preset_live_panes};
use crate::tui::theme::Attention;
use crate::tui::workspace::{
    ProjectIntent, ProjectSavedDraft, ProjectSessionCursor, ProjectTabMetadata, SubTab,
    inline_token,
};

use crate::tui::app::{MAX_MESSAGE_BYTES, TuiEffect, TuiScheduledInput, TuiState};

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;
/// Dedicated notification ID for ephemeral `set_status` toasts (never stacks duplicates).
pub const STATUS_TOAST_ID: u64 = u64::MAX;
/// Auto-expiry TTL for ephemeral status toasts (`ZPT-010`, zero permanent footer).
pub const STATUS_TOAST_TTL: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalEditToken {
    pub(crate) id: u64,
    pub(crate) project: String,
    pub(crate) epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCompletionQuery {
    pub root: PathBuf,
    pub input: String,
    pub prefix: String,
    pub path: String,
    pub raw_selection: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCompletion {
    pub input: String,
    pub source: String,
    pub directory: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCompletionScan {
    Complete,
    EntryLimit,
    TimeLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCompletionResult {
    pub entries: Vec<FileCompletion>,
    pub scan: FileCompletionScan,
    pub display_limited: bool,
}

/// Bounded project-scoped file completion worker function (runs off UI thread).
pub fn complete_file_query(
    query: &FileCompletionQuery,
    cancelled: impl Fn() -> bool,
) -> Result<FileCompletionResult, String> {
    use std::path::{Component, Path};
    if query.path.len() > 4096 || query.path.chars().any(char::is_control) {
        return Err("Invalid completion path".into());
    }
    let relative = Path::new(&query.path);
    if relative.is_absolute()
        || relative.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err("File completion stays inside the selected project".into());
    }
    let (parent, needle) = query
        .path
        .rsplit_once('/')
        .unwrap_or(("", query.path.as_str()));
    let mut dir = query.root.clone();
    for component in Path::new(parent).components() {
        if let Component::Normal(part) = component {
            dir.push(part);
            let meta = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("Completion directory must be a real project directory".into());
            }
        }
    }
    if cancelled() {
        return Err("File completion cancelled".into());
    }
    let start = Instant::now();
    let (mut entries, mut scanned, mut scan) = (Vec::new(), 0usize, FileCompletionScan::Complete);
    for entry in std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .take(2048)
    {
        if cancelled() {
            return Err("File completion cancelled".into());
        }
        if start.elapsed() > Duration::from_millis(150) {
            scan = FileCompletionScan::TimeLimit;
            break;
        }
        scanned += 1;
        let entry = entry.map_err(|e| e.to_string())?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(needle) || name.chars().any(char::is_control) {
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_symlink() || !(kind.is_file() || kind.is_dir()) {
            continue;
        }
        let sep = if parent.is_empty() { "" } else { "/" };
        let slash = if kind.is_dir() { "/" } else { "" };
        let path = format!("{parent}{sep}{name}{slash}");
        let token = if query.raw_selection {
            path.clone()
        } else {
            format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
        };
        entries.push(FileCompletion {
            input: format!("{}{}", query.prefix, token),
            source: query.root.join(&path).display().to_string(),
            directory: kind.is_dir(),
        });
    }
    if scan == FileCompletionScan::Complete && scanned == 2048 {
        scan = FileCompletionScan::EntryLimit;
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.input.cmp(&b.input))
    });
    let display_limited = entries.len() > 128;
    entries.truncate(128);
    Ok(FileCompletionResult {
        entries,
        scan,
        display_limited,
    })
}

/// Sanitize raw terminal paste / draft text (`\r\n`/`\r` -> `\n`, `\t` -> 4 spaces, control -> `?`).
pub fn sanitize_composer_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => out.push('?'),
            c => out.push(c),
        }
    }
    out
}

/// Encode an explicit user copy request as OSC-52 (base64 prevents control injection).
pub fn terminal_clipboard_sequence(text: &str) -> Result<String, String> {
    use base64::Engine;
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err("Selection exceeds 64 KiB; choose a smaller block".into());
    }
    Ok(format!(
        "\x1b]52;c;{}\x07",
        base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
    ))
}

impl TuiState {
    /// Whether the active project currently has an approval awaiting user decision.
    pub fn approval_waiting(&self) -> bool {
        !self.approvals.queue().is_empty()
    }

    /// Keep the composer busy indicator aligned with `self.busy` and pending approvals:
    /// when waiting on an approval, replace the `thinking` spinner with a calm waiting indicator.
    pub(crate) fn sync_composer_busy(&mut self) {
        if !self.approvals.queue().is_empty() {
            self.composer.set_busy(Some(BusyState::waiting_approval()));
        } else if self.busy {
            let secs = self
                .busy_since
                .get_or_insert_with(Instant::now)
                .elapsed()
                .as_secs();
            self.composer.set_busy(Some(BusyState::thinking(secs)));
        } else {
            self.composer.set_busy(None);
        }
    }

    /// Surface non-empty/non-`"Ready"` status messages via an ephemeral `ToastStack` entry
    /// (ZERO permanent bottom footer row).
    pub(crate) fn sync_status_toast(&mut self) {
        let trimmed = self.status.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ready") {
            self.toasts.remove_notification(STATUS_TOAST_ID);
            self.status_toast_expires = None;
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        let tone = if lower.contains("fail")
            || lower.contains("error")
            || lower.contains("abort")
            || lower.contains("reject")
            || lower.contains("unavailable")
            || lower.contains("exceeds")
            || lower.contains("refused")
            || lower.contains("blocked")
        {
            ToastTone::Error
        } else if lower.contains("approval")
            || lower.contains("interrupt")
            || lower.contains("warn")
            || lower.contains("stale")
            || lower.contains("decision")
            || lower.contains("wait")
            || lower.contains("reconnect")
            || lower.contains("busy")
        {
            ToastTone::Warn
        } else if lower.contains("ready")
            || lower.contains("copied")
            || lower.contains("applied")
            || lower.contains("attached")
            || lower.contains("saved")
        {
            ToastTone::Success
        } else {
            ToastTone::Info
        };
        self.toasts.upsert_notification(ToastItem {
            id: STATUS_TOAST_ID,
            message: trimmed.to_owned(),
            tone,
            anchor: ToastAnchor::TopRight,
            bordered: false,
        });
        self.status_toast_expires = Some(Instant::now() + STATUS_TOAST_TTL);
    }

    /// Expire ephemeral status toasts once their TTL elapses without forcing idle redraws.
    pub fn poll_ephemeral_toasts(&mut self, now: Instant) -> bool {
        let Some(expires) = self.status_toast_expires else {
            return false;
        };
        if now < expires {
            return false;
        }
        self.status_toast_expires = None;
        let removed = self.toasts.remove_notification(STATUS_TOAST_ID);
        if removed {
            self.dirty = true;
        }
        removed
    }

    pub fn open_navigator(&mut self, mode: NavigatorMode) {
        let base_dir = self.workspace.project_cwd();
        let mut entries = Vec::new();
        for (idx, ws_id) in self.workspace.project_tabs.iter().enumerate() {
            let cwd = self
                .workspace
                .project_metadata
                .get(ws_id)
                .map(|m| m.cwd.clone())
                .unwrap_or_default();
            let att = if self.project_approval_count(idx) > 0 {
                Attention::Blocked
            } else {
                Attention::IdleSeen
            };
            entries.push(NavigatorEntry {
                kind: NavigatorEntryKind::Workspace {
                    workspace_id: ws_id.clone(),
                    is_worktree: false,
                },
                title: self.workspace.project_label(idx),
                subtitle: cwd,
                attention: Some(att),
            });
            for (sidx, sub) in self
                .workspace
                .subtabs_for(ws_id)
                .into_iter()
                .enumerate()
                .skip(1)
            {
                entries.push(NavigatorEntry {
                    kind: NavigatorEntryKind::Page {
                        workspace_id: ws_id.clone(),
                        page_id: format!("subtab-{sidx}"),
                    },
                    title: sub.name,
                    subtitle: sub.root,
                    attention: Some(Attention::IdleSeen),
                });
            }
        }
        for ag in &self.shell.dashboard.snapshot().agents {
            entries.push(NavigatorEntry {
                kind: NavigatorEntryKind::Agent {
                    agent_id: ag.id.clone(),
                    headless: matches!(
                        ag.runtime_mode,
                        crate::synergy::agent_graph::AgentRuntimeMode::Headless
                    ),
                },
                title: ag.label.clone(),
                subtitle: format!("{} · {}", ag.host, ag.summary),
                attention: Some(self.shell.dashboard.agent_attention(&ag.id)),
            });
        }
        let mut nav = NavigatorState::new(entries, base_dir);
        nav.set_mode(mode);
        self.navigator = Some(nav);
        self.dirty = true;
    }

    // --- External Editor Token ---

    pub fn begin_external_edit(&mut self) -> Result<ExternalEditToken, String> {
        if self.active_edit_token.is_some() {
            return Err("External editor is already active".into());
        }
        let id = self.next_edit_token;
        self.next_edit_token = self.next_edit_token.saturating_add(1);
        let token = ExternalEditToken {
            id,
            project: self.active_project().to_owned(),
            epoch: self.draft_epoch,
        };
        self.active_edit_token = Some(token.clone());
        Ok(token)
    }

    pub fn finish_external_edit(
        &mut self,
        token: ExternalEditToken,
        result: Result<String, String>,
    ) -> Result<bool, String> {
        let active = self
            .active_edit_token
            .take()
            .ok_or_else(|| "No active external editor session".to_owned())?;
        if active != token {
            return Err("External editor token mismatch".into());
        }
        let text = result?;
        if text.len() > MAX_MESSAGE_BYTES {
            return Err("Editor result exceeds 256 KiB".into());
        }
        if self.active_project() != token.project || self.draft_epoch != token.epoch {
            return Err("External edit not applied: draft changed; current draft retained".into());
        }
        let changed = self.input() != text;
        if changed {
            self.set_input(text);
        }
        Ok(changed)
    }

    /// Forward a single key event through the contextual router.
    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> crate::tui::app::TuiAction {
        self.handle_event(crossterm::event::Event::Key(key))
    }

    /// Forward a single mouse event through strict Z-order dispatch.
    pub fn handle_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
    ) -> crate::tui::app::TuiAction {
        self.handle_event(crossterm::event::Event::Mouse(mouse))
    }

    pub fn approval_reject_message(&self, request_id: &str) -> Option<String> {
        self.last_approval_feedback
            .as_ref()
            .filter(|(id, _)| id == request_id)
            .map(|(_, msg)| msg.clone())
    }

    // --- Workspace / Project / Subtab delegation ---

    pub fn project_tabs(&self) -> &[String] {
        &self.workspace.project_tabs
    }
    pub fn project_tab_count(&self) -> usize {
        self.workspace.project_tabs.len()
    }
    pub fn project_index(&self, name: &str) -> Option<usize> {
        self.workspace.project_index(name)
    }
    pub fn active_project(&self) -> &str {
        self.workspace.active_project()
    }
    pub fn active_project_index(&self) -> usize {
        self.workspace.active_project
    }
    pub fn project_cwd(&self) -> PathBuf {
        self.workspace.project_cwd()
    }
    pub fn project_label(&self, index: usize) -> String {
        self.workspace.project_label(index)
    }
    pub fn project_navigation_model() -> &'static str {
        "top-level tabs are projects; Chat, Files, Approvals, Sessions, Terminal, and Dashboard live inside the active project workspace"
    }

    pub fn open_project_tab(&mut self, name: impl Into<String>) -> bool {
        let prev = self.active_project().to_owned();
        self.save_active_project_draft(&prev);
        let ok = self.workspace.open_project_tab(name.into());
        if ok {
            let next = self.active_project().to_owned();
            self.load_active_project_draft(&next);
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }

    pub fn select_project_tab(&mut self, index: usize) -> bool {
        if index >= self.workspace.project_tabs.len() {
            return false;
        }
        if index == self.workspace.active_project {
            return true;
        }
        let prev = self.active_project().to_owned();
        self.save_active_project_draft(&prev);
        self.workspace.active_project = index;
        let next = self.active_project().to_owned();
        self.load_active_project_draft(&next);
        self.sync_synergy_chrome();
        self.dirty = true;
        true
    }

    pub fn close_project_tab(&mut self, name: &str) -> bool {
        let was_active = self.active_project() == name;
        let ok = self.workspace.close_project_tab(name);
        if ok {
            self.project_approvals.remove(name);
            self.composer.remove_project(name);
            if was_active {
                let next = self.active_project().to_owned();
                self.load_active_project_draft(&next);
            }
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }

    pub fn move_project_tab(&mut self, name: &str, target: usize) -> bool {
        let ok = self.workspace.move_project_tab(name, target);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }

    pub fn rename_project_tab(&mut self, old: &str, new_name: impl Into<String>) -> bool {
        let new_id = new_name.into();
        let ok = self.workspace.rename_project_tab(old, new_id.clone());
        if ok {
            if let Some(reqs) = self.project_approvals.remove(old) {
                self.project_approvals.insert(new_id, reqs);
            }
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }

    pub fn rename_project_display(&mut self, index: usize, name: &str) -> bool {
        let ok = self.workspace.rename_project_display(index, name);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }

    pub fn style_project_tab(&mut self, name: &str, style: &str) -> bool {
        let ok = self.workspace.style_project_tab(name, style);
        if ok {
            self.dirty = true;
        }
        ok
    }

    pub fn project_metadata(&self, name: &str) -> Option<&ProjectTabMetadata> {
        self.workspace.project_metadata.get(name)
    }
    pub fn set_project_metadata(&mut self, name: impl Into<String>, metadata: ProjectTabMetadata) {
        self.workspace
            .project_metadata
            .insert(name.into(), metadata);
        self.workspace.checkpoint_dirty = true;
        self.dirty = true;
    }
    pub fn set_active_project_metadata(&mut self, metadata: ProjectTabMetadata) {
        self.set_project_metadata(self.active_project().to_owned(), metadata);
    }
    pub fn set_project_approval_mode(&mut self, mode: ApprovalMode) {
        let key = self.active_project().to_owned();
        self.workspace
            .project_metadata
            .entry(key)
            .or_default()
            .approval_mode = mode;
        self.workspace.checkpoint_dirty = true;
        self.dirty = true;
    }
    pub fn set_project_session_cursor(
        &mut self,
        project: impl Into<String>,
        session_id: &str,
        next_sequence: u64,
    ) {
        self.workspace.project_session_cursors.insert(
            project.into(),
            ProjectSessionCursor {
                session_id: session_id.to_owned(),
                next_sequence,
            },
        );
    }
    pub fn project_session_cursor(&self, name: &str) -> Option<(&str, u64)> {
        self.workspace
            .project_session_cursors
            .get(name)
            .map(|c| (c.session_id.as_str(), c.next_sequence))
    }

    pub fn subtabs(&self) -> Vec<SubTab> {
        self.workspace.subtabs_for(self.active_project())
    }
    pub fn active_subtab(&self) -> usize {
        self.workspace.active_subtab_index(self.active_project())
    }
    pub fn subtab_select(&mut self, index: usize) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.subtab_select(&p, index);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }
    pub fn subtab_add_in_place(&mut self, name: Option<String>) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.subtab_add_in_place(&p, name);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }
    pub fn subtab_add_worktree(&mut self, name: Option<String>) -> Result<String, String> {
        if self.is_busy() {
            return Err("worktree operation refused while busy".into());
        }
        let p = self.active_project().to_owned();
        let label = self.workspace.subtab_add_worktree(&p, name)?;
        self.sync_synergy_chrome();
        self.dirty = true;
        Ok(label)
    }
    pub fn subtab_close(&mut self, index: usize) -> bool {
        if self.is_busy() {
            self.set_status("worktree close refused while busy");
            return false;
        }
        let p = self.active_project().to_owned();
        match self.workspace.subtab_close(&p, index) {
            Ok(()) => {
                self.sync_synergy_chrome();
                self.dirty = true;
                true
            }
            Err(err) => {
                self.set_status(format!("worktree close refused: {err}"));
                false
            }
        }
    }
    pub fn set_subtab_concurrency(&mut self, index: usize, value: u16) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.set_subtab_concurrency(&p, index, value);
        if ok {
            self.dirty = true;
        }
        ok
    }
    pub fn worker_concurrency(&self) -> u16 {
        let tabs = self.subtabs();
        tabs.get(self.active_subtab())
            .map_or(1, |t| t.concurrency.max(1))
    }
    pub fn active_subtab_root(&self) -> String {
        self.workspace
            .active_subtab_root_path(self.active_project())
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }
    pub fn slash_choices(&self) -> Vec<String> {
        if !self.palette.is_open() {
            return Vec::new();
        }
        self.palette
            .items()
            .iter()
            .map(|it| it.insert_text.clone())
            .collect()
    }
    pub fn command_available(&self, command: &str) -> bool {
        let trimmed = command.trim();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return false;
        };
        let head = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if head.is_empty()
            || crate::slash::RETIRED_COMMANDS
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&head))
        {
            return false;
        }
        if !self.is_busy() {
            return true;
        }
        matches!(
            head.as_str(),
            "diff"
                | "cancel"
                | "reload"
                | "help"
                | "status"
                | "history"
                | "clear"
                | "dashboard"
                | "dag"
                | "trajectory"
                | "exit"
                | "quit"
                | "resources"
        )
    }
    pub fn subtab_move(&mut self, index: usize, target: usize) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.subtab_move(&p, index, target);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }
    pub fn subtab_rename(&mut self, index: usize, name: &str) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.subtab_rename(&p, index, name);
        if ok {
            self.sync_synergy_chrome();
            self.dirty = true;
        }
        ok
    }
    pub fn subtab_concurrency(&mut self, index: usize, delta: isize) -> bool {
        let p = self.active_project().to_owned();
        let ok = self.workspace.subtab_concurrency(&p, index, delta);
        if ok {
            self.dirty = true;
        }
        ok
    }

    pub fn initialize_project_workspace(
        &mut self,
        agent: &crate::core::Agent,
    ) -> Result<(), String> {
        let cwd = agent
            .attachment_workspace_root()
            .unwrap_or_else(|| std::path::Path::new(&agent.session().header().cwd))
            .to_path_buf();
        let (ws, _) = crate::project_workspace::ProjectWorkspace::default()
            .with_directory(Some(&cwd), &cwd)
            .map_err(|e| e.to_string())?;
        let active_id = ws
            .active()
            .ok_or("no active project")?
            .id()
            .as_str()
            .to_owned();
        if self.workspace.project_workspace.is_none() {
            if self.workspace.project_tabs.len() == 1 && self.workspace.project_tabs[0] == "default"
            {
                self.rename_project_tab("default", active_id);
            } else if self.project_index(&active_id).is_none() {
                self.open_project_tab(active_id);
            }
            self.workspace.project_workspace = Some(ws);
            self.set_active_project_metadata(ProjectTabMetadata::from_session(agent.session()));
        }
        self.sync_synergy_chrome();
        Ok(())
    }

    pub fn take_project_intent(&mut self) -> Option<ProjectIntent> {
        self.pending_project_intent.take()
    }

    pub fn project_checkpoint(&self) -> serde_json::Value {
        let scheduled = serde_json::to_value(&self.scheduled_inputs).unwrap_or_default();
        let (draft_input, draft_cursor) = self.composer.persisted_draft();
        self.workspace.checkpoint_json(
            draft_input,
            draft_cursor,
            self.transcript.offset_from_bottom(),
            !self.transcript.show_reasoning(),
            &self.workspace_layout,
            &scheduled,
        )
    }

    pub fn restore_project_checkpoint(&mut self, value: &serde_json::Value) -> bool {
        let Some((input, cursor, folded)) = self.workspace.restore_checkpoint(value) else {
            return false;
        };
        self.scheduled_inputs = value
            .get("scheduled_inputs")
            .and_then(|v| serde_json::from_value::<Vec<TuiScheduledInput>>(v.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|mut e| {
                e.interrupted = true;
                e
            })
            .collect();
        let active = self.active_project().to_owned();
        self.composer.switch_project(&active);
        self.composer.set_text_and_cursor(input, cursor);
        if let Some(layout) = self
            .workspace
            .drafts
            .get(&active)
            .and_then(|d| d.layout.clone())
        {
            self.workspace_layout = layout.clone();
            self.workspace_layouts.insert(layout.tab, layout);
        } else {
            self.workspace_layout = LayoutModel::new(TabId::Project);
        }
        if self.transcript.show_reasoning() == folded {
            let _ = self.transcript.toggle_reasoning();
        }
        self.draft_epoch = self.draft_epoch.saturating_add(1);
        self.sync_synergy_chrome();
        self.dirty = true;
        true
    }

    pub fn project_checkpoint_dirty(&self) -> bool {
        self.workspace.checkpoint_dirty
    }
    pub fn clear_project_checkpoint_dirty(&mut self) {
        self.workspace.checkpoint_dirty = false;
    }
    pub(crate) fn checkpoint_result(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.clear_project_checkpoint_dirty();
                self.workspace.checkpoint_error = None;
            }
            Err(err) => {
                self.workspace.checkpoint_error = Some(inline_token(&err, 160));
                self.dirty = true;
            }
        }
    }

    // --- Layout & Pane command bridge ---

    pub fn workspace_tab(&self) -> TabId {
        self.workspace_layout.tab
    }
    pub fn active_project_workspace(&self) -> &LayoutModel {
        &self.workspace_layout
    }
    pub fn workspace_layout(&self) -> &LayoutModel {
        &self.workspace_layout
    }
    pub fn workspace_layout_states(&self) -> Vec<LayoutModel> {
        self.workspace_layouts.values().cloned().collect()
    }
    pub fn restore_workspace_layouts<I: IntoIterator<Item = LayoutModel>>(&mut self, layouts: I) {
        for model in layouts {
            if model.tab == self.workspace_layout.tab {
                self.workspace_layout = model.clone();
            }
            self.workspace_layouts.insert(model.tab, model);
        }
        self.dirty = true;
    }
    pub fn layout_dirty(&self) -> bool {
        self.layout_dirty
    }
    pub fn clear_layout_dirty(&mut self) {
        self.layout_dirty = false;
    }
    pub fn layout_reset_tabs(&self) -> Vec<TabId> {
        self.layout_reset_tabs.clone()
    }
    pub fn clear_layout_reset_tabs(&mut self) {
        self.layout_reset_tabs.clear();
    }
    pub fn request_layout_save(&mut self) {
        self.layout_dirty = true;
        self.push_effect(TuiEffect::SaveLayout);
    }
    pub fn workspace_viewport(&self) -> (u16, u16) {
        self.last_viewport
    }

    pub fn set_workspace_tab(&mut self, tab: TabId) {
        let prev = self.workspace_layout.tab;
        self.workspace_layouts
            .insert(prev, self.workspace_layout.clone());
        self.workspace_layout = self
            .workspace_layouts
            .entry(tab)
            .or_insert_with(|| LayoutModel::new(tab))
            .clone();
        let caps = PaneCapabilities {
            browser: false,
            terminal: true,
        };
        for &(pane_id, kind) in preset_live_panes(tab) {
            self.panes.register(pane_id.as_str(), kind);
            self.shell
                .bento
                .register_slot(BentoSlotRecord::new(pane_id.as_str(), kind.title()));
        }
        self.shell
            .bento
            .set_live_filter(Some(live_filter_for_preset(tab, caps)));
        self.shell.set_preset_kind(tab);
        self.shell.switch_mode(PageViewMode::Preset);
        self.dirty = true;
    }

    pub fn reset_workspace_layout(&mut self) {
        let tab = self.workspace_layout.tab;
        self.workspace_layout = LayoutModel::new(tab);
        self.workspace_layouts
            .insert(tab, self.workspace_layout.clone());
        if !self.layout_reset_tabs.contains(&tab) {
            self.layout_reset_tabs.push(tab);
        }
        self.layout_dirty = true;
        self.dirty = true;
    }

    pub fn focus_next_workspace_pane(&mut self) -> Option<PaneId> {
        let (w, h) = self.last_viewport;
        let next = self.workspace_layout.focus_next(w, h);
        if next.is_some() {
            self.layout_dirty = true;
            self.dirty = true;
        }
        next
    }

    pub fn adjust_workspace_split(&mut self, dir: crate::synergy::bento::FocusDirection) -> bool {
        let (w, h) = self.last_viewport;
        let ok = self.workspace_layout.adjust_focused_split(dir, w, h);
        if ok {
            self.layout_dirty = true;
            self.dirty = true;
        }
        ok
    }

    pub fn focus_workspace_pane(&mut self, pane: PaneId) -> bool {
        let (w, h) = self.last_viewport;
        if !self.workspace_layout.focusable_panes(w, h).contains(&pane) {
            return false;
        }
        self.workspace_layout.set_focused(Some(pane));
        if let Some(kind) = self.panes.kind_of(pane.as_str()) {
            let slot = kind.canonical_slot_id();
            if self.shell.bento.freeform.slots().iter().any(|s| s == slot) {
                let _ = self.shell.bento.freeform.set_focus(slot);
            }
        }
        self.dirty = true;
        true
    }

    pub fn set_workspace_pane_collapsed(&mut self, pane: PaneId, collapsed: bool) -> bool {
        let was = self.workspace_layout.collapsed.contains(&pane);
        self.workspace_layout.set_collapsed(pane, collapsed);
        if was != self.workspace_layout.collapsed.contains(&pane) {
            self.layout_dirty = true;
            self.dirty = true;
            return true;
        }
        false
    }

    pub fn toggle_workspace_pane(&mut self, pane: PaneId) -> Option<bool> {
        let (w, h) = self.last_viewport;
        let snap = self.workspace_layout.compute(w, h);
        let available = snap
            .pane(pane)
            .is_some_and(|p| p.visibility != crate::synergy::bento::Visibility::Unavailable);
        if !available {
            return None;
        }
        let next = self.workspace_layout.toggle_collapsed(pane);
        self.layout_dirty = true;
        self.dirty = true;
        Some(next)
    }

    pub fn workspace_layout_summary(&self) -> serde_json::Value {
        let (w, h) = self.last_viewport;
        let snap = self.workspace_layout.compute(w, h);
        serde_json::json!({
            "mode": self.shell.mode(), "preset": self.shell.preset_kind().as_str(),
            "tab": self.workspace_layout.tab, "ratios": self.workspace_layout.ratios,
            "focused": self.workspace_layout.focused, "collapsed": self.workspace_layout.collapsed,
            "breakpoint": snap.breakpoint,
            "visible_panes": snap.visible_panes().map(|p| p.id).collect::<Vec<_>>(),
            "layout_dirty": self.layout_dirty,
        })
    }

    // --- PTY & Remote Terminal ---

    pub fn has_shell(&self) -> bool {
        self.pty_shell.as_ref().is_some_and(PtyShell::is_running)
    }

    pub fn pump_shell(&mut self) {
        if let Some(shell) = self.pty_shell.as_mut()
            && shell.pump()
        {
            self.dirty = true;
            #[cfg(feature = "remote")]
            if let Some((_, session_id)) = self.pty_scope.as_ref() {
                crate::remote::wakeup::notify(session_id);
            }
        }
    }

    #[cfg(feature = "remote")]
    pub(crate) fn remote_terminal(
        &self,
        pool: &crate::project_workspace::ProjectOwnerPool,
        project: &str,
    ) -> Option<serde_json::Value> {
        let shell = self.pty_shell.as_ref()?;
        let (scoped_proj, scoped_sess) = self.pty_scope.as_ref()?;
        let ctx = pool.context(project)?;
        if scoped_proj != project || scoped_sess != &ctx.session_id {
            return None;
        }
        let subtabs = pool.subtab_state(project).ok()?;
        let active_sub = subtabs.tabs.iter().find(|t| t.id == subtabs.active_id)?;
        if shell.cwd().canonicalize().ok()? != active_sub.root.canonicalize().ok()? {
            return None;
        }
        let (rows, cols) = shell.size().ok()?;
        Some(serde_json::json!({
            "terminal_id": shell.instance_id(), "subtab_id": subtabs.active_id,
            "subtab_revision": subtabs.revision, "running": shell.is_running(),
            "size": { "rows": rows, "cols": cols }, "text": shell.remote_content(64),
        }))
    }

    // --- Draft swap helpers ---

    fn save_active_project_draft(&mut self, project: &str) {
        let w = self.transcript.last_wrap_width();
        self.transcript.ensure_layout(w, self.shell.theme());
        self.workspace.drafts.insert(
            project.to_owned(),
            ProjectSavedDraft {
                input: self.composer.text().to_owned(),
                cursor: self.composer.cursor_byte(),
                messages: self.messages.clone(),
                scroll: self.transcript.offset_from_bottom(),
                busy: self.busy,
                status: self.status.clone(),
                reasoning_folded: !self.transcript.show_reasoning(),
                session_snapshot: self.session_snapshot.clone(),
                layout: Some(self.workspace_layout.clone()),
                presets: self.workspace_layouts.clone(),
            },
        );
    }

    fn load_active_project_draft(&mut self, project: &str) {
        self.composer.switch_project(project);
        let draft = self
            .workspace
            .drafts
            .get(project)
            .cloned()
            .unwrap_or_default();
        if self.composer.text().is_empty() && !draft.input.is_empty() {
            self.composer
                .set_text_and_cursor(draft.input.clone(), draft.cursor);
        }
        self.messages = draft.messages;
        self.transcript.clear();
        for msg in &self.messages {
            let _ = self
                .transcript
                .push_message(msg.role.to_transcript_role(), msg.text.clone());
        }
        self.transcript.set_offset_from_bottom(draft.scroll);
        if self.transcript.show_reasoning() == draft.reasoning_folded {
            let _ = self.transcript.toggle_reasoning();
        }
        self.busy = draft.busy;
        self.status = if draft.status.is_empty() {
            "Ready".into()
        } else {
            draft.status
        };
        self.session_snapshot = draft.session_snapshot;
        if let Some(layout) = draft.layout {
            self.workspace_layout = layout;
        }
        if !draft.presets.is_empty() {
            self.workspace_layouts = draft.presets;
        }
        self.approvals = ApprovalInspectorState::new();
        if let Some(reqs) = self.project_approvals.get(project) {
            for r in reqs {
                self.approvals
                    .push_item(ApprovalItem::from_request(r, Some(project.to_owned())));
            }
        }
        self.refresh_background_approval_count();
        self.sync_composer_busy();
        self.sync_status_toast();
    }
}
