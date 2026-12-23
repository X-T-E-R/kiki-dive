//! The keys of a server.

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::{
    super::{Around, labeled, model, problem},
    Entry, edit,
};
use crate::ui::{button, secret_field, text_field};

pub fn check_variable(variable: &str, key: &str) -> Result<(), &'static str> {
    if variable.is_empty() || key.is_empty() {
        Err("环境变量名与密钥需要同时填写。")
    } else if !model::is_variable(variable) {
        Err("环境变量名只能包含字母、数字和下划线，且不能以数字开头。")
    } else {
        Ok(())
    }
}

/// The key of a remote server.
pub fn token(entry: ReadSignal<Entry>) -> impl IntoElement {
    let id = entry.with_untracked(|(id, _)| id.clone());
    view()
        .flex_row()
        .child(labeled("访问令牌 / 密钥（可选）", own_key(&id, "访问令牌 / 密钥".into())))
}

/// The one key saved for the server `id` itself.
fn own_key(id: &str, label: SharedString) -> impl IntoElement {
    secret_field().target(format!("mcp:{id}")).label(label)
}

/// The environment variables a local server gets its keys in.
pub fn variables(around: Around, entry: ReadSignal<Entry>, row: SharedString) -> impl IntoElement {
    let id = stored(entry.with_untracked(|(id, _)| id.clone()));
    let row = stored(row);
    let variables = computed(move || {
        entry.with(|(_, s)| {
            s.env_refs
                .iter()
                .map(|(variable, key)| (variable.clone(), key.clone()))
                .collect::<Vec<_>>()
        })
    });
    // Unless a variable is named for it, it goes in one of its own name.
    let own = computed(move || {
        entry.with(|(_, s)| {
            let key = s.credential_ref.as_ref()?;
            (!s.env_refs.values().any(|k| k == key)).then(|| SharedString::from(key.clone()))
        })
    });
    view()
        .gap(px(10.0))
        .child(when(
            move || own.with(Option::is_some),
            move || {
                let name = own.get_untracked().unwrap_or_default();
                let label = SharedString::from(format!("{name} 的密钥"));
                view()
                    .flex_row()
                    .child(labeled(name, own_key(&id.get(), label)))
            },
        ))
        .child(each(
            variables,
            |variable: &(String, String)| variable.clone(),
            move |variable, _| {
                let (variable, key) = variable.get_untracked();
                let label = format!("{variable} 的密钥");
                view()
                    .flex_row()
                    .child(labeled(variable, secret_field().target(key).label(label)))
            },
        ))
        .child(new_variable(around, id, row))
}

fn new_variable(around: Around, id: Stored<String>, row: Stored<SharedString>) -> impl IntoElement {
    let store = around.store;
    let shown = Owner::current();
    let variable = signal(SharedString::default());
    let key = signal(SharedString::default());
    let error = signal(None::<SharedString>);
    let saving = signal(false);
    let save = move || {
        if saving.get_untracked() {
            return;
        }
        let name = variable.get_untracked().trim().to_owned();
        let secret = key.get_untracked().trim().to_owned();
        if let Err(message) = check_variable(&name, &secret) {
            error.set(Some(message.into()));
            return;
        }
        error.set(None);
        saving.set(true);
        let (id, row) = (id.get(), row.get());
        let target = model::key_name(&id, Some(&name));
        let under = target.clone();
        let call = store
            .call(move |app| async move { commands::save_secret(&app, under, secret).await });
        // A key that is saved is given to the server even when this is folded away,
        // or the page is left.
        store.task(async move {
            let saved = call.await;
            let shown = shown.is_live();
            batch(|| {
                if shown {
                    saving.set(false);
                }
                match saved {
                    Ok(_) => {
                        if shown {
                            variable.set(SharedString::default());
                            key.set(SharedString::default());
                        }
                        edit(store, &row, &id, move |s| {
                            s.env_refs.insert(name.clone(), target.clone());
                        });
                    }
                    Err(message) if shown => error.set(Some(message.into())),
                    Err(message) => store.fail(message),
                }
            });
        });
    };
    let field = move |draft: Signal<SharedString>| {
        text_field()
            .immediate(true)
            .mono(true)
            .disabled(saving)
            .value(draft)
            .on_change(move |text: &SharedString| draft.set(text.clone()))
            .on_submit(move |_: &SharedString| save())
    };
    view()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(8.0))
                .child(labeled(
                    "环境变量名",
                    field(variable).label("新环境变量名").placeholder("例如：GITHUB_TOKEN"),
                ))
                .child(labeled("密钥", field(key).label("新环境变量的密钥").masked(true)))
                .child(button().label("保存密钥").busy(saving).on_press(save)),
        )
        .child(problem(move || error.get()))
}
