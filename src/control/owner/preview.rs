//! A demonstration of the HUD look. It talks to the overlay alone, so it can
//! neither move real input nor leave a trace in the event hub or the ledger.
use std::time::Duration;

use divekit_contract::{CursorSemantic, DragPhase, InputFeedbackConfig, MouseButton, NormPoint, ObserveKind, OverlaySessionState, PointerButtonPhase};
use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, sleep, sleep_until},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    Owner,
    SessionState::*,
    feedback::{map_physical_to_workspace, monitors_workspace, rect_in_workspace},
};
use crate::{
    desktop::{DesktopBackend, MonitorInfo, Rect},
    overlay::{FEEDBACK_PREVIEW_SESSION, Overlay},
};

const SHORTEST: Duration = Duration::from_secs(4);

/// Shown to the user as they are.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PreviewError {
    #[error("当前环境没有可显示的 HUD，无法试看")]
    Unavailable,
    #[error("正在执行任务，结束后再试看")]
    Busy,
    #[error("试看正在进行中")]
    Running,
    #[error("试看被新的操作打断，已提前结束")]
    Interrupted,
    #[error("所有提示都已关闭，没有可试看的内容")]
    NothingEnabled,
    #[error("试看的设置无效：{0}")]
    InvalidConfig(String),
}

impl PreviewError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "preview_unavailable",
            Self::Busy => "preview_busy",
            Self::Running => "preview_running",
            Self::Interrupted => "preview_interrupted",
            Self::NothingEnabled => "preview_nothing_enabled",
            Self::InvalidConfig(_) => "preview_invalid_config",
        }
    }
}

pub(super) struct Preview {
    /// Cancelled once the preview is over, whatever ended it.
    over: CancellationToken,
    _end_with_owner: DropGuard,
    task: JoinHandle<()>,
}

impl Owner {
    pub(super) fn preview_feedback(
        &mut self,
        config: Option<InputFeedbackConfig>,
        reply: oneshot::Sender<Result<(), PreviewError>>,
    ) {
        if self.occupied() {
            let _ = reply.send(Err(PreviewError::Busy));
            return;
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|preview| !preview.over.is_cancelled())
        {
            let _ = reply.send(Err(PreviewError::Running));
            return;
        }
        let previous = self.preview.take().map(|preview| preview.task);
        let over = CancellationToken::new();
        let (stop, desktop, overlay) = (over.clone(), self.desktop.clone(), self.overlay.clone());
        let task = tokio::spawn(async move {
            // Its end must not reach the overlay after our beginning.
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => Err(PreviewError::Interrupted),
                result = play(&*desktop, &*overlay, config) => result,
            };
            overlay.end_feedback_preview();
            stop.cancel();
            let _ = reply.send(result);
        });
        self.preview = Some(Preview {
            _end_with_owner: over.clone().drop_guard(),
            over,
            task,
        });
    }

    pub(super) fn stop_preview(&self) {
        if let Some(preview) = &self.preview {
            preview.over.cancel();
        }
    }

    /// Real work owns the HUD.
    pub(super) fn occupied(&self) -> bool {
        matches!(self.status.state, Running | Reviewing | Editing)
            || self.job.is_some()
            || self.direct_job.is_some()
            || self.pending.is_some()
            || self.browser_runs > 0
    }
}

struct Stage<'a> {
    overlay: &'a dyn Overlay,
    monitors: Vec<MonitorInfo>,
    screen: Rect,
    seq: u64,
}

impl Stage<'_> {
    fn show(&mut self, payload: RuntimeEventPayload) {
        self.seq += 1;
        self.overlay.runtime_event(RuntimeEvent {
            seq: self.seq,
            ts_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
            session_id: FEEDBACK_PREVIEW_SESSION.into(),
            monitor_id: self
                .monitors
                .iter()
                .find(|monitor| monitor.bounds == self.screen)
                .map(|monitor| monitor.id.clone()),
            payload,
        });
    }

    fn pixel(&self, x: f64, y: f64) -> (i32, i32) {
        let along = |start: i32, extent: u32, share: f64| {
            start.saturating_add((f64::from(extent.saturating_sub(1)) * share) as i32)
        };
        (
            along(self.screen.x, self.screen.width, x),
            along(self.screen.y, self.screen.height, y),
        )
    }

    /// A share of the screen, as the overlay's canvas coordinates.
    fn at(&self, x: f64, y: f64) -> NormPoint {
        map_physical_to_workspace(self.pixel(x, y), &self.monitors, Some(self.screen)).0
    }
}

async fn play(
    desktop: &dyn DesktopBackend,
    overlay: &dyn Overlay,
    config: Option<InputFeedbackConfig>,
) -> Result<(), PreviewError> {
    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "HUD preview unavailable");
        PreviewError::Unavailable
    };
    let look = overlay
        .begin_feedback_preview(config)
        .await
        .map_err(|error| unavailable(&error))?;
    let moves = look.pointer_cursor || look.pointer_trail;
    if !(moves
        || look.pointer_clicks
        || look.pointer_drag
        || look.pointer_scroll
        || look.keystrokes
        || look.text_input
        || look.wait_and_observe
        || look.annotations
        || look.edge_glow)
    {
        return Err(PreviewError::NothingEnabled);
    }
    let topology = desktop.display_topology().await.map_err(|error| unavailable(&error))?;
    let monitors: Vec<MonitorInfo> = topology.monitors;
    let screen = monitors
        .iter()
        .find(|monitor| monitor.primary)
        .or_else(|| monitors.first())
        .map_or(topology.bounds, |monitor| monitor.bounds);
    let mut stage = Stage {
        overlay,
        monitors,
        screen,
        seq: 0,
    };
    let started = Instant::now();
    let beat = Duration::from_millis(200);

    if moves {
        let steps = 7;
        for step in 0..=steps {
            let share = f64::from(step) / f64::from(steps);
            stage.show(RuntimeEventPayload::PointerMove {
                point: stage.at(0.38 + 0.12 * share, 0.60 - 0.10 * share * share),
                vx: 0.0,
                vy: 0.0,
                semantic: CursorSemantic::Arrow,
            });
            sleep(Duration::from_millis(40)).await;
        }
    }
    if look.pointer_clicks {
        stage.show(RuntimeEventPayload::PointerButton {
            point: stage.at(0.5, 0.5),
            button: MouseButton::Left,
            phase: PointerButtonPhase::Click,
            count: 1,
        });
        sleep(beat).await;
    }
    if look.pointer_drag {
        for (phase, x) in [(DragPhase::Start, 0.5), (DragPhase::Move, 0.55), (DragPhase::End, 0.6)] {
            stage.show(RuntimeEventPayload::PointerDrag {
                from: stage.at(0.5, 0.5),
                to: stage.at(x, 0.5),
                button: MouseButton::Left,
                phase,
            });
            sleep(Duration::from_millis(80)).await;
        }
    }
    if look.pointer_scroll {
        stage.show(RuntimeEventPayload::Scroll {
            point: stage.at(0.6, 0.5),
            delta_x: 0,
            delta_y: -3,
        });
        sleep(beat).await;
    }
    if look.keystrokes {
        stage.show(RuntimeEventPayload::Hotkey {
            chord: vec!["Ctrl".into(), "S".into()],
            repeat: 1,
            anchor_norm: Some(stage.at(0.5, 0.5)),
            hold_ms: None,
            app_name: None,
        });
        sleep(beat + Duration::from_millis(100)).await;
    }
    if look.text_input {
        let text = "你好，Kiki";
        stage.show(RuntimeEventPayload::Text {
            preview: Some(text.into()),
            char_count: text.chars().count(),
            masked: false,
            anchor_norm: Some(stage.at(0.5, 0.5)),
            app_name: None,
        });
    }
    let bubble = if look.keystrokes || look.text_input {
        Duration::from_millis(
            u64::from(look.hold_ms.min(divekit_contract::MAX_FEEDBACK_HOLD_MS)) + u64::from(look.fade_ms.min(1_000)),
        )
    } else {
        Duration::ZERO
    };
    // The wait hint shares the bubble's place and becomes visible after it.
    let wait = bubble + Duration::from_millis(600);
    let end = (started + SHORTEST).max(Instant::now() + wait);
    if look.wait_and_observe {
        stage.show(RuntimeEventPayload::Wait {
            duration_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            elapsed_ms: 0,
            reason: None,
        });
        let (left, top) = stage.pixel(0.4, 0.4);
        let (right, bottom) = stage.pixel(0.6, 0.6);
        let area = Rect {
            x: left,
            y: top,
            width: right.abs_diff(left).max(1),
            height: bottom.abs_diff(top).max(1),
        };
        let workspace = monitors_workspace(&stage.monitors, Some(screen)).unwrap_or(screen);
        stage.show(RuntimeEventPayload::Observe {
            kind: ObserveKind::Zoom,
            roi_norm: Some(rect_in_workspace(area, workspace)),
        });
        sleep(beat).await;
    }
    if look.annotations {
        stage.show(RuntimeEventPayload::AnnotationDraw {
            command: serde_json::json!({
                "kind": "circle",
                "center": stage.at(0.5, 0.5),
                "radius_px": f64::from(screen.height) * 0.06,
                "label": "批注",
            }),
        });
        sleep(beat).await;
    }
    if look.edge_glow {
        stage.show(RuntimeEventPayload::SessionState {
            state: OverlaySessionState::Working,
            reason: None,
        });
    }
    sleep_until(end).await;
    Ok(())
}
