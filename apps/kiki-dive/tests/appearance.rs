//! The appearance page, as a user works it.

mod service;
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use divekit_contract::InputFeedbackConfig;
use kiki_dive_runtime::config::{CapsuleAnchor, CapsuleStyle};
use kiki_desktop_core::{
    CapsulePlacement, PluginOverlaySpec, SettingsTarget, WindowHost,
    capsule::layout::{CapsuleState, MonitorWorkArea, PhysicalRect},
};
use kiki_dive::nav::Page;
use nsh_core::MountItem;
use service::Service;
use support::settings_at;

const SOON: Duration = Duration::from_secs(10);

/// Windows that remember what they were told.
#[derive(Default)]
struct Windows {
    capsule: Mutex<Option<CapsulePlacement>>,
    visible: AtomicBool,
    in_screenshots: AtomicBool,
}

impl Windows {
    fn wait_shown(&self, shown: bool) {
        let until = std::time::Instant::now() + SOON;
        while self.visible.load(Ordering::SeqCst) != shown {
            assert!(std::time::Instant::now() < until, "the capsule's window never changed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl WindowHost for Windows {
    fn monitors(&self) -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String> {
        let monitor = MonitorWorkArea::new(PhysicalRect::new(0, 0, 1920, 1040), 1.0);
        Ok((vec![monitor], monitor))
    }
    fn show_capsule(&self, placement: CapsulePlacement) -> Result<(), String> {
        *self.capsule.lock().unwrap() = Some(placement);
        self.visible.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn place_capsule(&self, _: PhysicalRect) -> Result<(), String> {
        Ok(())
    }
    fn hide_capsule(&self) -> Result<(), String> {
        self.visible.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn capsule_visible(&self) -> Result<bool, String> {
        Ok(self.visible.load(Ordering::SeqCst))
    }
    fn capsule_rect(&self) -> Result<Option<PhysicalRect>, String> {
        Ok(self.capsule.lock().unwrap().map(|c| c.rect))
    }
    fn capsule_in_screenshots(&self) -> Result<bool, String> {
        Ok(self.in_screenshots.load(Ordering::SeqCst))
    }
    fn open_settings(&self, _: SettingsTarget) -> Result<(), String> {
        Ok(())
    }
    fn set_plugin_overlays(&self, _: Vec<PluginOverlaySpec>) -> Result<(), String> {
        Ok(())
    }
    fn quit(&self) {}
}

#[test]
fn less_motion_is_saved_for_the_app_and_the_hints() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("label:减弱动效")?;
    on.wait_saved("less motion", |c| c.ui.feedback.reduced_motion);
    on.ui.press("label:减弱动效")?;
    on.wait_saved("motion", |c| !c.ui.feedback.reduced_motion);
    Ok(())
}

#[test]
fn the_look_goes_back_to_its_default_but_not_to_moving() -> Result<(), String> {
    let mut on = settings_at(
        Page::Appearance,
        "[ui.feedback]\nreduced_motion = true\nhold_ms = 3200\n",
    );
    on.ui.press("恢复提示默认")?;
    on.wait_saved("the look", |c| {
        c.ui.feedback
            == InputFeedbackConfig {
                reduced_motion: true,
                ..InputFeedbackConfig::default()
            }
    });
    Ok(())
}

/// How many views of the page may move by themselves or into their place.
fn moving(config: &str) -> Result<usize, String> {
    let mut on = settings_at(Page::Plugins, config);
    on.ui.set_environment("the system moves", |e| e.reduce_motion = false)?;
    let moving = Arc::new(AtomicUsize::new(0));
    let seen = moving.clone();
    on.ui.observe(move |_, batch| {
        let moves = batch.items.iter().filter(|item| {
            matches!(item, MountItem::ViewStyle { style, .. }
                if style.transition.is_some() || style.animation.is_some())
        });
        seen.fetch_add(moves.count(), Ordering::SeqCst);
    });
    on.ui.press("role:button[外观与提示]")?;
    on.ui.wait_for("role:button[鼠标]")?;
    Ok(moving.load(Ordering::SeqCst))
}

#[test]
fn the_page_keeps_still_when_asked() -> Result<(), String> {
    assert!(moving("")? > 0, "its switches and folded parts move");
    assert_eq!(moving("[ui.feedback]\nreduced_motion = true\n")?, 0);
    Ok(())
}

#[test]
fn a_preview_shows_what_was_just_changed() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    let service = Service::start(&on.app);
    on.ui.press("label:减弱动效")?;
    on.ui.press("试看")?;
    let until = std::time::Instant::now() + SOON;
    while service.hud.previewed.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < until, "nothing was previewed");
        std::thread::sleep(Duration::from_millis(10));
    }
    let look = service.hud.previewed.lock().unwrap()[0].clone();
    service.hud.preview.add_permits(1);
    assert!(look.is_some_and(|look| look.reduced_motion), "the look before");
    Ok(())
}

#[test]
fn a_preview_tells_when_it_plays_and_why_it_did_not() -> Result<(), String> {
    const NOTHING: &str = "所有提示都已关闭，没有可试看的内容";
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("试看")?;
    on.ui.wait_for("未连接到本地守护服务，无法试看。")?;

    let service = Service::start(&on.app);
    let dark = InputFeedbackConfig {
        pointer_cursor: false,
        pointer_trail: false,
        pointer_clicks: false,
        pointer_drag: false,
        pointer_scroll: false,
        keystrokes: false,
        text_input: false,
        wait_and_observe: false,
        annotations: false,
        edge_glow: false,
        ..InputFeedbackConfig::default()
    };
    *service.hud.look.lock().unwrap() = dark.clone();
    on.ui.press("试看")?;
    on.ui.wait_for("正在试看…")?;
    assert!(!on.ui.shows("未连接到本地守护服务，无法试看。"));
    service.hud.preview.add_permits(1);
    on.ui.wait_for(NOTHING)?;
    on.ui.wait_for("试看")?;

    *service.hud.look.lock().unwrap() = InputFeedbackConfig {
        edge_glow: true,
        ..dark
    };
    service.hud.preview.add_permits(1);
    on.ui.press("试看")?;
    on.ui.wait_for("正在试看…")?;
    on.ui.wait_for_gone("正在试看…", Duration::from_secs(20))?;
    on.ui.wait_for("试看")?;
    assert!(!on.ui.shows(NOTHING));
    Ok(())
}

#[test]
fn the_floating_assistant_takes_its_form_and_side_shown_or_not() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    let windows = Arc::new(Windows::default());
    on.app.connect_windows(windows.clone()).unwrap();
    on.ui.press("立即唤起")?;
    windows.wait_shown(true);

    on.ui.press("顶部悬浮球")?;
    on.wait_saved("the orb", |c| c.ui.capsule_style == CapsuleStyle::Orb);
    assert!(matches!(
        *windows.capsule.lock().unwrap(),
        Some(CapsulePlacement {
            mode: CapsuleState::Orb,
            ..
        })
    ));

    on.ui.press("label:显示桌面悬浮助手")?;
    on.wait_saved("it hidden", |c| !c.ui.capsule_visible);
    assert!(!windows.visible.load(Ordering::SeqCst));
    on.ui.press("右侧")?;
    on.ui.press("底部悬浮条")?;
    on.wait_saved("a bar on the right", |c| {
        c.ui.capsule_anchor == CapsuleAnchor::Right && c.ui.capsule_style == CapsuleStyle::Bar
    });
    assert!(
        !windows.visible.load(Ordering::SeqCst),
        "choosing how it looks shows it"
    );

    on.ui.press("label:显示桌面悬浮助手")?;
    on.wait_saved("it shown", |c| c.ui.capsule_visible);
    let shown = windows.capsule.lock().unwrap().unwrap();
    assert_eq!(shown.mode, CapsuleState::Collapsed);
    assert!(shown.rect.x > 960, "{:?}", shown.rect);
    Ok(())
}

#[test]
fn a_floating_assistant_that_screenshots_show_is_told() -> Result<(), String> {
    const TOLD: &str = "悬浮助手会出现在截图里";
    let mut on = settings_at(Page::Appearance, "");
    let windows = Arc::new(Windows::default());
    on.app.connect_windows(windows.clone()).unwrap();
    on.ui.press("立即唤起")?;
    windows.wait_shown(true);
    assert!(!on.ui.shows(TOLD));

    windows.in_screenshots.store(true, Ordering::SeqCst);
    on.ui.press("立即唤起")?;
    on.ui.wait_for(TOLD)?;
    on.ui.press("label:显示桌面悬浮助手")?;
    on.ui.wait_for_gone(TOLD, SOON)
}
