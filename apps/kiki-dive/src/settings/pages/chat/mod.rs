//! 通用对话: the model services, which one answers, and what goes with every
//! conversation.

pub mod applies;
mod context;
mod form;
mod order;
mod probe;
mod roles;
mod service;
mod services;

use kiki_dive_runtime::config::{DefaultEngine, ProviderConfig};
use kiki_desktop_core::{
    DesktopApp,
    commands::ProviderUse,
};
use nsh_core::prelude::*;

use self::{form::Form, service::KINDS};
use crate::{
    settings::{default_engine_badge, page_title},
    store::{Store, store},
    theme,
    ui::{Icon, Tone, button, notice, setting_row, settings_group},
};

/// What the parts of the page share.
#[derive(Clone, Copy)]
struct Chat {
    store: Store,
    /// The form that is open.
    form: Signal<Option<Form>>,
    /// What was just done.
    said: Signal<Option<SharedString>>,
    /// The service the user is asked about.
    removal: Signal<Option<Removal>>,
    removing: Signal<bool>,
    page: Owner,
}

/// A service to remove, and the uses that end with it.
#[derive(Clone, Debug, PartialEq)]
struct Removal {
    id: String,
    uses: Vec<ProviderUse>,
    /// Its key goes too.
    with_key: bool,
}

pub fn page() -> impl IntoElement {
    let store = store();
    let chat = Chat {
        store,
        form: signal(None),
        said: signal(None),
        removal: signal(None),
        removing: signal(false),
        page: Owner::current(),
    };
    effect(move || {
        // Removed by another program, a service takes its form along.
        let gone = chat.form.with(|f| match f {
            Some(Form::Edit(id)) => store.snapshot.with(|s| !s.config.providers.contains_key(id)),
            _ => false,
        });
        if gone {
            chat.form.set(None);
        }
    });
    let empty = store.setting(|c| c.providers.is_empty());
    let adding = computed(move || chat.form.with(|f| matches!(f, Some(Form::New(_)))));
    let default = store.setting(|c| c.control.default_engine == Some(DefaultEngine::Chat));
    view()
        .gap(px(18.0))
        .child(page_title(
            "通用对话",
            Some(default_engine_badge(move || default.get())),
            None::<View>,
        ))
        .child(when(move || chat.said.with(Option::is_some), move || {
            notice()
                .tone(Tone::Ok)
                .title(move || chat.said.get().unwrap_or_default())
                .action(SharedString::from("知道了"))
                .on_action(move || chat.said.set(None))
        }))
        .child(when(adding, move || form::adding(chat)))
        .child(when(move || empty.get() && !adding.get(), move || templates(chat)))
        .child(when(
            move || !empty.get(),
            move || {
                view()
                    .gap(px(18.0))
                    .child(order::order(chat, adding))
                    .child(services::services(chat))
            },
        ))
        .child(context::context(store))
        .child(roles::roles(store))
        .child(context::every_request(store))
}

/// The kinds of service, while there is none.
fn templates(chat: Chat) -> impl IntoElement {
    settings_group().title("首选与备用").child(
        setting_row()
            .id("chat-primary-model")
            .title("添加一个模型服务")
            .stacked(true)
            .child(
                view().flex_row().flex_wrap().gap(px(8.0)).children(KINDS.iter().map(|kind| {
                    nsh_base::button()
                        .accessibility_label(kind.card)
                        .on_press(move || chat.form.set(Some(Form::New(kind))))
                        .flex_1()
                        .min_w(px(190.0))
                        .gap(px(2.0))
                        .px(px(14.0))
                        .py(px(11.0))
                        .rounded(px(9.0))
                        .border_1()
                        .border_color(theme::LINE_STRONG)
                        .bg(theme::SURFACE)
                        .hover(|s| s.bg(theme::SURFACE_SUBTLE))
                        .active(|s| s.opacity(0.75))
                        .focus_visible(|s| {
                            s.outline(px(2.0)).outline_offset(px(1.0)).outline_color(theme::CONTROL)
                        })
                        .child(
                            text(kind.card)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme::INK),
                        )
                        .child(
                            text(kind.note)
                                .text_size(px(12.0))
                                .text_color(theme::INK_SECONDARY),
                        )
                })),
            ),
    )
}

fn add_button(chat: Chat) -> impl IntoElement {
    button()
        .label("添加服务")
        .icon(Icon::Plus)
        .small(true)
        // One form at a time: opening another would drop this one's text.
        .disabled(move || chat.form.with(Option::is_some))
        .on_press(move || chat.form.set(Some(Form::New(&KINDS[0]))))
}

const GONE: &str = "这个服务已被移除。";

/// The service `id` as it is saved now, for a change of a part of it.
fn saved(app: &DesktopApp, id: &str) -> Result<ProviderConfig, String> {
    app.load_config().providers.remove(id).ok_or_else(|| GONE.to_owned())
}
