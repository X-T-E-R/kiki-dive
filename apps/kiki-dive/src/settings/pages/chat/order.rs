//! 首选与备用: which service answers, and which are asked when it cannot.

use kiki_dive_runtime::config::{AppConfig, RoleRoute};
use nsh_core::prelude::*;

use super::{
    Chat, add_button,
    service::{make_primary, route_model, service, services},
};
use crate::{
    store::Store,
    theme,
    ui::{Choice, Icon, Tone, badge, icon_button, notice, select, setting_row, settings_group},
};

const PRIMARY: &str = "chat-primary-model";
const FALLBACKS: &str = "chat-fallbacks";

pub fn order(chat: Chat, adding: Memo<bool>) -> impl IntoElement {
    let store = chat.store;
    let order = store.setting(fallbacks);
    let more = store.setting(|c| {
        services(c)
            .into_iter()
            .filter(|s| {
                c.routing.brain.provider() != s.id
                    && !c.routing.brain_fallbacks.iter().any(|r| r.provider() == s.id)
            })
            .map(|s| Choice::new(s.id, s.name))
            .collect::<Vec<_>>()
    });
    settings_group()
        .title("首选与备用")
        .action(view().child(when(move || !adding.get(), move || add_button(chat))))
        .child(primary(store))
        .child(when(
            move || order.with(|o| !o.is_empty()) || more.with(|m| !m.is_empty()),
            move || {
                setting_row().id(FALLBACKS).title("备用顺序").stacked(true).child(
                    view()
                        .gap(px(8.0))
                        .child(each(order, |f: &Fallback| f.key.clone(), move |f, at| {
                            fallback(store, order, f, at)
                        }))
                        .child(when(move || more.with(|m| !m.is_empty()), move || {
                            select()
                                .label("加入备用")
                                .placeholder("加入备用")
                                .options(more)
                                .width(240.0)
                                .on_change(move |id: &SharedString| {
                                    let id = id.to_string();
                                    store.set(FALLBACKS, move |c| {
                                        let known = c.providers.contains_key(&id);
                                        let order = &mut c.routing.brain_fallbacks;
                                        if known && !order.iter().any(|r| r.provider() == id) {
                                            order.push(RoleRoute::Named(id.clone()));
                                        }
                                    });
                                })
                        })),
                )
            },
        ))
}

fn primary(store: Store) -> impl IntoElement {
    let options = store.setting(|c| {
        services(c)
            .into_iter()
            .map(|s| Choice::new(s.id, s.name).note(s.model))
            .collect::<Vec<_>>()
    });
    // A model written into the route wins over the service's own.
    let other_model = store.setting(|c| match &c.routing.brain {
        RoleRoute::WithModel { provider, model } => {
            let own = service(c, provider)?.model;
            (own.as_str() != model).then(|| (SharedString::from(model.clone()), own))
        }
        RoleRoute::Named(_) => None,
    });
    view()
        .child(
            setting_row().id(PRIMARY).title("首选模型").child(
                select()
                    .label("首选模型")
                    .options(options)
                    .width(280.0)
                    .value(store.setting(|c| SharedString::from(c.routing.brain.provider().to_owned())))
                    .on_change(move |id: &SharedString| {
                        let id = id.clone();
                        store.change(PRIMARY, move |c| make_primary(c, &id));
                    }),
            ),
        )
        .child(when(move || other_model.with(Option::is_some), move || {
            view().px(px(16.0)).pb(px(12.0)).child(
                notice()
                    .tone(Tone::Neutral)
                    .title(move || {
                        let (model, _) = other_model.get().unwrap_or_default();
                        format!("首选模型实际使用 {model}")
                    })
                    .action(move || {
                        let (_, own) = other_model.get().unwrap_or_default();
                        Some(SharedString::from(format!("改用 {own}")))
                    })
                    .on_action(move || {
                        store.set(PRIMARY, |c| {
                            c.routing.brain = RoleRoute::Named(c.routing.brain.provider().to_owned());
                        });
                    }),
            )
        }))
}

/// One of the services asked when the first cannot answer.
#[derive(Clone, PartialEq)]
struct Fallback {
    /// The service, and which of its entries this is.
    key: (String, usize),
    name: SharedString,
    model: SharedString,
    gone: bool,
}

fn fallbacks(config: &AppConfig) -> Vec<Fallback> {
    let order = &config.routing.brain_fallbacks;
    order
        .iter()
        .enumerate()
        .map(|(at, route)| {
            let id = route.provider();
            let found = service(config, id);
            Fallback {
                key: (
                    id.to_owned(),
                    order[..at].iter().filter(|r| r.provider() == id).count(),
                ),
                gone: found.is_none(),
                name: found.map_or_else(|| id.to_owned().into(), |s| s.name),
                model: route_model(config, route),
            }
        })
        .collect()
}

/// Where the entry `key` names is now.
fn place(config: &AppConfig, (id, nth): &(String, usize)) -> Option<usize> {
    let order = config.routing.brain_fallbacks.iter().enumerate();
    order.filter(|(_, r)| r.provider() == id).nth(*nth).map(|(at, _)| at)
}

fn fallback(
    store: Store,
    order: Memo<Vec<Fallback>>,
    item: ReadSignal<Fallback>,
    at: ReadSignal<usize>,
) -> impl IntoElement {
    let key = item.with_untracked(|f| f.key.clone());
    let shift = move |by: isize| {
        let key = key.clone();
        move || {
            let key = key.clone();
            store.set(FALLBACKS, move |c| {
                let Some(from) = place(c, &key) else { return };
                let order = &mut c.routing.brain_fallbacks;
                if let Some(to) = from.checked_add_signed(by).filter(|to| *to < order.len()) {
                    order.swap(from, to);
                }
            });
        }
    };
    let key = item.with_untracked(|f| f.key.clone());
    let label = move |what: &'static str| move || item.with(|f| format!("{what} {}", f.name));
    view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_h(px(34.0))
        .pl(px(12.0))
        .pr(px(4.0))
        .rounded(px(8.0))
        .bg(theme::SURFACE_SUBTLE)
        .child(
            text(move || (at.get() + 1).to_string())
                .tabular_nums()
                .text_size(px(12.0))
                .text_color(theme::INK_FAINT),
        )
        .child(
            text(move || item.with(|f| f.name.clone()))
                .number_of_lines(1)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::INK),
        )
        .child(
            text(move || item.with(|f| f.model.clone()))
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(12.0))
                .text_color(theme::INK_SECONDARY),
        )
        .child(when(move || item.with(|f| f.gone), || {
            badge().label("服务已不存在").tone(Tone::Danger)
        }))
        .child(
            icon_button()
                .icon(Icon::ArrowUp)
                .label(label("上移"))
                .disabled(move || at.get() == 0)
                .on_press(shift(-1)),
        )
        .child(
            icon_button()
                .icon(Icon::ArrowDown)
                .label(label("下移"))
                .disabled(move || at.get() + 1 >= order.with(Vec::len))
                .on_press(shift(1)),
        )
        .child(
            icon_button()
                .icon(Icon::X)
                .label(label("移出备用"))
                .on_press(move || {
                    let key = key.clone();
                    store.set(FALLBACKS, move |c| {
                        if let Some(at) = place(c, &key) {
                            c.routing.brain_fallbacks.remove(at);
                        }
                    });
                }),
        )
}
