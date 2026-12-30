//! What goes with every conversation: when it is shortened, the user's own
//! instructions, its limits and the local notes.

use kiki_dive_runtime::config::{AppConfig, DEFAULT_AUTO_COMPACT_TOKENS};
use kiki_desktop_core::commands;
use nsh_core::prelude::*;

use super::applies::{exceptions, reasons};
use crate::{
    nav::Page,
    setting,
    settings::{bound::toggle_row, job::Job},
    store::Store,
    ui::{
        ButtonTone, button, collapsible_section, number_field, setting_row, settings_group,
        text_field,
    },
};

/// What a request may take while nothing is set, in seconds.
const DEFAULT_TIMEOUT: u64 = 60;
const MICRO: f64 = 1e6;

pub fn context(store: Store) -> impl IntoElement {
    settings_group()
        .id("chat-context")
        .title("上下文")
        .note(SharedString::from(
            "对话历史超过阈值时自动压缩早期消息，保留近期上下文并节省 token；填 0 关闭自动压缩。",
        ))
        .child(auto_compact(store))
}

/// The threshold as typed.
fn tokens(text: &str) -> Result<u64, &'static str> {
    let text = text.trim();
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return Err("请输入非负整数（0 表示关闭自动压缩）。");
    }
    // The configuration file holds signed integers.
    text.parse::<i64>()
        .ok()
        .and_then(|n| u64::try_from(n).ok())
        .ok_or("数值超出安全整数范围，请输入非负整数。")
}

/// Saved by itself: a value the file has wrong is this row's error, and saving
/// a right one mends it.
fn auto_compact(store: Store) -> impl IntoElement {
    let saved = computed(move || store.snapshot.with(|s| s.chat_auto_compact_tokens));
    let broken = computed(move || {
        store
            .snapshot
            .with(|s| s.chat_auto_compact_tokens_error.clone().map(SharedString::from))
    });
    let typed = signal(None::<SharedString>);
    let saving = Job::new(store, "自动压缩阈值没有保存");
    let shown = move || {
        typed
            .get()
            .unwrap_or_else(|| saved.get().to_string().into())
    };
    let save = move |tokens: u64| {
        saving.run(
            move |app| async move { commands::save_chat_auto_compact_tokens(&app, tokens).await },
            |receipt| {
                if receipt.ok && receipt.persisted {
                    Ok(())
                } else {
                    Err(receipt.detail.unwrap_or("没有保存，请重试。".to_owned()))
                }
            },
            move |()| typed.set(None),
        );
    };
    let save_typed = move || match tokens(&untracked(shown)) {
        Ok(tokens) => save(tokens),
        Err(why) => saving.error.set(Some(why.into())),
    };
    let off = move || broken.with(Option::is_none) && saved.get() == 0;
    setting_row()
        .id("chat-auto-compact-tokens")
        .title("自动压缩阈值（tokens）")
        .note(move || {
            Some(SharedString::from(match (broken.with(Option::is_some), saved.get()) {
                (true, using) => format!("当前使用默认值：{using} tokens"),
                (false, 0) => "当前已保存：0（已关闭自动压缩）".to_owned(),
                (false, saved) => {
                    format!("当前已保存：{saved} tokens（默认 {DEFAULT_AUTO_COMPACT_TOKENS}）")
                }
            }))
        })
        .error(move || saving.error.get().or_else(|| broken.get()))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    view().w(px(120.0)).child(
                        text_field()
                            .label("自动压缩阈值（tokens）")
                            .immediate(true)
                            .value(shown)
                            .invalid(move || saving.error.with(Option::is_some))
                            .disabled(saving.busy)
                            .on_change(move |text: &SharedString| {
                                saving.error.set(None);
                                typed.set(Some(text.clone()));
                            })
                            .on_submit(move |_: &SharedString| save_typed()),
                    ),
                )
                .child(
                    button()
                        .label(move || if saving.busy.get() { "保存中…" } else { "保存" })
                        .small(true)
                        .busy(saving.busy)
                        .on_press(save_typed)
                        .accessibility_label("保存自动压缩阈值"),
                )
                .child(
                    button()
                        .label(move || {
                            if off() || broken.with(Option::is_some) {
                                "恢复默认"
                            } else {
                                "关闭压缩"
                            }
                        })
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .disabled(saving.busy)
                        .on_press(move || {
                            let restore = untracked(|| off() || broken.with(Option::is_some));
                            save(if restore { DEFAULT_AUTO_COMPACT_TOKENS } else { 0 });
                        }),
                ),
        )
}

fn timeout(config: &AppConfig) -> u64 {
    config.control.model_timeout_secs.unwrap_or(DEFAULT_TIMEOUT)
}

/// 系统提示词、费用与本机参考资料.
pub fn every_request(store: Store) -> impl IntoElement {
    let memory = store.setting(|c| c.memory.enabled);
    collapsible_section()
        .id("chat-prompt-cost")
        .title("系统提示词、费用与本机参考资料")
        .summary(store.setting(|c| {
            let time = match timeout(c) {
                0 => "单次不限超时".to_owned(),
                secs => format!("单次超时 {secs} 秒"),
            };
            let cost = match c.control.max_session_micro_usd {
                None => "费用上限未设".to_owned(),
                Some(micro) => format!("费用上限 ${:.2}", micro as f64 / MICRO),
            };
            Some(SharedString::from(format!("{time} · {cost}")))
        }))
        .child(
            setting_row().id(PROMPT).title("系统提示词").stacked(true).child(
                text_field()
                    .label("系统提示词")
                    .placeholder("可选：补充常用输出格式或约定")
                    .lines(3)
                    .value(store.setting(|c| SharedString::from(c.chat.system_prompt.clone())))
                    .on_change(move |text: &SharedString| {
                        let text = text.to_string();
                        store.set(PROMPT, move |c| c.chat.system_prompt = text.clone());
                    }),
            ),
        )
        .child(setting_row().id("chat-tools").title("通用对话工具权限").child(
            button().label("管理工作目录与权限").small(true).on_press(move || {
                store.nav.go_to_field(Page::Devices, None, "devices-chat-tools");
            }),
        ))
        .child(
            setting_row().id(TIMEOUT).title("单次请求默认超时").child(
                number_field()
                    .label("单次请求默认超时")
                    .unit("秒")
                    .min(1.0)
                    .step(10.0)
                    .zero_label(SharedString::from("不设上限"))
                    .restore(DEFAULT_TIMEOUT as f64)
                    .value(store.setting(|c| timeout(c) as f64))
                    .on_change(move |secs: &f64| {
                        // Nothing set is the default; no limit is a zero.
                        let secs = secs.round() as u64;
                        store.set(TIMEOUT, move |c| c.control.model_timeout_secs = Some(secs));
                    }),
            ),
        )
        .child(
            setting_row()
                .id(COST)
                .title("单次任务费用上限")
                .badge(exceptions(store, "control.max_session_micro_usd"))
                .note(reasons(store, "control.max_session_micro_usd"))
                .child(
                    number_field()
                        .label("单次任务费用上限")
                        .unit("USD")
                        .min(0.01)
                        .step(0.5)
                        .zero_label(SharedString::from("不设上限"))
                        .restore(5.0)
                        .value(store.setting(|c| {
                            c.control.max_session_micro_usd.map_or(0.0, |micro| micro as f64 / MICRO)
                        }))
                        .on_change(move |usd: &f64| {
                            let micro = (usd * MICRO).round() as u64;
                            store.set(COST, move |c| {
                                c.control.max_session_micro_usd = (micro > 0).then_some(micro);
                            });
                        }),
                ),
        )
        .child(
            toggle_row("chat-memory", "启用本机记忆档", setting!(memory.enabled))
                .badge(exceptions(store, "memory.enabled"))
                .note(reasons(store, "memory.enabled")),
        )
        .child(when(memory, move || {
            setting_row()
                .id(PROFILE)
                .title("记忆档名称")
                .badge(exceptions(store, "memory.profile"))
                .note(reasons(store, "memory.profile"))
                .child(
                    view().w(px(220.0)).child(
                        text_field()
                            .label("记忆档名称")
                            .placeholder("default")
                            .value(store.setting(|c| {
                                SharedString::from(c.memory.profile.as_str().to_owned())
                            }))
                            .on_change(move |name: &SharedString| {
                                let name = name.trim().to_owned();
                                store.change(PROFILE, move |c| {
                                    c.memory.profile = if name.is_empty() {
                                        Default::default()
                                    } else {
                                        name.parse().map_err(|_| {
                                            "名称请使用 48 位以内的字母、数字、下划线或连字符。"
                                        })?
                                    };
                                    Ok(())
                                });
                            }),
                    ),
                )
        }))
}

const PROMPT: &str = "chat-system-prompt";
const TIMEOUT: &str = "chat-timeout";
const COST: &str = "chat-cost";
const PROFILE: &str = "chat-memory-profile";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threshold_is_a_whole_number() {
        assert_eq!(tokens(" 0 "), Ok(0));
        assert_eq!(tokens("120000"), Ok(120_000));
        for bad in ["", "-1", "1.5", "12k", "99999999999999999999"] {
            assert!(tokens(bad).is_err(), "{bad}");
        }
    }
}
