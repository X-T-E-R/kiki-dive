//! What is shown of the keys and of typed text.

use nsh_core::prelude::*;

use crate::{
    nav::Page,
    setting,
    settings::bound::{number_row, segmented_row, select_row, toggle_row},
    store::Store,
    theme,
    ui::{Icon, button, cell, collapsible_section, icon, notice, setting_row, text_field},
};

pub fn section(store: Store) -> impl IntoElement {
    let shown = store.setting(|c| c.ui.feedback.keystrokes);
    // A plugin that draws the keys takes them from the built-in hints.
    let taken = computed(move || {
        store
            .snapshot
            .with(|s| s.config.ui.feedback.keystrokes && !s.effective_native_feedback.keystrokes)
    });
    collapsible_section()
        .id("appearance-keystrokes")
        .title("按键与文字")
        .summary(move || {
            Some(SharedString::from(match (taken.get(), shown.get()) {
                (true, _) => "已由插件接管",
                (false, true) => "显示按键提示",
                (false, false) => "已全部隐藏",
            }))
        })
        .child(when(taken, move || {
            cell().child(
                notice()
                    .title("按键显示当前由插件接管；以下内置偏好仍会保留。")
                    .action(SharedString::from("前往插件设置"))
                    .on_action(move || store.nav.go(Page::Plugins)),
            )
        }))
        .child(toggle_row(
            "appearance-keystrokes-shown",
            "显示按键提示气泡",
            setting!(ui.feedback.keystrokes),
        ))
        .child(when(shown, move || {
            view()
                .child(segmented_row(
                    "appearance-keystroke-mode",
                    "按键提示范围",
                    setting!(ui.feedback.keystroke_mode),
                    &[("hotkeys_only", "只显示快捷键"), ("all_keys", "显示全部按键")],
                ))
                .child(number_row(
                    "appearance-pills",
                    "同屏最大气泡数",
                    setting!(ui.feedback.max_visible_pills),
                    |f| f.unit("条").min(1.0).max(20.0),
                ))
                .child(select_row(
                    "appearance-keystroke-animation",
                    "入退场动效",
                    setting!(ui.feedback.keystroke_animation),
                    &[
                        ("float", "上浮"),
                        ("fade", "渐隐"),
                        ("zoom", "缩放"),
                        ("slide", "滑动"),
                        ("none", "无动效"),
                    ],
                ))
                .child(number_row(
                    "appearance-hold",
                    "停留时长",
                    setting!(ui.feedback.hold_ms),
                    |f| f.unit("ms").step(100.0).max(60_000.0),
                ))
                .child(number_row(
                    "appearance-fade",
                    "淡出时长",
                    setting!(ui.feedback.fade_ms),
                    |f| f.unit("ms").step(50.0).max(10_000.0),
                ))
                .child(toggle_row(
                    "appearance-mask-text",
                    "额外隐藏普通文本输入",
                    setting!(ui.feedback.mask_sensitive_text),
                ))
                .child(muted_apps(store))
        }))
}

fn muted_apps(store: Store) -> impl IntoElement {
    const ID: &str = "appearance-muted-apps";
    let apps = store.setting(|c| c.ui.feedback.muted_apps.clone());
    let typed = signal(SharedString::default());
    let add = move || {
        let app = typed.get_untracked().trim().to_owned();
        typed.set(SharedString::default());
        if !app.is_empty() {
            store.set(ID, move |c| {
                let apps = &mut c.ui.feedback.muted_apps;
                if !apps.iter().any(|a| a.eq_ignore_ascii_case(&app)) {
                    apps.push(app.clone());
                }
            });
        }
    };
    setting_row().id(ID).title("不显示按键内容的应用").stacked(true).child(
        view()
            .gap(px(8.0))
            .child(view().flex_row().flex_wrap().gap(px(6.0)).child(each(
                apps,
                |app: &String| app.clone(),
                move |app, _| {
                    let app = app.get_untracked();
                    let gone = app.clone();
                    nsh_base::button()
                        .accessibility_label(format!("移除 {app}"))
                        .on_press(move || {
                            let gone = gone.clone();
                            store.set(ID, move |c| {
                                c.ui.feedback.muted_apps.retain(|a| *a != gone);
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
                        .child(text(app).text_size(px(12.0)))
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
                                .label("应用名称")
                                .placeholder("输入应用名称后回车")
                                .immediate(true)
                                .value(typed)
                                .on_change(move |name: &SharedString| typed.set(name.clone()))
                                .on_submit(move |_: &SharedString| add()),
                        ),
                    )
                    .child(button().label("添加").icon(Icon::Plus).on_press(add)),
            ),
    )
}
