//! 外部 MCP 工具服务器: the servers, their keys, and which of their tools may be
//! called.

mod connection;
mod form;
mod keys;

use connection::{Connection, notices};
use kiki_dive_runtime::config::{AppConfig, McpServerEntryConfig, McpTransportKind};
use form::Form;
use keys::{token, variables};
use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::{Around, aside, caution, model, removal};
use crate::{
    store::Store,
    theme,
    ui::{
        ButtonTone, Icon, badge, button, cell, icon, setting_row, settings_group, text_field,
        toggle,
    },
};

type Entry = (String, McpServerEntryConfig);

pub fn servers(around: Around) -> impl IntoElement {
    let store = around.store;
    let form = Form::new(around);
    let servers = store.setting(|c| {
        c.tools
            .mcp
            .servers
            .iter()
            .map(|(id, server)| (id.clone(), server.clone()))
            .collect::<Vec<Entry>>()
    });
    settings_group()
        .id("devices-mcp")
        .title("外部 MCP 工具服务器")
        .action(
            button()
                .label("添加 MCP 服务器")
                .icon(Icon::Plus)
                .tone(ButtonTone::Quiet)
                .small(true)
                .on_press(move || form.toggle()),
        )
        .child(when(form.open, move || form.view()))
        .child(each(
            servers,
            |(id, _): &Entry| id.clone(),
            move |entry, _| server(around, entry),
        ))
        .child(when(
            move || servers.with(Vec::is_empty) && !form.open.get(),
            || cell().child(aside("暂未添加外部 MCP 工具服务器")),
        ))
}

/// Changes server `id`, unless it is gone.
fn edit(
    store: Store,
    row: &SharedString,
    id: &str,
    change: impl Fn(&mut McpServerEntryConfig) + Send + Sync + 'static,
) {
    let id = id.to_owned();
    store.set(row.clone(), move |c: &mut AppConfig| {
        if let Some(server) = c.tools.mcp.servers.get_mut(&id) {
            change(server);
        }
    });
}

fn server(around: Around, entry: ReadSignal<Entry>) -> impl IntoElement {
    let store = around.store;
    let id = stored(entry.with_untracked(|(id, _)| id.clone()));
    let row = stored(SharedString::from(format!("devices-mcp-{}", id.get())));
    let name = computed(move || entry.with(|(_, s)| SharedString::from(s.name.clone())));
    let on = computed(move || entry.with(|(_, s)| s.enabled));
    let http = computed(move || entry.with(|(_, s)| s.transport == McpTransportKind::Http));
    let connection = Connection::new(around, entry);
    let open = signal(false);
    let remove = move || {
        let id = id.get();
        let keys = entry.with_untracked(|(id, s)| model::own_keys(id, s));
        store.set("", move |c| {
            c.tools.mcp.servers.remove(&id);
        });
        store.run(move |app| async move {
            for key in keys {
                commands::remove_secret(&app, key).await?;
            }
            Ok(())
        });
    };
    view()
        .child(
            setting_row()
                .id(row.get())
                .title(name)
                .note(move || {
                    let place = entry.with(|(_, s)| {
                        let kind = if s.transport == McpTransportKind::Http {
                            "远程连接"
                        } else {
                            "本机进程"
                        };
                        format!("{kind} · {}", model::server_place(s))
                    });
                    Some(match connection.tools() {
                        Some(tools) => format!("{place}\n{tools}").into(),
                        None => place.into(),
                    })
                })
                .error(move || connection.error())
                .badge(
                    badge()
                        .label(move || connection.badge().0)
                        .tone(move || connection.badge().1),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            button()
                                .label(move || {
                                    if connection.testing.get() { "正在测试…" } else { "测试连接" }
                                })
                                .small(true)
                                .busy(connection.testing)
                                .on_press(move || connection.test()),
                        )
                        .child(
                            button()
                                .label(move || if open.get() { "收起" } else { "密钥与工具" })
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .on_press(move || open.update(|o| *o = !*o)),
                        )
                        .child(
                            toggle()
                                .label(move || format!("启用 {}", name.get()))
                                .on(on)
                                .on_change(move |on: &bool| {
                                    let on = *on;
                                    edit(store, &row.get(), &id.get(), move |s| s.enabled = on);
                                }),
                        )
                        .child(removal(move || name.get(), "确认删除", remove)),
                ),
        )
        .child(when(
            move || connection.read(|r| r.warning.is_some()) == Some(true),
            move || {
                view().px(px(16.0)).pb(px(11.0)).child(caution(move || {
                    connection.read(|r| r.warning.clone()).flatten().map(SharedString::from)
                }))
            },
        ))
        .child(when(open, move || {
            view()
                .px(px(16.0))
                .pb(px(14.0))
                .gap(px(14.0))
                .child(
                    when(http, move || token(entry))
                        .otherwise(move || variables(around, entry, row.get())),
                )
                .child(notices(connection))
                .child(allowed(store, entry, row.get()))
        }))
}

/// Which of the server's tools may be called: all, until one is named.
fn allowed(store: Store, entry: ReadSignal<Entry>, row: SharedString) -> impl IntoElement {
    let id = stored(entry.with_untracked(|(id, _)| id.clone()));
    let row = stored(row);
    let tools = computed(move || entry.with(|(_, s)| s.allowed_tools.clone()));
    let typed = signal(SharedString::default());
    let add = move || {
        let tool = typed.get_untracked().trim().to_owned();
        typed.set(SharedString::default());
        if !tool.is_empty() {
            edit(store, &row.get(), &id.get(), move |s| {
                if !s.allowed_tools.contains(&tool) {
                    s.allowed_tools.push(tool.clone());
                }
            });
        }
    };
    view()
        .gap(px(8.0))
        .child(when(move || tools.with(Vec::is_empty), || aside("全部工具都可用")))
        .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
            tools,
            |tool: &String| tool.clone(),
            move |tool, _| {
                let tool = tool.get_untracked();
                let gone = tool.clone();
                nsh_base::button()
                    .accessibility_label(format!("移除工具 {tool}"))
                    .on_press(move || {
                        let gone = gone.clone();
                        edit(store, &row.get(), &id.get(), move |s| {
                            s.allowed_tools.retain(|t| *t != gone);
                        });
                    })
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(26.0))
                    .px(px(9.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme::LINE_STRONG)
                    .bg(theme::SURFACE_SUBTLE)
                    .text_color(theme::INK_SECONDARY)
                    .hover(|s| s.text_color(theme::DANGER))
                    .child(text(tool).text_size(px(12.0)))
                    .child(icon(Icon::X, 11.0))
            },
        )))
        .child(
            view()
                .flex_row()
                .gap(px(8.0))
                .child(
                    view().flex_1().child(
                        text_field()
                            .label("只用这些工具")
                            .placeholder("只想用其中几个时，填工具名")
                            .mono(true)
                            .immediate(true)
                            .value(typed)
                            .on_change(move |tool: &SharedString| typed.set(tool.clone()))
                            .on_submit(move |_: &SharedString| add()),
                    ),
                )
                .child(button().label("添加").on_press(add)),
        )
}
