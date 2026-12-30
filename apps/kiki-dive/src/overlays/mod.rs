//! The overlays of running plugins: one click-through window each, drawn here
//! from what the plugin describes.

mod key_hints;
pub mod user_message_bubble;

pub use user_message_bubble::user_message_bubble;

use divekit_contract::FeedbackAnchor;
use kiki_dive_contract::PluginPlacement;
use kiki_desktop_core::plugins;
use nsh_core::{element::desktop::displays, prelude::*};

use crate::{
    store::Store,
    windows::{Windows, overlay_window},
};

/// The windows of the overlays the backend asked for.
pub fn plugin_overlays(store: Store, windows: Windows) -> impl IntoElement {
    let contents = resource(
        move || {
            // What they show depends on the plugin's settings and on the user's.
            store.snapshot.with(|_| ());
            windows.overlays.with(|o| !o.is_empty()).then_some(())
        },
        move |(), _| {
            let read = store.call(|app| async move { plugins::running_overlays(&app).await });
            async move {
                read.await
                    .inspect_err(|err| tracing::warn!("plugin overlays keep their look: {err}"))
            }
        },
    );
    each(
        windows.overlays,
        |spec| spec.plugin_id.clone(),
        move |spec, _| {
            let id = spec.with_untracked(|s| s.plugin_id.clone());
            let overlay = {
                let id = id.clone();
                computed(move || contents.with(|c| c.and_then(|c| c.get(&id).cloned())))
            };
            let placed = computed(move || {
                let scale = overlay.with(|o| o.as_ref().map(|o| o.look.scale))?;
                let placement = spec.with(|s| s.placement.clone());
                Some((frame(&placement, scale, work_area()), placement.anchor))
            });
            // A window opens in its place: another place is another window.
            dynamic(move || {
                placed.get().map(|(frame, anchor)| {
                    overlay_window(store, &id, frame, move || key_hints::key_hints(store, overlay, anchor))
                })
            })
        },
    )
}

/// The part of the primary display windows use; `None` while no display is known.
fn work_area() -> Option<Bounds<Points>> {
    let displays = displays();
    displays
        .iter()
        .find(|d| d.primary)
        .or(displays.first())
        .map(|d| d.visible_bounds)
}

/// Where an overlay goes. Its size is at a scale of 1; it always fits `area`.
fn frame(placement: &PluginPlacement, scale: f32, area: Option<Bounds<Points>>) -> Bounds<Points> {
    let wanted = [placement.width, placement.height].map(|side| side as f32 * scale);
    let area = area.unwrap_or(Bounds::new(point(px(0.0), px(0.0)), size(px(wanted[0]), px(wanted[1]))));
    let (left, top) = (area.origin.x.0, area.origin.y.0);
    let (across, down) = (area.size.width.0, area.size.height.0);
    let (width, height) = (wanted[0].min(across), wanted[1].min(down));
    let (dx, dy) = (placement.offset_x as f32, placement.offset_y as f32);
    let x = match placement.anchor {
        FeedbackAnchor::TopLeft | FeedbackAnchor::BottomLeft | FeedbackAnchor::Custom => dx,
        FeedbackAnchor::TopRight | FeedbackAnchor::BottomRight => across - width - dx,
        // A window cannot chase the pointer: it goes where the built-in hints
        // go when they know of no pointer.
        FeedbackAnchor::TopCenter | FeedbackAnchor::BottomCenter | FeedbackAnchor::FollowCursor => {
            (across - width) / 2.0
        }
    };
    let y = if from_top(placement.anchor) {
        dy
    } else {
        down - height - dy
    };
    Bounds::new(
        point(
            px(left + x.clamp(0.0, across - width)),
            px(top + y.clamp(0.0, down - height)),
        ),
        size(px(width), px(height)),
    )
}

/// Whether hints pile down from the top of their window rather than up from its
/// bottom.
const fn from_top(anchor: FeedbackAnchor) -> bool {
    matches!(
        anchor,
        FeedbackAnchor::TopLeft | FeedbackAnchor::TopCenter | FeedbackAnchor::TopRight | FeedbackAnchor::Custom
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(anchor: FeedbackAnchor, offset: (i32, i32), scale: f32) -> [f32; 4] {
        let placement = PluginPlacement {
            anchor,
            offset_x: offset.0,
            offset_y: offset.1,
            width: 400,
            height: 200,
        };
        // A second display to the left, a taskbar at the bottom.
        let area = Bounds::new(point(px(100.0), px(0.0)), size(px(1920.0), px(1040.0)));
        let at = frame(&placement, scale, Some(area));
        [at.origin.x.0, at.origin.y.0, at.size.width.0, at.size.height.0]
    }

    #[test]
    fn overlays_stand_at_their_anchor_inside_the_work_area() {
        use FeedbackAnchor::{BottomCenter, BottomLeft, BottomRight, Custom, FollowCursor, TopCenter, TopRight};
        assert_eq!(placed(BottomLeft, (24, 24), 1.0), [124.0, 816.0, 400.0, 200.0]);
        assert_eq!(placed(BottomRight, (24, 24), 1.0), [1596.0, 816.0, 400.0, 200.0]);
        assert_eq!(placed(TopRight, (0, 10), 1.0), [1620.0, 10.0, 400.0, 200.0]);
        assert_eq!(placed(TopCenter, (24, 0), 1.0), [860.0, 0.0, 400.0, 200.0]);
        assert_eq!(placed(FollowCursor, (0, 24), 1.0), placed(BottomCenter, (0, 24), 1.0));
        assert_eq!(placed(Custom, (300, 500), 1.0), [400.0, 500.0, 400.0, 200.0]);
        // Bigger with the hints, never off the display.
        assert_eq!(placed(BottomLeft, (24, 24), 2.0), [124.0, 616.0, 800.0, 400.0]);
        assert_eq!(placed(Custom, (9000, -50), 1.0), [1620.0, 0.0, 400.0, 200.0]);
    }
}
