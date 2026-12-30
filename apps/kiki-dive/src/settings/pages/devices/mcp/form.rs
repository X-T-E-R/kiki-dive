//! The form that adds a server.

use kiki_dive_runtime::config::{McpServerEntryConfig, McpTransportKind};
use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::{
    super::{Around, forgive, labeled, model, problem, reopen_when_refused},
    keys::check_variable,
};
use crate::{
    store::Store,
    ui::{ButtonTone, Choice, button, cell, segmented, text_field},
};

/// Its id: a server that is refused is so under it.
const FORM: &str = "devices-mcp-add";

/// The form that adds a server. What is typed stays until it is saved.
#[derive(Clone, Copy)]
pub struct Form {
    around: Around,
    store: Store,
    pub open: Signal<bool>,
    http: Signal<bool>,
    name: Signal<SharedString>,
    place: Signal<SharedString>,
    variable: Signal<SharedString>,
    key: Signal<SharedString>,
    error: Signal<Option<SharedString>>,
    /// Why the backend did not keep it.
    refused: Memo<Option<SharedString>>,
    saving: Signal<bool>,
}

impl Form {
    pub fn new(around: Around) -> Self {
        let store = around.store;
        let open = signal(false);
        Self {
            around,
            store,
            open,
            http: signal(false),
            name: signal(SharedString::default()),
            place: signal(SharedString::default()),
            variable: signal(SharedString::default()),
            key: signal(SharedString::default()),
            error: signal(None),
            refused: reopen_when_refused(store, FORM, move || open.set(true)),
            saving: signal(false),
        }
    }

    pub fn toggle(self) {
        if self.open.get_untracked() {
            self.open.set(false);
            return;
        }
        forgive(self.store, FORM);
        batch(|| {
            for draft in [self.name, self.place, self.variable, self.key] {
                draft.set(SharedString::default());
            }
            self.error.set(None);
            self.open.set(true);
        });
    }

    /// The server as typed, but for its key.
    fn server(self) -> Result<McpServerEntryConfig, &'static str> {
        const INCOMPLETE: &str = "请填写服务器名称与启动命令或地址。";
        let name = self.name.get_untracked().trim().to_owned();
        let place = self.place.get_untracked().trim().to_owned();
        if name.is_empty() || place.is_empty() {
            return Err(INCOMPLETE);
        }
        let mut server = McpServerEntryConfig { name, ..Default::default() };
        if self.http.get_untracked() {
            if !["http://", "https://"].iter().any(|s| {
                place.get(..s.len()).is_some_and(|start| start.eq_ignore_ascii_case(s)) && place.len() > s.len()
            }) {
                return Err("服务器地址需以 http:// 或 https:// 开头。");
            }
            server.transport = McpTransportKind::Http;
            server.url = Some(place);
        } else {
            let mut words = model::words(&place)?.into_iter();
            server.command = Some(words.next().filter(|c| !c.is_empty()).ok_or(INCOMPLETE)?);
            server.args = words.collect();
        }
        Ok(server)
    }

    fn save(self) {
        if self.saving.get_untracked() {
            return;
        }
        let (store, page) = (self.store, self.around.page);
        let key = self.key.get_untracked().trim().to_owned();
        let id = store
            .snapshot
            .with_untracked(|s| model::server_id(&self.name.get_untracked(), &s.config.tools.mcp.servers));
        let ready = self.server().and_then(|mut server| {
            let http = server.transport == McpTransportKind::Http;
            let variable = self.variable.get_untracked().trim().to_owned();
            if http {
                let stored = model::key_name(&id, None);
                server.credential_ref = (!key.is_empty()).then(|| stored.clone());
                return Ok((server, stored));
            }
            if key.is_empty() && variable.is_empty() {
                return Ok((server, String::new()));
            }
            check_variable(&variable, &key)?;
            let stored = model::key_name(&id, Some(&variable));
            server.env_refs.insert(variable, stored.clone());
            Ok((server, stored))
        });
        let (server, stored) = match ready {
            Ok(ready) => ready,
            Err(message) => {
                self.error.set(Some(message.into()));
                return;
            }
        };
        self.error.set(None);
        let add = move || {
            if page.is_live() {
                self.open.set(false);
            }
            store.set(FORM, move |c| {
                c.tools.mcp.servers.insert(id.clone(), server.clone());
            });
        };
        if key.is_empty() {
            add();
            return;
        }
        // The key first: a server that names a key which is not there never starts.
        self.saving.set(true);
        let call = store
            .call(move |app| async move { commands::save_secret(&app, stored, key).await });
        store.task(async move {
            let saved = call.await;
            let shown = page.is_live();
            if shown {
                self.saving.set(false);
            }
            match saved {
                Ok(_) => add(),
                Err(message) if shown => self.error.set(Some(message.into())),
                Err(message) => store.fail(format!("服务器没有添加：{message}")),
            }
        });
    }

    pub fn view(self) -> impl IntoElement {
        let Self { http, name, place, variable, key, error, refused, saving, .. } = self;
        let field = move |draft: Signal<SharedString>| {
            text_field()
                .immediate(true)
                .disabled(saving)
                .value(draft)
                .on_change(move |text: &SharedString| draft.set(text.clone()))
                .on_submit(move |_: &SharedString| self.save())
        };
        let place_label = move || if http.get() { "服务器地址" } else { "启动命令与参数" };
        cell()
            .child(
                view().flex_row().child(
                    segmented()
                        .label("传输方式")
                        .options(Choice::list(&[("stdio", "本机进程"), ("http", "远程连接")]))
                        .value(move || SharedString::from(if http.get() { "http" } else { "stdio" }))
                        .on_change(move |kind: &SharedString| {
                            batch(|| {
                                http.set(kind.as_str() == "http");
                                error.set(None);
                            });
                        }),
                ),
            )
            .child(labeled(
                "服务器名称",
                field(name).label("服务器名称").placeholder("例如：文档检索"),
            ))
            .child(labeled(
                place_label,
                field(place)
                    .label(place_label)
                    .mono(true)
                    .placeholder(move || {
                        if http.get() {
                            "https://mcp.example.com"
                        } else {
                            "例如：npx -y @modelcontextprotocol/server-filesystem"
                        }
                    }),
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(12.0))
                    .child(when(
                        move || !http.get(),
                        move || {
                            labeled(
                                "环境变量名（可选）",
                                field(variable)
                                    .label("环境变量名")
                                    .mono(true)
                                    .placeholder("例如：GITHUB_TOKEN"),
                            )
                        },
                    ))
                    .child(labeled(
                        "访问令牌 / 密钥（可选）",
                        field(key).label("访问令牌 / 密钥").mono(true).masked(true),
                    )),
            )
            .child(problem(move || error.get().or_else(|| refused.get())))
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        button()
                            .label("添加服务器")
                            .tone(ButtonTone::Primary)
                            .small(true)
                            .busy(saving)
                            .on_press(move || self.save()),
                    )
                    .child(
                        button()
                            .label("取消")
                            .tone(ButtonTone::Quiet)
                            .small(true)
                            .disabled(saving)
                            .on_press(move || self.open.set(false)),
                    ),
            )
    }
}
