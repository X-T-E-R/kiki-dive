//! Showing, placing and switching the capsule, and opening the settings.

use std::sync::Arc;

use kiki_dive_runtime::config::{CapsuleAnchor, CapsuleStyle, UiSettings};

use super::{DesktopAppState, change_config_core};
use crate::{
    capsule::{
        self, CapsuleStateEvent,
        layout::{CapsuleState, HorizontalAnchor},
    },
    host::{DesktopApp, DesktopEvent, SettingsTarget},
};

pub fn horizontal_anchor_from_config(anchor: CapsuleAnchor) -> HorizontalAnchor {
    match anchor {
        CapsuleAnchor::Left => HorizontalAnchor::Left,
        CapsuleAnchor::Center => HorizontalAnchor::Center,
        CapsuleAnchor::Right => HorizontalAnchor::Right,
    }
}

pub fn config_anchor_from_horizontal(anchor: HorizontalAnchor) -> CapsuleAnchor {
    match anchor {
        HorizontalAnchor::Left => CapsuleAnchor::Left,
        HorizontalAnchor::Center => CapsuleAnchor::Center,
        HorizontalAnchor::Right => CapsuleAnchor::Right,
    }
}

pub fn get_capsule_state(state: &DesktopAppState) -> CapsuleStateEvent {
    *state.capsule_state.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn capsule_mode_from_style(style: CapsuleStyle) -> CapsuleState {
    match style {
        CapsuleStyle::Bar => CapsuleState::Collapsed,
        CapsuleStyle::Orb => CapsuleState::Orb,
    }
}

/// `None` for the card, which the capsule never starts as.
fn style_of(mode: CapsuleState) -> Option<CapsuleStyle> {
    match mode {
        CapsuleState::Collapsed => Some(CapsuleStyle::Bar),
        CapsuleState::Orb => Some(CapsuleStyle::Orb),
        CapsuleState::Expanded => None,
    }
}

/// Switches between orb, bar and card, showing the capsule if it is hidden, and
/// remembers the orb or bar for the next start. A new `anchor` docks it there.
pub async fn set_capsule_mode(
    app: &DesktopApp,
    mode: CapsuleState,
    anchor: HorizontalAnchor,
) -> Result<CapsuleStateEvent, String> {
    let previous = capsule::current_state(app);
    // Only opening the card takes the keyboard.
    let opening = previous.mode != CapsuleState::Expanded || !previous.visible;
    let ui = app.load_config().ui;
    let docks = anchor != previous.anchor;
    let position = ui.capsule_position.filter(|_| !docks);
    let event = capsule::show(app, mode, anchor, None, position, opening)?;
    let style = style_of(mode).filter(|style| *style != ui.capsule_style);
    if docks || style.is_some() {
        save_capsule(app, |ui| {
            ui.capsule_anchor = config_anchor_from_horizontal(anchor);
            ui.capsule_position = position;
            ui.capsule_style = style.unwrap_or(ui.capsule_style);
        })?;
    }
    Ok(event)
}

/// Chooses what the capsule looks like folded, now and from the next start on.
/// Never shows a hidden one, and leaves an open card open.
pub async fn set_capsule_style(app: &DesktopApp, style: CapsuleStyle) -> Result<CapsuleStateEvent, String> {
    let current = capsule::current_state(app);
    let mode = capsule_mode_from_style(style);
    let position = app.load_config().ui.capsule_position;
    let event = if current.mode == CapsuleState::Expanded && current.visible {
        app.capsule.fold_to(mode);
        current
    } else if current.visible {
        capsule::show(app, mode, current.anchor, None, position, false)?
    } else {
        capsule::hide(app, mode, current.anchor, position)?
    };
    save_capsule(app, |ui| ui.capsule_style = style)?;
    Ok(event)
}

/// Docks the capsule to `anchor`, wherever it was dragged. Never shows a hidden one.
pub async fn set_capsule_anchor(app: &DesktopApp, anchor: HorizontalAnchor) -> Result<CapsuleStateEvent, String> {
    app.capsule.forget_expanded_drag();
    let current = capsule::current_state(app);
    let event = if current.visible {
        capsule::show(app, current.mode, anchor, None, None, false)?
    } else {
        capsule::hide(app, current.mode, anchor, None)?
    };
    save_capsule(app, |ui| {
        ui.capsule_anchor = config_anchor_from_horizontal(anchor);
        ui.capsule_position = None;
    })?;
    Ok(event)
}

/// Remembers a change the capsule already shows.
fn save_capsule(app: &DesktopApp, edit: impl FnOnce(&mut UiSettings)) -> Result<(), String> {
    let snapshot = change_config_core(app, |cfg| {
        edit(&mut cfg.ui);
        Ok(())
    })
    .map_err(|err| format!("悬浮块已经改好，但未能保存这项设置，下次启动会变回原样：{err}"))?;
    app.emit(DesktopEvent::ConfigChanged(Arc::new(snapshot)));
    Ok(())
}

/// Fits the expanded card to its content's measured height.
pub async fn report_capsule_height(
    app: &DesktopApp,
    content_height: f64,
    layout_revision: Option<u64>,
) -> Result<Option<CapsuleStateEvent>, String> {
    capsule::resize_expanded(app, content_height, layout_revision)
}

/// Shows or hides the capsule and remembers the choice. Hiding it never stops
/// the assistant, voice capture or the conversation.
pub async fn set_capsule_visible(
    app: &DesktopApp,
    visible: bool,
    mode: Option<CapsuleState>,
    anchor: Option<HorizontalAnchor>,
) -> Result<CapsuleStateEvent, String> {
    let current = capsule::current_state(app);
    let mode = mode.unwrap_or(current.mode);
    let anchor = anchor.unwrap_or(current.anchor);
    let position = app.load_config().ui.capsule_position;
    let event = if visible {
        capsule::show(app, mode, anchor, None, position, true)?
    } else {
        capsule::hide(app, mode, anchor, position)?
    };
    save_capsule(app, |ui| {
        ui.capsule_visible = visible;
        ui.capsule_anchor = config_anchor_from_horizontal(anchor);
    })?;
    Ok(event)
}

pub async fn toggle_capsule_visible(app: &DesktopApp) -> Result<CapsuleStateEvent, String> {
    let visible = capsule::current_state(app).visible;
    set_capsule_visible(app, !visible, None, None).await
}

/// Brings the capsule up as it last was.
pub async fn summon_capsule(app: &DesktopApp) -> Result<CapsuleStateEvent, String> {
    set_capsule_visible(app, true, None, None).await
}

/// Moves the capsule and remembers the position.
pub async fn save_capsule_position(
    app: &DesktopApp,
    x: f64,
    y: f64,
) -> Result<CapsuleStateEvent, String> {
    let current = capsule::current_state(app);
    let position = capsule::move_to(app, current.mode, x, y)?;
    save_capsule(app, |ui| ui.capsule_position = Some(position))?;
    let event = CapsuleStateEvent {
        position: Some(position),
        ..current
    };
    if let Ok(mut guard) = app.capsule_state.lock() {
        *guard = event;
    }
    app.emit(DesktopEvent::Capsule(event));
    Ok(event)
}

/// Docks the capsule back to its anchor.
pub async fn reset_capsule_position(app: &DesktopApp) -> Result<CapsuleStateEvent, String> {
    app.capsule.forget_expanded_drag();
    save_capsule(app, |ui| ui.capsule_position = None)?;
    let current = capsule::current_state(app);
    if current.visible {
        capsule::show(app, current.mode, current.anchor, None, None, false)
    } else {
        capsule::hide(app, current.mode, current.anchor, None)
    }
}

pub async fn open_settings(
    app: &DesktopApp,
    tab: Option<String>,
    field: Option<String>,
) -> Result<(), String> {
    let trimmed = |value: Option<String>| {
        value
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    app.windows()?.open_settings(SettingsTarget {
        tab: trimmed(tab),
        field: trimmed(field),
    })
}

#[cfg(test)]
mod tests {
    use kiki_dive_runtime::config::CapsulePosition;

    use super::*;
    use crate::test_support::test_app;

    #[tokio::test]
    async fn capsule_position_persists_and_resets_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _windows) = test_app(tmp.path());
        let saved = save_capsule_position(&state, 320.0, 180.0)
            .await
            .expect("save capsule pos");
        assert_eq!(saved.position, Some(CapsulePosition { x: 320.0, y: 180.0 }));
        assert_eq!(
            state.load_config().ui.capsule_position,
            Some(CapsulePosition { x: 320.0, y: 180.0 })
        );

        reset_capsule_position(&state).await.expect("reset capsule pos");
        assert_eq!(state.load_config().ui.capsule_position, None);
    }

    #[tokio::test]
    async fn the_folded_form_comes_back_after_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, windows) = test_app(dir.path());
        set_capsule_mode(&app, CapsuleState::Orb, HorizontalAnchor::Center).await.expect("orb");
        // The card is not a form to start in.
        set_capsule_mode(&app, CapsuleState::Expanded, HorizontalAnchor::Center).await.expect("card");
        let (restarted, _) = test_app(dir.path());
        assert_eq!(get_capsule_state(&restarted).mode, CapsuleState::Orb);

        // Chosen in the settings, it neither closes the card nor shows a hidden capsule.
        let open = set_capsule_style(&app, CapsuleStyle::Bar).await.expect("bar");
        assert_eq!(open.mode, CapsuleState::Expanded);
        set_capsule_visible(&app, false, Some(CapsuleState::Collapsed), None).await.expect("hide");
        let hidden = set_capsule_style(&app, CapsuleStyle::Orb).await.expect("orb");
        assert_eq!((hidden.visible, hidden.mode), (false, CapsuleState::Orb));
        assert!(!windows.with(|w| w.visible));
    }

    #[tokio::test]
    async fn a_new_anchor_moves_a_dragged_capsule() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, windows) = test_app(dir.path());
        set_capsule_visible(&app, true, None, None).await.expect("show");
        save_capsule_position(&app, 700.0, 300.0).await.expect("drag");
        let dragged = windows.with(|w| w.rect).expect("placed");

        let docked = set_capsule_mode(&app, CapsuleState::Collapsed, HorizontalAnchor::Left).await.expect("dock");

        let rect = windows.with(|w| w.rect).expect("placed");
        assert_ne!((rect.x, rect.y), (dragged.x, dragged.y));
        assert_eq!(docked.position, None);
        let ui = app.load_config().ui;
        assert_eq!((ui.capsule_anchor, ui.capsule_position), (CapsuleAnchor::Left, None));

        save_capsule_position(&app, 700.0, 300.0).await.expect("drag");
        let right = set_capsule_anchor(&app, HorizontalAnchor::Right).await.expect("dock");
        assert_eq!((right.anchor, right.position), (HorizontalAnchor::Right, None));
        assert!(windows.with(|w| w.rect).expect("placed").x > rect.x);
    }

    #[tokio::test]
    async fn a_window_that_cannot_change_leaves_the_capsule_as_it_was() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, windows) = test_app(dir.path());
        let before = set_capsule_mode(&app, CapsuleState::Orb, HorizontalAnchor::Right).await.expect("orb");
        windows.with(|w| w.refuse_placement = Some("窗口忙".to_owned()));

        let err = set_capsule_mode(&app, CapsuleState::Expanded, HorizontalAnchor::Left).await.expect_err("refused");

        assert!(err.contains("窗口忙"), "{err}");
        assert_eq!(get_capsule_state(&app), before);
        let ui = app.load_config().ui;
        assert_eq!((ui.capsule_style, ui.capsule_anchor), (CapsuleStyle::Orb, CapsuleAnchor::Right));
    }

    #[tokio::test]
    async fn a_choice_that_cannot_be_saved_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, windows) = test_app(dir.path());
        std::fs::write(app.config_path(), "ui = [").expect("break the file");

        let err = set_capsule_visible(&app, true, None, None).await.expect_err("not saved");

        assert!(err.contains("未能保存"), "{err}");
        assert!(windows.with(|w| w.visible));
        assert_eq!(std::fs::read_to_string(app.config_path()).expect("read"), "ui = [");
    }

    #[tokio::test]
    async fn a_capsule_that_screenshots_still_show_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, windows) = test_app(dir.path());
        let kept_out = set_capsule_visible(&app, true, None, None).await.expect("show");
        assert_eq!(kept_out.in_screenshots, Some(false));

        windows.with(|w| w.in_screenshots = true);
        let seen = set_capsule_visible(&app, true, None, None).await.expect("show");
        assert_eq!(seen.in_screenshots, Some(true));
    }
}
