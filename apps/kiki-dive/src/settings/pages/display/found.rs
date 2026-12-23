//! The screens and windows there are now.

use kiki_desktop_core::commands::{self, FocusWindowTargetDto, MonitorTargetDto};
use nsh_core::prelude::*;

use crate::store::Store;

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub primary: bool,
}

impl From<MonitorTargetDto> for Monitor {
    fn from(m: MonitorTargetDto) -> Self {
        Self {
            id: m.id,
            name: m.name,
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            scale: m.scale_factor,
            primary: m.primary,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub id: String,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
}

impl From<FocusWindowTargetDto> for Window {
    fn from(w: FocusWindowTargetDto) -> Self {
        Self {
            id: w.id,
            app_id: w.app_id,
            app_name: w.app_name,
            title: w.title,
        }
    }
}

/// What the last look found. `None` until there was one; a look that fails
/// leaves what the one before it found.
#[derive(Clone, Copy)]
pub struct Found {
    store: Store,
    pub monitors: Signal<Option<Vec<Monitor>>>,
    pub windows: Signal<Option<Vec<Window>>>,
    pub problem: Signal<Option<SharedString>>,
    pub reading: Signal<bool>,
}

impl Found {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            monitors: signal(None),
            windows: signal(None),
            problem: signal(None),
            reading: signal(false),
        }
    }

    pub fn read(self) {
        if self.reading.get_untracked() {
            return;
        }
        self.reading.set(true);
        let monitors = self
            .store
            .call(|app| async move { commands::list_monitors(&app).await });
        let windows = self
            .store
            .call(|_| async move { commands::list_focus_targets().await });
        spawn(async move {
            let monitors = monitors.await;
            let windows = windows.await;
            let mut problems = Vec::new();
            batch(|| {
                match monitors {
                    Ok(found) => self
                        .monitors
                        .set(Some(found.into_iter().map(Monitor::from).collect())),
                    Err(why) => problems.push(format!("读取显示器：{}", why.trim_end_matches('。'))),
                }
                match windows {
                    Ok(found) => self
                        .windows
                        .set(Some(found.into_iter().map(Window::from).collect())),
                    Err(why) => problems.push(format!("读取桌面窗口：{}", why.trim_end_matches('。'))),
                }
                self.problem
                    .set((!problems.is_empty()).then(|| problems.join("；").into()));
                self.reading.set(false);
            });
        });
    }
}
