//! Bounded terminal-native directory resolution & selection. Never creates a project.

use std::fs;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const MAX_DIRECTORY_SCAN: usize = 2048;
pub const MAX_DIRECTORY_ENTRIES: usize = 512;

/// Tail-preserving Unicode display-width truncation for file paths.
pub fn visible_path(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 1 {
        return "…".into();
    }
    let (mut kept, mut used) = (Vec::new(), 1usize);
    for g in text.graphemes(true).rev() {
        let cells = g.width();
        if used + cells > width {
            break;
        }
        kept.push(g);
        used += cells;
    }
    kept.reverse();
    format!("…{}", kept.into_iter().collect::<String>())
}

pub(crate) fn remove_last_grapheme(text: &mut String) {
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectoryListing {
    pub entries: Vec<PathBuf>,
    pub truncated: bool,
    pub error: Option<String>,
}

pub fn list_subdirectories(dir: &Path) -> DirectoryListing {
    let mut out = DirectoryListing::default();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            out.error = Some(e.to_string());
            return out;
        }
    };
    for entry in entries.take(MAX_DIRECTORY_SCAN) {
        match entry {
            Ok(e) => {
                let p = e.path();
                if p.is_dir() && p.to_str().is_some_and(|v| !v.chars().any(char::is_control)) {
                    out.entries.push(p);
                }
            }
            Err(e) => out.error = Some(e.to_string()),
        }
        if out.entries.len() == MAX_DIRECTORY_ENTRIES {
            out.truncated = true;
            out.error = Some("Showing first 512 folders; type a path to open another.".into());
            break;
        }
    }
    out.entries.sort();
    out
}

pub fn expand_tilde(input: &str) -> Result<PathBuf, String> {
    if input == "~" || input.starts_with("~/") {
        let home = std::env::var_os("HOME").ok_or("Home directory unavailable")?;
        Ok(PathBuf::from(home).join(input.strip_prefix("~/").unwrap_or("")))
    } else {
        Ok(PathBuf::from(input))
    }
}

pub fn validate_directory_input(input: &str, base: &Path) -> Result<PathBuf, String> {
    let expanded = expand_tilde(input)?;
    let norm = crate::project_workspace::normalize_directory(&expanded, base);
    let norm = norm.map_err(|e| e.to_string())?;
    fs::read_dir(&norm).map_err(|e| e.to_string())?;
    Ok(norm)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectoryResolution {
    pub browse_dir: PathBuf,
    pub filter: String,
    pub entries: Vec<PathBuf>,
    pub exact_match: Option<PathBuf>,
    pub truncated: bool,
    pub error: Option<String>,
}

pub fn resolve_directory_entries(input: &str, base: &Path) -> DirectoryResolution {
    let trimmed = input.trim();
    if trimmed.is_empty() || validate_directory_input(trimmed, base).is_ok() {
        let dir = if trimmed.is_empty() {
            base.to_path_buf()
        } else {
            validate_directory_input(trimmed, base).unwrap_or_else(|_| base.to_path_buf())
        };
        let l = list_subdirectories(&dir);
        return DirectoryResolution {
            browse_dir: dir.clone(),
            entries: l.entries,
            exact_match: Some(dir),
            truncated: l.truncated,
            error: l.error,
            ..Default::default()
        };
    }
    let cand = match expand_tilde(trimmed) {
        Ok(p) if p.is_absolute() => p,
        Ok(p) => base.join(p),
        Err(e) => {
            return DirectoryResolution {
                browse_dir: base.to_path_buf(),
                filter: trimmed.into(),
                error: Some(e),
                ..Default::default()
            };
        }
    };
    fn fname(p: &Path) -> &str {
        p.file_name().and_then(|s| s.to_str()).unwrap_or("")
    }
    let parent = cand.parent().filter(|p| !p.as_os_str().is_empty());
    let browse_dir = parent.map_or_else(|| base.to_path_buf(), Path::to_path_buf);
    let filter = fname(&cand).to_owned();
    let l = list_subdirectories(&browse_dir);
    let needle = filter.to_lowercase();
    let entries = if needle.is_empty() {
        l.entries
    } else {
        let (mut pre, mut sub) = (Vec::new(), Vec::new());
        for p in l.entries {
            let n = fname(&p).to_lowercase();
            if n.starts_with(&needle) {
                pre.push(p);
            } else if n.contains(&needle) {
                sub.push(p);
            }
        }
        pre.extend(sub);
        pre
    };
    DirectoryResolution {
        browse_dir,
        filter,
        entries,
        truncated: l.truncated,
        error: l.error,
        ..Default::default()
    }
}

pub fn complete_directory_input(input: &str, base: &Path) -> Result<PathBuf, String> {
    let res = resolve_directory_entries(input, base);
    if let Some(exact) = res.exact_match {
        return Ok(exact);
    }
    let pre = res.filter.to_lowercase();
    let mut hits = res.entries.into_iter().filter(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.to_lowercase().starts_with(&pre))
    });
    match (hits.next(), hits.next()) {
        (Some(one), None) => Ok(one),
        _ => Err("Type more of the folder name, or use arrows to browse.".into()),
    }
}

pub fn parent_path_string(input: &str, fallback_cwd: &Path) -> String {
    let src = if input.trim().is_empty() {
        fallback_cwd.to_path_buf()
    } else {
        PathBuf::from(input.trim_end_matches(std::path::MAIN_SEPARATOR))
    };
    src.parent()
        .map(|p| p.display().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback_cwd.display().to_string())
}

/// Legacy modal picker adapter delegating all resolution to the shared directory helpers.
#[derive(Debug, Clone, Default)]
pub struct DirectoryPicker {
    cwd: PathBuf,
    input: String,
    filter: String,
    entries: Vec<PathBuf>,
    selected: usize,
    error: String,
    area: Rect,
    offset: usize,
}
impl DirectoryPicker {
    pub fn new(base: &Path) -> Self {
        let mut p = Self::default();
        (p.cwd, p.input) = (base.to_path_buf(), base.display().to_string());
        p.refresh();
        p
    }
    pub fn input(&self) -> &str {
        &self.input
    }
    pub fn error(&self) -> &str {
        &self.error
    }
    fn refresh(&mut self) {
        let l = list_subdirectories(&self.cwd);
        (self.entries, self.selected, self.offset) = (l.entries, 0, 0);
        self.error = l.error.unwrap_or_default();
    }
    pub fn paste(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if self.input.len() + clean.len() <= crate::project_workspace::MAX_PROJECT_PATH_BYTES {
            self.filter.clear();
            self.input.push_str(&clean);
        }
    }
    fn apply_filter(&mut self) {
        if self.filter.is_empty() {
            self.input = self.cwd.display().to_string();
            return;
        }
        let needle = self.filter.to_lowercase();
        let pos = self.entries.iter().position(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_lowercase().starts_with(&needle))
        });
        if let Some(i) = pos {
            self.selected = i;
        }
        self.input = self.cwd.join(&self.filter).display().to_string();
    }
    fn filtered_entry(&self) -> Option<PathBuf> {
        (!self.filter.is_empty())
            .then(|| self.entries.get(self.selected).cloned())
            .flatten()
    }
    fn confirm(&mut self) -> Option<Option<PathBuf>> {
        match validate_directory_input(&self.input, &self.cwd) {
            Ok(p) => Some(Some(p)),
            Err(e) => {
                self.error = e;
                None
            }
        }
    }
    fn enter(&mut self, path: PathBuf) {
        (self.cwd, self.input) = (path.clone(), path.display().to_string());
        self.filter.clear();
        self.refresh();
    }
    pub fn key(&mut self, key: KeyEvent) -> Option<Option<PathBuf>> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('u') | KeyCode::Char('l') => {
                    self.input.clear();
                    self.filter.clear();
                    None
                }
                KeyCode::Char('w') => {
                    self.filter.clear();
                    self.input = parent_path_string(&self.input, &self.cwd);
                    None
                }
                KeyCode::Char('c') => Some(None),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Esc => return Some(None),
            KeyCode::Enter => {
                if let Some(p) = self.filtered_entry().filter(|p| fs::read_dir(p).is_ok()) {
                    return Some(Some(p));
                }
                return self.confirm();
            }
            KeyCode::Backspace => {
                if !self.filter.is_empty() {
                    self.filter.pop();
                    self.apply_filter();
                } else {
                    remove_last_grapheme(&mut self.input);
                }
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && self.filter.len() + self.cwd.as_os_str().len() + c.len_utf8()
                        <= crate::project_workspace::MAX_PROJECT_PATH_BYTES =>
            {
                self.filter.push(c);
                self.apply_filter();
            }
            KeyCode::Up | KeyCode::Down => {
                self.selected = if key.code == KeyCode::Up {
                    self.selected.saturating_sub(1)
                } else {
                    (self.selected + 1).min(self.entries.len().saturating_sub(1))
                };
                if self.filter.is_empty()
                    && let Some(p) = self.entries.get(self.selected)
                {
                    self.input = p.display().to_string();
                }
            }
            KeyCode::Left => {
                if let Some(p) = self.cwd.parent() {
                    self.enter(p.to_path_buf());
                }
            }
            KeyCode::Right => {
                if let Some(p) = self
                    .filtered_entry()
                    .or_else(|| self.entries.get(self.selected).cloned())
                {
                    self.enter(p);
                }
            }
            KeyCode::Tab => {
                if let Some(p) = self.filtered_entry() {
                    self.enter(p);
                } else if let Ok(p) = validate_directory_input(&self.input, &self.cwd) {
                    self.enter(p);
                } else {
                    match complete_directory_input(&self.input, &self.cwd) {
                        Ok(p) => self.input = p.display().to_string(),
                        Err(e) => self.error = e,
                    }
                }
            }
            _ => {}
        }
        None
    }
    pub fn mouse(&mut self, mouse: MouseEvent) -> Option<Option<PathBuf>> {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left)
            || !self.area.contains(Position::new(mouse.column, mouse.row))
        {
            return None;
        }
        let row = mouse.row.saturating_sub(self.area.y);
        if row == self.area.height.saturating_sub(2) {
            let x = mouse.column.saturating_sub(self.area.x);
            if x < 14 {
                return self.confirm();
            }
            if x < 28 {
                return Some(None);
            }
            if let Some(p) = self.cwd.parent() {
                self.enter(p.to_path_buf());
            }
        } else if row >= 4
            && row < self.area.height.saturating_sub(3)
            && let Some(p) = self.entries.get(self.offset + usize::from(row - 4))
        {
            self.enter(p.clone());
        }
        None
    }
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let a = frame.area();
        let (w, h) = (
            a.width.saturating_sub(4).min(100),
            a.height.saturating_sub(2).min(24),
        );
        self.area = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
        frame.render_widget(Clear, self.area);
        let blk = Block::default()
            .borders(Borders::ALL)
            .title(" Open project folder ");
        frame.render_widget(blk, self.area);
        if w < 8 || h < 8 {
            return;
        }
        let inner = Rect::new(self.area.x + 1, self.area.y + 1, w - 2, h - 2);
        let shown = visible_path(&self.input, usize::from(inner.width).saturating_sub(6));
        let cur = (6 + shown.width()).min(usize::from(inner.width).saturating_sub(1));
        frame.set_cursor_position(Position::new(inner.x + cur as u16, inner.y));
        let mut put = |y, txt: String| {
            frame.render_widget(Paragraph::new(txt), Rect::new(inner.x, y, inner.width, 1));
        };
        put(inner.y, format!("Path: {shown}"));
        let help = "Type to jump | Enter/Tab open | arrows browse | Ctrl-W parent | Ctrl-U clear";
        put(inner.y + 1, help.into());
        put(inner.y + 2, format!("In: {}", self.cwd.display()));
        let rows = usize::from(h - 7);
        let max_off = self.selected.saturating_sub(rows.saturating_sub(1));
        self.offset = self.offset.min(self.selected).max(max_off);
        let mut lines = Vec::new();
        for (i, p) in self.entries.iter().enumerate().skip(self.offset).take(rows) {
            let m = [" ", ">"][usize::from(i == self.selected)];
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            lines.push(Line::from(format!("{m} {name}/")));
        }
        if lines.is_empty() {
            lines.push(Line::from("(No subfolders; Enter opens this folder)"));
        }
        put(self.area.bottom() - 3, self.error.clone());
        put(
            self.area.bottom() - 2,
            "[Open Enter]  [Cancel Esc]  [Parent]".into(),
        );
        let body = Rect::new(inner.x, inner.y + 3, inner.width, h - 7);
        frame.render_widget(Paragraph::new(lines), body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_path_grapheme_backspace_and_resolution_helpers() {
        assert!(visible_path("/Users/example/workspaces/project-a", 12).ends_with("project-a"));
        assert_eq!(
            (visible_path("工作目录", 8), visible_path("深/工作目录", 5)),
            ("工作目录".into(), "…目录".into())
        );
        let mut s = "a\u{301}👩‍💻".to_owned();
        remove_last_grapheme(&mut s);
        assert_eq!(s, "a\u{301}");
        remove_last_grapheme(&mut s);
        assert_eq!(s, "");

        let root = std::env::temp_dir().join(format!("zenpi-picker-{}", std::process::id()));
        let nested = root.join("one").join("two");
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            resolve_directory_entries("al", &root).entries,
            vec![root.join("alpha")]
        );
        assert_eq!(
            complete_directory_input("al", &root).unwrap(),
            root.join("alpha")
        );
        let norm = validate_directory_input("one/two", &root).unwrap();
        assert_eq!(norm, nested.canonicalize().unwrap());

        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        let mut p = DirectoryPicker::new(&nested);
        assert!(p.key(ctrl_w).is_none());
        assert_eq!(p.input(), root.join("one").display().to_string());
        fs::remove_dir_all(root).unwrap();

        let mut rp = DirectoryPicker::new(Path::new("/"));
        rp.key(ctrl_w);
        assert_eq!(rp.input(), "/");
        let mut sp = DirectoryPicker::new(Path::new("/tmp/example/"));
        sp.key(ctrl_w);
        assert_eq!(sp.input(), "/tmp");
    }
}
