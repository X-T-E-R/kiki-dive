//! What is wrong, over whatever page is open.

use kiki_dive_runtime::config::InvalidField;
use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use crate::{
    store::{Problem, Store},
    ui::{Tone, notice},
};

pub fn banners(store: Store) -> impl IntoElement {
    let unreadable = computed(move || {
        store.snapshot.with(|s| {
            s.config_read_error
                .clone()
                .filter(|_| !s.can_overwrite_config)
                .map(SharedString::from)
        })
    });
    let resetting = signal(false);
    let reset = move || {
        resetting.set(true);
        let call = store.call(|app| async move { commands::reset_corrupt_config_with_backup(&app).await });
        // The banner goes as soon as the file can be read again.
        store.task(async move {
            match call.await {
                Ok(_) => store.refresh(),
                Err(message) => store.fail(message),
            }
            resetting.try_set(false);
        });
    };
    let invalid = computed(move || {
        store.snapshot.with(|s| s.invalid_fields.clone())
    });
    // Those the user has seen; others show again.
    let seen = signal(Vec::new());
    let unseen = computed(move || invalid.with(|i| !i.is_empty() && seen.with(|s| s != i)));
    view()
        .gap(px(8.0))
        .child(when(
            move || unreadable.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Danger)
                    .title("配置文件读取失败，已锁定写入以保护原文件")
                    .note(unreadable)
                    .action(move || {
                        Some(if resetting.get() {
                            "正在备份并重置…".into()
                        } else {
                            "保留原件备份并重置配置".into()
                        })
                    })
                    .busy(resetting)
                    .on_action(reset)
            },
        ))
        .child(when(
            move || store.unwritten.with(Option::is_some),
            move || {
                notice()
                    .tone(Tone::Danger)
                    .title(move || {
                        let count = store.snapshot.with(|s| s.unsaved.len());
                        format!("有 {count} 项修改没能写入配置文件")
                    })
                    .note(move || {
                        let why = store.unwritten.get()?;
                        Some(format!("{why}\n关闭这条提示会放弃这些修改。").into())
                    })
                    .action(SharedString::from("重试保存"))
                    .on_action(move || store.retry())
                    .dismissable(true)
                    .on_dismiss(move || store.give_up_unwritten())
            },
        ))
        .child(when(unseen, move || {
            notice()
                .tone(Tone::Warn)
                .title(move || {
                    let count = invalid.with(Vec::len);
                    format!("配置文件里有 {count} 项不能用，这些设置正按默认值运行")
                })
                .note(move || {
                    let lines = invalid.with(|i| i.iter().map(told).collect::<Vec<_>>());
                    Some(lines.join("\n").into())
                })
                .action(SharedString::from("改为默认值"))
                .on_action(move || {
                    let keys = invalid.with_untracked(|i| i.iter().map(|f| f.path.clone()).collect());
                    store.replace_invalid(keys);
                })
                .dismissable(true)
                .on_dismiss(move || seen.set(invalid.get_untracked()))
        }))
        .child(dynamic(move || {
            store.problem.get().map(|problem| match problem {
                Problem::Failed(message) => notice()
                    .tone(Tone::Danger)
                    .title(message)
                    .dismissable(true)
                    .on_dismiss(move || store.problem.set(None)),
                Problem::NotApplied(parts) => notice()
                    .tone(Tone::Warn)
                    .title("设置已保存，但运行中的服务没有全部采用")
                    .note(SharedString::from(parts.join("\n")))
                    .action(SharedString::from("重试应用"))
                    .on_action(move || store.retry())
                    .dismissable(true)
                    .on_dismiss(move || store.problem.set(None)),
                Problem::Deferred(message) => notice()
                    .tone(Tone::Teal)
                    .title(message)
                    .dismissable(true)
                    .on_dismiss(move || store.problem.set(None)),
            })
        }))
}

/// Which entry it is, what is wrong with it, and what it says.
fn told(field: &InvalidField) -> String {
    let mut told = field.describe();
    if !field.value.is_empty() {
        told.push_str(&format!("（现在写的是 {}）", field.value));
    }
    told
}
