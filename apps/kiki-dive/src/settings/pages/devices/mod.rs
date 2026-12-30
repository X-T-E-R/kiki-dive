//! 设备与工具: the devices the assistant can work, the software it can use, and
//! which model may use what.

mod mcp;
mod model;
mod permissions;
mod targets;
mod tools;

use std::rc::Rc;

use kiki_dive_runtime::config::TargetsSettings;
use kiki_desktop_core::{
    DesktopEvent, DesktopEvents, Received,
    commands::{self, LiveDevicesProbeDto, McpConnectionReport, ToolCapabilityReport},
};
use nsh_core::prelude::*;

use crate::{
    settings::page_title,
    store::{Store, store},
    theme,
    ui::{ButtonTone, Icon, Tone, button, icon_button, notice},
};

/// What there is to work with, as of the last look.
#[derive(Clone, Copy)]
struct Around {
    store: Store,
    /// The page: what a press starts may end after it, and tells how over the window.
    page: Owner,
    /// The monitors, the browser, phones and remote computers.
    devices: Resource<LiveDevicesProbeDto, String>,
    servers: Resource<Vec<McpConnectionReport>, String>,
    /// What each permission is good for.
    tools: Resource<Vec<ToolCapabilityReport>, String>,
}

impl Around {
    fn new(store: Store) -> Self {
        let targets = saved_targets(store);
        let connected = computed(move || store.lifecycle.with(|l| l.connected));

        let devices = resource(
            move || Some(targets.get()),
            move |_, _| {
                store.call(|app| async move {
                    // Tells the whole app how the service is, this page included.
                    commands::emit_daemon_lifecycle(&app, &app).await;
                    commands::probe_live_devices(&app).await
                })
            },
        );
        let changes = store.app().subscribe();
        stored(commands::watch_mcp_connections(&store.app()));
        let servers = resource(
            || Some(()),
            move |_, _| store.call(|app| async move { commands::list_mcp_connections(&app) }),
        );
        spawn(follow(changes, servers));
        let connections = computed(move || {
            servers.with(|s| Some(s?.iter().map(|s| (s.id.clone(), s.state)).collect::<Vec<_>>()))
        });
        let tools = resource(
            move || Some((connected.get(), targets.get(), connections.get()?)),
            move |_, _| store.call(|app| async move { commands::probe_tool_capabilities(&app).await }),
        );
        Self { store, page: Owner::current(), devices, servers, tools }
    }

    fn look_again(self) {
        self.devices.refetch();
        self.servers.refetch();
        self.tools.refetch();
    }

    fn failure(self) -> Option<String> {
        let failed = self.devices.error().or_else(|| self.servers.error());
        failed.or_else(|| self.tools.error())
    }
}

/// Reads the servers again whenever they changed.
async fn follow(mut changes: DesktopEvents, servers: Resource<Vec<McpConnectionReport>, String>) {
    while let Some(received) = changes.recv().await {
        let changed = match received {
            Received::Event(event) => matches!(*event, DesktopEvent::McpConnectionsChanged),
            Received::Lagged => true,
        };
        if changed {
            servers.refetch();
        }
    }
}

/// The devices in the settings on disk. [`Store::setting`] is ahead of them while
/// an edit waits to be saved, and a look around goes by what is saved.
fn saved_targets(store: Store) -> Signal<TargetsSettings> {
    let shown = move || store.snapshot.with_untracked(|s| s.config.targets.clone());
    let saved = signal(shown());
    let mut events = store.app().subscribe();
    spawn(async move {
        while let Some(received) = events.recv().await {
            match received {
                Received::Event(event) => {
                    if let DesktopEvent::ConfigChanged(snapshot) = *event {
                        saved.set(snapshot.config.targets.clone());
                    }
                }
                Received::Lagged => saved.set(shown()),
            }
        }
    });
    saved
}

pub fn page() -> impl IntoElement {
    let store = store();
    let around = Around::new(store);
    let form = targets::Form::new(around);
    view()
        .gap(px(18.0))
        .child(page_title(
            "设备与工具",
            None::<View>,
            Some(
                button()
                    .label("刷新设备")
                    .icon(Icon::RefreshCw)
                    .small(true)
                    .busy(move || around.devices.loading())
                    .on_press(move || around.look_again()),
            ),
        ))
        .child(when(
            move || !around.devices.loading() && around.failure().is_some(),
            move || {
                notice()
                    .tone(Tone::Danger)
                    .title("检测失败")
                    .note(move || around.failure().map(SharedString::from))
            },
        ))
        .child(targets::targets(around, form))
        .child(tools::tools(around))
        .child(mcp::servers(around))
        .child(permissions::permissions(around))
}

/// The name of one of the page's three parts.
fn part(title: &'static str) -> impl IntoElement {
    text(title)
        .role(AccessibilityRole::Header)
        .pt(px(8.0))
        .text_size(px(14.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::INK)
}

/// Text beside a control.
fn aside(words: impl IntoReactive<SharedString>) -> impl IntoElement {
    text(words)
        .text_size(px(12.0))
        .text_color(theme::INK_SECONDARY)
}

/// What went wrong, under what it is about.
fn problem(message: impl Fn() -> Option<SharedString> + 'static) -> impl IntoElement {
    alert(Tone::Danger, message)
}

/// What does not work although nothing broke.
fn caution(message: impl Fn() -> Option<SharedString> + 'static) -> impl IntoElement {
    alert(Tone::Warn, message)
}

fn alert(tone: Tone, message: impl Fn() -> Option<SharedString> + 'static) -> impl IntoElement {
    let message = computed(message);
    when(
        move || message.with(Option::is_some),
        move || {
            text(move || message.get().unwrap_or_default())
                .role(AccessibilityRole::Alert)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(tone.color())
        },
    )
}

/// Removes `name` once pressed twice: the first press asks.
fn removal(
    name: impl Fn() -> SharedString + 'static,
    confirm: &'static str,
    remove: impl Fn() + 'static,
) -> impl IntoElement {
    let label = computed(move || SharedString::from(format!("移除 {}", name())));
    let remove = Rc::new(remove);
    let asking = signal(false);
    when(asking, move || {
        let remove = remove.clone();
        view()
            .flex_row()
            .gap(px(6.0))
            .child(
                button()
                    .label(confirm)
                    .tone(ButtonTone::Danger)
                    .small(true)
                    .on_press(move || remove()),
            )
            .child(
                button()
                    .label("取消")
                    .tone(ButtonTone::Quiet)
                    .small(true)
                    .on_press(move || asking.set(false)),
            )
    })
    .otherwise(move || {
        icon_button()
            .icon(Icon::Trash2)
            .label(label)
            .danger(true)
            .on_press(move || asking.set(true))
    })
}

/// The name of a form's field, over it.
fn labeled(label: impl IntoReactive<SharedString>, field: impl IntoElement) -> impl IntoElement {
    view()
        .flex_1()
        .min_w(px(200.0))
        .gap(px(5.0))
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK_SECONDARY),
        )
        .child(field)
}

/// Why what a form saved was refused, for the form to show. It opens again then:
/// what was typed is still in it.
fn reopen_when_refused(
    store: Store,
    field: &'static str,
    open: impl Fn() + 'static,
) -> Memo<Option<SharedString>> {
    // Of an earlier visit to the page.
    forgive(store, field);
    let refused = store.error_of(field);
    effect(move || {
        if refused.with(Option::is_some) {
            open();
        }
    });
    refused
}

/// Forgets why `field` was refused.
fn forgive(store: Store, field: &str) {
    if store.field_errors.with_untracked(|e| e.contains_key(field)) {
        store.field_errors.update(|e| {
            e.remove(field);
        });
    }
}
