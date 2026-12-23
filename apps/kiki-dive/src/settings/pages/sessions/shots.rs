//! Screenshots in the timeline: read when they come into view, opened over
//! the window when pressed.

use nsh_core::prelude::*;

use super::{
    records::{Picture, Records},
    trace::{Mark, Role, Shared, Shot},
};
use crate::{
    theme,
    ui::{ButtonTone, button},
};

/// The picture of `shot`, read once it is asked for.
pub fn picture(records: Records, shot: Shared<Shot>) -> Memo<Picture> {
    let wanted = shot.clone();
    let seen = computed(move || records.picture(&shot));
    effect(move || {
        if seen.with(Option::is_none) {
            untracked(|| records.want(&wanted));
        }
    });
    computed(move || seen.get().unwrap_or(Picture::Reading))
}

fn source(picture: Memo<Picture>) -> impl Fn() -> SharedString + 'static {
    move || {
        picture.with(|p| match p {
            Picture::Ready { source, .. } => source.clone(),
            _ => SharedString::default(),
        })
    }
}

fn is_ready(picture: Memo<Picture>) -> impl Fn() -> bool + 'static {
    move || picture.with(|p| matches!(p, Picture::Ready { .. }))
}

/// The colour of what `role` is called.
pub fn ink(role: Role) -> AdaptiveColor {
    match role {
        Role::Before => theme::DANGER,
        Role::After => theme::OK,
        Role::Neither => theme::INK_SECONDARY,
    }
}

/// Small, in a row of them.
pub fn thumbnail(records: Records, shot: Shared<Shot>) -> impl IntoElement {
    let picture = picture(records, shot.clone());
    let key = shot.key.clone();
    nsh_base::button()
        .accessibility_label(shot.name.clone())
        .on_press(move || records.viewing.set(Some(key.clone())))
        .w(px(68.0))
        .h(px(40.0))
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme::LINE)
        .bg(theme::SURFACE_SUBTLE)
        .hover(|s| s.border_color(theme::LINE_STRONG))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
        .child(when(is_ready(picture), move || {
            image(source(picture)).w_full().h_full().object_fit(ResizeMode::Cover)
        }))
        .child(when(
            move || picture.with(|p| matches!(p, Picture::Failed(_))),
            || text("缺图").text_size(px(11.0)).text_color(theme::INK_FAINT),
        ))
}

pub fn thumbnails(records: Records, shots: &[Shared<Shot>], most: usize) -> impl IntoElement {
    let more = shots.len().saturating_sub(most);
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .children(shots.iter().take(most).map(|shot| thumbnail(records, shot.clone())))
        .child((more > 0).then(|| {
            text(format!("+{more}"))
                .text_size(px(11.5))
                .text_color(theme::INK_FAINT)
        }))
}

/// Whole, with what it is and where the action pressed.
pub fn card(records: Records, shot: Shared<Shot>) -> impl IntoElement {
    let picture = picture(records, shot.clone());
    let ratio = if shot.width > 0 && shot.height > 0 {
        shot.width as f32 / shot.height as f32
    } else {
        16.0 / 9.0
    };
    let (key, again) = (shot.key.clone(), shot.clone());
    let marks = shot.marks.clone();
    let count = marks.len();
    view()
        .flex_1()
        .min_w(px(220.0))
        .max_w(px(420.0))
        .gap(px(5.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    text(shot.name.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ink(shot.role)),
                )
                .child((count > 0).then(|| {
                    text(format!("{count} 处点击坐标"))
                        .text_size(px(11.0))
                        .text_color(theme::INK_FAINT)
                })),
        )
        .child(
            nsh_base::button()
                .accessibility_label(shot.name.clone())
                .disabled(move || picture.with(|p| matches!(p, Picture::Failed(_))))
                .on_press(move || records.viewing.set(Some(key.clone())))
                .relative()
                .w_full()
                .aspect_ratio(ratio)
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(px(8.0))
                .border_1()
                .border_color(theme::LINE)
                .bg(theme::SURFACE_SUBTLE)
                .hover(|s| s.border_color(theme::LINE_STRONG))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::CONTROL))
                .child(when(is_ready(picture), move || {
                    view()
                        .absolute()
                        .inset_0()
                        .child(image(source(picture)).w_full().h_full().object_fit(ResizeMode::Contain))
                        .children(marks.iter().map(|m| ring(m, 14.0)))
                }))
                .child(when(
                    move || picture.with(|p| *p == Picture::Reading),
                    || text("正在读取…").text_size(px(11.5)).text_color(theme::INK_FAINT),
                )),
        )
        .child(when(
            move || picture.with(|p| matches!(p, Picture::Failed(_))),
            move || {
                let (again, recorded) = (again.clone(), again.missing.is_none());
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(move || failure(picture))
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(11.5))
                            .text_color(theme::DANGER),
                    )
                    .child(recorded.then(|| {
                        button()
                            .label("重试读取")
                            .tone(ButtonTone::Quiet)
                            .small(true)
                            .on_press(move || records.read_picture_again(&again))
                    }))
            },
        ))
}

pub fn failure(picture: Memo<Picture>) -> SharedString {
    picture.with(|p| match p {
        Picture::Failed(why) => why.clone(),
        _ => SharedString::default(),
    })
}

/// A ring at a place the action pressed.
pub fn ring(mark: &Mark, size: f32) -> impl IntoElement {
    view()
        .absolute()
        .left(relative(mark.x))
        .top(relative(mark.y))
        .size(px(size))
        .ml(px(-size / 2.0))
        .mt(px(-size / 2.0))
        .rounded_full()
        .border_2()
        .border_color(theme::DANGER)
        .bg(theme::DANGER_WASH)
}
