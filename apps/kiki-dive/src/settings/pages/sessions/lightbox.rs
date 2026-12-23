//! A screenshot over the whole window: zoomed, moved and paged through.

use nsh_core::prelude::*;

use super::{
    records::{Picture, Records},
    shots::{failure, ink, picture, ring},
    trace::{Mark, Shared, Shot},
};
use crate::{
    theme,
    ui::{ButtonTone, Icon, button, icon_button, toggle},
};

/// Around a picture that fits the window.
const MARGIN: f32 = 24.0;
/// 1 is one pixel of the picture on one pixel of the screen.
const STEPS: [f32; 10] = [0.1, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 5.0];
/// How far a press may wander and still be one.
const SLOP: f32 = 4.0;
/// How much of a wheel's turn zooms.
const WHEEL: f32 = 0.0025;
/// Points a wheel's line counts for.
const LINE: f32 = 40.0;
/// Labels on each side of the current one, along the bottom.
const NEIGHBORS: usize = 5;

/// How the picture lies on the stage.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Lie {
    /// `None` fits it.
    zoom: Option<f32>,
    /// Its middle, from the middle of the stage.
    x: f32,
    y: f32,
}

/// The picture in pixels, the stage in points, and pixels per point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Stage {
    picture: (f32, f32),
    size: (f32, f32),
    ratio: f32,
}

impl Stage {
    /// The zoom that shows all of it, and no pixel larger than it is.
    fn fit(&self) -> f32 {
        let (w, h) = self.picture;
        if w <= 0.0 || h <= 0.0 {
            return 1.0;
        }
        let room = |points: f32| (points - 2.0 * MARGIN).max(1.0) * self.ratio;
        (room(self.size.0) / w).min(room(self.size.1) / h).min(1.0)
    }

    fn zoom(&self, lie: Lie) -> f32 {
        lie.zoom.unwrap_or_else(|| self.fit())
    }

    /// The picture's size in points.
    fn extent(&self, lie: Lie) -> (f32, f32) {
        let scale = self.zoom(lie) / self.ratio.max(0.1);
        (self.picture.0 * scale, self.picture.1 * scale)
    }

    /// `lie` with no more empty space beside the picture than its margin.
    fn held(&self, lie: Lie) -> Lie {
        let (w, h) = self.extent(lie);
        let hold = |at: f32, size: f32, room: f32| {
            let most = ((size - room) / 2.0 + MARGIN).max(0.0);
            if size <= room { 0.0 } else { at.clamp(-most, most) }
        };
        Lie {
            zoom: lie.zoom,
            x: hold(lie.x, w, self.size.0),
            y: hold(lie.y, h, self.size.1),
        }
    }

    /// Zooms to `zoom`, keeping what is at `at` (from the stage's middle)
    /// where it is.
    fn zoomed(&self, lie: Lie, zoom: f32, at: (f32, f32)) -> Lie {
        let zoom = zoom.clamp(STEPS[0], STEPS[STEPS.len() - 1]);
        let by = zoom / self.zoom(lie);
        self.held(Lie {
            zoom: Some(zoom),
            x: at.0 - (at.0 - lie.x) * by,
            y: at.1 - (at.1 - lie.y) * by,
        })
    }

    fn holds(&self, lie: Lie, at: (f32, f32)) -> bool {
        let (w, h) = self.extent(lie);
        (at.0 - lie.x).abs() <= w / 2.0 && (at.1 - lie.y).abs() <= h / 2.0
    }
}

/// The next step up or down from `zoom`.
fn stepped(zoom: f32, up: bool) -> f32 {
    let near = 0.001;
    if up {
        STEPS.into_iter().find(|s| *s > zoom + near)
    } else {
        STEPS.into_iter().rev().find(|s| *s < zoom - near)
    }
    .unwrap_or(zoom)
}

/// The places next to `at` among `count`, `at` in the middle.
fn window_around(at: usize, count: usize) -> std::ops::Range<usize> {
    at.saturating_sub(NEIGHBORS)..(at + NEIGHBORS + 1).min(count)
}

pub fn lightbox(records: Records) -> impl IntoElement {
    let shots = computed(move || {
        records
            .trace
            .with(|trace| trace.as_ref().map(|(_, trace)| trace.shots.clone()).unwrap_or_default())
    });
    let at = computed(move || {
        let key = records.viewing.get()?;
        shots.with(|shots| shots.iter().position(|s| s.key == key))
    });
    let shot = computed(move || at.get().and_then(|at| shots.with(|s| s.get(at).cloned())));
    let close = move || records.viewing.set(None);
    let turn = move |by: isize| {
        let next = shots.with_untracked(|shots| {
            let at = at.get_untracked()?;
            let next = (at as isize + by).rem_euclid(shots.len() as isize);
            shots.get(next as usize).map(|s| s.key.clone())
        });
        if next.is_some() {
            records.viewing.set(next);
        }
    };
    let marked = signal(true);
    on_key("left", move |_| turn(-1));
    on_key("right", move |_| turn(1));
    nsh_base::dialog()
        .animation(ModalAnimation::Fade)
        .label("查看截图")
        .on_cancel(close)
        .flex_1()
        .bg(theme::CANVAS)
        .text_color(theme::INK)
        .child(dynamic(move || {
            // Another picture starts whole.
            shot.get()
                .map(|shot| untracked(|| viewer(records, shot, shots, at, marked, turn, close).into_element()))
        }))
}

fn viewer(
    records: Records,
    shot: Shared<Shot>,
    shots: Memo<Vec<Shared<Shot>>>,
    at: Memo<Option<usize>>,
    marked: Signal<bool>,
    turn: impl Fn(isize) + Copy + 'static,
    close: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let picture = picture(records, shot.clone());
    let lie = signal(Lie::default());
    let room = signal((0.0_f32, 0.0_f32));
    let recorded = (shot.width, shot.height, shot.bytes);
    let measured = computed(move || {
        picture.with(|p| match p {
            Picture::Ready {
                width, height, bytes, ..
            } if *width > 0 => (*width, *height, *bytes),
            _ => recorded,
        })
    });
    let stage = computed(move || {
        let (w, h, _) = measured.get();
        Stage {
            picture: (w as f32, h as f32),
            size: room.get(),
            ratio: pixel_ratio(),
        }
    });
    let zoom_to = move |zoom: f32, at: (f32, f32)| {
        lie.update(|lie| *lie = stage.with_untracked(|s| s.zoomed(*lie, zoom, at)));
    };
    let step = move |up: bool| {
        let zoom = stage.with_untracked(|s| s.zoom(lie.get_untracked()));
        zoom_to(stepped(zoom, up), (0.0, 0.0));
    };
    let fits = computed(move || lie.with(|l| l.zoom.is_none()));
    let switch = move |at: (f32, f32)| {
        if fits.get_untracked() {
            zoom_to(1.0, at);
        } else {
            lie.set(Lie::default());
        }
    };
    let ready = computed(move || picture.with(|p| matches!(p, Picture::Ready { .. })));
    for key in ["plus", "shift+plus"] {
        on_key(key, move |_| step(true));
    }
    on_key("minus", move |_| step(false));
    on_key("0", move |_| lie.set(Lie::default()));

    let count = shot.marks.len();
    let facts = {
        let shot = shot.clone();
        move || {
            let (w, h, bytes) = measured.get();
            shot.facts(w, h, bytes)
        }
    };
    let bar = view()
        .flex_row()
        .flex_wrap()
        .flex_shrink_0()
        .items_center()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(9.0))
        .border_b_1()
        .border_color(theme::LINE)
        .bg(theme::SIDEBAR)
        .child(
            text(shot.name.clone())
                .flex_shrink(1.0)
                .number_of_lines(1)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ink(shot.role)),
        )
        .child(
            text(facts)
                .tabular_nums()
                .text_size(px(11.5))
                .text_color(theme::INK_FAINT),
        )
        .child(
            text(move || {
                let at = at.get().map_or(0, |at| at + 1);
                SharedString::from(format!("{at} / {}", shots.with(Vec::len)))
            })
            .tabular_nums()
            .text_size(px(11.5))
            .text_color(theme::INK_SECONDARY),
        )
        .child(view().flex_1())
        .child((count > 0).then(|| {
            let label = format!("点击标点 ({count})");
            view()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(text(label.clone()).text_size(px(12.0)).text_color(theme::INK_SECONDARY))
                .child(
                    toggle()
                        .label(label)
                        .on(marked)
                        .on_change(move |on: &bool| marked.set(*on)),
                )
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(
                    icon_button()
                        .icon(Icon::Minus)
                        .label("缩小")
                        .disabled(move || !ready.get())
                        .on_press(move || step(false)),
                )
                .child(
                    text(move || {
                        if fits.get() {
                            "适配".into()
                        } else {
                            let zoom = stage.with(|s| s.zoom(lie.get()));
                            SharedString::from(format!("{:.0}%", zoom * 100.0))
                        }
                    })
                    .w(px(46.0))
                    .text_center()
                    .tabular_nums()
                    .text_size(px(12.0))
                    .test_id("sessions-zoom"),
                )
                .child(
                    icon_button()
                        .icon(Icon::Plus)
                        .label("放大")
                        .disabled(move || !ready.get())
                        .on_press(move || step(true)),
                ),
        )
        .child(
            button()
                .label(move || if fits.get() { "100%" } else { "适配窗口" })
                .icon(move || Some(if fits.get() { Icon::Maximize2 } else { Icon::Minimize2 }))
                .tone(ButtonTone::Quiet)
                .small(true)
                .disabled(move || !ready.get())
                .on_press(move || switch((0.0, 0.0))),
        )
        .child(icon_button().icon(Icon::X).label("关闭预览").on_press(close));

    let from_middle = move |p: Point<Points>| {
        let (w, h) = room.get_untracked();
        (p.x.0 - w / 2.0, p.y.0 - h / 2.0)
    };
    let held = stored(Lie::default());
    let again = shot.clone();
    let (marks, name) = (shot.marks.clone(), shot.name.clone());
    let board = view()
        .test_id("sessions-stage")
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden()
        .on_layout(move |frame: &Bounds<Points>| {
            room.set((frame.size.width.0, frame.size.height.0));
            lie.update(|lie| *lie = stage.with_untracked(|s| s.held(*lie)));
        })
        .on_press(move |press: &PressEvent| {
            let at = from_middle(press.position);
            if ready.get_untracked() && stage.with_untracked(|s| s.holds(lie.get_untracked(), at)) {
                switch(at);
            }
        })
        .on_wheel(move |wheel: &WheelEvent| {
            let (x, y) = match wheel.delta {
                WheelDelta::Points(d) => (d.x.0, d.y.0),
                WheelDelta::Lines(d) => (d.x * LINE, d.y * LINE),
            };
            if !ready.get_untracked() {
                return;
            }
            if wheel.modifiers.ctrl || wheel.modifiers.cmd {
                let zoom = stage.with_untracked(|s| s.zoom(lie.get_untracked()));
                zoom_to(zoom * (-y * WHEEL).exp(), from_middle(wheel.position));
            } else if !fits.get_untracked() {
                lie.update(|lie| {
                    let moved = Lie {
                        x: lie.x - x,
                        y: lie.y - y,
                        ..*lie
                    };
                    *lie = stage.with_untracked(|s| s.held(moved));
                });
            }
        })
        .claim_touches(TouchClaim::on_move().ask(move |ask: &ClaimRequest| {
            let moved = ask.event.gesture.delta;
            if !fits.get_untracked() && moved.x.0.hypot(moved.y.0) > SLOP {
                // The moves told later start here.
                let lie = lie.get_untracked();
                held.replace(Lie {
                    x: lie.x + moved.x.0,
                    y: lie.y + moved.y.0,
                    ..lie
                });
                ask.claim();
            }
        }))
        .on_responder_move(move |drag: &ResponderEvent| {
            let from = held.get();
            let moved = Lie {
                x: from.x + drag.gesture.delta.x.0,
                y: from.y + drag.gesture.delta.y.0,
                ..from
            };
            lie.set(stage.with_untracked(|s| s.held(moved)));
        })
        .cursor(move || if fits.get() { Cursor::ZoomIn } else { Cursor::Grab })
        .child(when(ready, move || {
            let extent = computed(move || stage.with(|s| s.extent(lie.get())));
            let (marks, name) = (marks.clone(), name.clone());
            view()
                .absolute()
                .left(move || px(room.get().0 / 2.0 + lie.get().x - extent.get().0 / 2.0))
                .top(move || px(room.get().1 / 2.0 + lie.get().y - extent.get().1 / 2.0))
                .w(move || px(extent.get().0))
                .h(move || px(extent.get().1))
                .child(
                    image(move || {
                        picture.with(|p| match p {
                            Picture::Ready { source, .. } => source.clone(),
                            _ => SharedString::default(),
                        })
                    })
                    .label(name.clone())
                    .w_full()
                    .h_full()
                    .object_fit(ResizeMode::Stretch),
                )
                .child(when(marked, move || {
                    view().absolute().inset_0().children(
                        marks
                            .iter()
                            .map(|m| pressed(m.clone(), extent, measured).into_element()),
                    )
                }))
        }))
        .child(when(
            move || picture.with(|p| *p == Picture::Reading),
            || {
                centered().child(
                    text("正在读取磁盘截图…")
                        .text_size(px(13.0))
                        .text_color(theme::INK_FAINT),
                )
            },
        ))
        .child(when(
            move || picture.with(|p| matches!(p, Picture::Failed(_))),
            move || {
                let again = again.clone();
                centered()
                    .child(
                        text("无法读取原始截图")
                            .role(AccessibilityRole::Alert)
                            .text_size(px(14.0))
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        text(move || failure(picture))
                            .max_w(px(480.0))
                            .text_center()
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY),
                    )
                    .child(again.missing.is_none().then(|| {
                        button()
                            .label("重新读取")
                            .icon(Icon::RefreshCw)
                            .small(true)
                            .on_press(move || records.read_picture_again(&again))
                    }))
            },
        ));

    view()
        .flex_1()
        .child(bar)
        .child(view().flex_1().min_h(px(0.0)).child(board).child(when(
            move || shots.with(|s| s.len() > 1),
            move || {
                let side = |sign, label: &'static str, by| {
                    view()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .justify_center()
                        .pointer_events(PointerEvents::BoxNone)
                        .child(
                            view().rounded(px(20.0)).bg(theme::SURFACE).shadow_md().child(
                                icon_button()
                                    .icon(sign)
                                    .label(label)
                                    .size(38.0)
                                    .on_press(move || turn(by)),
                            ),
                        )
                };
                view()
                    .absolute()
                    .inset_0()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(side(Icon::ChevronLeft, "上一张", -1).left(px(14.0)))
                    .child(side(Icon::ChevronRight, "下一张", 1).right(px(14.0)))
            },
        )))
        .child(when(
            move || shots.with(|s| s.len() > 1),
            move || strip(records, shots, at),
        ))
}

fn centered() -> View {
    view()
        .absolute()
        .inset_0()
        .items_center()
        .justify_center()
        .gap(px(10.0))
}

/// A place the action pressed, with what it did there, in pixels of the
/// picture.
fn pressed(mark: Mark, extent: Memo<(f32, f32)>, measured: Memo<(u32, u32, u64)>) -> impl IntoElement {
    let (x, y) = (mark.x, mark.y);
    let label = {
        let (step, name) = (mark.step, mark.label.clone());
        move || {
            let (w, h, _) = measured.get();
            let (x, y) = (x * w as f32, y * h as f32);
            SharedString::from(format!("#{step} {name} ({x:.0}, {y:.0})"))
        }
    };
    view()
        .absolute()
        .inset_0()
        .child(mark.to.map(|(to_x, to_y)| {
            let along = computed(move || {
                let (w, h) = extent.get();
                ((to_x - x) * w, (to_y - y) * h)
            });
            view()
                .absolute()
                .left(relative(x))
                .top(relative(y))
                .h(px(0.0))
                .w(move || {
                    let (dx, dy) = along.get();
                    px(dx.hypot(dy))
                })
                .border_t(px(2.0))
                .border_dashed()
                .border_color(theme::DANGER)
                .origin_left()
                .rotate(move || {
                    let (dx, dy) = along.get();
                    Radians(dy.atan2(dx))
                })
        }))
        .child(ring(&mark, 22.0))
        .child(
            text(label)
                .absolute()
                .left(relative(x))
                .top(relative(y))
                .ml(px(15.0))
                .mt(px(-9.0))
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(theme::SURFACE)
                .number_of_lines(1)
                .tabular_nums()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::DANGER),
        )
}

/// The pictures around this one, by what they are.
fn strip(records: Records, shots: Memo<Vec<Shared<Shot>>>, at: Memo<Option<usize>>) -> impl IntoElement {
    let near = computed(move || {
        let Some(at) = at.get() else {
            return Vec::new();
        };
        shots.with(|shots| {
            window_around(at, shots.len())
                .map(|n| (n, shots[n].clone()))
                .collect::<Vec<_>>()
        })
    });
    view()
        .flex_row()
        .flex_shrink_0()
        .justify_center()
        .gap(px(5.0))
        .px(px(16.0))
        .py(px(9.0))
        .overflow_hidden()
        .border_t_1()
        .border_color(theme::LINE)
        .bg(theme::SIDEBAR)
        .child(each(
            near,
            |(_, shot): &(usize, Shared<Shot>)| shot.key.clone(),
            move |item, _| {
                let (n, shot) = item.get_untracked();
                let here = computed(move || at.get() == Some(n));
                let key = shot.key.clone();
                let label = SharedString::from(format!("{} {}", n + 1, shot.name));
                nsh_base::button()
                    .accessibility_label(label.clone())
                    .selected(here)
                    .on_press(move || records.viewing.set(Some(key.clone())))
                    .flex_shrink_0()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme::CLEAR)
                    .text_color(theme::INK_FAINT)
                    .hover(|s| s.bg(theme::WASH).text_color(theme::INK))
                    .style_when(here, |s| {
                        s.bg(theme::SURFACE)
                            .border_color(theme::LINE_STRONG)
                            .text_color(theme::INK)
                    })
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                    .child(text(label).text_size(px(11.5)).number_of_lines(1))
            },
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAGE: Stage = Stage {
        picture: (2000.0, 1000.0),
        size: (1048.0, 648.0),
        ratio: 1.0,
    };

    #[test]
    fn a_picture_fits_and_never_grows_to_fit() {
        assert_eq!(STAGE.fit(), 0.5);
        assert_eq!(STAGE.extent(Lie::default()), (1000.0, 500.0));
        let small = Stage {
            picture: (100.0, 100.0),
            ..STAGE
        };
        assert_eq!(small.fit(), 1.0);
        // A pixel of the picture is a pixel of the screen, not a point.
        let dense = Stage { ratio: 2.0, ..STAGE };
        assert_eq!(dense.fit(), 1.0);
        assert_eq!(dense.extent(Lie::default()), (1000.0, 500.0));
    }

    #[test]
    fn a_zoom_keeps_the_place_under_the_pointer() {
        let at = (200.0, 100.0);
        let zoomed = STAGE.zoomed(Lie::default(), 1.0, at);
        assert_eq!(zoomed.zoom, Some(1.0));
        // The place was 200 points right of the picture's middle at half
        // size: 400 at full size.
        assert_eq!(zoomed.x + 400.0, at.0);
        assert_eq!(zoomed.y + 200.0, at.1);
        assert_eq!(STAGE.zoomed(zoomed, 99.0, at).zoom, Some(5.0));
        assert_eq!(STAGE.zoomed(zoomed, 0.0001, at).zoom, Some(0.1));
    }

    #[test]
    fn a_picture_is_not_moved_out_of_sight() {
        let far = Lie {
            zoom: Some(1.0),
            x: 9000.0,
            y: -9000.0,
        };
        let held = STAGE.held(far);
        assert_eq!((held.x, held.y), (476.0 + MARGIN, -(176.0 + MARGIN)));
        // One smaller than the stage stays in the middle.
        let small = STAGE.held(Lie {
            zoom: Some(0.25),
            x: 50.0,
            y: 50.0,
        });
        assert_eq!((small.x, small.y), (0.0, 0.0));
    }

    #[test]
    fn steps_go_both_ways_and_end() {
        assert_eq!(stepped(0.6, true), 0.75);
        assert_eq!(stepped(0.6, false), 0.5);
        assert_eq!(stepped(1.0, true), 1.5);
        assert_eq!(stepped(5.0, true), 5.0);
        assert_eq!(stepped(0.1, false), 0.1);
    }

    #[test]
    fn labels_stay_around_the_current_one() {
        assert_eq!(window_around(0, 3), 0..3);
        assert_eq!(window_around(20, 100), 15..26);
        assert_eq!(window_around(99, 100), 94..100);
    }
}
