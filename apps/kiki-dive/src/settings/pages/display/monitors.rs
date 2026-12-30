//! The screens: where they stand, which are shared, and which one is the main
//! view.

use kiki_dive_runtime::config::AppConfig;
use nsh_core::prelude::*;

use super::found::{Found, Monitor};
use crate::{
    store::Store,
    theme,
    ui::{ButtonTone, Tone, badge, button, cell, notice, settings_group, toggle},
};

pub const ID: &str = "display-monitors";
const FOLLOW: &str = "跟随主显示器";

/// The frame the screens are drawn in.
const FRAME: (f32, f32) = (360.0, 128.0);
const INSET: f32 = 12.0;
const LEAST: (f32, f32) = (24.0, 20.0);

/// A screen's place in the frame: left, top, width, height.
type Place = (f32, f32, f32, f32);

/// The screens as they stand, scaled into the frame and centered in it.
fn plan(monitors: &[Monitor]) -> Vec<Place> {
    let bound = |low: fn(&Monitor) -> f32, high: fn(&Monitor) -> f32| {
        let from = monitors.iter().map(low).fold(f32::INFINITY, f32::min);
        let to = monitors.iter().map(high).fold(f32::NEG_INFINITY, f32::max);
        (from, (to - from).max(1.0))
    };
    let (left, width) = bound(|m| m.x as f32, |m| m.x as f32 + m.width as f32);
    let (top, height) = bound(|m| m.y as f32, |m| m.y as f32 + m.height as f32);
    let room = (FRAME.0 - 2.0 * INSET, FRAME.1 - 2.0 * INSET);
    let scale = (room.0 / width).min(room.1 / height);
    let origin = (
        (FRAME.0 - width * scale) / 2.0,
        (FRAME.1 - height * scale) / 2.0,
    );
    monitors
        .iter()
        .map(|m| {
            (
                origin.0 + (m.x as f32 - left) * scale,
                origin.1 + (m.y as f32 - top) * scale,
                (m.width as f32 * scale).max(LEAST.0),
                (m.height as f32 * scale).max(LEAST.1),
            )
        })
        .collect()
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn shared(allowed: Option<&[String]>, id: &str) -> bool {
    allowed.is_none_or(|ids| ids.iter().any(|a| same(a, id)))
}

/// The list of shared screens with `id` in it or not. No list shares all of
/// them, those yet to be connected too; a list, once there is one, stays one.
fn with_shared(allowed: Option<Vec<String>>, all: &[String], id: &str, on: bool) -> Option<Vec<String>> {
    match (allowed, on) {
        (None, true) => None,
        (None, false) => Some(all.iter().filter(|m| !same(m, id)).cloned().collect()),
        (Some(mut ids), on) => {
            ids.retain(|m| !same(m, id));
            if on {
                ids.push(id.to_owned());
            }
            Some(ids)
        }
    }
}

/// The screen a task looks at: the one chosen, else the primary one if it is
/// shared, else the first that is.
fn main_view<'a>(
    monitors: &'a [Monitor],
    chosen: Option<&str>,
    allowed: Option<&[String]>,
) -> Option<&'a Monitor> {
    if let Some(chosen) = chosen {
        return monitors.iter().find(|m| same(&m.id, chosen));
    }
    let mut open = monitors.iter().filter(|m| shared(allowed, &m.id));
    let first = open.clone().next();
    open.find(|m| m.primary).or(first)
}

fn chosen(c: &AppConfig) -> Option<String> {
    c.control.monitor_id.clone().filter(|id| !id.trim().is_empty())
}

pub fn monitors(store: Store, found: Found) -> impl IntoElement {
    let allowed = store.setting(|c| c.skydive.display.allowed_monitor_ids.clone());
    let chosen = store.setting(chosen);
    let main = computed(move || {
        let (chosen, allowed) = (chosen.get(), allowed.get());
        found.monitors.with(|monitors| {
            main_view(
                monitors.as_deref().unwrap_or_default(),
                chosen.as_deref(),
                allowed.as_deref(),
            )
            .map(|m| m.id.clone())
        })
    });
    let screens = Screens {
        store,
        found,
        allowed,
        main,
        refused: signal(false),
    };
    let any = computed(move || found.monitors.with(|m| m.as_ref().is_some_and(|m| !m.is_empty())));
    let none_shared = computed(move || allowed.with(|a| a.as_ref().is_some_and(Vec::is_empty)));
    // Tasks do not start on a screen that is not there.
    let gone = computed(move || any.get() && chosen.with(Option::is_some) && main.with(Option::is_none));
    settings_group()
        .id(ID)
        .title("本机显示器与共享范围")
        .child(
            when(any, move || {
                view()
                    .child(cell().child(diagram(screens)))
                    .child(each(
                        move || found.monitors.get().unwrap_or_default(),
                        |m: &Monitor| m.id.clone(),
                        move |monitor, index| row(screens, monitor, index),
                    ))
            })
            .otherwise(move || {
                cell()
                    .items_center()
                    .py(px(24.0))
                    .gap(px(4.0))
                    .child(
                        text(move || {
                            if found.reading.get() {
                                "正在读取显示器排布"
                            } else {
                                "尚未读取到显示器排布"
                            }
                        })
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .child(when(
                        move || !found.reading.get(),
                        || {
                            text("在桌面应用中连接本机控制服务后将自动显示已授权的屏幕。")
                                .text_size(px(12.0))
                                .text_color(theme::INK_SECONDARY)
                        },
                    ))
            }),
        )
        .child(when(screens.refused, || {
            cell().child(
                text("请先勾选该显示器的「允许共享」，再设为主视图。")
                    .role(AccessibilityRole::Alert)
                    .text_size(px(12.0))
                    .text_color(theme::DANGER),
            )
        }))
        .child(when(none_shared, move || {
            cell().child(
                notice()
                    .tone(Tone::Warn)
                    .title("当前未勾选任何屏幕；请选择允许共享的屏幕或恢复全部共享。")
                    .action(SharedString::from("共享全部屏幕"))
                    .on_action(move || {
                        store.set(ID, |c| c.skydive.display.allowed_monitor_ids = None);
                    }),
            )
        }))
        .child(when(gone, move || {
            cell().child(
                notice()
                    .tone(Tone::Warn)
                    .title("设为主视图的显示器当前未连接。")
                    .action(SharedString::from(FOLLOW))
                    .on_action(move || store.set(ID, |c| c.control.monitor_id = None)),
            )
        }))
        .child(when(
            move || any.get() && !gone.get(),
            move || {
                cell().child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(super::caption("主视图"))
                        .child(
                            when(
                                move || chosen.with(Option::is_some),
                                move || {
                                    button()
                                        .label(FOLLOW)
                                        .small(true)
                                        .tone(ButtonTone::Quiet)
                                        .on_press(move || {
                                            store.set(ID, |c| c.control.monitor_id = None);
                                        })
                                },
                            )
                            .otherwise(|| {
                                text(FOLLOW).text_size(px(12.5)).text_color(theme::INK)
                            }),
                        ),
                )
            },
        ))
}

#[derive(Clone, Copy)]
struct Screens {
    store: Store,
    found: Found,
    allowed: Memo<Option<Vec<String>>>,
    /// The main view's id.
    main: Memo<Option<String>>,
    /// A screen that is not shared was asked to be the main view.
    refused: Signal<bool>,
}

impl Screens {
    fn shares(self, id: &str) -> bool {
        self.allowed.with(|a| shared(a.as_deref(), id))
    }

    fn is_main(self, id: &str) -> bool {
        self.main.with(|m| m.as_deref().is_some_and(|m| same(m, id)))
    }

    fn look_at(self, id: &str) {
        let shares = untracked(|| self.shares(id));
        self.refused.set(!shares);
        if shares {
            let id = id.to_owned();
            self.store
                .set(ID, move |c| c.control.monitor_id = Some(id.clone()));
        }
    }

    fn share(self, id: &str, on: bool) {
        self.refused.set(false);
        let id = id.to_owned();
        let all: Vec<String> = self.found.monitors.with_untracked(|m| {
            m.iter().flatten().map(|m| m.id.clone()).collect()
        });
        self.store.set(ID, move |c| {
            let display = &mut c.skydive.display;
            display.allowed_monitor_ids =
                with_shared(display.allowed_monitor_ids.take(), &all, &id, on);
            // Tasks do not start on a main view they may not see.
            if !on && c.control.monitor_id.as_deref().is_some_and(|main| same(main, &id)) {
                c.control.monitor_id = None;
            }
        });
    }
}

fn diagram(screens: Screens) -> impl IntoElement {
    let places = computed(move || {
        screens.found.monitors.with(|monitors| {
            let monitors = monitors.as_deref().unwrap_or_default();
            monitors
                .iter()
                .cloned()
                .zip(plan(monitors))
                .collect::<Vec<(Monitor, Place)>>()
        })
    });
    view()
        .self_center()
        .relative()
        .w(px(FRAME.0))
        .h(px(FRAME.1))
        .rounded(px(9.0))
        .bg(theme::SURFACE_SUBTLE)
        .child(each(
            places,
            |(monitor, _): &(Monitor, Place)| monitor.id.clone(),
            move |item, index| {
                let id = stored(item.with_untracked(|(m, _)| m.id.clone()));
                let main = computed(move || screens.is_main(&id.get()));
                let shares = computed(move || screens.shares(&id.get()));
                nsh_base::button()
                    .accessibility_label(move || {
                        Some(item.with(|(m, _)| format!("排布图：{}", m.name)).into())
                    })
                    .on_press(move || screens.look_at(&id.get()))
                    .absolute()
                    .left(move || px(item.with(|(_, p)| p.0)))
                    .top(move || px(item.with(|(_, p)| p.1)))
                    .w(move || px(item.with(|(_, p)| p.2)))
                    .h(move || px(item.with(|(_, p)| p.3)))
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(theme::LINE_STRONG)
                    .bg(theme::SURFACE)
                    .text_color(theme::INK)
                    .style_when(main, |s| s.border_color(theme::CONTROL).bg(theme::ACCENT_WASH))
                    .style_when(move || !shares.get(), |s| s.opacity(0.4))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                    .child(
                        text(move || (index.get() + 1).to_string())
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM),
                    )
            },
        ))
}

fn row(screens: Screens, monitor: ReadSignal<Monitor>, index: ReadSignal<usize>) -> impl IntoElement {
    let id = stored(monitor.with_untracked(|m| m.id.clone()));
    let main = computed(move || screens.is_main(&id.get()));
    let shares = computed(move || screens.shares(&id.get()));
    let name = move || monitor.with(|m| m.name.clone());
    view()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .border_t_1()
        .border_color(theme::LINE)
        .pr(px(16.0))
        .child(
            nsh_base::button()
                .accessibility_label(move || Some(format!("设为主视图：{}", name()).into()))
                .on_press(move || screens.look_at(&id.get()))
                .flex_1()
                .min_w(px(0.0))
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .min_h(px(52.0))
                .pl(px(16.0))
                .py(px(9.0))
                .hover(|s| s.bg(theme::WASH))
                .focus_visible(|s| {
                    s.outline(px(2.0))
                        .outline_offset(px(-2.0))
                        .outline_color(theme::CONTROL)
                })
                .style_when(move || !shares.get(), |s| s.opacity(0.6))
                .child(
                    text(move || (index.get() + 1).to_string())
                        .w(px(16.0))
                        .tabular_nums()
                        .text_size(px(12.5))
                        .text_color(theme::INK_FAINT),
                )
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(2.0))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    text(name)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::INK),
                                )
                                .child(when(
                                    move || monitor.with(|m| m.primary),
                                    || badge().label("主屏"),
                                ))
                                .child(when(main, || badge().label("主视图").tone(Tone::Ok))),
                        )
                        .child(
                            text(move || {
                                monitor.with(|m| {
                                    format!(
                                        "{} × {} px · 缩放 {:.0}%",
                                        m.width,
                                        m.height,
                                        m.scale * 100.0
                                    )
                                })
                            })
                            .tabular_nums()
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.0))
                .child(
                    text("允许共享")
                        .text_size(px(12.5))
                        .text_color(theme::INK_SECONDARY),
                )
                .child(
                    toggle()
                        .label(move || format!("允许共享 {}", name()))
                        .on(shares)
                        .on_change(move |on: &bool| screens.share(&id.get(), *on)),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: &str, x: i32, y: i32, width: u32, height: u32, primary: bool) -> Monitor {
        Monitor {
            id: id.into(),
            name: id.into(),
            x,
            y,
            width,
            height,
            scale: 1.0,
            primary,
        }
    }

    #[test]
    fn screens_keep_their_places_inside_the_frame() {
        let places = plan(&[
            monitor("a", 0, 0, 1920, 1080, true),
            monitor("b", -1280, 200, 1280, 720, false),
        ]);
        for (left, top, width, height) in &places {
            assert!(*left >= INSET - 0.1 && *top >= INSET - 0.1);
            assert!(left + width <= FRAME.0 - INSET + 0.1);
            assert!(top + height <= FRAME.1 - INSET + 0.1);
        }
        assert!(places[1].0 < places[0].0);
        assert!(places[1].1 > places[0].1);
    }

    #[test]
    fn sharing_starts_from_all_and_keeps_its_list() {
        let all = ["a".to_owned(), "b".to_owned()];
        assert_eq!(with_shared(None, &all, "a", true), None);
        let one = with_shared(None, &all, "a", false);
        assert_eq!(one, Some(vec!["b".to_owned()]));
        let none = with_shared(one, &all, "B", false);
        assert_eq!(none, Some(vec![]));
        let away = Some(vec!["unplugged".to_owned()]);
        assert_eq!(
            with_shared(away, &all, "a", true),
            Some(vec!["unplugged".to_owned(), "a".to_owned()])
        );
    }

    #[test]
    fn the_main_view_is_one_that_is_shared() {
        let screens = [
            monitor("a", 0, 0, 100, 100, true),
            monitor("b", 100, 0, 100, 100, false),
        ];
        let id = |m: Option<&Monitor>| m.map(|m| m.id.clone());
        assert_eq!(id(main_view(&screens, None, None)).as_deref(), Some("a"));
        let only_b = ["b".to_owned()];
        assert_eq!(id(main_view(&screens, None, Some(&only_b))).as_deref(), Some("b"));
        assert_eq!(id(main_view(&screens, Some("B"), None)).as_deref(), Some("b"));
        assert_eq!(id(main_view(&screens, Some("gone"), None)), None);
    }
}
