//! The conversations on disk: what the list shows of each, which ones it
//! shows, and in which groups.

use std::collections::HashSet;

use kiki_desktop_core::session_trace::{SessionListItem, SessionStatus};
use nsh_core::prelude::SharedString;

use super::{format, trace::Shared};

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: SharedString,
    pub title: SharedString,
    /// The title is the user's own.
    pub renamed: bool,
    pub skydive: bool,
    pub model: Option<SharedString>,
    pub effort: Option<SharedString>,
    pub status: SessionStatus,
    /// What of it could not be read.
    pub problem: Option<SharedString>,
    pub pinned: bool,
    pub archived: bool,
    pub updated: i64,
    pub duration: u64,
    pub turns: usize,
    pub tools: usize,
    pub images: usize,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub file_bytes: u64,
    /// What a search looks in, in lowercase.
    haystack: String,
}

impl From<SessionListItem> for Entry {
    fn from(item: SessionListItem) -> Self {
        let named = |text: Option<String>| text.filter(|t| !t.trim().is_empty()).map(Into::into);
        let haystack = [
            item.title.as_str(),
            &item.preview_text,
            &item.session_id,
            &item.file_name,
            &item.engine,
            item.model.as_deref().unwrap_or_default(),
        ]
        .join("\n")
        .to_lowercase();
        Entry {
            title: item.title.into(),
            renamed: item.custom_title.is_some(),
            skydive: item.engine.to_lowercase().contains("skydive"),
            model: named(item.model),
            effort: named(item.reasoning_effort),
            status: item.status,
            problem: named(item.read_error),
            pinned: item.pinned,
            archived: item.archived,
            updated: i64::try_from(item.updated_at_ms).unwrap_or(i64::MAX),
            duration: item.duration_ms,
            turns: item.turn_count,
            tools: item.tool_call_count,
            images: item.image_count,
            input: item.input_tokens,
            cached: item.cached_tokens,
            output: item.output_tokens,
            file_bytes: item.file_bytes,
            id: item.session_id.into(),
            haystack,
        }
    }
}

impl Entry {
    pub fn engine(&self) -> &'static str {
        if self.skydive { "SkyDive" } else { "通用对话" }
    }

    /// Otherwise all there is to do with it is to delete it.
    pub fn is_readable(&self) -> bool {
        self.status != SessionStatus::Unreadable
    }

    /// The line under the title.
    pub fn facts(&self) -> SharedString {
        if let Some(problem) = &self.problem {
            return problem.clone();
        }
        let mut facts = vec![
            self.model
                .as_ref()
                .map_or(self.engine().to_owned(), ToString::to_string),
            format!("{} 轮", self.turns),
        ];
        if self.tools > 0 {
            facts.push(format!("{} 步", self.tools));
        }
        if self.archived {
            facts.push("已归档".to_owned());
        }
        facts.join(" · ").into()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shelf {
    #[default]
    Active,
    Archived,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Engine {
    #[default]
    All,
    Chat,
    SkyDive,
}

pub fn matching(entries: &[Shared<Entry>], shelf: Shelf, engine: Engine, query: &str) -> Vec<Shared<Entry>> {
    let query = query.trim().to_lowercase();
    entries
        .iter()
        .filter(|e| match shelf {
            Shelf::Active => !e.archived,
            Shelf::Archived => e.archived,
            Shelf::All => true,
        })
        .filter(|e| match engine {
            Engine::All => true,
            Engine::Chat => !e.skydive,
            Engine::SkyDive => e.skydive,
        })
        .filter(|e| query.is_empty() || e.haystack.contains(&query))
        .cloned()
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    Pinned,
    Today,
    Yesterday,
    Week,
    Month,
    Older,
}

impl Group {
    const ALL: [Group; 6] = [
        Group::Pinned,
        Group::Today,
        Group::Yesterday,
        Group::Week,
        Group::Month,
        Group::Older,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Group::Pinned => "置顶",
            Group::Today => "今天",
            Group::Yesterday => "昨天",
            Group::Week => "近 7 天",
            Group::Month => "近 30 天",
            Group::Older => "更早",
        }
    }

    fn of(entry: &Entry, today: i64) -> Self {
        if entry.pinned {
            return Group::Pinned;
        }
        match today - format::day(entry.updated) {
            ..=0 => Group::Today,
            1 => Group::Yesterday,
            2..=7 => Group::Week,
            8..=30 => Group::Month,
            _ => Group::Older,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Head(Head),
    /// Under the 置顶 heading or not.
    Entry(Shared<Entry>, bool),
    /// The conversations over a week old, behind one line.
    Rest {
        count: usize,
        open: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Head {
    pub group: Group,
    pub count: usize,
    pub open: bool,
    /// The newest one's time.
    pub updated: i64,
    /// The one that asks for most attention among them.
    pub status: SessionStatus,
    pub holds_selected: bool,
}

impl Row {
    pub fn key(&self) -> SharedString {
        match self {
            Row::Head(head) => format!("#{:?}", head.group).into(),
            Row::Entry(entry, _) => entry.id.clone(),
            Row::Rest { .. } => "#rest".into(),
        }
    }
}

/// What is folded in the list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folds {
    pub closed: HashSet<Group>,
    /// The old ones are shown.
    pub rest_open: bool,
}

/// `entries` in groups. With `fold_old`, those over a week old go behind one
/// line, except those pinned, running or `selected` while it is closed.
pub fn rows(entries: &[Shared<Entry>], folds: &Folds, fold_old: bool, selected: Option<&str>, now: i64) -> Vec<Row> {
    let today = format::day(now);
    let (mut shown, mut rest) = (Vec::new(), Vec::new());
    for entry in entries {
        let group = Group::of(entry, today);
        let old = matches!(group, Group::Month | Group::Older)
            && entry.status != SessionStatus::Running
            // Opened, they stay where the user pressed them.
            && (folds.rest_open || selected != Some(entry.id.as_str()));
        if fold_old && old {
            rest.push(entry.clone());
        } else {
            shown.push((group, entry.clone()));
        }
    }
    let mut rows = Vec::with_capacity(entries.len() + 7);
    for group in Group::ALL {
        let members: Vec<_> = shown
            .iter()
            .filter(|(g, _)| *g == group)
            .map(|(_, e)| e.clone())
            .collect();
        if members.is_empty() {
            continue;
        }
        let open = !folds.closed.contains(&group);
        let worst = [
            SessionStatus::Running,
            SessionStatus::Error,
            SessionStatus::Unreadable,
            SessionStatus::Interrupted,
            SessionStatus::Stopped,
        ]
        .into_iter()
        .find(|status| members.iter().any(|e| e.status == *status));
        rows.push(Row::Head(Head {
            group,
            count: members.len(),
            open,
            updated: members.iter().map(|e| e.updated).max().unwrap_or(0),
            status: worst.unwrap_or(SessionStatus::Completed),
            holds_selected: members.iter().any(|e| selected == Some(e.id.as_str())),
        }));
        if open {
            rows.extend(members.into_iter().map(|e| Row::Entry(e, group == Group::Pinned)));
        }
    }
    if !rest.is_empty() {
        rows.push(Row::Rest {
            count: rest.len(),
            open: folds.rest_open,
        });
        if folds.rest_open {
            rows.extend(rest.into_iter().map(|e| Row::Entry(e, false)));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;
    /// Noon in UTC: the same day in most zones, and any zone keeps the gaps.
    const NOW: i64 = 1_709_208_000_000;

    fn entry(id: &str, days_ago: i64) -> Entry {
        Entry {
            id: id.to_owned().into(),
            title: id.to_owned().into(),
            renamed: false,
            skydive: false,
            model: None,
            effort: None,
            status: SessionStatus::Completed,
            problem: None,
            pinned: false,
            archived: false,
            updated: NOW - days_ago * DAY,
            duration: 0,
            turns: 1,
            tools: 0,
            images: 0,
            input: 0,
            cached: 0,
            output: 0,
            file_bytes: 0,
            haystack: id.to_lowercase(),
        }
    }

    fn keys(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.key().to_string()).collect()
    }

    #[test]
    fn groups_go_by_the_day_and_old_ones_fold() {
        let mut pinned = entry("pinned", 90);
        pinned.pinned = true;
        let entries: Vec<_> = [
            pinned,
            entry("today", 0),
            entry("yesterday", 1),
            entry("week", 5),
            entry("month", 20),
            entry("older", 60),
        ]
        .into_iter()
        .map(Shared::new)
        .collect();

        let folded = rows(&entries, &Folds::default(), true, None, NOW);
        assert_eq!(
            keys(&folded),
            [
                "#Pinned",
                "pinned",
                "#Today",
                "today",
                "#Yesterday",
                "yesterday",
                "#Week",
                "week",
                "#rest"
            ]
        );
        assert_eq!(folded.last(), Some(&Row::Rest { count: 2, open: false }));

        // The one being read is not hidden.
        let reading = rows(&entries, &Folds::default(), true, Some("older"), NOW);
        assert!(keys(&reading).ends_with(&["#Older".into(), "older".into(), "#rest".into()]));

        // Nor does it move away from where it was pressed.
        let open = Folds {
            rest_open: true,
            ..Folds::default()
        };
        let opened = rows(&entries, &open, true, Some("older"), NOW);
        assert!(keys(&opened).ends_with(&["#rest".into(), "month".into(), "older".into()]));

        let searching = rows(&entries, &Folds::default(), false, None, NOW);
        assert!(keys(&searching).ends_with(&["#Month".into(), "month".into(), "#Older".into(), "older".into()]));
    }

    #[test]
    fn a_closed_group_tells_what_is_in_it() {
        let mut failed = entry("failed", 0);
        failed.status = SessionStatus::Error;
        let mut running = entry("running", 0);
        running.status = SessionStatus::Running;
        let entries: Vec<_> = [entry("done", 0), failed, running]
            .into_iter()
            .map(Shared::new)
            .collect();
        let folds = Folds {
            closed: [Group::Today].into(),
            rest_open: false,
        };
        let rows = rows(&entries, &folds, true, Some("done"), NOW);
        let [Row::Head(head)] = rows.as_slice() else {
            panic!("only the heading: {rows:?}");
        };
        assert_eq!(head.count, 3);
        assert_eq!(head.status, SessionStatus::Running);
        assert!(head.holds_selected);
    }

    #[test]
    fn a_search_looks_in_memory() {
        let mut archived = entry("Alpha", 0);
        archived.archived = true;
        let mut dive = entry("beta alpha", 0);
        dive.skydive = true;
        let entries: Vec<_> = [archived, dive, entry("gamma", 0)]
            .into_iter()
            .map(Shared::new)
            .collect();
        let ids = |shelf, engine, query| {
            matching(&entries, shelf, engine, query)
                .iter()
                .map(|e| e.id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Shelf::All, Engine::All, " ALPHA "), ["Alpha", "beta alpha"]);
        assert_eq!(ids(Shelf::Active, Engine::All, "alpha"), ["beta alpha"]);
        assert_eq!(ids(Shelf::Archived, Engine::All, ""), ["Alpha"]);
        assert_eq!(ids(Shelf::Active, Engine::Chat, ""), ["gamma"]);
        assert_eq!(ids(Shelf::Active, Engine::SkyDive, ""), ["beta alpha"]);
    }
}
