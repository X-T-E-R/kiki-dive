//! Retained HUD surface snapshot for optional Windows operator recording compositing.
//! Never affects `WDA_EXCLUDEFROMCAPTURE` or AI/MCP/review observations.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI8, Ordering},
};

use tiny_skia::Pixmap;

use crate::desktop::Rect;

#[derive(Clone, Debug)]
pub struct HudSnapshot {
    pub workspace: Rect,
    pub excluded: bool,
    pub pill: Option<(Rect, Pixmap)>,
    pub panel: Option<(Rect, Pixmap)>,
    pub canvas: Option<(Rect, Pixmap)>,
}

static SNAPSHOT: Mutex<Option<Arc<HudSnapshot>>> = Mutex::new(None);
static RECORDING_ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERLAY_EXCLUDED: AtomicI8 = AtomicI8::new(-1);

pub fn overlay_excluded() -> Option<bool> {
    match OVERLAY_EXCLUDED.load(Ordering::Acquire) {
        -1 => None,
        value => Some(value != 0),
    }
}

#[must_use]
pub struct RecordingGuard(());

pub fn begin_recording() -> RecordingGuard {
    RECORDING_ACTIVE.store(true, Ordering::Release);
    RecordingGuard(())
}

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        RECORDING_ACTIVE.store(false, Ordering::Release);
        *SNAPSHOT.lock().unwrap() = None;
    }
}

pub fn current() -> Option<Arc<HudSnapshot>> {
    SNAPSHOT.lock().unwrap().clone()
}

fn copy_layer_into(target: &mut Option<(Rect, Pixmap)>, bounds: Rect, image: &Pixmap) {
    if let Some((dst_bounds, dst_pixmap)) = target.as_mut()
        && dst_pixmap.width() == image.width()
        && dst_pixmap.height() == image.height()
    {
        *dst_bounds = bounds;
        dst_pixmap.data_mut().copy_from_slice(image.data());
        return;
    }
    *target = Some((bounds, image.clone()));
}

pub fn update(
    workspace: Rect,
    excluded: bool,
    pill: Option<(Rect, &Pixmap)>,
    panel: Option<(Rect, &Pixmap)>,
    clear_panel: bool,
    canvas: Option<(Rect, &Pixmap)>,
) {
    OVERLAY_EXCLUDED.store(i8::from(excluded), Ordering::Release);
    if !RECORDING_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut slot = SNAPSHOT.lock().unwrap();
    if !RECORDING_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if let Some(existing) = slot.as_mut()
        && let Some(mut_snap) = Arc::get_mut(existing)
    {
        mut_snap.workspace = workspace;
        mut_snap.excluded = excluded;
        if let Some((bounds, image)) = pill {
            copy_layer_into(&mut mut_snap.pill, bounds, image);
        }
        if clear_panel {
            mut_snap.panel = None;
        } else if let Some((bounds, image)) = panel {
            copy_layer_into(&mut mut_snap.panel, bounds, image);
        }
        if let Some((bounds, image)) = canvas {
            copy_layer_into(&mut mut_snap.canvas, bounds, image);
        }
        return;
    }
    let prev = slot.as_deref();
    let next_pill = match pill {
        Some((bounds, image)) => Some((bounds, image.clone())),
        None => prev.and_then(|s| s.pill.clone()),
    };
    let next_panel = if clear_panel {
        None
    } else if let Some((bounds, image)) = panel {
        Some((bounds, image.clone()))
    } else {
        prev.and_then(|s| s.panel.clone())
    };
    let next_canvas = match canvas {
        Some((bounds, image)) => Some((bounds, image.clone())),
        None => prev.and_then(|s| s.canvas.clone()),
    };
    *slot = Some(Arc::new(HudSnapshot {
        workspace,
        excluded,
        pill: next_pill,
        panel: next_panel,
        canvas: next_canvas,
    }));
}

pub fn clear() {
    let mut slot = SNAPSHOT.lock().unwrap();
    OVERLAY_EXCLUDED.store(-1, Ordering::Release);
    *slot = None;
}
