//! Windows placed through Native Shell, in points. The backend's pixels are
//! each display's points times its scale.

#[cfg(target_os = "macos")]
use divekit_desktop::desktop::KeptOut;
use kiki_desktop_core::capsule::layout::{MonitorWorkArea, PhysicalRect};
use nsh_core::{
    desktop::{Display, WindowFrame},
    element::desktop::{WindowRef, displays},
    prelude::*,
};

fn pixels(bounds: Bounds<Points>, scale: f64) -> PhysicalRect {
    let at = |v: Points| (f64::from(v.0) * scale).round();
    PhysicalRect::new(
        at(bounds.origin.x) as i32,
        at(bounds.origin.y) as i32,
        at(bounds.size.width).max(0.0) as u32,
        at(bounds.size.height).max(0.0) as u32,
    )
}

fn work_area(display: &Display) -> MonitorWorkArea {
    let scale = f64::from(display.scale_factor);
    MonitorWorkArea::new(pixels(display.visible_bounds, scale), scale)
}

/// `rect` in points, on a monitor of `scale`.
pub fn frame(rect: PhysicalRect, scale: f64) -> Bounds<Points> {
    let at = |v: f64| Points((v / scale) as f32);
    Bounds::new(
        point(at(f64::from(rect.x)), at(f64::from(rect.y))),
        size(at(f64::from(rect.w)), at(f64::from(rect.h))),
    )
}

pub fn monitors() -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String> {
    let displays = untracked(displays);
    let primary = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .map(work_area)
        .ok_or("没有找到显示器。")?;
    Ok((displays.iter().map(work_area).collect(), primary))
}

/// The scale of the display `rect` is on most.
fn scale_at(rect: PhysicalRect) -> f64 {
    let overlap = |m: &MonitorWorkArea| {
        let across = |a: i32, aw: u32, b: i32, bw: u32| {
            (i64::from(a) + i64::from(aw)).min(i64::from(b) + i64::from(bw))
                - i64::from(a.max(b))
        };
        let (r, m) = (rect, m.physical);
        across(r.x, r.w, m.x, m.w).max(0) * across(r.y, r.h, m.y, m.h).max(0)
    };
    monitors()
        .map(|(all, primary)| {
            all.iter()
                .max_by_key(|m| overlap(m))
                .filter(|m| overlap(m) > 0)
                .unwrap_or(&primary)
                .scale_factor
        })
        .unwrap_or(1.0)
}

pub async fn place(window: &WindowRef, _: ElementRef, rect: PhysicalRect) -> Result<(), String> {
    let frame = frame(rect, scale_at(rect));
    window.set_bounds(WindowFrame {
        x: Some(frame.origin.x),
        y: Some(frame.origin.y),
        width: Some(frame.size.width),
        height: Some(frame.size.height),
        animated: Some(false),
    });
    Ok(())
}

/// What keeps the window out of screenshots while it is held.
#[cfg(target_os = "macos")]
pub type Dress = Option<KeptOut>;
#[cfg(not(target_os = "macos"))]
pub type Dress = ();

/// Keeps the window out of the assistant's screenshots.
#[cfg(target_os = "macos")]
pub async fn dress(root: ElementRef) -> Result<Dress, String> {
    if super::capturable() {
        return Ok(None);
    }
    number(root).await.map(|number| Some(KeptOut::new(number)))
}

/// Nothing to add to what the window's attributes say.
#[cfg(not(target_os = "macos"))]
pub async fn dress(_: ElementRef) -> Result<Dress, String> {
    Ok(())
}

pub async fn visible(window: &WindowRef, _: ElementRef) -> Result<bool, String> {
    Ok(untracked(|| window.state().is_some_and(|s| s.visible)))
}

pub async fn rect(window: &WindowRef, _: ElementRef) -> Result<PhysicalRect, String> {
    let state = untracked(|| window.state()).ok_or("悬浮块窗口尚未打开。")?;
    let scale = untracked(displays)
        .iter()
        .find(|d| Some(d.id) == state.display)
        .map_or(1.0, |d| f64::from(d.scale_factor));
    Ok(pixels(state.bounds, scale))
}

/// The number the system knows the window by.
#[cfg(target_os = "macos")]
async fn number(root: ElementRef) -> Result<u32, String> {
    use nsh_platform_macos::{native_view, objc2::MainThreadMarker};

    let node = root.node().ok_or("窗口内容尚未就绪。")?;
    run_on_main_thread(move || {
        MainThreadMarker::new()
            .and_then(|main| native_view(main, node))
            .and_then(|view| view.window())
            .and_then(|window| u32::try_from(window.windowNumber()).ok())
            .filter(|number| *number != 0)
            .ok_or_else(|| "窗口尚未创建。".to_owned())
    })
    .await
    .map_err(|err| format!("窗口线程没有响应：{err}"))?
}

/// Whether the assistant's screenshots show the window.
#[cfg(target_os = "macos")]
pub async fn in_screenshots(root: ElementRef) -> Result<bool, String> {
    number(root).await.map(|number| !KeptOut::covers(number))
}

#[cfg(not(target_os = "macos"))]
pub async fn in_screenshots(_: ElementRef) -> Result<bool, String> {
    Err("这个系统没有办法读出窗口会不会出现在截图里。".to_owned())
}
