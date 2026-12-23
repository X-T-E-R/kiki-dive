//! 脱敏诊断包: what the backend says of this machine with its secrets taken out,
//! to read, copy or save.

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::mono;
use crate::{
    store::Store,
    theme,
    ui::{Icon, Tone, button, cell, notice, setting_row, settings_group},
};

#[derive(Clone, Copy, PartialEq)]
enum Work {
    Preview,
    Copy,
    Save,
}

pub fn export(store: Store) -> impl IntoElement {
    let preview = signal(None::<SharedString>);
    let working = signal(None::<Work>);
    let said = signal(None::<(Tone, SharedString)>);
    let start = move |work: Work| {
        batch(|| {
            working.set(Some(work));
            said.set(None);
        });
    };
    let here = Owner::current();
    let end = move |result: Result<Option<SharedString>, SharedString>| {
        if !here.is_live() {
            if let Err(message) = result {
                store.fail(message);
            }
            return;
        }
        batch(|| {
            working.set(None);
            said.set(match result {
                Ok(message) => message.map(|m| (Tone::Ok, m)),
                Err(message) => Some((Tone::Danger, message)),
            });
        });
    };
    let read = move || {
        store.call(|app| async move { commands::export_redacted_diagnostics(&app).await })
    };
    let show = move || {
        if preview.with_untracked(Option::is_some) {
            preview.set(None);
            return;
        }
        start(Work::Preview);
        let text = read();
        spawn(async move {
            end(match text.await {
                Ok(text) => {
                    preview.set(Some(text.into()));
                    Ok(None)
                }
                Err(message) => Err(message.into()),
            });
        });
    };
    let copy = move || {
        start(Work::Copy);
        let text = read();
        store.task(async move {
            let text = match text.await {
                Ok(text) => text,
                Err(message) => return end(Err(message.into())),
            };
            end(if set_clipboard_text(text.clone()).await == ClipboardWrite::Failed {
                if !here.is_live() {
                    return end(Err("诊断摘要没有复制：剪贴板写入失败。".into()));
                }
                preview.set(Some(text.into()));
                Err("剪贴板写入失败，请手动选中下方预览内容复制。".into())
            } else {
                Ok(Some("已复制脱敏诊断摘要到剪贴板。".into()))
            });
        });
    };
    let save = move || {
        start(Work::Save);
        let saved =
            store.call(|app| async move { commands::save_diagnostic_file(&app, None).await });
        store.task(async move {
            end(match saved.await {
                Ok(file) if file.saved => Ok(Some(format!("已导出诊断文件：{}", file.path).into())),
                Ok(_) => Err("诊断文件没有写入。".into()),
                Err(message) => Err(message.into()),
            });
        });
    };
    let action = move |work: Work, label: &'static str, icon: Icon| {
        button()
            .label(label)
            .icon(icon)
            .small(true)
            .busy(move || working.get() == Some(work))
            .disabled(move || working.with(Option::is_some))
    };
    settings_group()
        .id("diagnostics-export")
        .title("脱敏诊断包")
        .child(
            setting_row()
                .title("预览、复制或导出")
                .note(SharedString::from("自动移除所有 API 密钥、令牌与登录凭据。"))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(
                            action(Work::Preview, "预览范围", Icon::FileText)
                                .label(move || {
                                    if preview.with(Option::is_some) { "收起预览" } else { "预览范围" }
                                })
                                .on_press(show),
                        )
                        .child(action(Work::Copy, "复制摘要", Icon::Copy).on_press(copy))
                        .child(action(Work::Save, "导出诊断文件", Icon::Download).on_press(save)),
                ),
        )
        .child(when(
            move || said.with(Option::is_some),
            move || {
                cell().child(
                    notice()
                        .tone(move || said.with(|s| s.as_ref().map(|s| s.0)).unwrap_or_default())
                        .title(move || said.with(|s| s.as_ref().map(|s| s.1.clone())).unwrap_or_default())
                        .dismissable(true)
                        .on_dismiss(move || said.set(None)),
                )
            },
        ))
        .child(when(
            move || preview.with(Option::is_some),
            move || {
                cell().child(
                    scroll()
                        .h(px(280.0))
                        .rounded(px(8.0))
                        .bg(theme::CONSOLE)
                        .child(
                            mono(move || preview.get().unwrap_or_default())
                                .p(px(12.0))
                                .selectable(true),
                        ),
                )
            },
        ))
}
