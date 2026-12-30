#[cfg(feature = "byok")]
use divekit_contract::{CoreAction, DesktopDirect};
pub use divekit_desktop::control::desktop_ops::*;
#[cfg(feature = "byok")]
use std::time::Duration;

#[cfg(feature = "byok")]
const _: () = assert!(EFFECTIVE_MAX_BATCH_STEPS == crate::control::ActionBlock::MAX_STEPS);

/// Converts one non-batch [`CoreAction`] into Form B's internal [`super::Update`]
/// so legacy annotation/motor/review paths share a single ingress adapter.
#[cfg(feature = "byok")]
pub fn core_action_to_update(action: CoreAction) -> Result<super::Update, String> {
    use super::{Action, Update};
    let converted = match action {
        CoreAction::Move { target } => Action::Move { target },
        CoreAction::Click { target, button, count } => Action::Click { target, button, count },
        CoreAction::MouseDown { target, button } => Action::MouseDown { target, button },
        CoreAction::MouseUp { target, button } => Action::MouseUp { target, button },
        CoreAction::Drag { from, to } => Action::Drag { from, to },
        CoreAction::Scroll { target, delta } => Action::Scroll { target, delta },
        CoreAction::Key { chord } => Action::Key { chord },
        CoreAction::KeyDown { key } => Action::KeyDown { key },
        CoreAction::KeyUp { key } => Action::KeyUp { key },
        CoreAction::ReleaseAll => Action::ReleaseAll,
        CoreAction::Text(text) => Action::Text(text),
        CoreAction::Inspect { target } => Action::Inspect { target },
        CoreAction::WaitMs(ms) => Action::Wait(Duration::from_millis(ms)),
        CoreAction::Stop => Action::Stop,
        CoreAction::Batch { .. } => {
            return Err("CoreAction::Batch must be dispatched through the batch lane".into());
        }
    };
    Ok(Update::Ready(converted))
}

#[cfg(feature = "byok")]
/// Review card content for a mutating direct request; never exposes raw
/// typed values (only character counts for `Set`).
pub fn direct_review_details(request: &DesktopDirect) -> std::sync::Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    let clean = |value: &str| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let details = match request {
        DesktopDirect::LaunchApp { app, .. } => ReviewDetails {
            action: ReviewAction::LaunchApp,
            target: clean(app),
            application: clean(app),
            display: None,
            effect: None,
        },
        DesktopDirect::OpenUrl { url } => ReviewDetails {
            action: ReviewAction::OpenUrl,
            target: clean(url),
            application: None,
            display: None,
            effect: None,
        },
        DesktopDirect::ListWindows { .. } => ReviewDetails {
            action: ReviewAction::FocusWindow,
            target: None,
            application: None,
            display: None,
            effect: Some("List windows".into()),
        },
        DesktopDirect::FocusWindow { window } => ReviewDetails {
            action: ReviewAction::FocusWindow,
            target: clean(window),
            application: None,
            display: None,
            effect: None,
        },
        DesktopDirect::SetWindowState { window, state } => {
            use divekit_contract::WindowStateAction;
            let action = match state {
                WindowStateAction::Minimize => "minimize",
                WindowStateAction::Maximize => "maximize",
                WindowStateAction::Restore => "restore",
                WindowStateAction::Close => "close",
            };
            ReviewDetails {
                action: ReviewAction::FocusWindow,
                target: clean(window),
                application: None,
                display: None,
                effect: Some(format!("Set window state to {action}")),
            }
        }
        DesktopDirect::SetWindowBounds {
            window,
            x,
            y,
            width,
            height,
            ..
        } => ReviewDetails {
            action: ReviewAction::FocusWindow,
            target: clean(window),
            application: None,
            display: None,
            effect: Some(format!("Set window bounds to {x},{y} {width}x{height}")),
        },
        DesktopDirect::Press { element } => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: clean(element),
            application: None,
            display: None,
            effect: Some("Press element".into()),
        },
        DesktopDirect::Set { element, value } => ReviewDetails {
            action: ReviewAction::Text {
                characters: value.chars().count(),
            },
            target: clean(element),
            application: None,
            display: None,
            effect: Some("Set element value".into()),
        },
        DesktopDirect::Focus { element } => ReviewDetails {
            action: ReviewAction::FocusWindow,
            target: clean(element),
            application: None,
            display: None,
            effect: Some("Focus element".into()),
        },
        DesktopDirect::ObserveView { .. } | DesktopDirect::WaitSettle { .. } => ReviewDetails {
            action: ReviewAction::Wait { ms: 0 },
            target: None,
            application: None,
            display: None,
            effect: Some("Observe desktop".into()),
        },
    };
    std::sync::Arc::new(details)
}
