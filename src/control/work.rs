//! One in-flight operation. Only the owner polls this future, so cancellation
//! never leaves a detached task able to inject input into a later generation.
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

use crate::{
    desktop::Primitive,
    models::{Check, Ctx, Decider, Motor, MotorGoal, OsPredicate, Verify, motor::telemetry},
    overlay::{
        ConfirmPreview, HudContext, HudPresentation, PillState, ReviewPrompt, Scene,
        TrustedPresentation,
    },
};

use super::owner::session::Location;
use super::*;

pub(super) struct Work {
    pub ctx: Ctx,
    pub pacing: ActionPacing,
    pub cursor_motion: crate::desktop::CursorMotionPolicy,
    pub desktop: Arc<dyn DesktopBackend>,
    pub verify: Arc<dyn Verify>,
    pub motor: Arc<dyn Motor>,
    pub decider: Arc<dyn Decider>,
    pub continuous: bool,
    pub marker: Option<OverlayShape>,
    pub location: Option<Location>,
    pub overlay: Arc<dyn Overlay>,
    pub capture_request: CaptureRequest,
    /// Client captures return to their own slot and never become Brain feedback.
    pub client_frame: bool,
    pub last: Option<Observation>,
    pub applied_prefix: Arc<AtomicUsize>,
    pub in_flight_applying: Arc<AtomicBool>,
}

impl Work {
    pub(super) async fn decide<T>(
        &self,
        start: impl FnOnce(&dyn Decider, Ctx) -> crate::models::decider::Decision<T>,
    ) -> Result<T, ModelError> {
        let deadline = self.ctx.deadline;
        let token = self.ctx.cancellation_token.child_token();
        let _cancel = token.clone().drop_guard();
        let ctx = Ctx {
            deadline,
            cancellation_token: token,
            ..self.ctx.clone()
        };
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(ModelError::DeadlineExceeded),
            result = start(self.decider.as_ref(), ctx) => result,
        }
    }

    pub async fn wait<T, E: Into<ControlError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, ControlError> {
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled.into()),
            _ = tokio::time::sleep_until(self.ctx.deadline) => {
                self.ctx.cancellation_token.cancel();
                Err(ModelError::DeadlineExceeded.into())
            }
            result = future => result.map_err(Into::into),
        }
    }

    pub(super) async fn present_review(
        &self,
        mut scene: Scene,
        mut context: HudContext,
        mut prompt: ReviewPrompt,
        preview: Option<ConfirmPreview>,
        timeout: Duration,
    ) -> Result<(), ControlError> {
        scene.shapes.clear();
        self.wait(self.overlay.present_trusted(
            scene.clone(),
            context.clone(),
            TrustedPresentation::DesktopReview {
                prompt: prompt.clone(),
                preview: preview.clone(),
            },
        ))
        .await?;
        // The trusted slot has acknowledged the draw. Synchronize its immutable
        // countdown with the owner, keeping the same target and presentation ID
        // so the native 250 ms settle guard is neither bypassed nor restarted.
        prompt.deadline = Instant::now() + timeout;
        scene.pill = PillState::Reviewing(prompt.clone());
        context.presentation =
            HudPresentation::Trusted(TrustedPresentation::DesktopReview { prompt, preview });
        self.wait(self.overlay.present_hud(scene, context)).await
    }

    pub(super) async fn capture_raw(
        &self,
        request: CaptureRequest,
        stop: Option<&CancellationToken>,
    ) -> Result<Observation, ControlError> {
        if stop.is_some_and(CancellationToken::is_cancelled)
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(ModelError::Cancelled.into());
        }
        if Instant::now() >= self.ctx.deadline {
            self.ctx.cancellation_token.cancel();
            return Err(ModelError::DeadlineExceeded.into());
        }
        let observe = async {
            self.wait(self.overlay.hide_for_capture()).await?;
            self.wait(self.desktop.observe(request)).await
        };
        let result = match stop {
            Some(local) => tokio::select! {
                biased;
                _ = local.cancelled() => Err(ModelError::Cancelled.into()),
                frame = observe => frame,
            },
            None => observe.await,
        };
        // Local playback completion must drain restoration without cancelling the command.
        let restored = self.overlay.restore_after_capture().await;
        match result {
            Ok(observation) => {
                restored?;
                Ok(observation)
            }
            Err(ControlError::Model(ModelError::Cancelled))
                if stop.is_some_and(CancellationToken::is_cancelled)
                    && !self.ctx.cancellation_token.is_cancelled() =>
            {
                restored?;
                Err(ModelError::Cancelled.into())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        let started = Instant::now();
        let result = self.desktop.release_all_inputs().await;
        telemetry::record_release(started.elapsed());
        Ok(result?)
    }

    pub async fn capture(&mut self, request: CaptureRequest) -> Result<Observation, ControlError> {
        let observation = self.capture_raw(request.clone(), None).await?;
        self.capture_request = request;
        self.last = Some(observation.clone());
        Ok(observation)
    }

    pub async fn before(&mut self) -> Result<Observation, ControlError> {
        match &self.last {
            Some(value) => Ok(value.clone()),
            None => self.capture(self.capture_request.clone()).await,
        }
    }

    // A failed refresh after an input cannot leave its original frame current.
    pub async fn after(&mut self, receipt: Receipt) -> Result<Observation, ResultMsg> {
        self.last = None;
        self.capture(self.capture_request.clone())
            .await
            .map_err(|err| ResultMsg::AppliedUnverified {
                receipt,
                reason: format!("Action executed. Capture failed: {err}"),
            })
    }

    pub(super) async fn apply_now(
        &self,
        id: u64,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        if self
            .ctx
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return Err(ControlError::InvalidRequest(
                "Desktop input disabled".into(),
            ));
        }
        self.in_flight_applying.store(true, Ordering::Release);
        let apply_fut = self.desktop.apply_paced(
            id,
            primitive,
            self.pacing,
            self.ctx.cancellation_token.clone(),
        );
        let result = self
            .wait(<dyn DesktopBackend>::with_cursor_motion(
                self.cursor_motion,
                apply_fut,
            ))
            .await;
        self.in_flight_applying.store(false, Ordering::Release);
        if result.is_ok() {
            self.applied_prefix.fetch_add(1, Ordering::Release);
        }
        result
    }

    pub(super) fn record_pointer(
        &mut self,
        frame: &Observation,
        from: Option<NormPoint>,
        to: NormPoint,
    ) -> Result<(), DesktopError> {
        self.location = Some(Location::new(
            frame,
            from.map(|point| point.to_pixel(frame.bounds)).transpose()?,
            to.to_pixel(frame.bounds)?,
        )?);
        Ok(())
    }

    pub async fn apply(
        &mut self,
        frame: &Observation,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        match primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. } => self.record_pointer(frame, None, point)?,
            Primitive::Drag { from, to, .. } => self.record_pointer(frame, Some(from), to)?,
            _ => {}
        }
        // Even a backend returning immediately must give pending takeover events
        // a chance to preempt the next primitive in a burst.
        tokio::task::yield_now().await;
        self.apply_now(frame.observation_id, primitive).await
    }

    pub(super) async fn resolve(
        &self,
        update: &Update,
        frame: &Observation,
        source: Rect,
    ) -> Result<ResolvedAction, ControlError> {
        let step = match update {
            Update::Ready(Action::Move { target }) => {
                ResolvedStep::Move(self.locate(frame, source, target).await?)
            }
            Update::Ready(Action::Click {
                target,
                button,
                count,
            }) => ResolvedStep::Click {
                target: self.locate(frame, source, target).await?,
                button: *button,
                count: *count,
            },
            Update::Ready(Action::MouseDown { target, button }) => ResolvedStep::MouseDown {
                target: match target {
                    Some(target) => Some(self.locate(frame, source, target).await?),
                    None => None,
                },
                button: *button,
            },
            Update::Ready(Action::MouseUp { target, button }) => ResolvedStep::MouseUp {
                target: match target {
                    Some(target) => Some(self.locate(frame, source, target).await?),
                    None => None,
                },
                button: *button,
            },
            Update::Ready(Action::Scroll { target, delta }) => ResolvedStep::Scroll {
                target: self.locate(frame, source, target).await?,
                delta: *delta,
            },
            Update::Ready(Action::Drag { from, to }) => ResolvedStep::Drag {
                from: self.locate(frame, source, from).await?,
                to: self.locate(frame, source, to).await?,
            },
            Update::Ready(Action::Key { chord }) => ResolvedStep::Key {
                chord: chord.clone(),
            },
            Update::Ready(Action::KeyDown { key }) => ResolvedStep::KeyDown { key: key.clone() },
            Update::Ready(Action::KeyUp { key }) => ResolvedStep::KeyUp { key: key.clone() },
            Update::Ready(Action::ReleaseAll) => ResolvedStep::ReleaseAll,
            Update::Ready(Action::Text(text)) => ResolvedStep::Text(text.clone()),
            Update::SemanticAction { intent, target, .. } => {
                match intent.to_ascii_lowercase().as_str() {
                    "open_url" => ResolvedStep::OpenUrl(target.clone()),
                    "launch_app" => ResolvedStep::LaunchApp(target.clone()),
                    "focus_window" => ResolvedStep::FocusWindow(target.clone()),
                    "clipboard_paste" if target.is_empty() => ResolvedStep::Key {
                        chord: self.desktop.paste_chord(),
                    },
                    "clipboard_paste" => ResolvedStep::Text(target.clone()),
                    "click" => ResolvedStep::Click {
                        target: self
                            .locate(frame, source, &Target::Query(target.clone()))
                            .await?,
                        button: MouseButton::Left,
                        count: 1,
                    },
                    _ => {
                        return Err(ControlError::InvalidRequest(
                            "Unsupported semantic action".into(),
                        ));
                    }
                }
            }
            Update::Block(_) => {
                return Err(ControlError::InvalidRequest(
                    "Action block resolution pending scheduler integration".into(),
                ));
            }
            _ => {
                return Err(ControlError::InvalidRequest(
                    "Unsupported desktop action".into(),
                ));
            }
        };
        Ok(ResolvedAction {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step,
        })
    }

    async fn drive_fresh(
        &mut self,
        before: &mut Observation,
        goal: MotorGoal,
        pin: Option<&ResolvedAction>,
    ) -> Result<Result<(Receipt, Option<Rect>), String>, ControlError> {
        if self.continuous
            && motion::needs_continuous_samples(&goal)
            && before.captured_at.elapsed() >= motion::FRAME_PERIOD
        {
            let fresh = self.capture(self.capture_request.clone()).await?;
            if pin.is_some()
                && let Gate::Block(reason) = gate::recheck(before, &fresh)
            {
                return Ok(Err(reason));
            }
            *before = fresh;
        }
        if let Some(pin) = pin {
            let point = |(x, y)| NormPoint::from_pixel(before.bounds, x, y);
            let primitive = match pin.step {
                ResolvedStep::Move(target) => Primitive::Move {
                    point: point(target.point)?,
                },
                ResolvedStep::Click {
                    target,
                    button,
                    count,
                } => Primitive::Click {
                    point: point(target.point)?,
                    button,
                    count,
                },
                ResolvedStep::Scroll { target, delta } => Primitive::Scroll {
                    target: point(target.point)?,
                    delta,
                },
                ResolvedStep::Drag { from, to } => Primitive::Drag {
                    from: point(from.point)?,
                    to: point(to.point)?,
                    button: MouseButton::Left,
                },
                _ => return Ok(Err("Missing reviewed coordinates".into())),
            };
            let roi = match pin.step {
                ResolvedStep::Click { target, .. } | ResolvedStep::Scroll { target, .. } => {
                    motion::target_roi(before.bounds, target, None)
                }
                ResolvedStep::Drag { from, to } => {
                    motion::target_roi(before.bounds, from, Some(to))
                }
                _ => None,
            };
            let receipt = self.apply(before, primitive).await?;
            return Ok(Ok((receipt, roi)));
        }
        self.drive(before, goal).await.map(Ok)
    }

    /// Refresh the live foreground observation whenever `before` appears to
    /// match the requested window (whether `before` came from cache or from
    /// before async `list_windows()`), updating `Owner`'s progress baseline so
    /// subsequent activation compares live pre-activation against post-activation.
    async fn confirm_already_focused(
        &mut self,
        before: &mut Observation,
        before_out: Option<&mut Observation>,
        started_at: Instant,
        matches: impl Fn(&Observation) -> bool,
    ) -> Result<Option<ResultMsg>, ControlError> {
        if !matches(before) {
            return Ok(None);
        }
        *before = self.capture(self.capture_request.clone()).await?;
        if let Some(baseline) = before_out {
            *baseline = before.clone();
        }
        Ok(matches(before).then(|| {
            ResultMsg::Verified(Evidence {
                observation_id: before.observation_id,
                verdict: Verdict::Confirmed {
                    reason: "Window already focused".into(),
                },
                elapsed: started_at.elapsed(),
            })
        }))
    }

    pub async fn execute(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
    ) -> Result<ResultMsg, ControlError> {
        telemetry::scope_motion(self.execute_inner(update, instant, pin, before_out)).await
    }

    async fn execute_inner(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
    ) -> Result<ResultMsg, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(ModelError::Cancelled.into());
        }
        if let Update::Ready(Action::Wait(delay)) = update {
            let started_at = Instant::now();
            if delay.is_zero() {
                self.wait(async {
                    tokio::task::yield_now().await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            } else {
                let until = started_at
                    .checked_add(delay)
                    .ok_or_else(|| ControlError::InvalidRequest("Invalid wait".into()))?;
                self.wait(async {
                    tokio::time::sleep_until(until).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            }
            let observation_id = self
                .last
                .as_ref()
                .map(|o| o.observation_id)
                .unwrap_or_default();
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if matches!(update, Update::Ready(Action::Inspect { target: None })) {
            let started_at = Instant::now();
            let observation_id = self
                .capture(self.capture_request.clone())
                .await?
                .observation_id;
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if matches!(update, Update::Ready(Action::ReleaseAll)) {
            let started_at = Instant::now();
            self.release_all().await?;
            let observation_id = self
                .last
                .as_ref()
                .map(|o| o.observation_id)
                .unwrap_or_default();
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if gate::acts_on_desktop(&update) {
            let permitted = if pin.is_some() {
                ExecutionMode::StepConfirm
            } else {
                ExecutionMode::Standard
            };
            if self.ctx.execution_mode.is_stricter_than(permitted) {
                return Ok(ResultMsg::Failed(
                    "Desktop input not authorized in this mode".into(),
                ));
            }
        }
        let mut before = self.before().await?;
        let mut id = before.observation_id;
        let started_at = Instant::now();
        let mut predicate = None;
        let mut resolved_window_id: Option<String> = None;
        let mut grounded = false;
        let mut effect = String::new();
        let (receipt, target_roi) = match update {
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                effect = expected_effect;
                match intent.to_ascii_lowercase().as_str() {
                    "clipboard_paste" => {
                        let primitive = if target.is_empty() {
                            Primitive::Key {
                                chord: self.desktop.paste_chord(),
                            }
                        } else {
                            Primitive::Text(target)
                        };
                        (self.apply(&before, primitive).await?, None)
                    }
                    "focus_window" => {
                        native::validate_focus_target(&target)?;
                        if let Some(candidates) = self.wait(self.desktop.list_windows()).await? {
                            match crate::desktop::focus::pick_focus_window(&candidates, &target) {
                                crate::desktop::FocusMatch::Unique(chosen) => {
                                    if let Some(confirmed) = self
                                        .confirm_already_focused(
                                            &mut before,
                                            before_out,
                                            started_at,
                                            |obs| {
                                                obs.active_window.as_ref().is_some_and(|active| {
                                                    active.id.eq_ignore_ascii_case(&chosen.id)
                                                })
                                            },
                                        )
                                        .await?
                                    {
                                        return Ok(confirmed);
                                    }
                                    id = before.observation_id;
                                    let activated = self
                                        .wait(self.desktop.focus_window_by_id(&chosen.id))
                                        .await?;
                                    if !activated {
                                        // The exact-ID check below reports the real
                                        // outcome, so a fallback that exits non-zero
                                        // (AppActivate sometimes does after it has
                                        // focused the window) must not end the step.
                                        // Cancellation and deadline errors still do.
                                        match self
                                            .wait(native::launch("focus_window", &chosen.title))
                                            .await
                                        {
                                            Ok(())
                                            | Err(ControlError::Desktop(DesktopError::Backend(
                                                _,
                                            ))) => {}
                                            Err(error) => return Err(error),
                                        }
                                    }
                                    resolved_window_id = Some(chosen.id.clone());
                                }
                                crate::desktop::FocusMatch::Ambiguous(matches) => {
                                    return Ok(ResultMsg::Failed(
                                        crate::desktop::focus::format_ambiguous(&target, &matches),
                                    ));
                                }
                                crate::desktop::FocusMatch::None => {
                                    return Err(DesktopError::Backend(format!(
                                        "focus_window failed: no window matches \"{target}\""
                                    ))
                                    .into());
                                }
                            }
                        } else {
                            if let Some(confirmed) = self
                                .confirm_already_focused(
                                    &mut before,
                                    before_out,
                                    started_at,
                                    |obs| native::focused(obs, &target),
                                )
                                .await?
                            {
                                return Ok(confirmed);
                            }
                            id = before.observation_id;
                            self.wait(native::launch("focus_window", &target)).await?;
                            predicate = Some(OsPredicate::WindowTitleContains(target));
                        }
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        (receipt, None)
                    }
                    name @ ("open_url" | "launch_app") => {
                        self.wait(native::launch(name, &target)).await?;
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        (receipt, None)
                    }
                    "click" => {
                        let query = if target.trim().is_empty() {
                            intent
                        } else {
                            target
                        };
                        let goal = motion::goal(Action::Click {
                            target: Target::Query(query),
                            button: MouseButton::Left,
                            count: 1,
                        })?;
                        grounded = true;
                        match self.drive_fresh(&mut before, goal, pin).await? {
                            Ok(result) => result,
                            Err(reason) => return Ok(ResultMsg::Failed(reason)),
                        }
                    }
                    _ => return Ok(ResultMsg::Failed("Unsupported semantic action".into())),
                }
            }
            Update::Ready(Action::MouseDown { target, button }) => {
                if let Some(ResolvedStep::MouseDown {
                    target: Some(pinned),
                    ..
                }) = pin.map(|p| &p.step)
                {
                    let point = NormPoint::from_pixel(before.bounds, pinned.point.0, pinned.point.1)?;
                    self.apply(&before, Primitive::Move { point }).await?;
                } else if let Some(target) = target {
                    let point = match target {
                        Target::Point(p) => p,
                        Target::Query(_) => {
                            let resolved = self.locate(&before, before.bounds, &target).await?;
                            NormPoint::from_pixel(before.bounds, resolved.point.0, resolved.point.1)?
                        }
                    };
                    self.apply(&before, Primitive::Move { point }).await?;
                }
                (self.apply(&before, Primitive::Press { button }).await?, None)
            }
            Update::Ready(Action::MouseUp { target, button }) => {
                if let Some(ResolvedStep::MouseUp {
                    target: Some(pinned),
                    ..
                }) = pin.map(|p| &p.step)
                {
                    let point = NormPoint::from_pixel(before.bounds, pinned.point.0, pinned.point.1)?;
                    self.apply(&before, Primitive::Move { point }).await?;
                } else if let Some(target) = target {
                    let point = match target {
                        Target::Point(p) => p,
                        Target::Query(_) => {
                            let resolved = self.locate(&before, before.bounds, &target).await?;
                            NormPoint::from_pixel(before.bounds, resolved.point.0, resolved.point.1)?
                        }
                    };
                    self.apply(&before, Primitive::Move { point }).await?;
                }
                (self.apply(&before, Primitive::Release { button }).await?, None)
            }
            Update::Ready(Action::Key { chord }) => {
                (self.apply(&before, Primitive::Key { chord }).await?, None)
            }
            Update::Ready(Action::KeyDown { key }) => {
                (self.apply(&before, Primitive::KeyDown { key }).await?, None)
            }
            Update::Ready(Action::KeyUp { key }) => {
                (self.apply(&before, Primitive::KeyUp { key }).await?, None)
            }
            Update::Ready(Action::Text(text)) => {
                (self.apply(&before, Primitive::Text(text)).await?, None)
            }
            Update::Ready(Action::Scroll {
                target: Target::Point(target),
                delta,
            }) if instant && pin.is_none() => (
                self.apply(&before, Primitive::Scroll { target, delta })
                    .await?,
                None,
            ),
            Update::Ready(action) => {
                effect = match &action {
                    Action::Click { .. } => "The requested target was clicked.",
                    Action::Drag { .. } => "The item moved to its destination.",
                    Action::Scroll { .. } => "The target scrolled.",
                    _ => "",
                }
                .into();
                grounded = true;
                match self
                    .drive_fresh(&mut before, motion::goal(action)?, pin)
                    .await?
                {
                    Ok(result) => result,
                    Err(reason) => return Ok(ResultMsg::Failed(reason)),
                }
            }
            Update::Block(_) => {
                return Ok(ResultMsg::Failed(
                    "Action block execution pending scheduler integration".into(),
                ));
            }
            _ => return Ok(ResultMsg::Failed("Unsupported action".into())),
        };
        if instant || effect.is_empty() {
            let grounding =
                grounded.then(|| receipt.started_at.saturating_duration_since(started_at));
            return Ok(executed(receipt, grounding));
        }
        let after = match self.after(receipt).await {
            Ok(frame) => frame,
            Err(failure) => return Ok(failure),
        };
        let observation_id = after.observation_id;
        let check = Check {
            target_roi,
            before,
            after,
            expected_effect: effect,
            predicate,
            stop_condition: None,
        };
        let verdict = if let Some(expected_id) = resolved_window_id.as_deref() {
            native::verify_focused_window_id(&check.after, expected_id)
        } else if let Some(OsPredicate::WindowTitleContains(target)) = &check.predicate
            && native::focused(&check.after, target)
        {
            Verdict::Confirmed {
                reason: "Window focused".into(),
            }
        } else {
            match self.wait(self.verify.assess(self.ctx.clone(), check)).await {
                Ok(verdict) => verdict,
                Err(error) => {
                    return Ok(ResultMsg::AppliedUnverified {
                        receipt,
                        reason: format!("Action executed. Verification failed: {error}"),
                    });
                }
            }
        };
        Ok(ResultMsg::Verified(Evidence {
            observation_id,
            verdict,
            elapsed: started_at.elapsed(),
        }))
    }
}

pub(super) fn executed(receipt: Receipt, grounding: Option<Duration>) -> ResultMsg {
    ResultMsg::Executed {
        timings: Timings {
            queued: Duration::ZERO,
            grounding,
            execution: receipt.completed_at.duration_since(receipt.started_at),
        },
        receipt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::FakeDesktop,
        models::{
            decider::{AddressabilityVerdict, Decision, RerankInput, RerankVerdict, VerifyFramesInput},
            verify::Os,
        },
        overlay::NoopOverlay,
    };

    struct DummyMotor;
    impl Motor for DummyMotor {
        fn run(
            &self,
            _ctx: Ctx,
            _goal: MotorGoal,
            _observations: crate::models::Input<Observation>,
        ) -> crate::models::Output<crate::models::MotorEvent> {
            Box::pin(futures::stream::empty())
        }
    }

    struct SlowDecider {
        delay: Duration,
        observed_deadline: Arc<std::sync::Mutex<Option<Instant>>>,
    }

    impl Decider for SlowDecider {
        fn addressability(&self, ctx: Ctx, _transcript: String) -> Decision<AddressabilityVerdict> {
            *self.observed_deadline.lock().unwrap() = Some(ctx.deadline);
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(AddressabilityVerdict::Command)
            })
        }

        fn verify_frames(&self, _ctx: Ctx, _input: VerifyFramesInput) -> Decision<crate::models::Verdict> {
            Box::pin(futures::future::ready(Ok(crate::models::Verdict::Uncertain {
                reason: "unused".into(),
            })))
        }

        fn rerank_candidates(&self, _ctx: Ctx, _input: RerankInput) -> Decision<RerankVerdict> {
            Box::pin(futures::future::ready(Ok(RerankVerdict::Uncertain)))
        }
    }

    fn test_work(deadline: Instant, decider: Arc<dyn Decider>) -> Work {
        Work {
            ctx: Ctx {
                budget: None,
                memory: crate::config::MemoryConfig::default(),
                execution_mode: ExecutionMode::default(),
                command_origin: None,
                session_id: "test-session".into(),
                generation_id: 1,
                deadline,
                cancellation_token: CancellationToken::new(),
            },
            pacing: ActionPacing::default(),
            cursor_motion: crate::desktop::CursorMotionPolicy::default(),
            desktop: Arc::new(FakeDesktop::default()),
            verify: Arc::new(Os(None)),
            motor: Arc::new(DummyMotor),
            decider,
            continuous: false,
            marker: None,
            location: None,
            overlay: Arc::new(NoopOverlay::default()),
            capture_request: CaptureRequest::default(),
            client_frame: false,
            last: None,
            applied_prefix: Arc::new(AtomicUsize::new(0)),
            in_flight_applying: Arc::new(AtomicBool::new(false)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn work_decide_respects_caller_deadline_beyond_2500ms() {
        let caller_deadline = Instant::now() + Duration::from_secs(6);
        let observed = Arc::new(std::sync::Mutex::new(None));
        let work = test_work(
            caller_deadline,
            Arc::new(SlowDecider {
                delay: Duration::from_millis(4_000),
                observed_deadline: Arc::clone(&observed),
            }),
        );

        let verdict = work
            .decide(|decider, ctx| decider.addressability(ctx, "hello".into()))
            .await
            .expect("4s decision under 6s deadline must not be truncated at 2.5s");
        assert_eq!(verdict, AddressabilityVerdict::Command);
        assert_eq!(*observed.lock().unwrap(), Some(caller_deadline));

        // Exceeding the caller's actual deadline still returns DeadlineExceeded.
        let strict_deadline = Instant::now() + Duration::from_secs(5);
        let expired_work = test_work(
            strict_deadline,
            Arc::new(SlowDecider {
                delay: Duration::from_secs(7),
                observed_deadline: Arc::new(std::sync::Mutex::new(None)),
            }),
        );
        let err = expired_work
            .decide(|decider, ctx| decider.addressability(ctx, "slow".into()))
            .await
            .unwrap_err();
        assert!(matches!(err, ModelError::DeadlineExceeded), "unexpected err: {err:?}");
    }
}
