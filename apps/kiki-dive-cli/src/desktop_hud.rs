//! Desktop HUD adapter for Skydive (`OverlayRuntime`, `HudOverlayRenderSink`,
//! `HudActionGuard`, and `HudConfirmationSink`).
//!
//! Uses `cua_brain::skydive::Ink` (`freefall`'s `tiny-skia` + `cosmic-text`
//! renderer) directly without any lossy wire-to-HUD primitive translation.

use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_brain::skydive::dispatcher::{
    ActionGuardSink, ConfirmationDecision, ConfirmationRequest, ConfirmationSink,
    OverlayRenderSink,
};
use cua_brain::skydive::ink::Ink;
use cua_brain::skydive::session::{ConfirmHub, ConfirmOutcome};
use divekit_contract::Rect as ContractRect;
use kiki_dive_runtime::cli::ExitStatusCode;
use divekit_desktop::desktop::Rect as OverlayRect;
use kiki_dive_runtime::overlay::{
    HudContext, Overlay, OverlayEvent, PillState, ReviewDetails, ReviewPrompt, Scene,
    SkydiveCanvasState, TrustedPresentation,
};
use futures::StreamExt;
use serde_json::{Value, json};

use crate::error::{CodedError, Error};
use crate::redact::redact_text;

fn coded(exit: ExitStatusCode, code: &'static str, detail: impl Into<String>) -> Error {
    Box::new(CodedError::with_detail(
        exit,
        code,
        redact_text(&detail.into()),
        true,
    ))
}

enum OverlayJob {
    SetCanvas {
        state: SkydiveCanvasState,
        reply: SyncSender<Result<(), String>>,
    },
    ClearCanvas {
        reply: SyncSender<Result<(), String>>,
    },
    Dodge {
        targets: Vec<(i32, i32)>,
        reply: SyncSender<Result<(), String>>,
    },
    Confirm {
        request: ConfirmationRequest,
        strict_confirmation: bool,
        reply: SyncSender<ConfirmationDecision>,
    },
    Cancel {
        check_id: Option<String>,
        inbound_order: (u64, usize),
        reply: SyncSender<ConfirmationDecision>,
    },
    Shutdown,
}

struct OverlayWorker {
    tx: Sender<OverlayJob>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for OverlayWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(OverlayJob::Shutdown);
        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// Shared worker driving synchronous HUD calls on one async runtime.
#[derive(Clone)]
pub struct OverlayRuntime {
    worker: Arc<OverlayWorker>,
    confirm_hub: Arc<ConfirmHub>,
}

impl OverlayRuntime {
    /// Start the overlay worker thread for `overlay`.
    pub fn new(overlay: Arc<dyn Overlay>) -> Result<Self, Error> {
        Self::with_confirm_hub(overlay, Arc::new(ConfirmHub::new()))
    }

    /// Start the overlay worker thread sharing `confirm_hub` with the session receiver.
    pub fn with_confirm_hub(
        overlay: Arc<dyn Overlay>,
        confirm_hub: Arc<ConfirmHub>,
    ) -> Result<Self, Error> {
        let (tx, rx) = mpsc::channel::<OverlayJob>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker_hub = Arc::clone(&confirm_hub);
        let thread = std::thread::Builder::new()
            .name("skydive-overlay".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!(
                            "Overlay runtime unavailable: {error}"
                        )));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let mut counter = 0u64;
                while let Ok(job) = rx.recv() {
                    match job {
                        OverlayJob::SetCanvas { state, reply } => {
                            let result = runtime
                                .block_on(overlay.set_skydive_canvas(state))
                                .map_err(|error| redact_text(&error.to_string()));
                            let _ = reply.send(result);
                        }
                        OverlayJob::ClearCanvas { reply } => {
                            let result = runtime
                                .block_on(overlay.clear_skydive_canvas())
                                .map_err(|error| redact_text(&error.to_string()));
                            let _ = reply.send(result);
                        }
                        OverlayJob::Dodge { targets, reply } => {
                            let result = runtime
                                .block_on(overlay.dodge_points(targets))
                                .map_err(|error| redact_text(&error.to_string()));
                            let _ = reply.send(result);
                        }
                        OverlayJob::Confirm {
                            request,
                            strict_confirmation,
                            reply,
                        } => {
                            let decision = runtime.block_on(run_confirmation(
                                &overlay,
                                &worker_hub,
                                &request,
                                strict_confirmation,
                                &mut counter,
                            ));
                            let _ = reply.send(decision);
                        }
                        OverlayJob::Cancel {
                            check_id,
                            inbound_order,
                            reply,
                        } => {
                            worker_hub.cancel(inbound_order, check_id.as_deref());
                            let _ = reply.send(ConfirmationDecision::Cancelled(json!({
                                "review": "cancelled",
                            })));
                        }
                        OverlayJob::Shutdown => break,
                    }
                }
            })
            .map_err(|error| {
                coded(
                    ExitStatusCode::Runtime,
                    "overlay_unavailable",
                    format!("Could not start the overlay worker: {error}"),
                )
            })?;
        ready_rx
            .recv()
            .map_err(|_| {
                coded(
                    ExitStatusCode::Unavailable,
                    "overlay_unavailable",
                    "Overlay worker stopped.",
                )
            })?
            .map_err(|detail| coded(ExitStatusCode::Unavailable, "overlay_unavailable", detail))?;
        Ok(Self {
            worker: Arc::new(OverlayWorker {
                tx,
                thread: Mutex::new(Some(thread)),
            }),
            confirm_hub,
        })
    }

    #[must_use]
    pub fn confirm_hub(&self) -> Arc<ConfirmHub> {
        Arc::clone(&self.confirm_hub)
    }

    fn send_canvas(&self, state: SkydiveCanvasState) -> Result<(), String> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker
            .tx
            .send(OverlayJob::SetCanvas { state, reply })
            .map_err(|_| "Overlay worker is closed".to_owned())?;
        receiver
            .recv()
            .map_err(|_| "Overlay worker did not answer the canvas request".to_owned())?
    }

    fn send_clear(&self) -> Result<(), String> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker
            .tx
            .send(OverlayJob::ClearCanvas { reply })
            .map_err(|_| "Overlay worker is closed".to_owned())?;
        receiver
            .recv()
            .map_err(|_| "Overlay worker did not answer the clear request".to_owned())?
    }

    fn send_dodge(&self, targets: Vec<(i32, i32)>) -> Result<(), String> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker
            .tx
            .send(OverlayJob::Dodge { targets, reply })
            .map_err(|_| "Overlay worker is closed".to_owned())?;
        receiver
            .recv()
            .map_err(|_| "Overlay worker did not answer the dodge request".to_owned())?
    }

    /// Present the confirmation card when the active HUD supports confirmation,
    /// or proceed with a warning in standard execution mode when the HUD has no
    /// confirmation card surface.
    pub fn confirm(&self, request: ConfirmationRequest) -> ConfirmationDecision {
        self.confirm_with_policy(request, false)
    }

    /// Strict confirmation: fails closed (`Unavailable`) when the active HUD
    /// does not support a trusted confirmation card.
    pub fn confirm_strict(&self, request: ConfirmationRequest) -> ConfirmationDecision {
        self.confirm_with_policy(request, true)
    }

    fn confirm_with_policy(
        &self,
        request: ConfirmationRequest,
        strict_confirmation: bool,
    ) -> ConfirmationDecision {
        let (reply, receiver) = mpsc::sync_channel(1);
        if self
            .worker
            .tx
            .send(OverlayJob::Confirm {
                request,
                strict_confirmation,
                reply,
            })
            .is_err()
        {
            return ConfirmationDecision::Unavailable(
                "Overlay worker is closed; refusing to auto-confirm.".to_owned(),
            );
        }
        receiver.recv().unwrap_or_else(|_| {
            ConfirmationDecision::Unavailable(
                "Overlay worker did not answer the confirmation request.".to_owned(),
            )
        })
    }

    /// Cancel a pending confirmation card by target id at the exact inbound order.
    pub fn cancel_at(
        &self,
        target_id: Option<String>,
        inbound_order: (u64, usize),
    ) -> ConfirmationDecision {
        let (reply, receiver) = mpsc::sync_channel(1);
        if self
            .worker
            .tx
            .send(OverlayJob::Cancel {
                check_id: target_id,
                inbound_order,
                reply,
            })
            .is_err()
        {
            return ConfirmationDecision::Cancelled(json!({ "review": "cancelled" }));
        }
        receiver
            .recv()
            .unwrap_or_else(|_| ConfirmationDecision::Cancelled(json!({ "review": "cancelled" })))
    }

    /// Cancel a pending confirmation card by check id.
    pub fn cancel(&self, check_id: Option<String>) -> ConfirmationDecision {
        self.cancel_at(check_id, (u64::MAX, 0))
    }
}

async fn run_confirmation(
    overlay: &Arc<dyn Overlay>,
    confirm_hub: &ConfirmHub,
    request: &ConfirmationRequest,
    strict_confirmation: bool,
    counter: &mut u64,
) -> ConfirmationDecision {
    if !overlay.supports_confirmation() {
        if strict_confirmation {
            return ConfirmationDecision::Unavailable(
                "No trusted confirmation card is available; refusing to auto-confirm.".to_owned(),
            );
        }
        tracing::warn!(
            command_id = %request.command_id,
            "Active overlay has no confirmation card surface; proceeding in standard execution mode"
        );
        return ConfirmationDecision::Confirmed(json!({
            "review": "elapsed",
        }));
    }
    *counter = counter.wrapping_add(1);
    let review_id = *counter;
    let presentation_id = review_id;
    let hub_id = if !request.command_id.is_empty() {
        request.command_id.clone()
    } else {
        request
            .check_id
            .clone()
            .unwrap_or_else(|| format!("confirm-{review_id}"))
    };
    let alias_id = request
        .check_id
        .as_deref()
        .filter(|alias| *alias != hub_id.as_str());
    let order = if request.inbound_order != (0, 0) {
        request.inbound_order
    } else {
        (review_id, 0)
    };
    let Ok(mut cancel_rx) = confirm_hub.register_with_alias(&hub_id, alias_id, order) else {
        return ConfirmationDecision::Cancelled(json!({ "review": "cancelled" }));
    };

    let timeout_ms = request.ms.unwrap_or(120_000).clamp(1_000, 300_000);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let summary = if request.message.trim().is_empty() {
        request.title.clone()
    } else if request.title.trim().is_empty() {
        request.message.clone()
    } else {
        format!("{}: {}", request.title, request.message)
    };
    let prompt = ReviewPrompt {
        review_id,
        presentation_id,
        details: ReviewDetails::from_summary(summary),
        deadline,
    };
    let mut events = overlay.events();
    let scene = Scene {
        revision: 0,
        bounds: OverlayRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        shapes: Vec::new(),
        pill: PillState::Ready,
    };
    if let Err(error) = overlay
        .present_trusted(
            scene,
            HudContext::default(),
            TrustedPresentation::DesktopReview {
                prompt,
                preview: None,
            },
        )
        .await
    {
        confirm_hub.clear(&hub_id);
        return ConfirmationDecision::Unavailable(format!(
            "Could not present the confirmation card: {}",
            redact_text(&error.to_string())
        ));
    }
    let wait = async {
        loop {
            tokio::select! {
                hub_outcome = &mut cancel_rx => {
                    return match hub_outcome {
                        Ok(ConfirmOutcome::Approved) => ConfirmationDecision::Confirmed(json!({
                            "review": "elapsed",
                        })),
                        Ok(ConfirmOutcome::Denied | ConfirmOutcome::Canceled) | Err(_) => {
                            ConfirmationDecision::Cancelled(json!({ "review": "cancelled" }))
                        }
                        Ok(ConfirmOutcome::TimedOut) => ConfirmationDecision::Unavailable(
                            "Confirmation card timed out without a user decision.".to_owned(),
                        ),
                    };
                }
                next_event = events.next() => match next_event {
                    Some(Ok(OverlayEvent::ConfirmClicked(activation)))
                        if activation.review_id == review_id
                            && activation.presentation_id == presentation_id
                            && activation.verified_origin =>
                    {
                        // Official Skydive wire contract (`OpenDive/src/input/protocol.rs:149`):
                        // approved confirmations emit `{"review":"elapsed"}`.
                        return ConfirmationDecision::Confirmed(json!({
                            "review": "elapsed",
                        }));
                    }
                    Some(Ok(OverlayEvent::CancelClicked(id)))
                        if id == review_id || id == presentation_id =>
                    {
                        return ConfirmationDecision::Cancelled(json!({
                            "review": "cancelled",
                        }));
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => {
                        return ConfirmationDecision::Unavailable(format!(
                            "Overlay event stream failed: {}",
                            redact_text(&error.to_string())
                        ));
                    }
                    None => {
                        return ConfirmationDecision::Unavailable(
                            "Overlay event stream closed before a decision.".to_owned(),
                        );
                    }
                }
            }
        }
    };
    let decision = match tokio::time::timeout(Duration::from_millis(timeout_ms), wait).await {
        Ok(decision) => decision,
        Err(_) => ConfirmationDecision::Unavailable(
            "Confirmation card timed out without a user decision.".to_owned(),
        ),
    };
    confirm_hub.clear(&hub_id);
    let _ = overlay.clear_trusted(presentation_id).await;
    decision
}

/// Renders Skydive annotations directly through `cua_brain::skydive::Ink` (`tiny-skia` + `cosmic-text`)
/// and presents the rasterized layer onto the real `kiki_dive_runtime::overlay::Overlay` HUD surface.
pub struct HudOverlayRenderSink {
    runtime: OverlayRuntime,
    target_rect: Option<OverlayRect>,
}

impl HudOverlayRenderSink {
    #[must_use]
    pub fn new(runtime: OverlayRuntime) -> Self {
        Self {
            runtime,
            target_rect: None,
        }
    }

    /// Anchor rendered Ink rasters to the captured monitor rectangle in virtual
    /// desktop coordinates so multi-monitor workspaces never stretch primary
    /// display annotations onto secondary displays.
    #[must_use]
    pub fn with_target_rect(runtime: OverlayRuntime, target_rect: ContractRect) -> Self {
        Self {
            runtime,
            target_rect: (target_rect.width > 0 && target_rect.height > 0).then_some(OverlayRect {
                x: target_rect.x,
                y: target_rect.y,
                width: target_rect.width,
                height: target_rect.height,
            }),
        }
    }

    fn present_ink(&self, ink: &Ink, target_rect: Option<OverlayRect>) -> Result<(), String> {
        let w = ink.width();
        let h = ink.height();
        let pixmap = ink.render_pixmap(w, h).map_err(|err| err.to_string())?;
        let state = match target_rect {
            Some(rect) => SkydiveCanvasState::from_raster_in_rect(
                pixmap.width(),
                pixmap.height(),
                pixmap.data().to_vec(),
                rect,
            ),
            None => SkydiveCanvasState::from_raster(
                pixmap.width(),
                pixmap.height(),
                pixmap.data().to_vec(),
            ),
        }
        .ok_or_else(|| {
            format!(
                "Invalid Ink raster buffer dimensions {}x{}",
                pixmap.width(),
                pixmap.height()
            )
        })?;
        self.runtime.send_canvas(state)
    }
}

impl OverlayRenderSink for HudOverlayRenderSink {
    fn apply_overlay(&mut self, ink: &Ink, _raw_command: &Value) -> Result<(), String> {
        self.present_ink(ink, self.target_rect)
    }

    fn apply_overlay_in_bounds(
        &mut self,
        ink: &Ink,
        _raw_command: &Value,
        desktop_bounds: ContractRect,
    ) -> Result<(), String> {
        let rect = if desktop_bounds.width > 0 && desktop_bounds.height > 0 {
            Some(OverlayRect {
                x: desktop_bounds.x,
                y: desktop_bounds.y,
                width: desktop_bounds.width,
                height: desktop_bounds.height,
            })
        } else {
            self.target_rect
        };
        self.present_ink(ink, rect)
    }

    fn clear_annotations(&mut self) -> Result<(), String> {
        self.runtime.send_clear()
    }
}

/// Coordinates HUD dodge/focus checks before pointer and keyboard input.
///
/// Defaults to non-blocking best-effort dodge (warns and continues if the HUD
/// capsule cannot dodge or briefly holds focus so floating HUD edges never
/// hard-block desktop clicks). Call [`Self::strict`] or
/// [`Self::with_strict_blocking`] when strict blocking is required.
pub struct HudActionGuard {
    overlay: Arc<dyn Overlay>,
    runtime: OverlayRuntime,
    strict_blocking: bool,
}

impl HudActionGuard {
    #[must_use]
    pub fn new(overlay: Arc<dyn Overlay>, runtime: OverlayRuntime) -> Self {
        Self {
            overlay,
            runtime,
            strict_blocking: false,
        }
    }

    #[must_use]
    pub fn strict(overlay: Arc<dyn Overlay>, runtime: OverlayRuntime) -> Self {
        Self {
            overlay,
            runtime,
            strict_blocking: true,
        }
    }

    #[must_use]
    pub fn with_strict_blocking(mut self, strict_blocking: bool) -> Self {
        self.strict_blocking = strict_blocking;
        self
    }
}

impl ActionGuardSink for HudActionGuard {
    fn before_pointer_action(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.before_pointer_targets(&[(x, y)], &[])
    }

    fn before_pointer_targets(
        &mut self,
        targets: &[(i32, i32)],
        queued: &[(i32, i32)],
    ) -> Result<(), String> {
        if self.overlay.is_own_window_focused() {
            if self.strict_blocking {
                return Err(
                    "The Skydive HUD owns keyboard focus; pointer input refused.".to_owned(),
                );
            }
            tracing::warn!("Skydive HUD owns focus; continuing pointer input in non-blocking mode");
        }
        if let Err(reason) = self.runtime.send_dodge([targets, queued].concat()) {
            if self.strict_blocking {
                return Err(format!(
                    "The Skydive HUD could not dodge the target points {targets:?}: {reason}"
                ));
            }
            tracing::warn!(
                ?targets,
                %reason,
                "Skydive HUD could not dodge target point; continuing pointer input in non-blocking mode"
            );
        }
        Ok(())
    }

    fn before_keyboard_action(&mut self) -> Result<(), String> {
        if self.overlay.is_own_window_focused() {
            if self.strict_blocking {
                return Err(
                    "The Skydive HUD owns keyboard focus; keyboard input refused.".to_owned(),
                );
            }
            tracing::warn!(
                "Skydive HUD owns focus; continuing keyboard input in non-blocking mode"
            );
        }
        Ok(())
    }
}

/// Confirmation card sink backed by the real HUD events and [`ConfirmHub`].
///
/// When the overlay supports confirmation cards, always presents the card and
/// waits for the user's click/cancel. When the overlay has no confirmation card
/// surface (`!overlay.supports_confirmation()`), [`Self::new`] proceeds with a
/// warning for standard execution mode, whereas [`Self::strict`] fails closed
/// with [`ConfirmationDecision::Unavailable`].
pub struct HudConfirmationSink {
    runtime: OverlayRuntime,
    strict_confirmation: bool,
}

impl HudConfirmationSink {
    #[must_use]
    pub fn new(runtime: OverlayRuntime) -> Self {
        Self {
            runtime,
            strict_confirmation: false,
        }
    }

    #[must_use]
    pub fn strict(runtime: OverlayRuntime) -> Self {
        Self {
            runtime,
            strict_confirmation: true,
        }
    }

    #[must_use]
    pub fn with_strict_confirmation(mut self, strict_confirmation: bool) -> Self {
        self.strict_confirmation = strict_confirmation;
        self
    }
}

impl ConfirmationSink for HudConfirmationSink {
    fn confirm(&mut self, request: ConfirmationRequest) -> ConfirmationDecision {
        if self.strict_confirmation {
            self.runtime.confirm_strict(request)
        } else {
            self.runtime.confirm(request)
        }
    }

    fn cancel(&mut self, check_id: Option<&str>) -> ConfirmationDecision {
        self.runtime.cancel(check_id.map(str::to_owned))
    }

    fn cancel_at(
        &mut self,
        target_id: Option<&str>,
        inbound_order: (u64, usize),
    ) -> ConfirmationDecision {
        self.runtime
            .cancel_at(target_id.map(str::to_owned), inbound_order)
    }
}
