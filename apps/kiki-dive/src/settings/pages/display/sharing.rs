//! Which screens a task follows, and whether it sees all of the desktop.

use kiki_dive_runtime::config::{AppConfig, SkydiveDisplayScope};
use nsh_core::prelude::*;

use super::found::{Found, Window};
use crate::{
    setting,
    settings::bound::{name_of, segmented_row, value_named},
    store::Store,
    ui::{Choice, button, segmented, select, setting_row, settings_group},
};

const SCOPE: &str = "display-scope";

fn target(c: &AppConfig, scope: SkydiveDisplayScope) -> Option<String> {
    let display = &c.skydive.display;
    match scope {
        SkydiveDisplayScope::Desktop => None,
        SkydiveDisplayScope::App => display.app_id.clone(),
        SkydiveDisplayScope::Window => display.bound_window_id.clone(),
    }
    .filter(|id| !id.trim().is_empty())
}

/// The apps with a window, each once.
fn apps(windows: &[Window]) -> Vec<Choice> {
    let mut apps: Vec<Choice> = Vec::new();
    for window in windows {
        if !window.app_id.is_empty() && !apps.iter().any(|a| a.value.as_str() == window.app_id) {
            let name = if window.app_name.is_empty() {
                &window.app_id
            } else {
                &window.app_name
            };
            apps.push(Choice::new(window.app_id.clone(), name.clone()));
        }
    }
    apps
}

fn windows(windows: &[Window]) -> Vec<Choice> {
    windows
        .iter()
        .map(|w| {
            let label = match (w.app_name.is_empty(), w.title.is_empty()) {
                (false, false) => format!("{} · {}", w.app_name, w.title),
                (false, true) => w.app_name.clone(),
                _ => w.title.clone(),
            };
            Choice::new(w.id.clone(), label)
        })
        .collect()
}

pub fn sharing(store: Store, found: Found) -> impl IntoElement {
    let saved = store.setting(|c| c.skydive.display.scope);
    // Tasks do not start on a scope without its target.
    let missing = store.setting(|c| {
        let scope = c.skydive.display.scope;
        scope != SkydiveDisplayScope::Desktop && target(c, scope).is_none()
    });
    // A narrower scope is saved with its target, not before there is one.
    let picking = signal(None::<SkydiveDisplayScope>);
    let scope = computed(move || picking.get().unwrap_or_else(|| saved.get()));
    settings_group()
        .child(segmented_row(
            "display-strategy",
            "多屏策略",
            setting!(skydive.display.strategy),
            &[
                ("primary_only", "仅主屏"),
                ("main_with_strip", "主视图 + 缩略图条"),
                ("follow_pointer", "跟随鼠标"),
            ],
        ))
        .child(
            setting_row()
                .id(SCOPE)
                .title("共享专注范围")
                .note(move || match picking.get() {
                    Some(SkydiveDisplayScope::App) => Some("选择应用后生效".into()),
                    Some(SkydiveDisplayScope::Window) => Some("选择窗口后生效".into()),
                    _ => None,
                })
                .error(move || {
                    if picking.with(Option::is_some) || !missing.get() {
                        return None;
                    }
                    Some(match saved.get() {
                        SkydiveDisplayScope::App => {
                            "还没有选定应用，SkyDive 任务无法开始。请选定，或改为整个桌面。".into()
                        }
                        _ => "还没有选定窗口，SkyDive 任务无法开始。请选定，或改为整个桌面。".into(),
                    })
                })
                .child(
                    segmented()
                        .label("共享专注范围")
                        .options(Choice::list(&[
                            ("desktop", "整个桌面"),
                            ("app", "专注一个应用"),
                            ("window", "绑定单个窗口"),
                        ]))
                        .value(move || name_of(&scope.get()))
                        .on_change(move |name: &SharedString| {
                            let Ok(scope) = value_named::<SkydiveDisplayScope>(name) else {
                                return;
                            };
                            let ready = scope == SkydiveDisplayScope::Desktop
                                || store
                                    .snapshot
                                    .with_untracked(|s| target(&s.config, scope).is_some());
                            picking.set((!ready).then_some(scope));
                            if ready {
                                store.set(SCOPE, move |c| c.skydive.display.scope = scope);
                            }
                        }),
                ),
        )
        .child(dynamic(move || {
            let scope = scope.get();
            untracked(|| match scope {
                SkydiveDisplayScope::Desktop => view().hidden().into_element(),
                scope => target_row(store, found, scope, picking).into_element(),
            })
        }))
}

fn target_row(
    store: Store,
    found: Found,
    scope: SkydiveDisplayScope,
    picking: Signal<Option<SkydiveDisplayScope>>,
) -> impl IntoElement {
    let app = scope == SkydiveDisplayScope::App;
    let (id, title, ask, none, list, away): (_, _, _, _, fn(&[Window]) -> Vec<Choice>, _) = if app {
        (
            "display-focus-app",
            "选择专注应用",
            "选择应用",
            "暂未枚举到运行中应用",
            apps,
            "未运行",
        )
    } else {
        (
            "display-focus-window",
            "绑定目标窗口",
            "选择窗口",
            "暂未枚举到可用窗口",
            windows,
            "未打开",
        )
    };
    let chosen = store.setting(move |c| target(c, scope).map(SharedString::from));
    let options = computed(move || {
        let mut options = found
            .windows
            .with(|w| list(w.as_deref().unwrap_or_default()));
        if let Some(chosen) = chosen.get()
            && found.windows.with(Option::is_some)
            && !options.iter().any(|o| o.value == chosen)
        {
            options.insert(0, Choice::new(chosen.clone(), chosen).note(away));
        }
        options
    });
    setting_row().id(id).title(title).child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                select()
                    .label(title)
                    .width(260.0)
                    .searchable(true)
                    .placeholder(move || {
                        match (options.with(Vec::is_empty), found.reading.get()) {
                            (true, true) => "正在读取",
                            (true, false) => none,
                            _ => ask,
                        }
                    })
                    .disabled(move || options.with(Vec::is_empty))
                    .options(options)
                    .value(move || chosen.get().unwrap_or_default())
                    .on_change(move |target: &SharedString| {
                        let target = target.to_string();
                        picking.set(None);
                        store.set(id, move |c| {
                            let display = &mut c.skydive.display;
                            display.scope = scope;
                            if app {
                                display.app_id = Some(target.clone());
                            } else {
                                display.bound_window_id = Some(target.clone());
                            }
                        });
                    }),
            )
            .child(when(
                move || !app && chosen.with(Option::is_some),
                move || {
                    button().label("清除绑定").small(true).on_press(move || {
                        picking.set(None);
                        store.set(id, |c| {
                            c.skydive.display.bound_window_id = None;
                            c.skydive.display.scope = SkydiveDisplayScope::Desktop;
                        });
                    })
                },
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str, app: &str, title: &str) -> Window {
        Window {
            id: id.into(),
            app_id: app.into(),
            app_name: app.to_uppercase(),
            title: title.into(),
        }
    }

    #[test]
    fn an_app_is_offered_once_and_each_window_by_itself() {
        let found = [window("1", "edit", "a.txt"), window("2", "edit", "b.txt")];
        assert_eq!(apps(&found), vec![Choice::new("edit", "EDIT")]);
        assert_eq!(
            windows(&found),
            vec![
                Choice::new("1", "EDIT · a.txt"),
                Choice::new("2", "EDIT · b.txt")
            ]
        );
    }
}
