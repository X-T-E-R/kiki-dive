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

pub fn update(
    workspace: Rect,
    excluded: bool,
    pill: Option<(Rect, &Pixmap)>,
    panel: Option<(Rect, &Pixmap)>,
    clear_panel: bool,
    canvas: Option<(Rect, &Pixmap)>,
) {
    let mut slot = SNAPSHOT.lock().unwrap();
    OVERLAY_EXCLUDED.store(i8::from(excluded), Ordering::Release);
    if !RECORDING_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut next = slot.as_deref().cloned().unwrap_or(HudSnapshot {
        workspace,
        excluded,
        pill: None,
        panel: None,
        canvas: None,
    });
    next.workspace = workspace;
    next.excluded = excluded;
    if let Some((bounds, image)) = pill {
        next.pill = Some((bounds, image.clone()));
    }
    if clear_panel {
        next.panel = None;
    } else if let Some((bounds, image)) = panel {
        next.panel = Some((bounds, image.clone()));
    }
    if let Some((bounds, image)) = canvas {
        next.canvas = Some((bounds, image.clone()));
    }
    *slot = Some(Arc::new(next));
}

pub fn clear() {
    let mut slot = SNAPSHOT.lock().unwrap();
    OVERLAY_EXCLUDED.store(-1, Ordering::Release);
    *slot = None;
}
