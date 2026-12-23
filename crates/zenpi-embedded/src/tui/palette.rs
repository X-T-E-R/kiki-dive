//! Unified slash command palette + `@` workspace file completion popover.
//!
//! Anchored cleanly above the Chat composer, rendered non-dimmed via
//! [`OverlayKind::ContextMenu`], with a slim right-edge scrollbar. Consumes
//! [`crate::slash::COMMAND_SPECS`] plus skill/template resources and strictly
//! filters out every command listed in [`crate::slash::RETIRED_COMMANDS`].

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::resource_loader::{ResourceKind, ResourceSnapshot};
use crate::slash::{COMMAND_SPECS, RETIRED_COMMANDS};
use crate::tui::cells::{
    PaneBorderItem, PaneBorderStyle, PaneBordersConfig, ScrollbarMetrics, render_pane_borders,
    render_slim_scrollbar, truncate_end,
};
use crate::tui::overlay::{OverlayKind, apply_backdrop_dim};
use crate::tui::theme::{BadgeKind, TuiTheme};

pub const MAX_PALETTE_VISIBLE_ROWS: u16 = 8;

/// Palette mode: `/` slash commands & resources vs `@` workspace file paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaletteMode {
    Slash,
    AtFile,
}

/// Kind tag for a completion candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaletteItemKind {
    Command,
    Skill,
    Template,
    File,
}

impl PaletteItemKind {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Command => "cmd",
            Self::Skill => "skill",
            Self::Template => "tmpl",
            Self::File => "file",
        }
    }
}

/// Dynamic skill or prompt template registered for slash completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteResourceEntry {
    pub name: String,
    pub description: String,
    pub kind: ResourceKind,
}

/// One ranked completion row displayed by the popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub kind: PaletteItemKind,
    pub label: String,
    pub insert_text: String,
    pub detail: String,
}

/// Typed action emitted when the user navigates or accepts a palette item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    None,
    Insert(String),
    Submit(String),
    Dismiss,
}

/// Unified `/` command + `@` file completion popover state.
#[derive(Clone, Debug)]
pub struct PaletteState {
    open: bool,
    mode: PaletteMode,
    query: String,
    resources: Vec<PaletteResourceEntry>,
    workspace_files: Vec<String>,
    items: Vec<PaletteItem>,
    selected: usize,
    scroll: usize,
    unicode: bool,
}

impl Default for PaletteState {
    fn default() -> Self {
        Self {
            open: false,
            mode: PaletteMode::Slash,
            query: String::new(),
            resources: Vec::new(),
            workspace_files: Vec::new(),
            items: Vec::new(),
            selected: 0,
            scroll: 0,
            unicode: true,
        }
    }
}

impl PaletteState {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn is_open(&self) -> bool {
        self.open
    }

    pub const fn mode(&self) -> PaletteMode {
        self.mode
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn items(&self) -> &[PaletteItem] {
        &self.items
    }

    pub const fn selected(&self) -> usize {
        self.selected
    }

    pub fn set_unicode(&mut self, unicode: bool) {
        self.unicode = unicode;
    }

    /// Populate dynamic skill and template entries from a [`ResourceSnapshot`].
    pub fn set_resources_from_snapshot(&mut self, snap: &ResourceSnapshot) {
        let mut entries = Vec::new();
        for skill in snap.skills.metadata() {
            entries.push(PaletteResourceEntry {
                name: format!("skill:{}", skill.name),
                description: skill.description.clone(),
                kind: ResourceKind::Skill,
            });
        }
        for tmpl in snap.templates.templates() {
            entries.push(PaletteResourceEntry {
                name: tmpl.name.clone(),
                description: tmpl.description.clone(),
                kind: ResourceKind::Template,
            });
        }
        self.set_resources(entries);
    }

    pub fn set_resources(&mut self, resources: Vec<PaletteResourceEntry>) {
        self.resources = resources;
        if self.open && self.mode == PaletteMode::Slash {
            self.rebuild_items();
        }
    }

    pub fn set_workspace_files(&mut self, files: Vec<String>) {
        self.workspace_files = files;
        if self.open && self.mode == PaletteMode::AtFile {
            self.rebuild_items();
        }
    }

    pub fn open_slash(&mut self, query: impl Into<String>) {
        self.open = true;
        self.mode = PaletteMode::Slash;
        self.query = query.into();
        self.selected = 0;
        self.scroll = 0;
        self.rebuild_items();
    }

    pub fn open_at_file(&mut self, query: impl Into<String>) {
        self.open = true;
        self.mode = PaletteMode::AtFile;
        self.query = query.into();
        self.selected = 0;
        self.scroll = 0;
        self.rebuild_items();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn selected_item(&self) -> Option<&PaletteItem> {
        self.items.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PaletteAction {
        if !self.open {
            return PaletteAction::None;
        }
        match key.code {
            KeyCode::Esc => {
                self.close();
                PaletteAction::Dismiss
            }
            KeyCode::Up => {
                if !self.items.is_empty() {
                    self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
                }
                PaletteAction::None
            }
            KeyCode::Down => {
                if !self.items.is_empty() {
                    self.selected = (self.selected + 1) % self.items.len();
                }
                PaletteAction::None
            }
            KeyCode::Tab => {
                let text = self.selected_item().map(|it| it.insert_text.clone());
                self.close();
                text.map_or(PaletteAction::Dismiss, PaletteAction::Insert)
            }
            KeyCode::Enter => {
                let text = self.selected_item().map(|it| it.insert_text.clone());
                let is_slash = self.mode == PaletteMode::Slash;
                self.close();
                match text {
                    Some(t) if is_slash => PaletteAction::Submit(t),
                    Some(t) => PaletteAction::Insert(t),
                    None => PaletteAction::Dismiss,
                }
            }
            _ => PaletteAction::None,
        }
    }

    /// Compute popover rectangle anchored cleanly directly above `composer_area`.
    pub fn anchor_above_composer(&self, composer_area: Rect, viewport: Rect) -> Option<Rect> {
        if !self.open
            || self.items.is_empty()
            || viewport.width < 12
            || composer_area.y <= viewport.y
        {
            return None;
        }
        let avail_above = composer_area.y.saturating_sub(viewport.y);
        if avail_above < 3 {
            return None;
        }
        let rows = (self.items.len() as u16)
            .min(MAX_PALETTE_VISIBLE_ROWS)
            .min(avail_above.saturating_sub(2))
            .max(1);
        let h = rows + 2;
        let w = composer_area.width.clamp(12, viewport.width).min(78);
        let x = composer_area.x.min(viewport.right().saturating_sub(w));
        let y = composer_area.y.saturating_sub(h);
        Some(Rect::new(x, y, w, h))
    }

    /// Render the non-dimmed completion popover cleanly above `composer_area`.
    pub fn render(
        &mut self,
        composer_area: Rect,
        viewport: Rect,
        theme: &TuiTheme,
        buf: &mut Buffer,
    ) -> Option<Rect> {
        let rect = self.anchor_above_composer(composer_area, viewport)?;
        // ContextMenu never dims the underlying chat canvas.
        let _ = apply_backdrop_dim(OverlayKind::ContextMenu, viewport, buf);

        let bg = theme.elevated_style();
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(" ");
                    cell.set_style(bg);
                }
            }
        }
        let title = match self.mode {
            PaletteMode::Slash => "Commands",
            PaletteMode::AtFile => "Files",
        };
        let item = PaneBorderItem {
            rect,
            focused: true,
            title: Some(title.into()),
        };
        let bstyle = PaneBorderStyle {
            config: PaneBordersConfig::Always,
            outer_borders: true,
            pane_gaps: false,
            unicode: self.unicode,
        };
        render_pane_borders(rect, &[item], bstyle, theme, buf);

        let inner = Rect::new(
            rect.x + 1,
            rect.y + 1,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        );
        if inner.width == 0 || inner.height == 0 {
            return Some(rect);
        }
        let vis_rows = usize::from(inner.height);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis_rows {
            self.scroll = self.selected + 1 - vis_rows;
        }
        let max_off = self.items.len().saturating_sub(vis_rows);
        let needs_bar = max_off > 0 && inner.width > 4;
        let row_w = inner.width.saturating_sub(u16::from(needs_bar));

        for (vis_idx, entry) in self
            .items
            .iter()
            .skip(self.scroll)
            .take(vis_rows)
            .enumerate()
        {
            let abs_idx = self.scroll + vis_idx;
            let y = inner.y + vis_idx as u16;
            let active = abs_idx == self.selected;
            let row_style = if active { theme.active_row_style() } else { bg };
            for x in inner.x..inner.x + row_w {
                buf[(x, y)].set_symbol(" ").set_style(row_style);
            }
            let tag = format!("{} ", entry.kind.tag());
            let tag_w = UnicodeWidthStr::width(tag.as_str()) as u16;
            let label_w = (row_w / 2).max(10).min(row_w.saturating_sub(tag_w + 1));
            let label = truncate_end(&entry.label, usize::from(label_w));
            let tag_style = if active {
                row_style
            } else {
                theme.badge_style(BadgeKind::Info)
            };
            let x1 = buf
                .set_stringn(inner.x, y, &tag, usize::from(row_w), tag_style)
                .0;
            let x2 = buf
                .set_stringn(
                    x1,
                    y,
                    &label,
                    usize::from(inner.x + row_w - x1),
                    row_style.add_modifier(Modifier::BOLD),
                )
                .0;
            let rem = usize::from((inner.x + row_w).saturating_sub(x2 + 1));
            if rem >= 4 && !entry.detail.is_empty() {
                let det = truncate_end(&entry.detail, rem);
                let det_style = if active { row_style } else { theme.dim_style() };
                buf.set_stringn(x2 + 1, y, det, rem, det_style);
            }
        }

        if needs_bar {
            let offset_from_bottom = max_off.saturating_sub(self.scroll);
            let metrics = ScrollbarMetrics::compute(
                vis_rows,
                self.items.len(),
                offset_from_bottom,
                inner.height,
            );
            let track = Rect::new(inner.right() - 1, inner.y, 1, inner.height);
            render_slim_scrollbar(track, metrics.as_ref(), true, theme, buf);
        }
        Some(rect)
    }

    fn rebuild_items(&mut self) {
        self.items.clear();
        let q = self.query.trim().to_ascii_lowercase();
        match self.mode {
            PaletteMode::Slash => {
                let mut scored: Vec<(u8, PaletteItem)> = Vec::new();
                for spec in COMMAND_SPECS {
                    if is_retired(spec.name) {
                        continue;
                    }
                    if let Some(rank) = match_rank(&q, spec.name, spec.summary) {
                        scored.push((
                            rank,
                            PaletteItem {
                                kind: PaletteItemKind::Command,
                                label: format!("/{}", spec.name),
                                insert_text: format!("/{}", spec.name),
                                detail: spec.summary.to_owned(),
                            },
                        ));
                    }
                }
                for res in &self.resources {
                    let base = res.name.strip_prefix("skill:").unwrap_or(&res.name);
                    if is_retired(&res.name) || is_retired(base) {
                        continue;
                    }
                    if let Some(rank) = match_rank(&q, &res.name, &res.description) {
                        let kind = match res.kind {
                            ResourceKind::Skill => PaletteItemKind::Skill,
                            ResourceKind::Template => PaletteItemKind::Template,
                        };
                        scored.push((
                            rank,
                            PaletteItem {
                                kind,
                                label: format!("/{}", res.name),
                                insert_text: format!("/{}", res.name),
                                detail: res.description.clone(),
                            },
                        ));
                    }
                }
                scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(&b.1.label)));
                self.items = scored.into_iter().map(|(_, it)| it).collect();
            }
            PaletteMode::AtFile => {
                let mut scored: Vec<(u8, PaletteItem)> = Vec::new();
                for path in &self.workspace_files {
                    if let Some(rank) = file_rank(&q, path) {
                        let insert = if path.chars().any(char::is_whitespace) {
                            format!("@\"{path}\" ")
                        } else {
                            format!("@{path} ")
                        };
                        scored.push((
                            rank,
                            PaletteItem {
                                kind: PaletteItemKind::File,
                                label: path.clone(),
                                insert_text: insert,
                                detail: String::new(),
                            },
                        ));
                    }
                }
                scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(&b.1.label)));
                self.items = scored.into_iter().map(|(_, it)| it).collect();
            }
        }
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
        self.scroll = 0;
    }
}

fn is_retired(name: &str) -> bool {
    RETIRED_COMMANDS
        .iter()
        .any(|r| r.eq_ignore_ascii_case(name))
}

fn match_rank(q: &str, name: &str, detail: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(1);
    }
    let nl = name.to_ascii_lowercase();
    if nl == q {
        Some(0)
    } else if nl.starts_with(q) {
        Some(1)
    } else if nl.contains(q) {
        Some(2)
    } else if detail.to_ascii_lowercase().contains(q) {
        Some(3)
    } else if is_subseq(q, &nl) {
        Some(4)
    } else {
        None
    }
}

fn file_rank(q: &str, path: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(1);
    }
    let pl = path.to_ascii_lowercase();
    let basename = pl.rsplit('/').next().unwrap_or(&pl);
    if basename.starts_with(q) {
        Some(0)
    } else if pl.starts_with(q) {
        Some(1)
    } else if pl.contains(q) {
        Some(2)
    } else if is_subseq(q, &pl) {
        Some(3)
    } else {
        None
    }
}

fn is_subseq(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    needle.chars().all(|nc| it.any(|hc| hc == nc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::tokens::{ColorDepth, ThemeMode};

    #[test]
    fn slash_palette_never_displays_retired_commands_and_includes_skills_and_templates() {
        let mut pal = PaletteState::new();
        pal.set_resources(vec![
            PaletteResourceEntry {
                name: "skill:rust-audit".into(),
                description: "audit rust code".into(),
                kind: ResourceKind::Skill,
            },
            PaletteResourceEntry {
                name: "goal".into(), // collides with retired command -> must be filtered!
                description: "retired collision".into(),
                kind: ResourceKind::Template,
            },
            PaletteResourceEntry {
                name: "review-pr".into(),
                description: "review pull request".into(),
                kind: ResourceKind::Template,
            },
        ]);
        pal.open_slash("");
        assert!(!pal.items().is_empty());
        for retired in RETIRED_COMMANDS {
            let slash_name = format!("/{retired}");
            assert!(
                !pal.items()
                    .iter()
                    .any(|it| it.label.eq_ignore_ascii_case(&slash_name)),
                "retired command {slash_name} must never appear in palette"
            );
        }
        assert!(pal.items().iter().any(|it| it.label == "/skill:rust-audit"));
        assert!(pal.items().iter().any(|it| it.label == "/review-pr"));
    }

    #[test]
    fn at_file_ranking_quotes_spaces_and_popover_renders_non_dimmed_with_scrollbar() {
        let mut pal = PaletteState::new();
        pal.set_workspace_files(
            (0..14)
                .map(|i| format!("src/module_{i:02}.rs"))
                .chain(["docs/my notes.md".into(), "src/slash.rs".into()])
                .collect(),
        );
        pal.open_at_file("notes");
        assert_eq!(pal.items().len(), 1);
        assert_eq!(
            pal.handle_key(KeyEvent::new(
                KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE
            )),
            PaletteAction::Insert("@\"docs/my notes.md\" ".into())
        );

        pal.open_at_file("");
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::TrueColor);
        let viewport = Rect::new(0, 0, 80, 20);
        let composer = Rect::new(0, 17, 80, 3);
        let mut buf = Buffer::empty(viewport);
        let pop = pal
            .render(composer, viewport, &theme, &mut buf)
            .expect("popover rect");
        assert_eq!(
            pop.bottom(),
            composer.y,
            "popover must anchor cleanly above composer"
        );
        assert!(
            !buf[(0, 0)].modifier.contains(Modifier::DIM),
            "ContextMenu palette must never dim underlying canvas"
        );
    }
}
