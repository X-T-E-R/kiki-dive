//! 本地运行日志: the end of the app's own log, or all of it.

use std::sync::Arc;

use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::mono;
use crate::{
    store::Store,
    theme,
    ui::{ButtonTone, Choice, Icon, Tone, button, cell, notice, select, settings_group},
};

const HEIGHT: f32 = 360.0;

#[derive(Clone)]
struct Log {
    path: SharedString,
    lines: Arc<[SharedString]>,
}

pub fn log(store: Store) -> impl IntoElement {
    let limit = signal(SharedString::from("500"));
    let log = resource(
        move || limit.get().parse::<usize>().ok(),
        move |limit, _| {
            store.call(move |app| async move {
                let read = tokio::task::spawn_blocking(move || {
                    commands::read_desktop_log_tail(&app, Some(limit))
                })
                .await
                .map_err(|err| format!("读取本地日志异常：{err}"))?;
                if !read.ok {
                    return Err(read.error.unwrap_or_else(|| "读取本地日志失败。".into()));
                }
                Ok(Log {
                    path: read.path.into(),
                    lines: read.lines.into_iter().map(SharedString::from).collect(),
                })
            })
        },
    );
    settings_group()
        .id("diagnostics-log")
        .title("本地运行日志（desktop.log）")
        .action(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    select()
                        .label("日志显示行数")
                        .width(140.0)
                        .options(Choice::list(&[
                            ("200", "最近 200 行"),
                            ("500", "最近 500 行"),
                            ("2000", "最近 2000 行"),
                            ("0", "全部日志"),
                        ]))
                        .value(limit)
                        .on_change(move |lines: &SharedString| limit.set(lines.clone())),
                )
                .child(
                    button()
                        .label("刷新日志")
                        .icon(Icon::RefreshCw)
                        .small(true)
                        .busy(move || log.loading())
                        .on_press(move || log.refetch()),
                )
                .child(
                    button()
                        .label("打开日志目录")
                        .icon(Icon::FolderOpen)
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .on_press(move || {
                            store.run(|app| async move { commands::open_desktop_log_dir(&app).await });
                        }),
                ),
        )
        .child(when(
            move || !log.loading() && log.with_error(|e| e.is_some()),
            move || {
                cell().child(
                    notice()
                        .tone(Tone::Danger)
                        .title(move || log.error().map(SharedString::from).unwrap_or_default()),
                )
            },
        ))
        .child(
            view()
                .h(px(HEIGHT))
                .bg(theme::CONSOLE)
                // Made anew with every reading, so it opens at the newest line.
                .child(dynamic(move || match log.get() {
                    Some(log) if !log.lines.is_empty() => lines(log.lines).into_element(),
                    Some(_) => quiet("当前日志文件暂无输出。").into_element(),
                    None if log.loading() => quiet("正在读取日志…").into_element(),
                    None => view().into_element(),
                })),
        )
        .child(when(
            move || log.with(|l| l.is_some()),
            move || {
                cell().child(
                    text(move || log.get().map(|l| l.path).unwrap_or_default())
                        .text_size(px(11.5))
                        .text_color(theme::INK_FAINT)
                        .selectable(true),
                )
            },
        ))
}

fn quiet(words: &'static str) -> impl IntoElement {
    view()
        .flex_1()
        .items_center()
        .justify_center()
        .child(text(words).text_size(px(12.0)).text_color(theme::ON_CONSOLE).opacity(0.6))
}

/// The lines, one selection over them. The log can be megabytes: only the lines
/// in view exist.
fn lines(lines: Arc<[SharedString]>) -> impl IntoElement {
    let count = lines.len();
    view().flex_1().min_h(px(0.0)).selectable(true).child(
        list(count, move |at| {
            let lines = lines.clone();
            view()
                .px(px(12.0))
                .child(mono(move || lines.get(at.index()).cloned().unwrap_or_default()))
        })
        .estimated_item_size(px(17.0))
        .initial_scroll_at_end()
        .flex_1(),
    )
}
