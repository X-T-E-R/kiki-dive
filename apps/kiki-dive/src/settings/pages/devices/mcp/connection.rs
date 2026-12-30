//! The connection of a server, and trying it.

use kiki_dive_runtime::config::{InvalidField, McpServerEntryConfig};
use kiki_desktop_core::{
    DesktopApp,
    commands::{self, McpConnectionReport, McpConnectionState},
};
use nsh_core::prelude::*;

use super::{
    super::{Around, aside, model},
    Entry,
};
use crate::ui::Tone;

/// Edits wait their turn to be saved, and only what is saved can be tried.
async fn save_first(app: &DesktopApp, id: &str, shown: &McpServerEntryConfig) -> Result<(), String> {
    let saved = app.load_config().tools.mcp.servers.remove(id);
    let mut server = shown.clone();
    if let Some(saved) = saved {
        // Saving or removing the key sets it, which may not show yet.
        server.credential_ref.clone_from(&saved.credential_ref);
        if server == saved {
            return Ok(());
        }
    }
    let receipt = commands::change_config(app, |c| {
        c.tools.mcp.servers.insert(id.to_owned(), server);
        Ok(())
    })
    .await?;
    if receipt.rejected.is_empty() {
        return Ok(());
    }
    let refused: Vec<String> = receipt.rejected.iter().map(InvalidField::describe).collect();
    Err(refused.join("；"))
}

/// The connection of a server: what the backend knows of it, and trying it.
#[derive(Clone, Copy)]
pub struct Connection {
    around: Around,
    /// The row: a test started by a change goes on after the next one.
    owner: Owner,
    entry: ReadSignal<Entry>,
    pub testing: Signal<bool>,
    refused: Signal<Option<SharedString>>,
    /// What the last test of a server that is off found: the list does not say.
    tried: Signal<Option<McpConnectionReport>>,
    listed: Memo<Option<McpConnectionReport>>,
}

impl Connection {
    pub fn new(around: Around, entry: ReadSignal<Entry>) -> Self {
        let connection = Self {
            around,
            owner: Owner::current(),
            entry,
            testing: signal(false),
            refused: signal(None),
            tried: signal(None),
            listed: computed(move || {
                entry.with(|(id, _)| {
                    around.servers.with(|all| all?.iter().find(|r| r.id == *id).cloned())
                })
            }),
        };
        // Of the server as it was.
        effect(move || {
            entry.with(|_| ());
            connection.tried.set(None);
        });
        connection
    }

    fn state(self) -> Option<McpConnectionState> {
        self.listed.with(|r| r.as_ref().map(|r| r.state))
    }

    /// `read` of what is known best.
    pub fn read<T>(self, read: impl Fn(&McpConnectionReport) -> T) -> Option<T> {
        self.tried
            .with(|r| r.as_ref().map(&read))
            .or_else(|| self.listed.with(|r| r.as_ref().map(&read)))
    }

    pub fn test(self) {
        if self.testing.get_untracked() {
            return;
        }
        batch(|| {
            self.testing.set(true);
            self.refused.set(None);
            self.tried.set(None);
        });
        let (id, shown) = self.entry.get_untracked();
        let off = !shown.enabled;
        let call = self.around.store.call(move |app| async move {
            save_first(&app, &id, &shown).await?;
            // How the test went is only for who still looks at the row.
            Ok(commands::test_mcp_connection(&app, &id).await)
        });
        self.around.store.finish(self.owner, "服务器的修改没有保存", call, move |tested| {
            self.testing.set(false);
            match tested.flatten() {
                Ok(report) => self.tried.set(off.then_some(report)),
                Err(message) => self.refused.set(Some(message.into())),
            }
        });
    }

    pub fn badge(self) -> (&'static str, Tone) {
        if self.testing.get() {
            return ("正在连接", Tone::Neutral);
        }
        match self.state() {
            None => ("未检测", Tone::Neutral),
            Some(McpConnectionState::Disabled) => ("已停用", Tone::Neutral),
            Some(McpConnectionState::Idle) => ("未连接", Tone::Neutral),
            Some(McpConnectionState::Connecting) => ("正在连接", Tone::Neutral),
            Some(McpConnectionState::Connected) => ("已连接", Tone::Ok),
            Some(McpConnectionState::Failed) => ("连接失败", Tone::Danger),
        }
    }

    /// How many of its tools the assistant has, once it was connected.
    pub fn tools(self) -> Option<String> {
        self.read(model::tools_of).flatten()
    }

    pub fn error(self) -> Option<SharedString> {
        let failed = || self.read(|r| r.error.clone()).flatten().map(SharedString::from);
        self.refused.get().or_else(failed)
    }
}

/// The tools the assistant has under another name, cut short, or not at all.
pub fn notices(connection: Connection) -> impl IntoElement {
    let told = computed(move || connection.read(model::notices).unwrap_or_default());
    when(
        move || !told.with(Vec::is_empty),
        move || {
            view().gap(px(4.0)).child(each(
                told,
                |line: &String| line.clone(),
                |line, _| aside(line.get_untracked()),
            ))
        },
    )
}
